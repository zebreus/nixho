{
  description = "nixho – NixOS deployment and provisioning tool";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    crane.url = "github:ipetkov/crane";

    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
      rust-overlay,
      ...
    }:
    let
      supportedSystems = [ "x86_64-linux" ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs supportedSystems (
          system:
          f {
            inherit system;
            pkgs = import nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            };
          }
        );
    in
    {
      packages = forAllSystems (
        { pkgs, ... }:
        let
          rustToolchain = pkgs.rust-bin.stable.latest.default;
          craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
          src = craneLib.cleanCargoSource ./.;
          commonArgs = {
            inherit src;
            strictDeps = true;
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.libvirt ];
          };
          cargoArtifacts = craneLib.buildDepsOnly commonArgs;
          app = craneLib.buildPackage (
            commonArgs
            // {
              inherit cargoArtifacts;
            }
          );
          devRustToolchain = pkgs.rust-bin.stable.latest.default.override {
            extensions = [
              "rust-src"
              "rust-analyzer"
            ];
          };
        in
        {
          default = pkgs.buildEnv {
            name = "nixho-dev";
            paths = [
              devRustToolchain
              pkgs.stdenv.cc
              pkgs.pkg-config
            ];
          };
          nixho = app;

          # Base NixOS qcow2 disk image for VM provisioning.
          # Built via make-disk-image with a minimal cloud-init-ready configuration.
          base-image =
            let
              config =
                (pkgs.nixos (
                  { modulesPath, ... }:
                  {
                    imports = [
                      (modulesPath + "/profiles/qemu-guest.nix")
                    ];
                    # Networking: enable DHCP on all interfaces so the VM
                    # gets an address from libvirt's dnsmasq on virbr0.
                    networking.useDHCP = true;
                    networking.firewall.enable = false;
                    # Force-load virtio network modules so DHCP works reliably
                    # in nested virtualisation (udev detection can be flaky).
                    # Also load AHCI for the SATA cdrom (cloud-init ISO on q35),
                    # sr_mod for cdrom device support, and isofs for ISO filesystem.
                    boot.initrd.kernelModules = [
                      "virtio_net"
                      "virtio_pci"
                      "ahci"
                      "sr_mod"
                      "isofs"
                    ];

                    services.openssh.enable = true;
                    services.openssh.settings.PermitRootLogin = "yes";
                    services.openssh.settings.PermitEmptyPasswords = "yes";
                    users.users.root.initialPassword = "";
                    security.pam.services.sshd.allowNullPassword = true;
                    # Also allow root SSH by authorized_keys from cloud-init ISO
                    users.users.root.openssh.authorizedKeys.keys = [ ];

                    # Oneshot service that mounts the cloud-init ISO and runs the
                    # nixho-ipv6.sh script (if present) to assign the allocated
                    # IPv6 address to the VM's network interface.
                    systemd.services.nixho-ipv6 = {
                      description = "Configure IPv6 and SSH keys from nixho cloud-init ISO";
                      wantedBy = [ "multi-user.target" ];
                      after = [
                        "local-fs.target"
                        "network.target"
                      ];
                      serviceConfig = {
                        Type = "oneshot";
                        RemainAfterExit = true;
                        StandardOutput = "journal+console";
                        StandardError = "journal+console";
                      };
                      path = [
                        pkgs.util-linux
                        pkgs.iproute2
                        pkgs.coreutils
                        pkgs.openssh
                        pkgs.systemd
                        pkgs.gawk
                        pkgs.gnugrep
                        pkgs.bash
                      ];
                      script = ''
                        set -x
                        MOUNT_DIR=/mnt/cidata
                        mkdir -p "$MOUNT_DIR"
                        # Wait for udev to settle so block devices are available
                        udevadm settle --timeout=30 || true
                        # List block devices for debugging
                        ls -la /dev/sr* /dev/sd* /dev/cdrom 2>&1 || true
                        blkid 2>&1 || true
                        # Try to find and mount the cloud-init ISO (cidata volume)
                        MOUNTED=0
                        for dev in /dev/sr0 /dev/sda /dev/cdrom; do
                          echo "nixho-ipv6: trying $dev"
                          if [ -b "$dev" ] && mount -o ro "$dev" "$MOUNT_DIR" 2>&1; then
                            MOUNTED=1
                            echo "nixho-ipv6: mounted $dev"
                            break
                          fi
                        done
                        if [ "$MOUNTED" -eq 0 ]; then
                          # Try by volume label
                          CIDEV=$(blkid -t LABEL=cidata -o device 2>/dev/null | head -1)
                          if [ -n "$CIDEV" ] && mount -o ro "$CIDEV" "$MOUNT_DIR" 2>&1; then
                            MOUNTED=1
                            echo "nixho-ipv6: mounted $CIDEV (by label)"
                          fi
                        fi
                        if [ "$MOUNTED" -eq 0 ]; then
                          echo "nixho-ipv6: no cloud-init ISO found, skipping"
                          exit 0
                        fi
                        ls -la "$MOUNT_DIR/" 2>&1 || true
                        if [ -f "$MOUNT_DIR/nixho-ipv6.sh" ]; then
                          echo "nixho-ipv6: running IPv6 setup script"
                          bash "$MOUNT_DIR/nixho-ipv6.sh" || echo "nixho-ipv6: IPv6 script failed with $?"
                        else
                          echo "nixho-ipv6: no nixho-ipv6.sh on ISO, skipping"
                        fi
                        # Install authorized keys for the outer server to SSH in
                        if [ -f "$MOUNT_DIR/authorized_keys" ]; then
                          echo "nixho-ipv6: installing authorized_keys"
                          mkdir -p /root/.ssh
                          chmod 700 /root/.ssh
                          cat "$MOUNT_DIR/authorized_keys" >> /root/.ssh/authorized_keys
                          chmod 600 /root/.ssh/authorized_keys
                        fi
                        umount "$MOUNT_DIR" 2>/dev/null || true
                      '';
                    };

                    fileSystems."/" = {
                      device = "/dev/vda1";
                      fsType = "ext4";
                    };
                    boot.loader.grub.device = "/dev/vda";
                    boot.kernelParams = [ "console=ttyS0" ];
                    system.stateVersion = "25.05";
                  }
                )).config;
            in
            import "${pkgs.path}/nixos/lib/make-disk-image.nix" {
              inherit pkgs config;
              lib = pkgs.lib;
              diskSize = "auto";
              format = "qcow2";
            };
        }
      );

      checks = forAllSystems (
        {
          system,
          pkgs,
        }:
        let
          rustToolchain = pkgs.rust-bin.stable.latest.default;
          craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
          src = craneLib.cleanCargoSource ./.;
          commonArgs = {
            inherit src;
            strictDeps = true;
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ ];
          };
          cargoArtifacts = craneLib.buildDepsOnly commonArgs;
        in
        {
          clippy = craneLib.cargoClippy (
            commonArgs
            // {
              inherit cargoArtifacts;
              cargoClippyExtraArgs = "--all-targets -- --deny warnings";
            }
          );

          tests = craneLib.cargoTest (
            commonArgs
            // {
              inherit cargoArtifacts;
            }
          );

          fmt = craneLib.cargoFmt {
            inherit src;
          };

          vm-test = import ./nix/vm-test-resolver.nix { inherit self system; };
          vm-test-ssh = import ./nix/vm-test-ssh.nix { inherit self system; };
          vm-test-rebuild-nixho = import ./nix/vm-test-rebuild-nixho.nix { inherit self system; };
          vm-test-rebuild-reference = import ./nix/vm-test-rebuild-reference.nix { inherit self system; };
          vm-test-rebuild-unmapped = import ./nix/vm-test-rebuild-unmapped.nix { inherit self system; };
          vm-test-rebuild-substituter = import ./nix/vm-test-rebuild-substituter.nix { inherit self system; };
          vm-test-deploy-vm = import ./nix/vm-test-deploy-vm.nix { inherit self system; };
          vm-test-ipv6-routing = import ./nix/vm-test-ipv6-routing.nix { inherit self system; };
          vm-test-streaming = import ./nix/vm-test-streaming.nix { inherit self system; };
        }
      );

      overlays.default = final: prev: {
        nixho = self.packages.${prev.stdenv.hostPlatform.system}.nixho;
      };

      nixosModules.default = import ./nix/module.nix;

      devShells = forAllSystems (
        { pkgs, ... }:
        let
          rustToolchain = pkgs.rust-bin.stable.latest.default.override {
            extensions = [
              "rust-src"
              "rust-analyzer"
            ];
          };
        in
        {
          default = pkgs.mkShell {
            buildInputs = [
              rustToolchain
              pkgs.pkg-config
            ];
          };
        }
      );
    };
}
