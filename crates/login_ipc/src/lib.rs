//! The greeter and `corona-login` talk over a Unix stream socket, one JSON
//! message per line. The greeter is untrusted: the manager only takes account
//! names, a password and a session id from it, never commands or environment.

use std::io::{BufRead, Read, Write};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

mod sessions;

pub use sessions::{Session, find_sessions, sessions, users};

/// The one file both read: `[login]` for the manager, `[greeter]` for the greeter
pub const CONFIG_PATH: &str = "/etc/corona-login/config.toml";
/// Where Umbriel's login mode passes the manager's socket to the greeter
pub const SOCKET_ENV: &str = "POLLEN_LOGIN_SOCKET";
/// A line is a message; anything longer is garbage or an attack
pub const MAX_LINE: usize = 16 * 1024;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
  /// Check `password`; on success start `session` for `user`
  Login {
    user: String,
    password: String,
    session: String,
  },
  /// Start a fingerprint or face scan for `user`, the same session on success
  Scan { user: String, session: String },
  /// Stop the running scan
  Cancel,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
  /// A scan waits for a finger or a face
  Listening,
  /// Wrong password or scan mismatch; the greeter may try again
  Denied,
  /// The attempt could not run, like a missing session or account problem
  Failed { message: String },
  /// Authorized: unlock the lock so Umbriel hands the screen over
  Success,
}

pub fn write<T: Serialize>(out: &mut impl Write, message: &T) -> Result<()> {
  let mut line = serde_json::to_vec(message)?;
  ensure!(line.len() < MAX_LINE, "message too long");
  line.push(b'\n');
  out.write_all(&line)?;
  out.flush()?;
  Ok(())
}

/// The next message, `None` when the peer hung up
pub fn read<T: DeserializeOwned>(input: &mut impl BufRead) -> Result<Option<T>> {
  let mut line = Vec::new();
  let read = Read::take(input, MAX_LINE as u64 + 1).read_until(b'\n', &mut line)?;
  if read == 0 {
    return Ok(None);
  }
  if line.last() != Some(&b'\n') {
    bail!("message too long or cut off");
  }
  serde_json::from_slice(&line)
    .map(Some)
    .context("bad message")
}

#[cfg(test)]
mod tests {
  use std::io::Cursor;

  use super::*;

  #[test]
  fn round_trips() {
    let mut buf = Vec::new();
    let login = Request::Login {
      user: "alice".into(),
      password: "a\nb".into(),
      session: "hyprland".into(),
    };
    write(&mut buf, &login).unwrap();
    write(&mut buf, &Reply::Denied).unwrap();
    let mut input = Cursor::new(buf);
    assert_eq!(read::<Request>(&mut input).unwrap(), Some(login));
    assert_eq!(read::<Reply>(&mut input).unwrap(), Some(Reply::Denied));
    assert_eq!(read::<Reply>(&mut input).unwrap(), None);
  }

  #[test]
  fn refuses_long_or_cut_lines() {
    let long = vec![b'x'; MAX_LINE + 10];
    assert!(read::<Reply>(&mut Cursor::new(long)).is_err());
    assert!(read::<Reply>(&mut Cursor::new(b"{\"type\":\"denied\"}".to_vec())).is_err());
  }
}
