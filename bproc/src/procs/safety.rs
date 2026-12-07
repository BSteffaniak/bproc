//! Guardrails for signals bproc sends on its own initiative (watch rules,
//! and later the assistant) rather than from a direct user keystroke: which
//! processes are protected, and how many signals one rule may send.

use std::collections::{HashMap, HashSet};

use crate::procs::store::ProcessStore;
use crate::procs::watch::{Firing, WatchAction};

/// Most signals one watch rule may send per evaluation; further firings of
/// that rule are downgraded to notifications.
pub const MAX_WATCH_SIGNALS_PER_RULE: usize = 5;

/// PIDs a watch rule must never signal: PID 0/1, bproc itself and its
/// ancestors (the shell and terminal it runs in).
pub fn protected_pids(store: &ProcessStore) -> HashSet<i32> {
    let own = std::process::id() as i32;
    let mut pids: HashSet<i32> = [0, 1, own].into_iter().collect();
    #[cfg(unix)]
    pids.insert(unsafe { libc::getppid() });
    if let Some(row) = store.by_pid(own) {
        pids.extend(store.ancestors(&row.key()).iter().map(|k| k.pid));
    }
    pids
}

/// Guardrails for watch-rule signals, shared by the explorer and `bproc
/// watch`: a Signal firing becomes a notification when it targets a protected
/// process or exceeds the per-rule budget for this evaluation.
pub fn guard_firings(firings: Vec<Firing>, store: &ProcessStore) -> Vec<Firing> {
    if !firings
        .iter()
        .any(|f| matches!(f.action, WatchAction::Signal(_)))
    {
        return firings;
    }
    let protected = protected_pids(store);
    let mut sent: HashMap<u64, usize> = Default::default();
    firings
        .into_iter()
        .map(|mut firing| {
            if let WatchAction::Signal(signal) = firing.action {
                let reason = if protected.contains(&firing.key.pid) {
                    Some("protected process")
                } else {
                    let count = sent.entry(firing.rule_id).or_default();
                    *count += 1;
                    (*count > MAX_WATCH_SIGNALS_PER_RULE).then_some("rule signal limit reached")
                };
                if let Some(reason) = reason {
                    firing.action = WatchAction::Notify;
                    firing.message =
                        format!("{} ({} skipped: {reason})", firing.message, signal.name());
                }
            }
            firing
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procs::ProcessKey;
    use crate::procs::actions::Signal;

    fn firing(rule_id: u64, pid: i32) -> Firing {
        Firing {
            rule_id,
            key: ProcessKey::new(pid, 1),
            name: "p".into(),
            message: "hot".into(),
            action: WatchAction::Signal(Signal::Kill),
        }
    }

    #[test]
    fn watch_signals_skip_bproc_its_ancestors_and_init() {
        let store = ProcessStore::new();
        let own = std::process::id() as i32;
        let guarded = guard_firings(vec![firing(1, own), firing(1, 1), firing(1, 0)], &store);
        assert!(
            guarded
                .iter()
                .all(|f| f.action == WatchAction::Notify && f.message.contains("skipped"))
        );
        #[cfg(unix)]
        {
            let parent = unsafe { libc::getppid() };
            let guarded = guard_firings(vec![firing(1, parent)], &store);
            assert_eq!(guarded[0].action, WatchAction::Notify);
        }
    }

    #[test]
    fn watch_signals_are_capped_per_rule() {
        let store = ProcessStore::new();
        let firings: Vec<_> = (0..20).map(|i| firing(7, 100_000 + i)).collect();
        let guarded = guard_firings(firings, &store);
        let signals = guarded
            .iter()
            .filter(|f| matches!(f.action, WatchAction::Signal(_)))
            .count();
        assert_eq!(signals, MAX_WATCH_SIGNALS_PER_RULE);
    }
}
