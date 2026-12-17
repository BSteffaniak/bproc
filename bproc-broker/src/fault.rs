use serde::{Deserialize, Serialize};

/// Why an operation failed, in terms a caller can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FaultCode {
    /// The operation needs a broker and none is connected.
    NeedsElevation,
    /// Refused on purpose (protected process, out-of-range value).
    Denied,
    /// The target does not exist (any more).
    NotFound,
    /// The PID now belongs to a different process.
    PidReused,
    /// Not supported or not possible on this host.
    Unavailable,
    /// The request was malformed or unknown.
    BadRequest,
    /// The broker went away.
    Disconnected,
    /// Anything else.
    Failed,
}

/// A failure that crosses the process boundary intact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct Fault {
    pub code: FaultCode,
    pub message: String,
}

impl Fault {
    pub fn new(code: FaultCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn failed(message: impl std::fmt::Display) -> Self {
        Self::new(FaultCode::Failed, message.to_string())
    }

    pub fn denied(message: impl Into<String>) -> Self {
        Self::new(FaultCode::Denied, message)
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(FaultCode::BadRequest, message)
    }

    pub fn needs_elevation(what: &str) -> Self {
        Self::new(
            FaultCode::NeedsElevation,
            format!("{what} needs administrator rights"),
        )
    }

    pub fn disconnected() -> Self {
        Self::new(FaultCode::Disconnected, "the privileged helper stopped")
    }

    /// An `anyhow`-style error chain, kept as text.
    pub fn from_error(error: &(dyn std::error::Error + 'static)) -> Self {
        let mut message = error.to_string();
        let mut source = error.source();
        while let Some(cause) = source {
            message.push_str(": ");
            message.push_str(&cause.to_string());
            source = cause.source();
        }
        Self::failed(message)
    }
}
