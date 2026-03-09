{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.nixho;
in
{
  options.services.nixho = {
    enable = lib.mkEnableOption "nixho DNS and SSH service";

    zone = lib.mkOption {
      type = lib.types.str;
      default = "nixho.st";
      description = "DNS zone name served by nixho.";
    };

    ipv6Prefix = lib.mkOption {
      type = lib.types.str;
      description = "IPv6 prefix in CIDR notation for automatic /96 address allocation (e.g. fd00:1::/64 or 2001:db8:abcd::/48).";
    };

    listenAddress = lib.mkOption {
      type = lib.types.str;
      default = "::";
      description = "Address the DNS server listens on.";
    };

    dnsPort = lib.mkOption {
      type = lib.types.port;
      default = 53;
      description = "Port the DNS server listens on.";
    };

    sshPort = lib.mkOption {
      type = lib.types.port;
      default = 22;
      description = "Port the SSH server listens on.";
    };

    sshListenAddress = lib.mkOption {
      type = lib.types.str;
      default = "::";
      description = "Address the SSH server listens on.";
    };

    dataDir = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/nixho";
      description = "Directory for the nixho SQLite database.";
    };

    libvirtUri = lib.mkOption {
      type = lib.types.str;
      default = "qemu:///system";
      description = "Libvirt connection URI.";
    };

    baseImage = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = "Path to the base NixOS qcow2 image for VM provisioning.";
    };

    vmMemoryKiB = lib.mkOption {
      type = lib.types.int;
      default = 1048576;
      description = "Memory for each provisioned VM in KiB (default: 1 GiB).";
    };

    vmVcpus = lib.mkOption {
      type = lib.types.int;
      default = 1;
      description = "Number of vCPUs for each provisioned VM.";
    };

    uplinkInterface = lib.mkOption {
      type = lib.types.str;
      default = "eth1";
      description = "Network interface for proxy NDP (external-facing uplink). Inner VMs are made reachable to external hosts via proxy NDP entries on this interface.";
    };
  };

  config = lib.mkIf cfg.enable {
    virtualisation.libvirtd = lib.mkIf (cfg.baseImage != null) {
      enable = true;
      onShutdown = "shutdown";
      nss.enable = true;
    };

    # Enable IPv6 forwarding and proxy NDP when VM provisioning is active.
    # This allows the outer host to forward traffic for allocated /96 blocks
    # to inner VMs on virbr0.
    # Also ensure IPv6 is not disabled by default on new interfaces (like virbr0),
    # which the kernel might create with IPv6 disabled.
    boot.kernel.sysctl = lib.mkIf (cfg.baseImage != null) {
      "net.ipv6.conf.all.forwarding" = 1;
      "net.ipv6.conf.all.proxy_ndp" = 1;
      "net.ipv6.conf.default.disable_ipv6" = 0;
    };

    systemd.services.nixho = {
      description = "nixho DNS and SSH server";
      wantedBy = [ "multi-user.target" ];
      after = [ "network.target" ] ++ lib.optionals (cfg.baseImage != null) [ "libvirtd.service" ];
      requires = lib.optionals (cfg.baseImage != null) [ "libvirtd.service" ];

      # Ensure the libvirt default NAT network is running with DHCP but
      # without dnsmasq DNS (which would conflict with nixho on port 53).
      # We (re)define the default network from a custom XML that sets
      # dns enable='no', keeping only the DHCP server on virbr0.
      preStart = lib.mkIf (cfg.baseImage != null) ''
        NETXML=$(mktemp)
        cat > "$NETXML" <<'EOF'
        <network>
          <name>default</name>
          <forward mode='nat'/>
          <bridge name='virbr0' stp='on' delay='0'/>
          <dns enable='no'/>
          <ip address='192.168.122.1' netmask='255.255.255.0'>
            <dhcp>
              <range start='192.168.122.2' end='192.168.122.254'/>
            </dhcp>
          </ip>
        </network>
        EOF
        # Tear down the existing default network (if any) and redefine it
        ${pkgs.libvirt}/bin/virsh net-destroy default 2>/dev/null || true
        ${pkgs.libvirt}/bin/virsh net-undefine default 2>/dev/null || true
        ${pkgs.libvirt}/bin/virsh net-define "$NETXML"
        ${pkgs.libvirt}/bin/virsh net-start default 2>/dev/null || true
        ${pkgs.libvirt}/bin/virsh net-autostart default 2>/dev/null || true
        rm -f "$NETXML"
        # Ensure IPv6 is enabled on virbr0 (libvirt may create it with IPv6 disabled).
        # Toggle disable_ipv6 to force the kernel to re-initialise the IPv6 stack
        # on the interface (a single 0-write may not suffice if IPv6 was never active).
        ${pkgs.procps}/bin/sysctl -w net.ipv6.conf.virbr0.disable_ipv6=1 2>/dev/null || true
        ${pkgs.procps}/bin/sysctl -w net.ipv6.conf.virbr0.disable_ipv6=0 2>/dev/null || true
        sleep 1
      '';

      environment = {
        NIXHO_DB = "${cfg.dataDir}/nixho.db";
        NIXHO_DNS_ZONE = cfg.zone;
        NIXHO_DNS_PREFIX = cfg.ipv6Prefix;
        NIXHO_DNS_LISTEN = cfg.listenAddress;
        NIXHO_DNS_PORT = toString cfg.dnsPort;
        NIXHO_SSH_LISTEN = cfg.sshListenAddress;
        NIXHO_SSH_PORT = toString cfg.sshPort;
        NIXHO_LIBVIRT_URI = cfg.libvirtUri;
        NIXHO_VM_MEMORY_KIB = toString cfg.vmMemoryKiB;
        NIXHO_VM_VCPUS = toString cfg.vmVcpus;
        NIXHO_UPLINK_IFACE = cfg.uplinkInterface;
      }
      // lib.optionalAttrs (cfg.baseImage != null) {
        NIXHO_BASE_IMAGE = "${toString cfg.baseImage}/nixos.qcow2";
      };

      path = lib.optionals (cfg.baseImage != null) [
        pkgs.qemu
        pkgs.libvirt
        pkgs.cdrkit
        pkgs.openssh
        pkgs.nix
        pkgs.iproute2
        pkgs.procps
        pkgs.iptables
        pkgs.sshpass
      ];

      serviceConfig = {
        ExecStart = "${pkgs.nixho}/bin/nixho";
        StateDirectory = "nixho";
        Restart = "on-failure";
      };
    };

    networking.firewall = {
      allowedUDPPorts = [ cfg.dnsPort ];
      allowedTCPPorts = [
        cfg.dnsPort
        cfg.sshPort
      ];
    }
    // lib.optionalAttrs (cfg.baseImage != null) {
      # Trust virbr0 so inner VMs can communicate freely (DHCP, SSH, etc.)
      trustedInterfaces = [ "virbr0" ];
      # Allow forwarded IPv6 traffic between the uplink and virbr0.
      # Without this, the default NixOS firewall drops forwarded packets.
      extraCommands = ''
        ip6tables -I FORWARD -o virbr0 -j ACCEPT 2>/dev/null || true
        ip6tables -I FORWARD -i virbr0 -j ACCEPT 2>/dev/null || true
      '';
      extraStopCommands = ''
        ip6tables -D FORWARD -o virbr0 -j ACCEPT 2>/dev/null || true
        ip6tables -D FORWARD -i virbr0 -j ACCEPT 2>/dev/null || true
      '';
    };
  };
}
