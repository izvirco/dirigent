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
      androidShell =
        extra:
        let
          android =
            (import nixpkgs {
              inherit system;
              config = {
                allowUnfree = true;
                android_sdk.accept_license = true;
              };
            }).androidenv.composeAndroidPackages
              (
                {
                  platformVersions = [ "36" ];
                  buildToolsVersions = [ "36.0.0" ];
                  includeNDK = true;
                }
                // extra
              );
          sdk = "${android.androidsdk}/libexec/android-sdk";
          llvm = "${sdk}/ndk-bundle/toolchains/llvm/prebuilt/linux-x86_64";
          triples = [
            "aarch64-linux-android"
            "x86_64-linux-android"
          ];
          envOf =
            triple:
            let
              name = lib.replaceStrings [ "-" ] [ "_" ] triple;
              clang = "${llvm}/bin/${triple}28-clang";
            in
            {
              "CC_${name}" = clang;
              "CXX_${name}" = "${clang}++";
              "AR_${name}" = "${llvm}/bin/llvm-ar";
              "CARGO_TARGET_${lib.toUpper name}_LINKER" = clang;
              "BINDGEN_EXTRA_CLANG_ARGS_${name}" = "--target=${triple}28 --sysroot=${llvm}/sysroot";
            };
        in
        pkgs.mkShell {
          packages = [
            (dirigent.toolchain.override { targets = triples; })
            android.androidsdk
            android.platform-tools
            pkgs.jdk21_headless
            pkgs.jq
            pkgs.zip
            pkgs.python3 # stylo's build script runs it (blitz-dom)
            pkgs.llvm
          ];
          env = lib.mergeAttrsList (map envOf triples) // {
            ANDROID_HOME = sdk;
            # For rquickjs' bindgen. Without CLANG_PATH it takes the headers of any clang on PATH, such
            # as a GitHub runner's, and the stdint.h of two clangs hide Android's from each other.
            LIBCLANG_PATH = "${llvm}/lib";
            CLANG_PATH = "${llvm}/bin/clang";
            DIRIGENT_LILEX_DIR = dirigent.lilexDir;
          };
        };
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

      nixosModules = {
        dirigent_api = lib.modules.importApply ./nix/modules/nixos/dirigent_api.nix self.packages.${system};
        dirigent_service =
          lib.modules.importApply ./nix/modules/nixos/dirigent_service.nix
            self.packages.${system};
      };

      checks.${system}.dirigent_service = pkgs.testers.runNixOSTest (
        import ./nix/tests/dirigent_service.nix self.nixosModules.dirigent_service
      );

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
          env = {
            DIRIGENT_LILEX_DIR = dirigent.lilexDir;
            # aws-lc-sys (rustls) includes pthread.h, which this gcc comes without.
            CFLAGS_x86_64_pc_windows_gnu = "-I${pkgs.pkgsCross.mingwW64.windows.pthreads}/include";
          };
        };

        android = androidShell { };
        # Its own shell: the emulator is some 4 GB more to download.
        android-emulator = androidShell {
          includeEmulator = true;
          includeSystemImages = true;
          systemImageTypes = [ "google_apis" ];
          abiVersions = [ "x86_64" ];
        };
      };
    };
}
