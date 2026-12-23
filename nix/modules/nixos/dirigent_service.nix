packages:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.dirigent;
  toml = pkgs.formats.toml { };
  configDir = "%h/.config/dirigent";
  replaceWithLink = path: target: "L+ ${path} - - - - ${target}";
in
{
  options.services.dirigent = {
    enable = lib.mkEnableOption "Dirigent's service for a user, which makes this machine a remote host";
    package = lib.mkOption {
      type = lib.types.package;
      default = packages.dirigent_service;
      description = "The dirigent_service package.";
    };
    user = lib.mkOption {
      type = lib.types.str;
      example = "alice";
      description = ''
        Whose service it is (one of `users.users`): its agents work in their projects, with their
        files and tools. It runs in their systemd user manager (`systemctl --user status dirigent`),
        which lingers so that it starts with the machine.
      '';
    };
    settings = lib.mkOption {
      type = lib.types.nullOr toml.type;
      default = null;
      example = {
        compaction.reserve = 20000;
        mcp.github = {
          url = "https://api.githubcopilot.com/mcp/";
          headers.Authorization = ''!echo "Bearer $(cat /run/agenix/github-token)"'';
        };
      };
      description = ''
        {file}`agent.toml` (compaction, MCP servers; `dirigent_agent/src/config.rs`). `null` leaves
        it to Settings. Set, it deletes the file and links one in the store in its place, which
        Settings can't change: a save there fails, naming the link. The store is world-readable: for a key, name
        a command that prints it (`!cat /run/agenix/token`) or an environment variable (`''${TOKEN}`).
      '';
    };
    instructions = lib.mkOption {
      type = lib.types.nullOr lib.types.lines;
      default = null;
      description = "{file}`AGENTS.md`, the user's instructions in every thread's system prompt, in the place of the file there. `null` leaves the file as it is.";
    };
    skills = lib.mkOption {
      type = lib.types.attrsOf lib.types.path;
      default = { };
      example = lib.literalExpression "{ ship = ./skills/ship; }";
      description = "Skills by name, each a directory with its {file}`SKILL.md`, linked into {file}`skills/` beside the user's own. A skill of the user's by the same name is deleted.";
    };
    proxyFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      example = "/run/agenix/dirigent-proxy";
      description = ''
        A {file}`proxy.json` outside the store, readable by `user`, as sops-nix and agenix make
        them: `{"url": …, "api_key": …, "management_key": …}` (the last for Usage only). It holds
        the keys of every account behind the proxy. The file there is deleted for the link. `null`
        leaves it to Settings › Proxy, which can't change or remove a linked one.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.proxyFile == null || !lib.hasPrefix builtins.storeDir (toString cfg.proxyFile);
        message = "services.dirigent.proxyFile is in the nix store, which anyone can read: give the path of a secret (sops-nix, agenix).";
      }
      {
        assertion = !(cfg.settings ? proxy);
        message = "services.dirigent.settings has a proxy, which agent.toml no longer holds: give its keys in proxyFile.";
      }
    ];

    environment.systemPackages = [ cfg.package ];

    users.users.${cfg.user}.linger = true;

    systemd.user.tmpfiles.users.${cfg.user}.rules =
      lib.optional (cfg.settings != null) (
        replaceWithLink "${configDir}/agent.toml" (toml.generate "agent.toml" cfg.settings)
      )
      ++ lib.optional (cfg.instructions != null) (
        replaceWithLink "${configDir}/AGENTS.md" (pkgs.writeText "AGENTS.md" cfg.instructions)
      )
      ++ lib.mapAttrsToList (name: dir: replaceWithLink "${configDir}/skills/${name}" dir) cfg.skills
      # `toString`: a path's own, not a copy of the file in the store.
      ++ lib.optional (cfg.proxyFile != null) (
        replaceWithLink "%h/.local/share/dirigent/proxy.json" (toString cfg.proxyFile)
      );

    systemd.user.services.dirigent = {
      description = "Dirigent service";
      wantedBy = [ "default.target" ];
      unitConfig.ConditionUser = cfg.user;
      restartIfChanged = false;
      # Through the login shell, as install.sh's unit: what agents run finds what the user's
      # profile puts on PATH. Without the marks a graphical session leaves in the manager's
      # environment, which tell the profile it ran already.
      script = ''
        unset __NIXOS_SET_ENVIRONMENT_DONE __HM_SESS_VARS_SOURCED
        exec "''${SHELL:-/bin/sh}" -l -c 'exec ${lib.getExe cfg.package}'
      '';
      serviceConfig = {
        Restart = "on-failure";
        RestartSec = 5;
        # By systemd's default (stop), a process the kernel kills for lack of memory stops the
        # whole unit.
        OOMPolicy = "continue";
        # Only then does systemd leave the unit's cgroups to the service, which makes one per command.
        Delegate = true;
      };
    };
  };
}
