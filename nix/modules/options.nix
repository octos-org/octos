selfPackages:

{
  lib,
  config,
  ...
}:

let
  inherit (lib)
    mkEnableOption
    mkIf
    mkOption
    mkPackageOption
    types
    ;

  inherit (types)
    int
    str
    submodule
    ;

  cfg = config.programs.octos;
in

{
  options = {
    programs.octos = {
      enable = mkEnableOption "octos CLI";

      package = mkPackageOption selfPackages "octos" { };

      service = mkOption {
        type = submodule {
          options = {
            enable = mkEnableOption "octos serve";
            port = mkOption {
              type = int;
              default = 8080;
              description = "Port to listen on";
            };
            host = mkOption {
              type = str;
              default = "127.0.0.1";
              description = "Host to bind to";
            };
            dataDir = mkOption {
              type = str;
              default = "/var/lib/octos";
              description = "octos data directory";
            };
            adminToken = mkOption {
              type = str;
              description = "Admin token for dashboard access (required)";
            };
          };
        };
        default = { };
        description = "octos serve daemon configuration";
      };
    };
  };

  config = mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
  };
}
