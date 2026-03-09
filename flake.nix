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
          # Built via make-disk-image with a minimal configuration.
          # Network config is applied at boot by the nixho-net oneshot service
          # that reads the cloud-init ISO (static IPv4 + IPv6 via tap device).
          base-image =
            let
              config =
                (pkgs.nixos (
                  { modulesPath, ... }:
                  {
                    imports = [
                      (modulesPath + "/profiles/qemu-guest.nix")
                    ];
                    # No DHCP — all network config comes from the cloud-init
                    # ISO written by nixho during provisioning. The nixho-net
                    # oneshot service below applies static IPv4 + IPv6 addresses
                    # and link-local gateways on the VM's sole tap interface.
                    networking.useDHCP = false;
                    networking.firewall.enable = false;
                    # Force-load virtio network modules so the NIC is available
                    # at early boot. Also load AHCI/sr_mod/isofs for the
                    # cloud-init SATA cdrom on q35.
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
                    # nixho-ipv6.sh script (if present) to assign static IPv4
                    # and IPv6 addresses to the VM's tap network interface.
                    systemd.services.nixho-net = {
                      description = "Configure network and SSH keys from nixho cloud-init ISO";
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
                          echo "nixho-net: trying $dev"
                          if [ -b "$dev" ] && mount -o ro "$dev" "$MOUNT_DIR" 2>&1; then
                            MOUNTED=1
                            echo "nixho-net: mounted $dev"
                            break
                          fi
                        done
                        if [ "$MOUNTED" -eq 0 ]; then
                          # Try by volume label
                          CIDEV=$(blkid -t LABEL=cidata -o device 2>/dev/null | head -1)
                          if [ -n "$CIDEV" ] && mount -o ro "$CIDEV" "$MOUNT_DIR" 2>&1; then
                            MOUNTED=1
                            echo "nixho-net: mounted $CIDEV (by label)"
                          fi
                        fi
                        if [ "$MOUNTED" -eq 0 ]; then
                          echo "nixho-net: no cloud-init ISO found, skipping"
                          exit 0
                        fi
                        ls -la "$MOUNT_DIR/" 2>&1 || true
                        if [ -f "$MOUNT_DIR/nixho-ipv6.sh" ]; then
                          echo "nixho-net: running network setup script"
                          bash "$MOUNT_DIR/nixho-ipv6.sh" || echo "nixho-net: network script failed with $?"
                        else
                          echo "nixho-net: no nixho-ipv6.sh on ISO, skipping"
                        fi
                        # Install authorized keys for the outer server to SSH in
                        if [ -f "$MOUNT_DIR/authorized_keys" ]; then
                          echo "nixho-net: installing authorized_keys"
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
          vm-test-internal-prefix = import ./nix/vm-test-internal-prefix.nix { inherit self system; };
          vm-test-streaming = import ./nix/vm-test-streaming.nix { inherit self system; };
        }
      );

      overlays.default = final: prev: {
        nixho = self.packages.${prev.stdenv.hostPlatform.system}.nixho;
      };

      nixosModules.default = import ./nix/module.nix;

      # Interactive test VM — build and run with:
      #   nix build .#nixosConfigurations.test-vm.config.system.build.vm
      #   sudo QEMU_OPTS='-serial telnet:localhost:4321,server,nowait' ./result/bin/run-nixos-vm
      nixosConfigurations.test-vm =
        let
          # The routed prefix used for customer VMs
          prefix = "fd23:1239:2912::";
          prefix_len = 64;
          # gateway ipv6
          host_v6_address = "fd12:3456:7890::1";
          # nixho VM ipv6
          nixho_v6_address = "fd12:3456:7890::2";
          # gateway ipv4
          host_v4_address = "10.219.111.92";
          # nixho host ipv4
          nixho_v4_address = "10.219.111.93";
        in
        nixpkgs.lib.nixosSystem {
          system = "x86_64-linux";
          modules = [
            self.nixosModules.default
            { nixpkgs.overlays = [ self.overlays.default ]; }
            (
              { pkgs, modulesPath, ... }:
              {
                imports = [
                  (modulesPath + "/profiles/qemu-guest.nix")
                ];

                # VM settings applied when building the run-*-vm script
                virtualisation.vmVariant = {
                  virtualisation = {
                    cores = 4;
                    memorySize = 8192;
                    diskSize = 20480;
                    qemu.options = [
                      "-cpu"
                      "host"
                      "-enable-kvm"
                    ];
                    qemu.networkingOptions =
                      let
                        up-script = pkgs.writeScript "setup-network" ''
                          #!/usr/bin/env bash
                          set -ex

                          TAP_IF="$1"

                          # Assign IP to host side
                          ip addr add ${host_v4_address}/24 dev "$TAP_IF"
                          ip -6 addr add ${host_v6_address}/64 dev "$TAP_IF"

                          # Bring interface up
                          ip link set "$TAP_IF" up

                          # Route the customer prefix via the VM's address (not on-link).
                          # Using "via" avoids NDP for every customer address — the host
                          # only needs to resolve the VM's own eth0 address once.
                          ip -6 r a ${prefix}/${toString prefix_len} via ${nixho_v6_address} dev "$TAP_IF"
                        '';
                      in
                      pkgs.lib.mkForce [
                        "-net nic,netdev=nixhonet0,model=virtio"
                        "-netdev tap,id=nixhonet0,script=${up-script},downscript=no,ifname=nixho-test-vm0"
                      ];
                  };
                };

                services.nixho = {
                  enable = true;
                  ipv6Prefix = prefix;
                  ipv6PrefixLen = prefix_len;
                  ipv6PrefixCustomerLen = 96;
                  ipv4Prefix = "10.87.0.0";
                  ipv4PrefixLen = 16;
                  ipv4PrefixCustomerLen = 28;
                  sshPort = 22;
                  dnsPort = 53;
                  baseImage = self.packages.x86_64-linux.base-image;
                  vmMemoryKiB = 1048576;
                  vmVcpus = 2;
                };

                # Setup networking
                networking = {
                  defaultGateway = host_v4_address;
                  defaultGateway6 = host_v6_address;
                  interfaces = {
                    eth0 = {
                      ipv4 = {
                        addresses = [
                          {
                            address = nixho_v4_address;
                            prefixLength = 24;
                          }
                        ];
                      };
                      ipv6 = {
                        addresses = [
                          {
                            address = nixho_v6_address;
                            prefixLength = 64;
                          }
                        ];
                      };
                    };
                    # Route the customer prefix to loopback inside the VM by default so nixho can listen on it
                    # When VMs are spawned they should get more specific routes with their allocated addresses which will take precedence over this one
                    lo = {
                      ipv6.routes = [
                        {
                          address = "${prefix}";
                          prefixLength = 64;
                          type = "local";
                        }
                      ];
                    };
                  };
                };

                # Nix flakes support for nixos-rebuild
                nix.settings.experimental-features = [
                  "nix-command"
                  "flakes"
                ];

                # Quality-of-life for interactive use
                environment.systemPackages = with pkgs; [
                  sqlite
                  libvirt
                  vim
                  htop
                  dnsutils
                  iproute2
                  openssh
                  sshpass
                ];

                # networking.firewall.trustedInterfaces = [ "virbr0" ];

                # Permit root login for easy testing
                services.openssh.enable = true;
                services.openssh.settings.PermitRootLogin = "yes";
                services.openssh.ports = [ 2222 ];
                users.users.root.initialPassword = "root";

                # These are required for the top-level NixOS evaluation to pass
                # assertions, but are overridden by virtualisation.vmVariant when
                # building the actual VM.
                fileSystems."/" = {
                  device = "/dev/vda";
                  fsType = "ext4";
                };
                boot.loader.grub.device = "/dev/vda";

                system.stateVersion = "25.05";
              }
            )
          ];
        };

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
