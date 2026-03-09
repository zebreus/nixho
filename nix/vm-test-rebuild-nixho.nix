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
  deployConfig = (import ./vm-test-deploy-config.nix) pkgs;
in
pkgs.testers.nixosTest {
  name = "nixho-rebuild";
  globalTimeout = 120;

  nodes.server = {
    imports = [ self.nixosModules.default ];

    environment.systemPackages = [ pkgs.sqlite ];

    services.nixho = {
      enable = true;
      ipv6Prefix = "fd00:1::";
      ipv6PrefixLen = 64;
      ipv6PrefixCustomerLen = 96;
      dnsPort = 53;
      sshPort = sshPort;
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

    # The nixho SSH handler spawns nix-store --serve, so nix must be available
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
      server.wait_for_open_port(53)
      server.wait_for_open_port(${toString sshPort})

      client.wait_until_succeeds("ping -6 -c1 fd00::1", timeout=15)

      client.succeed("ssh-keygen -t ed25519 -f /root/.ssh/id_ed25519 -N \"\"")

      # Resolve the deployment target
      addr = client.succeed("dig +short AAAA deploy1.nixho.st @fd00::1").strip()
      assert addr, "should resolve deploy1.nixho.st"
      print(f"deploy1 resolved to: {addr}")

      # --- Test 1: Copy store paths via nix copy ---
      # This will SSH in and run nix-store --serve --write
      client.succeed(
        "NIX_SSHOPTS='-p ${toString sshPort} -o StrictHostKeyChecking=no' "
        f"nix copy --to ssh://root@{addr} ${systemPath}"
      )
      print("nix copy succeeded")

      # Verify the store path exists on the server
      server.succeed("test -e ${systemPath}")
      print("store path verified on server")

      # --- Test 2: activation command triggers backend (which will error without libvirtd) ---
      # Without libvirtd on this server, the backend provisioning will fail.
      # The handler should return a clean error message via SSH.
      result = client.succeed(
        "ssh -p ${toString sshPort} -o StrictHostKeyChecking=no "
        f"root@{addr} '${systemPath}/bin/switch-to-configuration switch' 2>&1 || true"
      ).strip()
      assert "nixho:" in result, f"Expected nixho output, got: {result}"
      print(f"Activation returned: {result}")

      # --- Test 3: systemd-run wrapped activation also triggers backend ---
      result_sdr = client.succeed(
        "ssh -p ${toString sshPort} -o StrictHostKeyChecking=no "
        f"root@{addr} 'systemd-run --pipe --quiet ${systemPath}/bin/switch-to-configuration test' 2>&1 || true"
      ).strip()
      assert "nixho:" in result_sdr, f"Expected nixho output from systemd-run, got: {result_sdr}"

      # --- Test 4: nix-env --set with profile namespacing ---
      client.succeed(
        "ssh -p ${toString sshPort} -o StrictHostKeyChecking=no "
        f"root@{addr} 'nix-env -p /nix/var/nix/profiles/system --set ${systemPath}'"
      )
      # The profile should be namespaced under nixho/deploy1/
      server.succeed("test -e /nix/var/nix/profiles/nixho/deploy1/system")
      print("namespaced profile created successfully")

      # --- Test 5: Deployment was recorded in DB ---
      deployment_out = server.succeed(
        "sqlite3 /var/lib/nixho/nixho.db \"SELECT hostname, system_path FROM deployments WHERE hostname='deploy1'\""
      ).strip()
      assert "deploy1" in deployment_out, f"Deployment should record hostname, got: {deployment_out}"
      assert "${systemPath}" in deployment_out, f"Deployment should record system_path, got: {deployment_out}"
      print("deployment recorded in DB")
    '';
}
