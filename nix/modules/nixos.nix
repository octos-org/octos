{ config, lib, ... }:
let
  cfg = config.programs.octos;
  serviceCfg = cfg.service;
in
{
  config = lib.mkIf cfg.enable {

    systemd.tmpfiles.rules = lib.mkIf serviceCfg.enable [
      "d ${serviceCfg.dataDir} 0770 root root -"
    ];

    systemd.services.octos-serve = lib.mkIf serviceCfg.enable {
      script = ''
        exec ${cfg.package}/bin/octos serve \
          --port ${toString serviceCfg.port} \
          --host ${lib.escapeShellArg serviceCfg.host} \
          --data-dir ${lib.escapeShellArg serviceCfg.dataDir} \
          --admin-token ${lib.escapeShellArg serviceCfg.adminToken}
      '';

      environment = {
        OCTOS_DATA_DIR = serviceCfg.dataDir;
      };

      serviceConfig = {
        RestartSec = 5;
        Restart = "on-failure";
        WorkingDirectory = serviceCfg.dataDir;
        StandardOutput = "journal";
        StandardError = "journal";
      };

      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      wantedBy = [ "multi-user.target" ];
      description = "octos serve";
    };

  };
}
