//! `bproc ask`: one question, answered on stdout, without the TUI.
//!
//! A headless [`ExplorerState`] fed by the process collector stands in for
//! the TUI, so every read-only tool answers exactly as it does there.
//! Navigation, bandwidth-limit and watch-rule tools need the TUI and say
//! so. Process actions (plans) work, but every permission bcode asks is
//! refused unless `--yes`, and with `--yes` each is asked on the terminal.

use std::collections::{HashMap, HashSet};
use std::io::{IsTerminal, Write as _};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use bproc_assistant::bridge::{PendingPermission, SessionView, ToolCallStatus, ViewItemKind};
use bproc_assistant::{
    AssistantUpdate, AttachedEvent, HostQuery, HostRequest, TOOL_PREFIX, TurnContext, call_summary,
    tool_error,
};
use tokio::sync::mpsc;

use crate::config::Config;
use crate::procs::ProcessKey;
use crate::ui::explorer::ExplorerState;
use crate::ui::explorer::assistant::EntryKind;

use super::{STOP_WAIT, SURVIVOR_WAIT, feed, host, plans};

/// Arguments of `bproc ask`.
#[derive(clap::Args, Debug, Clone, PartialEq)]
pub struct AskArgs {
    /// The question, e.g. "what is making my computer slow?"
    #[arg(required = true, value_name = "QUESTION")]
    pub question: Vec<String>,
    /// Let the assistant act (signal, renice) after you approve each action
    /// on the terminal; without it every action is refused
    #[arg(long, short)]
    pub yes: bool,
    /// Seconds of history to collect before asking, so averages mean something
    #[arg(long, value_name = "DURATION", default_value = "3s", value_parser = crate::cli::parse_duration)]
    pub settle: Duration,
    /// Model, as provider/model (default: the config's, else bcode's)
    #[arg(long, short, value_name = "MODEL")]
    pub model: Option<String>,
}

/// Sampling interval while the question is answered.
const INTERVAL: Duration = Duration::from_secs(1);

const HEADLESS_NOTE: &str = "This is `bproc ask`, a one-shot question from the command line: \
    there is no bproc screen, so navigation, set_throttle and watch-rule tools are unavailable; \
    answer in plain text for a terminal.";

/// Answer `args.question` on stdout.
pub async fn run(args: AskArgs) -> Result<()> {
    let config = Config::load().unwrap_or_default();
    let settings = config.assistant.clone();
    if !settings.enabled {
        bail!(
            "the assistant is turned off (\"assistant\": {{\"enabled\": false}} in bproc's config)"
        );
    }
    let root = host::is_root();
    if root && !settings.allow_root {
        bail!("the assistant is off while bproc runs as root (\"allow_root\" in bproc's config)");
    }
    if root {
        eprintln!("⚠ bproc runs as root, and so does the assistant");
    }

    let mut explorer = ExplorerState::new(config.explorer.clone(), config.watch_rules.clone());
    // Under `sudo bproc ask` the samples come from the privileged helper.
    let (collector, mut snapshots) = crate::procs::collector::spawn_with(
        Box::new(crate::privileged::ops::process::RoutedSampler::new()),
        INTERVAL,
    );
    let samples = (args.settle.as_millis() / INTERVAL.as_millis()).max(1) + 1;
    for _ in 0..samples {
        let snapshot = snapshots
            .recv()
            .await
            .ok_or_else(|| anyhow!("process collector stopped"))?;
        explorer.apply_snapshot(snapshot);
        // Headless: watch-rule alerts and their actions are not run here.
        explorer.take_requests();
    }

    let (options, runtime) = super::attach_options(&settings);
    let (attached, events) = bproc_assistant::attach(options, runtime)
        .await
        .map_err(|error| anyhow!("{error}"))?;
    attached
        .register()
        .await
        .map_err(|error| anyhow!("{error}"))?;
    let (sink, mut receiver) = mpsc::unbounded_channel();
    let serving = attached.clone();
    tokio::spawn(async move { serving.serve(events, sink).await });

    let directory = std::env::current_dir()
        .ok()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| "/".into());
    let session = attached
        .create_conversation(&directory)
        .await
        .map_err(|error| anyhow!("{error}"))?;
    let observation = attached
        .observe(&session.id)
        .await
        .map_err(|error| anyhow!("{error}"))?;
    let context = TurnContext {
        screen: std::iter::once(HEADLESS_NOTE.to_string())
            // Skip the "Screen: …" line; there is no screen.
            .chain(host::context_lines(&explorer).into_iter().skip(1))
            .collect(),
        selection: None,
    };
    attached
        .submit(
            &session.id,
            &args.question.join(" "),
            context.blocks(),
            args.model.as_deref().or(settings.model.as_deref()),
        )
        .await
        .map_err(|error| anyhow!("{error}"))?;

    let env_throttles = HashMap::new();
    let mut state = Turn {
        printed: HashSet::new(),
        answered: HashSet::new(),
        seen_active: false,
        plans: plans::Plans::default(),
    };
    let result = loop {
        let event = tokio::select! {
            event = receiver.recv() => event,
            snapshot = snapshots.recv() => {
                if let Some(snapshot) = snapshot {
                    explorer.apply_snapshot(snapshot);
                    explorer.take_requests();
                }
                continue;
            }
            _ = tokio::signal::ctrl_c() => {
                let _ = attached.cancel_turn(&session.id).await;
                break Err(anyhow!("interrupted"));
            }
        };
        let Some(event) = event else {
            break Err(anyhow!("the connection to bcode closed"));
        };
        match event {
            AttachedEvent::Observation {
                observation_id,
                view,
            } if observation_id == observation => {
                for permission in &view.pending_permissions {
                    if state.answered.insert(permission.permission_id.clone()) {
                        let (allow, note) = decide(permission, args.yes, &state.plans).await;
                        if let Some(note) = note {
                            eprintln!("{note}");
                        }
                        if let Err(error) = attached
                            .resolve_permission(&permission.permission_id, allow, false)
                            .await
                        {
                            eprintln!("Could not answer bcode's question: {error}");
                        }
                    }
                }
                if state.show(&view) {
                    break match &view.error {
                        Some(error) => Err(anyhow!("{error}")),
                        None => Ok(()),
                    };
                }
            }
            AttachedEvent::Tool(AssistantUpdate::Host(request)) => {
                let env = host::HostEnv {
                    settings: &settings,
                    throttles: &env_throttles,
                };
                answer(request, &mut explorer, &env, &mut state.plans).await;
                explorer.take_requests();
            }
            AttachedEvent::Closed => break Err(anyhow!("the connection to bcode closed")),
            _ => {}
        }
    };
    drop(collector);
    attached.close().await;
    bproc_assistant::shutdown_embedded(STOP_WAIT).await;
    result
}

/// What has been shown of the turn.
struct Turn {
    printed: HashSet<String>,
    answered: HashSet<String>,
    seen_active: bool,
    plans: plans::Plans,
}

impl Turn {
    /// Print finished items not printed yet; `true` once the turn is over.
    fn show(&mut self, view: &SessionView) -> bool {
        self.seen_active |= view.turn_active;
        let over = !view.turn_active
            && (self.seen_active || view.last_turn.is_some() || view.error.is_some());
        for item in &view.items {
            if item.kind == ViewItemKind::User || self.printed.contains(&item.id) {
                continue;
            }
            let finished = match &item.tool {
                Some(tool) => !matches!(
                    tool.status,
                    ToolCallStatus::Requested | ToolCallStatus::Running | ToolCallStatus::Waiting
                ),
                None => !item.streaming || over,
            };
            if !finished {
                continue;
            }
            self.printed.insert(item.id.clone());
            let Some(entry) = feed::entry(item) else {
                continue;
            };
            match entry.kind {
                EntryKind::Assistant => println!("{}\n", entry.text.trim()),
                EntryKind::Tool(_) => match entry.detail {
                    Some(detail) if !detail.is_empty() => {
                        eprintln!("· {} — {detail}", entry.text);
                    }
                    _ => eprintln!("· {}", entry.text),
                },
                _ => eprintln!("{}", entry.text),
            }
        }
        if over
            && let Some(last) = &view.last_turn
            && let Some(entry) = feed::outcome_entry(last.outcome, last.message.as_deref())
        {
            eprintln!("{}", entry.text);
        }
        let _ = std::io::stdout().flush();
        over
    }
}

/// Whether to allow `permission`, and what to tell the user.
async fn decide(
    permission: &PendingPermission,
    yes: bool,
    plans: &plans::Plans,
) -> (bool, Option<String>) {
    let tool = permission
        .tool_name
        .strip_prefix(TOOL_PREFIX)
        .unwrap_or(&permission.tool_name)
        .to_string();
    let detail = serde_json::from_str::<serde_json::Value>(&permission.arguments)
        .ok()
        .and_then(|arguments| {
            let id = arguments.get("plan_id")?.as_str()?.to_string();
            plans.describe(&id).map(|plan| plan.card.clone())
        })
        .unwrap_or_else(|| call_summary(&permission.tool_name, &permission.arguments));
    if !yes {
        return (
            false,
            Some(format!(
                "✗ Refused {tool} ({detail}); run with --yes to approve actions"
            )),
        );
    }
    if !std::io::stdin().is_terminal() {
        return (
            false,
            Some(format!(
                "✗ Refused {tool} ({detail}): no terminal to ask on"
            )),
        );
    }
    let prompt = format!("Allow {tool}: {detail}? [y/N] ");
    let allow = tokio::task::spawn_blocking(move || {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).is_ok()
            && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    })
    .await
    .unwrap_or(false);
    (allow, None)
}

/// Answer one tool call from the headless explorer.
async fn answer(
    request: HostRequest,
    explorer: &mut ExplorerState,
    env: &host::HostEnv<'_>,
    plans: &mut plans::Plans,
) {
    match &request.query {
        HostQuery::PlanAction(args) => {
            let answer = plans.plan(explorer, args.clone());
            request.answer(answer);
        }
        HostQuery::ApplyPlan {
            plan_id,
            destructive,
        } => match plans.take(plan_id, *destructive) {
            Err(error) => request.answer(Err(error)),
            Ok(plan) => {
                let done = tokio::task::spawn_blocking(move || {
                    let report = crate::privileged::ops::process::act(&plan.request, &|key| {
                        plan.name_of(key)
                    });
                    let sent: Vec<ProcessKey> = report
                        .outcomes
                        .iter()
                        .filter(|o| o.result.is_ok())
                        .map(|o| o.key)
                        .collect();
                    let survivors = if plan.terminates() {
                        plans::survivors(&sent, SURVIVOR_WAIT)
                    } else {
                        Vec::new()
                    };
                    eprintln!("{}", report.summary());
                    plans::report_json(&report, &survivors, &plan)
                })
                .await;
                request.answer(
                    done.map_err(|_| tool_error("FAILED", "bproc could not run the action")),
                );
            }
        },
        HostQuery::Navigate(_)
        | HostQuery::SetThrottle(_)
        | HostQuery::RemoveThrottle { .. }
        | HostQuery::AddWatchRule(_)
        | HostQuery::RemoveWatchRule { .. }
        | HostQuery::EnableWatchRule { .. } => request.answer(Err(tool_error(
            "UNAVAILABLE",
            "Not available in `bproc ask`; the user can do this in bproc's TUI.",
        ))),
        _ => {
            let query = request.query.clone();
            match host::answer(explorer, env, query) {
                host::Reply::Now(answer) => request.answer(answer),
                host::Reply::Deep {
                    key,
                    summary,
                    sections,
                } => {
                    let detail = tokio::task::spawn_blocking(move || {
                        crate::privileged::ops::process::detail(key, None)
                    })
                    .await;
                    request.answer(match detail {
                        Ok(detail) => Ok(host::finish_detail(summary, &sections, &detail)),
                        Err(_) => Ok(summary),
                    });
                }
            }
        }
    }
}
