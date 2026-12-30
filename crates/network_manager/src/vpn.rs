//! VPN plugin auth dialogs, run the way nm-applet runs them.

use std::{
  collections::HashMap,
  path::{Path, PathBuf},
  process::Stdio,
  time::Duration,
};

use anyhow::{Context, Result, bail};
use futures_lite::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, future, io::BufReader};
use smol::{Timer, process::Command};

/// where NetworkManager looks for plugin `.name` files, later ones win
const PLUGIN_DIRS: [&str; 2] = ["/usr/lib/NetworkManager/VPN", "/etc/NetworkManager/VPN"];

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Plugin {
  pub auth_dialog: PathBuf,
  pub supports_hints: bool,
  pub external_ui: bool,
}

/// the plugin of `service` from its `.name` file
pub(crate) fn plugin(service: &str) -> Option<Plugin> {
  PLUGIN_DIRS
    .iter()
    .rev()
    .find_map(|dir| plugin_in(Path::new(dir), service))
}

fn plugin_in(dir: &Path, service: &str) -> Option<Plugin> {
  let mut entries: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().collect();
  entries.sort_by_key(|entry| entry.file_name());
  entries
    .into_iter()
    .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "name"))
    .find_map(|entry| parse_name_file(&std::fs::read_to_string(entry.path()).ok()?, service))
}

fn parse_name_file(text: &str, service: &str) -> Option<Plugin> {
  let groups = keyfile(text);
  let value = |group: &str, key: &str| groups.get(group)?.get(key).map(String::as_str);
  (value("VPN Connection", "service")? == service).then_some(())?;
  let flag = |key| value("GNOME", key) == Some("true");
  Some(Plugin {
    auth_dialog: value("GNOME", "auth-dialog")?.into(),
    supports_hints: flag("supports-hints"),
    external_ui: flag("supports-external-ui-mode"),
  })
}

/// a GKeyFile read into groups of keys, localized keys like `Label[de]` kept apart
fn keyfile(text: &str) -> HashMap<String, HashMap<String, String>> {
  let mut groups: HashMap<String, HashMap<String, String>> = HashMap::new();
  let mut group = None;
  for line in text.lines().map(str::trim) {
    if line.is_empty() || line.starts_with('#') {
      continue;
    }
    if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
      group = Some(name.to_owned());
      groups.entry(name.to_owned()).or_default();
    } else if let (Some(group), Some((key, value))) = (&group, line.split_once('=')) {
      groups
        .get_mut(group)
        .unwrap()
        .insert(key.trim().to_owned(), unescape(value.trim()));
    }
  }
  groups
}

fn unescape(value: &str) -> String {
  let mut out = String::with_capacity(value.len());
  let mut chars = value.chars();
  while let Some(c) = chars.next() {
    if c != '\\' {
      out.push(c);
      continue;
    }
    match chars.next() {
      Some('s') => out.push(' '),
      Some('n') => out.push('\n'),
      Some('t') => out.push('\t'),
      Some('r') => out.push('\r'),
      Some(other) => out.push(other),
      None => out.push('\\'),
    }
  }
  out
}

pub(crate) struct Request<'a> {
  pub uuid: &'a str,
  pub name: &'a str,
  pub service: &'a str,
  pub hints: &'a [String],
  pub retry: bool,
  pub data: &'a HashMap<String, String>,
  pub secrets: &'a HashMap<String, String>,
}

/// one entry of an external UI dialog's keyfile
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct UiSecret {
  pub key: String,
  pub label: String,
  pub value: String,
  pub is_secret: bool,
  pub should_ask: bool,
}

/// runs the auth dialog with interaction allowed: the secrets it returns, or in external UI
/// mode what corona has to ask for
pub(crate) enum Reply {
  Secrets(HashMap<String, String>),
  Ui(Vec<UiSecret>),
}

pub(crate) async fn run(plugin: &Plugin, request: Request<'_>) -> Result<Reply> {
  let mut command = Command::new(&plugin.auth_dialog);
  command
    .args([
      "-u",
      request.uuid,
      "-n",
      request.name,
      "-s",
      request.service,
      "-i",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    // dropping the future, as a cancel does, ends the dialog
    .kill_on_drop(true);
  if request.retry {
    command.arg("-r");
  }
  if plugin.supports_hints {
    for hint in request.hints {
      command.args(["-t", hint]);
    }
  }
  if plugin.external_ui {
    command.arg("--external-ui-mode");
  }
  let mut child = command
    .spawn()
    .with_context(|| format!("starting {}", plugin.auth_dialog.display()))?;
  let mut stdin = child.stdin.take().unwrap();
  let mut stdout = BufReader::new(child.stdout.take().unwrap());

  stdin.write_all(details(&request).as_bytes()).await?;
  stdin.flush().await?;

  let reply = if plugin.external_ui {
    // the keyfile ends with the dialog's exit
    let mut out = String::new();
    stdout.read_to_string(&mut out).await?;
    let ui = parse_ui(&out)?;
    Reply::Ui(ui)
  } else {
    let mut lines = Vec::new();
    loop {
      let mut line = String::new();
      if stdout.read_line(&mut line).await? == 0 {
        bail!("the dialog closed without an answer");
      }
      let line = line.trim_end_matches(['\n', '\r']);
      // an empty line where a key belongs ends the answer
      if line.is_empty() && lines.len() % 2 == 0 {
        break;
      }
      lines.push(line.to_owned());
    }
    if lines.is_empty() {
      bail!("the dialog returned no secrets");
    }
    let secrets = lines
      .as_chunks::<2>()
      .0
      .iter()
      .map(|[key, value]| (key.clone(), value.clone()))
      .collect();
    // the dialog waits for QUIT, or EOF, before exiting
    let _ = stdin.write_all(b"QUIT\n\n").await;
    Reply::Secrets(secrets)
  };
  drop(stdin);
  let exited = future::or(async { child.status().await.ok() }, async {
    Timer::after(Duration::from_secs(5)).await;
    None
  });
  match exited.await {
    Some(status) if !status.success() && plugin.external_ui => {
      bail!("the dialog failed with {status}")
    }
    // shortcut: a dialog ignoring QUIT gets killed on drop, its output is already read
    _ => Ok(reply),
  }
}

/// the connection as the dialog reads it on stdin
fn details(request: &Request) -> String {
  let mut out = String::new();
  let mut push = |kind: &str, map: &HashMap<String, String>| {
    let mut entries: Vec<_> = map.iter().collect();
    entries.sort();
    for (key, value) in entries {
      out.push_str(&format!("{kind}_KEY={key}\n{kind}_VAL={value}\n"));
    }
  };
  push("DATA", request.data);
  push("SECRET", request.secrets);
  out.push_str("DONE\n\n");
  out
}

const UI_GROUP: &str = "VPN Plugin UI";

fn parse_ui(text: &str) -> Result<Vec<UiSecret>> {
  let mut groups = keyfile(text);
  let Some(ui) = groups.remove(UI_GROUP) else {
    bail!("the dialog's answer has no [{UI_GROUP}]");
  };
  if ui.get("Version").map(String::as_str) != Some("2") {
    bail!("unknown external UI version {:?}", ui.get("Version"));
  }
  let mut secrets: Vec<_> = groups
    .into_iter()
    .map(|(key, mut group)| {
      let flag =
        |group: &HashMap<String, String>, name| group.get(name).map(String::as_str) == Some("true");
      UiSecret {
        is_secret: flag(&group, "IsSecret"),
        should_ask: flag(&group, "ShouldAsk"),
        label: group.remove("Label").unwrap_or_else(|| key.clone()),
        value: group.remove("Value").unwrap_or_default(),
        key,
      }
    })
    .collect();
  // shortcut: keyfile group order is lost, sorted by key instead
  secrets.sort_by(|a, b| a.key.cmp(&b.key));
  Ok(secrets)
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::PermissionsExt;

  use futures_lite::future::block_on;

  use super::*;

  const OPENCONNECT: &str = "[VPN Connection]\nname=openconnect\nservice=org.freedesktop.NetworkManager.openconnect\n\n[GNOME]\nauth-dialog=/x/nm-openconnect-auth-dialog\nproperties=/x/props\n";
  const OPENVPN: &str = "[VPN Connection]\nservice=org.freedesktop.NetworkManager.openvpn\n[GNOME]\nauth-dialog=/x/openvpn-dialog\nsupports-external-ui-mode=true\nsupports-hints=true\n";

  #[test]
  fn name_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("openconnect.name"), OPENCONNECT).unwrap();
    std::fs::write(dir.path().join("openvpn.name"), OPENVPN).unwrap();
    std::fs::write(
      dir.path().join("README"),
      OPENVPN.replace("openvpn", "readme"),
    )
    .unwrap();
    assert_eq!(
      plugin_in(dir.path(), "org.freedesktop.NetworkManager.openconnect"),
      Some(Plugin {
        auth_dialog: "/x/nm-openconnect-auth-dialog".into(),
        supports_hints: false,
        external_ui: false,
      })
    );
    assert_eq!(
      plugin_in(dir.path(), "org.freedesktop.NetworkManager.openvpn"),
      Some(Plugin {
        auth_dialog: "/x/openvpn-dialog".into(),
        supports_hints: true,
        external_ui: true,
      })
    );
    assert_eq!(
      plugin_in(dir.path(), "org.freedesktop.NetworkManager.readme"),
      None
    );
    assert_eq!(plugin_in(dir.path(), "other"), None);
  }

  #[test]
  fn ui_keyfile() {
    let ui = "[VPN Plugin UI]\nVersion=2\nDescription=You need to authenticate\nTitle=Authenticate VPN\n\n[password]\nValue=old\\spw\nLabel=Password:\nIsSecret=true\nShouldAsk=true\n\n[cert-pass]\nValue=\nLabel=Certificate password:\nIsSecret=true\nShouldAsk=false\n";
    assert_eq!(
      parse_ui(ui).unwrap(),
      vec![
        UiSecret {
          key: "cert-pass".into(),
          label: "Certificate password:".into(),
          value: "".into(),
          is_secret: true,
          should_ask: false,
        },
        UiSecret {
          key: "password".into(),
          label: "Password:".into(),
          value: "old pw".into(),
          is_secret: true,
          should_ask: true,
        },
      ]
    );
    assert!(parse_ui("[VPN Plugin UI]\nVersion=1\n").is_err());
    assert!(parse_ui("").is_err());
  }

  /// a fake auth dialog: logs its arguments and stdin to `log`, then runs `body`
  fn dialog(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("dialog");
    let log = dir.join("log");
    let script = format!(
      "#!/bin/sh\necho \"$@\" > {log}\nwhile read -r line; do echo \"$line\" >> {log}; [ \"$line\" = DONE ] && break; done\n{body}\n",
      log = log.display()
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
  }

  fn request<'a>(
    hints: &'a [String],
    data: &'a HashMap<String, String>,
    secrets: &'a HashMap<String, String>,
  ) -> Request<'a> {
    Request {
      uuid: "u-1",
      name: "Work",
      service: "org.freedesktop.NetworkManager.openconnect",
      hints,
      retry: true,
      data,
      secrets,
    }
  }

  #[test]
  fn openconnect_style_dialog() {
    let dir = tempfile::tempdir().unwrap();
    // answers, then waits for QUIT like the real dialogs
    let body = "printf 'cookie\\nabc\\ngateway\\nvpn.example\\ngwcert\\nsha256:1\\n\\n'\nwhile read -r quit; do [ \"$quit\" = QUIT ] && echo quit >> $(dirname $0)/log && exit 0; done\nexit 3";
    let plugin = Plugin {
      auth_dialog: dialog(dir.path(), body),
      supports_hints: false,
      external_ui: false,
    };
    let data = HashMap::from([("gateway".to_owned(), "vpn.example".to_owned())]);
    let secrets = HashMap::from([("stoken_string".to_owned(), "seed".to_owned())]);
    let hints = vec!["ignored".to_owned()];
    let Reply::Secrets(answer) = block_on(run(&plugin, request(&hints, &data, &secrets))).unwrap()
    else {
      panic!("no external UI")
    };
    assert_eq!(answer["cookie"], "abc");
    assert_eq!(answer["gateway"], "vpn.example");
    assert_eq!(answer["gwcert"], "sha256:1");
    let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
    assert_eq!(
      log,
      "-u u-1 -n Work -s org.freedesktop.NetworkManager.openconnect -i -r\nDATA_KEY=gateway\nDATA_VAL=vpn.example\nSECRET_KEY=stoken_string\nSECRET_VAL=seed\nDONE\nquit\n"
    );
  }

  #[test]
  fn hints_and_external_ui() {
    let dir = tempfile::tempdir().unwrap();
    let body = "printf '[VPN Plugin UI]\\nVersion=2\\n[password]\\nLabel=Password\\nIsSecret=true\\nShouldAsk=true\\n'";
    let plugin = Plugin {
      auth_dialog: dialog(dir.path(), body),
      supports_hints: true,
      external_ui: true,
    };
    let empty = HashMap::new();
    let hints = vec!["password".to_owned(), "x-vpn-message:Hi".to_owned()];
    let Reply::Ui(ui) = block_on(run(&plugin, request(&hints, &empty, &empty))).unwrap() else {
      panic!("external UI")
    };
    assert_eq!(ui[0].key, "password");
    let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
    assert!(log.starts_with(
      "-u u-1 -n Work -s org.freedesktop.NetworkManager.openconnect -i -r -t password -t x-vpn-message:Hi --external-ui-mode\n"
    ));
  }

  #[test]
  fn canceled_dialog() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = Plugin {
      auth_dialog: dialog(dir.path(), "exit 1"),
      supports_hints: false,
      external_ui: false,
    };
    let empty = HashMap::new();
    assert!(block_on(run(&plugin, request(&[], &empty, &empty))).is_err());
  }
}
