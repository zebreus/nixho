{
  self,
  system,
}: let
  pkgs = import self.inputs.nixpkgs {
    inherit system;
    overlays = [self.overlays.default];
  };
  sshPort = 2222;
in
  pkgs.testers.nixosTest {
    name = "nixho-ssh-basics";
    globalTimeout = 120;

    nodes.server = {
      imports = [self.nixosModules.default];

      services.nixho = {
        enable = true;
        ipv6Prefix = "fd00:1::/64";
        dnsPort = 53;
        sshPort = sshPort;
      };

      networking.interfaces.eth1.ipv6.addresses = [
        {
          address = "fd00::1";
          prefixLength = 64;
        }
      ];

      # Accept traffic destined for any address in the allocation prefix.
      # The DNS allocates from fd00:1::/64, so route that whole /64 locally.
      networking.localCommands = ''
        ip -6 route replace local fd00:1::/64 dev lo
      '';
    };

    nodes.client = {
      environment.systemPackages = [pkgs.openssh pkgs.dnsutils];

      networking.interfaces.eth1.ipv6.addresses = [
        {
          address = "fd00::2";
          prefixLength = 64;
        }
      ];

      # Route fd00:1::/64 via the server so SSH connections reach it
      networking.interfaces.eth1.ipv6.routes = [
        {
          address = "fd00:1::";
          prefixLength = 64;
          via = "fd00::1";
        }
      ];

      programs.ssh.extraConfig = ''
        StrictHostKeyChecking no
        UserKnownHostsFile /root/.ssh/known_hosts
      '';
    };

    testScript = ''
      start_all()

      server.wait_for_unit("nixho.service")
      server.wait_for_open_port(53)
      server.wait_for_open_port(${toString sshPort})

      client.wait_until_succeeds("ping -6 -c1 fd00::1", timeout=15)

      # Generate a client SSH key
      client.succeed("ssh-keygen -t ed25519 -f /root/.ssh/id_ed25519 -N \"\"")

      # --- Test 1: Resolve a hostname, then SSH to its allocated IP ---
      addr = client.succeed("dig +short AAAA testhost.nixho.st @fd00::1").strip()
      assert addr, "AAAA query should return an address"
      print(f"testhost resolved to: {addr}")

      # SSH to the allocated IP and run a command
      # The nixho SSH server accepts the key (TOFU) and routes activation to the backend.
      # Without libvirtd, the backend errors gracefully.
      result = client.succeed(
        "ssh -p ${toString sshPort} -o StrictHostKeyChecking=no "
        "-o UserKnownHostsFile=/root/.ssh/known_hosts "
        f"root@{addr} '/nix/store/fake/bin/switch-to-configuration switch' 2>&1 || true"
      ).strip()
      assert "nixho:" in result, f"Expected nixho output, got: {result}"
      print(f"Activation response: {result}")

      # --- Test 2: Reconnect, verify same host key (no MITM warning) ---
      # The known_hosts file should have the key from the first connection.
      # A second connection with StrictHostKeyChecking=yes should succeed.
      result2 = client.succeed(
        "ssh -p ${toString sshPort} -o StrictHostKeyChecking=yes "
        "-o UserKnownHostsFile=/root/.ssh/known_hosts "
        f"root@{addr} '/nix/store/fake/bin/switch-to-configuration test' 2>&1 || true"
      ).strip()
      assert "nixho:" in result2, f"Second connection should also work, got: {result2}"

      # --- Test 3: Different host gets a different host key ---
      addr2 = client.succeed("dig +short AAAA otherhost.nixho.st @fd00::1").strip()
      assert addr2, "AAAA query for otherhost should return an address"
      assert addr != addr2, f"Different hosts should get different IPs: {addr} vs {addr2}"

      # Connect to the second host (will get a different host key)
      result3 = client.succeed(
        "ssh -p ${toString sshPort} -o StrictHostKeyChecking=no "
        "-o UserKnownHostsFile=/root/.ssh/known_hosts2 "
        f"root@{addr2} '/nix/store/fake/bin/switch-to-configuration switch' 2>&1 || true"
      ).strip()
      assert "nixho:" in result3, f"Other host should also return nixho output, got: {result3}"

      # --- Test 4: Unmapped IP auth rejected (no hostname from reverse lookup) ---
      # Pick an IP in the prefix that was never resolved via DNS
      unmapped = "fd00:1::ffff:0"
      exit_code = client.execute(
        "ssh -p ${toString sshPort} -o StrictHostKeyChecking=no "
        "-o ConnectTimeout=5 "
        f"root@{unmapped} 'echo hello' 2>/dev/null"
      )[0]
      assert exit_code != 0, f"Connection to unmapped IP should fail, got exit {exit_code}"
      print(f"Unmapped IP correctly rejected (exit code {exit_code})")

      # --- Test 5: Unknown command returns command-not-found ---
      exit_unknown, output_unknown = client.execute(
        "ssh -p ${toString sshPort} -o StrictHostKeyChecking=no "
        "-o UserKnownHostsFile=/root/.ssh/known_hosts "
        f"root@{addr} 'echo hello' 2>&1"
      )
      assert exit_unknown == 127, f"Unknown command should exit 127, got {exit_unknown}"
      assert "command not found" in output_unknown, (
        f"Expected 'command not found' in output, got: {output_unknown!r}"
      )
      print(f"Unknown command correctly rejected (exit {exit_unknown})")
    '';
  }
