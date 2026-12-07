//! bproc's assistant, built on bcode. See `docs/assistant.md`.
//!
//! Conversations are real bcode sessions reached through bcode's session
//! bridge ([`Attached`]): the bcode embedded in bproc by default, or an
//! installed one. bproc registers its tools there as `bproc.<tool>` and the
//! `bproc.ops` agent profile (bcode's `build` agent narrowed to those tools),
//! then answers the tool calls bcode sends. bcode decides every call's
//! permission before bproc sees it.
//!
//! The tools know nothing about bproc's process store. Each turns its
//! arguments into a [`HostQuery`] and waits for the host (the TUI) to answer
//! from its live state; see [`AssistantUpdate`].

mod attached;
pub mod diagnostics;
pub mod redact;
pub mod tools;

use std::fmt::Write as _;

use bcode_session_bridge::models::{ContextBlock, bounded_text};
use tokio::sync::oneshot;

pub use attached::{
    ActiveRuntime, AttachError, AttachOptions, Attached, AttachedEvent, Runtime, SHELL_TOOL,
    attach, embedded_available, model_choice, model_spec, profile, shutdown_embedded,
};
pub use bcode_session_bridge::BridgeEvents;
pub use bcode_session_bridge::models as bridge;
pub use bcode_session_bridge_runtime::NamedExecutable;
pub use tools::{
    ActionArg, ComparisonArg, LARGE_PLAN, ListProcesses, MAX_PLAN, Navigate, PlanAction,
    ProcessDetail, RecentEvents, SignalArg, TOOL_DEADLINE_MS, TOOL_PREFIX, ThrottleInput,
    ToolError, TopConsumers, TrafficArg, WatchActionArg, WatchRuleInput, WatchTargetArg,
    descriptors, invoke, tool_error,
};

/// bproc's application id in bcode: the origin of its sessions and the
/// namespace of its tools and agent profile.
pub const APP_ID: &str = "bproc";
/// The agent profile bproc's conversations use.
pub const PROFILE_ID: &str = "bproc.ops";

/// Errors from the assistant connection.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AssistantError {
    /// bcode rejected a request; `code` is its stable error code.
    #[error("{message}")]
    Bcode {
        /// Stable code (`agent_profile_unavailable`, `bcode_unavailable`, ...).
        code: String,
        /// What bcode said.
        message: String,
    },
}

impl From<bcode_session_bridge::BridgeClientError> for AssistantError {
    fn from(error: bcode_session_bridge::BridgeClientError) -> Self {
        match error {
            bcode_session_bridge::BridgeClientError::Bridge(error) => Self::Bcode {
                code: error.code,
                message: error.message,
            },
            other => Self::Bcode {
                code: "bcode_unavailable".to_string(),
                message: other.to_string(),
            },
        }
    }
}

/// What a running tool call needs from the host.
#[derive(Debug)]
pub enum AssistantUpdate {
    /// Live data, or a navigation in the UI; the tool waits for the answer.
    Host(HostRequest),
}

/// What the assistant asks of the host's live state.
#[derive(Debug, Clone, PartialEq)]
pub enum HostQuery {
    /// CPU, memory, swap, load, tasks, uptime, and data caveats.
    SystemOverview,
    /// Processes matching a filter.
    ListProcesses(ListProcesses),
    /// Heaviest processes by a metric, averaged over recent history.
    TopConsumers(TopConsumers),
    /// One process in depth.
    ProcessDetail(ProcessDetail),
    /// Ancestors and descendants of a process.
    ProcessTree {
        /// The process.
        pid: i32,
    },
    /// Spawns, exits, and alerts.
    RecentEvents(RecentEvents),
    /// Watch rules.
    ListWatches,
    /// Bandwidth limits in force.
    ListThrottles,
    /// Whether a filter parses, and how many processes it matches.
    ValidateFilter {
        /// The filter.
        query: String,
    },
    /// What the user is looking at.
    Screen,
    /// Move the UI.
    Navigate(Navigate),
    /// Resolve and freeze an action's targets.
    PlanAction(PlanAction),
    /// Apply a frozen plan (the user approved it in bcode).
    ApplyPlan {
        /// From `PlanAction`'s answer.
        plan_id: String,
        /// Called as `apply_destructive_plan`.
        destructive: bool,
    },
    /// Limit a process's bandwidth.
    SetThrottle(ThrottleInput),
    /// Remove a process's bandwidth limit.
    RemoveThrottle {
        /// The process.
        pid: i32,
    },
    /// Add a watch rule (`signal` is set only by `add_signal_watch_rule`).
    AddWatchRule(WatchRuleInput),
    /// Delete a watch rule.
    RemoveWatchRule {
        /// The rule.
        id: u64,
    },
    /// Turn a watch rule on or off.
    EnableWatchRule {
        /// The rule.
        id: u64,
        /// On or off.
        enabled: bool,
    },
}

/// The host's answer: JSON the model reads, or why not.
pub type HostAnswer = Result<serde_json::Value, ToolError>;

/// A pending host request. Dropping it answers "unavailable".
#[derive(Debug)]
pub struct HostRequest {
    /// What is requested.
    pub query: HostQuery,
    reply: oneshot::Sender<HostAnswer>,
}

impl HostRequest {
    /// A request and the receiver its answer arrives on.
    #[must_use]
    pub fn channel(query: HostQuery) -> (Self, oneshot::Receiver<HostAnswer>) {
        let (reply, answer) = oneshot::channel();
        (Self { query, reply }, answer)
    }

    /// Answer the request.
    pub fn answer(self, answer: HostAnswer) {
        // The call may have been cancelled meanwhile; nothing to do then.
        let _ = self.reply.send(answer);
    }
}

/// Label of the context block describing where the user is.
pub const SCREEN_BLOCK: &str = "bproc screen";
/// Label of the context block holding the selected process's command line.
pub const SELECTION_BLOCK: &str = "bproc selection";
/// Bytes of the screen block (stored with the message).
const MAX_SCREEN_BLOCK: usize = 4 * 1024;
/// Bytes of the selection block (this turn only). Both blocks and their
/// labels stay within bcode's 16 KiB of context per message.
const MAX_SELECTION_BLOCK: usize = 8 * 1024;

/// What the assistant knows about where the user is, sent with each turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnContext {
    /// One line per fact about the screen and the machine (no secrets).
    pub screen: Vec<String>,
    /// The selected process's details, for this turn only (its command line
    /// may hold secrets the user would not keep in history).
    pub selection: Option<String>,
}

impl TurnContext {
    /// The context blocks sent with a message, each cut to bcode's bounds.
    #[must_use]
    pub fn blocks(&self) -> Vec<ContextBlock> {
        let mut screen = String::new();
        for line in &self.screen {
            let _ = writeln!(screen, "* {line}");
        }
        let mut blocks = vec![ContextBlock {
            label: SCREEN_BLOCK.to_string(),
            text: bounded_text(screen.trim_end(), MAX_SCREEN_BLOCK),
            request_only: false,
        }];
        if let Some(selection) = self.selection.as_deref().map(str::trim)
            && !selection.is_empty()
        {
            blocks.push(ContextBlock {
                label: SELECTION_BLOCK.to_string(),
                text: bounded_text(selection, MAX_SELECTION_BLOCK),
                request_only: true,
            });
        }
        blocks
    }
}

/// The assistant's standing instructions, naming its tools with `prefix`.
#[must_use]
pub fn instructions(prefix: &str) -> String {
    let p = prefix;
    format!(
        "You are the assistant inside bproc, a terminal process and network monitor. Answer \
         questions about what is running on the user's machine and why it behaves as it does, \
         and help them use bproc.\n\n\
         Rules:\n\
         * Ground every claim in the tools; never guess process names, PIDs, or numbers.\n\
         * Start broad questions (\"why is my computer slow?\") with {p}system_overview and \
         {p}top_consumers, which averages recent history instead of one noisy sample; then \
         drill in with {p}list_processes (group_by=name shows apps made of many processes), \
         {p}process_detail, {p}process_tree, and {p}recent_events.\n\
         * Slowness usually comes from CPU saturation (load above the core count), memory \
         pressure (little available memory, growing swap), disk I/O, a runaway or restarting \
         process, or thermal throttling. {p}system_diagnostics runs the operating system's own \
         read-only probes for pressure, swap activity, I/O, and thermal state.\n\
         * {p}list_processes takes bproc's filter language; check unusual filters with \
         {p}validate_filter first.\n\
         * Processes are identified by pid and start_time; a pid alone may be reused.\n\
         * {p}set_filter, {p}select_process, {p}open_detail, {p}set_sort and \
         {p}switch_screen show the user what you found in bproc itself; use them when it \
         helps them see it.\n\
         * To signal, renice, or pin processes: call {p}plan_action (pids or a filter; check \
         the filter with {p}validate_filter or {p}list_processes first), tell the user which \
         processes it froze, then call the apply tool it names with the plan_id. The user is \
         asked to approve; a refusal is final for that plan, so do not retry it. Prefer `term` \
         over `kill`; offer `kill` only for processes still running after `term`. Never target \
         system processes the user did not name.\n\
         * {p}set_throttle limits a process's bandwidth; {p}add_watch_rule alerts on a \
         condition (\"tell me if node goes above 80% CPU\"), {p}add_signal_watch_rule acts \
         on it. Look up pids and rule ids first; these ask the user too.\n\
         * Each message carries a short summary of the screen; it may be stale, so re-read \
         with the tools before relying on numbers.\n\
         * Keep answers short and concrete: name the culprits, the numbers, and what to do.\n"
    )
}

/// The first line of `text`, cut to `max` characters.
#[must_use]
pub fn first_line(text: &str, max: usize) -> String {
    let line = text.trim().lines().next().unwrap_or("").trim();
    if line.chars().count() > max {
        let mut cut: String = line.chars().take(max).collect();
        cut.push('…');
        cut
    } else {
        line.to_string()
    }
}

/// A one-line description of a tool call for its card. `name` may carry the
/// `bproc.` prefix; `arguments` is the call's JSON text.
#[must_use]
pub fn call_summary(name: &str, arguments: &str) -> String {
    let Ok(arguments) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return String::new();
    };
    let field = |key: &str| {
        arguments.get(key).and_then(|value| match value {
            serde_json::Value::String(text) => Some(text.clone()),
            serde_json::Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
    };
    let text = match name.strip_prefix(TOOL_PREFIX).unwrap_or(name) {
        "list_processes" | "validate_filter" | "set_filter" => {
            let mut text = field("filter")
                .or_else(|| field("query"))
                .unwrap_or_else(|| "all".to_string());
            if let Some(group) = field("group_by") {
                let _ = write!(text, " by {group}");
            }
            text
        }
        "top_consumers" => format!(
            "{} over {}s",
            field("metric").unwrap_or_else(|| "cpu".to_string()),
            field("window_secs").unwrap_or_else(|| "60".to_string())
        ),
        "process_detail" | "process_tree" | "select_process" | "open_detail" => field("pid")
            .map(|pid| format!("PID {pid}"))
            .unwrap_or_default(),
        "system_diagnostics" => field("probe").unwrap_or_default(),
        "plan_action" => {
            let action = arguments.get("action");
            let what = action
                .and_then(|a| {
                    a.get("signal")
                        .or_else(|| a.get("nice"))
                        .or_else(|| a.get("cpus"))
                })
                .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
                .unwrap_or_default();
            let kind = action
                .and_then(|a| a.get("kind"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("action");
            let targets = field("filter").unwrap_or_else(|| {
                arguments
                    .get("pids")
                    .map(|pids| format!("PIDs {pids}"))
                    .unwrap_or_default()
            });
            format!("{kind} {what} → {targets}")
        }
        "apply_plan" | "apply_destructive_plan" => field("plan_id").unwrap_or_default(),
        "set_throttle" => {
            let rate = |key: &str| {
                arguments
                    .get(key)
                    .and_then(serde_json::Value::as_u64)
                    .map(|bytes| format!("{:.1} KB/s", bytes as f64 / 1024.0))
            };
            let mut text = field("pid")
                .map(|pid| format!("PID {pid}"))
                .unwrap_or_default();
            if let Some(down) = rate("download_bytes_per_sec") {
                let _ = write!(text, " ↓{down}");
            }
            if let Some(up) = rate("upload_bytes_per_sec") {
                let _ = write!(text, " ↑{up}");
            }
            text
        }
        "remove_throttle" => field("pid")
            .map(|pid| format!("PID {pid}"))
            .unwrap_or_default(),
        "add_watch_rule" | "add_signal_watch_rule" => {
            let target = arguments.get("target").map_or_else(String::new, |target| {
                ["pattern", "text", "user", "pid"]
                    .iter()
                    .find_map(|key| target.get(*key))
                    .map_or_else(
                        || "any process".to_string(),
                        |v| v.as_str().map_or_else(|| v.to_string(), str::to_string),
                    )
            });
            let mut text = format!(
                "{target}: {} {} {}",
                field("metric").unwrap_or_default(),
                field("comparison").unwrap_or_else(|| "above".into()),
                field("threshold").unwrap_or_default()
            );
            if let Some(signal) = field("signal") {
                let _ = write!(text, " → {signal}");
            }
            text
        }
        "remove_watch_rule" | "enable_watch_rule" => field("id")
            .map(|id| format!("rule {id}"))
            .unwrap_or_default(),
        _ => arguments
            .as_object()
            .map(|map| {
                map.iter()
                    .map(|(key, value)| match value {
                        serde_json::Value::String(text) => format!("{key}={text}"),
                        other => format!("{key}={other}"),
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default(),
    };
    first_line(&text, 100)
}

/// A one-line description of a tool's result: a count for JSON lists (or
/// objects holding one), the first line of anything else.
#[must_use]
pub fn result_summary(output: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(output) else {
        return first_line(output, 100);
    };
    let count = |items: &[serde_json::Value], one: &str, many: &str| match items.len() {
        1 => format!("1 {one}"),
        count => format!("{count} {many}"),
    };
    match &value {
        serde_json::Value::Array(items) => count(items, "item", "items"),
        serde_json::Value::Object(map) => {
            for (key, one, many) in [
                ("processes", "process", "processes"),
                ("groups", "group", "groups"),
                ("events", "event", "events"),
                ("rules", "rule", "rules"),
                ("throttles", "limit", "limits"),
            ] {
                if let Some(serde_json::Value::Array(items)) = map.get(key) {
                    return count(items, one, many);
                }
            }
            for key in ["done", "error", "message", "summary", "name"] {
                if let Some(serde_json::Value::String(text)) = map.get(key) {
                    return first_line(text, 100);
                }
            }
            String::new()
        }
        other => first_line(&other.to_string(), 100),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_store_the_screen_and_keep_the_selection_to_one_turn() {
        let context = TurnContext {
            screen: vec!["Screen: Processes".into(), "Filter: node".into()],
            selection: Some("node --token=abc server.js".into()),
        };
        let blocks = context.blocks();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].label, SCREEN_BLOCK);
        assert!(!blocks[0].request_only);
        assert!(blocks[0].text.contains("* Filter: node"));
        assert!(!blocks[0].text.contains("token"));
        assert!(blocks[1].request_only);
        assert_eq!(TurnContext::default().blocks().len(), 1);
    }

    #[test]
    fn blocks_fit_bcodes_bounds() {
        let context = TurnContext {
            screen: (0..5000).map(|n| format!("line {n}")).collect(),
            selection: Some("x".repeat(100 * 1024)),
        };
        let total: usize = context
            .blocks()
            .iter()
            .map(|block| block.label.len() + block.text.len())
            .sum();
        assert!(total <= 16 * 1024, "{total}");
    }

    #[test]
    fn instructions_name_the_tools_as_bcode_offers_them() {
        let text = instructions(TOOL_PREFIX);
        assert!(text.contains("bproc.top_consumers"));
        assert!(!instructions("").contains("bproc.top_consumers"));
    }

    #[test]
    fn call_summaries_pick_the_interesting_argument() {
        assert_eq!(
            call_summary(
                "bproc.list_processes",
                r#"{"filter":"cpu>5","group_by":"name"}"#
            ),
            "cpu>5 by name"
        );
        assert_eq!(
            call_summary("bproc.process_detail", r#"{"pid":42}"#),
            "PID 42"
        );
        assert_eq!(
            call_summary("bproc.top_consumers", r#"{"metric":"mem"}"#),
            "mem over 60s"
        );
        assert_eq!(call_summary("bproc.list_processes", "{}"), "all");
    }

    #[test]
    fn result_summaries_count_lists() {
        assert_eq!(result_summary(r#"{"processes":[1,2,3]}"#), "3 processes");
        assert_eq!(result_summary(r#"{"processes":[1]}"#), "1 process");
        assert_eq!(result_summary(r#"{"groups":[1,2]}"#), "2 groups");
        assert_eq!(result_summary(r#"{"done":"Filter set"}"#), "Filter set");
        assert_eq!(result_summary("plain\nmore"), "plain");
    }
}
