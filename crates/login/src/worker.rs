//! One forked worker per PAM transaction. pam_systemd puts the process that
//! opens the session into it, so each session needs its own process; the
//! worker keeps PAM open until its session ends and closes it after.
//!
//! Manager and worker talk over a SOCK_SEQPACKET pair, one message a packet:
//! the worker sends A (authorized), N (denied) or X + text (failed), after G
//! it opens the session and sends O, after L it starts the session and sends
//! L + pid. Closing the pair stops the session

use std::{
  ffi::{CStr, CString},
  os::fd::{AsFd, AsRawFd, OwnedFd},
  path::PathBuf,
  time::Duration,
};

use anyhow::{Context as _, Result, bail};
use pam_client::{Context, ConversationHandler, ErrorCode, Flag};
use rustix::{
  net::{AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType, recv, send, socketpair},
  process::{Pid, PidfdFlags, Signal, kill_process, kill_process_group, pidfd_open},
};

use crate::{handoff, user::User, vt};

pub enum Auth {
  /// The greeter account: no prompt, only account checks
  Greeter,
  Password(String),
  /// Fingerprint or face: the PAM modules ask the hardware, not us
  Scan,
}

pub struct Job {
  pub service: String,
  /// The name as typed, for PAM
  pub name: String,
  /// None for a name without an account: PAM still runs, with its delays,
  /// so the answer does not tell which accounts exist
  pub user: Option<User>,
  pub auth: Auth,
  pub vt: u32,
  pub class: &'static str,
  pub cmd: Vec<String>,
  /// For PAM, so pam_systemd sees them
  pub session_env: Vec<String>,
  /// For the session process only
  pub env: Vec<(String, String)>,
  pub handoff: PathBuf,
}

pub enum Answer {
  Authorized,
  Denied,
  Failed(String),
}

pub struct Worker {
  pub control: OwnedFd,
  pub pidfd: OwnedFd,
  pid: Pid,
}

impl Worker {
  pub fn spawn(job: Job) -> Result<Self> {
    let (ours, theirs) = socketpair(
      AddressFamily::UNIX,
      SocketType::SEQPACKET,
      SocketFlags::CLOEXEC,
      None,
    )?;
    // SAFETY: the manager is single threaded, the child only runs `run`
    match unsafe { libc::fork() } {
      -1 => bail!("fork: {}", std::io::Error::last_os_error()),
      0 => {
        drop(ours);
        run(job, theirs)
      }
      pid => {
        let pid = Pid::from_raw(pid).context("fork pid")?;
        Ok(Self {
          control: ours,
          pidfd: pidfd_open(pid, PidfdFlags::empty())?,
          pid,
        })
      }
    }
  }

  /// The next message, empty when the worker ended
  pub fn recv(&self, timeout: Option<Duration>) -> Result<Vec<u8>> {
    let ready = handoff::wait(&[self.control.as_fd()], timeout)?;
    if !ready[0] {
      bail!("worker did not answer");
    }
    let mut buf = [0u8; 512];
    let (_, len) = recv(&self.control, &mut buf, RecvFlags::DONTWAIT)?;
    Ok(buf[..len].to_vec())
  }

  pub fn answer(&self, timeout: Option<Duration>) -> Result<Answer> {
    Ok(match self.recv(timeout)?.as_slice() {
      b"A" => Answer::Authorized,
      b"N" => Answer::Denied,
      [b'X', text @ ..] => Answer::Failed(String::from_utf8_lossy(text).into()),
      _ => Answer::Failed("login stopped".into()),
    })
  }

  /// G then O: the PAM session is open
  pub fn open(&self) -> Result<()> {
    send(&self.control, b"G", SendFlags::NOSIGNAL)?;
    match self.recv(Some(Duration::from_secs(15)))?.as_slice() {
      b"O" => Ok(()),
      other => bail!("session setup failed: {}", String::from_utf8_lossy(other)),
    }
  }

  /// L: start the session, its pid
  pub fn launch(&self) -> Result<i32> {
    send(&self.control, b"L", SendFlags::NOSIGNAL)?;
    match self.recv(Some(Duration::from_secs(3)))?.as_slice() {
      [b'L', pid @ ..] if pid.len() == 4 => Ok(i32::from_ne_bytes(pid.try_into()?)),
      _ => bail!("session did not start"),
    }
  }

  /// Waits `timeout` for the worker to end on its own
  pub fn wait(&self, timeout: Duration) -> bool {
    handoff::readable(self.pidfd.as_fd(), timeout).unwrap_or(false)
  }

  /// Kills a scan now, with the camera or reader helpers it started
  pub fn kill(&self) {
    let _ = kill_process_group(self.pid, Signal::KILL);
    let _ = kill_process(self.pid, Signal::KILL);
  }
}

impl Drop for Worker {
  /// The worker sees the hangup, stops its session and closes PAM
  fn drop(&mut self) {
    let _ = rustix::net::shutdown(&self.control, rustix::net::Shutdown::Both);
    if !self.wait(Duration::from_secs(3)) {
      tracing::warn!(
        "worker {} did not end, killing it",
        self.pid.as_raw_nonzero()
      );
      self.kill();
    }
    // SAFETY: reaps our own child
    unsafe { libc::waitpid(self.pid.as_raw_nonzero().get(), std::ptr::null_mut(), 0) };
  }
}

/// Answers the password prompt, nothing else
struct Conversation(Option<CString>);

impl ConversationHandler for Conversation {
  fn prompt_echo_on(&mut self, _prompt: &CStr) -> Result<CString, ErrorCode> {
    Err(ErrorCode::CONV_ERR)
  }

  fn prompt_echo_off(&mut self, _prompt: &CStr) -> Result<CString, ErrorCode> {
    // a second prompt, like a new password, is not ours to answer
    self.0.take().ok_or(ErrorCode::CONV_ERR)
  }

  fn text_info(&mut self, msg: &CStr) {
    tracing::info!("pam: {}", msg.to_string_lossy());
  }

  fn error_msg(&mut self, msg: &CStr) {
    tracing::warn!("pam: {}", msg.to_string_lossy());
  }
}

fn reply(control: &OwnedFd, message: &[u8]) {
  let _ = send(control, message, SendFlags::NOSIGNAL);
}

/// The next byte from the manager, `None` when it hung up
fn order(control: &OwnedFd) -> Option<u8> {
  let mut buf = [0u8];
  match recv(control, &mut buf, RecvFlags::empty()) {
    Ok((_, 1)) => Some(buf[0]),
    _ => None,
  }
}

fn run(job: Job, control: OwnedFd) -> ! {
  // SAFETY: plain syscalls in the forked child
  unsafe {
    // the manager's stop is our hangup, then we still close PAM
    libc::signal(libc::SIGTERM, libc::SIG_IGN);
    if matches!(job.auth, Auth::Scan) {
      libc::setpgid(0, 0);
    }
  }
  let code = match work(job, &control) {
    Ok(()) => 0,
    Err(e) => {
      tracing::warn!("{e:#}");
      reply(&control, format!("X{e}").as_bytes());
      1
    }
  };
  // SAFETY: no destructors of the manager's state may run here
  unsafe { libc::_exit(code) }
}

fn work(job: Job, control: &OwnedFd) -> Result<()> {
  let greeter = matches!(job.auth, Auth::Greeter);
  let password = match job.auth {
    Auth::Password(ref password) => Some(CString::new(password.as_str())?),
    _ => None,
  };
  let mut pam = Context::new(&job.service, Some(&job.name), Conversation(password))?;
  pam.set_tty(Some(&format!("tty{}", job.vt)))?;
  if !greeter {
    match pam.authenticate(Flag::DISALLOW_NULL_AUTHTOK) {
      Ok(()) => {}
      Err(e)
        if matches!(
          e.code(),
          ErrorCode::AUTH_ERR
            | ErrorCode::USER_UNKNOWN
            | ErrorCode::MAXTRIES
            | ErrorCode::CRED_INSUFFICIENT
        ) =>
      {
        reply(control, b"N");
        return Ok(());
      }
      Err(e) => return Err(anyhow::Error::from(e)),
    }
  }
  // shortcut: an expired password fails here, no change dialog yet
  pam.acct_mgmt(Flag::NONE)?;
  // a module may have changed who logs in
  if pam.user()? != job.name {
    bail!("PAM changed the account");
  }
  let Some(user) = &job.user else {
    reply(control, b"N");
    return Ok(());
  };
  reply(control, b"A");
  if order(control) != Some(b'G') {
    return Ok(());
  }

  let name = CString::new(user.name.as_str())?;
  // SAFETY: plain syscalls; the groups are for modules that open files as the user
  unsafe {
    if libc::setgid(user.gid) != 0 || libc::initgroups(name.as_ptr(), user.gid) != 0 {
      bail!("groups: {}", std::io::Error::last_os_error());
    }
  }
  for entry in [
    format!("XDG_SESSION_CLASS={}", job.class),
    "XDG_SESSION_TYPE=wayland".into(),
    "XDG_SEAT=seat0".into(),
    format!("XDG_VTNR={}", job.vt),
  ]
  .iter()
  .chain(&job.session_env)
  {
    pam.putenv(entry)?;
  }
  let session = pam.open_session(Flag::NONE)?;
  // PAM still holds the password
  unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) };
  reply(control, b"O");
  if order(control) != Some(b'L') {
    return Ok(());
  }

  let mut env: Vec<CString> = session
    .envlist()
    .iter()
    .map(|item| item.as_cstr().to_owned())
    .collect();
  let path = std::env::var("PATH").unwrap_or_default();
  for (key, value) in [
    ("HOME", user.home.as_str()),
    ("USER", &user.name),
    ("LOGNAME", &user.name),
    ("SHELL", &user.shell),
    ("PATH", &path),
    ("UMBRIEL_HANDOFF_SOCKET", &job.handoff.to_string_lossy()),
  ]
  .into_iter()
  .chain(job.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
  {
    env.push(CString::new(format!("{key}={value}"))?);
  }
  let args = job
    .cmd
    .iter()
    .map(|arg| CString::new(arg.as_str()))
    .collect::<Result<Vec<_>, _>>()?;
  if args.is_empty() {
    bail!("empty session command");
  }

  // SAFETY: the worker is single threaded too
  let child = unsafe { libc::fork() };
  if child == 0 {
    exec(&job, user, &args, &env, control);
  }
  if child < 0 {
    bail!("fork: {}", std::io::Error::last_os_error());
  }
  let mut launched = b"L".to_vec();
  launched.extend_from_slice(&child.to_ne_bytes());
  reply(control, &launched);

  let pid = Pid::from_raw(child).context("pid")?;
  let pidfd = pidfd_open(pid, PidfdFlags::empty())?;
  let ready = handoff::wait(&[pidfd.as_fd(), control.as_fd()], None)?;
  if !ready[0] {
    // the manager is done with this session, or gone
    let _ = kill_process_group(pid, Signal::TERM);
    if !handoff::readable(pidfd.as_fd(), Duration::from_millis(1200))? {
      let _ = kill_process_group(pid, Signal::KILL);
      let _ = kill_process(pid, Signal::KILL);
    }
  }
  let mut status = 0;
  // SAFETY: reaps our own child
  unsafe { libc::waitpid(child, &mut status, 0) };
  if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) != 0 {
    tracing::info!("{} exited with {}", job.cmd[0], libc::WEXITSTATUS(status));
  }
  // dropping the session closes it and deletes the credentials
  drop(session);
  Ok(())
}

fn exec(job: &Job, user: &User, args: &[CString], env: &[CString], control: &OwnedFd) -> ! {
  let fail = |what: &str| -> ! {
    tracing::error!("session {what}: {}", std::io::Error::last_os_error());
    unsafe { libc::_exit(126) }
  };
  if vt::claim(job.vt).is_err() {
    fail("terminal");
  }
  // SAFETY: plain syscalls in the forked child before exec
  unsafe {
    libc::close(control.as_raw_fd());
    libc::signal(libc::SIGTERM, libc::SIG_DFL);
    if libc::setresgid(user.gid, user.gid, user.gid) != 0 {
      fail("group");
    }
    if libc::setresuid(user.uid, user.uid, user.uid) != 0 {
      fail("user");
    }
    let home = CString::new(user.home.as_str()).unwrap_or_default();
    if libc::chdir(home.as_ptr()) != 0 {
      libc::chdir(c"/".as_ptr());
    }
    let mut argv: Vec<_> = args.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
    let mut envp: Vec<_> = env.iter().map(|e| e.as_ptr()).collect();
    envp.push(std::ptr::null());
    libc::execvpe(argv[0], argv.as_ptr(), envp.as_ptr());
  }
  fail("exec")
}
