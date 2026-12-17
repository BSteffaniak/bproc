//! Limits bproc remembers: the ones on live processes and the ones waiting
//! for their process to (re)appear. Waiting limits come from the saved config
//! (the process is not running yet, bproc lacks privileges, ...) and from
//! throttled processes that exited, so a relaunched app is limited again.
//! Removing a limit forgets it for good.

use crate::config::SavedThrottle;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Default)]
pub(super) struct Remembered {
    /// Limits on live processes, with the identity of that process.
    pub applied: HashMap<i32, SavedThrottle>,
    /// Limits waiting for a matching process, with the PID they were saved
    /// under (lets a restart re-target the very same process).
    pub pending: Vec<(i32, SavedThrottle)>,
    /// Processes (PID, start time) a waiting limit failed on; not retried.
    pub failed: HashSet<(i32, u64)>,
    /// The first reconcile (startup restore) has reported to the user.
    pub reported: bool,
}

/// Whether two entries describe the same program (not the same process).
fn same_target(a: &SavedThrottle, b: &SavedThrottle) -> bool {
    a.process_name == b.process_name && a.exe == b.exe && a.cmdline == b.cmdline
}

impl Remembered {
    /// Saved limits, all waiting until the first reconcile places them.
    pub fn from_saved(saved: &HashMap<i32, SavedThrottle>, restore: bool) -> Self {
        let mut pending: Vec<_> = if restore {
            saved.iter().map(|(pid, t)| (*pid, t.clone())).collect()
        } else {
            Vec::new()
        };
        pending.sort_by_key(|(pid, _)| *pid);
        Self {
            pending,
            ..Self::default()
        }
    }

    /// A limit is now on `pid`; it replaces any waiting limit for the same
    /// program.
    pub fn applied(&mut self, pid: i32, throttle: SavedThrottle) {
        self.pending.retain(|(_, p)| !same_target(p, &throttle));
        self.applied.insert(pid, throttle);
    }

    /// The user removed `pid`'s limit: forget it, including copies waiting
    /// for the same program.
    pub fn forget(&mut self, pid: i32) {
        if let Some(removed) = self.applied.remove(&pid) {
            self.pending.retain(|(_, p)| !same_target(p, &removed));
        }
    }

    /// `pid` exited. Its limit waits for the program to start again, unless
    /// there is no executable path to recognise it by.
    pub fn exited(&mut self, pid: i32) -> Option<&SavedThrottle> {
        let throttle = self.applied.remove(&pid)?;
        throttle.exe.as_ref()?;
        self.pending.retain(|(_, p)| !same_target(p, &throttle));
        self.pending.push((pid, throttle));
        self.pending.last().map(|(_, t)| t)
    }

    /// Everything to save: live limits under their PID, waiting ones under
    /// the PID they were saved with (or a placeholder that matches no live
    /// process when that PID is taken).
    pub fn to_config(&self) -> HashMap<i32, SavedThrottle> {
        let mut out: HashMap<i32, SavedThrottle> = self.applied.clone();
        let mut placeholder = -1;
        for (pid, throttle) in &self.pending {
            let mut key = *pid;
            while out.contains_key(&key) {
                key = placeholder;
                placeholder -= 1;
            }
            out.insert(key, throttle.clone());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(name: &str, limit: u64) -> SavedThrottle {
        SavedThrottle {
            process_name: name.into(),
            exe: Some(format!("/bin/{name}")),
            upload_limit: Some(limit),
            ..Default::default()
        }
    }

    #[test]
    fn exited_limits_wait_and_are_saved() {
        let mut r = Remembered::default();
        r.applied(10, saved("curl", 1));
        assert!(r.exited(10).is_some());
        assert!(r.applied.is_empty());
        assert_eq!(r.pending, vec![(10, saved("curl", 1))]);
        assert_eq!(r.to_config(), HashMap::from([(10, saved("curl", 1))]));
    }

    #[test]
    fn without_an_executable_an_exited_limit_is_dropped() {
        let mut r = Remembered::default();
        let mut entry = saved("curl", 1);
        entry.exe = None;
        r.applied(10, entry);
        assert!(r.exited(10).is_none());
        assert!(r.pending.is_empty());
    }

    #[test]
    fn applying_replaces_and_removing_forgets_waiting_copies() {
        let mut r = Remembered::from_saved(&HashMap::from([(3, saved("curl", 1))]), true);
        r.applied(20, saved("curl", 5));
        assert!(r.pending.is_empty());
        r.exited(20);
        r.applied(21, saved("curl", 7));
        assert!(
            r.pending.is_empty(),
            "re-applied limit replaces the waiting one"
        );
        r.forget(21);
        assert!(r.to_config().is_empty());
    }

    #[test]
    fn no_restore_starts_empty() {
        let r = Remembered::from_saved(&HashMap::from([(3, saved("curl", 1))]), false);
        assert!(r.pending.is_empty());
    }

    #[test]
    fn colliding_pids_get_placeholders() {
        let mut r = Remembered::default();
        r.applied(10, saved("a", 1));
        r.pending.push((10, saved("b", 2)));
        let config = r.to_config();
        assert_eq!(config.len(), 2);
        assert_eq!(config[&10], saved("a", 1));
        assert_eq!(config[&-1], saved("b", 2));
    }
}
