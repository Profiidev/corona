//! Agent-owned secrets in the Secret Service, under nm-applet's attributes so its entries carry
//! over.

use std::collections::HashMap;

use anyhow::Result;
use oo7::Keyring;
use zbus::zvariant::OwnedValue;

use crate::agent::SettingsMap;

const SCHEMA: &str = "org.freedesktop.NetworkManager.Connection";
pub(crate) const VPN_SETTING: &str = "vpn";
const AGENT_OWNED: u32 = 0x1;
const NOT_SAVED: u32 = 0x2;

async fn open() -> Result<Keyring> {
  let keyring = Keyring::new().await?;
  keyring.unlock().await?;
  Ok(keyring)
}

fn attributes<'a>(uuid: &'a str, setting: Option<&'a str>) -> Vec<(&'static str, &'a str)> {
  let mut attributes = vec![("xdg:schema", SCHEMA), ("connection-uuid", uuid)];
  attributes.extend(setting.map(|setting| ("setting-name", setting)));
  attributes
}

/// the stored secrets of one setting, by key
pub(crate) async fn load(uuid: &str, setting: &str) -> Result<HashMap<String, String>> {
  let keyring = open().await?;
  let mut secrets = HashMap::new();
  for item in keyring
    .search_items(&attributes(uuid, Some(setting)))
    .await?
  {
    let Some(key) = item.attributes().await?.remove("setting-key") else {
      continue;
    };
    let secret = item.secret().await?;
    secrets.insert(key, String::from_utf8_lossy(&secret).into_owned());
  }
  Ok(secrets)
}

/// replaces the stored secrets of a connection with its agent-owned ones
pub(crate) async fn save(connection: &SettingsMap) -> Result<()> {
  let Some(uuid) = string(connection, "connection", "uuid") else {
    return Ok(());
  };
  let id = string(connection, "connection", "id").unwrap_or_else(|| uuid.clone());
  let keyring = open().await?;
  keyring.delete(&attributes(&uuid, None)).await?;
  for (setting, key, value) in agent_owned(connection) {
    let mut attributes = attributes(&uuid, Some(&setting));
    attributes.push(("setting-key", &key));
    let label = format!("Network secret for {id}/{setting}/{key}");
    keyring
      .create_item(&label, &attributes, value, true)
      .await?;
  }
  Ok(())
}

pub(crate) async fn delete(connection: &SettingsMap) -> Result<()> {
  if let Some(uuid) = string(connection, "connection", "uuid") {
    open().await?.delete(&attributes(&uuid, None)).await?;
  }
  Ok(())
}

pub(crate) fn string(connection: &SettingsMap, setting: &str, key: &str) -> Option<String> {
  let value = connection.get(setting)?.get(key)?.try_clone().ok()?;
  String::try_from(value).ok()
}

/// a VPN setting's `data` or `secrets` dict
pub(crate) fn vpn_dict(connection: &SettingsMap, key: &str) -> HashMap<String, String> {
  let value = connection
    .get(VPN_SETTING)
    .and_then(|setting| setting.get(key))
    .and_then(|value| value.try_clone().ok());
  value
    .and_then(|value| HashMap::try_from(value).ok())
    .unwrap_or_default()
}

/// the secrets NetworkManager leaves to the agent: (setting, key, value)
fn agent_owned(connection: &SettingsMap) -> Vec<(String, String, String)> {
  let stored = |flags: u32| flags & AGENT_OWNED != 0 && flags & NOT_SAVED == 0;
  let mut out = Vec::new();
  for (setting, values) in connection {
    if setting == VPN_SETTING {
      let data = vpn_dict(connection, "data");
      for (key, value) in vpn_dict(connection, "secrets") {
        let flags = data
          .get(&format!("{key}-flags"))
          .and_then(|f| f.parse().ok());
        if stored(flags.unwrap_or(0)) {
          out.push((setting.clone(), key, value));
        }
      }
      continue;
    }
    for (flags_key, flags) in values {
      let Some(key) = flags_key.strip_suffix("-flags") else {
        continue;
      };
      let flags = flags.try_clone().ok().and_then(|f| u32::try_from(f).ok());
      let value = values.get(key).and_then(|v| v.try_clone().ok());
      if let (true, Some(value)) = (
        stored(flags.unwrap_or(0)),
        value.and_then(|v| String::try_from(v).ok()),
      ) {
        out.push((setting.clone(), key.to_owned(), value));
      }
    }
  }
  out.sort();
  out
}

pub(crate) fn owned_dict(map: HashMap<String, String>) -> OwnedValue {
  zbus::zvariant::Value::from(map)
    .try_to_owned()
    .expect("a string dict has no fds")
}

#[cfg(test)]
mod tests {
  use zbus::zvariant::Value;

  use super::*;

  fn entry(value: Value<'_>) -> OwnedValue {
    value.try_to_owned().unwrap()
  }

  #[test]
  fn agent_owned_secrets() {
    let wifi = HashMap::from([
      ("psk".to_owned(), entry("hunter22".into())),
      ("psk-flags".to_owned(), entry(1u32.into())),
      ("wep-key0".to_owned(), entry("abc".into())),
      ("wep-key0-flags".to_owned(), entry(0u32.into())),
      // agent owned but "always ask"
      ("leap-password".to_owned(), entry("x".into())),
      ("leap-password-flags".to_owned(), entry(3u32.into())),
    ]);
    let data = HashMap::from([
      ("stoken_string-flags".to_owned(), "1".to_owned()),
      ("cookie-flags".to_owned(), "2".to_owned()),
    ]);
    let secrets = HashMap::from([
      ("stoken_string".to_owned(), "seed".to_owned()),
      ("cookie".to_owned(), "c".to_owned()),
      ("password".to_owned(), "system owned".to_owned()),
    ]);
    let vpn = HashMap::from([
      ("data".to_owned(), owned_dict(data)),
      ("secrets".to_owned(), owned_dict(secrets)),
    ]);
    let connection = SettingsMap::from([
      ("802-11-wireless-security".to_owned(), wifi),
      (VPN_SETTING.to_owned(), vpn),
    ]);
    assert_eq!(
      agent_owned(&connection),
      vec![
        (
          "802-11-wireless-security".into(),
          "psk".into(),
          "hunter22".into()
        ),
        ("vpn".into(), "stoken_string".into(), "seed".into()),
      ]
    );
    assert_eq!(vpn_dict(&connection, "data")["cookie-flags"], "2");
  }
}
