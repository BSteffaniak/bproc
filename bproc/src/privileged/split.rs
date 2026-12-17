//! `sudo bproc`: split into a root broker and an unprivileged UI before any
//! thread exists.

use super::broker;
use anyhow::{Context, Result, bail};
use bproc_broker::Peer;
use std::ffi::CString;
use std::os::unix::net::UnixStream;

/// The invoking user that `sudo` recorded.
#[derive(Debug, Clone)]
pub struct Invoker {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: std::path::PathBuf,
}

/// `SUDO_USER`/`SUDO_UID`/`SUDO_GID` when running as root under sudo.
pub fn invoker() -> Option<Invoker> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        return None;
    }
    let name = std::env::var("SUDO_USER").ok().filter(|u| u != "root")?;
    let uid: u32 = std::env::var("SUDO_UID").ok()?.parse().ok()?;
    let gid: u32 = std::env::var("SUDO_GID").ok()?.parse().ok()?;
    if uid == 0 {
        return None;
    }
    let c_name = CString::new(name.clone()).ok()?;
    // SAFETY: getpwnam returns static storage or null; copied out at once.
    let home = unsafe {
        let pw = libc::getpwnam(c_name.as_ptr());
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr((*pw).pw_dir)
            .to_string_lossy()
            .into_owned()
    };
    Some(Invoker {
        name,
        uid,
        gid,
        home: home.into(),
    })
}

/// The UI's end of a forked broker.
pub struct Split {
    pub stream: UnixStream,
    pub broker_pid: i32,
}

/// Fork the broker and drop this process to `invoker`.
///
/// Must run before any other thread starts (no async runtime, no logging
/// threads): only then is `fork` safe and does dropping privileges cover the
/// whole process.
pub fn split(invoker: &Invoker) -> Result<Split> {
    let (ui, child_end) = UnixStream::pair().context("creating the broker socket")?;
    let ui_pid = std::process::id();
    // SAFETY: single-threaded at this point (documented precondition).
    match unsafe { libc::fork() } {
        -1 => Err(std::io::Error::last_os_error()).context("starting the privileged helper"),
        0 => {
            drop(ui);
            run_child(child_end, ui_pid, invoker)
        }
        broker_pid => {
            drop(child_end);
            drop_privileges(invoker)?;
            Ok(Split {
                stream: ui,
                broker_pid,
            })
        }
    }
}

fn run_child(stream: UnixStream, ui_pid: u32, invoker: &Invoker) -> ! {
    broker::detach_from_terminal();
    silence_stdio();
    let peer = Peer {
        pid: Some(ui_pid),
        uid: Some(invoker.uid),
        gid: Some(invoker.gid),
    };
    let code = match serve_forked(stream, peer) {
        Ok(()) => 0,
        Err(_) => 1,
    };
    // Skip the parent's atexit handlers and buffered output.
    // SAFETY: terminating the forked child.
    unsafe { libc::_exit(code) }
}

fn serve_forked(stream: UnixStream, peer: Peer) -> Result<()> {
    stream.set_nonblocking(true)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let stream = tokio::net::UnixStream::from_std(stream)?;
        let (read, write) = stream.into_split();
        broker::serve(peer, read, write).await
    })
}

/// The broker shares the terminal; it must never draw on it.
fn silence_stdio() {
    let Ok(null) = CString::new("/dev/null") else {
        return;
    };
    // SAFETY: opening /dev/null and duplicating it over fds 0-2.
    unsafe {
        let fd = libc::open(null.as_ptr(), libc::O_RDWR);
        if fd >= 0 {
            libc::dup2(fd, 0);
            libc::dup2(fd, 1);
            libc::dup2(fd, 2);
            if fd > 2 {
                libc::close(fd);
            }
        }
    }
}

/// Become `invoker` for good: groups, gid, then uid, then the environment
/// that names the user.
pub fn drop_privileges(invoker: &Invoker) -> Result<()> {
    let name = CString::new(invoker.name.clone())?;
    // SAFETY: plain credential calls, in the order that keeps them possible.
    unsafe {
        #[cfg(target_os = "macos")]
        let groups = libc::initgroups(name.as_ptr(), invoker.gid as libc::c_int);
        #[cfg(not(target_os = "macos"))]
        let groups = libc::initgroups(name.as_ptr(), invoker.gid as libc::gid_t);
        if groups != 0 {
            return Err(std::io::Error::last_os_error()).context("initgroups");
        }
        if libc::setgid(invoker.gid) != 0 {
            return Err(std::io::Error::last_os_error()).context("setgid");
        }
        if libc::setuid(invoker.uid) != 0 {
            return Err(std::io::Error::last_os_error()).context("setuid");
        }
        // Must be irreversible.
        if libc::setuid(0) == 0 || libc::geteuid() == 0 {
            bail!("could not drop root privileges");
        }
    }
    // SAFETY: still single-threaded (see `split`).
    unsafe {
        std::env::set_var("HOME", &invoker.home);
        std::env::set_var("USER", &invoker.name);
        std::env::set_var("LOGNAME", &invoker.name);
        for name in [
            "SUDO_USER",
            "SUDO_UID",
            "SUDO_GID",
            "SUDO_COMMAND",
            "SUDO_HOME",
            "SUDO_PS1",
        ] {
            std::env::remove_var(name);
        }
    }
    Ok(())
}

/// Reap the forked broker once it exits (it does after the UI disconnects).
pub fn reap(broker_pid: i32) {
    std::thread::spawn(move || {
        let mut status = 0;
        // SAFETY: waiting on our own child.
        unsafe { libc::waitpid(broker_pid, &mut status, 0) };
    });
}
