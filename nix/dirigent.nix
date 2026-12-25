{
  lib,
  rust-bin,
  makeRustPlatform,
  runCommand,
  fetchurl,
  stdenv,
  stdenvNoCC,
  autoPatchelfHook,
  libx11,
  libxi,
  libxtst,
  libxkbcommon,
  libxcb,
  wayland,
  vulkan-loader,
  fontconfig,
  freetype,
  openssl,
  zstd,
  lilex,
  sway-unwrapped,
  wtype,
}:
let
  version = (lib.importTOML ../Cargo.toml).workspace.package.version;
  toolchain = rust-bin.fromRustupToolchainFile ../rust-toolchain.toml;
  # Without the extensions: with rust-src installed, rustc puts its store path into std's
  # panic locations, which drags the whole toolchain into every package's closure.
  rustPlatform =
    let
      bare = toolchain.override { extensions = [ ]; };
    in
    makeRustPlatform {
      cargo = bare;
      rustc = bare;
    };
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../changelog.md
      ../dirigent_agent
      ../dirigent_android
      ../dirigent_api
      ../dirigent_auth
      ../dirigent_cli
      ../dirigent_desktop
      ../dirigent_protocol
      ../dirigent_service
    ];
  };
  cargoDeps = rustPlatform.fetchCargoVendor {
    name = "dirigent";
    inherit src;
    hash = "sha256-J82kTRY1qKLLwmfmDz8mhh/qwP3NFKI3sg5pDo3fsrk=";
  };

  cuaDriver = stdenvNoCC.mkDerivation rec {
    pname = "cua-driver";
    version = "0.83.0";
    src = fetchurl {
      url = "https://github.com/trycua/cua/releases/download/cua-driver-rs-v${version}/cua-driver-rs-${version}-linux-x86_64-binary.tar.gz";
      hash = "sha256-/rK5co3XCd3BkGdjMMC2A1RxDG7z02zNNRng2pfHQ8U=";
    };
    # The archive has no directory of its own.
    sourceRoot = ".";
    nativeBuildInputs = [ autoPatchelfHook ];
    buildInputs = [
      libx11
      libxi
      libxtst
      libxkbcommon
      stdenv.cc.cc.lib
    ];
    installPhase = ''
      install -Dm755 cua-driver $out/bin/cua-driver
    '';
    # Its license, which goes wherever it is shipped (the archive has none).
    passthru.license = fetchurl {
      url = "https://raw.githubusercontent.com/trycua/cua/cua-driver-rs-v${version}/LICENSE.md";
      hash = "sha256-wHeSkMHUeDFpqj2/tV/rUF5WPvigBLv1UpjO/8+9qNk=";
    };
    meta = {
      mainProgram = "cua-driver";
      license = lib.licenses.mit;
      platforms = [ "x86_64-linux" ];
    };
  };
in
{
  inherit version toolchain cuaDriver;

  gpuiLibs = [
    wayland
    libxkbcommon
    libxcb
    vulkan-loader
    fontconfig
    freetype
    openssl
    zstd
  ];
  lilexDir = "${lilex}/share/fonts/truetype";

  crate =
    name: args:
    rustPlatform.buildRustPackage (
      {
        pname = name;
        inherit version src cargoDeps;
        cargoBuildFlags = [
          "-p"
          name
        ];
        doCheck = false;
        # Keeps the bundled sqlite, as the releases have: nixpkgs' cargo hook (from 26.11) otherwise
        # tells libsqlite3-sys to link the system's, which no package here has in its inputs.
        dontCargoUseSystemLibs = true;
        meta.mainProgram = name;
      }
      // args
    );

  withTools =
    {
      crates,
      meta,
      extra ? "",
    }:
    runCommand "${meta.mainProgram}-${version}"
      {
        pname = meta.mainProgram;
        inherit version meta;
      }
      ''
        mkdir -p $out/bin $out/libexec/dirigent
        ln -s ${lib.getExe cuaDriver} $out/libexec/dirigent/cua-driver
        ln -s ${cuaDriver.license} $out/libexec/dirigent/cua-driver-LICENSE.md
        ln -s ${sway-unwrapped}/bin/sway $out/libexec/dirigent/sway
        ln -s ${lib.getExe wtype} $out/libexec/dirigent/wtype
        for exe in ${lib.concatMapStringsSep " " (crate: "${crate}/bin/*") crates}; do
          cp $exe $out/libexec/dirigent/
          ln -s ../libexec/dirigent/$(basename $exe) $out/bin/
        done
        ${extra}
      '';
}
