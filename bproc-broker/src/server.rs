use crate::registry::{Registry, Shared, channel_pair};
use crate::wire::{self, Frame, WireError};
use crate::{Fault, PROTOCOL_VERSION, Peer};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

/// Serve one client until it disconnects. Feeds it opened are stopped on the
/// way out; anything else the context holds (limits) is the caller's to
/// clean up afterwards.
pub async fn serve<C, R, W>(
    registry: Arc<Registry<C>>,
    ctx: Shared<C>,
    peer: Peer,
    build: &str,
    mut reader: R,
    mut writer: W,
) -> Result<(), WireError>
where
    C: Send + 'static,
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    wire::skip_to_preamble(&mut reader).await?;
    match wire::read_frame(&mut reader).await? {
        Frame::Hello { .. } => {}
        other => {
            return Err(WireError::Io(std::io::Error::other(format!(
                "expected hello, got {other:?}"
            ))));
        }
    }
    // Answer with ours even on a mismatch: the client explains it.
    wire::write_frame(
        &mut writer,
        &Frame::Hello {
            protocol: PROTOCOL_VERSION,
            build: build.to_string(),
        },
    )
    .await?;

    let (out, mut outgoing) = mpsc::unbounded_channel::<Frame>();
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = outgoing.recv().await {
            if wire::write_frame(&mut writer, &frame).await.is_err() {
                break;
            }
        }
    });

    // Per feed: its control channel and "still wanted" flag.
    let mut feeds: HashMap<
        u64,
        (
            std::sync::mpsc::Sender<serde_json::Value>,
            Arc<std::sync::atomic::AtomicBool>,
        ),
    > = HashMap::new();
    let peer = Arc::new(peer);

    let result = loop {
        let frame = match wire::read_frame(&mut reader).await {
            Ok(frame) => frame,
            Err(WireError::Closed) => break Ok(()),
            Err(error) => break Err(error),
        };
        match frame {
            Frame::Call { id, name, args } => {
                let registry = Arc::clone(&registry);
                let ctx = Arc::clone(&ctx);
                let peer = Arc::clone(&peer);
                let out = out.clone();
                tokio::task::spawn_blocking(move || {
                    let result = registry.call(&name, args, &ctx, &peer);
                    let _ = out.send(Frame::Reply { id, result });
                });
            }
            Frame::Open { id, name, args } => {
                let (sink, mut items, controls_tx, controls_rx) = channel_pair();
                let wanted = Arc::clone(&sink.open);
                let started = {
                    let registry = Arc::clone(&registry);
                    let ctx = Arc::clone(&ctx);
                    let peer = Arc::clone(&peer);
                    tokio::task::spawn_blocking(move || {
                        registry.open(&name, args, &ctx, &peer, sink, controls_rx)
                    })
                    .await
                    .unwrap_or_else(|error| Err(Fault::failed(error)))
                };
                match started {
                    Ok(()) => {
                        feeds.insert(id, (controls_tx, wanted));
                        let out = out.clone();
                        tokio::spawn(async move {
                            while let Some(item) = items.recv().await {
                                if out.send(Frame::Item { id, item }).is_err() {
                                    return;
                                }
                            }
                            let _ = out.send(Frame::Closed { id, fault: None });
                        });
                    }
                    Err(fault) => {
                        let _ = out.send(Frame::Closed {
                            id,
                            fault: Some(fault),
                        });
                    }
                }
            }
            Frame::Control { id, message } => {
                if let Some((controls, _)) = feeds.get(&id) {
                    let _ = controls.send(message);
                }
            }
            Frame::Cancel { id } => {
                if let Some((_, wanted)) = feeds.remove(&id) {
                    wanted.store(false, Ordering::Relaxed);
                }
            }
            other => log::warn!("unexpected frame from client: {other:?}"),
        }
    };

    for (_, (_, wanted)) in feeds.drain() {
        wanted.store(false, Ordering::Relaxed);
    }
    drop(out);
    let _ = writer_task.await;
    result
}
