//! Watch-rule tools: the assistant edits the explorer's rules the same way
//! the Watches screen does, and they are saved the same way.

use bproc_assistant::{
    ComparisonArg, HostAnswer, WatchActionArg, WatchRuleInput, WatchTargetArg, tool_error,
};
use serde_json::json;

use crate::procs::watch::{Comparison, WatchAction, WatchMetric, WatchRule, WatchTarget};
use crate::ui::explorer::{ExplorerState, UiRequest};

/// Add the rule `input` describes.
pub fn add(explorer: &mut ExplorerState, input: WatchRuleInput) -> HostAnswer {
    let metric = WatchMetric::from_key(&input.metric).ok_or_else(|| {
        let keys: Vec<&str> = WatchMetric::ALL.iter().map(|m| m.key()).collect();
        tool_error(
            "INVALID_ARGUMENTS",
            format!(
                "Unknown metric {}; use one of {}",
                input.metric,
                keys.join(", ")
            ),
        )
    })?;
    let target = match input.target {
        WatchTargetArg::Any => WatchTarget::Any,
        WatchTargetArg::Name { pattern } => WatchTarget::Name(pattern),
        WatchTargetArg::Command { text } => WatchTarget::Command(text),
        WatchTargetArg::User { user } => WatchTarget::User(user),
        WatchTargetArg::Process { pid } => {
            let row = explorer
                .store
                .by_pid(pid)
                .filter(|row| !row.is_ghost())
                .ok_or_else(|| {
                    tool_error("NOT_FOUND", format!("No running process has PID {pid}"))
                })?;
            WatchTarget::Process {
                key: row.key(),
                name: row.name().to_string(),
            }
        }
    };
    if let WatchTarget::Name(text) | WatchTarget::Command(text) | WatchTarget::User(text) = &target
        && text.trim().is_empty()
    {
        return Err(tool_error("INVALID_ARGUMENTS", "The target text is empty"));
    }
    if !metric.is_event() && !input.threshold.is_finite() {
        return Err(tool_error(
            "INVALID_ARGUMENTS",
            "threshold must be a number",
        ));
    }
    let comparison = match input.comparison {
        ComparisonArg::Above => Comparison::Above,
        ComparisonArg::Below => Comparison::Below,
    };
    let action = match (input.signal, input.action) {
        (Some(signal), _) => WatchAction::Signal(super::plans::signal(signal)),
        (None, WatchActionArg::Notify) => WatchAction::Notify,
        (None, WatchActionArg::Log) => WatchAction::Log,
    };
    let id = explorer.watch.next_id();
    let name = input
        .name
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("{} {}", target_label(&target), metric.short_label()));
    let mut rule =
        WatchRule::new(id, name, target, metric, comparison, input.threshold).with_action(action);
    if let Some(secs) = input.sustain_secs {
        rule = rule.with_sustain(secs);
    }
    if let Some(secs) = input.cooldown_secs {
        rule = rule.with_cooldown(secs);
    }
    let describe = rule.describe();
    let name = rule.name.clone();
    explorer.watch.upsert(rule);
    explorer.request(UiRequest::SaveSettings);
    explorer.flash(format!("Assistant added watch rule “{name}”"));
    Ok(
        json!({ "id": id, "name": name, "rule": describe, "summary": format!("Added rule {id}: {describe}") }),
    )
}

fn target_label(target: &WatchTarget) -> String {
    match target {
        WatchTarget::Process { name, .. } | WatchTarget::Name(name) => name.clone(),
        WatchTarget::Command(text) => format!("“{text}”"),
        WatchTarget::User(user) => format!("user {user}"),
        WatchTarget::Any => "any".into(),
    }
}

/// Delete rule `id`.
pub fn remove(explorer: &mut ExplorerState, id: u64) -> HostAnswer {
    let rule = explorer
        .watch
        .remove(id)
        .ok_or_else(|| tool_error("NOT_FOUND", format!("No watch rule {id}")))?;
    let max = explorer.watch.rules.len().saturating_sub(1);
    explorer.watches_view.selected = explorer.watches_view.selected.min(max);
    explorer.request(UiRequest::SaveSettings);
    explorer.flash(format!("Assistant deleted watch rule “{}”", rule.name));
    Ok(json!({ "summary": format!("Deleted rule {id} ({})", rule.name) }))
}

/// Turn rule `id` on or off.
pub fn enable(explorer: &mut ExplorerState, id: u64, enabled: bool) -> HostAnswer {
    let rule = explorer
        .watch
        .rule(id)
        .ok_or_else(|| tool_error("NOT_FOUND", format!("No watch rule {id}")))?;
    let name = rule.name.clone();
    if rule.enabled != enabled {
        // Through the engine so the rule's alert state restarts.
        explorer.watch.toggle(id);
        explorer.request(UiRequest::SaveSettings);
        explorer.flash(format!(
            "Assistant {} watch rule “{name}”",
            if enabled { "enabled" } else { "disabled" }
        ));
    }
    Ok(json!({
        "summary": format!("Rule {id} ({name}) is {}", if enabled { "on" } else { "off" })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::explorer::table::fixtures::{entry, state_with};

    fn input(json: &str) -> WatchRuleInput {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn rules_are_added_saved_toggled_and_removed() {
        let mut explorer = state_with(vec![entry(42, "node", "node server.js", 1.0, 1 << 20)]);
        let answer = add(
            &mut explorer,
            input(r#"{"target":{"kind":"name","pattern":"node"},"metric":"cpu","threshold":80}"#),
        )
        .unwrap();
        let id = answer["id"].as_u64().unwrap();
        let rule = explorer.watch.rule(id).unwrap();
        assert_eq!(rule.metric, WatchMetric::CpuPercent);
        assert_eq!(rule.action, WatchAction::Notify);
        assert!(explorer.take_requests().contains(&UiRequest::SaveSettings));

        enable(&mut explorer, id, false).unwrap();
        assert!(!explorer.watch.rule(id).unwrap().enabled);
        remove(&mut explorer, id).unwrap();
        assert!(explorer.watch.rule(id).is_none());
        assert_eq!(remove(&mut explorer, id).unwrap_err().code, "NOT_FOUND");
    }

    #[test]
    fn signal_rules_and_bad_input() {
        let mut explorer = state_with(vec![entry(42, "node", "node", 1.0, 1 << 20)]);
        let answer = add(
            &mut explorer,
            input(r#"{"target":{"kind":"process","pid":42},"metric":"rss","threshold":1e9,"signal":"term"}"#),
        )
        .unwrap();
        let rule = explorer.watch.rule(answer["id"].as_u64().unwrap()).unwrap();
        assert!(matches!(rule.action, WatchAction::Signal(_)));
        assert!(matches!(rule.target, WatchTarget::Process { .. }));
        let bad = add(
            &mut explorer,
            input(r#"{"target":{"kind":"any"},"metric":"bogus","threshold":1}"#),
        );
        assert_eq!(bad.unwrap_err().code, "INVALID_ARGUMENTS");
    }
}
