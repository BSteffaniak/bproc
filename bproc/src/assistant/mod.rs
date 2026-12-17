//! The assistant's connection to bcode, driven by the TUI runtime (see
//! docs/assistant.md).
//!
//! bcode's bridge and daemon run on Tokio: every call to bcode runs as a task
//! on the runtime's Tokio handle, and its outcome comes back as an
//! [`AssistantMsg`]. Tool calls arrive the same way and are answered from the
//! explorer's state by [`host`], synchronously except for deep process scans.
pub mod ask;
pub mod feed;
pub mod host;
pub mod plans;
pub mod rules;

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use bproc_assistant::bridge::{ContextBlock, PendingPermission};
use bproc_assistant::{
    AssistantUpdate, AttachOptions, Attached, AttachedEvent, HostQuery, HostRequest,
    NamedExecutable, Runtime, TOOL_PREFIX, TurnContext, tool_error,
};
use tokio::sync::mpsc;

use crate::config::{AssistantRuntime, AssistantSettings, ConfirmDestructive};
use crate::procs::ProcessKey;
use crate::procs::actions::ActionReport;
use crate::ui::explorer::ExplorerState;
use crate::ui::explorer::assistant::{
    AssistantRequest, Availability, Entry, EntryKind, Picker, PickerItem, PickerKind, Question,
};
use plans::{Plan, Plans};

/// How long bproc waits for the embedded bcode to stop on exit.
pub const STOP_WAIT: Duration = Duration::from_secs(5);

/// How long an applied terminating signal waits for its targets to exit
/// before reporting survivors.
const SURVIVOR_WAIT: Duration = Duration::from_secs(3);

/// Question id of bproc's own confirmation (`confirm_destructive =
/// "bcode_and_bproc"`), which bcode never sees.
const LOCAL_CONFIRM: &str = "bproc:confirm";

/// Environment variables kept from commands the assistant's bcode runs.
const PRIVATE_ENV: &[&str] = &[
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "NPM_TOKEN",
    "PGPASSWORD",
    "MYSQL_PWD",
];

/// An outcome of work done for the assistant.
pub enum AssistantMsg {
    /// Connected (and tools registered), or why not.
    Attached(Result<Connected, String>),
    /// Something the bridge reported.
    Event(AttachedEvent),
    /// A conversation was created and is observed: `(session, observation)`.
    Created(Result<(String, String), String>),
    /// The conversation is observed again.
    Observed(Result<String, String>),
    /// A request to bcode failed.
    Failed(String),
    /// Choices for the panel's picker.
    Picker(Picker),
    /// A plan was applied; answer `request` and show `report`.
    Applied {
        request: HostRequest,
        plan: Box<Plan>,
        report: ActionReport,
        survivors: Vec<ProcessKey>,
    },
}

/// A fresh connection.
pub struct Connected {
    attached: Attached,
    events: mpsc::UnboundedReceiver<AttachedEvent>,
    runtime: String,
}

/// Work for the runtime to run concurrently.
pub type Task = Pin<Box<dyn Future<Output = Option<AssistantMsg>> + Send>>;

/// What the runtime should do after the assistant handled something.
#[derive(Default)]
pub struct Step {
    pub tasks: Vec<Task>,
    /// Pump these bridge events as [`AssistantMsg::Event`]s.
    pub subscribe: Option<mpsc::UnboundedReceiver<AttachedEvent>>,
    /// Requests only the runtime can answer (bandwidth limits).
    pub runtime: Vec<HostRequest>,
}

impl Step {
    fn task(task: Task) -> Self {
        Self {
            tasks: vec![task],
            ..Self::default()
        }
    }
}

/// How to attach to bcode for `settings`.
pub fn attach_options(settings: &AssistantSettings) -> (AttachOptions, Runtime) {
    let options = AttachOptions {
        named: NamedExecutable {
            flag: None,
            configured: settings.bcode.as_deref().map(Into::into),
        },
        remove_env: PRIVATE_ENV.iter().map(|name| (*name).to_string()).collect(),
        directory: None,
        shell: settings.shell,
    };
    let runtime = match settings.runtime {
        AssistantRuntime::Auto => Runtime::Auto,
        AssistantRuntime::Embedded => Runtime::Embedded,
        AssistantRuntime::Installed => Runtime::Installed,
    };
    (options, runtime)
}

/// The assistant's side of the TUI.
pub struct AssistantSession {
    tokio: tokio::runtime::Handle,
    settings: AssistantSettings,
    attached: Option<Attached>,
    session: Option<String>,
    observation: Option<String>,
    creating: bool,
    /// Messages waiting for the connection or the conversation.
    queued: Vec<(String, Vec<ContextBlock>)>,
    plans: Plans,
    /// Model for new turns (`provider/model`); bcode's default when `None`.
    model: Option<String>,
    /// A plan bcode approved, waiting for bproc's own confirmation.
    confirming: Option<(HostRequest, Box<Plan>, Question)>,
}

impl AssistantSession {
    /// Set up the panel for `settings`; nothing connects until it is used.
    pub fn new(
        tokio: tokio::runtime::Handle,
        settings: AssistantSettings,
        explorer: &mut ExplorerState,
    ) -> Self {
        let root = host::is_root();
        explorer.assistant.root = root;
        explorer.assistant.model = settings.model.clone();
        if !settings.enabled {
            explorer.assistant.availability = Availability::Unavailable(
                "The assistant is turned off (\"assistant\": {\"enabled\": false} in bproc's config)"
                    .into(),
            );
        } else if root && !settings.allow_root {
            explorer.assistant.availability = Availability::Unavailable(
                "The assistant is off while bproc runs as root (\"allow_root\" in bproc's config)"
                    .into(),
            );
        }
        let model = settings.model.clone();
        Self {
            tokio,
            settings,
            attached: None,
            session: None,
            observation: None,
            creating: false,
            queued: Vec::new(),
            plans: Plans::default(),
            model,
            confirming: None,
        }
    }

    /// Run `work` on Tokio; its outcome comes back as a message.
    fn spawn(&self, work: impl Future<Output = Option<AssistantMsg>> + Send + 'static) -> Task {
        let handle = self.tokio.clone();
        Box::pin(async move { handle.spawn(work).await.ok().flatten() })
    }

    fn attach_options(&self) -> (AttachOptions, Runtime) {
        attach_options(&self.settings)
    }

    /// Handle a request from the panel.
    pub fn request(&mut self, request: AssistantRequest, explorer: &mut ExplorerState) -> Step {
        if let Availability::Unavailable(_) = explorer.assistant.availability {
            return Step::default();
        }
        match request {
            AssistantRequest::Start => self.start(explorer),
            AssistantRequest::Send(text) => {
                let context = TurnContext {
                    screen: host::context_lines(explorer),
                    selection: host::selection_block(explorer, &self.settings),
                };
                self.queued.push((text.clone(), context.blocks()));
                // Show the message right away; the next snapshot replaces it.
                explorer
                    .assistant
                    .entries
                    .push(Entry::new(EntryKind::User, text));
                explorer.assistant.busy = true;
                if self.attached.is_none() {
                    return self.start(explorer);
                }
                self.flush()
            }
            AssistantRequest::Cancel => {
                let (Some(attached), Some(session)) = (self.attached.clone(), self.session.clone())
                else {
                    return Step::default();
                };
                Step::task(self.spawn(async move {
                    attached
                        .cancel_turn(&session)
                        .await
                        .err()
                        .map(|error| AssistantMsg::Failed(error.to_string()))
                }))
            }
            AssistantRequest::Answer { id, allow, .. } if id == LOCAL_CONFIRM => {
                explorer.assistant.question = None;
                let Some((request, plan, _)) = self.confirming.take() else {
                    return Step::default();
                };
                if allow {
                    self.execute(request, plan)
                } else {
                    request.answer(Err(tool_error(
                        "DECLINED",
                        "The user declined in bproc. Do not retry this plan.",
                    )));
                    Step::default()
                }
            }
            AssistantRequest::Answer {
                id,
                allow,
                remember,
            } => {
                let Some(attached) = self.attached.clone() else {
                    return Step::default();
                };
                // Never "always" for something destructive, whatever the key.
                let destructive = explorer
                    .assistant
                    .question
                    .as_ref()
                    .is_some_and(|question| question.id == id && question.destructive);
                let remember = remember && !destructive;
                Step::task(self.spawn(async move {
                    attached
                        .resolve_permission(&id, allow, remember)
                        .await
                        .err()
                        .map(|error| AssistantMsg::Failed(error.to_string()))
                }))
            }
            AssistantRequest::ListModels => {
                let Some(attached) = self.attached.clone() else {
                    explorer.flash("The assistant is still connecting; try again in a moment");
                    return Step::default();
                };
                let current = self.model.clone();
                Step::task(self.spawn(async move {
                    Some(match attached.models().await {
                        Ok(models) => {
                            let items: Vec<PickerItem> = models
                                .iter()
                                .map(|model| PickerItem {
                                    id: bproc_assistant::model_spec(model),
                                    label: model
                                        .display_name
                                        .clone()
                                        .unwrap_or_else(|| model.model.clone()),
                                    detail: bproc_assistant::model_spec(model),
                                })
                                .collect();
                            let selected = current
                                .and_then(|current| {
                                    items.iter().position(|item| item.id == current)
                                })
                                .unwrap_or(0);
                            AssistantMsg::Picker(Picker {
                                kind: PickerKind::Model,
                                items,
                                selected,
                            })
                        }
                        Err(error) => {
                            AssistantMsg::Failed(format!("Could not list models: {error}"))
                        }
                    })
                }))
            }
            AssistantRequest::ListConversations => {
                let Some(attached) = self.attached.clone() else {
                    explorer.flash("The assistant is still connecting; try again in a moment");
                    return Step::default();
                };
                Step::task(self.spawn(async move {
                    Some(match attached.conversations(30).await {
                        Ok(sessions) => AssistantMsg::Picker(Picker {
                            kind: PickerKind::Conversation,
                            items: sessions
                                .into_iter()
                                .map(|session| PickerItem {
                                    label: session
                                        .title
                                        .filter(|title| !title.trim().is_empty())
                                        .unwrap_or_else(|| "(untitled)".into()),
                                    detail: since(session.updated_at_ms),
                                    id: session.id,
                                })
                                .collect(),
                            selected: 0,
                        }),
                        Err(error) => {
                            AssistantMsg::Failed(format!("Could not list conversations: {error}"))
                        }
                    })
                }))
            }
            AssistantRequest::PickModel(model) => {
                explorer.flash(format!("Assistant model: {model}"));
                explorer.assistant.model = Some(model.clone());
                self.model = Some(model);
                Step::default()
            }
            AssistantRequest::Resume(session) => {
                if self.session.as_deref() == Some(session.as_str()) {
                    return Step::default();
                }
                self.session = Some(session);
                self.observation = None;
                self.queued.clear();
                self.confirming = None;
                let panel = &mut explorer.assistant;
                panel.entries.clear();
                panel.busy = false;
                panel.question = None;
                panel.usage = None;
                panel.scroll = 0;
                self.observe_again()
            }
            AssistantRequest::NewConversation => {
                self.session = None;
                self.observation = None;
                self.queued.clear();
                self.confirming = None;
                let panel = &mut explorer.assistant;
                panel.entries.clear();
                panel.busy = false;
                panel.cancelling = false;
                panel.question = None;
                panel.usage = None;
                Step::default()
            }
        }
    }

    fn start(&mut self, explorer: &mut ExplorerState) -> Step {
        if self.attached.is_some() {
            return Step::default();
        }
        explorer.assistant.availability = Availability::Connecting;
        let (options, runtime) = self.attach_options();
        Step::task(self.spawn(async move {
            let result = async {
                let (attached, events) = bproc_assistant::attach(options, runtime)
                    .await
                    .map_err(|error| error.to_string())?;
                attached
                    .register()
                    .await
                    .map_err(|error| error.to_string())?;
                let label = attached.runtime().label().to_string();
                let (sink, receiver) = mpsc::unbounded_channel();
                let serving = attached.clone();
                tokio::spawn(async move { serving.serve(events, sink).await });
                Ok(Connected {
                    attached,
                    events: receiver,
                    runtime: label,
                })
            }
            .await;
            Some(AssistantMsg::Attached(result))
        }))
    }

    /// Send queued messages once there is a conversation; create it first.
    fn flush(&mut self) -> Step {
        let Some(attached) = self.attached.clone() else {
            return Step::default();
        };
        let Some(session) = self.session.clone() else {
            if self.creating || self.queued.is_empty() {
                return Step::default();
            }
            self.creating = true;
            let directory = std::env::current_dir()
                .ok()
                .or_else(dirs::home_dir)
                .unwrap_or_else(|| "/".into());
            return Step::task(self.spawn(async move {
                let result = async {
                    let created = attached.create_conversation(&directory).await?;
                    let observation = attached.observe(&created.id).await?;
                    Ok::<_, bproc_assistant::AssistantError>((created.id, observation))
                }
                .await
                .map_err(|error| error.to_string());
                Some(AssistantMsg::Created(result))
            }));
        };
        let mut step = Step::default();
        for (text, context) in std::mem::take(&mut self.queued) {
            let attached = attached.clone();
            let session = session.clone();
            let model = self.model.clone();
            step.tasks.push(self.spawn(async move {
                attached
                    .submit(&session, &text, context, model.as_deref())
                    .await
                    .err()
                    .map(|error| AssistantMsg::Failed(error.to_string()))
            }));
        }
        step
    }

    /// Handle the outcome of earlier work.
    pub fn message(
        &mut self,
        message: AssistantMsg,
        explorer: &mut ExplorerState,
        env: &host::HostEnv<'_>,
    ) -> Step {
        match message {
            AssistantMsg::Attached(Ok(connected)) => {
                explorer.assistant.availability = Availability::Ready {
                    runtime: connected.runtime,
                };
                self.attached = Some(connected.attached);
                let mut step = if self.session.is_some() && self.observation.is_none() {
                    self.observe_again()
                } else {
                    self.flush()
                };
                step.subscribe = Some(connected.events);
                step
            }
            AssistantMsg::Attached(Err(error)) => {
                log::warn!("assistant: could not attach: {error}");
                explorer.assistant.availability = Availability::Failed(error);
                explorer.assistant.busy = false;
                self.queued.clear();
                Step::default()
            }
            AssistantMsg::Created(Ok((session, observation))) => {
                self.creating = false;
                self.session = Some(session);
                self.observation = Some(observation);
                self.flush()
            }
            AssistantMsg::Created(Err(error)) => {
                self.creating = false;
                self.queued.clear();
                self.fail(explorer, format!("Could not start a conversation: {error}"));
                Step::default()
            }
            AssistantMsg::Observed(Ok(observation)) => {
                self.observation = Some(observation);
                self.flush()
            }
            AssistantMsg::Observed(Err(error)) | AssistantMsg::Failed(error) => {
                self.fail(explorer, error);
                Step::default()
            }
            AssistantMsg::Event(event) => self.event(event, explorer, env),
            AssistantMsg::Picker(picker) => {
                explorer.assistant.picker = Some(picker);
                Step::default()
            }
            AssistantMsg::Applied {
                request,
                plan,
                report,
                survivors,
            } => {
                request.answer(Ok(plans::report_json(&report, &survivors, &plan)));
                explorer.apply_report(report);
                Step::default()
            }
        }
    }

    /// Answer `PlanAction` and `ApplyPlan`; `None` for other queries.
    fn act(
        &mut self,
        request: HostRequest,
        explorer: &mut ExplorerState,
    ) -> Result<Step, Box<HostRequest>> {
        match &request.query {
            HostQuery::PlanAction(args) => {
                let answer = self.plans.plan(explorer, args.clone());
                request.answer(answer);
                Ok(Step::default())
            }
            HostQuery::ApplyPlan {
                plan_id,
                destructive,
            } => {
                let plan = match self.plans.take(plan_id, *destructive) {
                    Ok(plan) => Box::new(plan),
                    Err(error) => {
                        request.answer(Err(error));
                        return Ok(Step::default());
                    }
                };
                if plan.destructive
                    && self.settings.confirm_destructive == ConfirmDestructive::BcodeAndBproc
                {
                    let question = Question {
                        id: LOCAL_CONFIRM.into(),
                        title: format!(
                            "bproc: really act on {} process{}?",
                            plan.request.targets().len(),
                            if plan.request.targets().len() == 1 {
                                ""
                            } else {
                                "es"
                            }
                        ),
                        detail: plan.card.clone(),
                        destructive: true,
                    };
                    explorer.assistant.question = Some(question.clone());
                    if let Some((previous, _, _)) =
                        self.confirming.replace((request, plan, question))
                    {
                        previous
                            .answer(Err(tool_error("DECLINED", "Replaced by a newer request.")));
                    }
                    return Ok(Step::default());
                }
                Ok(self.execute(request, plan))
            }
            HostQuery::SetThrottle(_) | HostQuery::RemoveThrottle { .. } => Ok(Step {
                runtime: vec![request],
                ..Step::default()
            }),
            HostQuery::AddWatchRule(input) => {
                let answer = rules::add(explorer, input.clone());
                request.answer(answer);
                Ok(Step::default())
            }
            HostQuery::RemoveWatchRule { id } => {
                let answer = rules::remove(explorer, *id);
                request.answer(answer);
                Ok(Step::default())
            }
            HostQuery::EnableWatchRule { id, enabled } => {
                let answer = rules::enable(explorer, *id, *enabled);
                request.answer(answer);
                Ok(Step::default())
            }
            _ => Err(Box::new(request)),
        }
    }

    /// Act on `plan`'s frozen targets off the UI thread.
    fn execute(&self, request: HostRequest, plan: Box<Plan>) -> Step {
        Step::task(Box::pin(async move {
            let work = plan.clone();
            let done = tokio::task::spawn_blocking(move || {
                let report =
                    crate::privileged::ops::process::act(&work.request, &|key| work.name_of(key));
                let survivors = if work.terminates() {
                    let sent: Vec<ProcessKey> = report
                        .outcomes
                        .iter()
                        .filter(|o| o.result.is_ok())
                        .map(|o| o.key)
                        .collect();
                    plans::survivors(&sent, SURVIVOR_WAIT)
                } else {
                    Vec::new()
                };
                (report, survivors)
            })
            .await;
            match done {
                Ok((report, survivors)) => Some(AssistantMsg::Applied {
                    request,
                    plan,
                    report,
                    survivors,
                }),
                Err(_) => {
                    request.answer(Err(tool_error("FAILED", "bproc could not run the action")));
                    None
                }
            }
        }))
    }

    /// Title, detail, and destructiveness of a permission card for one of
    /// bproc's apply tools.
    fn describe(&self, permission: &PendingPermission) -> Option<(String, String, bool)> {
        let tool = permission.tool_name.strip_prefix(TOOL_PREFIX)?;
        if tool == "add_signal_watch_rule" {
            return Some((
                "Allow the assistant to add a rule that signals processes?".into(),
                bproc_assistant::call_summary(&permission.tool_name, &permission.arguments),
                true,
            ));
        }
        if tool != "apply_plan" && tool != "apply_destructive_plan" {
            return None;
        }
        let arguments: serde_json::Value = serde_json::from_str(&permission.arguments).ok()?;
        let plan = self.plans.describe(arguments.get("plan_id")?.as_str()?)?;
        let count = plan.request.targets().len();
        Some((
            format!(
                "Allow the assistant to act on {count} process{}?",
                if count == 1 { "" } else { "es" }
            ),
            plan.card.clone(),
            plan.destructive || tool == "apply_destructive_plan",
        ))
    }

    fn fail(&self, explorer: &mut ExplorerState, error: String) {
        log::warn!("assistant: {error}");
        let panel = &mut explorer.assistant;
        panel.busy = false;
        panel.cancelling = false;
        panel.entries.push(Entry::new(EntryKind::Error, error));
    }

    fn observe_again(&mut self) -> Step {
        let (Some(attached), Some(session)) = (self.attached.clone(), self.session.clone()) else {
            return Step::default();
        };
        Step::task(self.spawn(async move {
            Some(AssistantMsg::Observed(
                attached
                    .observe(&session)
                    .await
                    .map_err(|error| error.to_string()),
            ))
        }))
    }

    fn event(
        &mut self,
        event: AttachedEvent,
        explorer: &mut ExplorerState,
        env: &host::HostEnv<'_>,
    ) -> Step {
        match event {
            AttachedEvent::Observation {
                observation_id,
                view,
            } => {
                if self.observation.as_deref() == Some(observation_id.as_str()) {
                    feed::apply(&mut explorer.assistant, &view, &|p| self.describe(p));
                    if let Some((_, _, question)) = &self.confirming {
                        explorer.assistant.question = Some(question.clone());
                    }
                }
                Step::default()
            }
            AttachedEvent::ObservationEnded {
                observation_id,
                reason,
            } => {
                if self.observation.as_deref() != Some(observation_id.as_str()) {
                    return Step::default();
                }
                log::info!("assistant: observation ended ({reason}); observing again");
                self.observation = None;
                self.observe_again()
            }
            AttachedEvent::Tool(AssistantUpdate::Host(request)) => {
                let request = match self.act(request, explorer) {
                    Ok(step) => return step,
                    Err(request) => *request,
                };
                let query = request.query.clone();
                match host::answer(explorer, env, query) {
                    host::Reply::Now(answer) => {
                        request.answer(answer);
                        Step::default()
                    }
                    host::Reply::Deep {
                        key,
                        summary,
                        sections,
                    } => Step::task(Box::pin(async move {
                        let detail = tokio::task::spawn_blocking(move || {
                            crate::privileged::ops::process::detail(key, None)
                        })
                        .await;
                        request.answer(match detail {
                            Ok(detail) => Ok(host::finish_detail(summary, &sections, &detail)),
                            Err(_) => Ok(summary),
                        });
                        None
                    })),
                }
            }
            AttachedEvent::Reattached(Ok(())) => Step::default(),
            AttachedEvent::Reattached(Err(error)) => {
                self.fail(
                    explorer,
                    format!(
                        "bcode restarted and bproc's tools could not be registered again: {error}"
                    ),
                );
                Step::default()
            }
            AttachedEvent::ClaimLost { session_id } => {
                if self.session.as_deref() == Some(session_id.as_str()) {
                    explorer.assistant.entries.push(Entry::new(
                        EntryKind::Notice,
                        "Another bcode client took over this conversation; the next message takes it back.",
                    ));
                }
                Step::default()
            }
            AttachedEvent::Closed => {
                self.confirming = None;
                self.attached = None;
                self.observation = None;
                self.creating = false;
                explorer.assistant.busy = false;
                explorer.assistant.question = None;
                explorer.assistant.availability = Availability::Failed(
                    "the connection to bcode closed; open the assistant to reconnect".into(),
                );
                Step::default()
            }
        }
    }

    /// Close the connection and stop the embedded bcode (on exit).
    pub fn shutdown(&mut self) -> impl Future<Output = ()> + Send + 'static {
        let attached = self.attached.take();
        let handle = self.tokio.clone();
        async move {
            let _ = handle
                .spawn(async move {
                    if let Some(attached) = attached {
                        attached.close().await;
                    }
                    bproc_assistant::shutdown_embedded(STOP_WAIT).await;
                })
                .await;
        }
    }
}

/// "5m ago" for a time in milliseconds since the epoch.
fn since(at_ms: u64) -> String {
    let secs = crate::procs::model::now_ms().saturating_sub(at_ms) / 1000;
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86_400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    }
}
