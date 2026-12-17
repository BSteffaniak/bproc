use crate::registry::decode;
use crate::wire::{self, Frame, PREAMBLE, WireError};
use crate::{Fault, PROTOCOL_VERSION, Request, Stream};
use serde_json::Value;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("{0}")]
    Wire(#[from] WireError),
    #[error("the privileged helper speaks protocol {theirs}, this bproc {ours}")]
    Protocol { theirs: u32, ours: u32 },
    #[error("the privileged helper is a different bproc build ({theirs}; this is {ours})")]
    Build { theirs: String, ours: String },
    #[error("the privileged helper did not introduce itself")]
    NoHello,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, Fault>>>>>;
type Streams = Arc<Mutex<HashMap<u64, mpsc::UnboundedSender<Result<Value, Fault>>>>>;

/// A connection to a broker. Cheap to clone; usable from async code and,
/// through the `blocking_*` methods, from plain threads.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    out: mpsc::UnboundedSender<Frame>,
    pending: Pending,
    streams: Streams,
    next_id: AtomicU64,
    closed: Arc<AtomicBool>,
}

impl Client {
    /// Introduce ourselves over `reader`/`writer` and start the connection.
    /// Must be called inside a Tokio runtime; the connection's tasks run there.
    pub async fn connect<R, W>(
        mut reader: R,
        mut writer: W,
        build: &str,
    ) -> Result<Self, ClientError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        writer.write_all(PREAMBLE).await.map_err(WireError::from)?;
        wire::write_frame(
            &mut writer,
            &Frame::Hello {
                protocol: PROTOCOL_VERSION,
                build: build.to_string(),
            },
        )
        .await?;
        match wire::read_frame(&mut reader).await? {
            Frame::Hello { protocol, .. } if protocol != PROTOCOL_VERSION => {
                return Err(ClientError::Protocol {
                    theirs: protocol,
                    ours: PROTOCOL_VERSION,
                });
            }
            Frame::Hello { build: theirs, .. } if theirs != build => {
                return Err(ClientError::Build {
                    theirs,
                    ours: build.to_string(),
                });
            }
            Frame::Hello { .. } => {}
            _ => return Err(ClientError::NoHello),
        }

        let (out, mut outgoing) = mpsc::unbounded_channel::<Frame>();
        let pending: Pending = Arc::default();
        let streams: Streams = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));

        tokio::spawn(async move {
            while let Some(frame) = outgoing.recv().await {
                if let Err(error) = wire::write_frame(&mut writer, &frame).await {
                    log::warn!("broker connection write failed: {error}");
                    break;
                }
            }
        });
        tokio::spawn({
            let pending = Arc::clone(&pending);
            let streams = Arc::clone(&streams);
            let closed = Arc::clone(&closed);
            async move {
                loop {
                    match wire::read_frame(&mut reader).await {
                        Ok(Frame::Reply { id, result }) => {
                            if let Some(waiter) = lock(&pending).remove(&id) {
                                let _ = waiter.send(result);
                            }
                        }
                        Ok(Frame::Item { id, item }) => {
                            if let Some(tx) = lock(&streams).get(&id) {
                                let _ = tx.send(Ok(item));
                            }
                        }
                        Ok(Frame::Closed { id, fault }) => {
                            if let Some(tx) = lock(&streams).remove(&id)
                                && let Some(fault) = fault
                            {
                                let _ = tx.send(Err(fault));
                            }
                        }
                        Ok(other) => log::warn!("unexpected frame from broker: {other:?}"),
                        Err(WireError::Closed) => break,
                        Err(error) => {
                            log::warn!("broker connection read failed: {error}");
                            break;
                        }
                    }
                }
                closed.store(true, Ordering::SeqCst);
                for (_, waiter) in lock(&pending).drain() {
                    let _ = waiter.send(Err(Fault::disconnected()));
                }
                for (_, tx) in lock(&streams).drain() {
                    let _ = tx.send(Err(Fault::disconnected()));
                }
            }
        });

        Ok(Self {
            inner: Arc::new(Inner {
                out,
                pending,
                streams,
                next_id: AtomicU64::new(1),
                closed,
            }),
        })
    }

    /// Whether the broker is gone.
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst) || self.inner.out.is_closed()
    }

    fn send_call(
        &self,
        name: &'static str,
        args: Value,
    ) -> Result<oneshot::Receiver<Result<Value, Fault>>, Fault> {
        if self.is_closed() {
            return Err(Fault::disconnected());
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock(&self.inner.pending).insert(id, tx);
        if self
            .inner
            .out
            .send(Frame::Call {
                id,
                name: name.to_string(),
                args,
            })
            .is_err()
        {
            lock(&self.inner.pending).remove(&id);
            return Err(Fault::disconnected());
        }
        Ok(rx)
    }

    pub async fn call<R: Request>(&self, request: R) -> Result<R::Output, Fault> {
        let args = serde_json::to_value(&request).map_err(Fault::failed)?;
        let rx = self.send_call(R::NAME, args)?;
        let value = rx.await.map_err(|_| Fault::disconnected())??;
        decode(value)
    }

    /// [`Client::call`] from a plain thread. Never call it on a runtime
    /// thread.
    pub fn blocking_call<R: Request>(&self, request: R) -> Result<R::Output, Fault> {
        let args = serde_json::to_value(&request).map_err(Fault::failed)?;
        let rx = self.send_call(R::NAME, args)?;
        let value = rx.blocking_recv().map_err(|_| Fault::disconnected())??;
        decode(value)
    }

    /// Start a feed. Items arrive on the returned subscription; dropping it
    /// stops the feed.
    pub fn open<S: Stream>(&self, stream: S) -> Result<Subscription<S>, Fault> {
        if self.is_closed() {
            return Err(Fault::disconnected());
        }
        let args = serde_json::to_value(&stream).map_err(Fault::failed)?;
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        lock(&self.inner.streams).insert(id, tx);
        self.inner
            .out
            .send(Frame::Open {
                id,
                name: S::NAME.to_string(),
                args,
            })
            .map_err(|_| Fault::disconnected())?;
        let out = self.inner.out.clone();
        let streams = Arc::clone(&self.inner.streams);
        Ok(Subscription {
            items: Items::Remote(rx),
            control: ControlTx::Remote {
                out: out.clone(),
                id,
            },
            on_drop: Some(Box::new(move || {
                lock(&streams).remove(&id);
                let _ = out.send(Frame::Cancel { id });
            })),
            _stream: PhantomData,
        })
    }
}

pub(crate) enum Items {
    Local(mpsc::Receiver<Value>),
    Remote(mpsc::UnboundedReceiver<Result<Value, Fault>>),
}

pub(crate) enum ControlTx {
    Local(std::sync::mpsc::Sender<Value>),
    Remote {
        out: mpsc::UnboundedSender<Frame>,
        id: u64,
    },
}

/// A running feed.
pub struct Subscription<S: Stream> {
    pub(crate) items: Items,
    pub(crate) control: ControlTx,
    pub(crate) on_drop: Option<Box<dyn FnOnce() + Send>>,
    pub(crate) _stream: PhantomData<fn() -> S>,
}

impl<S: Stream> Subscription<S> {
    /// The next item; `None` when the feed ended normally.
    pub async fn next(&mut self) -> Option<Result<S::Item, Fault>> {
        let value = match &mut self.items {
            Items::Local(rx) => rx.recv().await.map(Ok),
            Items::Remote(rx) => rx.recv().await,
        }?;
        Some(value.and_then(decode))
    }

    /// [`Subscription::next`] from a plain thread.
    pub fn blocking_next(&mut self) -> Option<Result<S::Item, Fault>> {
        let value = match &mut self.items {
            Items::Local(rx) => rx.blocking_recv().map(Ok),
            Items::Remote(rx) => rx.blocking_recv(),
        }?;
        Some(value.and_then(decode))
    }

    /// Send a control message to the feed.
    pub fn control(&self, message: &S::Control) -> Result<(), Fault> {
        let value = serde_json::to_value(message).map_err(Fault::failed)?;
        match &self.control {
            ControlTx::Local(tx) => tx.send(value).map_err(|_| Fault::disconnected()),
            ControlTx::Remote { out, id } => out
                .send(Frame::Control {
                    id: *id,
                    message: value,
                })
                .map_err(|_| Fault::disconnected()),
        }
    }
}

impl<S: Stream> Drop for Subscription<S> {
    fn drop(&mut self) {
        if let Some(on_drop) = self.on_drop.take() {
            on_drop();
        }
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
