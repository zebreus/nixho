flake: {
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.services.nixho;
in {
  options.services.nixho = {
    enable = lib.mkEnableOption "nixho HTTP service";

    port = lib.mkOption {
      type = lib.types.port;
      default = 8080;
      description = "Port the nixho HTTP server listens on.";
    };
  };

  config = lib.mkIf cfg.enable {
    systemd.services.nixho = {
      description = "nixho HTTP greeting service";
      wantedBy = ["multi-user.target"];
      after = ["network.target"];

      serviceConfig = {
        ExecStart = "${flake.packages.${pkgs.system}.default}/bin/nixho --port ${toString cfg.port}";
        DynamicUser = true;
        Restart = "on-failure";
      };
    };
  };
}
