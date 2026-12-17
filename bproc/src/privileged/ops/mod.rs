//! Privileged operations. Each is a request (or stream) type and its
//! handler; add one here and register it in [`super::registry`].

pub mod monitor;
pub mod process;
pub mod system;
pub mod throttle;

use bproc_broker::Fault;

/// An `anyhow` error as a fault, keeping the whole cause chain.
pub(crate) fn fault(error: anyhow::Error) -> Fault {
    if let Some(fault) = error.downcast_ref::<Fault>() {
        return fault.clone();
    }
    Fault::failed(format!("{error:#}"))
}
