{
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs?ref=nixos-unstable";
    rust = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust,
      ...
    }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      inherit (nixpkgs) lib;
      dirigentFor = pkgs: pkgs.callPackage ./nix/dirigent.nix { rust-bin = rust.lib.mkRustBin { } pkgs; };
      packagesFor =
        pkgs:
        lib.packagesFromDirectoryRecursive {
          callPackage = pkgs.newScope { dirigent = dirigentFor pkgs; };
          directory = ./nix/packages;
        };
      dirigent = dirigentFor pkgs;
    in
    {
      overlays.default = final: _prev: packagesFor final;

      packages.${system} = packagesFor pkgs // {
        default = self.packages.${system}.dirigent_desktop;
      };

      apps.${system} = lib.mapAttrs (_: package: {
        type = "app";
        program = lib.getExe package;
        meta = { inherit (package.meta) description; };
      }) self.packages.${system};

      nixosModules.dirigent_api =
        { config, ... }:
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
              default = self.packages.${system}.dirigent_api;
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
        };

      devShells.${system} = {
        default = pkgs.mkShell {
          packages = [
            dirigent.toolchain
            pkgs.nodejs
            pkgs.oxlint
            pkgs.oxfmt
            pkgs.pkg-config
            pkgs.cmake
            pkgs.python3 # stylo's build script runs it (blitz-dom)
            pkgs.sccache
            dirigent.cuaDriver
            pkgs.sway-unwrapped
            pkgs.wtype
            pkgs.imagemagick
            (pkgs.lib.getBin pkgs.sqlite)
            pkgs.util-linux
            pkgs.iproute2
            pkgs.procps
          ]
          ++ dirigent.gpuiLibs;

          env = {
            RUST_SRC_PATH = "${dirigent.toolchain}/lib/rustlib/src/rust/library";
            RUSTC_WRAPPER = "sccache";
            SCCACHE_CACHE_SIZE = "50G";
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath dirigent.gpuiLibs;
            # Software Vulkan (lavapipe): a private screen has no GPU presentation.
            DIRIGENT_UI_VK_ICD = "${pkgs.mesa}/share/vulkan/icd.d/lvp_icd.x86_64.json";
            DIRIGENT_LILEX_DIR = dirigent.lilexDir;
            DIRIGENT_DEV_SHELL = "1";
          };

          # sccache's server listens on one TCP port for the whole machine by default, so a second
          # user's builds reach the first user's server, which compiles as that user and can't read
          # their files. A hook because `env` is static; the mkdir because sccache won't create the
          # directory.
          shellHook = ''
            mkdir -p ~/.cache
            export SCCACHE_SERVER_UDS=~/.cache/sccache.sock
          '';
        };

        windows = pkgs.mkShell {
          packages = [
            (dirigent.toolchain.override { targets = [ "x86_64-pc-windows-gnu" ]; })
            pkgs.pkgsCross.mingwW64.stdenv.cc
            pkgs.python3 # stylo's build script runs it (blitz-dom)
          ];
          env.DIRIGENT_LILEX_DIR = dirigent.lilexDir;
        };
      };
    };
}
