{
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.services.nixho;
in {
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
  };

  config = lib.mkIf cfg.enable {
    systemd.services.nixho = {
      description = "nixho DNS and SSH server";
      wantedBy = ["multi-user.target"];
      after = ["network.target"];

      environment = {
        NIXHO_DB = "${cfg.dataDir}/nixho.db";
        NIXHO_DNS_ZONE = cfg.zone;
        NIXHO_DNS_PREFIX = cfg.ipv6Prefix;
        NIXHO_DNS_LISTEN = cfg.listenAddress;
        NIXHO_DNS_PORT = toString cfg.dnsPort;
        NIXHO_SSH_LISTEN = cfg.sshListenAddress;
        NIXHO_SSH_PORT = toString cfg.sshPort;
      };

      serviceConfig = {
        ExecStart = "${pkgs.nixho}/bin/nixho";
        StateDirectory = "nixho";
        Restart = "on-failure";
      };
    };

    networking.firewall = {
      allowedUDPPorts = [cfg.dnsPort];
      allowedTCPPorts = [cfg.dnsPort cfg.sshPort];
    };
  };
}
