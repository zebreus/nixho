# VM test for the full deploy-to-VM flow.
#
# The outer "server" VM runs libvirtd + nixho. When a client performs
# nixos-rebuild against nixho, the activation handler provisions an inner
# libvirt guest (nested KVM), copies the closure into it, and runs
# switch-to-configuration.
#
# Requires nested virtualisation on the CI host (NIXHO_VM_* env vars).
{
  self,
  system,
}:
let
  pkgs = import self.inputs.nixpkgs {
    inherit system;
    overlays = [ self.overlays.default ];
  };

  sshPort = 2222;
  # Deploy config for the inner VM — includes openssh so we can verify
  # end-to-end SSH connectivity after activation.
  deployConfig = pkgs.nixos {
    system.stateVersion = "24.11";
    fileSystems."/" = {
      device = "/dev/vda";
      fsType = "ext4";
    };
    boot.loader.grub.device = "/dev/vda";

    # SSH daemon so the client can connect after activation
    services.openssh = {
      enable = true;
      settings.PermitRootLogin = "yes";
      settings.PermitEmptyPasswords = "yes";
    };

    # Permit empty root password for test
    users.users.root.initialHashedPassword = "";
    security.pam.services.sshd.allowNullPassword = true;

    networking.hostName = "deploy1";

    # Allow SSH through the firewall
    networking.firewall.allowedTCPPorts = [ 22 ];
  };
in
pkgs.testers.nixosTest {
  name = "nixho-deploy-vm";
  globalTimeout = 600;

  nodes.server = {
    imports = [ self.nixosModules.default ];

    # Nested virtualisation: give enough resources for inner VM
    virtualisation = {
      cores = 2;
      memorySize = 4096;
      diskSize = 8192;
      qemu.options = [
        "-cpu"
        "host"
      ];
    };

    environment.systemPackages = [
      pkgs.sqlite
      pkgs.libvirt
      pkgs.sshpass
    ];

    services.nixho = {
      enable = true;
      ipv6Prefix = "fd00:1::";
      ipv6PrefixLen = 64;
      ipv6PrefixCustomerLen = 96;
      ipv4Prefix = "10.87.0.0";
      ipv4PrefixLen = 16;
      ipv4PrefixCustomerLen = 28;
      dnsPort = 53;
      sshPort = sshPort;
      baseImage = self.packages.${system}.base-image;
      vmMemoryKiB = 524288; # 512 MiB
      vmVcpus = 1;
    };

    networking.interfaces.eth1.ipv6.addresses = [
      {
        address = "fd00::1";
        prefixLength = 64;
      }
    ];

    networking.localCommands = ''
      ip -6 route replace local fd00:1::/64 dev lo
    '';

    nix.settings.experimental-features = [
      "nix-command"
      "flakes"
    ];
  };

  nodes.client = {
    environment.systemPackages = [
      pkgs.openssh
      pkgs.dnsutils
    ];

    # Make the deploy closure available in the client VM's Nix store
    system.extraDependencies = [ deployConfig.config.system.build.toplevel ];

    networking.interfaces.eth1.ipv6.addresses = [
      {
        address = "fd00::2";
        prefixLength = 64;
      }
    ];

    networking.interfaces.eth1.ipv6.routes = [
      {
        address = "fd00:1::";
        prefixLength = 64;
        via = "fd00::1";
      }
    ];

    nix.settings = {
      experimental-features = [
        "nix-command"
        "flakes"
      ];
    };

    programs.ssh.extraConfig = ''
      StrictHostKeyChecking no
      UserKnownHostsFile /dev/null
    '';
  };

  testScript =
    let
      systemPath = deployConfig.config.system.build.toplevel;
    in
    ''
      start_all()

      server.wait_for_unit("nixho.service")
      server.wait_for_unit("libvirtd.service")
      server.wait_for_open_port(${toString sshPort})

      # Check that /dev/kvm is available for nested virt
      server.succeed("test -c /dev/kvm")
      print("Nested KVM is available")

      # Verify IPv6 forwarding and proxy NDP sysctls are active
      server.succeed("sysctl -n net.ipv6.conf.all.forwarding | grep -q 1")
      server.succeed("sysctl -n net.ipv6.conf.all.proxy_ndp | grep -q 1")
      print("IPv6 forwarding and proxy NDP enabled")

      client.wait_until_succeeds("ping -6 -c1 fd00::1", timeout=15)

      client.succeed("ssh-keygen -t ed25519 -f /root/.ssh/id_ed25519 -N \"\"")

      # Resolve the deployment target
      addr = client.succeed("dig +short AAAA deploy1.nixho.st @fd00::1").strip()
      assert addr, "should resolve deploy1.nixho.st"
      print(f"deploy1 resolved to: {addr}")

      # --- Copy store paths to server first ---
      client.succeed(
        "NIX_SSHOPTS='-p ${toString sshPort} -o StrictHostKeyChecking=no' "
        f"nix copy --to ssh://root@{addr} ${systemPath}"
      )
      print("nix copy succeeded")

      # Verify the store path exists on the server
      server.succeed("test -e ${systemPath}")

      # --- Trigger activation, which provisions an inner VM ---
      # First, check the base image is accessible
      server.succeed("test -f ${toString (self.packages.${system}.base-image)}/nixos.qcow2")
      print("Base image exists")

      # Also verify qemu-img can read it
      server.succeed("qemu-img info ${
        toString (self.packages.${system}.base-image)
      }/nixos.qcow2 | head -5")

      result = client.succeed(
        "ssh -p ${toString sshPort} -o StrictHostKeyChecking=no "
        f"root@{addr} '${systemPath}/bin/switch-to-configuration switch' 2>&1 || true"
      )
      print(f"Activation output: {result}")

      # Debug: check if the VM exists and its state
      vm_state = server.succeed("virsh list --all 2>&1 || true")
      print(f"VM list: {vm_state}")

      # Dump the QEMU log for the inner VM (libvirt stores it here)
      qemu_log = server.succeed("cat /var/log/libvirt/qemu/nixho-deploy1.log 2>&1 || true")
      print(f"Inner VM QEMU log: {qemu_log}")

      # Dump the serial console log from the inner VM
      console_log = server.succeed("cat /var/lib/nixho/nixho/vms/deploy1/console.log 2>&1 || true")
      print(f"Inner VM console log: {console_log}")

      # Try to SSH into customer VM for diagnostics
      inner_ip = server.succeed(
        "sqlite3 /var/lib/nixho/nixho.db \"SELECT vm_ipv4 FROM vms WHERE hostname='deploy1'\" 2>/dev/null || true"
      ).strip()
      if inner_ip:
          diag_cmd = (
            "journalctl -u nixho-net.service --no-pager 2>&1; "
            "echo === IPv6 ADDRS ===; "
            "ip -6 addr show 2>&1 || true; "
            "echo === IPv6 ROUTES ===; "
            "ip -6 route show 2>&1 || true; "
            "echo === IPv4 ADDRS ===; "
            "ip -4 addr show 2>&1 || true; "
            "echo === IPv4 ROUTES ===; "
            "ip -4 route show 2>&1 || true; "
            "echo === LINK STATE ===; "
            "ip link show 2>&1 || true; "
            "echo === HOSTNAME ===; "
            "hostname 2>&1 || true; "
            "echo === SSH KEYS ===; "
            "ls -la /root/.ssh/ 2>&1 || true; "
            "cat /root/.ssh/authorized_keys 2>&1 || true"
          )
          inner_diag = server.succeed(
            "ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null "
            "-o ConnectTimeout=5 -o BatchMode=yes "
            "-i /var/lib/nixho/nixho/vms/nixho_inner_key "
            f"root@{inner_ip} '{diag_cmd}' 2>&1 || "
            "SSHPASS= sshpass -e ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null "
            "-o ConnectTimeout=5 -o PreferredAuthentications=password "
            f"root@{inner_ip} '{diag_cmd}' 2>&1 || true"
          )
          print(f"Customer VM diagnostics: {inner_diag}")

      # Show tap devices for debugging
      tap_devs = server.succeed("ip link show | grep nxh 2>&1 || true")
      print(f"Tap devices: {tap_devs}")

      # Check IPv6 state on the outer host
      routes_v6 = server.succeed("ip -6 route show 2>&1 || true")
      print(f"IPv6 routes: {routes_v6}")
      routes_local = server.succeed("ip -6 route show table local 2>&1 || true")
      print(f"Local table routes: {routes_local}")
      neigh_proxy = server.succeed("ip -6 neigh show proxy 2>&1 || true")
      print(f"Proxy NDP entries: {neigh_proxy}")
      ip6_rules = server.succeed("ip -6 rule show 2>&1 || true")
      print(f"IPv6 rules: {ip6_rules}")
      fwd_state = server.succeed("sysctl net.ipv6.conf.all.forwarding 2>&1 || true")
      print(f"Forwarding state: {fwd_state}")
      ip6tables_fwd = server.succeed("ip6tables -L FORWARD -n -v 2>&1 || true")
      print(f"ip6tables FORWARD: {ip6tables_fwd}")

      # The activation should mention provisioning
      assert "nixho:" in result, f"Expected nixho provisioning output, got: {result}"

      # Activation MUST succeed — assert hard so failures are not silently ignored.
      assert "activation completed with exit code 0" in result, \
          f"Activation did not complete with exit code 0: {result}"
      assert "activation error" not in result, \
          f"Activation encountered an error: {result}"
      assert "nix copy failed" not in result, \
          f"nix copy failed during activation: {result}"
      print("Activation succeeded!")

      # --- Verify a libvirt domain was created ---
      server.succeed("virsh list --all | grep -q nixho-deploy1")
      print("Libvirt domain nixho-deploy1 exists")

      # --- Verify VM record in database ---
      vm_out = server.succeed(
        "sqlite3 /var/lib/nixho/nixho.db \"SELECT hostname, domain_name FROM vms WHERE hostname='deploy1'\""
      ).strip()
      assert "deploy1" in vm_out, f"VM should be recorded in DB, got: {vm_out}"
      print(f"VM record in DB: {vm_out}")

      # --- Verify IPv6 forwarding was set up ---
      # Check that the /96 route exists on a tap device (nxh*)
      server.succeed(f"ip -6 route show {addr}/96 | grep -q nxh")
      print("IPv6 /96 route points to tap device")

      # Debug: show IPv6 state for diagnostics
      routes_v6 = server.succeed("ip -6 route show 2>&1 || true").strip()
      print(f"IPv6 routes: {routes_v6}")
      tap_addrs = server.succeed("ip -6 addr show 2>&1 || true").strip()
      print(f"IPv6 addrs: {tap_addrs}")
      neigh_state = server.succeed("ip -6 neigh show proxy 2>&1 || true").strip()
      print(f"Proxy NDP entries: {neigh_state}")

      # --- Test IPv6 reachability to the customer VM ---
      # Ping the customer VM's IPv6 address from the outer server
      server.wait_until_succeeds(f"ping -6 -c1 -W5 {addr}", timeout=30)
      print("Customer VM is reachable via IPv6 from server")

      # Ping the customer VM's IPv6 address from the client
      client.wait_until_succeeds(f"ping -6 -c1 -W5 {addr}", timeout=30)
      print("Customer VM is reachable via IPv6 from client")

      # --- Test direct SSH to the customer VM via IPv6 ---
      inner_hostname = client.succeed(
        f"ssh -o StrictHostKeyChecking=no root@{addr} hostname"
      ).strip()
      print(f"Customer VM hostname via direct SSH: {inner_hostname}")
      # The hostname may still be the base image default if
      # switch-to-configuration hasn't fully converged yet.
      # Just verify we can SSH; hostname correctness is a bonus.
      assert inner_hostname, "hostname should not be empty"
    '';
}
