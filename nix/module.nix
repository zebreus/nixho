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

    ipv4HostAddress = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "The host's own public IPv4 address (used for DNS zone apex A record).";
    };

    ipv6HostAddress = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "The host's own public IPv6 address (used for DNS zone apex AAAA record).";
    };

    ipv6Prefix = lib.mkOption {
      type = lib.types.str;
      description = "IPv6 prefix address for automatic customer address allocation (e.g. 'fd00:1::' or '2001:db8:abcd::').";
    };

    ipv6PrefixLen = lib.mkOption {
      type = lib.types.int;
      description = "IPv6 prefix length (1–127). Defines the overall address pool.";
    };

    ipv6PrefixCustomerLen = lib.mkOption {
      type = lib.types.int;
      default = 96;
      description = "Per-customer IPv6 block length (e.g. 96 for /96 subnets). Must be greater than ipv6PrefixLen.";
    };

    ipv4Prefix = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "IPv4 prefix address for customer VM subnets (DNAT/SNAT), e.g. '10.87.0.0'.";
    };

    ipv4PrefixLen = lib.mkOption {
      type = lib.types.int;
      default = 16;
      description = "IPv4 prefix length (e.g. 16 for 10.87.0.0/16). Defines the overall address pool.";
    };

    ipv4PrefixCustomerLen = lib.mkOption {
      type = lib.types.int;
      default = 28;
      description = "IPv4 per-customer prefix length (e.g. 28 for /28 subnets). Each customer VM gets a subnet of this size.";
    };

    ipv4InternalPrefix = lib.mkOption {
      type = lib.types.str;
      default = "192.168.2.0";
      description = "Internal IPv4 prefix for host↔VM tap links. .1 = gateway (host), .2 = VM. Shared per-tap, isolated by point-to-point link.";
    };

    ipv4InternalPrefixLen = lib.mkOption {
      type = lib.types.int;
      default = 24;
      description = "Internal IPv4 prefix length (e.g. 24 for /24).";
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
      description = "Network interface for proxy NDP (external-facing uplink). Customer VMs are made reachable to external hosts via proxy NDP entries on this interface.";
    };
  };

  config = lib.mkIf cfg.enable {
    # libvirtd is still needed for QEMU domain management (virsh define/start/etc.)
    # but we do NOT use the libvirt default network — each customer VM gets its
    # own tap device (nxh<index>) managed by nixho directly.
    virtualisation.libvirtd = lib.mkIf (cfg.baseImage != null) {
      enable = true;
      onShutdown = "shutdown";
      nss.enable = true;
    };

    # Enable IPv6 forwarding and proxy NDP when VM provisioning is active.
    # Enable IPv4 forwarding for NATted customer VM traffic.
    boot.kernel.sysctl = lib.mkIf (cfg.baseImage != null) {
      "net.ipv6.conf.all.forwarding" = 1;
      "net.ipv6.conf.all.proxy_ndp" = 1;
      "net.ipv6.conf.default.disable_ipv6" = 0;
      "net.ipv4.ip_forward" = 1;
    };

    systemd.services.nixho = {
      description = "nixho DNS and SSH server";
      wantedBy = [ "multi-user.target" ];
      after = [ "network.target" ] ++ lib.optionals (cfg.baseImage != null) [ "libvirtd.service" ];
      requires = lib.optionals (cfg.baseImage != null) [ "libvirtd.service" ];

      environment = {
        NIXHO_DB = "${cfg.dataDir}/nixho.db";
        NIXHO_ZONE = cfg.zone;
        NIXHO_IPV6_PREFIX = cfg.ipv6Prefix;
        NIXHO_IPV6_PREFIX_LEN = toString cfg.ipv6PrefixLen;
        NIXHO_IPV6_PREFIX_CUSTOMER_LEN = toString cfg.ipv6PrefixCustomerLen;
        NIXHO_DNS_PORT = toString cfg.dnsPort;
        NIXHO_SSH_PORT = toString cfg.sshPort;
        NIXHO_LIBVIRT_URI = cfg.libvirtUri;
        NIXHO_VM_MEMORY_KIB = toString cfg.vmMemoryKiB;
        NIXHO_VM_VCPUS = toString cfg.vmVcpus;
        NIXHO_UPLINK_IFACE = cfg.uplinkInterface;
        NIXHO_IPV4_INTERNAL_PREFIX = cfg.ipv4InternalPrefix;
        NIXHO_IPV4_INTERNAL_PREFIX_LEN = toString cfg.ipv4InternalPrefixLen;
      }
      // lib.optionalAttrs (cfg.baseImage != null) {
        NIXHO_BASE_IMAGE = "${toString cfg.baseImage}/nixos.qcow2";
      }
      // lib.optionalAttrs (cfg.ipv4HostAddress != null) {
        NIXHO_IPV4_HOST_ADDRESS = cfg.ipv4HostAddress;
      }
      // lib.optionalAttrs (cfg.ipv6HostAddress != null) {
        NIXHO_IPV6_HOST_ADDRESS = cfg.ipv6HostAddress;
      }
      // lib.optionalAttrs (cfg.ipv4Prefix != null) {
        NIXHO_IPV4_PREFIX = cfg.ipv4Prefix;
        NIXHO_IPV4_PREFIX_LEN = toString cfg.ipv4PrefixLen;
        NIXHO_IPV4_PREFIX_CUSTOMER_LEN = toString cfg.ipv4PrefixCustomerLen;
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
        # CAP_NET_ADMIN is needed for creating tap devices, adding routes, etc.
        AmbientCapabilities = lib.mkIf (cfg.baseImage != null) [ "CAP_NET_ADMIN" ];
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
      # Allow forwarded traffic for customer VM tap devices (nxh*).
      # IPv6 is routed directly; IPv4 uses DNAT/SNAT.
      extraCommands = ''
        ip6tables -I FORWARD -i nxh+ -j ACCEPT 2>/dev/null || true
        ip6tables -I FORWARD -o nxh+ -j ACCEPT 2>/dev/null || true
        iptables -I FORWARD -i nxh+ -j ACCEPT 2>/dev/null || true
        iptables -I FORWARD -o nxh+ -j ACCEPT 2>/dev/null || true
      '';
      extraStopCommands = ''
        ip6tables -D FORWARD -i nxh+ -j ACCEPT 2>/dev/null || true
        ip6tables -D FORWARD -o nxh+ -j ACCEPT 2>/dev/null || true
        iptables -D FORWARD -i nxh+ -j ACCEPT 2>/dev/null || true
        iptables -D FORWARD -o nxh+ -j ACCEPT 2>/dev/null || true
      '';
    };
  };
}
