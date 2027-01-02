# Hyprland's side of corona-login's screen handoff, built against the
# Hyprland it loads into: plugins only load into the exact build they target
{
  lib,
  hyprlandPlugins,
  hyprland,
}:

hyprlandPlugins.mkHyprlandPlugin {
  pluginName = "corona-handoff";
  version = "0.1.0";
  inherit hyprland;

  src = ../plugins/handoff;

  buildPhase = ''
    runHook preBuild
    $CXX -shared -fPIC --no-gnu-unique -std=c++26 -O2 -Wall \
      main.cpp -o corona-handoff.so \
      $(pkg-config --cflags pixman-1 libdrm hyprland pangocairo libinput libudev wayland-server xkbcommon)
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    install -Dm755 corona-handoff.so $out/lib/libcorona-handoff.so
    runHook postInstall
  '';

  meta = {
    description = "Shows corona-login's handoff frame until the desktop's wallpaper maps";
    license = lib.licenses.gpl2Only;
    platforms = lib.platforms.linux;
  };
}
