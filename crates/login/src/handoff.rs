//! Umbriel's handoff socket. The compositor connects to `UMBRIEL_HANDOFF_SOCKET`,
//! checks we are root, and then: R when its first frame shows, P when it wants
//! to end and needs an exit frame, E when that frame is on screen. We send F
//! with a sealed memfd of [`crate::frame`] records, and D once it may exit

use std::{
  fs,
  io::IoSlice,
  mem::MaybeUninit,
  os::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    unix::fs::{PermissionsExt, chown},
  },
  path::{Path, PathBuf},
  time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use rustix::{
  event::{PollFd, PollFlags, Timespec, poll},
  io::Errno,
  net::{
    AddressFamily, RecvFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketAddrUnix,
    SocketFlags, SocketType, accept_with, bind, listen, recv, send, sendmsg, socket_with,
    sockopt::socket_peercred,
  },
};

pub const READY: u8 = b'R';
pub const PREPARE: u8 = b'P';
pub const EXITED: u8 = b'E';

/// A listening socket at `path` only `uid` can connect to
pub struct Listener {
  pub fd: OwnedFd,
  pub path: PathBuf,
}

impl Listener {
  pub fn new(path: &Path, uid: u32, kind: SocketType) -> Result<Self> {
    let _ = fs::remove_file(path);
    let fd = socket_with(AddressFamily::UNIX, kind, SocketFlags::CLOEXEC, None)?;
    bind(&fd, &SocketAddrUnix::new(path)?).with_context(|| format!("bind {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    chown(path, Some(uid), None)?;
    listen(&fd, 4)?;
    Ok(Self {
      fd,
      path: path.into(),
    })
  }

  /// The next connection from `uid` within `timeout`, given up once
  /// `worker` (a pidfd) ended
  pub fn accept(&self, uid: u32, timeout: Duration, worker: BorrowedFd) -> Result<OwnedFd> {
    let end = Instant::now() + timeout;
    loop {
      let left = end.saturating_duration_since(Instant::now());
      let ready = wait(&[self.fd.as_fd(), worker], Some(left))?;
      if ready[1] {
        bail!(
          "the session ended before it connected to {}",
          self.path.display()
        );
      }
      if !ready[0] {
        if left.is_zero() {
          bail!("nobody connected to {}", self.path.display());
        }
        continue;
      }
      let peer = accept_with(&self.fd, SocketFlags::CLOEXEC)?;
      if socket_peercred(&peer)?.uid.as_raw() == uid {
        return Ok(peer);
      }
      tracing::warn!(
        "refused a connection to {} from another user",
        self.path.display()
      );
    }
  }
}

impl Drop for Listener {
  fn drop(&mut self) {
    let _ = fs::remove_file(&self.path);
  }
}

/// `fd` has data or hung up within `timeout`, a signal counts as not
pub fn readable(fd: BorrowedFd, timeout: Duration) -> Result<bool> {
  Ok(
    wait(&[fd], Some(timeout))?
      .first()
      .is_some_and(|&ready| ready),
  )
}

/// Which of `fds` became readable or hung up; none on timeout or a signal
pub fn wait(fds: &[BorrowedFd], timeout: Option<Duration>) -> Result<Vec<bool>> {
  let mut polls: Vec<_> = fds
    .iter()
    .map(|&fd| PollFd::from_borrowed_fd(fd, PollFlags::IN))
    .collect();
  let timeout = timeout.map(|t| {
    Timespec::try_from(t).unwrap_or(Timespec {
      tv_sec: i64::MAX,
      tv_nsec: 0,
    })
  });
  match poll(&mut polls, timeout.as_ref()) {
    Ok(_) | Err(Errno::INTR) => Ok(polls.iter().map(|p| !p.revents().is_empty()).collect()),
    Err(e) => Err(e.into()),
  }
}

/// The next tag within `timeout`
pub fn tag(peer: &OwnedFd, timeout: Duration) -> Result<u8> {
  if !readable(peer.as_fd(), timeout)? {
    bail!("compositor did not answer");
  }
  let mut tag = [0u8];
  match recv(peer, &mut tag, RecvFlags::DONTWAIT)? {
    (_, 1) => Ok(tag[0]),
    _ => bail!("compositor hung up"),
  }
}

pub fn expect(peer: &OwnedFd, want: u8, timeout: Duration) -> Result<()> {
  match tag(peer, timeout)? {
    got if got == want => Ok(()),
    got => bail!("compositor sent {:?}, not {:?}", got as char, want as char),
  }
}

/// F with the frame, or without one when it could not be made
pub fn send_frame(peer: &OwnedFd, frame: Option<&OwnedFd>) -> Result<()> {
  let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
  let mut control = SendAncillaryBuffer::new(&mut space);
  let fds = frame.map(|f| [f.as_fd()]);
  if let Some(fds) = &fds {
    control.push(SendAncillaryMessage::ScmRights(fds));
  }
  sendmsg(
    peer,
    &[IoSlice::new(b"F")],
    &mut control,
    SendFlags::NOSIGNAL,
  )?;
  Ok(())
}

/// D: the next compositor shows, this one may exit
pub fn done(peer: &OwnedFd) {
  let _ = send(peer, b"D", SendFlags::NOSIGNAL);
}

#[cfg(test)]
mod tests {
  use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, recvmsg, socketpair};

  use super::*;

  #[test]
  fn exchanges_tags_and_frames() {
    let (ours, theirs) = socketpair(
      AddressFamily::UNIX,
      SocketType::SEQPACKET,
      SocketFlags::CLOEXEC,
      None,
    )
    .unwrap();
    send(&theirs, b"R", SendFlags::empty()).unwrap();
    expect(&ours, READY, Duration::from_secs(1)).unwrap();
    send(&theirs, b"E", SendFlags::empty()).unwrap();
    assert!(expect(&ours, PREPARE, Duration::from_secs(1)).is_err());
    assert!(tag(&ours, Duration::from_millis(10)).is_err());

    let frame = rustix::fs::memfd_create("t", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
    send_frame(&ours, Some(&frame)).unwrap();
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut tag = [0u8];
    let got = recvmsg(
      &theirs,
      &mut [std::io::IoSliceMut::new(&mut tag)],
      &mut control,
      RecvFlags::empty(),
    )
    .unwrap();
    assert_eq!((got.bytes, tag), (1, *b"F"));
    let fds = control
      .drain()
      .filter(|m| matches!(m, RecvAncillaryMessage::ScmRights(_)));
    assert_eq!(fds.count(), 1);

    drop(theirs);
    assert!(tag_of_hangup(&ours));
  }

  fn tag_of_hangup(peer: &OwnedFd) -> bool {
    tag(peer, Duration::from_secs(1)).is_err()
  }
}
