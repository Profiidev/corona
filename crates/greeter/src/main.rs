use std::{
  path::{Path, PathBuf},
  rc::Rc,
  time::Duration,
};

use anyhow::{Result, anyhow};
use corona_components::auth_screen::{
  AuthScreen, Check, Fingerprint, MenuItem, Purpose, SessionControl, User, corner_menu,
};
use corona_login_ipc::{self as ipc, Reply, Request, Session};
use gpui_kit::{
  Anchor, AnyWindowHandle, App, AppContext, Bounds, Context, DisplayEvent, DisplayId, Entity,
  FocusHandle, Global, Hsla, InteractiveElement, IntoElement, KeyDownEvent, ObjectFit,
  ParentElement, Render, SharedString, Size, Styled, StyledImage, Subscription, Task, Window,
  WindowBackgroundAppearance, WindowBounds, WindowDecorations, WindowKind, WindowOptions,
  assets::IconName,
  base::Root,
  component::{ActiveTheme, button::Button},
  div, img, point,
  prelude::FluentBuilder,
  px,
};
use rust_i18n::t;

use corona_power::PowerExt;
use corona_utils::{display::display_uuid, error::ErrorLogExt};
use manager::Manager;

mod config;
mod manager;

rust_i18n::i18n!("../../assets/locales", fallback = "en");

const AVATARS: &str = "/var/lib/AccountsService/icons";
const LAST_SESSION: &str = "last-session";
const LAST_USER: &str = "last-user";

/// The link to corona-login, shared by every window
struct Login {
  manager: Option<Manager>,
  /// The typed login waiting for its answer; replies without one are the scan's
  pending: Option<flume::Sender<Reply>>,
  /// The account and session a scan runs for
  scanning: Option<(String, String)>,
  reader: Entity<Fingerprint>,
}

impl Global for Login {}

impl Login {
  fn send(request: &Request, cx: &App) -> Result<()> {
    let manager =
      (cx.global::<Self>().manager.as_ref()).ok_or_else(|| anyhow!("no corona-login"))?;
    manager.send(request)
  }

  /// Sends a typed login, its answer comes on the receiver
  fn attempt(request: Request, cx: &mut App) -> Result<flume::Receiver<Reply>> {
    Self::send(&request, cx)?;
    let (answer, answered) = flume::bounded(1);
    let state = cx.global_mut::<Self>();
    state.pending = Some(answer);
    state.scanning = None;
    Ok(answered)
  }

  /// A fingerprint or face scan for `user`, replacing the one running
  fn scan(user: String, session: String, cx: &mut App) {
    if cx.global::<Self>().scanning.as_ref() == Some(&(user.clone(), session.clone())) {
      return;
    }
    let request = Request::Scan {
      user: user.clone(),
      session: session.clone(),
    };
    if Self::send(&request, cx).log_err().is_ok() {
      cx.global_mut::<Self>().scanning = Some((user, session));
    }
  }

  fn set_reader(state: Fingerprint, cx: &mut App) {
    let reader = cx.global::<Self>().reader.clone();
    reader.update(cx, |reader, cx| {
      *reader = state;
      cx.notify();
    });
  }

  fn dispatch(reply: Reply, cx: &mut App) {
    if reply != Reply::Listening
      && let Some(answer) = cx.global_mut::<Self>().pending.take()
    {
      let _ = answer.send(reply);
      return;
    }
    match reply {
      Reply::Listening => Self::set_reader(Fingerprint::Ready, cx),
      // the scan ended with this finger; listen for the next
      Reply::Denied => {
        Self::set_reader(Fingerprint::Failed, cx);
        if let Some((user, session)) = cx.global_mut::<Self>().scanning.take() {
          Self::scan(user, session, cx);
        }
      }
      Reply::Success => {
        if let Some((user, session)) = cx.global::<Self>().scanning.clone() {
          logged_in(&user, &session, cx);
        }
      }
      Reply::Failed { message } => {
        tracing::info!("greeter: no scan login: {message}");
        Self::set_reader(Fingerprint::Off, cx);
      }
    }
  }
}

/// Remembers the choice and lets go of the lock: Umbriel hands the screen to
/// the session and ends us
fn logged_in(user: &str, session: &str, cx: &mut App) {
  for (state, value) in [(LAST_SESSION, session), (LAST_USER, user)] {
    if let Some(file) = config::state_file(state) {
      let _ = config::save_state(&file, value).log_err();
    }
  }
  cx.unlock_session();
}

/// What the screens show under the login
#[derive(Clone)]
struct Backdrop {
  wallpaper: Option<PathBuf>,
  color: Option<Hsla>,
}

impl Backdrop {
  fn element(&self, cx: &App) -> gpui_kit::Div {
    div()
      .absolute()
      .size_full()
      .bg(self.color.unwrap_or(cx.theme().background))
      .when_some(self.wallpaper.clone(), |d, path| {
        d.child(img(path).size_full().object_fit(ObjectFit::Cover))
      })
  }
}

struct Greeter {
  screen: Entity<AuthScreen>,
  backdrop: Backdrop,
  sessions: Vec<Session>,
  selected: usize,
}

impl Greeter {
  fn new(backdrop: Backdrop, window: &mut Window, cx: &mut Context<Self>) -> Self {
    let names = std::fs::read_to_string("/etc/passwd")
      .map(|passwd| ipc::users(&passwd))
      .unwrap_or_default();
    let last_user = config::state_file(LAST_USER).and_then(|file| config::read_state(&file));
    let user = names
      .iter()
      .position(|name| Some(name) == last_user.as_ref())
      .unwrap_or(0);
    let users = names
      .into_iter()
      .map(|name| {
        let avatar = Path::new(AVATARS).join(&name);
        User {
          avatar: avatar.exists().then(|| avatar.into()),
          name: name.into(),
        }
      })
      .collect();
    let this = cx.weak_entity();
    let check: Check = Rc::new(move |user, password, cx: &mut App| {
      let session = (this.upgrade()).and_then(|this| this.read(cx).session().map(|s| s.id.clone()));
      let Some(session) = session else {
        return Task::ready(Err(anyhow!("no Wayland session to start")));
      };
      let request = Request::Login {
        user: user.clone(),
        password,
        session: session.clone(),
      };
      let answer = match Login::attempt(request, cx) {
        Ok(answer) => answer,
        Err(e) => return Task::ready(Err(e)),
      };
      let this = this.clone();
      cx.spawn(async move |cx| match answer.recv_async().await? {
        Reply::Success => {
          cx.update(|cx| logged_in(&user, &session, cx));
          Ok(true)
        }
        Reply::Failed { message } => Err(anyhow!(message)),
        _ => {
          // the login stopped the scan
          let _ = this.update(cx, |this, cx| this.rescan(cx));
          Ok(false)
        }
      })
    });
    let sessions = ipc::sessions();
    let last = config::state_file(LAST_SESSION).and_then(|file| config::read_state(&file));
    let reader = cx.global::<Login>().reader.clone();
    let screen = cx.new(|cx| {
      AuthScreen::new(Purpose::Login, users, user, check, window, cx).with_fingerprint(reader, cx)
    });
    // another user picked: scan for them
    cx.observe(&screen, |this, _, cx| this.rescan(cx)).detach();
    Self {
      screen,
      backdrop,
      selected: (sessions.iter())
        .position(|s| Some(&s.id) == last.as_ref())
        .unwrap_or(0),
      sessions,
    }
  }

  fn session(&self) -> Option<&Session> {
    self.sessions.get(self.selected)
  }

  fn rescan(&mut self, cx: &mut Context<Self>) {
    let user = self.screen.read(cx).user().map(String::from);
    if let (Some(user), Some(session)) = (user, self.session().map(|s| s.id.clone())) {
      Login::scan(user, session, cx);
    }
  }

  fn session_menu(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
    let this = cx.entity();
    let items = (self.sessions.iter().enumerate())
      .map(|(i, session)| {
        let this = this.clone();
        MenuItem {
          id: format!("session-{i}").into(),
          icon: (i == self.selected).then_some(IconName::Check),
          label: session.name.clone().into(),
          enabled: true,
          on_click: Rc::new(move |_, cx| {
            this.update(cx, |this, cx| {
              this.selected = i;
              this.rescan(cx);
              cx.notify();
            })
          }),
        }
      })
      .collect();
    let label: SharedString = match self.session() {
      Some(session) => session.name.clone().into(),
      None => t!("app.lock.no_session").into(),
    };
    let trigger = Button::new("session-trigger")
      .cursor_pointer()
      .icon(IconName::Monitor)
      .label(label);
    corner_menu(
      "session-menu",
      Anchor::BottomLeft,
      trigger,
      vec![items],
      |_| {},
    )
  }
}

impl Render for Greeter {
  fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    div()
      .size_full()
      .relative()
      .text_sm()
      .text_color(cx.theme().foreground)
      .child(self.backdrop.element(cx))
      .child(self.screen.clone())
      .child(self.session_menu(cx))
  }
}

/// An output without the login: its backdrop, keys go to the login's window
struct Screen {
  backdrop: Backdrop,
  focus: FocusHandle,
}

impl Render for Screen {
  fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    div()
      .size_full()
      .relative()
      .track_focus(&self.focus)
      .on_key_down(|e: &KeyDownEvent, _, cx| {
        let keystroke = e.keystroke.clone();
        if let Some(login) = Screens::login_window(cx) {
          let _ = login.update(cx, |_, window, cx| window.dispatch_keystroke(keystroke, cx));
        }
      })
      .child(self.backdrop.element(cx))
  }
}

/// A lock window per display, one of them with the login. Follows displays
/// plugged in and out: the lock must cover every output, and the login must
/// stay somewhere
struct Screens {
  /// Each covered display, its window once open
  windows: Vec<(DisplayId, Option<AnyWindowHandle>)>,
  login: Option<DisplayId>,
  config: config::Config,
  color: Option<Hsla>,
  _displays: Option<Subscription>,
}

impl Global for Screens {}

impl Screens {
  fn login_window(cx: &App) -> Option<AnyWindowHandle> {
    let state = cx.try_global::<Self>()?;
    let login = state.login?;
    (state.windows.iter()).find_map(|(d, window)| (*d == login).then_some(*window)?)
  }

  /// The login on the configured monitor, else the first; a window on every display
  fn start(config: config::Config, cx: &mut App) {
    let displays: Vec<_> = cx.displays().iter().map(|d| d.id()).collect();
    let main = (config.monitor.as_deref())
      .and_then(|m| corona_utils::display::display_id_for(m, cx))
      .or_else(|| displays.first().copied());
    let color = config.background.as_deref().and_then(parse_color);
    let subscription = cx.observe_displays(|event, cx| match event {
      DisplayEvent::Added(display) => Self::cover(display, cx),
      DisplayEvent::Removed(display) => Self::uncover(display, cx),
      _ => {}
    });
    cx.set_global(Self {
      windows: Vec::new(),
      login: None,
      config,
      color,
      _displays: Some(subscription),
    });
    for display in main
      .into_iter()
      .chain(displays.into_iter().filter(|d| Some(*d) != main))
    {
      Self::cover(display, cx);
    }
  }

  /// A window on a display without one, with the login when no other has it
  fn cover(display: DisplayId, cx: &mut App) {
    let state = cx.global::<Self>();
    if state.windows.iter().any(|(d, _)| *d == display) {
      return;
    }
    let Some(platform) = cx.displays().into_iter().find(|d| d.id() == display) else {
      return;
    };
    let backdrop = Backdrop {
      wallpaper: wallpaper(&state.config, &platform),
      color: state.color,
    };
    let login = state.login.is_none();
    let state = cx.global_mut::<Self>();
    state.windows.push((display, None));
    if login {
      state.login = Some(display);
    }
    Self::open(display, backdrop, login, cx);
  }

  fn open(display: DisplayId, backdrop: Backdrop, login: bool, cx: &mut App) {
    let opening = cx.open_window(lock_window(display), move |window, cx| {
      if login {
        let view = cx.new(|cx| Greeter::new(backdrop, window, cx));
        let focus = view.read(cx).screen.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        view.update(cx, |view, cx| view.rescan(cx));
        cx.new(|cx| Root::new(view, window, cx))
      } else {
        let view = cx.new(|cx| Screen {
          backdrop,
          focus: cx.focus_handle(),
        });
        window.focus(&view.read(cx).focus.clone(), cx);
        cx.new(|cx| Root::new(view, window, cx))
      }
    });
    cx.spawn(async move |cx| {
      let opened = opening.await;
      cx.update(|cx| {
        let state = cx.global_mut::<Self>();
        let slot = state.windows.iter_mut().find(|(d, _)| *d == display);
        match (opened, slot) {
          (Ok(window), Some((_, slot))) => *slot = Some(window.into()),
          // unplugged while it opened
          (Ok(window), None) => {
            let _ = window.update(cx, |_, window, _| window.remove_window());
          }
          (Err(e), _) => {
            tracing::error!("greeter: no window on a display: {e:#}");
            state.windows.retain(|(d, _)| *d != display);
            if state.login == Some(display) {
              state.login = None;
            }
          }
        }
      });
    })
    .detach();
  }

  /// Closes the display's window; the login moves to another display
  fn uncover(display: DisplayId, cx: &mut App) {
    let state = cx.global_mut::<Self>();
    let Some(i) = state.windows.iter().position(|(d, _)| *d == display) else {
      return;
    };
    let (_, window) = state.windows.remove(i);
    let moved = state.login == Some(display);
    if moved {
      state.login = None;
    }
    if let Some(window) = window {
      let _ = window.update(cx, |_, window, _| window.remove_window());
    }
    if !moved {
      return;
    }
    // the next display trades its screen for the login
    let Some((next, screen)) = cx.global_mut::<Self>().windows.first().copied() else {
      return;
    };
    cx.global_mut::<Self>().windows.retain(|(d, _)| *d != next);
    if let Some(screen) = screen {
      let _ = screen.update(cx, |_, window, _| window.remove_window());
    }
    Self::cover(next, cx);
  }
}

async fn init_dbus(cx: &mut App) -> Result<()> {
  let system = zbus::connection::Builder::system()?
    .method_timeout(Duration::from_secs(5))
    .build()
    .await?;
  corona_power::connect(cx, &system).await?;
  cx.set_global(SessionControl {
    capabilities: Rc::new(|cx| {
      let capabilities = cx.power().session_capabilities();
      cx.background_executor().spawn(capabilities)
    }),
    run: Rc::new(|action, cx| {
      let run = cx.power().session_action(action);
      cx.background_executor().spawn(run)
    }),
  });
  Ok(())
}

fn lock_window(display: DisplayId) -> WindowOptions {
  WindowOptions {
    kind: WindowKind::SessionLock,
    display_id: Some(display),
    window_bounds: Some(WindowBounds::Windowed(Bounds {
      origin: point(px(0.), px(0.)),
      size: Size::new(px(640.), px(480.)),
    })),
    window_background: WindowBackgroundAppearance::Opaque,
    window_decorations: Some(WindowDecorations::Client),
    app_id: Some("corona-greeter".into()),
    titlebar: None,
    ..Default::default()
  }
}

/// `#rrggbb`
fn parse_color(text: &str) -> Option<Hsla> {
  let hex = text.strip_prefix('#').filter(|h| h.len() == 6)?;
  Some(gpui_kit::rgb(u32::from_str_radix(hex, 16).ok()?).into())
}

/// The wallpaper configured for `display`: its own, else the shared one
fn wallpaper(
  config: &config::Config,
  display: &Rc<dyn gpui_kit::PlatformDisplay>,
) -> Option<PathBuf> {
  let uuid = display.uuid().ok();
  (config.wallpapers.iter())
    .find(|(name, _)| Some(display_uuid(name)) == uuid)
    .map(|(_, path)| path.clone())
    .or_else(|| config.wallpaper.clone())
}

fn main() {
  // Umbriel hands over its connection in WAYLAND_SOCKET and unsets WAYLAND_DISPLAY,
  // but gpui picks Wayland only when WAYLAND_DISPLAY is set. It then uses the socket.
  if std::env::var_os("WAYLAND_SOCKET").is_some() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
    // SAFETY: no other thread runs yet
    unsafe { std::env::set_var("WAYLAND_DISPLAY", "wayland-inherited") };
  }
  tracing_subscriber::fmt::init();

  gpui_kit::application()
    .with_assets(corona_components::assets::Assets)
    .run(|cx| {
      // Umbriel gives us a second to take the session lock
      let locked = cx.lock_session();
      gpui_kit::init(cx);
      let config = config::read(Path::new(ipc::CONFIG_PATH))
        .inspect_err(|e| tracing::error!("greeter: default settings: {e:#}"))
        .unwrap_or_default();
      // the theme loader reads the shell's settings
      cx.set_global(corona_config::Config {
        theme: config.theme.clone(),
        ..Default::default()
      });
      corona_components::i18n::apply(config.language.as_deref());
      corona_components::assets::load(cx).expect("Failed to load assets");
      let manager = Manager::connect()
        .inspect_err(|e| tracing::error!("greeter: {e:#}"))
        .ok();
      let replies = manager.as_ref().map(|m| m.replies.clone());
      let reader = cx.new(|_| Fingerprint::Off);
      cx.set_global(Login {
        manager,
        pending: None,
        scanning: None,
        reader,
      });
      if let Some(replies) = replies {
        cx.spawn(async move |cx| {
          while let Ok(reply) = replies.recv_async().await {
            cx.update(|cx| Login::dispatch(reply, cx));
          }
        })
        .detach();
      }

      Screens::start(config, cx);
      cx.spawn(
        async move |cx| match locked.await.map_err(anyhow::Error::from).and_then(|r| r) {
          Ok(()) => {}
          Err(e) => {
            tracing::error!("greeter: session lock refused: {e:#}");
            cx.update(|cx| cx.quit());
          }
        },
      )
      .detach();

      // power actions are optional, login must work without them
      if let Err(e) = cx.foreground_executor().clone().block_on(init_dbus(cx)) {
        tracing::error!("greeter: power actions unavailable: {e:#}");
      }
    });
}

#[cfg(test)]
mod tests {
  use gpui_kit::{self as gpui, TestAppContext};

  use super::*;

  fn state(cx: &mut TestAppContext) -> (Vec<DisplayId>, Option<DisplayId>, bool) {
    cx.run_until_parked();
    cx.update(|cx| {
      let state = cx.global::<Screens>();
      let open = state.windows.iter().all(|(_, w)| w.is_some());
      (
        state.windows.iter().map(|(d, _)| *d).collect(),
        state.login,
        open,
      )
    })
  }

  #[gpui::test]
  fn login_follows_the_displays(cx: &mut TestAppContext) {
    cx.update(|cx| {
      gpui_kit::init(cx);
      let reader = cx.new(|_| Fingerprint::Off);
      cx.set_global(Login {
        manager: None,
        pending: None,
        scanning: None,
        reader,
      });
      Screens::start(config::Config::default(), cx);
    });
    let (first, second) = (DisplayId::new(1), DisplayId::new(2));
    assert_eq!(state(cx), (vec![first], Some(first), true));

    // a plugged in display gets a screen, the login stays
    cx.simulate_display_added(second, None);
    assert_eq!(state(cx), (vec![first, second], Some(first), true));
    assert_eq!(cx.update(|cx| cx.windows().len()), 2);

    // the login's display goes: the login moves to the one left
    cx.simulate_display_removed(first);
    assert_eq!(state(cx), (vec![second], Some(second), true));
    assert_eq!(cx.update(|cx| cx.windows().len()), 1);
    assert!(cx.update(|cx| Screens::login_window(cx)).is_some());

    // unplugging a screen without the login leaves the login alone
    cx.simulate_display_added(first, None);
    cx.simulate_display_removed(first);
    assert_eq!(state(cx), (vec![second], Some(second), true));
  }
}
