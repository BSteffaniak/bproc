//! Broker housekeeping.

use crate::privileged::BrokerCtx;
use bproc_broker::{Fault, Handler, Peer, Privilege, Request};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Who the broker is (for diagnostics and tests).
#[derive(Serialize, Deserialize)]
pub struct Hello;

#[derive(Debug, Serialize, Deserialize)]
pub struct HelloReply {
    pub pid: u32,
    pub admin: bool,
}

impl Request for Hello {
    const NAME: &'static str = "system.hello";
    const PRIVILEGE: Privilege = Privilege::Preferred;
    type Output = HelloReply;
}
impl Handler<BrokerCtx> for Hello {
    fn handle(self, _: &mut BrokerCtx, _: &Peer) -> Result<HelloReply, Fault> {
        Ok(HelloReply {
            pid: std::process::id(),
            admin: crate::privileged::running_as_admin(),
        })
    }
}

/// Give files that earlier `sudo bproc` runs created as root back to the
/// user (the assistant's session store, bproc's config). Only paths inside
/// the user's home are touched, symlinks are never followed, and only files
/// owned by root change owner.
#[derive(Serialize, Deserialize)]
pub struct RepairOwnership {
    pub roots: Vec<PathBuf>,
}
impl Request for RepairOwnership {
    const NAME: &'static str = "system.repair_ownership";
    const PRIVILEGE: Privilege = Privilege::Required;
    /// Number of entries handed back.
    type Output = usize;
}
impl Handler<BrokerCtx> for RepairOwnership {
    #[cfg(unix)]
    fn handle(self, _: &mut BrokerCtx, peer: &Peer) -> Result<usize, Fault> {
        let (Some(uid), Some(gid)) = (peer.uid, peer.gid) else {
            return Err(Fault::bad_request("the broker does not know the user"));
        };
        let home = home_of(uid).ok_or_else(|| Fault::failed("unknown user"))?;
        let mut repaired = 0;
        for root in self.roots {
            let root = std::fs::canonicalize(&root).unwrap_or(root);
            if !root.starts_with(&home) || root == home {
                return Err(Fault::denied(format!(
                    "{} is not inside {}",
                    root.display(),
                    home.display()
                )));
            }
            repaired += repair(&root, uid, gid);
        }
        Ok(repaired)
    }

    #[cfg(not(unix))]
    fn handle(self, _: &mut BrokerCtx, _: &Peer) -> Result<usize, Fault> {
        Ok(0)
    }
}

#[cfg(unix)]
fn home_of(uid: u32) -> Option<PathBuf> {
    // SAFETY: getpwuid returns static storage or null; copied out at once.
    unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        Some(PathBuf::from(
            std::ffi::CStr::from_ptr((*pw).pw_dir)
                .to_string_lossy()
                .into_owned(),
        ))
    }
}

#[cfg(unix)]
fn repair(path: &std::path::Path, uid: u32, gid: u32) -> usize {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    let mut count = 0;
    if meta.uid() == 0
        && let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes())
        // SAFETY: valid path; lchown never follows a symlink.
        && unsafe { libc::lchown(c.as_ptr(), uid, gid) } == 0
    {
        count += 1;
    }
    if meta.is_dir()
        && let Ok(entries) = std::fs::read_dir(path)
    {
        for entry in entries.flatten() {
            count += repair(&entry.path(), uid, gid);
        }
    }
    count
}
