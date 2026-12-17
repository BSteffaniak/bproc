//! Starting a broker from a running, unprivileged bproc.
//!
//! The UI never leaves the terminal for this: sudo gets the password from
//! bproc's own dialog (or uses cached credentials), and the graphical
//! methods (macOS administrator dialog, pkexec, UAC) prompt in their own
//! windows.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
pub mod windows;

use super::privileges;
use bproc_broker::Client;

/// How to ask for administrator rights.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// `sudo`, with a password typed into bproc when one is needed.
    Sudo,
    /// The system's own prompt: macOS administrator dialog (Touch ID where
    /// set up) or polkit's `pkexec` on Linux.
    #[cfg_attr(windows, allow(dead_code))]
    Dialog,
    /// Windows User Account Control.
    Uac,
}

impl Method {
    pub fn label(self) -> &'static str {
        match self {
            Method::Sudo => "sudo",
            Method::Dialog => {
                if cfg!(target_os = "macos") {
                    "system dialog"
                } else {
                    "pkexec"
                }
            }
            Method::Uac => "UAC",
        }
    }
}

/// What this host offers right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// Usable methods, best first.
    pub methods: Vec<Method>,
    /// sudo will not ask for a password (cached credentials or NOPASSWD).
    pub sudo_ready: bool,
}

impl Probe {
    /// Whether `method` needs a password typed into bproc.
    pub fn needs_password(&self, method: Method) -> bool {
        method == Method::Sudo && !self.sudo_ready
    }
}

/// Find out which methods work, without prompting.
pub async fn probe() -> Probe {
    #[cfg(unix)]
    {
        unix::probe().await
    }
    #[cfg(windows)]
    {
        Probe {
            methods: vec![Method::Uac],
            sudo_ready: false,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        Probe {
            methods: Vec::new(),
            sudo_ready: false,
        }
    }
}

/// A started broker, connected.
pub struct Elevated {
    pub client: Client,
    pub keepalive: Option<Box<dyn std::any::Any + Send + Sync>>,
}

/// Start a broker with `method` and route privileged work to it. `reason`
/// is shown by graphical prompts. Errors are phrased for the user.
pub async fn elevate(method: Method, password: Option<String>, reason: &str) -> Result<(), String> {
    if privileges().level().is_privileged() {
        return Ok(());
    }
    let reason = reason.to_string();
    let elevated =
        super::on_connection_runtime(async move { start(method, password, &reason).await }).await?;
    privileges().attach(elevated.client, method.label(), elevated.keepalive);
    Ok(())
}

async fn start(method: Method, password: Option<String>, reason: &str) -> Result<Elevated, String> {
    #[cfg(unix)]
    {
        match method {
            Method::Sudo => unix::via_sudo(password).await,
            Method::Dialog => unix::via_dialog(reason).await,
            Method::Uac => Err("UAC is only available on Windows".into()),
        }
    }
    #[cfg(windows)]
    {
        let _ = password;
        match method {
            Method::Uac => windows::via_uac(reason).await,
            _ => Err(format!("{} is not available on Windows", method.label())),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (method, password, reason);
        Err("elevation is not supported on this platform".into())
    }
}

/// The arguments that start a broker for this UI.
pub(crate) fn broker_args(connection: &[&str]) -> Vec<String> {
    let mut args = vec!["__broker".to_string()];
    args.extend(connection.iter().map(|s| (*s).to_string()));
    args.push("--peer-pid".into());
    args.push(std::process::id().to_string());
    #[cfg(unix)]
    {
        // SAFETY: getuid/getgid have no preconditions.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        args.extend([
            "--peer-uid".into(),
            uid.to_string(),
            "--peer-gid".into(),
            gid.to_string(),
        ]);
    }
    args
}

/// A one-time secret proving a connecting broker is the one we started.
pub(crate) fn token() -> Result<String, String> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(|e| format!("no randomness available: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// How long the user gets to answer a prompt.
pub(crate) const PROMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
