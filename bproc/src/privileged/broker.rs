//! The broker process: serves one UI over one connection, then undoes what
//! it changed (limits, capture) and exits. It never opens an endpoint of its
//! own: it is handed a socketpair (fork), its stdin/stdout (sudo, pkexec), or
//! connects back to the UI that started it (macOS dialog, Windows UAC) and
//! proves it with a one-time token.

use super::{BrokerCtx, build_id, registry};
use anyhow::{Context, Result, bail};
use bproc_broker::Peer;
use std::sync::{Arc, Mutex};

/// `bproc __broker …` (hidden): how the broker reaches its UI.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct BrokerArgs {
    /// Talk over stdin/stdout (started through sudo or pkexec).
    #[arg(long)]
    pub stdio: bool,
    /// Connect to the UI's Unix socket at this path (macOS dialog).
    #[arg(long)]
    pub connect: Option<std::path::PathBuf>,
    /// Connect to the UI's named pipe (Windows UAC).
    #[arg(long)]
    pub pipe: Option<String>,
    /// Proves to the UI that this broker is the one it started.
    #[arg(long)]
    pub token: Option<String>,
    #[arg(long)]
    pub peer_pid: Option<u32>,
    #[arg(long)]
    pub peer_uid: Option<u32>,
    #[arg(long)]
    pub peer_gid: Option<u32>,
}

/// Entry point of `bproc __broker`.
pub fn main(args: BrokerArgs) -> Result<()> {
    // A helper without rights is pointless (but harmless: it can do no more
    // than whoever started it). Tests opt in to exercise the real process.
    if !super::running_as_admin() && std::env::var_os("BPROC_BROKER_UNPRIVILEGED").is_none() {
        bail!("bproc's privileged helper must be started with administrator rights");
    }
    let peer = Peer {
        pid: args.peer_pid,
        uid: args.peer_uid,
        gid: args.peer_gid,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the broker runtime")?;
    runtime.block_on(async move {
        if args.stdio {
            #[cfg(unix)]
            detach_from_terminal();
            serve(peer, tokio::io::stdin(), tokio::io::stdout()).await
        } else if let Some(path) = args.connect {
            #[cfg(unix)]
            {
                use tokio::io::AsyncWriteExt;
                detach_from_terminal();
                let stream = tokio::net::UnixStream::connect(&path)
                    .await
                    .with_context(|| format!("connecting to {}", path.display()))?;
                let (read, mut write) = stream.into_split();
                write
                    .write_all(format!("{}\n", args.token.unwrap_or_default()).as_bytes())
                    .await?;
                serve(peer, read, write).await
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                bail!("--connect is only supported on Unix")
            }
        } else if let Some(name) = args.pipe {
            #[cfg(windows)]
            {
                use tokio::io::AsyncWriteExt;
                let pipe = tokio::net::windows::named_pipe::ClientOptions::new()
                    .open(&name)
                    .with_context(|| format!("connecting to {name}"))?;
                let (read, mut write) = tokio::io::split(pipe);
                write
                    .write_all(format!("{}\n", args.token.unwrap_or_default()).as_bytes())
                    .await?;
                serve(peer, read, write).await
            }
            #[cfg(not(windows))]
            {
                let _ = name;
                bail!("--pipe is only supported on Windows")
            }
        } else {
            bail!("no connection given (--stdio, --connect or --pipe)")
        }
    })
}

/// Serve the UI until it disconnects, then clean up.
pub async fn serve<R, W>(peer: Peer, reader: R, writer: W) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let ctx = Arc::new(Mutex::new(BrokerCtx::default()));
    let build = build_id();
    let result = tokio::select! {
        served = bproc_broker::serve(registry(), Arc::clone(&ctx), peer, &build, reader, writer) => {
            served.map_err(anyhow::Error::from)
        }
        () = terminated() => Ok(()),
    };
    // Limits and capture end with the UI that asked for them.
    let cleanup = Arc::clone(&ctx);
    let _ = tokio::task::spawn_blocking(move || {
        cleanup.lock().unwrap_or_else(|p| p.into_inner()).shutdown();
    })
    .await;
    result
}

/// Resolves when the broker is asked to stop (SIGTERM / Ctrl+Break).
async fn terminated() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                term.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Keep terminal signals (Ctrl+C, hangup, job control) away from the broker:
/// it ends when its UI disconnects, after cleaning up, never midway.
#[cfg(unix)]
pub fn detach_from_terminal() {
    // SAFETY: plain signal-disposition and session calls.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
        libc::signal(libc::SIGTSTP, libc::SIG_IGN);
        libc::signal(libc::SIGTTIN, libc::SIG_IGN);
        libc::signal(libc::SIGTTOU, libc::SIG_IGN);
        libc::setsid();
    }
}
