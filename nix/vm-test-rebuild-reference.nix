{
  self,
  system,
}: let
  pkgs = import self.inputs.nixpkgs {
    inherit system;
    overlays = [self.overlays.default];
  };

  # A minimal NixOS configuration that we'll deploy to the target.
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
    name = "nixho-rebuild-reference";
    globalTimeout = 300;

    nodes.target = {
      networking.interfaces.eth1.ipv6.addresses = [
        {
          address = "fd00::10";
          prefixLength = 64;
        }
      ];

      nix.settings.experimental-features = ["nix-command" "flakes"];

      services.openssh = {
        enable = true;
        settings.PermitRootLogin = "yes";
      };

      users.users.root.openssh.authorizedKeys.keys = [
        # Will be replaced at test time with the client's key
      ];
    };

    nodes.client = {
      environment.systemPackages = [pkgs.openssh];

      system.extraDependencies = [deployConfig.config.system.build.toplevel];

      networking.interfaces.eth1.ipv6.addresses = [
        {
          address = "fd00::2";
          prefixLength = 64;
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

      target.wait_for_unit("sshd.service")
      target.wait_for_open_port(22)

      client.wait_until_succeeds("ping -6 -c1 fd00::10", timeout=30)

      # Set up SSH key auth
      client.succeed("ssh-keygen -t ed25519 -f /root/.ssh/id_ed25519 -N \"\"")
      pubkey = client.succeed("cat /root/.ssh/id_ed25519.pub").strip()
      target.succeed(f"mkdir -p /root/.ssh && echo '{pubkey}' >> /root/.ssh/authorized_keys")

      # --- Test 1: Copy store paths via nix copy ---
      client.succeed(
        "nix copy --to ssh://root@fd00::10 ${systemPath}"
      )
      print("nix copy to reference target succeeded")

      # Verify the store path exists on the target
      target.succeed("test -e ${systemPath}")
      print("store path verified on reference target")

      # --- Test 2: Compare behavior ---
      # On a real NixOS target, switch-to-configuration is a real script.
      # Verify it exists and is executable (unlike nixho where it's intercepted).
      target.succeed("test -x ${systemPath}/bin/switch-to-configuration")
      print("switch-to-configuration is executable on reference target")
    '';
  }
