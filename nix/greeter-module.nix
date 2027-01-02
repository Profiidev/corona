self:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  inherit (pkgs.stdenv.hostPlatform) system;
  cfg = config.services.corona-greeter;
  toml = pkgs.formats.toml { };
  user = "greeter";
  home = "/var/lib/${user}";
  desktops = "${config.services.displayManager.sessionData.desktops}/share";
  plymouth = config.boot.plymouth.enable;

  # for Umbriel and the greeter
  environment =
    lib.optionalAttrs (cfg.cursorTheme != null) {
      XCURSOR_THEME = cfg.cursorTheme.name;
      XCURSOR_SIZE = toString cfg.cursorTheme.size;
      XCURSOR_PATH = "${cfg.cursorTheme.package}/share/icons";
    }
    # Umbriel's keymap; unset ones keep xkbcommon's defaults
    // lib.filterAttrs (_: value: value != "") {
      XKB_DEFAULT_LAYOUT = cfg.keyboard.layout;
      XKB_DEFAULT_VARIANT = cfg.keyboard.variant;
      XKB_DEFAULT_OPTIONS = cfg.keyboard.options;
      XKB_DEFAULT_MODEL = cfg.keyboard.model;
    }
    # the greeter lists the sessions too
    // {
      XDG_DATA_DIRS = desktops;
    }
    // cfg.environment;

  configFile = toml.generate "corona-login.toml" {
    login = {
      greeter_user = user;
      umbriel = lib.getExe' cfg.umbriel "umbriel";
      greeter = cfg.executable;
      handoff_sessions = cfg.handoffSessions;
      inherit environment;
    }
    // lib.optionalAttrs plymouth {
      plymouth = "${config.boot.plymouth.package}/bin/plymouth";
    };
    greeter =
      cfg.settings
      // {
        inherit (cfg) background;
        wallpapers = lib.mapAttrs (_: toString) cfg.wallpapers;
      }
      // lib.optionalAttrs (cfg.wallpaper != null) { wallpaper = toString cfg.wallpaper; };
  };
in
{
  imports = [
    (lib.mkRemovedOptionModule [ "services" "corona-greeter" "outputs" ] ''
      The greeter now covers each output with its own lock surface, so it
      needs no layout.
    '')
  ];

  options.services.corona-greeter = {
    enable = lib.mkEnableOption "corona-login, running the Corona greeter under Umbriel";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${system}.corona;
      description = "The package with the corona_greeter and corona-login binaries.";
    };

    executable = lib.mkOption {
      type = lib.types.str;
      default = "${cfg.package}/bin/corona_greeter";
      defaultText = lib.literalExpression ''"''${cfg.package}/bin/corona_greeter"'';
      description = "The greeter binary, like a checkout's debug build while developing.";
    };

    umbriel = lib.mkOption {
      type = lib.types.package;
      default = pkgs.umbriel;
      defaultText = lib.literalExpression "pkgs.umbriel";
      description = ''
        The compositor the greeter runs in. Its login mode (`umbriel --greeter`)
        came with 1.3.1, which so far only the Pollen repository builds; set
        this to its `umbriel` package until nixpkgs has it.
      '';
    };

    environment = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      description = "Extra environment for Umbriel and the greeter.";
    };

    keyboard =
      let
        xkb = config.services.xserver.xkb;
        option =
          name: description:
          lib.mkOption {
            type = lib.types.str;
            default = xkb.${name};
            defaultText = lib.literalExpression "config.services.xserver.xkb.${name}";
            inherit description;
          };
      in
      {
        layout = option "layout" "XKB layouts, comma separated like `us,de`.";
        variant = option "variant" "XKB variants, one per layout.";
        options = option "options" "XKB options, like `grp:alt_shift_toggle` to switch layouts.";
        model = option "model" "XKB model.";
      };

    cursorTheme = lib.mkOption {
      type = lib.types.nullOr (
        lib.types.submodule {
          options = {
            package = lib.mkOption {
              type = lib.types.package;
              description = "The package with the theme under `share/icons`.";
            };
            name = lib.mkOption {
              type = lib.types.str;
              description = "The theme's directory name under `share/icons`.";
            };
            size = lib.mkOption {
              type = lib.types.int;
              default = 24;
              description = "The cursor size.";
            };
          };
        }
      );
      default = null;
      example = lib.literalExpression ''
        {
          package = pkgs.bibata-cursors;
          name = "Bibata-Modern-Classic";
        }
      '';
      description = "The cursor theme for Umbriel and the greeter.";
    };

    profileIcons = lib.mkOption {
      type = lib.types.attrsOf lib.types.path;
      default = { };
      example = lib.literalExpression "{ alice = ./alice.jpeg; }";
      description = "Profile pictures by user name, linked into AccountsService's icons.";
    };

    background = lib.mkOption {
      type = lib.types.strMatching "#[0-9a-fA-F]{6}";
      default = "#000000";
      description = ''
        Where no wallpaper is, and the handoff frame without one. Set Hyprland's
        `misc:background_color` to the same for sessions without the handoff
        plugin.
      '';
    };

    wallpaper = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = ''
        Behind the login on every output without its own. Also shown between
        the greeter and the desktop, so match it to the desktop's wallpaper.
      '';
    };

    wallpapers = lib.mkOption {
      type = lib.types.attrsOf lib.types.path;
      default = { };
      example = lib.literalExpression ''{ DP-1 = ./wide.png; }'';
      description = "Wallpapers by output connector name.";
    };

    keyring = lib.mkOption {
      type = lib.types.enum [
        "system"
        "gnome"
        "oo7"
        "none"
      ];
      default = "system";
      description = ''
        Which keyring the login password unlocks: `system` follows the `login`
        PAM service's GNOME Keyring setting.
      '';
    };

    handoffSessions = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "hyprland" ];
      description = ''
        Session ids (desktop file names) whose compositor loads
        {option}`services.corona-greeter.hyprlandPlugin`: corona-login waits
        longer for them to take the screen. Umbriel sessions (DesktopNames
        Umbriel) speak the handoff natively and need no entry. Others start
        after a short probe.
      '';
    };

    hyprlandPlugin = lib.mkOption {
      type = lib.types.package;
      readOnly = true;
      default = pkgs.callPackage ./handoff-plugin.nix { hyprland = config.programs.hyprland.package; };
      defaultText = lib.literalExpression "the handoff plugin for programs.hyprland.package";
      description = ''
        Load `lib/libcorona-handoff.so` of this in Hyprland for the greeter to
        fade into the desktop and back without a black frame.
      '';
    };

    settings = lib.mkOption {
      inherit (toml) type;
      default = { };
      example = {
        language = "de";
        monitor = "DP-1";
        theme.name = "Catppuccin Mocha";
      };
      description = ''
        The greeter's settings: `theme` like the shell's `[theme]`, `language`
        over `LANG`, `monitor` the output showing the login (default: the first).
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = lib.versionAtLeast cfg.umbriel.version "1.3.1";
        message = ''
          services.corona-greeter.umbriel is Umbriel ${cfg.umbriel.version}, which has
          no login mode. Use 1.3.1 or newer, built from the Pollen repository:
            services.corona-greeter.umbriel =
              (builtins.getFlake "github:noctalia-dev/pollen").packages.''${system}.umbriel;
        '';
      }
    ];

    hardware.graphics.enable = true;
    services.displayManager.enable = true;
    systemd.defaultUnit = "graphical.target";
    # keeps tty1 for the greeter across nixos-rebuild switch
    systemd.services."autovt@tty1".enable = false;

    users.groups.${user} = { };
    users.users.${user} = {
      isSystemUser = true;
      group = user;
      inherit home;
      createHome = true;
      homeMode = "0700";
    };

    environment.etc."corona-login/config.toml".source = configFile;

    systemd.tmpfiles.settings."10-corona-greeter-icons" = lib.mapAttrs' (
      name: icon:
      lib.nameValuePair "/var/lib/AccountsService/icons/${name}" { "L+".argument = "${icon}"; }
    ) cfg.profileIcons;

    security.pam.services = {
      # the greeter account: account checks and a session, no prompt
      corona-login-greeter.startSession = true;
      corona-login = {
        startSession = true;
        # scans run as their own services, next to the password
        fprintAuth = false;
        howdy.enable = false;
        enableGnomeKeyring =
          if cfg.keyring == "system" then
            lib.mkDefault config.security.pam.services.login.enableGnomeKeyring
          else
            cfg.keyring == "gnome";
        oo7.enable = cfg.keyring == "oo7";
      };
      corona-login-fingerprint = lib.mkIf config.services.fprintd.enable {
        startSession = true;
        unixAuth = false;
        fprintAuth = true;
      };
      corona-login-face = lib.mkIf config.security.pam.howdy.enable {
        startSession = true;
        unixAuth = false;
        fprintAuth = false;
        howdy.enable = true;
      };
    };

    systemd.services.corona-login = {
      description = "Corona login manager";
      aliases = [ "display-manager.service" ];
      wantedBy = [ "graphical.target" ];
      wants = [ "systemd-user-sessions.service" ];
      after = [
        "systemd-user-sessions.service"
        "getty@tty1.service"
      ]
      ++ lib.optional plymouth "plymouth-quit.service";
      conflicts = [ "getty@tty1.service" ] ++ lib.optional plymouth "plymouth-quit.service";
      # sessions get this PATH
      path = [
        "/run/wrappers"
        "/run/current-system/sw"
      ];
      environment.XDG_DATA_DIRS = desktops;
      serviceConfig = {
        ExecStart = "${cfg.package}/bin/corona-login";
        Restart = "always";
        RestartSec = 1;
      };
      # a restart would end the running session
      restartIfChanged = false;
    };

    # corona-login quits Plymouth once Umbriel drew, so the splash stays
    # until the greeter shows
    systemd.services.plymouth-quit.wantedBy = lib.mkIf plymouth (lib.mkForce [ ]);
  };
}
