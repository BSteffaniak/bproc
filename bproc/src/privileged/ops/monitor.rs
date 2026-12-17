//! Packet capture and socket attribution as a feed. Capture and seeing other
//! users' sockets need privileges, so with a broker the monitor runs there.

use crate::monitor::{MonitorCommand, MonitorUpdate, NetworkMonitor};
use crate::privileged::BrokerCtx;
use bproc_broker::{
    Controls, Fault, FaultCode, Handler, Peer, Privilege, Request, Shared, Sink, Stream,
    StreamHandler,
};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// Per-process and per-interface traffic, about once a second.
#[derive(Serialize, Deserialize)]
pub struct NetworkFeed {
    pub socket_mapper: Option<String>,
}
impl Stream for NetworkFeed {
    const NAME: &'static str = "network.feed";
    const PRIVILEGE: Privilege = Privilege::Preferred;
    type Item = MonitorUpdate;
    type Control = ();
}
impl StreamHandler<BrokerCtx> for NetworkFeed {
    fn start(
        self,
        ctx: &Shared<BrokerCtx>,
        _: &Peer,
        sink: Sink<MonitorUpdate>,
        controls: Controls<()>,
    ) -> Result<(), Fault> {
        let monitor = NetworkMonitor::with_socket_mapper(self.socket_mapper.as_deref())
            .map_err(|error| Fault::new(FaultCode::Unavailable, format!("{error:#}")))?;
        let (commands, command_rx) = tokio::sync::mpsc::unbounded_channel();
        let (updates, mut update_rx) = tokio::sync::mpsc::channel(32);
        {
            let mut ctx = ctx.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(previous) = ctx.monitor.replace(commands.clone()) {
                let _ = previous.send(MonitorCommand::Shutdown);
            }
        }
        std::thread::Builder::new()
            .name("bproc-monitor".into())
            .spawn(move || monitor.run_monitoring_loop(command_rx, updates))
            .map_err(Fault::failed)?;
        std::thread::Builder::new()
            .name("bproc-monitor-feed".into())
            .spawn(move || {
                while let Some(update) = update_rx.blocking_recv() {
                    if !sink.send(&update) || controls.try_next().is_err() {
                        break;
                    }
                }
                let _ = commands.send(MonitorCommand::Shutdown);
            })
            .map_err(Fault::failed)?;
        Ok(())
    }
}

/// Swap the running monitor's socket mapper, keeping its counters.
#[derive(Serialize, Deserialize)]
pub struct SwitchSocketMapper {
    pub name: String,
}
impl Request for SwitchSocketMapper {
    const NAME: &'static str = "network.switch_socket_mapper";
    const PRIVILEGE: Privilege = Privilege::Preferred;
    type Output = ();
}
impl Handler<BrokerCtx> for SwitchSocketMapper {
    fn handle(self, ctx: &mut BrokerCtx, _: &Peer) -> Result<(), Fault> {
        let monitor = ctx.monitor.as_ref().ok_or_else(|| {
            Fault::new(FaultCode::Unavailable, "network monitoring is not running")
        })?;
        let (response_tx, mut response_rx) = tokio::sync::oneshot::channel();
        monitor
            .send(MonitorCommand::SwitchSocketMapper {
                backend_name: self.name,
                response_tx,
            })
            .map_err(|_| Fault::new(FaultCode::Unavailable, "network monitoring stopped"))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match response_rx.try_recv() {
                Ok(result) => return result.map_err(super::fault),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    return Err(Fault::failed("network monitor dropped the switch"));
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                    if Instant::now() >= deadline {
                        return Err(Fault::failed("socket mapper switch timed out"));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
}
