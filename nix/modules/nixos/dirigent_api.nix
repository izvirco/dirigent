packages:
{ config, lib, ... }:
let
  cfg = config.services.dirigent-api;
  str =
    description:
    lib.mkOption {
      type = lib.types.str;
      inherit description;
    };
in
{
  options.services.dirigent-api = {
    enable = lib.mkEnableOption "the Dirigent update api";
    package = lib.mkOption {
      type = lib.types.package;
      default = packages.dirigent_api;
      description = "The dirigent_api package.";
    };
    bind = lib.mkOption {
      type = lib.types.str;
      default = "127.0.0.1:7790";
      description = "Address to listen on (`DIRIGENT_API_BIND`).";
    };
    s3 = {
      endpoint = str "The bucket's S3 endpoint, e.g. `https://fsn1.your-objectstorage.com`.";
      region = str "The bucket's region, e.g. `fsn1`.";
      bucket = str "The bucket's name.";
    };
    url = lib.mkOption {
      type = lib.types.str;
      default = "https://dirigent.sebba.dev";
      description = "Where the api is reached (`DIRIGENT_API_URL`): the audience of the forge tokens the leaderboard takes.";
    };
    leaderboard = {
      forgeUrl = lib.mkOption {
        type = lib.types.str;
        default = "https://forge.sebba.dev";
        description = "The forge players sign in with (`FORGE_URL`).";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    systemd.services.dirigent-api = {
      description = "Dirigent update api";
      wantedBy = [ "multi-user.target" ];
      after = [ "network.target" ];
      environment = {
        DIRIGENT_API_BIND = cfg.bind;
        DIRIGENT_API_URL = cfg.url;
        DIRIGENT_API_DB = "/var/lib/dirigent-api/leaderboard.db";
        FORGE_URL = cfg.leaderboard.forgeUrl;
        S3_ENDPOINT = cfg.s3.endpoint;
        S3_REGION = cfg.s3.region;
        S3_BUCKET = cfg.s3.bucket;
      };
      serviceConfig = {
        ExecStart = "${lib.getExe cfg.package} serve";
        DynamicUser = true;
        StateDirectory = "dirigent-api";
        Restart = "on-failure";
      };
    };
  };
}
