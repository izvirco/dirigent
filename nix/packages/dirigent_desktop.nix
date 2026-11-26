{
  lib,
  dirigent,
  makeDesktopItem,
  pkg-config,
  python3,
  wayland,
  vulkan-loader,
  libglvnd,
}:
let
  description = "Desktop app for working with coding agents";
  desktop = dirigent.crate "dirigent_desktop" {
    nativeBuildInputs = [
      pkg-config
      python3 # stylo's build script runs it (blitz-dom)
    ];
    buildInputs = dirigent.gpuiLibs;
    env.DIRIGENT_LILEX_DIR = dirigent.lilexDir;
    # gpui dlopens these. After fixup, whose rpath shrinking would drop them again.
    postFixup = ''
      patchelf --add-rpath ${
        lib.makeLibraryPath [
          wayland
          vulkan-loader
          libglvnd # wgpu's GL fallback (EGL)
        ]
      } $out/bin/dirigent_desktop
    '';
  };
  entry = makeDesktopItem {
    name = "dirigent";
    desktopName = "Dirigent";
    comment = description;
    exec = "dirigent_desktop %f";
    icon = "dirigent";
    terminal = false;
    categories = [ "Development" ];
    mimeTypes = [ "inode/directory" ];
    startupWMClass = "dirigent";
  };
in
dirigent.withTools {
  crates = [
    desktop
    (dirigent.crate "dirigent_cli" { meta.mainProgram = "dirigent"; })
  ];
  extra = ''
    install -Dm644 ${entry}/share/applications/dirigent.desktop -t $out/share/applications
    install -Dm644 ${../../dirigent_desktop/assets/dirigent.svg} $out/share/icons/hicolor/scalable/apps/dirigent.svg
  '';
  meta = {
    mainProgram = "dirigent_desktop";
    inherit description;
  };
}
