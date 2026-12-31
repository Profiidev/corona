use std::{cmp::Reverse, collections::HashMap, ops::Deref};

use anyhow::Result;
use corona_utils::error::ErrorLogExt;
use cosmic_dbus_networkmanager::{
  access_point::AccessPoint,
  device::{Device, wireless::WirelessDevice},
  interface::{
    access_point::AccessPointProxy,
    active_connection::ActiveConnectionProxy,
    device::{DeviceProxy, wireless::WirelessDeviceProxy},
    enums::{
      ActiveConnectionState, ApFlags, ApSecurityFlags, DeviceState, DeviceType, NmConnectivityState,
    },
    settings::{SettingsProxy, connection::ConnectionSettingsProxy},
  },
  nm::NetworkManager,
  settings::connection::{Connection as NmConnection, Settings},
};
use zbus::{Connection, proxy::CacheProperties, zvariant::OwnedObjectPath};

use crate::{
  actions,
  nl80211::AP_INTERFACE,
  state::{HotspotBand, HotspotInfo, Interface, InterfaceType, Vpn, VpnKind},
};

const VPN_TYPE: &str = "vpn";
const WIREGUARD_TYPE: &str = "wireguard";
pub(crate) const WIFI_SETTING: &str = "802-11-wireless";
/// 802-11-wireless.mode of an access point
pub(crate) const AP_MODE: &str = "ap";

impl Snapshot {
  /// what NM not running looks like
  pub(crate) fn offline() -> Self {
    Self {
      interfaces: Vec::new(),
      routing: Vec::new(),
      primary_interface: None,
      connectivity: NmConnectivityState::Unknown,
      connectivity_check: None,
      wifi_supported: false,
      wifi_enabled: false,
      primary_wifi: None,
      wifi_networks: Vec::new(),
      vpns: Vec::new(),
      hotspot: None,
      primary_wifi_frequency: None,
    }
  }
}

pub struct Snapshot {
  pub interfaces: Vec<Interface>,
  /// the connected interfaces of any kind, each a way for NM's forwarding to route
  pub routing: Vec<String>,
  pub primary_interface: Option<Interface>,
  pub connectivity: NmConnectivityState,
  pub connectivity_check: Option<String>,
  pub wifi_supported: bool,
  pub wifi_enabled: bool,
  pub primary_wifi: Option<Interface>,
  pub wifi_networks: Vec<WifiNetwork>,
  pub vpns: Vec<Vpn>,
  pub hotspot: Option<HotspotInfo>,
  /// MHz of the access point the primary wifi device is connected to
  pub primary_wifi_frequency: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum WifiStatus {
  Connected,
  NeedAuth,
  Connecting,
  Saved,
  New,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WifiNetwork {
  /// for display, invalid UTF-8 replaced
  pub ssid: String,
  /// the SSID as broadcast, what connecting and forgetting match on
  pub raw_ssid: Vec<u8>,
  pub strength: u8,
  /// needs a password or 802.1X credentials, open and OWE networks don't
  pub secured: bool,
  /// 802.1X: a new profile needs `connect_enterprise_wifi`, not `connect_wifi`
  pub enterprise: bool,
  pub status: WifiStatus,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WifiFailure {
  /// None when the attempt started and failed between two snapshots
  pub ssid: Option<String>,
  pub reason: FailReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailReason {
  /// no password given or the password was wrong
  NoSecrets,
  SsidNotFound,
  /// raw NMDeviceStateReason
  Other(u32),
}

impl From<u32> for FailReason {
  fn from(reason: u32) -> Self {
    // NM_DEVICE_STATE_REASON_NO_SECRETS / _SSID_NOT_FOUND
    match reason {
      7 => FailReason::NoSecrets,
      53 => FailReason::SsidNotFound,
      other => FailReason::Other(other),
    }
  }
}

/// the object went away between listing and reading it
pub(crate) fn is_gone(e: &anyhow::Error) -> bool {
  const GONE: [&str; 2] = [
    "org.freedesktop.DBus.Error.UnknownObject",
    "org.freedesktop.DBus.Error.UnknownMethod",
  ];
  match e.downcast_ref::<zbus::Error>() {
    Some(zbus::Error::FDO(e)) => matches!(**e, zbus::fdo::Error::UnknownObject(_)),
    Some(zbus::Error::MethodError(name, ..)) => GONE.contains(&name.as_str()),
    _ => false,
  }
}

/// a device that vanished meanwhile is skipped silently, any other failed read is logged and
/// skipped so one odd device does not fail the whole snapshot
fn skip_gone<T>(read: Result<Option<T>>) -> Option<T> {
  match read {
    Err(e) if is_gone(&e) => None,
    read => read.log_err().ok().flatten(),
  }
}

pub async fn snapshot(conn: &Connection) -> Result<Snapshot> {
  let nm = NetworkManager::new(conn).await?;

  let mut interfaces = Vec::new();
  let mut routing = Vec::new();
  for device in nm.devices().await? {
    if let Some(name) = skip_gone(routing_interface(&device).await) {
      routing.push(name);
    }
    if let Some(i) = skip_gone(read_device(device).await) {
      interfaces.push(i);
    }
  }
  sort_interfaces(&mut interfaces);

  let primary_path = nm.primary_connection().await?;
  // the primary connection can deactivate meanwhile, the activated interfaces stand in for it
  let primary_devices = if primary_path == OwnedObjectPath::default() {
    Vec::new()
  } else {
    async {
      ActiveConnectionProxy::builder(conn)
        .path(primary_path)?
        .cache_properties(CacheProperties::No)
        .build()
        .await?
        .devices()
        .await
    }
    .await
    .unwrap_or_default()
  };

  let primary_interface = interfaces
    .iter()
    .find(|i| primary_devices.contains(&i.path))
    .or_else(|| {
      interfaces
        .iter()
        .filter(|i| i.state == DeviceState::Activated)
        .min_by_key(|i| i.kind != InterfaceType::Wired)
    })
    .cloned();

  let wifi = || {
    interfaces
      .iter()
      .filter(|i| i.kind == InterfaceType::Wireless)
  };

  // any wifi device may run the hotspot, one beside the primary leaves it connected
  let mut hotspot = None;
  for device in wifi() {
    if let Some(info) = skip_gone(read_hotspot(conn, device).await) {
      hotspot = Some((device.path.clone(), info));
      break;
    }
  }
  let hotspot_path = hotspot.as_ref().map(|(path, _)| path);
  // neither the hotspot's device nor the interface corona adds for one connect to networks
  let client = |i: &&Interface| Some(&i.path) != hotspot_path && i.name != AP_INTERFACE;

  let primary_wifi = primary_interface
    .clone()
    .filter(|i| i.kind == InterfaceType::Wireless && client(&i))
    .or_else(|| {
      wifi()
        .filter(client)
        .find(|i| i.state == DeviceState::Activated)
        .cloned()
    })
    .or_else(|| wifi().filter(client).find(|i| i.usable()).cloned())
    // the only wifi device runs the hotspot
    .or_else(|| wifi().find(|i| Some(&i.path) == hotspot_path).cloned());
  let primary_wifi_frequency = match &primary_wifi {
    Some(device)
      if device.state == DeviceState::Activated && Some(&device.path) != hotspot_path =>
    {
      frequency(conn, device).await.log_err().ok().flatten()
    }
    _ => None,
  };

  let wifi_supported = interfaces
    .iter()
    .any(|i| i.kind == InterfaceType::Wireless && i.state != DeviceState::Unmanaged);

  // an access point does not scan, its list is stale
  let wifi_networks = match &primary_wifi {
    Some(device) if Some(&device.path) != hotspot_path => wifi_networks(conn, device)
      .await
      .log_err()
      .unwrap_or_default(),
    _ => Vec::new(),
  };

  Ok(Snapshot {
    interfaces,
    routing,
    primary_interface,
    connectivity: nm.connectivity().await?,
    connectivity_check: connectivity_check(&nm).await,
    wifi_supported,
    wifi_enabled: nm.wireless_enabled().await?,
    primary_wifi,
    wifi_networks,
    vpns: vpns(conn, &nm).await.log_err().unwrap_or_default(),
    hotspot: hotspot.map(|(_, info)| info),
    primary_wifi_frequency,
  })
}

/// the device's active connection, when its profile is an access point
async fn read_hotspot(conn: &Connection, device: &Interface) -> Result<Option<HotspotInfo>> {
  let active = DeviceProxy::builder(conn)
    .path(device.path.clone())?
    .cache_properties(CacheProperties::No)
    .build()
    .await?
    .active_connection()
    .await?;
  if active == OwnedObjectPath::default() {
    return Ok(None);
  }
  let active = ActiveConnectionProxy::builder(conn)
    .path(active)?
    .cache_properties(CacheProperties::No)
    .build()
    .await?;
  let connection_path = active.connection_().await?;
  let settings = ConnectionSettingsProxy::builder(conn)
    .path(connection_path.clone())?
    .cache_properties(CacheProperties::No)
    .build()
    .await?
    .get_settings()
    .await?;
  let auto_off = actions::auto_off(&settings);
  let corona = settings
    .get("connection")
    .and_then(|connection| connection.get("id"))
    .and_then(|id| <&str>::try_from(&**id).ok())
    == Some(actions::HOTSPOT_ID);
  let wifi = Settings::new(settings)
    .wifi
    .filter(|wifi| wifi.mode.as_deref() == Some(AP_MODE));
  let Some(wifi) = wifi else {
    return Ok(None);
  };
  Ok(Some(HotspotInfo {
    active: ActiveConnectionState::from(active.state().await?) == ActiveConnectionState::Activated,
    ssid: String::from_utf8_lossy(&wifi.ssid.unwrap_or_default()).into_owned(),
    band: HotspotBand::from_setting(wifi.band.as_deref()),
    connection_path,
    interface: device.name.clone(),
    auto_off,
    corona,
    channel: wifi.channel,
  }))
}

/// the frequency of the access point `device` is connected to
pub(crate) async fn frequency(conn: &Connection, device: &Interface) -> Result<Option<u32>> {
  let access_point = WirelessDeviceProxy::builder(conn)
    .path(device.path.clone())?
    .cache_properties(CacheProperties::No)
    .build()
    .await?
    .active_access_point()
    .await?;
  if access_point == OwnedObjectPath::default() {
    return Ok(None);
  }
  let frequency = AccessPointProxy::builder(conn)
    .path(access_point)?
    .cache_properties(CacheProperties::No)
    .build()
    .await?
    .frequency()
    .await?;
  Ok(Some(frequency))
}

async fn connectivity_check(nm: &NetworkManager<'_>) -> Option<String> {
  let enabled = nm.connectivity_check_enabled().await.unwrap_or_default()
    && nm.connectivity_check_available().await.unwrap_or_default();
  let uri = nm.connectivity_check_uri().await.ok()?;
  (enabled && !uri.is_empty()).then_some(uri)
}

async fn vpns(conn: &Connection, nm: &NetworkManager<'_>) -> Result<Vec<Vpn>> {
  let mut active = HashMap::new();
  for connection in nm.active_connections().await? {
    if let (Ok(uuid), Ok(state)) = (connection.uuid().await, connection.state().await) {
      active.insert(uuid, state);
    }
  }

  let settings = SettingsProxy::builder(conn)
    .cache_properties(CacheProperties::No)
    .build()
    .await?;
  let mut vpns = Vec::new();
  for path in settings.list_connections().await? {
    let Ok(profile) = profile(conn, path).await else {
      continue;
    };
    let Some(connection) = profile.connection else {
      continue;
    };
    let kind = match connection.type_.as_deref() {
      Some(VPN_TYPE) => VpnKind::Plugin,
      Some(WIREGUARD_TYPE) => VpnKind::WireGuard,
      _ => continue,
    };
    let (Some(name), Some(uuid)) = (connection.id, connection.uuid) else {
      continue;
    };
    vpns.push(Vpn {
      state: active
        .get(&uuid)
        .copied()
        .unwrap_or(ActiveConnectionState::Deactivated),
      uuid,
      name,
      kind,
      last_used: connection.timestamp.unwrap_or_default(),
    });
  }
  sort_vpns(&mut vpns);
  Ok(vpns)
}

/// up or going up or down first, then by last activation, never used last, then by name
fn sort_vpns(vpns: &mut [Vpn]) {
  vpns.sort_by(|a, b| {
    let key = |v: &Vpn| {
      (
        matches!(
          v.state,
          ActiveConnectionState::Deactivated | ActiveConnectionState::Unknown
        ),
        Reverse(v.last_used),
      )
    };
    key(a).cmp(&key(b)).then_with(|| a.name.cmp(&b.name))
  });
}

/// connected or changing first, then ready to connect, then unusable; stable, NM order stays
fn sort_interfaces(interfaces: &mut [Interface]) {
  interfaces.sort_by_key(|i| match i.state {
    DeviceState::Disconnected | DeviceState::Failed => 1,
    DeviceState::Unmanaged | DeviceState::Unavailable | DeviceState::Unknown => 2,
    _ => 0,
  });
}

/// the interface a connected device routes through: Ethernet, wifi, a VPN's tunnel, a bridge,
/// VLAN or bond, a modem's ppp0. Any tunnel counts, a VPN plugin's shows unmanaged on older NM.
/// Unmanaged devices count too (e.g. wg-quick's wg0): the global ip_forward flip opens them as well
async fn routing_interface(device: &Device<'_>) -> Result<Option<String>> {
  let routes = matches!(
    device.state().await?,
    DeviceState::Activated | DeviceState::Unmanaged
  ) || device.device_type().await? == DeviceType::TunTap;
  if !routes {
    return Ok(None);
  }
  let name = match device.ip_interface().await {
    Ok(name) if !name.is_empty() => name,
    _ => device.interface().await?,
  };
  Ok((name != "lo").then_some(name))
}

async fn read_device(device: Device<'_>) -> Result<Option<Interface>> {
  let kind = match device.device_type().await? {
    DeviceType::Ethernet => InterfaceType::Wired,
    DeviceType::Wifi => InterfaceType::Wireless,
    _ => return Ok(None),
  };

  let config = device.ip4_config().await?;
  let ip = if config.inner().path() == OwnedObjectPath::default().deref() {
    None
  } else {
    config.address_data().await?.first().copied()
  };

  Ok(Some(Interface {
    path: device.inner().path().to_owned().into(),
    name: device.interface().await?,
    ip,
    kind,
    state: device.state().await?,
  }))
}

async fn wifi_networks(conn: &Connection, device: &Interface) -> Result<Vec<WifiNetwork>> {
  let wireless: WirelessDevice = WirelessDeviceProxy::builder(conn)
    .path(device.path.clone())?
    .cache_properties(CacheProperties::No)
    .build()
    .await?
    .into();
  let device: Device = DeviceProxy::builder(conn)
    .path(device.path.clone())?
    .cache_properties(CacheProperties::No)
    .build()
    .await?
    .into();

  let available = device.available_connections().await?;

  let mut saved = Vec::new();
  for conn in available {
    if let Ok(Some(ssid)) = saved_ssid(&conn).await {
      saved.push(ssid);
    }
  }

  let active = wireless.active_access_point().await?;
  let device_status = match device.state().await? {
    DeviceState::Activated => Some(WifiStatus::Connected),
    DeviceState::NeedAuth => Some(WifiStatus::NeedAuth),
    DeviceState::Prepare
    | DeviceState::Config
    | DeviceState::IpConfig
    | DeviceState::IpCheck
    | DeviceState::Secondaries => Some(WifiStatus::Connecting),
    _ => None,
  };
  let mut networks: Vec<WifiNetwork> = Vec::new();
  for ap in wireless.get_access_points().await? {
    let active_status = device_status.filter(|_| ap.inner().path() == active.inner().path());
    // an AP can vanish between listing and reading, skip it
    let Ok(AccessPointInfo {
      ssid,
      strength,
      secured,
      enterprise,
    }) = read_access_point(&ap).await
    else {
      continue;
    };
    if ssid.is_empty() {
      continue;
    }

    let status = if let Some(status) = active_status {
      status
    } else if saved.contains(&ssid) {
      WifiStatus::Saved
    } else {
      WifiStatus::New
    };
    match networks.iter_mut().find(|n| n.raw_ssid == ssid) {
      Some(n) => {
        n.strength = n.strength.max(strength);
        n.secured |= secured;
        n.enterprise |= enterprise;
        n.status = n.status.min(status);
      }
      None => networks.push(WifiNetwork {
        ssid: String::from_utf8_lossy(&ssid).into_owned(),
        raw_ssid: ssid,
        strength,
        secured,
        enterprise,
        status,
      }),
    }
  }

  // the SSID last, so equal networks keep their order whatever order NM lists them in
  networks.sort_by(|a, b| {
    (a.status, Reverse(a.strength), &a.raw_ssid).cmp(&(b.status, Reverse(b.strength), &b.raw_ssid))
  });
  Ok(networks)
}

pub(crate) async fn profile(conn: &Connection, path: OwnedObjectPath) -> Result<Settings> {
  let settings = ConnectionSettingsProxy::builder(conn)
    .path(path)?
    .cache_properties(CacheProperties::No)
    .build()
    .await?
    .get_settings()
    .await?;
  Ok(Settings::new(settings))
}

pub async fn saved_ssid(conn: &NmConnection<'_>) -> Result<Option<Vec<u8>>> {
  let settings = conn.get_settings().await?;
  let settings = Settings::new(settings);
  Ok(profile_ssid(settings))
}

/// the SSID of a client profile: an access point or ad-hoc one is no saved network
fn profile_ssid(settings: Settings) -> Option<Vec<u8>> {
  settings
    .wifi
    .filter(|wifi| !matches!(wifi.mode.as_deref(), Some(AP_MODE | "adhoc")))
    .and_then(|wifi| wifi.ssid)
}

pub struct AccessPointInfo {
  pub ssid: Vec<u8>,
  pub strength: u8,
  pub secured: bool,
  pub enterprise: bool,
}

pub async fn read_access_point(ap: &AccessPoint<'_>) -> Result<AccessPointInfo> {
  let security = ap.wpa_flags().await? | ap.rsn_flags().await?;
  let needs_credentials = ApSecurityFlags::KEY_MGMTPSK
    | ApSecurityFlags::KEY_MGMT_802_1X
    | ApSecurityFlags::KEY_MGMT_SAE
    | ApSecurityFlags::KEY_MGMT_EAP_SUITE_B_192;
  // WEP only sets the privacy flag, without any WPA/RSN key management
  let wep = security.is_empty() && ap.flags().await?.contains(ApFlags::PRIVACY);
  let secured = wep || security.intersects(needs_credentials);
  let enterprise = security
    .intersects(ApSecurityFlags::KEY_MGMT_802_1X | ApSecurityFlags::KEY_MGMT_EAP_SUITE_B_192);

  Ok(AccessPointInfo {
    ssid: ap.ssid().await?,
    strength: ap.strength().await?,
    secured,
    enterprise,
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn access_point_profiles_are_not_saved_networks() {
    use cosmic_dbus_networkmanager::settings::connection::WifiSettings;
    let profile = |mode: Option<&str>| Settings {
      wifi: Some(WifiSettings {
        ssid: Some(b"net".to_vec()),
        mode: mode.map(Into::into),
        ..Default::default()
      }),
      ..Default::default()
    };
    assert_eq!(profile_ssid(profile(None)), Some(b"net".to_vec()));
    assert_eq!(
      profile_ssid(profile(Some("infrastructure"))),
      Some(b"net".to_vec())
    );
    assert_eq!(profile_ssid(profile(Some(AP_MODE))), None);
    assert_eq!(profile_ssid(profile(Some("adhoc"))), None);
  }

  #[test]
  fn gone_errors() {
    let fdo = |e| anyhow::Error::from(zbus::Error::FDO(Box::new(e)));
    assert!(is_gone(&fdo(zbus::fdo::Error::UnknownObject("x".into()))));
    assert!(!is_gone(&fdo(zbus::fdo::Error::Failed("x".into()))));
    let method = |name: &'static str| {
      let msg = zbus::message::Message::method_call("/", "M")
        .unwrap()
        .build(&())
        .unwrap();
      anyhow::Error::from(zbus::Error::MethodError(
        zbus::names::OwnedErrorName::try_from(name).unwrap(),
        None,
        msg,
      ))
    };
    assert!(is_gone(&method("org.freedesktop.DBus.Error.UnknownMethod")));
    assert!(!is_gone(&method("org.freedesktop.DBus.Error.Failed")));
  }

  #[test]
  fn fail_reasons() {
    assert_eq!(FailReason::from(7), FailReason::NoSecrets);
    assert_eq!(FailReason::from(53), FailReason::SsidNotFound);
    assert_eq!(FailReason::from(0), FailReason::Other(0));
    assert_eq!(FailReason::from(u32::MAX), FailReason::Other(u32::MAX));
  }

  #[test]
  fn vpns_sort_active_then_recent() {
    let vpn = |name: &str, state, last_used| Vpn {
      uuid: name.into(),
      name: name.into(),
      kind: VpnKind::Plugin,
      state,
      last_used,
    };
    let mut vpns = [
      vpn("never-b", ActiveConnectionState::Deactivated, 0),
      vpn("never-a", ActiveConnectionState::Deactivated, 0),
      vpn("old", ActiveConnectionState::Deactivated, 10),
      vpn("recent", ActiveConnectionState::Deactivated, 20),
      vpn("up", ActiveConnectionState::Activated, 5),
      vpn("going", ActiveConnectionState::Activating, 0),
    ];
    sort_vpns(&mut vpns);
    let names: Vec<_> = vpns.iter().map(|v| v.name.as_str()).collect();
    assert_eq!(
      names,
      ["up", "going", "recent", "old", "never-a", "never-b"]
    );
  }

  #[test]
  fn interfaces_sort_connected_first() {
    let interface = |name: &str, state| Interface {
      path: OwnedObjectPath::default(),
      name: name.into(),
      ip: None,
      kind: InterfaceType::Wired,
      state,
    };
    let mut interfaces = [
      interface("unmanaged", DeviceState::Unmanaged),
      interface("down", DeviceState::Disconnected),
      interface("up", DeviceState::Activated),
      interface("failed", DeviceState::Failed),
      interface("connecting", DeviceState::IpConfig),
    ];
    sort_interfaces(&mut interfaces);
    let names: Vec<_> = interfaces.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["up", "connecting", "down", "failed", "unmanaged"]);
  }

  #[test]
  fn statuses_sort_by_relevance() {
    let mut all = [
      WifiStatus::New,
      WifiStatus::Saved,
      WifiStatus::Connecting,
      WifiStatus::NeedAuth,
      WifiStatus::Connected,
    ];
    all.sort();
    assert_eq!(
      all,
      [
        WifiStatus::Connected,
        WifiStatus::NeedAuth,
        WifiStatus::Connecting,
        WifiStatus::Saved,
        WifiStatus::New
      ]
    );
  }
}
