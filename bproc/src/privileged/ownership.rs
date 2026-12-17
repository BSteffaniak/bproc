//! Files that earlier `sudo bproc` runs (before privilege separation) left
//! owned by root: the assistant's session store and config, bproc's config.
//! Found here, as the user; handed back by the broker
//! ([`super::ops::system::RepairOwnership`]).

use std::path::PathBuf;

/// Where root-owned leftovers can be.
pub fn candidates() -> Vec<PathBuf> {
    let home = crate::config::invoking_home_dir();
    let xdg = |var: &str, fallback: &str| {
        std::env::var_os(var)
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(fallback)))
    };
    let mut roots = Vec::new();
    if let Some(state) = xdg("XDG_STATE_HOME", ".local/state") {
        roots.push(state.join("bcode"));
    }
    if let Some(config) = xdg("XDG_CONFIG_HOME", ".config") {
        roots.push(config.join("bcode"));
    }
    if let Some(dir) = crate::config::config_dir_path() {
        roots.push(dir);
    }
    roots.retain(|p| p.exists());
    roots
}

/// How many entries under `roots` belong to root (stops counting at 10 000).
pub fn root_owned(roots: &[PathBuf]) -> usize {
    #[cfg(unix)]
    {
        fn walk(path: &std::path::Path, count: &mut usize) {
            use std::os::unix::fs::MetadataExt;
            if *count >= 10_000 {
                return;
            }
            let Ok(meta) = std::fs::symlink_metadata(path) else {
                return;
            };
            if meta.uid() == 0 {
                *count += 1;
            }
            if meta.is_dir()
                && let Ok(entries) = std::fs::read_dir(path)
            {
                for entry in entries.flatten() {
                    walk(&entry.path(), count);
                }
            }
        }
        // As root everything would match; only meaningful for a user.
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return 0;
        }
        let mut count = 0;
        for root in roots {
            walk(root, &mut count);
        }
        count
    }
    #[cfg(not(unix))]
    {
        let _ = roots;
        0
    }
}
