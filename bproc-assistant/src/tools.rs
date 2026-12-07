//! bproc's tools: one table describes each once ([`descriptors`]), and
//! [`invoke`] answers bcode's calls. Every tool except
//! `system_diagnostics` asks the host for its answer through a
//! [`HostQuery`]. Only `apply_plan` and `apply_destructive_plan` change
//! processes (bcode's `mutating` class, so bcode asks first), and only ones
//! an earlier `plan_action` froze.

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use bcode_session_bridge::models::{ToolDescriptor, ToolOutcome, ToolPolicy};

use crate::{AssistantUpdate, HostAnswer, HostQuery, HostRequest};

/// The namespace of bproc's tools in bcode (`bproc.list_processes`).
pub const TOOL_PREFIX: &str = "bproc.";

/// Longest a tool call may take: covers a deep process scan and the
/// diagnostics probes, which sample for a few seconds.
pub const TOOL_DEADLINE_MS: u32 = 60 * 1000;

/// Default and largest number of rows a listing returns.
pub const DEFAULT_LIMIT: usize = 25;
/// Largest number of rows a listing returns.
pub const MAX_LIMIT: usize = 200;

/// A tool failure the model reads: a stable code and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError {
    /// Stable code (`NOT_FOUND`, `INVALID_FILTER`, ...).
    pub code: String,
    /// What went wrong.
    pub message: String,
}

/// A [`ToolError`].
pub fn tool_error(code: &str, message: impl Into<String>) -> ToolError {
    ToolError {
        code: code.to_string(),
        message: message.into(),
    }
}

/// No arguments.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NoInput {}

/// How [`ListProcesses`] groups rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GroupBy {
    /// Processes with the same name (an app made of many processes).
    Name,
    /// Processes of the same user.
    User,
    /// Children of the same parent.
    Parent,
}

/// Arguments of `list_processes`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListProcesses {
    /// bproc filter, such as `node cpu>5 -user:root` (empty: every process).
    #[serde(default)]
    pub filter: Option<String>,
    /// Column key to sort by (`cpu`, `mem`, `rss`, `read`, `write`, `down`,
    /// `up`, `time`, `age`, `threads`, `fds`, `pid`, `name`, ...). Default `cpu`.
    #[serde(default)]
    pub sort: Option<String>,
    /// Sort ascending instead of the column's natural order.
    #[serde(default)]
    pub ascending: bool,
    /// Most rows (or groups), default 25, at most 200.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Column keys to include beyond pid, start_time, name and user.
    #[serde(default)]
    pub columns: Option<Vec<String>>,
    /// Sum rows into groups instead of listing processes.
    #[serde(default)]
    pub group_by: Option<GroupBy>,
    /// Include Linux kernel threads (hidden by default).
    #[serde(default)]
    pub include_kernel_threads: bool,
}

/// A metric [`TopConsumers`] ranks by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    /// CPU percent of one core.
    Cpu,
    /// Resident memory.
    Mem,
    /// Disk reads plus writes per second.
    Disk,
    /// Disk reads per second.
    DiskRead,
    /// Disk writes per second.
    DiskWrite,
    /// Network download plus upload per second.
    Net,
}

/// Arguments of `top_consumers`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TopConsumers {
    /// What to rank by.
    pub metric: Metric,
    /// Seconds of history to average (default 60; bproc keeps a few minutes).
    #[serde(default)]
    pub window_secs: Option<u32>,
    /// Most processes, default 10, at most 200.
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Optional parts of `process_detail`, which scan the process deeply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DetailSection {
    /// Threads with their state and CPU time.
    Threads,
    /// Open files and sockets.
    Files,
    /// Resource limits.
    Limits,
    /// Control groups.
    Cgroups,
}

/// Arguments of `process_detail`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProcessDetail {
    /// The process.
    pub pid: i32,
    /// Its start time from a listing, to refuse a reused pid.
    #[serde(default)]
    pub start_time: Option<u64>,
    /// Deep sections to include (slower; may be denied by permissions).
    #[serde(default)]
    pub include: Vec<DetailSection>,
}

/// Arguments of `process_tree`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PidInput {
    /// The process.
    pub pid: i32,
}

/// Kinds of [`RecentEvents`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventKindArg {
    /// A process started.
    Started,
    /// A process exited.
    Exited,
    /// A watch rule fired.
    Alert,
    /// The user acted on a process.
    Action,
}

/// Arguments of `recent_events`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecentEvents {
    /// Only these kinds (default: all).
    #[serde(default)]
    pub kinds: Vec<EventKindArg>,
    /// Only the last this many seconds (default 600).
    #[serde(default)]
    pub since_secs: Option<u64>,
    /// Only processes whose name contains this text.
    #[serde(default)]
    pub name: Option<String>,
    /// Most events, newest first (default 50, at most 200).
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Arguments of `validate_filter` and `set_filter`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FilterInput {
    /// bproc filter text (empty clears it).
    pub query: String,
}

/// Arguments of `set_sort`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SortInput {
    /// Column key (`cpu`, `mem`, `read`, `down`, `pid`, `name`, ...).
    pub column: String,
    /// Sort ascending instead of the column's natural order.
    #[serde(default)]
    pub ascending: bool,
}

/// A bproc screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScreenArg {
    /// The process table.
    Processes,
    /// The event timeline.
    Events,
    /// Watch rules and alerts.
    Watches,
}

/// Arguments of `switch_screen`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScreenInput {
    /// The screen to show.
    pub screen: ScreenArg,
}

/// A move in bproc's UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Navigate {
    /// Set the process table's filter.
    SetFilter {
        /// The filter (empty clears it).
        query: String,
    },
    /// Sort the process table.
    SetSort {
        /// Column key.
        column: String,
        /// Ascending instead of the column's natural order.
        ascending: bool,
    },
    /// Select a process in the table.
    SelectProcess {
        /// The process.
        pid: i32,
    },
    /// Select a process and open its details panel.
    OpenDetail {
        /// The process.
        pid: i32,
    },
    /// Show a screen.
    SwitchScreen {
        /// The screen.
        screen: ScreenArg,
    },
}

/// Arguments of `system_diagnostics`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticsInput {
    /// Which probe to run.
    pub probe: crate::diagnostics::Probe,
}

/// A signal `plan_action` can send.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SignalArg {
    /// SIGTERM: ask to exit cleanly (the default way to stop a process).
    Term,
    /// SIGKILL: stop immediately; for processes that ignored `term`.
    Kill,
    /// SIGHUP: hang up; many daemons reload their configuration.
    Hup,
    /// SIGINT: as Ctrl+C in its terminal.
    Int,
    /// SIGQUIT: exit with a core dump.
    Quit,
    /// SIGSTOP: pause (resume with `cont`).
    Stop,
    /// SIGCONT: resume a paused process.
    Cont,
    /// SIGUSR1: application-defined.
    Usr1,
    /// SIGUSR2: application-defined.
    Usr2,
}

impl SignalArg {
    /// Whether this signal ends or pauses a process, so applying it needs
    /// `apply_destructive_plan`.
    #[must_use]
    pub const fn is_destructive(self) -> bool {
        matches!(
            self,
            Self::Term | Self::Kill | Self::Hup | Self::Int | Self::Quit | Self::Stop
        )
    }
}

/// What `plan_action` prepares.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ActionArg {
    /// Send a signal.
    Signal {
        /// Which signal.
        signal: SignalArg,
    },
    /// Change scheduling priority (-20 highest .. 19 lowest; below 0 needs root).
    Renice {
        /// The new nice value.
        nice: i32,
    },
    /// Linux only: run only on these logical CPUs.
    Affinity {
        /// CPU indexes, from 0.
        cpus: Vec<usize>,
    },
}

/// Arguments of `plan_action`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanAction {
    /// What to do.
    pub action: ActionArg,
    /// Target these processes, by pid.
    #[serde(default)]
    pub pids: Option<Vec<i32>>,
    /// Or target every process matching this bproc filter.
    #[serde(default)]
    pub filter: Option<String>,
    /// Also target every descendant of the targets.
    #[serde(default)]
    pub include_children: bool,
    /// Required (true) to plan for more than 50 processes.
    #[serde(default)]
    pub confirm_large: bool,
}

/// Arguments of `apply_plan` and `apply_destructive_plan`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApplyPlan {
    /// The `plan_id` `plan_action` returned.
    pub plan_id: String,
}

/// Which traffic a bandwidth limit applies to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TrafficArg {
    /// Everything (default).
    #[default]
    All,
    /// Only traffic to the internet.
    Internet,
    /// Only traffic on the local network.
    Local,
}

/// Arguments of `set_throttle`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThrottleInput {
    /// The process.
    pub pid: i32,
    /// Download limit in bytes per second (1 MB/s = 1048576).
    #[serde(default)]
    pub download_bytes_per_sec: Option<u64>,
    /// Upload limit in bytes per second.
    #[serde(default)]
    pub upload_bytes_per_sec: Option<u64>,
    /// Which traffic to limit (default all).
    #[serde(default)]
    pub traffic: TrafficArg,
}

/// What a watch rule watches.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WatchTargetArg {
    /// Every process.
    Any,
    /// Processes whose name matches (`*` and `?` globs, case-insensitive).
    Name {
        /// The name or glob.
        pattern: String,
    },
    /// Processes whose command line contains this (case-insensitive).
    Command {
        /// The text.
        text: String,
    },
    /// Processes of a user.
    User {
        /// The user name.
        user: String,
    },
    /// One running process (this instance only).
    Process {
        /// Its pid.
        pid: i32,
    },
}

/// Whether a watch rule fires above or below its threshold.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonArg {
    /// Fire while the value is above the threshold (default).
    #[default]
    Above,
    /// Fire while the value is below it.
    Below,
}

/// What a non-signal watch rule does when it fires.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WatchActionArg {
    /// Show a notification and log it (default).
    #[default]
    Notify,
    /// Only log it in the event timeline.
    Log,
}

/// Arguments of `add_watch_rule` and `add_signal_watch_rule`.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WatchRuleInput {
    /// Short name for the rule (default: generated from the condition).
    #[serde(default)]
    pub name: Option<String>,
    /// Which processes.
    pub target: WatchTargetArg,
    /// Metric key: cpu, mem (percent), rss, read, write, down, up (bytes or
    /// bytes per second), threads, fds, or exits / starts (fire on the event;
    /// threshold ignored).
    pub metric: String,
    /// Above or below (default above).
    #[serde(default)]
    pub comparison: ComparisonArg,
    /// Threshold: percent for cpu/mem, bytes (per second for rates), or a count.
    #[serde(default)]
    pub threshold: f64,
    /// How long the condition must hold before firing (default 10s).
    #[serde(default)]
    pub sustain_secs: Option<u64>,
    /// Least time between firings for one process (default 60s).
    #[serde(default)]
    pub cooldown_secs: Option<u64>,
    /// add_watch_rule: notify (default) or log.
    #[serde(default)]
    pub action: WatchActionArg,
    /// add_signal_watch_rule only: the signal sent to a process that fires it.
    #[serde(default)]
    pub signal: Option<SignalArg>,
}

/// Arguments naming a watch rule.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuleInput {
    /// The rule id (from list_watches).
    pub id: u64,
}

/// Arguments of `enable_watch_rule`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnableRuleInput {
    /// The rule id (from list_watches).
    pub id: u64,
    /// Turn it on (true) or off (false).
    pub enabled: bool,
}

/// Most targets a plan takes without `confirm_large`.
pub const LARGE_PLAN: usize = 50;
/// Most targets a plan takes at all.
pub const MAX_PLAN: usize = 500;

/// One tool, described once.
struct ToolSpec {
    /// Name without the `bproc.` prefix.
    name: &'static str,
    description: &'static str,
    schema: fn() -> serde_json::Value,
    policy: ToolPolicy,
}

/// The JSON Schema of `T`.
fn schema<T: JsonSchema>() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(T))
        .unwrap_or_else(|_| serde_json::json!({ "type": "object" }))
}

/// bproc's filter language, as the model reads it.
macro_rules! filter_syntax {
    () => {
        "Filter language: plain words match the name or command line \
     (substring, then fuzzy on the name); key:value matches a column (pid ppid user name cmd \
     state cpu mem rss virt threads nice pri time age read write readtotal writetotal down up \
     recv sent conn fds csw majflt tty group exe limit port, and is:ghost|kernel|throttled|net); \
     operators : (contains / equals) = != > >= < <=; spaces AND terms, `a | b` ORs adjacent \
     terms, a leading - negates, double quotes make phrases; a term with an uppercase letter is \
     case-sensitive. Units: bytes take K/M/G/T, durations ms/s/m/h/d/w (1h30m), cpu/mem accept \
     %. Special values: user:me, state:Z (zombie). Example: `node cpu>5 -user:root`."
    };
}

const FILTER_SYNTAX: &str = filter_syntax!();

/// Every tool. Navigation tools only move bproc's UI and `plan_action` only
/// resolves targets, so they are bcode's `read_only` class; the two
/// `apply_*` tools are `mutating`.
fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "system_overview",
            description: "The machine right now: CPU (total and per core), load average \
                          against the core count, memory and swap, task counts (zombie, \
                          stopped), uptime, recent trends, and caveats about the data (capture \
                          privileges, permission-limited processes).",
            schema: schema::<NoInput>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "list_processes",
            description: "Processes matching a bproc filter, sorted, each with pid, start_time, \
                          name, user, cpu, mem and requested columns. group_by sums them by \
                          name, user or parent (an app made of many processes). See the filter \
                          syntax in validate_filter.",
            schema: schema::<ListProcesses>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "top_consumers",
            description: "The heaviest processes by cpu, mem, disk, disk_read, disk_write or \
                          net, averaged over the last window_secs of bproc's history (more \
                          reliable than one sample), with their current and peak values.",
            schema: schema::<TopConsumers>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "process_detail",
            description: "One process in depth: command line (redacted per the user's \
                          settings), executable, cwd, user, state, CPU, memory, disk and network \
                          rates, network connections, parent and children, recent history; \
                          optionally threads, open files, limits and cgroups (deep scan).",
            schema: schema::<ProcessDetail>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "process_tree",
            description: "A process's ancestors (up to init) and descendants, with each one's \
                          cpu and memory, plus the subtree's totals.",
            schema: schema::<PidInput>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "recent_events",
            description: "bproc's event timeline, newest first: process starts and exits, \
                          watch-rule alerts, and actions the user took. Shows processes that \
                          keep restarting or crashing.",
            schema: schema::<RecentEvents>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "list_watches",
            description: "The user's watch rules (target, metric, threshold, action) and the \
                          processes currently alerting.",
            schema: schema::<NoInput>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "list_throttles",
            description: "Bandwidth limits bproc currently enforces, per process.",
            schema: schema::<NoInput>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "validate_filter",
            description: FILTER_SYNTAX_DESCRIPTION,
            schema: schema::<FilterInput>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "list_screen",
            description: "What the user is looking at in bproc: the screen, the table's \
                          filter, sort and selection, marked processes, and whether updates are \
                          paused.",
            schema: schema::<NoInput>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "system_diagnostics",
            description: "Run one of the operating system's read-only diagnostics, for what \
                          bproc does not measure: memory pressure and swap activity, disk I/O, \
                          thermal throttling, pressure stall information. Each probe is a fixed \
                          command; nothing else can be run.",
            schema: schema::<DiagnosticsInput>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "set_filter",
            description: "Show processes matching a bproc filter in the user's process table \
                          (empty clears it). Use it to show the user what you found.",
            schema: schema::<FilterInput>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "set_sort",
            description: "Sort the user's process table by a column.",
            schema: schema::<SortInput>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "select_process",
            description: "Select a process in the user's process table (clearing a filter that \
                          hides it).",
            schema: schema::<PidInput>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "open_detail",
            description: "Select a process and open bproc's details panel on it.",
            schema: schema::<PidInput>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "switch_screen",
            description: "Show one of bproc's screens: processes, events, or watches.",
            schema: schema::<ScreenInput>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "plan_action",
            description: "Prepare to signal, renice, or (Linux) pin processes, changing \
                          nothing yet. Targets are pids or a bproc filter, optionally with their \
                          descendants; they are resolved now and frozen, so applying the plan \
                          acts on exactly the processes listed even if more match later. \
                          Protected processes (init, bproc, its terminal) are excluded and \
                          listed. Returns a plan_id and which apply tool to call; show the user \
                          the targets before applying. More than 50 targets needs \
                          confirm_large.",
            schema: schema::<PlanAction>,
            policy: ToolPolicy::ReadOnly,
        },
        ToolSpec {
            name: "apply_plan",
            description: "Apply a non-destructive plan from plan_action (renice, affinity, \
                          or the signals cont, usr1, usr2). The user is asked first. Returns \
                          what succeeded and failed per process.",
            schema: schema::<ApplyPlan>,
            policy: ToolPolicy::Mutating,
        },
        ToolSpec {
            name: "apply_destructive_plan",
            description: "Apply a plan from plan_action that ends or pauses processes (the \
                          signals term, kill, hup, int, quit, stop). The user is asked every \
                          time. Returns what succeeded and failed per process and, for signals \
                          that end processes, which ones are still running a few seconds \
                          later (plan `kill` for those if the user wants).",
            schema: schema::<ApplyPlan>,
            policy: ToolPolicy::Mutating,
        },
        ToolSpec {
            name: "set_throttle",
            description: "Limit one process's network bandwidth (download and/or upload, in \
                          bytes per second), replacing any limit it has. Needs bproc's packet \
                          capture privileges. The user is asked first.",
            schema: schema::<ThrottleInput>,
            policy: ToolPolicy::Mutating,
        },
        ToolSpec {
            name: "remove_throttle",
            description: "Remove a process's bandwidth limit. The user is asked first.",
            schema: schema::<PidInput>,
            policy: ToolPolicy::Mutating,
        },
        ToolSpec {
            name: "add_watch_rule",
            description: "Add a watch rule that notifies (or only logs) when processes cross a \
                          threshold for a while, or start or exit. Saved to bproc's config. \
                          The user is asked first. Returns the rule and its id.",
            schema: schema::<WatchRuleInput>,
            policy: ToolPolicy::Mutating,
        },
        ToolSpec {
            name: "add_signal_watch_rule",
            description: "Add a watch rule that sends a signal (set `signal`) to each process \
                          that fires it, e.g. kill node processes above 90% CPU for 5 minutes. \
                          Protected processes are never signalled and each rule sends at most 5 \
                          signals per update. The user is asked every time.",
            schema: schema::<WatchRuleInput>,
            policy: ToolPolicy::Mutating,
        },
        ToolSpec {
            name: "remove_watch_rule",
            description: "Delete a watch rule. The user is asked first.",
            schema: schema::<RuleInput>,
            policy: ToolPolicy::Mutating,
        },
        ToolSpec {
            name: "enable_watch_rule",
            description: "Turn a watch rule on or off. The user is asked first.",
            schema: schema::<EnableRuleInput>,
            policy: ToolPolicy::Mutating,
        },
    ]
}

const FILTER_SYNTAX_DESCRIPTION: &str = concat!(
    "Check a bproc filter before relying on it: whether it parses (or the error and where), a \
     hint, and how many processes match. ",
    filter_syntax!()
);

/// bproc's tools as bcode registers them.
#[must_use]
pub fn descriptors() -> Vec<ToolDescriptor> {
    specs()
        .into_iter()
        .map(|spec| ToolDescriptor {
            name: format!("{TOOL_PREFIX}{}", spec.name),
            description: spec.description.to_string(),
            input_schema: (spec.schema)(),
            policy: spec.policy,
            max_duration_ms: TOOL_DEADLINE_MS,
        })
        .collect()
}

/// The filter syntax, for hosts that show it.
#[must_use]
pub const fn filter_syntax() -> &'static str {
    FILTER_SYNTAX
}

/// Answer one call of a bproc tool (`bproc.<tool>`). The call already
/// passed bcode's permission policy; requests for live data go to `updates`.
pub async fn invoke(
    updates: &mpsc::UnboundedSender<AssistantUpdate>,
    tool_name: &str,
    arguments_json: &str,
) -> ToolOutcome {
    let Some(name) = tool_name.strip_prefix(TOOL_PREFIX) else {
        return failed(tool_error(
            "UNKNOWN_TOOL",
            format!("{tool_name} is not a bproc tool"),
        ));
    };
    let arguments = if arguments_json.trim().is_empty() {
        Ok(serde_json::json!({}))
    } else {
        serde_json::from_str(arguments_json)
    };
    let result = match arguments {
        Ok(arguments) => call(updates, name, arguments).await,
        Err(error) => Err(tool_error("INVALID_ARGUMENTS", error.to_string())),
    };
    match result {
        Ok(value) => ToolOutcome::Completed {
            content: serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()),
        },
        Err(error) => failed(error),
    }
}

fn failed(error: ToolError) -> ToolOutcome {
    ToolOutcome::Failed {
        code: error.code,
        message: error.message,
    }
}

fn parse<T: DeserializeOwned>(arguments: serde_json::Value) -> Result<T, ToolError> {
    serde_json::from_value(arguments)
        .map_err(|error| tool_error("INVALID_ARGUMENTS", error.to_string()))
}

/// Run tool `name` (without the prefix) with `arguments`.
async fn call(
    updates: &mpsc::UnboundedSender<AssistantUpdate>,
    name: &str,
    arguments: serde_json::Value,
) -> HostAnswer {
    let query = match name {
        "system_overview" => {
            parse::<NoInput>(arguments)?;
            HostQuery::SystemOverview
        }
        "list_processes" => HostQuery::ListProcesses(parse(arguments)?),
        "top_consumers" => HostQuery::TopConsumers(parse(arguments)?),
        "process_detail" => HostQuery::ProcessDetail(parse(arguments)?),
        "process_tree" => HostQuery::ProcessTree {
            pid: parse::<PidInput>(arguments)?.pid,
        },
        "recent_events" => HostQuery::RecentEvents(parse(arguments)?),
        "list_watches" => {
            parse::<NoInput>(arguments)?;
            HostQuery::ListWatches
        }
        "list_throttles" => {
            parse::<NoInput>(arguments)?;
            HostQuery::ListThrottles
        }
        "validate_filter" => HostQuery::ValidateFilter {
            query: parse::<FilterInput>(arguments)?.query,
        },
        "list_screen" => {
            parse::<NoInput>(arguments)?;
            HostQuery::Screen
        }
        "system_diagnostics" => {
            let input: DiagnosticsInput = parse(arguments)?;
            return crate::diagnostics::run(input.probe).await;
        }
        "set_filter" => HostQuery::Navigate(Navigate::SetFilter {
            query: parse::<FilterInput>(arguments)?.query,
        }),
        "set_sort" => {
            let input: SortInput = parse(arguments)?;
            HostQuery::Navigate(Navigate::SetSort {
                column: input.column,
                ascending: input.ascending,
            })
        }
        "select_process" => HostQuery::Navigate(Navigate::SelectProcess {
            pid: parse::<PidInput>(arguments)?.pid,
        }),
        "open_detail" => HostQuery::Navigate(Navigate::OpenDetail {
            pid: parse::<PidInput>(arguments)?.pid,
        }),
        "switch_screen" => HostQuery::Navigate(Navigate::SwitchScreen {
            screen: parse::<ScreenInput>(arguments)?.screen,
        }),
        "plan_action" => HostQuery::PlanAction(parse(arguments)?),
        "apply_plan" => HostQuery::ApplyPlan {
            plan_id: parse::<ApplyPlan>(arguments)?.plan_id,
            destructive: false,
        },
        "apply_destructive_plan" => HostQuery::ApplyPlan {
            plan_id: parse::<ApplyPlan>(arguments)?.plan_id,
            destructive: true,
        },
        "set_throttle" => HostQuery::SetThrottle(parse(arguments)?),
        "remove_throttle" => HostQuery::RemoveThrottle {
            pid: parse::<PidInput>(arguments)?.pid,
        },
        "add_watch_rule" | "add_signal_watch_rule" => {
            let input: WatchRuleInput = parse(arguments)?;
            let signals = name == "add_signal_watch_rule";
            if signals != input.signal.is_some() {
                return Err(tool_error(
                    "INVALID_ARGUMENTS",
                    if signals {
                        "add_signal_watch_rule needs `signal`"
                    } else {
                        "add_watch_rule cannot send signals; use add_signal_watch_rule"
                    },
                ));
            }
            HostQuery::AddWatchRule(input)
        }
        "remove_watch_rule" => HostQuery::RemoveWatchRule {
            id: parse::<RuleInput>(arguments)?.id,
        },
        "enable_watch_rule" => {
            let input: EnableRuleInput = parse(arguments)?;
            HostQuery::EnableWatchRule {
                id: input.id,
                enabled: input.enabled,
            }
        }
        other => {
            return Err(tool_error(
                "UNKNOWN_TOOL",
                format!("bproc has no tool {other}"),
            ));
        }
    };
    host(updates, query).await
}

/// Ask the host and wait for its answer.
async fn host(updates: &mpsc::UnboundedSender<AssistantUpdate>, query: HostQuery) -> HostAnswer {
    let (request, answer) = HostRequest::channel(query);
    if updates.send(AssistantUpdate::Host(request)).is_err() {
        return Err(tool_error("UNAVAILABLE", "bproc is not running this turn"));
    }
    answer
        .await
        .unwrap_or_else(|_| Err(tool_error("UNAVAILABLE", "bproc did not answer")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MUTATING: &[&str] = &[
        "apply_plan",
        "apply_destructive_plan",
        "set_throttle",
        "remove_throttle",
        "add_watch_rule",
        "add_signal_watch_rule",
        "remove_watch_rule",
        "enable_watch_rule",
    ];

    #[test]
    fn signal_rules_need_their_own_tool() {
        let rule = r#"{"target":{"kind":"name","pattern":"node"},"metric":"cpu","threshold":90,"signal":"kill"}"#;
        let (updates, _requests) = mpsc::unbounded_channel();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let outcome = runtime.block_on(invoke(&updates, "bproc.add_watch_rule", rule));
        assert!(matches!(outcome, ToolOutcome::Failed { code, .. } if code == "INVALID_ARGUMENTS"));
        let outcome = runtime.block_on(invoke(
            &updates,
            "bproc.add_signal_watch_rule",
            r#"{"target":{"kind":"any"},"metric":"cpu","threshold":90}"#,
        ));
        assert!(matches!(outcome, ToolOutcome::Failed { code, .. } if code == "INVALID_ARGUMENTS"));
    }

    #[test]
    fn only_the_tools_that_change_things_mutate() {
        let tools = descriptors();
        assert!(tools.len() >= 15);
        for tool in &tools {
            assert!(tool.name.starts_with(TOOL_PREFIX), "{}", tool.name);
            let mutating = MUTATING.contains(&tool.name.trim_start_matches(TOOL_PREFIX));
            let expected = if mutating {
                ToolPolicy::Mutating
            } else {
                ToolPolicy::ReadOnly
            };
            assert_eq!(tool.policy, expected, "{}", tool.name);
            assert_eq!(tool.input_schema["type"], "object", "{}", tool.name);
        }
        let mut names: Vec<_> = tools.iter().map(|tool| tool.name.clone()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), tools.len(), "duplicate tool names");
    }

    #[tokio::test]
    async fn calls_become_host_queries() {
        let (updates, mut requests) = mpsc::unbounded_channel();
        let call = tokio::spawn(async move {
            invoke(
                &updates,
                "bproc.list_processes",
                r#"{"filter":"node","group_by":"name","limit":5}"#,
            )
            .await
        });
        let Some(AssistantUpdate::Host(request)) = requests.recv().await else {
            panic!("no host request");
        };
        assert_eq!(
            request.query,
            HostQuery::ListProcesses(ListProcesses {
                filter: Some("node".into()),
                group_by: Some(GroupBy::Name),
                limit: Some(5),
                ..ListProcesses::default()
            })
        );
        request.answer(Ok(serde_json::json!({"processes": []})));
        let ToolOutcome::Completed { content } = call.await.unwrap() else {
            panic!("failed");
        };
        assert!(content.contains("processes"));
    }

    #[tokio::test]
    async fn bad_arguments_and_unknown_tools_fail_without_asking_the_host() {
        let (updates, mut requests) = mpsc::unbounded_channel();
        let outcome = invoke(&updates, "bproc.process_detail", r#"{"pid":"x"}"#).await;
        assert!(matches!(outcome, ToolOutcome::Failed { code, .. } if code == "INVALID_ARGUMENTS"));
        let outcome = invoke(&updates, "bproc.list_processes", r#"{"bogus":1}"#).await;
        assert!(matches!(outcome, ToolOutcome::Failed { code, .. } if code == "INVALID_ARGUMENTS"));
        let outcome = invoke(&updates, "bproc.nope", "{}").await;
        assert!(matches!(outcome, ToolOutcome::Failed { code, .. } if code == "UNKNOWN_TOOL"));
        let outcome = invoke(&updates, "shell.run", "{}").await;
        assert!(matches!(outcome, ToolOutcome::Failed { code, .. } if code == "UNKNOWN_TOOL"));
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn plans_parse_and_apply_tools_say_whether_they_destroy() {
        let (updates, mut requests) = mpsc::unbounded_channel();
        let call = tokio::spawn(async move {
            invoke(
                &updates,
                "bproc.plan_action",
                r#"{"action":{"kind":"signal","signal":"term"},"filter":"bcode-git"}"#,
            )
            .await
        });
        let Some(AssistantUpdate::Host(request)) = requests.recv().await else {
            panic!("no host request");
        };
        assert_eq!(
            request.query,
            HostQuery::PlanAction(PlanAction {
                action: ActionArg::Signal {
                    signal: SignalArg::Term
                },
                pids: None,
                filter: Some("bcode-git".into()),
                include_children: false,
                confirm_large: false,
            })
        );
        request.answer(Ok(serde_json::json!({"plan_id": "p1"})));
        call.await.unwrap();

        let (updates, mut requests) = mpsc::unbounded_channel();
        let call = tokio::spawn(async move {
            invoke(
                &updates,
                "bproc.apply_destructive_plan",
                r#"{"plan_id":"p1"}"#,
            )
            .await
        });
        let Some(AssistantUpdate::Host(request)) = requests.recv().await else {
            panic!("no host request");
        };
        assert_eq!(
            request.query,
            HostQuery::ApplyPlan {
                plan_id: "p1".into(),
                destructive: true
            }
        );
        request.answer(Ok(serde_json::json!({})));
        call.await.unwrap();
        assert!(SignalArg::Kill.is_destructive());
        assert!(!SignalArg::Cont.is_destructive());
    }

    #[tokio::test]
    async fn a_host_that_went_away_is_reported() {
        let (updates, requests) = mpsc::unbounded_channel();
        drop(requests);
        let outcome = invoke(&updates, "bproc.system_overview", "{}").await;
        assert!(matches!(outcome, ToolOutcome::Failed { code, .. } if code == "UNAVAILABLE"));
    }
}
