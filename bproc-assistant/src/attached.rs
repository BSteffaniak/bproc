//! Conversations as bcode sessions, through bcode's session bridge.
//!
//! [`attach`] starts the bridge of the bcode the configured [`Runtime`]
//! selects (the one embedded in bproc, or an installed one). bproc then
//! registers its tools and the `bproc.ops` agent profile, creates and
//! observes its sessions, and answers the tool calls bcode sends
//! ([`Attached::serve`]).

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bcode_session_bridge::models::{
    AgentProfile, BridgeEvent, BridgeRequest, BridgeResponse, ContextBlock, ModelChoice, ModelInfo,
    Origin, OriginFilter, SessionSummary, SessionView, ToolInvocation, ToolOutcome, VersionRange,
};
use bcode_session_bridge::{BridgeClient, BridgeEvents};
pub use bcode_session_bridge_runtime::{ActiveRuntime, AttachError};
use bcode_session_bridge_runtime::{AutoPreference, NamedExecutable, RuntimeMode, RuntimeOptions};
use tokio::sync::mpsc;

use crate::tools::{TOOL_PREFIX, descriptors};
use crate::{APP_ID, AssistantError, AssistantUpdate, PROFILE_ID};

/// Most transcript items in each observed snapshot.
const OBSERVED_ITEMS: u32 = 200;
/// How long [`Attached::close`] waits for the bridge to exit.
const CLOSE_WAIT: Duration = Duration::from_secs(5);
/// How users name an installed bcode, for messages.
const NAMING_HINT: &str = "BCODE_BIN or `assistant.bcode` in bproc's config";

/// Which bcode serves the assistant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Runtime {
    /// An installed bcode named explicitly, otherwise the embedded one.
    #[default]
    Auto,
    /// The bcode embedded in bproc.
    Embedded,
    /// An installed bcode (`bcode session-bridge --stdio`).
    Installed,
}

/// How to start the session bridge.
#[derive(Debug, Clone, Default)]
pub struct AttachOptions {
    /// The installed bcode named by `BCODE_BIN` and the config.
    pub named: NamedExecutable,
    /// Environment variables removed before an installed bridge starts, and
    /// from commands an embedded bcode runs.
    pub remove_env: BTreeSet<String>,
    /// Working directory of an installed bcode's bridge; bproc's own when
    /// `None`.
    pub directory: Option<PathBuf>,
    /// Give the assistant bcode's shell tool (`shell.run`) as well.
    pub shell: bool,
}

impl AttachOptions {
    /// The runtime crate's options for `runtime`. `auto` prefers the bcode
    /// embedded in bproc: a `bcode` that merely happens to be on `PATH` is
    /// used only by a bproc built without one.
    fn runtime_options(self, runtime: Runtime) -> RuntimeOptions {
        let mut options = RuntimeOptions::new(APP_ID);
        options.mode = match runtime {
            Runtime::Auto => RuntimeMode::Auto,
            Runtime::Installed => RuntimeMode::Installed,
            Runtime::Embedded => RuntimeMode::Embedded,
        };
        options.auto_preference = AutoPreference::Embedded;
        options.named = self.named;
        options.naming_hint = NAMING_HINT.to_string();
        options.private_env = self.remove_env;
        options.env = BTreeMap::new();
        options.directory = self.directory;
        options.versions = VersionRange::supported();
        #[cfg(feature = "embedded-bcode")]
        {
            options.embedded = Some(bcode_session_bridge_embedded::embedded());
        }
        options
    }
}

/// Something the bridge reported, for the UI.
#[derive(Debug)]
pub enum AttachedEvent {
    /// A complete snapshot of an observed session; it replaces earlier ones.
    Observation {
        /// The observation.
        observation_id: String,
        /// The snapshot.
        view: Box<SessionView>,
    },
    /// An observation ended; observe again to continue.
    ObservationEnded {
        /// The observation.
        observation_id: String,
        /// Why.
        reason: String,
    },
    /// A tool call needs the host.
    Tool(AssistantUpdate),
    /// The tools were lost (the daemon restarted) and registered again, or
    /// why that failed.
    Reattached(Result<(), String>),
    /// Another client claimed a session; its tool calls go there now.
    ClaimLost {
        /// The session.
        session_id: String,
    },
    /// The bridge closed.
    Closed,
}

/// A connection to bcode. Cloning shares it.
#[derive(Debug, Clone)]
pub struct Attached {
    client: BridgeClient,
    claimed: Arc<Mutex<BTreeSet<String>>>,
    runtime: Arc<ActiveRuntime>,
    shell: bool,
}

/// A model named `provider/model`, or just `model` for the configured
/// provider.
#[must_use]
pub fn model_choice(spec: &str) -> ModelChoice {
    match spec.split_once('/') {
        Some((provider, model)) if !provider.is_empty() && !model.is_empty() => ModelChoice {
            provider: Some(provider.to_string()),
            model: model.to_string(),
        },
        _ => ModelChoice {
            provider: None,
            model: spec.to_string(),
        },
    }
}

/// How bproc names `model` (`provider/model`).
#[must_use]
pub fn model_spec(model: &ModelInfo) -> String {
    format!("{}/{}", model.provider, model.model)
}

/// bcode's shell tool, which `assistant.shell` adds to the profile.
pub const SHELL_TOOL: &str = "shell.run";

/// The `bproc.ops` agent profile: bcode's `build` agent narrowed to bproc's
/// tools (and its shell when `shell`), with the assistant's instructions.
#[must_use]
pub fn profile(shell: bool) -> AgentProfile {
    let mut tools: Vec<String> = descriptors().into_iter().map(|tool| tool.name).collect();
    let mut instructions = crate::instructions(TOOL_PREFIX);
    if shell {
        tools.push(SHELL_TOOL.to_string());
        instructions.push_str(
            "* The user enabled bcode's shell (shell.run) for anything bproc's tools do not \
             cover. Prefer bproc's tools; never use the shell to signal or limit processes \
             (use the plan tools), and keep commands read-only unless the user asks.\n",
        );
    }
    AgentProfile {
        id: PROFILE_ID.to_string(),
        name: "bproc".to_string(),
        description: "bproc's assistant: reads the user's processes, system, and screen, and acts on processes with approval".to_string(),
        base_agent: "build".to_string(),
        instructions,
        tools,
    }
}

fn origin() -> Origin {
    Origin {
        app_id: APP_ID.to_string(),
        display_name: Some(APP_ID.to_string()),
        context: BTreeMap::new(),
        background: false,
    }
}

/// Attach to the bcode `runtime` selects.
///
/// # Errors
///
/// * [`AttachError::Unavailable`] when the selected bcode does not exist.
/// * [`AttachError::VersionMismatch`] when it shares no bridge protocol
///   version with bproc.
/// * [`AttachError::Failed`] when the bridge cannot start or answer.
pub async fn attach(
    options: AttachOptions,
    runtime: Runtime,
) -> Result<(Attached, BridgeEvents), AttachError> {
    let shell = options.shell;
    let attached = bcode_session_bridge_runtime::attach(&options.runtime_options(runtime)).await?;
    log::info!(
        "bproc's assistant uses the {} ({})",
        attached.runtime().label(),
        attached.reason()
    );
    let (mut attached, events) = Attached::wrap(attached);
    attached.shell = shell;
    Ok((attached, events))
}

/// Stop the bcode embedded in bproc, if it runs, waiting up to `wait`.
pub async fn shutdown_embedded(wait: Duration) {
    #[cfg(feature = "embedded-bcode")]
    bcode_session_bridge_embedded::shutdown(wait).await;
    #[cfg(not(feature = "embedded-bcode"))]
    let _ = wait;
}

/// Whether this bproc was built with the embedded bcode.
#[must_use]
pub const fn embedded_available() -> bool {
    cfg!(feature = "embedded-bcode")
}

impl Attached {
    /// Speak the bridge protocol over `reader` and `writer` (a scripted
    /// bridge in tests).
    ///
    /// # Errors
    ///
    /// * [`AttachError::VersionMismatch`] or [`AttachError::Failed`].
    pub async fn connect<R, W>(reader: R, writer: W) -> Result<(Self, BridgeEvents), AttachError>
    where
        R: tokio::io::AsyncRead + Send + Unpin + 'static,
        W: tokio::io::AsyncWrite + Send + Unpin + 'static,
    {
        let attached = bcode_session_bridge_runtime::Attached::connect(
            reader,
            writer,
            APP_ID,
            VersionRange::supported(),
        )
        .await?;
        Ok(Self::wrap(attached))
    }

    fn wrap(attached: bcode_session_bridge_runtime::Attached) -> (Self, BridgeEvents) {
        let runtime = attached.runtime().clone();
        (
            Self {
                client: attached.client,
                claimed: Arc::new(Mutex::new(BTreeSet::new())),
                runtime: Arc::new(runtime),
                shell: false,
            },
            attached.events,
        )
    }

    /// Which bcode serves this connection.
    #[must_use]
    pub fn runtime(&self) -> &ActiveRuntime {
        &self.runtime
    }

    /// Register bproc's tools and the `bproc.ops` profile.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when bcode rejects them or is gone.
    pub async fn register(&self) -> Result<(), AssistantError> {
        self.client
            .register_tools(APP_ID, descriptors(), vec![profile(self.shell)])
            .await?;
        Ok(())
    }

    /// Create a conversation in `directory` (absolute), claimed for bproc's
    /// tools.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when bcode rejects it or is gone.
    pub async fn create_conversation(
        &self,
        directory: &Path,
    ) -> Result<SessionSummary, AssistantError> {
        let session = self
            .client
            .create_session(
                None,
                directory.display().to_string(),
                Some(origin()),
                Some(PROFILE_ID.to_string()),
                None,
            )
            .await?;
        lock(&self.claimed).insert(session.id.clone());
        Ok(session)
    }

    /// Observe a conversation; snapshots arrive as
    /// [`AttachedEvent::Observation`] with the returned id.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when the session or the bridge is gone.
    pub async fn observe(&self, session_id: &str) -> Result<String, AssistantError> {
        Ok(self.client.observe(session_id, OBSERVED_ITEMS).await?)
    }

    /// Send a message with its context blocks, as the `bproc.ops` agent.
    /// A conversation this connection has not claimed is claimed first.
    /// Returns the turn id.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when bcode refuses the claim or the turn.
    pub async fn submit(
        &self,
        session_id: &str,
        text: &str,
        context: Vec<ContextBlock>,
        model: Option<&str>,
    ) -> Result<String, AssistantError> {
        if !lock(&self.claimed).contains(session_id) {
            self.client.claim_session(session_id).await?;
            lock(&self.claimed).insert(session_id.to_string());
        }
        let request = BridgeRequest::Submit {
            session_id: session_id.to_string(),
            text: text.to_string(),
            context,
            model: model.map(model_choice),
            effort: None,
            agent: Some(PROFILE_ID.to_string()),
        };
        match self.client.request(request).await? {
            BridgeResponse::Submitted { turn_id, .. } => Ok(turn_id),
            _ => Err(AssistantError::Bcode {
                code: "unexpected_response".to_string(),
                message: "bcode's session bridge sent an unexpected response".to_string(),
            }),
        }
    }

    /// Cancel a conversation's running turn.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when bcode refuses or is gone.
    pub async fn cancel_turn(&self, session_id: &str) -> Result<(), AssistantError> {
        Ok(self.client.cancel_turn(session_id).await?)
    }

    /// Answer a bcode permission request; `remember` stores it as a rule.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when it was already answered or bcode is
    ///   gone.
    pub async fn resolve_permission(
        &self,
        permission_id: &str,
        approve: bool,
        remember: bool,
    ) -> Result<(), AssistantError> {
        Ok(self
            .client
            .resolve_permission(permission_id, approve, remember)
            .await?)
    }

    /// The models bcode offers.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when bcode is gone.
    pub async fn models(&self) -> Result<Vec<ModelInfo>, AssistantError> {
        Ok(self.client.list_models().await?)
    }

    /// bproc's conversations, most recently updated first.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Bcode`] when bcode refuses or is gone.
    pub async fn conversations(&self, limit: u32) -> Result<Vec<SessionSummary>, AssistantError> {
        let filter = OriginFilter {
            app_id: Some(APP_ID.to_string()),
            context: BTreeMap::new(),
        };
        let mut sessions = self
            .client
            .list_sessions(Some(filter), None, None, limit)
            .await?
            .sessions;
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at_ms));
        Ok(sessions)
    }

    /// Close the bridge (which drops bproc's tools) and wait briefly.
    pub async fn close(&self) {
        let _ = tokio::time::timeout(CLOSE_WAIT, self.client.close()).await;
    }

    /// Handle the bridge's events until it closes: snapshots go to `sink`,
    /// tool calls run concurrently (each until it answers, its deadline
    /// passes, or bcode cancels it), and after `tools_lost` the tools are
    /// registered again and the conversations claimed again.
    pub async fn serve(
        &self,
        mut events: BridgeEvents,
        sink: mpsc::UnboundedSender<AttachedEvent>,
    ) {
        let mut running: BTreeMap<String, tokio::task::AbortHandle> = BTreeMap::new();
        while let Some(event) = events.recv().await {
            running.retain(|_, call| !call.is_finished());
            let forwarded = match event {
                BridgeEvent::Observation {
                    observation_id,
                    view,
                    ..
                } => sink.send(AttachedEvent::Observation {
                    observation_id,
                    view,
                }),
                BridgeEvent::ObservationEnded {
                    observation_id,
                    reason,
                } => sink.send(AttachedEvent::ObservationEnded {
                    observation_id,
                    reason,
                }),
                BridgeEvent::ToolInvoke(call) => {
                    let invocation_id = call.invocation_id.clone();
                    let task = tokio::spawn(answer_call(self.client.clone(), call, sink.clone()));
                    running.insert(invocation_id, task.abort_handle());
                    Ok(())
                }
                BridgeEvent::ToolCancel { invocation_id } => {
                    // bcode has already ended the call: stop it, answer nothing.
                    if let Some(call) = running.remove(&invocation_id) {
                        call.abort();
                    }
                    Ok(())
                }
                BridgeEvent::ClaimLost { session_id } => {
                    lock(&self.claimed).remove(&session_id);
                    sink.send(AttachedEvent::ClaimLost { session_id })
                }
                BridgeEvent::ToolsLost { reason } => {
                    log::info!(
                        "assistant: bcode dropped bproc's tools ({reason}); registering again"
                    );
                    // Registering waits for responses, which the bridge
                    // delivers only while its events keep being read.
                    let attached = self.clone();
                    let sink = sink.clone();
                    tokio::spawn(async move {
                        let _ = sink.send(AttachedEvent::Reattached(attached.reattach().await));
                    });
                    Ok(())
                }
            };
            if forwarded.is_err() {
                break;
            }
        }
        for call in running.values() {
            call.abort();
        }
        let _ = sink.send(AttachedEvent::Closed);
    }

    /// Register again and claim every conversation claimed before.
    async fn reattach(&self) -> Result<(), String> {
        self.register().await.map_err(|error| error.to_string())?;
        let claimed: Vec<String> = lock(&self.claimed).iter().cloned().collect();
        for session_id in claimed {
            if let Err(error) = self.client.claim_session(&session_id).await {
                log::warn!("assistant: could not claim {session_id} again: {error}");
                lock(&self.claimed).remove(&session_id);
            }
        }
        Ok(())
    }
}

/// Run one tool call and answer it. Requests for the host go to `sink` as
/// they come.
async fn answer_call(
    client: BridgeClient,
    call: ToolInvocation,
    sink: mpsc::UnboundedSender<AttachedEvent>,
) {
    let (updates, mut requests) = mpsc::unbounded_channel();
    let deadline = Duration::from_millis(u64::from(call.deadline_ms));
    let name = call.tool_name.clone();
    let arguments = call.arguments_json.clone();
    let run = tokio::time::timeout(deadline, async move {
        crate::tools::invoke(&updates, &name, &arguments).await
    });
    let outcome = forward_while(run, &mut requests, &sink).await;
    let outcome = outcome.unwrap_or_else(|_| ToolOutcome::Failed {
        code: "TIMEOUT".to_string(),
        message: "bproc did not finish the call in time".to_string(),
    });
    if let Err(error) = client.tool_result(&call.invocation_id, outcome).await {
        log::warn!("assistant: could not answer a tool call: {error}");
    }
}

/// Drive `run` while forwarding its requests to the host; then forward what
/// is left.
async fn forward_while<T>(
    run: impl Future<Output = T>,
    requests: &mut mpsc::UnboundedReceiver<AssistantUpdate>,
    sink: &mpsc::UnboundedSender<AttachedEvent>,
) -> T {
    tokio::pin!(run);
    let result = loop {
        tokio::select! {
            Some(update) = requests.recv() => {
                let _ = sink.send(AttachedEvent::Tool(update));
            }
            result = &mut run => break result,
        }
    };
    while let Ok(update) = requests.try_recv() {
        let _ = sink.send(AttachedEvent::Tool(update));
    }
    result
}

/// Lock `mutex`, ignoring poisoning (the data are plain values).
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    #[test]
    fn auto_prefers_the_embedded_bcode() {
        let options = AttachOptions::default().runtime_options(Runtime::Auto);
        assert_eq!(options.mode, RuntimeMode::Auto);
        assert_eq!(options.auto_preference, AutoPreference::Embedded);
        assert_eq!(options.app, APP_ID);
        assert_eq!(options.embedded.is_some(), embedded_available());
    }

    #[test]
    fn the_profile_narrows_build_to_bprocs_tools() {
        let shelled = profile(true);
        assert!(shelled.tools.iter().any(|tool| tool == SHELL_TOOL));
        assert!(shelled.instructions.contains("shell.run"));
        let profile = profile(false);
        assert_eq!(profile.id, PROFILE_ID);
        assert_eq!(profile.base_agent, "build");
        assert!(
            profile
                .tools
                .iter()
                .all(|tool| tool.starts_with(TOOL_PREFIX))
        );
        assert!(
            profile
                .tools
                .iter()
                .any(|tool| tool == "bproc.top_consumers")
        );
        assert!(profile.instructions.contains("bproc.system_overview"));
    }

    /// A scripted bridge: answers each request as bcode would, records each
    /// request's `op`, and sends `before(op)` ahead of that request's answer.
    async fn scripted(
        before: impl Fn(&str) -> Vec<serde_json::Value> + Send + 'static,
    ) -> (Attached, BridgeEvents, Arc<Mutex<Vec<serde_json::Value>>>) {
        let (app_side, bridge_side) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(app_side);
        let (bridge_read, mut bridge_write) = tokio::io::split(bridge_side);
        let frames = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&frames);
        tokio::spawn(async move {
            let mut lines = BufReader::new(bridge_read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                lock(&recorded).push(frame.clone());
                let op = frame["request"]["op"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let ok = match op.as_str() {
                    "hello" => serde_json::json!({
                        "kind": "hello",
                        "version": 1,
                        "bridge_versions": {"min": 1, "max": 1},
                        "bcode_version": "test"
                    }),
                    "submit" => serde_json::json!({
                        "kind": "submitted", "turn_id": "t", "queued": false
                    }),
                    "register_tools" => serde_json::json!({
                        "kind": "tools_registered", "tool_count": 1, "profile_count": 1
                    }),
                    "create_session" => serde_json::json!({
                        "kind": "session",
                        "session": {
                            "id": "new",
                            "working_directory": "/w",
                            "created_at_ms": 0,
                            "updated_at_ms": 0,
                            "client_count": 0
                        }
                    }),
                    _ => serde_json::json!({"kind": "done"}),
                };
                let mut out = before(&op);
                out.push(serde_json::json!({"frame": "response", "id": frame["id"], "ok": ok}));
                for frame in out {
                    if bridge_write
                        .write_all(format!("{frame}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        });
        let (attached, events) = Attached::connect(read, write).await.unwrap();
        (attached, events, frames)
    }

    fn ops(frames: &Mutex<Vec<serde_json::Value>>) -> Vec<String> {
        lock(frames)
            .iter()
            .map(|frame| {
                frame["request"]["op"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    #[tokio::test]
    async fn turns_go_to_the_ops_profile_and_claim_first() {
        let (attached, _events, frames) = scripted(|_| Vec::new()).await;
        attached.register().await.unwrap();
        attached.submit("s1", "hi", Vec::new(), None).await.unwrap();
        attached
            .submit("s1", "again", Vec::new(), Some("anthropic/claude"))
            .await
            .unwrap();
        let created = attached.create_conversation(Path::new("/w")).await.unwrap();
        attached
            .submit(&created.id, "new", Vec::new(), None)
            .await
            .unwrap();
        assert_eq!(
            ops(&frames),
            [
                "hello",
                "register_tools",
                "claim_session",
                "submit",
                "submit",
                "create_session",
                "submit"
            ]
        );
        let frames = lock(&frames);
        let submit = frames
            .iter()
            .find(|frame| frame["request"]["op"] == "submit")
            .unwrap();
        assert_eq!(submit["request"]["agent"], PROFILE_ID);
        let create = frames
            .iter()
            .find(|frame| frame["request"]["op"] == "create_session")
            .unwrap();
        assert_eq!(create["request"]["origin"]["app_id"], APP_ID);
    }

    #[tokio::test]
    async fn tool_calls_reach_the_host_and_their_answers_reach_bcode() {
        let invoke = serde_json::json!({
            "frame": "event",
            "event": {
                "event": "tool_invoke",
                "invocation_id": "i1",
                "session_id": "s1",
                "tool_call_id": "c1",
                "tool_name": "bproc.process_tree",
                "arguments_json": "{\"pid\": 7}",
                "deadline_ms": 10000
            }
        });
        let (attached, events, frames) = scripted(move |op| {
            if op == "register_tools" {
                vec![invoke.clone()]
            } else {
                Vec::new()
            }
        })
        .await;
        let (sink, mut received) = mpsc::unbounded_channel();
        let serving = attached.clone();
        tokio::spawn(async move { serving.serve(events, sink).await });
        attached.register().await.unwrap();
        let request = loop {
            match received.recv().await {
                Some(AttachedEvent::Tool(AssistantUpdate::Host(request))) => break request,
                Some(_) => {}
                None => panic!("serving ended"),
            }
        };
        assert_eq!(request.query, crate::HostQuery::ProcessTree { pid: 7 });
        request.answer(Ok(serde_json::json!({"ancestors": []})));
        let answered = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(frame) = lock(&frames)
                    .iter()
                    .find(|frame| frame["request"]["op"] == "tool_result")
                    .cloned()
                {
                    break frame;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the tool call was answered");
        assert_eq!(answered["request"]["invocation_id"], "i1");
        assert!(answered.to_string().contains("ancestors"), "{answered}");
    }
}
