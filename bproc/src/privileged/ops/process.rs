//! Process actions, details and sampling. All run without privileges too
//! (with the user's reach); a broker sees and reaches every process.

use crate::privileged::BrokerCtx;
use crate::procs::ProcessKey;
use crate::procs::actions::{ActionError, ActionOutcome, ActionReport, ActionRequest};
use crate::procs::detail::DeepDetail;
use crate::procs::platform::RawSample;
use bproc_broker::{Fault, Handler, Peer, Privilege, Request};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Signal, renice or pin processes. Each target's identity is checked again
/// right before acting.
#[derive(Serialize, Deserialize)]
pub struct Act {
    pub request: ActionRequest,
    /// Display names for the report.
    pub names: Vec<(ProcessKey, String)>,
}
impl Request for Act {
    const NAME: &'static str = "process.act";
    const PRIVILEGE: Privilege = Privilege::Preferred;
    type Output = ActionReport;
}
impl Handler<BrokerCtx> for Act {
    fn handle(self, _: &mut BrokerCtx, peer: &Peer) -> Result<ActionReport, Fault> {
        let names: HashMap<ProcessKey, String> = self.names.into_iter().collect();
        let name = |key: &ProcessKey| {
            names
                .get(key)
                .cloned()
                .unwrap_or_else(|| format!("PID {}", key.pid))
        };
        // The UI already refuses to signal itself and its ancestors; the
        // broker holds the line too, since it acts with more reach.
        let protected = protected_for(peer);
        let (refused, allowed): (Vec<ProcessKey>, Vec<ProcessKey>) =
            self.request.targets().iter().partition(|k| {
                matches!(self.request, ActionRequest::Signal { .. }) && protected.contains(&k.pid)
            });
        let mut report =
            crate::procs::actions::execute(&with_targets(&self.request, allowed), &name);
        report.request = self.request.clone();
        report
            .outcomes
            .extend(refused.into_iter().map(|key| ActionOutcome {
                key,
                name: name(&key),
                result: Err(ActionError::Failed(
                    "protected: bproc does not signal itself or its terminal".into(),
                )),
            }));
        Ok(report)
    }
}

fn with_targets(request: &ActionRequest, targets: Vec<ProcessKey>) -> ActionRequest {
    match request.clone() {
        ActionRequest::Signal { signal, .. } => ActionRequest::Signal { targets, signal },
        ActionRequest::Renice { nice, .. } => ActionRequest::Renice { targets, nice },
        ActionRequest::Affinity { cpus, .. } => ActionRequest::Affinity { targets, cpus },
    }
}

/// The peer, its ancestors (terminal, shell), this broker, and PID 0/1.
fn protected_for(peer: &Peer) -> Vec<i32> {
    let mut protected = vec![0, 1, std::process::id() as i32];
    let mut current = peer.pid.map(|p| p as i32);
    for _ in 0..64 {
        let Some(pid) = current.filter(|p| *p > 1) else {
            break;
        };
        protected.push(pid);
        current = parent_of(pid);
    }
    protected
}

fn parent_of(pid: i32) -> Option<i32> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let mut system = System::new();
    let target = Pid::from_u32(pid as u32);
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[target]),
        false,
        ProcessRefreshKind::nothing(),
    );
    system
        .process(target)
        .and_then(|p| p.parent())
        .map(|p| p.as_u32() as i32)
}

/// Deep details (threads, files, environment, memory) of one process.
#[derive(Serialize, Deserialize)]
pub struct Detail {
    pub key: ProcessKey,
    pub previous: Option<Box<DeepDetail>>,
}
impl Request for Detail {
    const NAME: &'static str = "process.detail";
    const PRIVILEGE: Privilege = Privilege::Preferred;
    type Output = DeepDetail;
}
impl Handler<BrokerCtx> for Detail {
    fn handle(self, _: &mut BrokerCtx, _: &Peer) -> Result<DeepDetail, Fault> {
        Ok(crate::procs::detail::collect(
            self.key,
            self.previous.as_deref(),
        ))
    }
}

/// One process-table sample. The sampler (and the rate history it keeps)
/// lives in the context, so consecutive samples compute rates.
#[derive(Serialize, Deserialize)]
pub struct Sample;
impl Request for Sample {
    const NAME: &'static str = "process.sample";
    const PRIVILEGE: Privilege = Privilege::Preferred;
    type Output = RawSample;
}
impl Handler<BrokerCtx> for Sample {
    fn handle(self, ctx: &mut BrokerCtx, _: &Peer) -> Result<RawSample, Fault> {
        ctx.sampler
            .get_or_insert_with(crate::procs::platform::create_sampler)
            .sample()
            .map_err(super::fault)
    }
}

/// Execute `request` wherever it reaches furthest (blocking).
pub fn act(request: &ActionRequest, names: &dyn Fn(&ProcessKey) -> String) -> ActionReport {
    let call = Act {
        request: request.clone(),
        names: request.targets().iter().map(|k| (*k, names(k))).collect(),
    };
    match crate::privileged::privileges().call(call) {
        Ok(report) => report,
        Err(fault) => ActionReport {
            request: request.clone(),
            outcomes: request
                .targets()
                .iter()
                .map(|key| ActionOutcome {
                    key: *key,
                    name: names(key),
                    result: Err(ActionError::Failed(fault.message.clone())),
                })
                .collect(),
        },
    }
}

/// Deep details from wherever they are most complete (blocking).
pub fn detail(key: ProcessKey, previous: Option<&DeepDetail>) -> DeepDetail {
    crate::privileged::privileges()
        .call(Detail {
            key,
            previous: previous.cloned().map(Box::new),
        })
        .unwrap_or_else(|fault| DeepDetail::unavailable(key, &fault.message))
}

/// The collector's sampler: samples wherever bproc sees the most processes.
/// When privileges change, the next sample simply comes from the new place.
pub struct RoutedSampler {
    priming: Option<std::time::Duration>,
}

impl RoutedSampler {
    pub fn new() -> Self {
        Self {
            priming: crate::procs::platform::create_sampler().priming_delay(),
        }
    }
}

impl crate::procs::platform::Sampler for RoutedSampler {
    fn sample(&mut self) -> anyhow::Result<RawSample> {
        crate::privileged::privileges()
            .call(Sample)
            .map_err(anyhow::Error::new)
    }

    fn priming_delay(&self) -> Option<std::time::Duration> {
        self.priming
    }
}
