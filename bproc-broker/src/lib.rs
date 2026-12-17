//! The protocol between bproc's unprivileged UI and its privileged broker.
//!
//! bproc's UI (and the assistant it hosts) always runs as the user. Work that
//! needs root/administrator rights is described as typed messages and runs in
//! a small broker process:
//!
//! - A [`Request`] is one call with one answer (apply a limit, signal a
//!   process). Its server side is a [`Handler`].
//! - A [`Stream`] is a long-lived feed of items with a control channel back
//!   (packet-capture updates). Its server side is a [`StreamHandler`].
//!
//! Adding a privileged capability means writing one type and one handler and
//! registering it ([`Registry::request`], [`Registry::stream`]). Callers use
//! the same types whether the work runs in this process ([`Local`]) or in the
//! broker ([`Client`]), so every operation is testable in-process.
//!
//! The wire format is length-prefixed JSON frames ([`wire`]) over any duplex
//! byte stream: a socketpair, a child's pipes, or a named pipe. The transport
//! is the caller's choice; nothing here opens an endpoint.

mod client;
mod fault;
mod local;
mod registry;
mod server;
pub mod wire;

pub use client::{Client, ClientError, Subscription};
pub use fault::{Fault, FaultCode};
pub use local::Local;
pub use registry::{Controls, Registry, Shared, Sink};
pub use server::serve;

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Bumped whenever frames or the meaning of an existing message change.
pub const PROTOCOL_VERSION: u32 = 1;

/// How much privilege an operation needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Privilege {
    /// Meaningless without elevation (throttling): refused locally with
    /// [`FaultCode::NeedsElevation`] when no broker is connected.
    Required,
    /// Runs anywhere, and sees or reaches more with elevation (another
    /// user's process details, signals to their processes).
    Preferred,
}

/// Who is asking. The broker trusts its one peer (it authenticated to start
/// it) but still uses this to protect the peer itself from its own requests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Peer {
    /// Process ID of the UI talking to the broker.
    pub pid: Option<u32>,
    /// The (unprivileged) user the UI runs as.
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

/// One call with one answer.
pub trait Request: Serialize + DeserializeOwned + Send + 'static {
    /// Unique, stable name on the wire.
    const NAME: &'static str;
    const PRIVILEGE: Privilege;
    type Output: Serialize + DeserializeOwned + Send + 'static;
}

/// Server side of a [`Request`]. Runs on a blocking thread with exclusive
/// access to the context, so handlers are plain synchronous code.
pub trait Handler<C>: Request {
    fn handle(self, ctx: &mut C, peer: &Peer) -> Result<Self::Output, Fault>;
}

/// A long-lived feed; the value itself carries the opening arguments.
pub trait Stream: Serialize + DeserializeOwned + Send + 'static {
    const NAME: &'static str;
    const PRIVILEGE: Privilege;
    type Item: Serialize + DeserializeOwned + Send + 'static;
    /// Messages the subscriber can send to a running feed.
    type Control: Serialize + DeserializeOwned + Send + 'static;
}

/// Server side of a [`Stream`]. `start` returns once the feed is running
/// (typically on its own thread); the feed ends when [`Sink::send`] reports
/// that the subscriber is gone or [`Controls`] disconnects.
pub trait StreamHandler<C>: Stream {
    fn start(
        self,
        ctx: &Shared<C>,
        peer: &Peer,
        sink: Sink<Self::Item>,
        controls: Controls<Self::Control>,
    ) -> Result<(), Fault>;
}
