//! Privilege separation. bproc's UI and the assistant it hosts always run as
//! the user; work that needs root/administrator rights runs in a broker
//! process and is reached through [`privileges()`].
//!
//! Three ways to end up with a broker:
//! - `sudo bproc`: [`split`] forks before anything else starts. The child
//!   keeps root and serves; the parent drops to the invoking user.
//! - Plain `bproc`, later: [`elevate`] starts `bproc __broker` through sudo,
//!   pkexec, the macOS administrator dialog or UAC, on the user's request.
//! - A real root login (no invoking user) or an elevated Windows console:
//!   there is nobody to drop to, so operations run in-process ([`Level::Root`]).
//!
//! Every privileged capability is an operation in [`ops`]: one type plus one
//! handler, registered in [`registry`]. Callers do not care where it runs.

pub mod broker;
pub mod elevate;
pub mod network;
pub mod ops;
pub mod ownership;
#[cfg(unix)]
pub mod split;

use crate::backends::throttle::ThrottleManager;
use crate::procs::platform::Sampler;
use bproc_broker::{
    Client, Fault, FaultCode, Handler, Local, Privilege, Registry, StreamHandler, Subscription,
};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

/// What one broker (or the in-process executor) holds.
#[derive(Default)]
pub struct BrokerCtx {
    pub throttle: Option<ThrottleManager>,
    /// Backend preferences used when the throttle manager is created.
    pub throttle_preferences: (Option<String>, Option<String>),
    pub sampler: Option<Box<dyn Sampler>>,
    /// Command channel of the running network monitor feed.
    pub monitor: Option<tokio::sync::mpsc::UnboundedSender<crate::monitor::MonitorCommand>>,
}

impl BrokerCtx {
    /// The throttle manager, created on first use with the preferred backends.
    pub fn throttle(&mut self) -> &mut ThrottleManager {
        let (upload, download) = self.throttle_preferences.clone();
        self.throttle.get_or_insert_with(|| {
            ThrottleManager::new(
                crate::backends::throttle::select_upload_backend(upload.as_deref()),
                crate::backends::throttle::select_download_backend(download.as_deref()),
            )
        })
    }

    /// Undo everything this context changed on the system.
    pub fn shutdown(&mut self) {
        if let Some(mut manager) = self.throttle.take()
            && let Err(error) = manager.cleanup()
        {
            log::error!("Failed to remove bandwidth limits: {error:#}");
        }
        if let Some(monitor) = self.monitor.take() {
            let _ = monitor.send(crate::monitor::MonitorCommand::Shutdown);
        }
    }
}

/// Every operation the broker serves.
pub fn registry() -> Arc<Registry<BrokerCtx>> {
    use ops::{monitor, process, system, throttle};
    Arc::new(
        Registry::new()
            .request::<throttle::Configure>()
            .request::<throttle::Apply>()
            .request::<throttle::Remove>()
            .request::<throttle::List>()
            .request::<throttle::Info>()
            .request::<throttle::Defaults>()
            .request::<throttle::SetDefault>()
            .request::<throttle::RestoreDefaults>()
            .request::<throttle::Supports>()
            .request::<throttle::Compatible>()
            .request::<throttle::Cleanup>()
            .request::<throttle::Unavailable>()
            .request::<process::Act>()
            .request::<process::Detail>()
            .request::<process::Sample>()
            .request::<monitor::SwitchSocketMapper>()
            .stream::<monitor::NetworkFeed>()
            .request::<system::Hello>()
            .request::<system::RepairOwnership>(),
    )
}

/// Identifies this exact binary. A broker started from a different build
/// (the binary was rebuilt while bproc ran) is refused.
pub fn build_id() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let stamp = std::env::current_exe()
        .and_then(std::fs::metadata)
        .map(|m| {
            let modified = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            format!("{}-{modified}", m.len())
        })
        .unwrap_or_default();
    format!("{version}+{stamp}")
}

/// How privileged bproc currently is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// The user's rights only; privileged work needs elevation first.
    Unprivileged,
    /// A broker is connected.
    Elevated,
    /// bproc itself runs as root/administrator (no user to drop to).
    Root,
}

impl Level {
    pub fn is_privileged(self) -> bool {
        self != Level::Unprivileged
    }
}

struct Broker {
    client: Client,
    /// How it was started, for the UI ("sudo", "administrator dialog").
    via: String,
    /// Whatever must live as long as the broker (its launcher process).
    _keepalive: Option<Box<dyn std::any::Any + Send + Sync>>,
}

pub struct Privileges {
    local: Local<BrokerCtx>,
    /// Bumped on every attach/detach, so per-broker setup can be redone.
    generation: std::sync::atomic::AtomicU64,
    broker: RwLock<Option<Broker>>,
    root: bool,
    level: tokio::sync::watch::Sender<Level>,
}

static PRIVILEGES: OnceLock<Privileges> = OnceLock::new();

/// The process-wide privilege state.
pub fn privileges() -> &'static Privileges {
    PRIVILEGES.get_or_init(|| {
        let root = running_as_admin();
        Privileges {
            local: Local::new(registry(), Arc::new(Mutex::new(BrokerCtx::default()))),
            generation: std::sync::atomic::AtomicU64::new(0),
            broker: RwLock::new(None),
            root,
            level: tokio::sync::watch::channel(if root {
                Level::Root
            } else {
                Level::Unprivileged
            })
            .0,
        }
    })
}

/// Whether this process itself has root/administrator rights.
pub fn running_as_admin() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(windows)]
    {
        elevate::windows::is_elevated()
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

impl Privileges {
    pub fn level(&self) -> Level {
        *self.level.borrow()
    }

    /// Changes whenever a broker attaches or detaches.
    pub fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How the connected broker was started, if one is.
    pub fn via(&self) -> Option<String> {
        self.read().as_ref().map(|b| b.via.clone())
    }

    /// Changes of [`Privileges::level`].
    pub fn watch(&self) -> tokio::sync::watch::Receiver<Level> {
        self.level.subscribe()
    }

    /// Route work to `client` from now on.
    pub fn attach(
        &self,
        client: Client,
        via: impl Into<String>,
        keepalive: Option<Box<dyn std::any::Any + Send + Sync>>,
    ) {
        *self.write() = Some(Broker {
            client,
            via: via.into(),
            _keepalive: keepalive,
        });
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.level.send_replace(Level::Elevated);
    }

    /// Stop using the broker. It notices the closed connection, removes the
    /// limits it applied and exits.
    pub fn detach(&self) {
        if self.write().take().is_some() {
            self.generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.level.send_replace(if self.root {
                Level::Root
            } else {
                Level::Unprivileged
            });
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Option<Broker>> {
        self.broker
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Option<Broker>> {
        self.broker
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The connected broker, dropping it if it died.
    fn client(&self) -> Option<Client> {
        let client = self.read().as_ref().map(|b| b.client.clone())?;
        if client.is_closed() {
            log::warn!("The privileged helper stopped");
            self.detach();
            return None;
        }
        Some(client)
    }

    /// Run `request` where it belongs (blocking; call from a plain or
    /// blocking thread).
    pub fn call<R: Handler<BrokerCtx>>(&self, request: R) -> Result<R::Output, Fault> {
        if let Some(client) = self.client() {
            return match client.blocking_call(request) {
                Err(fault) if fault.code == FaultCode::Disconnected => {
                    self.detach();
                    Err(fault)
                }
                other => other,
            };
        }
        if R::PRIVILEGE == Privilege::Required && !self.root {
            return Err(Fault::needs_elevation(R::NAME));
        }
        self.local.call(request)
    }

    /// [`Privileges::call`] from async code.
    pub async fn call_async<R: Handler<BrokerCtx>>(
        &'static self,
        request: R,
    ) -> Result<R::Output, Fault> {
        if let Some(client) = self.client() {
            return client.call(request).await;
        }
        tokio::task::spawn_blocking(move || self.call(request))
            .await
            .unwrap_or_else(|error| Err(Fault::failed(error)))
    }

    /// Start a feed where it belongs.
    pub fn open<S: StreamHandler<BrokerCtx>>(&self, stream: S) -> Result<Subscription<S>, Fault> {
        if let Some(client) = self.client() {
            return client.open(stream);
        }
        if S::PRIVILEGE == Privilege::Required && !self.root {
            return Err(Fault::needs_elevation(S::NAME));
        }
        self.local.open(stream)
    }
}

/// The runtime every broker connection lives on.
///
/// A [`Client`]'s reader and writer tasks run on the runtime it connects on,
/// and so does the I/O of the stream it talks over. They must keep running
/// for as long as the connection is used, from any thread. The runtime that
/// happens to be current where elevation starts (the TUI's current-thread
/// runtime) only runs while its own thread polls it: when that thread waits
/// on something that needs the broker (quitting joins the throttle service,
/// whose last act is a broker call), every reply stops and both wait forever.
/// This runtime has its own worker and lives as long as the process.
fn connection_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("bproc-broker-io")
            .enable_all()
            .build()
            .expect("start the broker connection runtime")
    })
}

/// Start a broker connection (launch, connect, introduce) on
/// [`connection_runtime`], whatever runtime the caller runs on.
pub(crate) async fn on_connection_runtime<T: Send + 'static>(
    connect: impl Future<Output = Result<T, String>> + Send + 'static,
) -> Result<T, String> {
    connection_runtime()
        .spawn(connect)
        .await
        .unwrap_or_else(|error| {
            Err(format!(
                "connecting to the privileged helper failed: {error}"
            ))
        })
}

/// Whether `error` (anyhow chain) says elevation is needed.
pub fn needs_elevation(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| matches!(cause.downcast_ref::<Fault>(), Some(f) if f.code == FaultCode::NeedsElevation))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procs::actions::{ActionRequest, Signal};

    /// bproc's real broker (registry, handlers, cleanup) over an in-memory
    /// pipe, as the current user.
    async fn broker() -> Client {
        let (ui, helper) = tokio::io::duplex(1 << 20);
        let (read, write) = tokio::io::split(helper);
        tokio::spawn(broker::serve(
            bproc_broker::Peer {
                pid: Some(std::process::id()),
                ..Default::default()
            },
            read,
            write,
        ));
        let (read, write) = tokio::io::split(ui);
        Client::connect(read, write, &build_id()).await.unwrap()
    }

    /// Elevating on demand starts the connection from the TUI's
    /// current-thread runtime; quitting then blocks that runtime's only
    /// thread until the throttle service's last broker call returns. The
    /// connection must keep working without that thread.
    #[cfg(unix)]
    #[test]
    fn a_connection_started_on_a_runtime_that_then_blocks_still_answers() {
        // The broker, in its own process in real use: its own runtime here.
        let helper = tokio::runtime::Runtime::new().unwrap();
        let (ui_end, helper_end) = std::os::unix::net::UnixStream::pair().unwrap();
        helper_end.set_nonblocking(true).unwrap();
        helper.spawn(async move {
            let (read, write) = tokio::net::UnixStream::from_std(helper_end)
                .unwrap()
                .into_split();
            let peer = bproc_broker::Peer {
                pid: Some(std::process::id()),
                ..Default::default()
            };
            broker::serve(peer, read, write).await
        });

        let ui = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        ui.block_on(async move {
            let client = on_connection_runtime(async move {
                ui_end.set_nonblocking(true).map_err(|e| e.to_string())?;
                let stream = tokio::net::UnixStream::from_std(ui_end).map_err(|e| e.to_string())?;
                let (read, write) = stream.into_split();
                Client::connect(read, write, &build_id())
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
            .unwrap();

            // Block this runtime's thread on a call made from another
            // thread, as the shutdown join does. The deadline only turns a
            // hang into a failure.
            let (done, answered) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = done.send(client.blocking_call(ops::system::Hello));
            });
            let reply = answered
                .recv_timeout(std::time::Duration::from_secs(60))
                .expect("the broker call hung while the runtime that connected was blocked");
            assert_eq!(reply.unwrap().pid, std::process::id());
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_broker_serves_samples_details_and_actions() {
        let client = broker().await;
        let hello = client.call(ops::system::Hello).await.unwrap();
        assert_eq!(hello.pid, std::process::id());

        let sample = client.call(ops::process::Sample).await.unwrap();
        assert!(
            sample
                .processes
                .iter()
                .any(|p| p.record.key.pid == std::process::id() as i32)
        );

        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let start = crate::procs::actions::current_start_time(pid).unwrap();
        let key = crate::procs::ProcessKey::new(pid, start);
        let detail = client
            .call(ops::process::Detail {
                key,
                previous: None,
            })
            .await
            .unwrap();
        assert_eq!(detail.key, key);

        let report = client
            .call(ops::process::Act {
                request: ActionRequest::Signal {
                    targets: vec![key],
                    signal: Signal::Kill,
                },
                names: vec![(key, "sleep".into())],
            })
            .await
            .unwrap();
        assert_eq!(report.succeeded(), 1, "{}", report.summary());
        assert!(child.wait().is_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_broker_never_signals_its_ui_or_itself() {
        let client = broker().await;
        let me = std::process::id() as i32;
        let key = crate::procs::ProcessKey::new(
            me,
            crate::procs::actions::current_start_time(me).unwrap(),
        );
        let report = client
            .call(ops::process::Act {
                request: ActionRequest::Signal {
                    targets: vec![key],
                    signal: Signal::Stop,
                },
                names: vec![],
            })
            .await
            .unwrap();
        assert_eq!(report.succeeded(), 0);
        assert!(
            report.summary().contains("protected"),
            "{}",
            report.summary()
        );
    }

    #[test]
    fn privileged_work_asks_for_elevation_instead_of_failing() {
        if running_as_admin() {
            return;
        }
        let fault = privileges()
            .call(ops::throttle::Apply {
                pid: 1,
                name: "x".into(),
                limit: crate::process::ThrottleLimit {
                    download_limit: Some(1),
                    upload_limit: None,
                    traffic_type: crate::process::TrafficType::All,
                },
            })
            .unwrap_err();
        assert_eq!(fault.code, FaultCode::NeedsElevation);
        assert!(needs_elevation(&anyhow::Error::new(fault)));
        // Work that only reaches further with privileges still runs.
        assert!(privileges().call(ops::system::Hello).is_ok());
    }
}
