//! Bandwidth limits. The broker owns the [`ThrottleManager`]; the UI's
//! throttle service talks to it through [`Throttles`], which mirrors the
//! manager's API.

use super::fault;
use crate::backends::ActiveThrottle;
use crate::backends::throttle::BackendInfo;
use crate::privileged::{BrokerCtx, privileges};
use crate::process::{ThrottleLimit, TrafficType};
use bproc_broker::{Fault, Handler, Peer, Privilege, Request};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

type BackendDefaults = (Option<String>, Option<String>);

macro_rules! request {
    ($ty:ident, $name:literal, $privilege:ident, $output:ty) => {
        impl Request for $ty {
            const NAME: &'static str = $name;
            const PRIVILEGE: Privilege = Privilege::$privilege;
            type Output = $output;
        }
    };
}

/// Backend preferences for the manager (sent again whenever a broker
/// attaches, so it uses the user's choices).
#[derive(Serialize, Deserialize)]
pub struct Configure {
    pub upload: Option<String>,
    pub download: Option<String>,
}
request!(Configure, "throttle.configure", Preferred, ());
impl Handler<BrokerCtx> for Configure {
    fn handle(self, ctx: &mut BrokerCtx, _: &Peer) -> Result<(), Fault> {
        ctx.throttle_preferences = (self.upload, self.download);
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub struct Apply {
    pub pid: i32,
    pub name: String,
    pub limit: ThrottleLimit,
}
request!(Apply, "throttle.apply", Required, ());
impl Handler<BrokerCtx> for Apply {
    fn handle(self, ctx: &mut BrokerCtx, peer: &Peer) -> Result<(), Fault> {
        if peer.pid.is_some_and(|p| p as i32 == self.pid) {
            // Harmless, but almost certainly a mistake.
            log::info!("Throttling bproc's own UI (PID {})", self.pid);
        }
        ctx.throttle()
            .throttle_process(self.pid, self.name, &self.limit)
            .map_err(fault)
    }
}

#[derive(Serialize, Deserialize)]
pub struct Remove {
    pub pid: i32,
}
request!(Remove, "throttle.remove", Required, ());
impl Handler<BrokerCtx> for Remove {
    fn handle(self, ctx: &mut BrokerCtx, _: &Peer) -> Result<(), Fault> {
        ctx.throttle().remove_throttle(self.pid).map_err(fault)
    }
}

#[derive(Serialize, Deserialize)]
pub struct List;
request!(List, "throttle.list", Preferred, HashMap<i32, ActiveThrottle>);
impl Handler<BrokerCtx> for List {
    fn handle(self, ctx: &mut BrokerCtx, _: &Peer) -> Result<Self::Output, Fault> {
        Ok(ctx
            .throttle
            .as_ref()
            .map(|m| m.get_all_throttles())
            .unwrap_or_default())
    }
}

#[derive(Serialize, Deserialize)]
pub struct Info {
    pub preferred_upload: Option<String>,
    pub preferred_download: Option<String>,
}
request!(Info, "throttle.info", Preferred, BackendInfo);
impl Handler<BrokerCtx> for Info {
    fn handle(self, ctx: &mut BrokerCtx, _: &Peer) -> Result<BackendInfo, Fault> {
        Ok(ctx
            .throttle()
            .get_backend_info(self.preferred_upload, self.preferred_download))
    }
}

#[derive(Serialize, Deserialize)]
pub struct Defaults;
request!(Defaults, "throttle.defaults", Preferred, BackendDefaults);
impl Handler<BrokerCtx> for Defaults {
    fn handle(self, ctx: &mut BrokerCtx, _: &Peer) -> Result<BackendDefaults, Fault> {
        Ok(ctx.throttle().get_default_backends())
    }
}

#[derive(Serialize, Deserialize)]
pub struct SetDefault {
    pub upload: bool,
    pub name: String,
}
request!(SetDefault, "throttle.set_default", Preferred, ());
impl Handler<BrokerCtx> for SetDefault {
    fn handle(self, ctx: &mut BrokerCtx, _: &Peer) -> Result<(), Fault> {
        let manager = ctx.throttle();
        if self.upload {
            manager.set_default_upload_backend(&self.name)
        } else {
            manager.set_default_download_backend(&self.name)
        }
        .map_err(fault)
    }
}

#[derive(Serialize, Deserialize)]
pub struct RestoreDefaults {
    pub defaults: BackendDefaults,
}
request!(RestoreDefaults, "throttle.restore_defaults", Preferred, ());
impl Handler<BrokerCtx> for RestoreDefaults {
    fn handle(self, ctx: &mut BrokerCtx, _: &Peer) -> Result<(), Fault> {
        ctx.throttle().restore_default_backends(self.defaults);
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub struct Supports {
    pub upload: bool,
    pub traffic: TrafficType,
}
request!(Supports, "throttle.supports", Preferred, bool);
impl Handler<BrokerCtx> for Supports {
    fn handle(self, ctx: &mut BrokerCtx, _: &Peer) -> Result<bool, Fault> {
        let manager = ctx.throttle();
        Ok(if self.upload {
            manager.current_upload_backend_supports(self.traffic)
        } else {
            manager.current_download_backend_supports(self.traffic)
        })
    }
}

#[derive(Serialize, Deserialize)]
pub struct Compatible {
    pub upload: bool,
    pub traffic: TrafficType,
}
request!(Compatible, "throttle.compatible", Preferred, Vec<String>);
impl Handler<BrokerCtx> for Compatible {
    fn handle(self, ctx: &mut BrokerCtx, _: &Peer) -> Result<Vec<String>, Fault> {
        let manager = ctx.throttle();
        Ok(if self.upload {
            manager.find_compatible_upload_backends(self.traffic)
        } else {
            manager.find_compatible_download_backends(self.traffic)
        })
    }
}

/// Remove every limit (bproc is exiting or dropping privileges).
#[derive(Serialize, Deserialize)]
pub struct Cleanup;
request!(Cleanup, "throttle.cleanup", Preferred, ());
impl Handler<BrokerCtx> for Cleanup {
    fn handle(self, ctx: &mut BrokerCtx, _: &Peer) -> Result<(), Fault> {
        match ctx.throttle.as_mut() {
            Some(manager) => manager.cleanup().map_err(fault),
            None => Ok(()),
        }
    }
}

/// Why limits cannot be applied on this host even with privileges
/// (missing tools, PF's anchor point gone), phrased for the user.
#[derive(Serialize, Deserialize)]
pub struct Unavailable;
request!(
    Unavailable,
    "throttle.unavailable",
    Required,
    Option<String>
);
impl Handler<BrokerCtx> for Unavailable {
    fn handle(self, _: &mut BrokerCtx, _: &Peer) -> Result<Option<String>, Fault> {
        Ok(crate::backends::throttle::unavailable_reason())
    }
}

/// The UI's view of the broker's throttle manager. Same method names as
/// [`ThrottleManager`](crate::backends::throttle::ThrottleManager); errors
/// keep their [`Fault`] so callers can tell "needs elevation" apart.
pub struct Throttles {
    /// Tests run against their own executor instead of the process-wide one.
    local: Option<bproc_broker::Local<BrokerCtx>>,
    preferences: (Option<String>, Option<String>),
    /// [`Privileges::generation`](crate::privileged::Privileges::generation)
    /// the preferences were last sent for.
    configured: std::cell::Cell<Option<u64>>,
}

impl Throttles {
    /// Uses the process-wide privileges; `preferences` are the preferred
    /// (upload, download) backends, handed to every new broker.
    pub fn new(preferences: (Option<String>, Option<String>)) -> Self {
        Self {
            local: None,
            preferences,
            configured: std::cell::Cell::new(None),
        }
    }

    /// An in-process manager without backends, for tests.
    #[cfg(test)]
    pub fn for_tests() -> Self {
        let ctx = BrokerCtx {
            throttle: Some(crate::backends::throttle::ThrottleManager::new(None, None)),
            ..BrokerCtx::default()
        };
        Self {
            local: Some(bproc_broker::Local::new(
                crate::privileged::registry(),
                std::sync::Arc::new(std::sync::Mutex::new(ctx)),
            )),
            preferences: (None, None),
            configured: std::cell::Cell::new(None),
        }
    }

    /// Whether limits can be applied without elevating first.
    pub fn privileged(&self) -> bool {
        self.local.is_some() || privileges().level().is_privileged()
    }

    fn call<R: Handler<BrokerCtx>>(&self, request: R) -> anyhow::Result<R::Output> {
        if let Some(local) = &self.local {
            return local.call(request).map_err(anyhow::Error::new);
        }
        let generation = privileges().generation();
        if self.configured.get() != Some(generation) {
            let (upload, download) = self.preferences.clone();
            if privileges().call(Configure { upload, download }).is_ok() {
                self.configured.set(Some(generation));
            }
        }
        privileges().call(request).map_err(anyhow::Error::new)
    }

    /// Change the preferred backends (also for future brokers).
    pub fn prefer(&mut self, upload: bool, name: &str) {
        if upload {
            self.preferences.0 = Some(name.to_string());
        } else {
            self.preferences.1 = Some(name.to_string());
        }
    }

    pub fn throttle_process(
        &self,
        pid: i32,
        name: String,
        limit: &ThrottleLimit,
    ) -> anyhow::Result<()> {
        self.call(Apply {
            pid,
            name,
            limit: limit.clone(),
        })
    }

    pub fn remove_throttle(&self, pid: i32) -> anyhow::Result<()> {
        self.call(Remove { pid })
    }

    pub fn get_all_throttles(&self) -> HashMap<i32, ActiveThrottle> {
        self.call(List).unwrap_or_default()
    }

    pub fn get_backend_info(
        &self,
        preferred_upload: Option<String>,
        preferred_download: Option<String>,
    ) -> BackendInfo {
        self.call(Info {
            preferred_upload: preferred_upload.clone(),
            preferred_download: preferred_download.clone(),
        })
        .unwrap_or_else(|error| {
            log::warn!("Could not read throttle backends: {error:#}");
            BackendInfo::empty(preferred_upload, preferred_download)
        })
    }

    pub fn get_default_backends(&self) -> BackendDefaults {
        self.call(Defaults).unwrap_or_default()
    }

    pub fn restore_default_backends(&self, defaults: BackendDefaults) {
        if let Err(error) = self.call(RestoreDefaults { defaults }) {
            log::warn!("Could not restore default backends: {error:#}");
        }
    }

    pub fn set_default_upload_backend(&self, name: &str) -> anyhow::Result<()> {
        self.call(SetDefault {
            upload: true,
            name: name.to_string(),
        })
    }

    pub fn set_default_download_backend(&self, name: &str) -> anyhow::Result<()> {
        self.call(SetDefault {
            upload: false,
            name: name.to_string(),
        })
    }

    pub fn current_upload_backend_supports(&self, traffic: TrafficType) -> bool {
        self.call(Supports {
            upload: true,
            traffic,
        })
        .unwrap_or(false)
    }

    pub fn current_download_backend_supports(&self, traffic: TrafficType) -> bool {
        self.call(Supports {
            upload: false,
            traffic,
        })
        .unwrap_or(false)
    }

    pub fn find_compatible_upload_backends(&self, traffic: TrafficType) -> Vec<String> {
        self.call(Compatible {
            upload: true,
            traffic,
        })
        .unwrap_or_default()
    }

    pub fn find_compatible_download_backends(&self, traffic: TrafficType) -> Vec<String> {
        self.call(Compatible {
            upload: false,
            traffic,
        })
        .unwrap_or_default()
    }

    pub fn cleanup(&self) -> anyhow::Result<()> {
        self.call(Cleanup)
    }

    /// Why limits cannot work even with privileges; `None` when they can, or
    /// when that can only be known after elevating.
    pub fn unavailable_reason(&self) -> Option<String> {
        self.call(Unavailable).ok().flatten()
    }
}
