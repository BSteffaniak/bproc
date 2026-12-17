use crate::client::{ControlTx, Items, Subscription};
use crate::registry::{Registry, Shared, channel_pair, decode, encode};
use crate::{Fault, Handler, Peer, StreamHandler};
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Runs registered operations in this process, with this process's rights.
/// Same registry, same handlers as a broker; requests still go through
/// serialization so local and brokered behaviour cannot drift apart.
pub struct Local<C> {
    registry: Arc<Registry<C>>,
    ctx: Shared<C>,
    peer: Peer,
}

impl<C> Clone for Local<C> {
    fn clone(&self) -> Self {
        Self {
            registry: Arc::clone(&self.registry),
            ctx: Arc::clone(&self.ctx),
            peer: self.peer.clone(),
        }
    }
}

impl<C: Send + 'static> Local<C> {
    pub fn new(registry: Arc<Registry<C>>, ctx: Shared<C>) -> Self {
        Self {
            registry,
            ctx,
            peer: Peer {
                pid: Some(std::process::id()),
                ..Peer::default()
            },
        }
    }

    pub fn context(&self) -> &Shared<C> {
        &self.ctx
    }

    /// Run `request` here (blocking).
    pub fn call<R: Handler<C>>(&self, request: R) -> Result<R::Output, Fault> {
        let args = encode(&request)?;
        decode(self.registry.call(R::NAME, args, &self.ctx, &self.peer)?)
    }

    /// Start a feed here.
    pub fn open<S: StreamHandler<C>>(&self, stream: S) -> Result<Subscription<S>, Fault> {
        let (sink, items, controls_tx, controls_rx) = channel_pair();
        let wanted = Arc::clone(&sink.open);
        let args = encode(&stream)?;
        self.registry
            .open(S::NAME, args, &self.ctx, &self.peer, sink, controls_rx)?;
        Ok(Subscription {
            items: Items::Local(items),
            control: ControlTx::Local(controls_tx),
            on_drop: Some(Box::new(move || wanted.store(false, Ordering::Relaxed))),
            _stream: PhantomData,
        })
    }
}
