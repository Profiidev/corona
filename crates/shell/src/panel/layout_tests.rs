//! Every control center page, laid out with the font the shell uses and full lists, must
//! fit its panel: nothing it paints may reach below it, except what its scroll areas clip.
//! The vertical layout is snapshotted, so a dependency bump that moves anything shows up.
//!
//! `cargo insta review` accepts changed snapshots.

use std::{
  borrow::Cow,
  fmt::Write as _,
  sync::{Arc, Mutex},
};

use corona_surface::{
  control_center::{ControlCenterLayout, ControlCenterPage, Standalone},
  panel::Panel,
};
use corona_utils::test_bus::TestBus;
use gpui_kit::{
  AnyWindowHandle, App, AppContext, Bounds, ContentMask, Context, DevicePixels, Entity,
  HeadlessAppContext, HeadlessAtlas, IntoElement, ParentElement, PlatformAtlas,
  PlatformHeadlessRenderer, Render, ScaledPixels, Scene, Size, Styled, Window, component::Theme,
  div, px, size,
};
use zbus::Connection;

/// The shell's UI font: `.SystemUIFont` resolves to it through fontconfig
const FONT: &str = "DejaVu Sans";
const FONTS: [&[u8]; 2] = [
  include_bytes!("../../tests/fonts/DejaVuSans.ttf"),
  include_bytes!("../../tests/fonts/DejaVuSans-Bold.ttf"),
];
const LOCALES: [&str; 2] = ["en", "de"];

/// Below the panel, so what overflows it is still painted and seen
const SPARE: f32 = 200.;
/// The panel's own padding around the page
const PADDING: f32 = 8.;
/// Layout rounds to whole pixels, this is not an overflow
const TOLERANCE: f32 = 0.5;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
  Box,
  Text,
  Icon,
  Line,
}

/// What a frame painted, each clipped to its mask: scroll areas cut off what they scroll
type Painted = Arc<Mutex<Vec<(Kind, Bounds<ScaledPixels>)>>>;

/// Set to a directory, the pages are also drawn there as PNGs to look at
const PNGS: &str = "CORONA_LAYOUT_PNGS";

/// Records the last frame, and draws it only with a GPU renderer for [`PNGS`]
struct Recorder {
  frame: Painted,
  gpu: Option<Box<dyn PlatformHeadlessRenderer>>,
  atlas: Arc<dyn PlatformAtlas>,
}

impl PlatformHeadlessRenderer for Recorder {
  fn render_scene_to_image(
    &mut self,
    scene: &Scene,
    size: Size<DevicePixels>,
  ) -> anyhow::Result<image::RgbaImage> {
    self.render_scene(scene, size)?;
    match &mut self.gpu {
      Some(gpu) => gpu.render_scene_to_image(scene, size),
      None => Ok(image::RgbaImage::new(1, 1)),
    }
  }

  fn render_scene(&mut self, scene: &Scene, _: Size<DevicePixels>) -> anyhow::Result<()> {
    let clip = |bounds: Bounds<ScaledPixels>, mask: &ContentMask<ScaledPixels>| {
      let shown = bounds.intersect(&mask.bounds);
      (!shown.is_empty()).then_some(shown)
    };
    let mut frame = Vec::new();
    let mut add = |kind, bounds, mask| frame.extend(clip(bounds, mask).map(|b| (kind, b)));
    // shadows fall outside the element by design
    for q in &scene.quads {
      add(Kind::Box, q.bounds, &q.content_mask);
    }
    for s in &scene.monochrome_sprites {
      add(Kind::Text, s.bounds, &s.content_mask);
    }
    for s in &scene.subpixel_sprites {
      add(Kind::Text, s.bounds, &s.content_mask);
    }
    for s in &scene.polychrome_sprites {
      add(Kind::Icon, s.bounds, &s.content_mask);
    }
    // the painted path keeps its geometry private, its paint has it
    let mut paints = Vec::new();
    for p in &scene.paths {
      p.append_to(&mut paints, &mut Vec::new(), &mut Vec::new());
    }
    for p in &paints {
      add(Kind::Line, p.bounds, &p.content_mask);
    }
    for u in &scene.underlines {
      add(Kind::Line, u.bounds, &u.content_mask);
    }
    for s in &scene.surfaces {
      add(Kind::Icon, s.bounds, &s.content_mask);
    }
    *self.frame.lock().unwrap() = frame;
    Ok(())
  }

  fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
    self.atlas.clone()
  }
}

/// An app whose text is shaped with the real font, not gpui's fixed-width stand-in, and
/// whose windows record what they paint
fn app() -> (HeadlessAppContext, Painted) {
  let frame = Painted::default();
  let recorded = frame.clone();
  let text = gpui_wgpu::CosmicTextSystem::new_without_system_fonts(FONT);
  let assets = Arc::new(corona_components::assets::Assets);
  let mut cx = HeadlessAppContext::with_platform(Arc::new(text), assets, move || {
    let gpu = match std::env::var_os(PNGS) {
      Some(_) => gpui_kit::platform::current_headless_renderer()?,
      None => None,
    };
    let atlas = match &gpu {
      Some(gpu) => gpu.sprite_atlas(),
      None => Arc::new(HeadlessAtlas::default()),
    };
    Ok(Some(Box::new(Recorder {
      frame: recorded.clone(),
      gpu,
      atlas,
    }) as Box<dyn PlatformHeadlessRenderer>))
  });
  cx.allow_parking();
  cx.update(|cx| {
    cx.text_system()
      .add_fonts(FONTS.iter().map(|f| Cow::Borrowed(*f)).collect())
      .unwrap();
    gpui_kit::init(cx);
    cx.set_global(corona_config::Config::default());
    corona_components::assets::load(cx).unwrap();
    Theme::global_mut(cx).font_family = FONT.into();
  });
  (cx, frame)
}

/// Hides the machine's icon themes and caches, which would draw app icons on one host
/// and a letter on another. Nextest runs each test in its own process.
fn no_host_files() -> tempfile::TempDir {
  let dir = tempfile::tempdir().unwrap();
  for var in ["HOME", "XDG_DATA_HOME", "XDG_DATA_DIRS", "XDG_CACHE_HOME"] {
    unsafe { std::env::set_var(var, dir.path()) };
  }
  dir
}

/// The page as its standalone panel draws it
struct Host<P: ControlCenterPage> {
  page: Entity<P>,
}

impl<P: ControlCenterPage> Render for Host<P> {
  fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
    div()
      .w(px(Standalone::<P>::WIDTH))
      .h(px(P::HEIGHT))
      .p_2()
      .child(ControlCenterLayout::new(P::ID).content(self.page.clone()))
  }
}

/// Lays `P` out after `setup` started its services and `fill` gave them data, checks it fits and snapshots it, in each
/// locale. `dynamic` pages show the date or time: only their larger boxes are snapshotted.
fn check<P: ControlCenterPage>(
  dynamic: bool,
  setup: impl Fn(&mut App, &Connection),
  fill: impl Fn(&mut App),
) {
  let _host = no_host_files();
  for locale in LOCALES {
    rust_i18n::set_locale(locale);
    let (mut cx, frame) = app();
    let (_bus, conn) = TestBus::with_conn();
    cx.update(|cx| setup(cx, &conn));
    cx.run_until_parked();
    cx.update(|cx| fill(cx));
    cx.run_until_parked();

    let window: AnyWindowHandle = cx
      .open_window(
        size(px(Standalone::<P>::WIDTH), px(P::HEIGHT + SPARE)),
        |window, cx| {
          let page = cx.new(|cx| P::init(window, cx));
          cx.new(|_| Host { page })
        },
      )
      .unwrap()
      .into();
    cx.run_until_parked();
    let scale = cx
      .update_window(window, |_, window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
        // hands the frame to the recorder
        let image = window.render_to_image().unwrap();
        if let Some(dir) = std::env::var_os(PNGS) {
          let path = std::path::Path::new(&dir).join(format!("{}_{locale}.png", P::ID));
          image.save(path).unwrap();
        }
        window.scale_factor()
      })
      .unwrap();

    let painted = frame.lock().unwrap().clone();
    assert!(!painted.is_empty(), "{} painted nothing", P::ID);
    let layout = measure(&painted, scale, P::HEIGHT - PADDING, dynamic);
    assert!(
      layout.overflow.is_empty(),
      "{} ({locale}) paints past its {}px panel:\n{}",
      P::ID,
      P::HEIGHT,
      layout.overflow.join("\n")
    );
    insta::assert_snapshot!(format!("{}_{locale}", P::ID), layout.snapshot);
  }
}

struct Layout {
  overflow: Vec<String>,
  snapshot: String,
}

/// What reaches below `bottom`, and the vertical layout: boxes, and text by line
fn measure(
  painted: &[(Kind, Bounds<ScaledPixels>)],
  scale: f32,
  bottom: f32,
  dynamic: bool,
) -> Layout {
  let mut spans: Vec<(Kind, f32, f32)> = painted
    .iter()
    .map(|(kind, b)| (*kind, b.top().0 / scale, b.bottom().0 / scale))
    .collect();
  spans.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));

  let mut overflow: Vec<String> = spans
    .iter()
    .filter(|(_, _, end)| *end > bottom + TOLERANCE)
    .map(|(kind, top, end)| {
      format!(
        "  {} at {top:.1}..{end:.1}: {:.1}px past",
        name(*kind),
        end - bottom
      )
    })
    .collect();
  overflow.dedup();
  if overflow.len() > 10 {
    let more = overflow.len() - 10;
    overflow.truncate(10);
    overflow.push(format!("  and {more} more"));
  }

  // glyphs of one line overlap vertically, they become one row
  let mut rows: Vec<(Kind, f32, f32)> = Vec::new();
  for (kind, top, end) in spans {
    // what shows the time changes with it: only the cards, rows and buttons around it
    if dynamic && (kind != Kind::Box || end - top < 16.) {
      continue;
    }
    match rows.last_mut() {
      Some(last) if kind != Kind::Box && last.0 == kind && top < last.2 => last.2 = last.2.max(end),
      _ => rows.push((kind, top, end)),
    }
  }
  let mut rows: Vec<_> = rows
    .into_iter()
    .map(|(kind, top, end)| (top.round() as i32, (end - top).round() as i32, kind))
    .collect();
  rows.sort();
  let mut snapshot = String::new();
  for group in rows.chunk_by(|a, b| a == b) {
    let (top, height, kind) = group[0];
    let _ = write!(snapshot, "{top:>4} +{height:<3} {}", name(kind));
    if group.len() > 1 {
      let _ = write!(snapshot, " x{}", group.len());
    }
    snapshot.push('\n');
  }
  Layout { overflow, snapshot }
}

fn name(kind: Kind) -> &'static str {
  match kind {
    Kind::Box => "box",
    Kind::Text => "text",
    Kind::Icon => "icon",
    Kind::Line => "line",
  }
}

/// Every service, filled with what makes the pages longest
mod fixture {
  use std::{
    rc::Rc,
    time::{Duration, Instant, SystemTime},
  };

  use corona_bluez::{Adapter, Device};
  use corona_brightness::{Display, DisplayKind, Nightlight};
  use corona_clipboard::{ClipboardHistory, Store};
  use corona_compositor::Compositor;
  use corona_mpris::{PlaybackStatus, Player};
  use corona_network_manager::{
    ActiveConnectionState, DeviceState, Interface, InterfaceType, NetworkManager,
    NmConnectivityState, Vpn, VpnKind, WifiNetwork, WifiStatus,
  };
  use corona_notifications::{Action, Notification, NotificationsExt, Urgency};
  use corona_pipewire::{AudioNode, NodeType, Pipewire};
  use corona_power::{
    Battery, BatteryLevel, BatteryState, BatteryType, KeyboardBacklight, PowerDevice, Profiles,
  };
  use corona_printing::{Job, JobState, Marker, Printer, PrinterState};
  use corona_surface::testing::{FakeCompositor, monitor};
  use corona_sysinfo::{Disk, Gpu, GpuSample, GpuVendor, Sample, SystemInfo};
  use corona_udisks::Udisks;
  use corona_utils::Buses;
  use corona_weather::{Current, Day, Hour, Location, Units, Weather, WeatherExt};
  use gpui_kit::BorrowAppContext;
  use zbus::zvariant::OwnedObjectPath;

  use super::*;
  use crate::panel::disks::model::tests::stick;

  fn path(p: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(p).unwrap()
  }

  /// About `minutes` ago, so "ago" labels read the same every run
  fn ago(minutes: u64) -> SystemTime {
    SystemTime::now() - Duration::from_secs(minutes * 60)
  }

  pub(super) fn all(cx: &mut App, conn: &Connection) {
    let buses = Buses {
      system: conn.clone(),
      session: conn.clone(),
    };
    let fg = cx.foreground_executor().clone();
    fg.block_on(corona_notifications::connect(cx, conn, false))
      .unwrap();
    corona_weather::init(cx, &buses);
    bluetooth(cx, conn);
    power(cx, conn);
    media(cx, conn);

    compositor(cx);
    network(cx, conn);
    audio(cx);
    brightness(cx, conn);
    sysinfo(cx);
    printers(cx);
    disks(cx, conn);
    clipboard(cx);
    corona_idle::fake(cx);
    crate::dashboard::register_all(cx);
  }

  /// Replaces what notifications and weather fetched from the empty bus and net
  pub(super) fn fill(cx: &mut App) {
    notifications(cx);
    weather(cx);
  }

  fn compositor(cx: &mut App) {
    let fake = FakeCompositor {
      monitors: vec![monitor("DP-1"), monitor("HDMI-A-1"), monitor("eDP-1")],
      ..Default::default()
    };
    let compositor = Compositor::new(cx, Rc::new(fake)).unwrap();
    cx.set_global(compositor);
  }

  fn interface(name: &str, kind: InterfaceType, state: DeviceState) -> Interface {
    Interface {
      path: path(&format!(
        "/org/freedesktop/NetworkManager/Devices/{}",
        name.len()
      )),
      name: name.into(),
      ip: None,
      kind,
      state,
    }
  }

  fn wifi(ssid: &str, strength: u8, status: WifiStatus) -> WifiNetwork {
    WifiNetwork {
      ssid: ssid.into(),
      raw_ssid: ssid.as_bytes().to_vec(),
      strength,
      secured: true,
      enterprise: false,
      status,
    }
  }

  fn vpn(name: &str, kind: VpnKind, state: ActiveConnectionState) -> Vpn {
    Vpn {
      uuid: name.into(),
      name: name.into(),
      kind,
      state,
      last_used: 0,
    }
  }

  fn network(cx: &mut App, conn: &Connection) {
    let nm = NetworkManager::fake(conn, cx);
    let wired = interface("enp6s0", InterfaceType::Wired, DeviceState::Activated);
    let wireless = interface("wlp5s0", InterfaceType::Wireless, DeviceState::Activated);
    nm.interfaces.write(
      cx,
      vec![
        wired.clone(),
        wireless.clone(),
        interface("tailscale0", InterfaceType::Wired, DeviceState::Unmanaged),
        interface(
          "enp0s20f0u1",
          InterfaceType::Wired,
          DeviceState::Unavailable,
        ),
      ],
    );
    nm.primary_interface.write(cx, Some(wired));
    nm.connectivity.write(cx, NmConnectivityState::Full);
    nm.wifi_supported.write(cx, true);
    nm.wifi_enabled.write(cx, true);
    nm.primary_wifi.write(cx, Some(wireless));
    nm.wifi_networks.write(
      cx,
      vec![
        wifi("FRITZ!Box 6660 Cable SQ", 90, WifiStatus::Connected),
        wifi("HA IOT", 70, WifiStatus::Saved),
        wifi(
          "A network with a really very long name",
          60,
          WifiStatus::New,
        ),
        wifi("Vodafone Hotspot", 50, WifiStatus::New),
        wifi("eduroam", 40, WifiStatus::New),
        wifi("DIRECT-42-HP OfficeJet", 30, WifiStatus::New),
        wifi("Neighbour", 20, WifiStatus::New),
        wifi("Guest", 10, WifiStatus::New),
      ],
    );
    nm.vpns.write(
      cx,
      vec![
        vpn("Work", VpnKind::Plugin, ActiveConnectionState::Activated),
        vpn(
          "de-217.protonvpn.udp",
          VpnKind::Plugin,
          ActiveConnectionState::Deactivated,
        ),
        vpn(
          "wg-home",
          VpnKind::WireGuard,
          ActiveConnectionState::Deactivated,
        ),
        vpn(
          "wg-office",
          VpnKind::WireGuard,
          ActiveConnectionState::Deactivated,
        ),
      ],
    );
    cx.set_global(nm);
  }

  fn node(id: u32, kind: NodeType, description: &str, app: &str) -> AudioNode {
    AudioNode {
      id,
      serial: id.into(),
      kind,
      name: format!("node.{id}"),
      description: description.into(),
      nickname: None,
      device: None,
      profile_device: None,
      volumes: vec![0.6, 0.6],
      mute: false,
      app: if app.is_empty() {
        vec![]
      } else {
        vec![app.into()]
      },
      pid: None,
      ready: true,
    }
  }

  fn audio(cx: &mut App) {
    corona_pipewire::fake(cx);
    let sinks = vec![
      node(
        1,
        NodeType::Sink,
        "Starship/Matisse HD Audio Controller Analog Stereo",
        "",
      ),
      node(2, NodeType::Sink, "HyperX Cloud Alpha Wireless", ""),
      node(3, NodeType::Sink, "LG HDR 4K (DisplayPort)", ""),
    ];
    let sources = vec![
      node(4, NodeType::Source, "HyperX Cloud Alpha Wireless Mono", ""),
      node(5, NodeType::Source, "Webcam C920 Analog Stereo", ""),
      node(6, NodeType::Source, "Monitor of LG HDR 4K", ""),
    ];
    let streams = (0..6)
      .map(|i| {
        node(
          10 + i,
          NodeType::Stream,
          "Playback",
          // no app the host has an icon for, CI has none
          &format!("Corona Test App {i}"),
        )
      })
      .collect();
    cx.update_global::<Pipewire, _>(|pw, cx| {
      pw.default_sink.write(cx, Some(sinks[0].clone()));
      pw.default_source.write(cx, Some(sources[0].clone()));
      pw.sinks.write(cx, sinks);
      pw.sources.write(cx, sources);
      pw.streams.write(cx, streams);
    });
  }

  fn brightness(cx: &mut App, conn: &Connection) {
    let display = |id: &str, output: &str, kind| Display {
      id: id.into(),
      output: Some(output.into()),
      name: None,
      kind,
      brightness: 60,
      max: 100,
      unavailable: None,
    };
    corona_brightness::fake(
      cx,
      conn,
      vec![
        display("backlight/intel_backlight", "eDP-1", DisplayKind::Backlight),
        display("ddc/5", "DP-1", DisplayKind::External),
        display("ddc/6", "HDMI-A-1", DisplayKind::External),
      ],
      Nightlight {
        available: true,
        on: true,
        temperature: 4000,
      },
    );
  }

  fn sysinfo(cx: &mut App) {
    let info = SystemInfo {
      os: "NixOS 26.05 (Yarara)".into(),
      kernel: "7.3.5".into(),
      hostname: "home".into(),
      cpu_model: "AMD Ryzen 9 7950X 16-Core Processor".into(),
      cpu_cores: 32,
      gpus: vec![Gpu {
        pci: "0000:03:00.0".into(),
        name: "AMD Radeon RX 7900 XTX".into(),
        vendor: GpuVendor::Amd,
        driver: Some("amdgpu".into()),
        measurable: true,
      }],
      compositor: Some("Hyprland 0.57.2".into()),
      installed: Some(SystemTime::UNIX_EPOCH),
      booted: ago(90),
    };
    let disk = |device: &str, mount: &str| Disk {
      device: device.into(),
      mount_point: mount.into(),
      file_system: "btrfs".into(),
      total: 2_000_000_000_000,
      available: 800_000_000_000,
    };
    let sample = Sample {
      cpu: 42.,
      cpu_cores: vec![42.; 32],
      cpu_frequency: 4_500_000_000,
      cpu_temperature: Some(61.),
      memory_used: 20_000_000_000,
      memory_total: 64_000_000_000,
      swap_used: 1_000_000_000,
      swap_total: 16_000_000_000,
      load: [2.5, 2.1, 1.8],
      network_rx: 1_200_000.,
      network_tx: 300_000.,
      disks: vec![disk("/dev/nvme0n1p2", "/"), disk("/dev/sda1", "/mnt/games")],
      gpus: vec![GpuSample {
        pci: "0000:03:00.0".into(),
        usage: Some(30.),
        temperature: Some(55.),
        vram_used: Some(8_000_000_000),
        vram_total: Some(24_000_000_000),
      }],
    };
    corona_sysinfo::fake(cx, info, sample);
  }

  fn printers(cx: &mut App) {
    let printer = |name: &str| Printer {
      name: name.into(),
      info: format!("{name} laser printer"),
      location: "2nd floor".into(),
      device_uri: "ipp://10.0.0.2/ipp/print".into(),
      state: PrinterState::Idle,
      reasons: vec![],
      accepting: true,
      offline: false,
      markers: vec![Marker {
        name: "Black".into(),
        level: Some(40),
        color: Some(0),
        kind: "toner".into(),
      }],
    };
    let job = |id: i32, state| Job {
      id,
      name: format!("Quarterly report draft {id}.pdf"),
      printer: "Office".into(),
      state,
      pages_done: Some(1),
      pages_total: Some(12),
      created: None,
    };
    corona_printing::Printing::fake(
      cx,
      vec![printer("Office"), printer("Home"), printer("Label")],
      vec![
        job(1, JobState::Processing),
        job(2, JobState::Pending),
        job(3, JobState::Pending),
        job(4, JobState::Held),
      ],
      vec![],
      vec![],
    );
  }

  fn disks(cx: &mut App, conn: &Connection) {
    let (drives, blocks) = stick();
    Udisks::fake(cx, conn, drives, blocks, vec![]);
  }

  fn clipboard(cx: &mut App) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    for i in 0..20 {
      store
        .add_text(
          &format!("clipboard entry {i}: some copied text that is long enough to be cut off"),
          "text/plain",
        )
        .unwrap();
    }
    ClipboardHistory::install(store, cx);
    // the store keeps its files open
    std::mem::forget(dir);
  }

  fn bluetooth(cx: &mut App, conn: &Connection) {
    let device = |i: usize, name: &str, paired: bool| Device {
      path: path(&format!("/org/bluez/hci0/dev_{i}")),
      address: format!("00:11:22:33:44:{i:02}"),
      name: name.into(),
      icon: Some("audio-headset".into()),
      paired,
      connected: paired && i == 0,
      trusted: paired,
      battery: paired.then_some(80),
      rssi: Some(-60),
    };
    let adapter = Adapter {
      path: path("/org/bluez/hci0"),
      name: "home".into(),
      powered: true,
      discoverable: false,
      discovering: true,
    };
    let names = [
      "WH-1000XM5",
      "MX Master 3S",
      "Xbox Wireless Controller",
      "Galaxy Buds2 Pro",
      "Keychron K2",
      "JBL Flip 6",
    ];
    let devices = (0..12)
      .map(|i| device(i, names[i % names.len()], i < 6))
      .collect();
    corona_bluez::fake(cx, conn, Some(adapter), devices);
  }

  fn power(cx: &mut App, conn: &Connection) {
    let power = corona_power::fake(cx, conn);
    power.battery.write(
      cx,
      Some(Battery {
        percentage: 64.,
        state: BatteryState::Discharging,
        time_to_empty: Some(Duration::from_secs(3 * 3600 + 25 * 60)),
        time_to_full: None,
        energy_rate: 12.5,
        energy: 40.,
        energy_full: 62.,
        energy_full_design: 70.,
        capacity: 88.,
        charge_threshold: None,
      }),
    );
    let device = |i: u32, model: &str, kind| PowerDevice {
      path: path(&format!("/org/freedesktop/UPower/devices/d{i}")),
      model: model.into(),
      kind,
      percentage: 55.,
      state: BatteryState::Discharging,
      level: BatteryLevel::None,
    };
    power.devices.write(
      cx,
      vec![
        device(1, "MX Master 3S", BatteryType::Mouse),
        device(2, "Keychron K2", BatteryType::Keyboard),
        device(3, "Xbox Wireless Controller", BatteryType::GamingInput),
        device(4, "WH-1000XM5", BatteryType::Unknown),
      ],
    );
    power.profiles.write(
      cx,
      Some(Profiles {
        active: "balanced".into(),
        available: vec![
          "power-saver".into(),
          "balanced".into(),
          "performance".into(),
        ],
        degraded: None,
      }),
    );
    power.keyboard_backlight.write(
      cx,
      Some(KeyboardBacklight {
        brightness: 1,
        max: 3,
      }),
    );
  }

  fn media(cx: &mut App, conn: &Connection) {
    let player = Player {
      name: "org.mpris.MediaPlayer2.spotify".into(),
      identity: "Corona Test Player".into(),
      status: PlaybackStatus::Playing,
      title: Some("A song title that is far too long to fit on one line of the card".into()),
      artists: vec![
        "First Artist".into(),
        "Second Artist".into(),
        "Third Artist".into(),
      ],
      album: Some("An album with a long name, deluxe edition".into()),
      art_url: None,
      length: Some(Duration::from_secs(245)),
      track_id: None,
      position: Duration::from_secs(61),
      position_at: Instant::now(),
      rate: 0.,
      volume: Some(0.7),
      shuffle: Some(false),
      loop_status: None,
      can_control: true,
      can_play: true,
      can_pause: true,
      can_go_next: true,
      can_go_previous: true,
      can_seek: true,
    };
    corona_mpris::fake(cx, conn, vec![player]);
  }

  fn notifications(cx: &mut App) {
    let notification = |id: u32| {
      Notification {
      id,
      app_name: format!("Corona Test App {id}"),
      app_icon: String::new(),
      image: None,
      summary: format!("A notification summary number {id} that runs long"),
      body: "The body of the notification, with enough words in it to wrap over more than one line of the card it is shown in.".into(),
      actions: vec![Action {
        key: "default".into(),
        label: "Open".into(),
      }],
      urgency: Urgency::Normal,
      desktop_entry: None,
      reply_placeholder: None,
      resident: false,
      suppress_sound: false,
      expire_timeout: -1,
      time: ago(5),
      read: false,
    }
    };
    let n = cx.notifications().clone();
    n.notifications
      .write(cx, (1..=6).map(notification).collect());
  }

  fn weather(cx: &mut App) {
    let day = |i: u32| Day {
      date: format!("2026-11-{:02}", 1 + i),
      max: 12.,
      min: -3.,
      code: [0, 3, 61, 71, 95, 45, 2][i as usize % 7],
      sunrise: Some(format!("2026-11-{:02}T07:30", 1 + i)),
      sunset: Some(format!("2026-11-{:02}T16:30", 1 + i)),
    };
    let hour = |i: u32| Hour {
      time: format!("2026-11-01T{:02}:00", i % 24),
      temperature: 8.,
      humidity: 70.,
      precipitation_probability: 40.,
      wind_speed: 12.,
      code: 3,
      is_day: (7..17).contains(&(i % 24)),
    };
    let weather = Weather {
      location: Location {
        name: "Berlin".into(),
        latitude: 52.52,
        longitude: 13.41,
        query: None,
      },
      units: Units::Metric,
      elevation: 34.,
      timezone: "Europe/Berlin".into(),
      timezone_abbreviation: "CET".into(),
      current: Current {
        time: "2026-11-01T12:00".into(),
        temperature: 8.,
        apparent_temperature: 5.,
        humidity: 70.,
        wind_speed: 12.,
        wind_direction: 225.,
        uv_index: 1.,
        code: 3,
        is_day: true,
      },
      hourly: (0..48).map(hour).collect(),
      daily: (0..7).map(day).collect(),
      fetched: SystemTime::now(),
    };
    let service = cx.weather().clone();
    service.error.write(cx, None);
    service.weather.write(cx, Some(weather));
  }
}

macro_rules! fits {
  ($($name:ident: $page:ty $(, $dynamic:ident)?;)*) => {
    $(
      #[test]
      fn $name() {
        check::<$page>(fits!(@dynamic $($dynamic)?), fixture::all, fixture::fill);
      }
    )*
  };
  (@dynamic dynamic) => { true };
  (@dynamic) => { false };
}

fits! {
  audio: crate::panel::audio::AudioPanel;
  bluetooth: crate::panel::bluetooth::BluetoothPanel;
  brightness: crate::panel::brightness::BrightnessPanel;
  calendar: crate::panel::calendar::CalendarPanel, dynamic;
  clipboard: crate::panel::clipboard::ClipboardPanel, dynamic;
  dashboard: corona_surface::dashboard::DashboardPanel, dynamic;
  disks: crate::panel::disks::DisksPanel;
  displays: crate::panel::displays::DisplaysPanel;
  hotspot: crate::panel::hotspot::HotspotPanel;
  media: crate::panel::media::MediaPanel, dynamic;
  network: crate::panel::network::NetworkPanel;
  notifications: crate::panel::notifications::NotificationsPanel, dynamic;
  power: crate::panel::power::PowerPanel;
  printers: crate::panel::printers::PrintersPanel;
  sysinfo: crate::panel::sysinfo::SysinfoPanel, dynamic;
  weather: crate::panel::weather::WeatherPanel, dynamic;
}
