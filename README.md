# Corona

Personal desktop shell in gpui

## Setup

### Hyprland

Add the following layerrules to your config:

```lua
hl.layer_rule({ match = { namespace = "corona_panel" }, no_anim = true })
hl.layer_rule({ match = { namespace = "corona_notification" }, no_anim = true })
hl.layer_rule({ match = { namespace = "corona_unlock" }, no_anim = true })
hl.layer_rule({ match = { namespace = "corona_osk" }, no_anim = true })
hl.layer_rule({ match = { namespace = "corona_switcher" }, no_anim = true })
hl.layer_rule({ match = { namespace = "corona_launcher" }, no_anim = true })
```

Bind the window switcher. It stays open while SUPER is held, Tab moves the selection, Shift reverses it and
releasing SUPER focuses the selected window:

```lua
hl.bind("SUPER + TAB", hl.dsp.exec_cmd("corona ipc window switcher"))
hl.bind("SUPER + SHIFT + TAB", hl.dsp.exec_cmd("corona ipc window switcher --mode workspace"))
```

### On-screen keyboard

The keyboard shows when a text field gets focus, by default only in tablet mode. Tablet mode comes
from one of two places, set by `[osk] tablet_source`:

- `hinge`: the hinge angle sensor of a convertible (an IIO device named `hinge`, see
  `grep -l hinge /sys/bus/iio/devices/*/name`). Folded past 200° is tablet mode, back under 160°
  is not. Use this when flipping the screen produces no switch event (`libinput debug-events`).
- `ipc` (default): `corona ipc osk tablet on|off`, for example from Hyprland switch binds. The
  switch's name is listed under `switches` in `hyprctl devices`:

```lua
hl.bind("switch:on:Tablet Mode Switch", hl.dsp.exec_cmd("corona ipc osk tablet on"), { locked = true })
hl.bind("switch:off:Tablet Mode Switch", hl.dsp.exec_cmd("corona ipc osk tablet off"), { locked = true })
```

`corona ipc osk show|hide|toggle` opens it by hand. It takes the seat's input method to see
text fields; with fcitx5 or IBus set `[osk] enabled = false`.

The suggestion wordlists in `assets/wordlists` come from
[hermitdave/FrequencyWords](https://github.com/hermitdave/FrequencyWords) under CC-BY-SA 4.0, see
`assets/wordlists/README.md`.

### Hotspot

The hotspot sets its firewall rules through `pkexec corona network ...`. The polkit policy
`assets/corona-network.policy` lets the active session do this without a password. The Nix package
installs it. Elsewhere, install it with the path of the installed binary:

```sh
sed 's|@corona@|/usr/bin/corona|' assets/corona-network.policy \
  | sudo tee /usr/share/polkit-1/actions/corona.network.policy >/dev/null
```

Without it, pkexec asks for the admin password every time.

Corona's iptables rules accept DHCP and DNS from the hotspot's clients. A firewall in its own
nftables table (NixOS with `networking.nftables.enable`, firewalld) still drops them, because an
accept only ends evaluation inside its own table. Open UDP 53 and 67 and TCP 53 on the hotspot's
interface in that firewall. Corona logs a warning when it finds such a table.

On NixOS, set `programs.corona.hotspot.interface` to your wifi interface (for example `"wlp1s0"`).
The module then creates `corona-ap` at boot, keeps NetworkManager's client profiles off it and
opens these ports on it.

### Drive passphrases

`corona ipc drive password-prompt --device <text>` shows a passphrase dialog, prints the
passphrase and exits 0. Cancelling prints nothing and exits 1. udiskie can use it in place of its
own prompt, in `~/.config/udiskie/config.yml`:

```yaml
program_options:
  password_prompt:
    [
      'corona',
      'ipc',
      'drive',
      'password-prompt',
      '--device',
      '{device_presentation}'
    ]
```

Corona's home-manager module sets this for `services.udiskie` already.

### Printing

The printers panel talks to CUPS. Network printers and AirScan (eSCL) scanners are found over
Avahi (mDNS). Adding queues and pausing printers go through `cups-pk-helper` and need a running
polkit agent. Older scanners without AirScan need sane-backends' `scanimage`.

On NixOS, `programs.corona.recommendedServices.enable` (on by default) turns on CUPS, Avahi,
cups-pk-helper and SANE. Network SANE scanners go in the backend config, for example
`hardware.sane.extraConfig.xerox_mfp = "tcp <ip>";`. Log in again after enabling SANE so its
environment variables are set.

### Login greeter

On NixOS, `nixosModules.greeter` replaces the display manager with `corona-login`. It shows the
Corona greeter under Umbriel on tty1 and starts each login on the next free VT. The greeter's
picture stays on screen until the desktop draws its own, so there is no black frame between them.

Umbriel needs login mode (1.3.1 or newer), which nixpkgs does not have yet. Take it from Pollen:

```nix
inputs.pollen = {
  url = "github:noctalia-dev/pollen/fe7a193263cbf1936f80a5bbdb634c176828195b";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

```nix
{ inputs, pkgs, ... }:
{
  imports = [ inputs.corona.nixosModules.greeter ];

  services.corona-greeter = {
    enable = true;
    umbriel = inputs.pollen.packages.${pkgs.system}.umbriel;
    background = "#000000"; # the default; used where there is no wallpaper
    # wallpaper = ./wall.png;
    # keyring = "gnome"; # or "oo7", "none"; "system" follows the login PAM service
  };
}
```

Remove greetd or any other display manager. Keep a second way in, such as SSH, until the first
login works.

#### Hyprland session

Hyprland takes over the screen through the `corona-handoff` plugin. The plugin loads only into
the exact Hyprland build it was built against, and the module builds it against
`programs.hyprland.package`. If home-manager sets another Hyprland package, use the same one in
both places.

1. List the session by its desktop file name. That is `hyprland`, or `hyprland-uwsm` with
   `programs.hyprland.withUWSM = true`:

   ```nix
   services.corona-greeter.handoffSessions = [ "hyprland" ];
   ```

2. Load the plugin. With home-manager:

   ```nix
   wayland.windowManager.hyprland.plugins = [ osConfig.services.corona-greeter.hyprlandPlugin ];
   ```

   Or in your config, with the plugin's store path:

   ```lua
   hl.plugin.load("/nix/store/...-corona-handoff-0.1.0/lib/libcorona-handoff.so")
   ```

3. Set Hyprland's background to the greeter's `background`. Hyprland shows it in the frames
   before the plugin draws, and in sessions without the plugin:

   ```lua
   hl.config({ misc = { background_color = 0xff000000, force_default_wallpaper = 0 } })
   ```

The plugin also shows the greeter's picture on logout. That part is a prototype: if Hyprland
hangs on exit, remove the plugin. Login then still works, with a short black frame.

#### Umbriel session

Umbriel takes over the screen by itself, so its sessions need no `handoffSessions` entry and no
plugin. Add the session. Its package keeps the user units that `start-umbriel` runs in
`share/systemd/user`, where NixOS does not look, so link them:

```nix
{ inputs, pkgs, ... }:
let
  umbriel = inputs.pollen.packages.${pkgs.system}.umbriel;
in
{
  services.displayManager.sessionPackages = [ umbriel ];
  systemd.packages = [
    (pkgs.runCommand "umbriel-user-units" { } ''
      mkdir -p $out/lib/systemd
      ln -s ${umbriel}/share/systemd/user $out/lib/systemd/user
    '')
  ];
}
```

Both sessions can be installed at the same time. The greeter lists every session and remembers
the last one.

## Development

### Gpui-pre update

Update the version in the following files:

- `nix/package.nix`
- `justfile`
- `crates/reqwest/Cargo.toml`
- `crates/capture/Cargo.toml`

### Plugin API versioning

`PLUGIN_API` in `crates/script/src/plugin/manifest.rs` is the newest plugin API corona runs. `MIN_PLUGIN_API` is the oldest it still loads. A plugin declares its API as `api` in `plugin.toml`, and a git source repeats it in every `catalog.toml` row.

Bump `PLUGIN_API` in the same change as anything a plugin can depend on:

- a new `plugin.toml` field or table
- a new `corona/*` module
- a new or changed function, element or type in the JS API

Raise `MIN_PLUGIN_API` only when a change breaks plugins written for older APIs.

Why it matters: corona reads the catalog `api` before it installs or updates a plugin. A plugin whose row needs a newer API than the local corona runs is held at its installed copy. The settings app tags it "Needs newer corona", and it updates on the first update after corona catches up. If a change ships without a bump, plugins that use the change still say the old API. Older coronas then install them, and loading fails.
