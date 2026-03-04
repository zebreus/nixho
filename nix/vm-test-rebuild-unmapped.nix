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
    name = "nixho-rebuild-unmapped";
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

      networking.interfaces.eth1.ipv6.routes = [
        {
          address = "fd00:1::";
          prefixLength = 64;
          via = "fd00::1";
        }
      ];

      nix.settings.experimental-features = ["nix-command" "flakes"];

      programs.ssh.extraConfig = ''
        StrictHostKeyChecking no
        UserKnownHostsFile /dev/null
      '';
    };

    testScript = ''
      start_all()

      server.wait_for_unit("nixho.service")
      server.wait_for_open_port(${toString sshPort})

      client.wait_until_succeeds("ping -6 -c1 fd00::1", timeout=15)
      client.succeed("ssh-keygen -t ed25519 -f /root/.ssh/id_ed25519 -N \"\"")

      # Use an IP in the prefix range that was never resolved via DNS
      unmapped_ip = "fd00:1::dead:0"

      # --- Test 1: SSH auth should be rejected for unmapped IP ---
      exit_code = client.execute(
        "ssh -p ${toString sshPort} -o StrictHostKeyChecking=no "
        "-o ConnectTimeout=10 -o PasswordAuthentication=no "
        f"root@{unmapped_ip} 'echo hello' 2>&1"
      )[0]
      assert exit_code != 0, f"SSH to unmapped IP should fail, got exit {exit_code}"
      print(f"Unmapped IP auth rejected as expected (exit {exit_code})")

      # --- Test 2: nix copy to unmapped IP should fail ---
      exit_code_copy = client.execute(
        "NIX_SSHOPTS='-p ${toString sshPort} -o StrictHostKeyChecking=no -o ConnectTimeout=10' "
        f"nix copy --to ssh://root@{unmapped_ip} /nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-fake 2>&1"
      )[0]
      assert exit_code_copy != 0, f"nix copy to unmapped IP should fail, got exit {exit_code_copy}"
      print(f"nix copy to unmapped IP failed as expected (exit {exit_code_copy})")

      # --- Test 3: After resolving, the same prefix IP works ---
      # Activation triggers the backend, which fails without libvirtd.
      # The handler returns a clean error message.
      addr = client.succeed("dig +short AAAA newhost.nixho.st @fd00::1").strip()
      assert addr, "should resolve newhost"
      result = client.succeed(
        "ssh -p ${toString sshPort} -o StrictHostKeyChecking=no "
        f"root@{addr} '/nix/store/fake/bin/switch-to-configuration switch' 2>&1 || true"
      ).strip()
      assert "nixho:" in result, f"Resolved host should return nixho output, got: {result}"
      print(f"Resolved host activation returned: {result}")
    '';
  }
