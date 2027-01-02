{
  config,
  lib,
  modulesPath,
  pkgs,
  umbriel,
  ...
}:

let
  # Hyprland 0.57 reads only Lua configs. Black is the greeter's default background,
  # so the login shows no seam.
  hyprlandConf = pkgs.writeText "hyprland.lua" ''
    hl.monitor({ output = "", mode = "preferred", position = "auto", scale = "1" })
    hl.config({
      misc = {
        disable_hyprland_logo = true,
        disable_splash_rendering = true,
        force_default_wallpaper = 0,
        background_color = 0xff000000,
      },
      cursor = { no_hardware_cursors = true }, -- VM
    })
    hl.plugin.load("${config.services.corona-greeter.hyprlandPlugin}/lib/libcorona-handoff.so")
    hl.bind("SUPER + Return", hl.dsp.exec_cmd("${pkgs.foot}/bin/foot"))
    hl.bind("SUPER + Q", hl.dsp.window.close())
    hl.bind("SUPER + SHIFT + E", hl.dsp.exit())
  '';

  hyprlandVm =
    (pkgs.writeTextDir "share/wayland-sessions/hyprland-vm.desktop" ''
      [Desktop Entry]
      Name=Hyprland (VM)
      Exec=${config.programs.hyprland.package}/bin/start-hyprland -- --config ${hyprlandConf}
      DesktopNames=Hyprland
      Type=Application
    '').overrideAttrs
      { passthru.providedSessions = [ "hyprland-vm" ]; };
in
{
  imports = [ "${modulesPath}/virtualisation/qemu-vm.nix" ];

  boot = {
    # Silent boot: no kernel/systemd text or cursor between splash and greeter.
    consoleLogLevel = 0;
    kernelParams = [
      "quiet"
      "splash"
      "loglevel=3"
      "rd.systemd.show_status=auto"
      "rd.udev.log_priority=3"
      "vt.global_cursor_default=0"
      # qemu-vm adds console=ttyS0; Plymouth would otherwise pick the text splash.
      "plymouth.ignore-serial-consoles"
    ];
    # Early KMS. VM GPU; on real hardware use i915/xe/amdgpu/nvidia.
    initrd.kernelModules = [ "virtio_gpu" ];

    plymouth.enable = true;
  };

  services.corona-greeter = {
    enable = true;
    inherit umbriel;
    # the checkout's debug build, see virtualisation.sharedDirectories
    executable = "/mnt/corona/target/debug/corona_greeter";
    handoffSessions = [ "hyprland-vm" ];
    cursorTheme = {
      package = pkgs.bibata-cursors;
      name = "Bibata-Modern-Ice";
    };
    profileIcons.test = "${pkgs.nixos-icons}/share/icons/hicolor/256x256/apps/nix-snowflake.png";
    environment = {
      # the VM's bochs-drm has no GPU: wlroots refuses llvmpipe without this
      WLR_RENDERER_ALLOW_SOFTWARE = "1";
      # Venus frames don't show in the VM
      VK_DRIVER_FILES = "${pkgs.mesa}/share/vulkan/icd.d/lvp_icd.x86_64.json";
      # dlopen'ed, like devenv's LD_LIBRARY_PATH; the package has them in its rpath
      LD_LIBRARY_PATH = lib.makeLibraryPath [
        pkgs.wayland
        pkgs.vulkan-loader
      ];
    };
  };

  # the checkout's debug manager too
  systemd.services.corona-login = {
    unitConfig.RequiresMountsFor = "/mnt/corona";
    serviceConfig.ExecStart = lib.mkForce "/mnt/corona/target/debug/corona-login";
  };

  programs.hyprland.enable = true;
  # the two sessions that speak the handoff: Hyprland through the plugin (with a black
  # background), Umbriel natively
  services.displayManager.sessionPackages = lib.mkForce [
    hyprlandVm
    umbriel
  ];
  # start-umbriel runs umbriel.service, but the package keeps its user units in
  # share/systemd/user where NixOS does not look
  systemd.packages = [
    (pkgs.runCommand "umbriel-user-units" { } ''
      mkdir -p $out/lib/systemd
      ln -s ${umbriel}/share/systemd/user $out/lib/systemd/user
    '')
  ];
  # Umbriel as a session needs it too, see services.corona-greeter.environment
  environment.sessionVariables.WLR_RENDERER_ALLOW_SOFTWARE = "1";

  users.users.test = {
    isNormalUser = true;
    password = "test";
  };
  users.users.dummy = {
    isNormalUser = true;
    password = "dummy";
  };
  users.users.root.password = "root"; # to read journalctl -u corona-login

  virtualisation.sharedDirectories.corona = {
    source = ''$(git -C "$OLDPWD" rev-parse --show-toplevel 2>/dev/null || echo "$OLDPWD")'';
    target = "/mnt/corona";
  };
  # logs from the host: ssh -p 2222 root@localhost (password root)
  services.openssh = {
    enable = true;
    settings = {
      PermitRootLogin = "yes";
      PasswordAuthentication = true;
    };
  };
  virtualisation.forwardPorts = [
    {
      from = "host";
      host.port = 2222;
      guest.port = 22;
    }
  ];
  virtualisation.useEFIBoot = true;
  virtualisation.memorySize = 2048;
  system.stateVersion = "25.11";
}
