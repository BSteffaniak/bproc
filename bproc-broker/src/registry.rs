use crate::{Fault, Handler, Peer, StreamHandler};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Context shared by every handler of one broker (or one [`crate::Local`]).
pub type Shared<C> = Arc<Mutex<C>>;

type CallFn<C> = Box<dyn Fn(Value, &mut C, &Peer) -> Result<Value, Fault> + Send + Sync>;
type OpenFn<C> = Box<
    dyn Fn(Value, &Shared<C>, &Peer, RawSink, std::sync::mpsc::Receiver<Value>) -> Result<(), Fault>
        + Send
        + Sync,
>;

/// The operations a broker serves.
pub struct Registry<C> {
    calls: HashMap<&'static str, CallFn<C>>,
    opens: HashMap<&'static str, OpenFn<C>>,
}

impl<C: Send + 'static> Default for Registry<C> {
    fn default() -> Self {
        Self {
            calls: HashMap::new(),
            opens: HashMap::new(),
        }
    }
}

impl<C: Send + 'static> Registry<C> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Serve requests of type `R`.
    ///
    /// # Panics
    /// If another request already uses `R::NAME` (a programming error).
    #[must_use]
    pub fn request<R: Handler<C>>(mut self) -> Self {
        let previous = self.calls.insert(
            R::NAME,
            Box::new(|args, ctx, peer| {
                let request: R = decode(args)?;
                encode(&request.handle(ctx, peer)?)
            }),
        );
        assert!(previous.is_none(), "duplicate request {}", R::NAME);
        self
    }

    /// Serve feeds of type `S`.
    ///
    /// # Panics
    /// If another feed already uses `S::NAME`.
    #[must_use]
    pub fn stream<S: StreamHandler<C>>(mut self) -> Self {
        let previous = self.opens.insert(
            S::NAME,
            Box::new(|args, ctx, peer, sink, controls| {
                let stream: S = decode(args)?;
                stream.start(
                    ctx,
                    peer,
                    Sink {
                        raw: sink,
                        _item: PhantomData,
                    },
                    Controls {
                        raw: controls,
                        _message: PhantomData,
                    },
                )
            }),
        );
        assert!(previous.is_none(), "duplicate stream {}", S::NAME);
        self
    }

    pub(crate) fn call(
        &self,
        name: &str,
        args: Value,
        ctx: &Shared<C>,
        peer: &Peer,
    ) -> Result<Value, Fault> {
        let call = self
            .calls
            .get(name)
            .ok_or_else(|| Fault::bad_request(format!("unknown request {name}")))?;
        let mut guard = ctx.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        call(args, &mut guard, peer)
    }

    pub(crate) fn open(
        &self,
        name: &str,
        args: Value,
        ctx: &Shared<C>,
        peer: &Peer,
        sink: RawSink,
        controls: std::sync::mpsc::Receiver<Value>,
    ) -> Result<(), Fault> {
        let open = self
            .opens
            .get(name)
            .ok_or_else(|| Fault::bad_request(format!("unknown stream {name}")))?;
        open(args, ctx, peer, sink, controls)
    }
}

pub(crate) fn decode<T: DeserializeOwned>(value: Value) -> Result<T, Fault> {
    serde_json::from_value(value).map_err(|error| Fault::bad_request(error.to_string()))
}

pub(crate) fn encode<T: Serialize>(value: &T) -> Result<Value, Fault> {
    serde_json::to_value(value).map_err(Fault::failed)
}

/// Untyped item channel to one subscriber.
#[derive(Clone)]
pub(crate) struct RawSink {
    pub tx: tokio::sync::mpsc::Sender<Value>,
    pub open: Arc<AtomicBool>,
}

/// Where a running feed sends its items.
pub struct Sink<T> {
    raw: RawSink,
    _item: PhantomData<fn(T)>,
}

impl<T> Clone for Sink<T> {
    fn clone(&self) -> Self {
        Self {
            raw: self.raw.clone(),
            _item: PhantomData,
        }
    }
}

impl<T: Serialize> Sink<T> {
    /// Deliver one item, waiting while the subscriber is behind. Returns
    /// `false` once the subscriber is gone: the feed should stop. Call from a
    /// plain thread, not from async code.
    pub fn send(&self, item: &T) -> bool {
        if !self.is_open() {
            return false;
        }
        let Ok(value) = serde_json::to_value(item) else {
            log::error!("feed item does not serialize");
            return true;
        };
        self.raw.tx.blocking_send(value).is_ok()
    }

    pub fn is_open(&self) -> bool {
        self.raw.open.load(Ordering::Relaxed) && !self.raw.tx.is_closed()
    }
}

/// Messages from the subscriber to a running feed.
pub struct Controls<T> {
    raw: std::sync::mpsc::Receiver<Value>,
    _message: PhantomData<fn() -> T>,
}

impl<T: DeserializeOwned> Controls<T> {
    /// The next message if one is waiting. `Err(())` once the subscriber is
    /// gone.
    #[allow(clippy::result_unit_err)]
    pub fn try_next(&self) -> Result<Option<T>, ()> {
        loop {
            match self.raw.try_recv() {
                Ok(value) => match serde_json::from_value(value) {
                    Ok(message) => return Ok(Some(message)),
                    Err(error) => log::warn!("ignoring malformed feed control: {error}"),
                },
                Err(std::sync::mpsc::TryRecvError::Empty) => return Ok(None),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return Err(()),
            }
        }
    }
}

/// A sink/controls pair wired to plain channels (local feeds and tests).
pub(crate) fn channel_pair() -> (
    RawSink,
    tokio::sync::mpsc::Receiver<Value>,
    std::sync::mpsc::Sender<Value>,
    std::sync::mpsc::Receiver<Value>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let (ctl_tx, ctl_rx) = std::sync::mpsc::channel();
    (
        RawSink {
            tx,
            open: Arc::new(AtomicBool::new(true)),
        },
        rx,
        ctl_tx,
        ctl_rx,
    )
}
