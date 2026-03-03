# Minimal NixOS configuration shared by VM rebuild tests.
# Used for nix copy / deployment exercises.
pkgs:
  pkgs.nixos {
    system.stateVersion = "24.11";
    fileSystems."/" = {
      device = "/dev/vda";
      fsType = "ext4";
    };
    boot.loader.grub.device = "/dev/vda";
  }
