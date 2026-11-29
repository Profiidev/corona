use std::{collections::HashMap, os::fd::OwnedFd, sync::Arc, thread, time::Duration};

use anyhow::{Context, Result};
use corona_config::IdleAction;
use corona_utils::entity::WriteChangedExt;
use gpui_kit::{App, AppContext, BorrowAppContext, Entity, EventEmitter, Global, Task};
use rustix::{
  event::{EventfdFlags, PollFd, PollFlags, eventfd, poll},
  io::Errno,
};
use wayland_client::{
  Connection, Dispatch, QueueHandle, delegate_noop,
  globals::{GlobalListContents, registry_queue_init},
  protocol::{wl_registry, wl_seat::WlSeat},
};
use wayland_protocols::ext::idle_notify::v1::client::{
  ext_idle_notification_v1::{self, ExtIdleNotificationV1},
  ext_idle_notifier_v1::ExtIdleNotifierV1,
};

mod behavior;
mod screensaver;

/// Watches input and runs the `[idle]` behaviors and serves the D-Bus idle inhibits
pub fn init(cx: &mut App, buses: &corona_utils::Buses) {
  behavior::init(cx, &buses.session);
}

/// Wakes the watcher's poll when dropped, so it sees the sender gone
struct Wake(Arc<OwnedFd>);

impl Wake {
  fn ring(&self) {
    let _ = rustix::io::write(&*self.0, &1u64.to_ne_bytes());
  }
}

impl Drop for Wake {
  fn drop(&mut self) {
    self.ring();
  }
}

/// The sending end of the watcher's timeouts; each send wakes it
pub(crate) struct Timeouts {
  // declared first: the sender is gone before the final wake
  tx: flume::Sender<Vec<(String, Duration)>>,
  wake: Wake,
}

impl Timeouts {
  fn send(&self, timeouts: Vec<(String, Duration)>) {
    let _ = self.tx.send(timeouts);
    self.wake.ring();
  }
}

/// The watcher's end of [`Timeouts`]
pub(crate) struct Inbox {
  rx: flume::Receiver<Vec<(String, Duration)>>,
  wake: Arc<OwnedFd>,
}

pub(crate) fn channel() -> Result<(Timeouts, Inbox)> {
  let (tx, rx) = flume::unbounded();
  let wake = Arc::new(eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?);
  let timeouts = Timeouts {
    tx,
    wake: Wake(wake.clone()),
  };
  Ok((timeouts, Inbox { rx, wake }))
}

/// What the idle behaviors report, see [`Idle::events`]
#[derive(Clone, Debug, PartialEq)]
pub enum IdleEvent {
  /// The behavior `name` went idle and its `action` is a lock or power one; the screen off
  /// and command actions run in here
  Fired { name: String, action: IdleAction },
}

/// Emits the [`IdleEvent`]s
pub struct IdleEvents;

impl EventEmitter<IdleEvent> for IdleEvents {}

/// The idle watcher; [`set_timeouts`](Idle::set_timeouts) says what to watch
pub struct Idle {
  /// Subscribe to learn which lock or power action is due
  pub events: Entity<IdleEvents>,
  /// The user keeps the session awake, changed by [`set_stay_awake`](Idle::set_stay_awake)
  pub stay_awake: Entity<bool>,
  /// Nothing is watched: staying awake, or an app holds an
  /// `org.freedesktop.ScreenSaver` inhibit
  pub inhibited: Entity<bool>,
  timeouts: Timeouts,
  /// what the watcher was last told, sorted
  last_sent: Vec<(String, Duration)>,
  wanted: Vec<(String, Duration)>,
  /// an app holds an `org.freedesktop.ScreenSaver` inhibit
  screensaver: bool,
  /// ends a timed stay awake
  expiry: Option<Task<()>>,
}

impl Global for Idle {}

/// Starts watching, `on_change(name, idle)` runs when the time named `name`
/// passes without input (`true`) and when input follows (`false`).
/// `session` serves the D-Bus idle inhibits.
/// An Idle global watching nothing, for UI tests
#[cfg(any(test, feature = "test-support"))]
pub fn fake(cx: &mut App) {
  let (timeouts, _) = channel().expect("an eventfd");
  let idle = Idle {
    events: cx.new(|_| IdleEvents),
    stay_awake: cx.new(|_| false),
    inhibited: cx.new(|_| false),
    timeouts,
    last_sent: Vec::new(),
    wanted: Vec::new(),
    screensaver: false,
    expiry: None,
  };
  cx.set_global(idle);
}

pub fn start(
  cx: &mut App,
  session: &zbus::Connection,
  on_change: impl Fn(&str, bool, &mut App) + 'static,
) {
  let (timeouts, inbox) = channel().expect("an eventfd");
  let (events, events_rx) = flume::unbounded();
  thread::spawn(move || {
    if let Err(e) = watch(inbox, events) {
      tracing::error!("idle watcher stopped: {e:#}");
    }
  });
  cx.spawn(async move |cx| {
    while let Ok((name, idle)) = events_rx.recv_async().await {
      cx.update(|cx| on_change(&name, idle, cx));
    }
  })
  .detach();
  let (inhibited, inhibited_rx) = flume::unbounded();
  let session = session.clone();
  cx.background_spawn(async move {
    if let Err(e) = screensaver::serve(session, inhibited).await {
      tracing::warn!("idle inhibits over D-Bus are ignored: {e:#}");
    }
  })
  .detach();
  cx.spawn(async move |cx| {
    while let Ok(inhibited) = inhibited_rx.recv_async().await {
      cx.update(|cx| {
        cx.update_global::<Idle, _>(|idle, cx| {
          idle.screensaver = inhibited;
          idle.send(cx);
        })
      });
    }
  })
  .detach();
  let idle = Idle {
    events: cx.new(|_| IdleEvents),
    stay_awake: cx.new(|_| false),
    inhibited: cx.new(|_| false),
    timeouts,
    last_sent: Vec::new(),
    wanted: Vec::new(),
    screensaver: false,
    expiry: None,
  };
  cx.set_global(idle);
}

impl Idle {
  pub fn stay_awake(&self, cx: &App) -> bool {
    *self.stay_awake.read(cx)
  }

  pub fn inhibited(&self, cx: &App) -> bool {
    *self.inhibited.read(cx)
  }

  /// Replaces what is watched; a zero duration is left out. Each one active
  /// before reports `false` first.
  pub fn set_timeouts(&mut self, timeouts: Vec<(String, Duration)>, cx: &mut App) {
    self.wanted = timeouts;
    self.send(cx);
  }

  /// Keeps the session awake, nothing is watched until it is turned off again
  /// or `duration` passes. Replaces the duration of an earlier call.
  pub fn set_stay_awake(&mut self, on: bool, duration: Option<Duration>, cx: &mut App) {
    self.expiry = duration.filter(|_| on).map(|duration| {
      cx.spawn(async move |cx| {
        cx.background_executor().timer(duration).await;
        cx.update(|cx| {
          cx.update_global::<Idle, _>(|idle, cx| idle.set_stay_awake(false, None, cx))
        });
      })
    });
    self.stay_awake.write_changed(cx, on);
    self.send(cx);
  }

  /// Nothing is watched while inhibited, the timeouts start over after
  fn send(&mut self, cx: &mut App) {
    let inhibited = self.screensaver || self.stay_awake(cx);
    self.inhibited.write_changed(cx, inhibited);
    let mut timeouts = match inhibited {
      true => Vec::new(),
      false => self.wanted.clone(),
    };
    timeouts.sort();
    // the watcher restarts everything it is sent, an unchanged list would re-fire idle
    if timeouts == self.last_sent {
      return;
    }
    self.last_sent.clone_from(&timeouts);
    self.timeouts.send(timeouts);
  }
}

corona_utils::global_ext!(
  /// Reads the watcher; changes go through `cx.update_global::<Idle, _>`
  IdleExt,
  idle,
  Idle
);

struct State {
  events: flume::Sender<(String, bool)>,
  /// The watched notifications by name, and whether each is idle now
  notifications: HashMap<String, (ExtIdleNotificationV1, bool)>,
}

fn watch(inbox: Inbox, events: flume::Sender<(String, bool)>) -> Result<()> {
  let Inbox { rx: timeouts, wake } = inbox;
  let conn = Connection::connect_to_env()?;
  let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
  let qh = queue.handle();
  let notifier: ExtIdleNotifierV1 = globals
    .bind(&qh, 1..=1, ())
    .context("the compositor has no ext_idle_notifier_v1")?;
  let seat: WlSeat = globals.bind(&qh, 1..=1, ())?;
  let mut state = State {
    events,
    notifications: HashMap::new(),
  };

  loop {
    while let Ok(next) = timeouts.try_recv() {
      for (name, (notification, idle)) in state.notifications.drain() {
        notification.destroy();
        if idle {
          let _ = state.events.send((name, false));
        }
      }
      for (name, timeout) in next.into_iter().filter(|(_, t)| !t.is_zero()) {
        // under 1ms would be 0, an immediate idle
        let millis = u32::try_from(timeout.as_millis())
          .unwrap_or(u32::MAX)
          .max(1);
        let notification = notifier.get_idle_notification(millis, &seat, &qh, name.clone());
        // a name given twice: the later timeout wins, the earlier one must not leak
        if let Some((earlier, _)) = state.notifications.insert(name, (notification, false)) {
          earlier.destroy();
        }
      }
    }

    queue.dispatch_pending(&mut state)?;
    queue.flush()?;
    let Some(guard) = queue.prepare_read() else {
      continue;
    };
    let fd = guard.connection_fd();
    let mut fds = [
      PollFd::new(&fd, PollFlags::IN),
      PollFd::new(&*wake, PollFlags::IN),
    ];
    match poll(&mut fds, None) {
      Ok(_) => {}
      Err(Errno::INTR) => continue,
      Err(e) => return Err(e.into()),
    }
    let (ready, woken) = (!fds[0].revents().is_empty(), !fds[1].revents().is_empty());
    if woken {
      let _ = rustix::io::read(&*wake, &mut [0u8; 8]);
    }
    if ready {
      guard.read()?;
    }
    if timeouts.is_disconnected() {
      return Ok(());
    }
  }
}

impl Dispatch<ExtIdleNotificationV1, String> for State {
  fn event(
    state: &mut Self,
    _: &ExtIdleNotificationV1,
    event: ext_idle_notification_v1::Event,
    name: &String,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    let idle = match event {
      ext_idle_notification_v1::Event::Idled => true,
      ext_idle_notification_v1::Event::Resumed => false,
      _ => return,
    };
    if let Some((_, was)) = state.notifications.get_mut(name)
      && *was != idle
    {
      *was = idle;
      let _ = state.events.send((name.clone(), idle));
    }
  }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
  fn event(
    _: &mut Self,
    _: &wl_registry::WlRegistry,
    _: wl_registry::Event,
    _: &GlobalListContents,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
  }
}

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ExtIdleNotifierV1);

#[cfg(test)]
mod tests {
  use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
      Arc, Mutex,
      atomic::{AtomicBool, Ordering},
    },
    time::Instant,
  };

  use corona_utils::test_bus::TestBus;
  use gpui_kit::{self as gpui, TestAppContext};
  use wayland_protocols::ext::idle_notify::v1::server::{
    ext_idle_notification_v1::ExtIdleNotificationV1 as Notification,
    ext_idle_notifier_v1::{self, ExtIdleNotifierV1 as Notifier},
  };
  use wayland_server::{
    Client, DataInit, Dispatch as ServerDispatch, Display, DisplayHandle, GlobalDispatch,
    ListeningSocket, New, Resource,
    backend::{ClientData, ClientId, DisconnectReason},
    protocol::wl_seat::WlSeat as ServerSeat,
  };

  use super::*;

  struct Watched {
    resource: Notification,
    timeout: u32,
    alive: bool,
  }

  #[derive(Clone, Default)]
  struct Shared {
    notifications: Arc<Mutex<Vec<Watched>>>,
  }

  struct NoData;
  impl ClientData for NoData {
    fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
  }

  impl GlobalDispatch<ServerSeat, ()> for Shared {
    fn bind(
      _: &mut Self,
      _: &DisplayHandle,
      _: &Client,
      seat: New<ServerSeat>,
      _: &(),
      init: &mut DataInit<'_, Self>,
    ) {
      init.init(seat, ());
    }
  }

  impl ServerDispatch<ServerSeat, ()> for Shared {
    fn request(
      _: &mut Self,
      _: &Client,
      _: &ServerSeat,
      _: <ServerSeat as Resource>::Request,
      _: &(),
      _: &DisplayHandle,
      _: &mut DataInit<'_, Self>,
    ) {
    }
  }

  impl GlobalDispatch<Notifier, ()> for Shared {
    fn bind(
      _: &mut Self,
      _: &DisplayHandle,
      _: &Client,
      notifier: New<Notifier>,
      _: &(),
      init: &mut DataInit<'_, Self>,
    ) {
      init.init(notifier, ());
    }
  }

  impl ServerDispatch<Notifier, ()> for Shared {
    fn request(
      state: &mut Self,
      _: &Client,
      _: &Notifier,
      request: ext_idle_notifier_v1::Request,
      _: &(),
      _: &DisplayHandle,
      init: &mut DataInit<'_, Self>,
    ) {
      if let ext_idle_notifier_v1::Request::GetIdleNotification { id, timeout, .. } = request {
        let resource = init.init(id, ());
        state.notifications.lock().unwrap().push(Watched {
          resource,
          timeout,
          alive: true,
        });
      }
    }
  }

  impl ServerDispatch<Notification, ()> for Shared {
    fn request(
      _: &mut Self,
      _: &Client,
      _: &Notification,
      _: <Notification as Resource>::Request,
      _: &(),
      _: &DisplayHandle,
      _: &mut DataInit<'_, Self>,
    ) {
    }

    fn destroyed(state: &mut Self, _: ClientId, resource: &Notification, _: &()) {
      for watched in state.notifications.lock().unwrap().iter_mut() {
        if watched.resource == *resource {
          watched.alive = false;
        }
      }
    }
  }

  /// A compositor on its own socket, `WAYLAND_DISPLAY` points at it.
  /// nextest runs each test in its own process, so setting the environment is safe.
  struct Compositor {
    shared: Shared,
    stop: Arc<AtomicBool>,
    _dir: tempfile::TempDir,
  }

  impl Compositor {
    fn start(with_notifier: bool) -> Self {
      Self::start_with_config(with_notifier, 1)
    }

    fn start_with_config(with_notifier: bool, seat_count: usize) -> Self {
      let dir = tempfile::tempdir().unwrap();
      unsafe {
        std::env::set_var("XDG_RUNTIME_DIR", dir.path());
        std::env::set_var("WAYLAND_DISPLAY", "wayland-test");
        std::env::remove_var("WAYLAND_SOCKET");
      }
      let socket = ListeningSocket::bind("wayland-test").unwrap();
      let shared = Shared::default();
      let stop = Arc::new(AtomicBool::new(false));
      let (mut state, stopped) = (shared.clone(), stop.clone());
      thread::spawn(move || {
        let mut display = Display::<Shared>::new().unwrap();
        let handle = display.handle();
        for _ in 0..seat_count {
          handle.create_global::<Shared, ServerSeat, ()>(7, ());
        }
        if with_notifier {
          handle.create_global::<Shared, Notifier, ()>(1, ());
        }
        while !stopped.load(Ordering::Relaxed) {
          if let Some(stream) = socket.accept().unwrap() {
            display
              .handle()
              .insert_client(stream, Arc::new(NoData))
              .unwrap();
          }
          display.dispatch_clients(&mut state).unwrap();
          display.flush_clients().ok();
          thread::sleep(Duration::from_millis(2));
        }
      });
      Self {
        shared,
        stop,
        _dir: dir,
      }
    }

    /// (timeout, still alive) of every notification asked for, oldest first
    fn watched(&self) -> Vec<(u32, bool)> {
      let list = self.shared.notifications.lock().unwrap();
      list.iter().map(|w| (w.timeout, w.alive)).collect()
    }

    fn live(&self) -> Vec<u32> {
      self
        .watched()
        .into_iter()
        .filter(|w| w.1)
        .map(|w| w.0)
        .collect()
    }

    fn send(&self, timeout: u32, idle: bool) {
      for watched in self.shared.notifications.lock().unwrap().iter() {
        if watched.alive && watched.timeout == timeout {
          match idle {
            true => watched.resource.idled(),
            false => watched.resource.resumed(),
          }
        }
      }
    }
  }

  impl Drop for Compositor {
    fn drop(&mut self) {
      self.stop.store(true, Ordering::Relaxed);
    }
  }

  type Events = Rc<RefCell<Vec<(String, bool)>>>;

  /// the events, and the session bus to keep alive
  fn start(cx: &mut TestAppContext) -> (Events, TestBus) {
    cx.executor().allow_parking();
    let (bus, session) = TestBus::with_conn();
    let events = Events::default();
    let seen = events.clone();
    cx.update(|cx| {
      super::start(cx, &session, move |name, idle, _| {
        seen.borrow_mut().push((name.into(), idle))
      })
    });
    (events, bus)
  }

  fn set(cx: &mut TestAppContext, timeouts: &[(&str, u64)]) {
    let timeouts = timeouts
      .iter()
      .map(|(name, millis)| (name.to_string(), Duration::from_millis(*millis)))
      .collect();
    cx.update(|cx| cx.update_global::<Idle, _>(|idle, cx| idle.set_timeouts(timeouts, cx)));
  }

  fn stay_awake(cx: &mut TestAppContext, on: bool, duration: Option<Duration>) {
    cx.update(|cx| cx.update_global::<Idle, _>(|idle, cx| idle.set_stay_awake(on, duration, cx)));
  }

  /// Calls an app's `org.freedesktop.ScreenSaver` method
  fn screensaver<B>(conn: &zbus::Connection, method: &str, body: &B) -> zbus::Result<zbus::Message>
  where
    B: zbus::export::serde::Serialize + zbus::zvariant::DynamicType,
  {
    let name = "org.freedesktop.ScreenSaver";
    let call = conn.call_method(
      Some(name),
      "/org/freedesktop/ScreenSaver",
      Some(name),
      method,
      body,
    );
    futures_lite::future::block_on(call)
  }

  /// (stay awake, inhibited)
  fn awake(cx: &mut TestAppContext) -> (bool, bool) {
    cx.read(|cx| (cx.idle().stay_awake(cx), cx.idle().inhibited(cx)))
  }

  /// the watcher and compositor are real threads: wait in real time
  fn wait(cx: &mut TestAppContext, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
      cx.run_until_parked();
      if done() {
        return;
      }
      assert!(Instant::now() < deadline, "timed out");
      thread::sleep(Duration::from_millis(5));
    }
  }

  /// moves the test clock on and runs the timers it reaches
  fn advance(cx: &mut TestAppContext, by: Duration) {
    cx.executor().advance_clock(by);
    cx.run_until_parked();
  }

  /// nothing more arrives for a while
  fn settle(cx: &mut TestAppContext) {
    for _ in 0..20 {
      cx.run_until_parked();
      thread::sleep(Duration::from_millis(5));
    }
  }

  #[gpui::test]
  fn watches_the_timeouts(cx: &mut TestAppContext) {
    let compositor = Compositor::start(true);
    let (events, _bus) = start(cx);
    set(cx, &[("lock", 300_000), ("off", 0), ("huge", u64::MAX / 2)]);
    // zero is left out, too long is clamped
    wait(cx, || compositor.watched().len() == 2);
    let mut live = compositor.live();
    live.sort();
    assert_eq!(live, [300_000, u32::MAX]);

    compositor.send(300_000, true);
    wait(cx, || events.borrow().len() == 1);
    // repeated states are not reported twice
    compositor.send(300_000, true);
    compositor.send(300_000, false);
    wait(cx, || events.borrow().len() == 2);
    compositor.send(300_000, false);
    settle(cx);
    assert_eq!(
      *events.borrow(),
      [("lock".to_string(), true), ("lock".to_string(), false)]
    );
  }

  #[gpui::test]
  fn replacing_resumes_what_was_idle(cx: &mut TestAppContext) {
    let compositor = Compositor::start(true);
    let (events, _bus) = start(cx);
    set(cx, &[("lock", 1000), ("dim", 500)]);
    wait(cx, || compositor.live().len() == 2);
    compositor.send(500, true);
    wait(cx, || events.borrow().len() == 1);

    set(cx, &[("lock", 2000)]);
    wait(cx, || compositor.live() == [2000]);
    wait(cx, || events.borrow().len() == 2);
    // only the idle one reports false, the old ones are destroyed
    assert_eq!(events.borrow()[1], ("dim".to_string(), false));
    assert_eq!(compositor.watched().iter().filter(|w| !w.1).count(), 2);

    // an empty list stops watching
    set(cx, &[]);
    wait(cx, || compositor.live().is_empty());
    settle(cx);
    assert_eq!(events.borrow().len(), 2);
  }

  #[gpui::test]
  fn events_of_destroyed_notifications_are_dropped(cx: &mut TestAppContext) {
    let compositor = Compositor::start(true);
    let (events, _bus) = start(cx);
    set(cx, &[("lock", 1000)]);
    wait(cx, || compositor.live().len() == 1);
    set(cx, &[("other", 3000)]);
    wait(cx, || compositor.live() == [3000]);
    // the compositor still knows the old object until it processes the destroy
    for watched in compositor.shared.notifications.lock().unwrap().iter() {
      if watched.timeout == 1000 {
        watched.resource.idled();
      }
    }
    settle(cx);
    assert!(events.borrow().is_empty());
  }

  #[gpui::test]
  fn duplicate_names_are_cleaned_up(cx: &mut TestAppContext) {
    let compositor = Compositor::start(true);
    let _running = start(cx);
    set(cx, &[("lock", 1000), ("lock", 2000)]);
    wait(cx, || compositor.watched().len() == 2);
    set(cx, &[]);
    settle(cx);
    assert!(compositor.live().is_empty(), "{:?}", compositor.live());
  }

  #[gpui::test]
  fn without_a_notifier_nothing_happens(cx: &mut TestAppContext) {
    let compositor = Compositor::start(false);
    let (events, _bus) = start(cx);
    set(cx, &[("lock", 1000)]);
    settle(cx);
    assert!(compositor.watched().is_empty());
    assert!(events.borrow().is_empty());
  }

  #[gpui::test]
  fn without_a_compositor_nothing_happens(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    unsafe {
      std::env::set_var("XDG_RUNTIME_DIR", dir.path());
      std::env::set_var("WAYLAND_DISPLAY", "nothing-here");
    }
    let (events, _bus) = start(cx);
    set(cx, &[("lock", 1000)]);
    settle(cx);
    assert!(events.borrow().is_empty());
  }

  #[test]
  fn the_watcher_ends_with_its_sender() {
    let compositor = Compositor::start(true);
    let (timeouts, inbox) = channel().unwrap();
    let (events, _events_rx) = flume::unbounded();
    let watcher = thread::spawn(move || watch(inbox, events));
    timeouts.send(vec![("lock".into(), Duration::from_secs(1))]);
    let deadline = Instant::now() + Duration::from_secs(10);
    while compositor.live().is_empty() {
      assert!(Instant::now() < deadline);
      thread::sleep(Duration::from_millis(5));
    }
    drop(timeouts);
    watcher.join().unwrap().unwrap();
  }

  #[test]
  fn the_watcher_reports_a_missing_notifier() {
    let _compositor = Compositor::start(false);
    let (_timeouts, inbox) = channel().unwrap();
    let (events, _events_rx) = flume::unbounded();
    let error = watch(inbox, events).unwrap_err();
    assert_eq!(
      error.to_string(),
      "the compositor has no ext_idle_notifier_v1"
    );
  }

  #[test]
  fn the_watcher_reports_a_missing_seat() {
    let _compositor = Compositor::start_with_config(true, 0);
    let (_timeouts, inbox) = channel().unwrap();
    let (events, _events_rx) = flume::unbounded();
    let error = watch(inbox, events).unwrap_err();
    assert!(!error.to_string().is_empty());
  }

  #[gpui::test]
  fn multiple_seats_binds_first_seat(cx: &mut TestAppContext) {
    let compositor = Compositor::start_with_config(true, 2);
    let (events, _bus) = start(cx);
    set(cx, &[("lock", 1000)]);
    wait(cx, || compositor.live().len() == 1);
    compositor.send(1000, true);
    wait(cx, || events.borrow().len() == 1);
    assert_eq!(*events.borrow(), [("lock".to_string(), true)]);
  }

  #[gpui::test]
  fn watcher_failure_leaves_idle_handle_as_zombie(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    unsafe {
      std::env::set_var("XDG_RUNTIME_DIR", dir.path());
      std::env::set_var("WAYLAND_DISPLAY", "nothing-running-here");
    }
    let (events, _bus) = start(cx);
    settle(cx);
    // Setting timeouts when the watcher thread exited does not panic
    set(cx, &[("lock", 1000), ("dim", 500)]);
    settle(cx);
    assert!(events.borrow().is_empty());
  }

  #[gpui::test]
  fn events_of_destroyed_notifications_are_dropped_when_name_is_reused(cx: &mut TestAppContext) {
    let compositor = Compositor::start(true);
    let (events, _bus) = start(cx);
    set(cx, &[("lock", 1000)]);
    wait(cx, || compositor.live() == [1000]);

    // Replace timeout with a different duration under the same name "lock"
    set(cx, &[("lock", 3000)]);
    wait(cx, || compositor.live() == [3000]);

    // Emit idled on the old notification
    for watched in compositor.shared.notifications.lock().unwrap().iter() {
      if watched.timeout == 1000 {
        watched.resource.idled();
      }
    }
    settle(cx);
    // The old notification was destroyed, so its events must be dropped even though
    // "lock" exists in state.notifications with the new timeout.
    assert!(events.borrow().is_empty());
  }

  #[gpui::test]
  fn staying_awake_watches_nothing(cx: &mut TestAppContext) {
    let compositor = Compositor::start(true);
    let (events, _bus) = start(cx);
    set(cx, &[("lock", 1000)]);
    wait(cx, || compositor.live() == [1000]);
    compositor.send(1000, true);
    wait(cx, || events.borrow().len() == 1);

    stay_awake(cx, true, None);
    assert_eq!(awake(cx), (true, true));
    wait(cx, || compositor.live().is_empty());
    // what was idle resumes
    wait(cx, || events.borrow().len() == 2);
    assert_eq!(events.borrow()[1], ("lock".to_string(), false));
    // new timeouts wait until it is turned off
    set(cx, &[("lock", 2000)]);
    settle(cx);
    assert!(compositor.live().is_empty());

    stay_awake(cx, false, None);
    assert_eq!(awake(cx), (false, false));
    wait(cx, || compositor.live() == [2000]);
    assert_eq!(events.borrow().len(), 2);
  }

  #[gpui::test]
  fn an_app_inhibit_outlasts_staying_awake(cx: &mut TestAppContext) {
    let compositor = Compositor::start(true);
    let (_events, bus) = start(cx);
    set(cx, &[("lock", 1000)]);
    wait(cx, || compositor.live() == [1000]);

    let app = futures_lite::future::block_on(bus.conn());
    let cookie: u32 = loop {
      match screensaver(&app, "Inhibit", &("game", "playing")) {
        Ok(reply) => break reply.body().deserialize().unwrap(),
        // the server is not up yet
        Err(_) => settle(cx),
      }
    };
    wait(cx, || compositor.live().is_empty());
    assert_eq!(awake(cx), (false, true));

    stay_awake(cx, true, None);
    assert_eq!(awake(cx), (true, true));
    stay_awake(cx, false, None);
    assert_eq!(awake(cx), (false, true));
    settle(cx);
    assert!(compositor.live().is_empty());

    screensaver(&app, "UnInhibit", &cookie).unwrap();
    wait(cx, || compositor.live() == [1000]);
    assert_eq!(awake(cx), (false, false));
  }

  #[gpui::test]
  fn staying_awake_for_a_while(cx: &mut TestAppContext) {
    let compositor = Compositor::start(true);
    let _running = start(cx);
    set(cx, &[("lock", 1000)]);
    wait(cx, || compositor.live() == [1000]);
    let minutes = |m: u64| Duration::from_secs(m * 60);

    stay_awake(cx, true, Some(minutes(30)));
    wait(cx, || compositor.live().is_empty());
    advance(cx, minutes(29));
    assert_eq!(awake(cx), (true, true));
    advance(cx, minutes(1));
    assert_eq!(awake(cx), (false, false));
    wait(cx, || compositor.live() == [1000]);

    // a later call replaces the time, turning off drops it
    stay_awake(cx, true, Some(minutes(10)));
    stay_awake(cx, true, None);
    advance(cx, minutes(10));
    assert_eq!(awake(cx), (true, true));
    stay_awake(cx, true, Some(minutes(10)));
    stay_awake(cx, false, Some(minutes(5)));
    stay_awake(cx, true, None);
    advance(cx, minutes(10));
    assert_eq!(awake(cx), (true, true));
  }

  #[test]
  fn abrupt_connection_drop_terminates_watcher() {
    let compositor = Compositor::start(true);
    let (timeouts, inbox) = channel().unwrap();
    let (events, _events_rx) = flume::unbounded();
    let watcher = thread::spawn(move || watch(inbox, events));
    timeouts.send(vec![("lock".into(), Duration::from_millis(500))]);
    let deadline = Instant::now() + Duration::from_secs(10);
    while compositor.live().is_empty() {
      assert!(Instant::now() < deadline);
      thread::sleep(Duration::from_millis(5));
    }
    drop(compositor);
    let res = watcher.join().unwrap();
    assert!(
      res.is_err(),
      "expected watch to return error when compositor drops abruptly"
    );
  }
}
