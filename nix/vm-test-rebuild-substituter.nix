{
  self,
  system,
}: let
  pkgs = import self.inputs.nixpkgs {
    inherit system;
    overlays = [self.overlays.default];
  };

  sshPort = 2222;

  deployConfig = pkgs.nixos {
    system.stateVersion = "24.11";
    fileSystems."/" = {
      device = "/dev/vda";
      fsType = "ext4";
    };
    boot.loader.grub.device = "/dev/vda";
  };
in
  pkgs.testers.nixosTest {
    name = "nixho-rebuild-substituter";
    globalTimeout = 300;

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

      nix.settings = {
        experimental-features = ["nix-command" "flakes"];
      };
    };

    nodes.reference = {
      networking.interfaces.eth1.ipv6.addresses = [
        {
          address = "fd00::20";
          prefixLength = 64;
        }
      ];

      nix.settings.experimental-features = ["nix-command" "flakes"];

      services.openssh = {
        enable = true;
        settings.PermitRootLogin = "yes";
      };
    };

    nodes.client = {
      environment.systemPackages = [pkgs.openssh pkgs.dnsutils];

      system.extraDependencies = [deployConfig.config.system.build.toplevel];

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

    testScript = let
      systemPath = deployConfig.config.system.build.toplevel;
    in ''
      start_all()

      server.wait_for_unit("nixho.service")
      server.wait_for_open_port(53)
      server.wait_for_open_port(${toString sshPort})

      reference.wait_for_unit("sshd.service")
      reference.wait_for_open_port(22)

      client.wait_until_succeeds("ping -6 -c1 fd00::1", timeout=30)
      client.wait_until_succeeds("ping -6 -c1 fd00::20", timeout=30)

      client.succeed("ssh-keygen -t ed25519 -f /root/.ssh/id_ed25519 -N \"\"")

      pubkey = client.succeed("cat /root/.ssh/id_ed25519.pub").strip()
      reference.succeed(f"mkdir -p /root/.ssh && echo '{pubkey}' >> /root/.ssh/authorized_keys")

      # --- Test 1: nix copy with --substitute-on-destination to nixho server ---
      addr = client.succeed("dig +short AAAA subst-test.nixho.st @fd00::1").strip()
      assert addr, "should resolve subst-test.nixho.st"

      client.succeed(
        "NIX_SSHOPTS='-p ${toString sshPort} -o StrictHostKeyChecking=no' "
        f"nix copy --to ssh://root@{addr} --substitute-on-destination ${systemPath}"
      )
      server.succeed("test -e ${systemPath}")
      print("nix copy with --substitute-on-destination to nixho server succeeded")

      # --- Test 2: nix copy with --substitute-on-destination to reference target ---
      client.succeed(
        "nix copy --to ssh://root@fd00::20 --substitute-on-destination ${systemPath}"
      )
      reference.succeed("test -e ${systemPath}")
      print("nix copy with --substitute-on-destination to reference target succeeded")
    '';
  }
