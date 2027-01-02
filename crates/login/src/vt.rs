//! Linux virtual terminals. Never `VT_WAITACTIVE`: a stalled release must not
//! hang the manager

use std::{
  ffi::c_int,
  fs::{File, OpenOptions},
  io::{self, Write},
  os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
  thread::sleep,
  time::Duration,
};

use anyhow::{Context, Result, bail};

const VT_OPENQRY: u64 = 0x5600;
const VT_GETSTATE: u64 = 0x5603;
const VT_ACTIVATE: u64 = 0x5606;
const KDGETMODE: u64 = 0x4B3B;
const KDSETMODE: u64 = 0x4B3A;
const TIOCGSID: u64 = 0x5429;
const KD_TEXT: c_int = 0;
const KD_GRAPHICS: c_int = 1;

#[repr(C)]
#[derive(Default)]
struct VtStat {
  active: u16,
  signal: u16,
  state: u16,
}

pub fn open(vt: u32) -> io::Result<File> {
  OpenOptions::new()
    .read(true)
    .write(true)
    .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
    .open(format!("/dev/tty{vt}"))
}

fn ioctl(file: &File, request: u64, arg: usize) -> io::Result<c_int> {
  // SAFETY: each request's argument is a value or a pointer to its struct
  let result = unsafe { libc::ioctl(file.as_raw_fd(), request as _, arg) };
  if result < 0 {
    return Err(io::Error::last_os_error());
  }
  Ok(result)
}

pub fn active() -> Result<u32> {
  let mut state = VtStat::default();
  ioctl(&open(0)?, VT_GETSTATE, &mut state as *mut _ as usize).context("VT_GETSTATE")?;
  Ok(state.active.into())
}

fn text_mode(file: &File) -> bool {
  let mut mode: c_int = -1;
  ioctl(file, KDGETMODE, &mut mode as *mut _ as usize).is_ok() && mode == KD_TEXT
}

/// No session has the VT as its controlling terminal
fn unowned(file: &File) -> bool {
  let mut sid: libc::pid_t = 0;
  ioctl(file, TIOCGSID, &mut sid as *mut _ as usize).is_err()
}

/// A free VT in text mode for a session, never `login`
pub fn reserve(login: u32) -> Result<u32> {
  // VT_OPENQRY offers the first VT nobody has open: keep rejected ones open
  // so it offers the next
  let mut skipped = Vec::new();
  for _ in 0..63 {
    let mut vt: c_int = 0;
    ioctl(&open(0)?, VT_OPENQRY, &mut vt as *mut _ as usize).context("VT_OPENQRY")?;
    if vt < 1 {
      break;
    }
    let file = open(vt as u32)?;
    if vt as u32 != login && text_mode(&file) {
      return Ok(vt as u32);
    }
    skipped.push(file);
  }
  bail!("no free terminal")
}

/// Switches from `from` to `to`, `to` in graphics mode first so the console
/// never shows between the two compositors
pub fn activate(from: u32, to: u32) -> Result<()> {
  if from == to {
    return Ok(());
  }
  let file = open(to)?;
  ioctl(&file, KDSETMODE, KD_GRAPHICS as usize).context("KDSETMODE")?;
  if active()? == from {
    ioctl(&file, VT_ACTIVATE, to as usize).context("VT_ACTIVATE")?;
    for _ in 0..200 {
      match active()? {
        vt if vt == to => return Ok(()),
        vt if vt != from => break,
        _ => sleep(Duration::from_millis(10)),
      }
    }
  }
  restore(to);
  bail!("switch from tty{from} to tty{to} did not complete")
}

/// Back to text mode once no session holds the VT
pub fn restore(vt: u32) {
  if let Ok(file) = open(vt)
    && unowned(&file)
    && let Err(e) = ioctl(&file, KDSETMODE, KD_TEXT as usize)
  {
    tracing::warn!("tty{vt} back to text mode: {e}");
  }
}

/// In a session's child before exec: its own session with `vt` as the
/// controlling terminal on stdin, stdout and stderr stay the journal
pub fn claim(vt: u32) -> io::Result<()> {
  // SAFETY: plain syscalls in the forked child
  unsafe {
    if libc::setsid() < 0 {
      return Err(io::Error::last_os_error());
    }
  }
  let mut file = open(vt)?;
  ioctl(&file, libc::TIOCSCTTY, 0)?;
  // clear the console, hide the cursor, should the compositor not draw at once
  let _ = file.write_all(b"\x1b[0;40m\x1b[H\x1b[2J\x1b[?25l\x1b[0m");
  // SAFETY: duplicating an open descriptor
  if unsafe { libc::dup2(file.as_raw_fd(), 0) } < 0 {
    return Err(io::Error::last_os_error());
  }
  Ok(())
}
