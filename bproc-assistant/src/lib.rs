//! bproc's assistant, built on bcode. See `docs/assistant.md`.
//!
//! Phase 0 skeleton: links bcode's session bridge (and, with the
//! `embedded-bcode` feature, the bcode embedded in bproc) so the dependency
//! graph is proven before the tools and UI land.

/// bproc's application id in bcode: the origin of its sessions and the
/// namespace of its tools (`bproc.<tool>`) and agent profile.
pub const APP_ID: &str = "bproc";

/// Whether this bproc was built with the embedded bcode.
#[must_use]
pub const fn embedded_available() -> bool {
    cfg!(feature = "embedded-bcode")
}

/// The bridge protocol versions this build speaks.
#[must_use]
pub fn bridge_versions() -> bcode_session_bridge::models::VersionRange {
    bcode_session_bridge::models::VersionRange::supported()
}

/// Whether the embedded bcode's daemon is running in this process.
#[must_use]
pub fn embedded_running() -> bool {
    #[cfg(feature = "embedded-bcode")]
    {
        bcode_session_bridge_embedded::running()
    }
    #[cfg(not(feature = "embedded-bcode"))]
    {
        false
    }
}

/// The runtime options bproc attaches with (used once attaching lands).
#[must_use]
pub fn runtime_options() -> bcode_session_bridge_runtime::RuntimeOptions {
    let mut options = bcode_session_bridge_runtime::RuntimeOptions::new(APP_ID);
    #[cfg(feature = "embedded-bcode")]
    {
        options.embedded = Some(bcode_session_bridge_embedded::embedded());
    }
    options
}

/// bcode's statically bundled plugins (keeps the SDK linked for the spike).
#[must_use]
pub fn bundled_plugin_count() -> usize {
    let _ = std::any::type_name::<bcode::Bcode>();
    bcode_bundled_plugins::static_bundled_plugins().len()
}
