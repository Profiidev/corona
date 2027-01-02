{
  self,
  pkgs,
  lib,
}:

let
  vm = modules: (self.nixosConfigurations.greeter-vm.extendModules { inherit modules; }).config;

  configured = vm [
    {
      services.corona-greeter = {
        keyboard = {
          layout = "de,us";
          variant = "";
          options = "grp:alt_shift_toggle";
        };
        settings.monitor = "DP-4";
        keyring = "oo7";
      };
    }
  ];
  etc = configured.environment.etc;
  pam = name: pkgs.writeText name configured.security.pam.services.${name}.text;

  # nixpkgs' Umbriel has no login mode yet
  old = vm [ { services.corona-greeter.umbriel = lib.mkForce pkgs.umbriel; } ];
  refused = builtins.filter (a: !a.assertion) old.assertions;
in
assert lib.assertMsg (
  builtins.length refused == 1 && lib.hasInfix "no login mode" (builtins.head refused).message
) "an Umbriel without login mode must be refused";
assert lib.assertMsg (
  configured.systemd.services.corona-login.aliases == [ "display-manager.service" ]
) "corona-login is the display manager";
pkgs.runCommand "greeter-module-check" { } ''
  set -eu
  has() { grep -qF -- "$2" "$1" || { echo "missing in $1: $2"; cat "$1"; exit 1; }; }
  lacks() { ! grep -qF -- "$2" "$1" || { echo "unexpected in $1: $2"; exit 1; }; }

  config=${etc."corona-login/config.toml".source}
  has $config 'XKB_DEFAULT_LAYOUT = "de,us"'
  has $config 'XKB_DEFAULT_OPTIONS = "grp:alt_shift_toggle"'
  # empty ones are left to xkbcommon
  lacks $config "XKB_DEFAULT_VARIANT"
  has $config 'monitor = "DP-4"'
  has $config 'background = "#000000"'
  has $config 'handoff_sessions = ["hyprland-vm"]'
  has $config '/bin/umbriel"'

  has ${pam "corona-login"} pam_oo7
  has ${pam "corona-login"} pam_systemd
  lacks ${pam "corona-login"} pam_fprintd
  has ${pam "corona-login-greeter"} pam_systemd
  touch $out
''
