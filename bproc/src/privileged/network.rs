//! The UI's network-monitor source. It speaks the monitor's own channel
//! protocol (commands in, updates out), so the rest of bproc is unchanged,
//! and runs the monitor as a feed wherever it sees the most: in the broker
//! when there is one, in this process otherwise. When privileges change the
//! feed is reopened in the new place.

use super::ops::monitor::{NetworkFeed, SwitchSocketMapper};
use super::{Level, privileges};
use crate::monitor::{MonitorCommand, MonitorUpdate};
use std::time::Duration;
use tokio::sync::mpsc;

/// Start the source on its own thread. It stops on
/// [`MonitorCommand::Shutdown`] or when either channel closes.
pub fn spawn(
    socket_mapper: Option<String>,
    commands: mpsc::UnboundedReceiver<MonitorCommand>,
    updates: mpsc::Sender<MonitorUpdate>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("bproc-network".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    log::error!("network source: {error}");
                    return;
                }
            };
            runtime.block_on(run(socket_mapper, commands, updates));
        })
        .expect("spawn network source thread")
}

async fn run(
    mut socket_mapper: Option<String>,
    mut commands: mpsc::UnboundedReceiver<MonitorCommand>,
    updates: mpsc::Sender<MonitorUpdate>,
) {
    let mut level = privileges().watch();
    loop {
        level.mark_unchanged();
        let feed = NetworkFeed {
            socket_mapper: socket_mapper.clone(),
        };
        let opened = tokio::task::spawn_blocking(move || privileges().open(feed))
            .await
            .unwrap_or_else(|error| Err(bproc_broker::Fault::failed(error)));
        let mut subscription = match opened {
            Ok(subscription) => Some(subscription),
            Err(fault) => {
                log::warn!("Network monitoring unavailable: {fault}");
                None
            }
        };
        log::info!(
            "Network monitoring running {}",
            if privileges().level() == Level::Elevated {
                "in the privileged helper"
            } else {
                "in bproc"
            }
        );

        // Serve this feed until privileges change, it ends, or we stop.
        loop {
            tokio::select! {
                item = async {
                    match subscription.as_mut() {
                        Some(s) => s.next().await,
                        None => std::future::pending().await,
                    }
                } => match item {
                    Some(Ok(update)) => {
                        if updates.send(update).await.is_err() {
                            return;
                        }
                    }
                    Some(Err(fault)) => {
                        log::warn!("Network feed ended: {fault}");
                        subscription = None;
                    }
                    None => subscription = None,
                },
                command = commands.recv() => match command {
                    None | Some(MonitorCommand::Shutdown) => return,
                    Some(MonitorCommand::SwitchSocketMapper { backend_name, response_tx }) => {
                        let result = privileges()
                            .call_async(SwitchSocketMapper { name: backend_name.clone() })
                            .await
                            .map_err(anyhow::Error::new);
                        if result.is_ok() {
                            socket_mapper = Some(backend_name);
                        }
                        let _ = response_tx.send(result);
                    }
                },
                changed = level.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    break;
                }
                // A feed that failed to start is retried now and then.
                () = tokio::time::sleep(Duration::from_secs(10)), if subscription.is_none() => break,
            }
        }
        drop(subscription);
    }
}
