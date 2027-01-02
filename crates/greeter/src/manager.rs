//! The connection to corona-login, which Umbriel's login mode names in
//! `POLLEN_LOGIN_SOCKET`

use std::{io::BufReader, os::unix::net::UnixStream};

use anyhow::{Context, Result};
use corona_login_ipc::{self as ipc, Reply, Request};

pub struct Manager {
  stream: UnixStream,
  pub replies: flume::Receiver<Reply>,
}

impl Manager {
  pub fn connect() -> Result<Self> {
    let path = std::env::var_os(ipc::SOCKET_ENV)
      .with_context(|| format!("{} not set, not run by corona-login", ipc::SOCKET_ENV))?;
    let stream = UnixStream::connect(&path).context("connecting to corona-login")?;
    let (send, replies) = flume::unbounded();
    let mut input = BufReader::new(stream.try_clone()?);
    std::thread::spawn(move || {
      loop {
        match ipc::read::<Reply>(&mut input) {
          Ok(Some(reply)) => {
            if send.send(reply).is_err() {
              return;
            }
          }
          Ok(None) => return tracing::error!("greeter: corona-login hung up"),
          Err(e) => return tracing::error!("greeter: from corona-login: {e:#}"),
        }
      }
    });
    Ok(Self { stream, replies })
  }

  pub fn send(&self, request: &Request) -> Result<()> {
    ipc::write(&mut &self.stream, request)
  }
}
