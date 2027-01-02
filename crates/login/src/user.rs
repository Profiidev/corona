use std::ffi::{CStr, CString};

use anyhow::{Context, Result};

#[derive(Clone, Debug)]
pub struct User {
  pub name: String,
  pub uid: u32,
  pub gid: u32,
  pub home: String,
  pub shell: String,
}

impl User {
  pub fn find(name: &str) -> Result<Self> {
    let cname = CString::new(name)?;
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    let mut found = std::ptr::null_mut();
    // SAFETY: buf outlives the strings we copy out of entry
    unsafe {
      libc::getpwnam_r(
        cname.as_ptr(),
        &mut entry,
        buf.as_mut_ptr(),
        buf.len(),
        &mut found,
      );
    }
    (!found.is_null())
      .then(|| {
        let text =
          |p: *const libc::c_char| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
        Self {
          name: name.into(),
          uid: entry.pw_uid,
          gid: entry.pw_gid,
          home: text(entry.pw_dir),
          shell: text(entry.pw_shell),
        }
      })
      .with_context(|| format!("no account {name}"))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn finds_root() {
    let root = User::find("root").unwrap();
    assert_eq!((root.uid, root.gid), (0, 0));
    assert!(User::find("no-such-account-here").is_err());
  }
}
