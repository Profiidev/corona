//! corona-login: runs the Corona greeter under `umbriel --greeter` on the login
//! VT, checks logins over PAM and hands the screen to the session on the next
//! free VT. At logout a compositor that speaks the handoff shows our frame
//! until a fresh greeter has taken over

use std::{
  fs::{self, File},
  io::{BufReader, BufWriter},
  os::{
    fd::{AsFd, OwnedFd},
    unix::{fs::PermissionsExt, net::UnixStream, process::CommandExt},
  },
  path::{Path, PathBuf},
  process::{Command, ExitCode, Stdio},
  sync::atomic::{AtomicBool, Ordering},
  thread::sleep,
  time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use corona_login_ipc::{self as ipc, Reply, Request, Session};
use rustix::{
  fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create},
  net::{SocketType, sockopt::socket_peercred},
  process::getsid,
};

mod config;
mod frame;
mod handoff;
mod user;
mod vt;
mod worker;

use handoff::Listener;
use user::User;
use worker::{Answer, Auth, Job, Worker};

const RUN: &str = "/run/corona-login";
const GREETER: &str = "corona-login-greeter";
const LOGIN: &str = "corona-login";
const SCANS: [&str; 2] = ["corona-login-fingerprint", "corona-login-face"];

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
  STOP.store(true, Ordering::Relaxed);
}

/// Umbriel speaks the handoff itself, so its sessions need no listing
fn native(session: &Session) -> bool {
  session.env.iter().any(|var| {
    var
      .strip_prefix("XDG_CURRENT_DESKTOP=")
      .is_some_and(|names| names.split(':').any(|name| name == "Umbriel"))
  })
}

fn main() -> ExitCode {
  tracing_subscriber::fmt()
    .without_time()
    .with_writer(std::io::stderr)
    .init();
  let result = match std::env::args().nth(1).as_deref() {
    Some("--frame") => render(),
    None => Manager::new().and_then(|mut m| m.run()),
    Some(_) => Err(anyhow::anyhow!("usage: corona-login [--frame]")),
  };
  match result {
    Ok(()) => ExitCode::SUCCESS,
    Err(e) => {
      tracing::error!("{e:#}");
      ExitCode::FAILURE
    }
  }
}

/// As the greeter account: the handoff frame on stdout
fn render() -> Result<()> {
  let file = config::read(Path::new(ipc::CONFIG_PATH))?;
  let greeter = file.greeter;
  let background = (greeter.background.as_deref())
    .and_then(config::parse_color)
    .unwrap_or(0);
  let mut out = BufWriter::new(std::io::stdout().lock());
  frame::write(
    &mut out,
    greeter.wallpaper.as_deref(),
    &greeter.wallpapers,
    background,
  )
}

/// The greeter's compositor on the login VT
struct Screen {
  worker: Worker,
  peer: OwnedFd,
  pid: i32,
  _handoff: Listener,
}

/// A running session
struct Desktop {
  worker: Worker,
  /// None for a compositor without the handoff
  peer: Option<OwnedFd>,
  vt: u32,
  _handoff: Listener,
}

/// A checked login, not started yet
struct Login {
  worker: Worker,
  /// Always there once PAM authorized: the worker denies names without one
  user: Option<User>,
  session: Session,
  vt: u32,
  handoff: Listener,
}

struct Manager {
  config: config::Login,
  monitor: Option<String>,
  greeter: User,
  plymouth: bool,
}

impl Manager {
  fn new() -> Result<Self> {
    ensure!(
      rustix::process::geteuid().is_root(),
      "corona-login must run as root"
    );
    // SAFETY: plain syscalls at start, before any thread
    unsafe {
      libc::prctl(libc::PR_SET_DUMPABLE, 0);
      libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
      libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
    }
    let file = config::read(Path::new(ipc::CONFIG_PATH))?;
    let greeter = User::find(&file.login.greeter_user)?;
    ensure!(greeter.uid != 0, "the greeter account must not be root");
    for service in [GREETER, LOGIN] {
      ensure!(
        installed(service),
        "missing PAM service /etc/pam.d/{service}"
      );
    }
    fs::create_dir_all(RUN)?;
    fs::set_permissions(RUN, fs::Permissions::from_mode(0o711))?;
    Ok(Self {
      plymouth: file.login.plymouth.is_some(),
      config: file.login,
      monitor: file.greeter.monitor,
      greeter,
    })
  }

  fn run(&mut self) -> Result<()> {
    let _lock = lock()?;
    self.plymouth("deactivate", &[]);
    let mut desktop = None;
    let mut failures = 0;
    while !STOP.load(Ordering::Relaxed) {
      match self.cycle(desktop.take()) {
        Ok(started) => {
          failures = 0;
          desktop = self.ended(started);
        }
        Err(e) if !STOP.load(Ordering::Relaxed) => {
          tracing::error!("{e:#}");
          failures += 1;
          ensure!(failures < 3, "giving up after three failed greeter starts");
          sleep(Duration::from_secs(1));
        }
        Err(_) => {}
      }
    }
    Ok(())
  }

  fn plymouth(&mut self, command: &str, args: &[&str]) {
    if let Some(plymouth) = self
      .plymouth
      .then_some(self.config.plymouth.as_ref())
      .flatten()
    {
      let _ = Command::new(plymouth).arg(command).args(args).status();
    }
  }

  /// A fresh greeter, the old desktop retired once it shows, then logins
  /// until one starts a session
  fn cycle(&mut self, previous: Option<Desktop>) -> Result<Desktop> {
    let from = vt::active()?;
    let listener = Listener::new(
      &Path::new(RUN).join("greeter"),
      self.greeter.uid,
      SocketType::STREAM,
    )?;
    let screen = self.start_greeter(from, &listener.path);
    if self.plymouth {
      self.plymouth("quit", &["--retain-splash"]);
      self.plymouth = false;
    }
    if let Some(previous) = previous {
      retire(previous);
    }
    let screen = screen?;
    let login = self.serve(&screen, &listener)?;
    self.hand_over(screen, login)
  }

  fn start_greeter(&self, from: u32, socket: &Path) -> Result<Screen> {
    let handoff = Listener::new(
      &Path::new(RUN).join("handoff-greeter"),
      self.greeter.uid,
      SocketType::SEQPACKET,
    )?;
    let mut env: Vec<_> = self.config.environment.clone().into_iter().collect();
    env.push((ipc::SOCKET_ENV.into(), socket.to_string_lossy().into()));
    if let Some(monitor) = &self.monitor {
      env.push(("UMBRIEL_GREETER_LOCK_OUTPUT".into(), monitor.clone()));
    }
    let worker = Worker::spawn(Job {
      service: GREETER.into(),
      name: self.greeter.name.clone(),
      user: Some(self.greeter.clone()),
      auth: Auth::Greeter,
      vt: self.config.vt,
      class: "greeter",
      cmd: vec![
        self.config.umbriel.to_string_lossy().into(),
        "--greeter".into(),
        self.config.greeter.to_string_lossy().into(),
      ],
      session_env: Vec::new(),
      env,
      handoff: handoff.path.clone(),
    })?;
    match worker.answer(Some(Duration::from_secs(10)))? {
      Answer::Authorized => {}
      Answer::Denied => bail!("PAM refused the greeter account"),
      Answer::Failed(e) => bail!("greeter session: {e}"),
    }
    worker.open()?;
    vt::activate(from, self.config.vt)?;
    let pid = worker.launch()?;
    let peer = handoff.accept(
      self.greeter.uid,
      Duration::from_secs(15),
      worker.pidfd.as_fd(),
    )?;
    ensure!(
      socket_peercred(&peer)?.pid.as_raw_nonzero().get() == pid,
      "handoff from another process"
    );
    handoff::send_frame(&peer, self.frame().as_ref())?;
    handoff::expect(&peer, handoff::READY, Duration::from_secs(5))?;
    Ok(Screen {
      worker,
      peer,
      pid,
      _handoff: handoff,
    })
  }

  /// Greeter connections until one logs in
  fn serve(&self, screen: &Screen, listener: &Listener) -> Result<Login> {
    loop {
      let ready = handoff::wait(
        &[
          listener.fd.as_fd(),
          screen.worker.pidfd.as_fd(),
          screen.peer.as_fd(),
        ],
        None,
      )?;
      ensure!(!STOP.load(Ordering::Relaxed), "stopping");
      // an unlock without our Success also ends the greeter here
      ensure!(!ready[1] && !ready[2], "the greeter compositor ended");
      if !ready[0] {
        continue;
      }
      let client = rustix::net::accept_with(&listener.fd, rustix::net::SocketFlags::CLOEXEC)?;
      let peer = socket_peercred(&client)?;
      if peer.uid.as_raw() != self.greeter.uid
        || getsid(Some(peer.pid)).map(|sid| sid.as_raw_nonzero().get()) != Ok(screen.pid)
      {
        tracing::warn!("refused a greeter connection from outside the greeter compositor");
        continue;
      }
      match self.converse(screen, UnixStream::from(client)) {
        Ok(Some(login)) => return Ok(login),
        Ok(None) => {}
        Err(e) => tracing::warn!("greeter connection: {e:#}"),
      }
    }
  }

  /// One greeter connection: its attempts until one succeeds or it leaves
  fn converse(&self, screen: &Screen, stream: UnixStream) -> Result<Option<Login>> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut input = BufReader::new(stream.try_clone()?);
    let mut output = stream.try_clone()?;
    let mut scans: Vec<Login> = Vec::new();
    loop {
      let mut fds = vec![
        stream.as_fd(),
        screen.worker.pidfd.as_fd(),
        screen.peer.as_fd(),
      ];
      fds.extend(scans.iter().map(|s| s.worker.control.as_fd()));
      let ready = handoff::wait(&fds, None)?;
      ensure!(!STOP.load(Ordering::Relaxed), "stopping");
      ensure!(!ready[1] && !ready[2], "the greeter compositor ended");

      if let Some(i) = (0..scans.len()).find(|&i| ready[3 + i]) {
        let scan = scans.remove(i);
        match scan.worker.answer(Some(Duration::ZERO)) {
          Ok(Answer::Authorized) => {
            kill(&mut scans);
            ipc::write(&mut output, &Reply::Success)?;
            return Ok(Some(scan));
          }
          Ok(Answer::Denied) => ipc::write(&mut output, &Reply::Denied)?,
          Ok(Answer::Failed(_)) | Err(_) if scans.is_empty() => ipc::write(
            &mut output,
            &Reply::Failed {
              message: "scan failed".into(),
            },
          )?,
          _ => {}
        }
        continue;
      }
      if !ready[0] {
        continue;
      }
      let Some(request) = ipc::read::<Request>(&mut input)? else {
        return Ok(None);
      };
      match request {
        Request::Login {
          user,
          password,
          session,
        } => {
          kill(&mut scans);
          let login = match self.login(&user, &session, LOGIN, Auth::Password(password)) {
            Ok(login) => login,
            Err(e) => {
              let message = format!("{e:#}");
              ipc::write(&mut output, &Reply::Failed { message })?;
              continue;
            }
          };
          match login.worker.answer(None)? {
            Answer::Authorized => {
              ipc::write(&mut output, &Reply::Success)?;
              return Ok(Some(login));
            }
            Answer::Denied => ipc::write(&mut output, &Reply::Denied)?,
            Answer::Failed(message) => ipc::write(&mut output, &Reply::Failed { message })?,
          }
        }
        Request::Scan { user, session } => {
          kill(&mut scans);
          for service in SCANS.iter().filter(|s| installed(s)) {
            match self.login(&user, &session, service, Auth::Scan) {
              Ok(scan) => scans.push(scan),
              Err(e) => tracing::info!("{service}: {e:#}"),
            }
          }
          let reply = if scans.is_empty() {
            Reply::Failed {
              message: "no fingerprint or face login".into(),
            }
          } else {
            Reply::Listening
          };
          ipc::write(&mut output, &reply)?;
        }
        Request::Cancel => kill(&mut scans),
      }
    }
  }

  /// A worker checking `name` with PAM `service` for `session`, on a free VT
  fn login(&self, name: &str, session: &str, service: &str, auth: Auth) -> Result<Login> {
    let sessions = ipc::sessions();
    let session = (sessions.into_iter().find(|s| s.id == session))
      .with_context(|| format!("no session {session}"))?;
    // the greeter account logs in like a name without an account: never
    let user = User::find(name).ok().filter(|u| u.uid != self.greeter.uid);
    let vt = vt::reserve(self.config.vt)?;
    // one worker per service at a time, scans may share the free VT
    let handoff = Listener::new(
      &Path::new(RUN).join(format!("handoff-{service}")),
      user.as_ref().map_or(0, |u| u.uid),
      SocketType::SEQPACKET,
    )?;
    let worker = Worker::spawn(Job {
      service: service.into(),
      name: name.into(),
      user: user.clone(),
      auth,
      vt,
      class: "user",
      cmd: session.cmd.clone(),
      session_env: session.env.clone(),
      env: Vec::new(),
      handoff: handoff.path.clone(),
    })?;
    Ok(Login {
      worker,
      user,
      session,
      vt,
      handoff,
    })
  }

  /// The greeter unlocked: its exit frame, the session on its VT, the
  /// session's first frame, then the greeter may go
  fn hand_over(&self, screen: Screen, login: Login) -> Result<Desktop> {
    let frame = self.frame();
    handoff::expect(&screen.peer, handoff::PREPARE, Duration::from_secs(10))?;
    handoff::send_frame(&screen.peer, frame.as_ref())?;
    handoff::expect(&screen.peer, handoff::EXITED, Duration::from_secs(3))?;

    let Login {
      worker,
      user,
      session,
      vt,
      handoff,
    } = login;
    let user = user.context("authorized without an account")?;
    let desktop = Desktop {
      worker,
      peer: None,
      vt,
      _handoff: handoff,
    };
    let start = || -> Result<Option<OwnedFd>> {
      desktop.worker.open()?;
      vt::activate(self.config.vt, vt)?;
      desktop.worker.launch()?;
      let speaks = self.config.handoff_sessions.contains(&session.id) || native(&session);
      let wait = Duration::from_secs(if speaks { 15 } else { 4 });
      match desktop
        ._handoff
        .accept(user.uid, wait, desktop.worker.pidfd.as_fd())
      {
        Ok(peer) => {
          handoff::send_frame(&peer, frame.as_ref())?;
          handoff::expect(&peer, handoff::READY, Duration::from_secs(5))?;
          Ok(Some(peer))
        }
        Err(_) if !speaks => {
          tracing::info!("{} started without the handoff", session.id);
          Ok(None)
        }
        Err(e) => Err(e),
      }
    };
    let started = start();
    handoff::done(&screen.peer);
    if !screen.worker.wait(Duration::from_secs(3)) {
      tracing::warn!("the greeter compositor did not exit");
    }
    drop(screen);
    vt::restore(self.config.vt);
    match started {
      Ok(peer) => Ok(Desktop { peer, ..desktop }),
      Err(e) => {
        drop(desktop);
        vt::restore(vt);
        Err(e)
      }
    }
  }

  /// Waits for the session to end; one that handed its screen back stays
  /// until the next greeter shows
  fn ended(&self, desktop: Desktop) -> Option<Desktop> {
    let Some(peer) = &desktop.peer else {
      // poll blocks until the session ends or a signal
      loop {
        let ended = handoff::wait(&[desktop.worker.pidfd.as_fd()], None).is_ok_and(|r| r[0]);
        if ended || STOP.load(Ordering::Relaxed) {
          break;
        }
      }
      vt::restore(desktop.vt);
      return None;
    };
    loop {
      let ready = handoff::wait(&[peer.as_fd(), desktop.worker.pidfd.as_fd()], None).ok()?;
      if STOP.load(Ordering::Relaxed) {
        return None;
      }
      if ready[1] {
        vt::restore(desktop.vt);
        return None;
      }
      if ready[0] {
        break;
      }
    }
    let handed = handoff::expect(peer, handoff::PREPARE, Duration::ZERO)
      .and_then(|()| handoff::send_frame(peer, self.frame().as_ref()))
      .and_then(|()| handoff::expect(peer, handoff::EXITED, Duration::from_secs(3)));
    match handed {
      Ok(()) => Some(desktop),
      Err(e) => {
        tracing::warn!("logout handoff: {e:#}");
        retire(desktop);
        None
      }
    }
  }

  /// The handoff frame in a sealed memfd, decoded as the greeter account:
  /// wallpapers are the greeter's to read, never root's
  fn frame(&self) -> Option<OwnedFd> {
    let made = || -> Result<OwnedFd> {
      let memfd = memfd_create(
        "login-frame",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
      )?;
      let mut child = Command::new("/proc/self/exe")
        .arg("--frame")
        .uid(self.greeter.uid)
        .gid(self.greeter.gid)
        .env_clear()
        .env("HOME", &self.greeter.home)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(File::from(memfd.try_clone()?))
        .spawn()?;
      let end = Instant::now() + Duration::from_millis(1500);
      let status = loop {
        if let Some(status) = child.try_wait()? {
          break status;
        }
        if Instant::now() > end {
          let _ = child.kill();
          child.wait()?;
          bail!("frame took too long");
        }
        sleep(Duration::from_millis(10));
      };
      ensure!(status.success(), "frame: {status}");
      fcntl_add_seals(
        &memfd,
        SealFlags::GROW | SealFlags::SHRINK | SealFlags::WRITE | SealFlags::SEAL,
      )?;
      Ok(memfd)
    };
    made()
      .inspect_err(|e| tracing::warn!("no handoff frame: {e:#}"))
      .ok()
  }
}

fn kill(scans: &mut Vec<Login>) {
  for scan in scans.drain(..) {
    scan.worker.kill();
  }
}

/// The desktop may exit now, the greeter shows
fn retire(desktop: Desktop) {
  if let Some(peer) = &desktop.peer {
    handoff::done(peer);
  }
  if !desktop.worker.wait(Duration::from_secs(3)) {
    tracing::warn!("the old session did not exit in time");
  }
  let vt = desktop.vt;
  drop(desktop);
  vt::restore(vt);
}

fn installed(service: &str) -> bool {
  Path::new("/etc/pam.d").join(service).is_file()
}

/// One manager per seat
fn lock() -> Result<File> {
  let file = File::options()
    .create(true)
    .truncate(false)
    .write(true)
    .open(PathBuf::from(RUN).join("lock"))?;
  rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
    .context("another corona-login runs")?;
  Ok(file)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn session(desktops: &str) -> Session {
    Session {
      id: "s".into(),
      name: "S".into(),
      cmd: vec![],
      env: vec![format!("XDG_CURRENT_DESKTOP={desktops}")],
    }
  }

  #[test]
  fn umbriel_sessions_speak_the_handoff() {
    assert!(native(&session("Umbriel")));
    assert!(native(&session("wlroots:Umbriel")));
    assert!(!native(&session("Hyprland")));
    assert!(!native(&session("UmbrielX")));
  }
}
