//! Frozen action plans: `plan_action` resolves its targets to exact
//! [`ProcessKey`]s now; `apply_plan` / `apply_destructive_plan` later act on
//! exactly those (each re-verified by `actions::execute`), never on a filter
//! evaluated again after the user approved.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use bproc_assistant::{
    ActionArg, HostAnswer, LARGE_PLAN, MAX_PLAN, PlanAction, SignalArg, ToolError, tool_error,
};
use serde_json::{Value, json};

use crate::procs::ProcessKey;
use crate::procs::actions::{self, ActionRequest, Signal};
use crate::procs::columns::ColumnId;
use crate::ui::explorer::ExplorerState;

use super::host;

/// How long a plan may wait for its apply call.
pub const PLAN_TTL: Duration = Duration::from_secs(5 * 60);
/// Plans kept at once; older ones are dropped.
const MAX_PLANS: usize = 16;
/// Targets named on a permission card before "+N more".
const CARD_NAMES: usize = 6;

/// An action on frozen targets.
#[derive(Debug, Clone)]
pub struct Plan {
    pub request: ActionRequest,
    pub names: HashMap<ProcessKey, String>,
    /// Ends or pauses processes: only `apply_destructive_plan` applies it.
    pub destructive: bool,
    /// What the permission card says.
    pub card: String,
    created: Instant,
}

impl Plan {
    /// Whether applying it should be followed by a check for survivors.
    pub fn terminates(&self) -> bool {
        matches!(&self.request, ActionRequest::Signal { signal, .. } if signal.is_terminating())
    }

    pub fn name_of(&self, key: &ProcessKey) -> String {
        self.names
            .get(key)
            .cloned()
            .unwrap_or_else(|| format!("PID {}", key.pid))
    }
}

/// Builds the request once the targets are known.
type MakeRequest = Box<dyn Fn(Vec<ProcessKey>) -> ActionRequest>;

/// The session's plans, newest last.
#[derive(Debug, Default)]
pub struct Plans {
    next: u64,
    plans: VecDeque<(String, Plan)>,
}

/// bproc's signal for a tool's.
pub const fn signal(arg: SignalArg) -> Signal {
    match arg {
        SignalArg::Term => Signal::Term,
        SignalArg::Kill => Signal::Kill,
        SignalArg::Hup => Signal::Hup,
        SignalArg::Int => Signal::Int,
        SignalArg::Quit => Signal::Quit,
        SignalArg::Stop => Signal::Stop,
        SignalArg::Cont => Signal::Cont,
        SignalArg::Usr1 => Signal::Usr1,
        SignalArg::Usr2 => Signal::Usr2,
    }
}

/// Why a candidate target is left out.
fn excluded(pid: i32, name: &str, reason: &str) -> Value {
    json!({ "pid": pid, "name": name, "reason": reason })
}

impl Plans {
    /// Resolve `args` against the explorer's processes and keep the plan.
    pub fn plan(&mut self, explorer: &ExplorerState, args: PlanAction) -> HostAnswer {
        let (destructive, make): (bool, MakeRequest) = match args.action.clone() {
            ActionArg::Signal { signal: arg } => (
                arg.is_destructive(),
                Box::new(move |targets| ActionRequest::Signal {
                    targets,
                    signal: signal(arg),
                }),
            ),
            ActionArg::Renice { nice } => {
                if !actions::NICE_RANGE.contains(&nice) {
                    return Err(tool_error(
                        "INVALID_ARGUMENTS",
                        "nice must be between -20 and 19",
                    ));
                }
                (
                    false,
                    Box::new(move |targets| ActionRequest::Renice { targets, nice }),
                )
            }
            ActionArg::Affinity { cpus } => {
                if !actions::affinity_supported() {
                    return Err(tool_error(
                        "UNSUPPORTED",
                        "CPU affinity can only be set on Linux",
                    ));
                }
                let count = explorer.store.system().cpus.len();
                if cpus.is_empty() || cpus.iter().any(|&cpu| cpu >= count.max(1)) {
                    return Err(tool_error(
                        "INVALID_ARGUMENTS",
                        format!(
                            "cpus must name CPUs between 0 and {}",
                            count.saturating_sub(1)
                        ),
                    ));
                }
                (
                    false,
                    Box::new(move |targets| ActionRequest::Affinity {
                        targets,
                        cpus: cpus.clone(),
                    }),
                )
            }
        };

        let mut keys: Vec<ProcessKey> = Vec::new();
        let mut not_found = Vec::new();
        match (&args.pids, args.filter.as_deref().map(str::trim)) {
            (Some(pids), None) if !pids.is_empty() => {
                for &pid in pids {
                    match explorer.store.by_pid(pid).filter(|row| !row.is_ghost()) {
                        Some(row) => keys.push(row.key()),
                        None => not_found.push(pid),
                    }
                }
            }
            (None, Some(query)) if !query.is_empty() => {
                let filter = host::parse_filter(Some(query))?;
                keys = host::matching_rows(explorer, filter.as_ref(), ColumnId::Cpu, true, false)
                    .iter()
                    .map(|row| row.key())
                    .collect();
            }
            _ => {
                return Err(tool_error(
                    "INVALID_ARGUMENTS",
                    "Give exactly one of pids (non-empty) or filter (non-empty)",
                ));
            }
        }
        if args.include_children {
            let mut seen: HashSet<ProcessKey> = keys.iter().copied().collect();
            for key in keys.clone() {
                for child in explorer.store.descendants(&key) {
                    if seen.insert(child) {
                        keys.push(child);
                    }
                }
            }
        }

        let protected = crate::procs::safety::protected_pids(&explorer.store);
        let mut excluded_list = Vec::new();
        let mut targets = Vec::new();
        let mut names = HashMap::new();
        let ctx = host::ctx(explorer);
        let mut rows = Vec::new();
        for key in keys {
            let Some(row) = explorer.store.get(&key) else {
                continue;
            };
            if protected.contains(&key.pid) || actions::is_self(key.pid) {
                excluded_list.push(excluded(
                    key.pid,
                    row.name(),
                    "protected: init, bproc itself, or the terminal bproc runs in",
                ));
                continue;
            }
            if row.entry.record.kernel_thread {
                excluded_list.push(excluded(key.pid, row.name(), "kernel thread"));
                continue;
            }
            names.insert(key, row.name().to_string());
            rows.push(Value::Object(host::row_summary(row, &ctx)));
            targets.push(key);
        }

        if targets.is_empty() {
            return Err(ToolError {
                code: "NO_TARGETS".into(),
                message: format!(
                    "Nothing to act on.{}{}",
                    if not_found.is_empty() {
                        String::new()
                    } else {
                        format!(" No running process has PID {not_found:?}.")
                    },
                    if excluded_list.is_empty() {
                        String::new()
                    } else {
                        format!(" Excluded: {}", Value::Array(excluded_list))
                    }
                ),
            });
        }
        if targets.len() > MAX_PLAN {
            return Err(tool_error(
                "TOO_MANY_TARGETS",
                format!(
                    "{} processes match; bproc acts on at most {MAX_PLAN} at once. Narrow the filter.",
                    targets.len()
                ),
            ));
        }
        if targets.len() > LARGE_PLAN && !args.confirm_large {
            return Err(tool_error(
                "CONFIRM_LARGE",
                format!(
                    "{} processes match. Show the user the list and plan again with \
                     confirm_large: true if they still want all of them.",
                    targets.len()
                ),
            ));
        }

        let request = make(targets);
        let card = card(&request, &names);
        let plan = Plan {
            request,
            names,
            destructive,
            card: card.clone(),
            created: Instant::now(),
        };
        self.next += 1;
        let id = format!("p{}", self.next);
        let apply_with = if destructive {
            "bproc.apply_destructive_plan"
        } else {
            "bproc.apply_plan"
        };
        let count = rows.len();
        self.insert(id.clone(), plan);
        Ok(json!({
            "plan_id": id,
            "summary": card,
            "apply_with": apply_with,
            "target_count": count,
            "targets": rows,
            "excluded": excluded_list,
            "not_found": not_found,
            "expires_in_secs": PLAN_TTL.as_secs(),
        }))
    }

    fn insert(&mut self, id: String, plan: Plan) {
        self.plans
            .retain(|(_, plan)| plan.created.elapsed() < PLAN_TTL);
        while self.plans.len() >= MAX_PLANS {
            self.plans.pop_front();
        }
        self.plans.push_back((id, plan));
    }

    /// The plan `id`, for applying (it can be applied once). `destructive`
    /// says whether it came through `apply_destructive_plan`.
    pub fn take(&mut self, id: &str, destructive: bool) -> Result<Plan, ToolError> {
        let Some(index) = self.plans.iter().position(|(plan_id, _)| plan_id == id) else {
            return Err(tool_error(
                "UNKNOWN_PLAN",
                format!("No plan {id}; it was applied already or replaced. Plan again."),
            ));
        };
        let plan = &self.plans[index].1;
        if plan.created.elapsed() >= PLAN_TTL {
            self.plans.remove(index);
            return Err(tool_error(
                "PLAN_EXPIRED",
                "The plan expired; processes may have changed. Plan again.",
            ));
        }
        if plan.destructive && !destructive {
            return Err(tool_error(
                "WRONG_TOOL",
                "This plan ends or pauses processes; apply it with bproc.apply_destructive_plan.",
            ));
        }
        Ok(self.plans.remove(index).expect("index is in range").1)
    }

    /// What a permission card for applying plan `id` should say.
    pub fn describe(&self, id: &str) -> Option<&Plan> {
        self.plans
            .iter()
            .find(|(plan_id, _)| plan_id == id)
            .map(|(_, plan)| plan)
    }
}

/// "SIGTERM → bcode-git (123), bcode-git (456) +2 more".
fn card(request: &ActionRequest, names: &HashMap<ProcessKey, String>) -> String {
    let targets = request.targets();
    let mut listed: Vec<String> = targets
        .iter()
        .take(CARD_NAMES)
        .map(|key| {
            format!(
                "{} ({})",
                names.get(key).map_or("?", String::as_str),
                key.pid
            )
        })
        .collect();
    if targets.len() > CARD_NAMES {
        listed.push(format!("+{} more", targets.len() - CARD_NAMES));
    }
    let what = match request {
        ActionRequest::Signal { signal, .. } => {
            format!("{} ({})", signal.name(), signal.verb().to_lowercase())
        }
        other => other.label(),
    };
    format!("{what} → {}", listed.join(", "))
}

/// The JSON answer for an applied plan.
pub fn report_json(report: &actions::ActionReport, survivors: &[ProcessKey], plan: &Plan) -> Value {
    let done: Vec<Value> = report
        .outcomes
        .iter()
        .filter(|o| o.result.is_ok())
        .map(|o| json!({ "pid": o.key.pid, "name": o.name }))
        .collect();
    let failed: Vec<Value> = report
        .failed()
        .map(|o| {
            json!({
                "pid": o.key.pid,
                "name": o.name,
                "error": o.result.as_ref().err().map(ToString::to_string),
            })
        })
        .collect();
    let mut answer = json!({
        "summary": report.summary(),
        "action": report.request.label(),
        "succeeded": done,
        "failed": failed,
    });
    if plan.terminates() {
        let still: Vec<Value> = survivors
            .iter()
            .map(|key| json!({ "pid": key.pid, "name": plan.name_of(key) }))
            .collect();
        answer["still_running"] = json!(still);
        if !still.is_empty() {
            answer["hint"] = json!(
                "These processes are still running. Ask the user before planning `kill` for them."
            );
        }
    }
    answer
}

/// Targets still alive (same identity) after a terminating signal, waiting
/// up to `wait` for them to exit. Blocking.
pub fn survivors(keys: &[ProcessKey], wait: Duration) -> Vec<ProcessKey> {
    let deadline = Instant::now() + wait;
    loop {
        let alive: Vec<ProcessKey> = keys
            .iter()
            .copied()
            .filter(|key| actions::verify_identity(*key).is_ok())
            .collect();
        if alive.is_empty() || Instant::now() >= deadline {
            return alive;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procs::model::ProcessEntry;
    use crate::ui::explorer::table::fixtures::{entry, state_with};

    fn proc(pid: i32, ppid: i32, name: &str) -> ProcessEntry {
        let mut process = entry(pid, name, name, 0.0, 1 << 20);
        std::sync::Arc::make_mut(&mut process.record).ppid = Some(ppid);
        process
    }

    fn signal_plan(filter: &str) -> PlanAction {
        PlanAction {
            action: ActionArg::Signal {
                signal: SignalArg::Term,
            },
            pids: None,
            filter: Some(filter.into()),
            include_children: false,
            confirm_large: false,
        }
    }

    #[test]
    fn plans_freeze_filter_matches_and_skip_protected_processes() {
        let own = std::process::id() as i32;
        let explorer = state_with(vec![
            proc(100, 1, "bcode-git"),
            proc(101, 1, "bcode-git"),
            proc(102, 1, "zsh"),
            proc(own, 1, "bcode-git"),
        ]);
        let mut plans = Plans::default();
        let answer = plans.plan(&explorer, signal_plan("bcode-git")).unwrap();
        assert_eq!(answer["target_count"], 2);
        assert_eq!(answer["apply_with"], "bproc.apply_destructive_plan");
        assert_eq!(answer["excluded"][0]["pid"], own);
        let id = answer["plan_id"].as_str().unwrap().to_string();
        assert!(plans.describe(&id).unwrap().card.starts_with("SIGTERM"));

        let error = plans.take(&id, false).unwrap_err();
        assert_eq!(error.code, "WRONG_TOOL");
        let plan = plans.take(&id, true).unwrap();
        let pids: Vec<i32> = plan.request.targets().iter().map(|k| k.pid).collect();
        assert_eq!(pids, vec![100, 101]);
        assert_eq!(plans.take(&id, true).unwrap_err().code, "UNKNOWN_PLAN");
    }

    #[test]
    fn large_plans_need_confirmation_and_empty_ones_fail() {
        let explorer = state_with((0..60).map(|i| proc(1000 + i, 1, "worker")).collect());
        let mut plans = Plans::default();
        assert_eq!(
            plans
                .plan(&explorer, signal_plan("worker"))
                .unwrap_err()
                .code,
            "CONFIRM_LARGE"
        );
        let mut args = signal_plan("worker");
        args.confirm_large = true;
        assert_eq!(plans.plan(&explorer, args).unwrap()["target_count"], 60);
        assert_eq!(
            plans
                .plan(&explorer, signal_plan("nothing-here"))
                .unwrap_err()
                .code,
            "NO_TARGETS"
        );
    }

    #[test]
    fn pids_children_and_renice() {
        let explorer = state_with(vec![proc(200, 1, "parent"), proc(201, 200, "child")]);
        let mut plans = Plans::default();
        let answer = plans
            .plan(
                &explorer,
                PlanAction {
                    action: ActionArg::Renice { nice: 10 },
                    pids: Some(vec![200, 999]),
                    filter: None,
                    include_children: true,
                    confirm_large: false,
                },
            )
            .unwrap();
        assert_eq!(answer["target_count"], 2);
        assert_eq!(answer["apply_with"], "bproc.apply_plan");
        assert_eq!(answer["not_found"][0], 999);
        let bad = PlanAction {
            action: ActionArg::Renice { nice: 40 },
            pids: Some(vec![200]),
            filter: None,
            include_children: false,
            confirm_large: false,
        };
        assert_eq!(
            plans.plan(&explorer, bad).unwrap_err().code,
            "INVALID_ARGUMENTS"
        );
    }
}
