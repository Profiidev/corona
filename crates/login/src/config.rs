use std::{
  collections::BTreeMap,
  fs,
  os::unix::fs::{MetadataExt, PermissionsExt},
  path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

/// `/etc/corona-login/config.toml`; the greeter reads its own part of the same file
#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub struct File {
  pub login: Login,
  pub greeter: Greeter,
}

#[derive(Deserialize, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Login {
  /// The unprivileged account Umbriel and the greeter run as
  pub greeter_user: String,
  pub umbriel: PathBuf,
  pub greeter: PathBuf,
  /// The login VT, sessions take the next free ones
  pub vt: u32,
  /// Quit Plymouth once the greeter compositor shows its first frame
  pub plymouth: Option<PathBuf>,
  /// Session ids whose compositor speaks the handoff, the wait for it is longer
  pub handoff_sessions: Vec<String>,
  /// Extra variables for Umbriel and the greeter, like `XKB_DEFAULT_LAYOUT`
  pub environment: BTreeMap<String, String>,
}

impl Default for Login {
  fn default() -> Self {
    Self {
      greeter_user: "greeter".into(),
      umbriel: PathBuf::new(),
      greeter: PathBuf::new(),
      vt: 1,
      plymouth: None,
      handoff_sessions: Vec::new(),
      environment: BTreeMap::new(),
    }
  }
}

/// The greeter settings the manager needs, for the handoff frame
#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub struct Greeter {
  /// The monitor with the login form
  pub monitor: Option<String>,
  /// The picture behind the login on every output without its own
  pub wallpaper: Option<PathBuf>,
  /// Per output, by connector name like `DP-1`
  pub wallpapers: BTreeMap<String, PathBuf>,
  /// `#rrggbb` where no wallpaper is set
  pub background: Option<String>,
}

/// Root must own the file and be the only one who can change it
pub fn read(path: &Path) -> Result<File> {
  let meta = fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
  ensure!(
    meta.uid() == 0 && meta.permissions().mode() & 0o022 == 0,
    "{} must be owned and only writable by root",
    path.display()
  );
  let text = fs::read_to_string(path)?;
  let file: File = toml::from_str(&text).with_context(|| format!("bad {}", path.display()))?;
  let login = &file.login;
  ensure!(
    login.umbriel.is_absolute() && login.greeter.is_absolute(),
    "login.umbriel and login.greeter must be absolute paths"
  );
  ensure!(login.vt >= 1, "login.vt starts at 1");
  Ok(file)
}

/// `#rrggbb` as 0xRRGGBB
pub fn parse_color(text: &str) -> Option<u32> {
  let hex = text.strip_prefix('#')?;
  (hex.len() == 6).then(|| u32::from_str_radix(hex, 16).ok())?
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn reads_both_parts() {
    let file: File = toml::from_str(
      r##"
      [login]
      umbriel = "/u"
      greeter = "/g"
      handoff_sessions = ["hyprland"]
      environment = { XKB_DEFAULT_LAYOUT = "de" }

      [greeter]
      monitor = "DP-1"
      wallpaper = "/w.png"
      wallpapers = { "HDMI-A-1" = "/h.png" }
      background = "#102030"
      theme = { mode = "dark" }
      "##,
    )
    .unwrap();
    assert_eq!(file.login.greeter_user, "greeter");
    assert_eq!(file.login.vt, 1);
    assert_eq!(file.login.environment["XKB_DEFAULT_LAYOUT"], "de");
    assert_eq!(file.greeter.wallpapers["HDMI-A-1"], Path::new("/h.png"));
    assert_eq!(
      parse_color(file.greeter.background.as_deref().unwrap()),
      Some(0x102030)
    );
  }

  #[test]
  fn colors() {
    assert_eq!(parse_color("#ffffff"), Some(0xffffff));
    assert_eq!(parse_color("ffffff"), None);
    assert_eq!(parse_color("#fff"), None);
    assert_eq!(parse_color("#gggggg"), None);
  }
}
