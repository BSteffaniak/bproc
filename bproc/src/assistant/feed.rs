//! bcode session snapshots as the assistant panel shows them.
use bproc_assistant::bridge::{
    PendingPermission, SessionView, ToolCallStatus, TurnOutcome, ViewItem, ViewItemKind,
};
use bproc_assistant::{TOOL_PREFIX, call_summary, first_line, result_summary};

use crate::ui::explorer::assistant::{AssistantPanel, Entry, EntryKind, Question, ToolState};

/// How the host describes a permission card: title, detail, and whether it
/// is destructive (`None` for the generic card).
pub type Describe<'a> = dyn Fn(&PendingPermission) -> Option<(String, String, bool)> + 'a;

/// Replace the panel's transcript and live state with `view`'s.
pub fn apply(panel: &mut AssistantPanel, view: &SessionView, describe: &Describe<'_>) {
    panel.entries = view.items.iter().filter_map(entry).collect();
    if view.turn_active
        && let Some(thinking) = view.thinking.as_deref().filter(|t| !t.trim().is_empty())
    {
        let last = thinking.trim().lines().last().unwrap_or_default();
        panel.entries.push(Entry::new(EntryKind::Thinking, last));
    }
    if let Some(error) = &view.error {
        panel
            .entries
            .push(Entry::new(EntryKind::Error, error.clone()));
    } else if !view.turn_active
        && let Some(last) = &view.last_turn
        && let Some(entry) = outcome_entry(last.outcome, last.message.as_deref())
    {
        panel.entries.push(entry);
    }
    panel.busy = view.turn_active;
    panel.cancelling = view.turn_active && view.cancelling;
    panel.question = view.pending_permissions.first().map(|permission| {
        if let Some((title, detail, destructive)) = describe(permission) {
            return Question {
                id: permission.permission_id.clone(),
                title,
                detail,
                destructive,
            };
        }
        let tool = permission
            .tool_name
            .strip_prefix(TOOL_PREFIX)
            .unwrap_or(&permission.tool_name);
        Question {
            id: permission.permission_id.clone(),
            title: permission
                .title
                .clone()
                .unwrap_or_else(|| format!("Allow {tool}?")),
            detail: {
                let summary = call_summary(&permission.tool_name, &permission.arguments);
                if summary.is_empty() {
                    permission.arguments.clone()
                } else {
                    summary
                }
            },
            // A tool bproc cannot describe may still be destructive.
            destructive: matches!(tool, "apply_destructive_plan" | "add_signal_watch_rule"),
        }
    });
    panel.model = view.model.clone();
    panel.usage = (view.usage.tokens > 0).then(|| match view.usage.cost_usd {
        Some(cost) => format!("{} tok · ${cost:.2}", tokens(view.usage.tokens)),
        None => format!("{} tok", tokens(view.usage.tokens)),
    });
}

fn tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// How a finished turn that did not complete is shown.
pub(super) fn outcome_entry(outcome: TurnOutcome, message: Option<&str>) -> Option<Entry> {
    let message = message.map(str::trim).filter(|m| !m.is_empty());
    let (kind, what) = match outcome {
        TurnOutcome::Completed => return None,
        TurnOutcome::Cancelled => (EntryKind::Notice, "Stopped"),
        TurnOutcome::Failed => (EntryKind::Error, "The turn failed"),
        TurnOutcome::TimedOut => (EntryKind::Error, "The model stopped answering"),
        TurnOutcome::ToolRoundLimit => (
            EntryKind::Error,
            "Stopped after too many tool rounds; ask it to continue",
        ),
        TurnOutcome::ProviderUnavailable => (
            EntryKind::Error,
            "No model provider is available: set one up with `bcode auth login` (or bcode's config)",
        ),
        TurnOutcome::Other => (EntryKind::Error, "The turn ended unexpectedly"),
    };
    Some(Entry::new(
        kind,
        match message {
            Some(message) => format!("{what}: {message}"),
            None => format!("{what}."),
        },
    ))
}

pub(super) fn entry(item: &ViewItem) -> Option<Entry> {
    match item.kind {
        ViewItemKind::User => Some(Entry::new(EntryKind::User, item.text.trim())),
        ViewItemKind::Assistant if !item.text.trim().is_empty() => {
            Some(Entry::new(EntryKind::Assistant, item.text.clone()))
        }
        ViewItemKind::Tool => {
            let tool = item.tool.as_ref()?;
            let name = tool.name.strip_prefix(TOOL_PREFIX).unwrap_or(&tool.name);
            let summary = tool
                .arguments
                .as_deref()
                .map(|arguments| call_summary(&tool.name, arguments))
                .unwrap_or_default();
            let state = match tool.status {
                ToolCallStatus::Requested | ToolCallStatus::Running | ToolCallStatus::Waiting => {
                    ToolState::Running
                }
                ToolCallStatus::Finished if !tool.is_error => ToolState::Done,
                ToolCallStatus::Cancelled => ToolState::Failed,
                _ => ToolState::Failed,
            };
            let detail = tool.result.as_deref().map(|result| {
                if tool.is_error {
                    first_line(result, 100)
                } else {
                    result_summary(result)
                }
            });
            let text = if summary.is_empty() {
                name.to_string()
            } else {
                format!("{name} {summary}")
            };
            Some(Entry {
                kind: EntryKind::Tool(state),
                text,
                detail,
            })
        }
        // Permission questions show as the card; reasoning streams in
        // `thinking` while it lasts.
        ViewItemKind::Permission | ViewItemKind::Reasoning | ViewItemKind::Assistant => None,
        ViewItemKind::Interaction | ViewItemKind::Notice | ViewItemKind::Other => {
            (!item.text.trim().is_empty()).then(|| Entry::new(EntryKind::Notice, item.text.trim()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bproc_assistant::bridge::{LastTurn, PendingPermission, ToolCallView, Usage};

    fn item(kind: ViewItemKind, text: &str) -> ViewItem {
        ViewItem {
            id: text.into(),
            kind,
            text: text.into(),
            sequence: None,
            streaming: false,
            tool: None,
            request_id: None,
        }
    }

    fn view(items: Vec<ViewItem>) -> SessionView {
        SessionView {
            session_id: "s".into(),
            title: None,
            items,
            has_older: false,
            pending_permissions: Vec::new(),
            turn_active: false,
            cancelling: false,
            thinking: None,
            agent: None,
            model: Some("model-x".into()),
            client_count: 1,
            usage: Usage {
                tokens: 12_345,
                cost_usd: Some(0.031),
            },
            error: None,
            last_turn: None,
        }
    }

    #[test]
    fn transcripts_show_messages_and_tool_cards() {
        let mut tool = item(ViewItemKind::Tool, "");
        tool.tool = Some(ToolCallView {
            tool_call_id: "c".into(),
            name: "bproc.list_processes".into(),
            status: ToolCallStatus::Finished,
            arguments: Some(r#"{"filter":"node"}"#.into()),
            result: Some(r#"{"processes":[1,2]}"#.into()),
            is_error: false,
        });
        let mut panel = AssistantPanel::default();
        apply(
            &mut panel,
            &view(vec![
                item(ViewItemKind::User, "what is slow?"),
                item(ViewItemKind::Reasoning, "hmm"),
                tool,
                item(ViewItemKind::Assistant, "Chrome."),
            ]),
            &|_| None,
        );
        assert_eq!(panel.entries.len(), 3);
        assert_eq!(panel.entries[1].kind, EntryKind::Tool(ToolState::Done));
        assert_eq!(panel.entries[1].text, "list_processes node");
        assert_eq!(panel.entries[1].detail.as_deref(), Some("2 processes"));
        assert_eq!(panel.model.as_deref(), Some("model-x"));
        assert_eq!(panel.usage.as_deref(), Some("12.3k tok · $0.03"));
        assert!(!panel.busy);
    }

    #[test]
    fn failures_and_questions_surface() {
        let mut snapshot = view(vec![item(ViewItemKind::User, "hi")]);
        snapshot.last_turn = Some(LastTurn {
            outcome: TurnOutcome::ProviderUnavailable,
            message: None,
        });
        snapshot.pending_permissions = vec![PendingPermission {
            permission_id: "p".into(),
            session_id: None,
            tool_name: "bproc.set_filter".into(),
            arguments: r#"{"query":"node"}"#.into(),
            title: None,
        }];
        let mut panel = AssistantPanel::default();
        apply(&mut panel, &snapshot, &|_| None);
        assert_eq!(panel.entries.last().unwrap().kind, EntryKind::Error);
        assert!(
            panel
                .entries
                .last()
                .unwrap()
                .text
                .contains("bcode auth login")
        );
        let question = panel.question.unwrap();
        assert_eq!(question.title, "Allow set_filter?");
        assert_eq!(question.detail, "node");
    }

    #[test]
    fn running_turns_show_their_latest_thought() {
        let mut snapshot = view(vec![item(ViewItemKind::User, "hi")]);
        snapshot.turn_active = true;
        snapshot.thinking = Some("first\nchecking memory".into());
        let mut panel = AssistantPanel::default();
        apply(&mut panel, &snapshot, &|_| None);
        assert!(panel.busy);
        assert_eq!(panel.entries.last().unwrap().text, "checking memory");
    }
}
