# bproc assistant (embedded bcode) — plan

Status: Phase 1 (read-only assistant) implemented; Phases 2–5 planned.

An AI assistant inside bproc that answers questions about the machine ("find
out what is making my computer feel slow") and acts on processes ("kill all
bcode-git processes", "limit Dropbox to 1 MB/s", "alert me when node goes over
80% CPU").

It follows bdata's design (`../bdata/packages/assistant`): conversations are
real [bcode](https://github.com/BSteffaniak/bcode) sessions reached through
bcode's session bridge, served by a bcode embedded in bproc by default. bproc
registers its own `bproc.*` tools and a `bproc.ops` agent profile, bcode decides
every tool call's permission, and bproc renders its own chat UI from bcode's
`SessionView` snapshots. `bcode tui` sees the same conversations.

## Decisions

| Topic                | Decision                                                                                                                                                                                                      |
| -------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Chat UI              | One transcript/input widget, hosted both as an `Assistant` screen tab and as a docked side panel from the first version.                                                                                      |
| Running as root      | Never under `sudo`: bproc drops to the invoking user and keeps root in a separate helper ([Privileges](privileges.md)). Only a root login without an invoking user runs it as root, configurable (`assistant.allow-root`, allowed by default) with a warning indicator. |
| Diagnostics          | `bproc.system_diagnostics` (a fixed allowlist of read-only probes) by default; bcode's shell tool can be added to the `bproc.ops` profile with `assistant.shell = true`, still gated by bcode's permissions.   |
| Build                | In the default build (`assistant`, `embedded-bcode`, `assistant-openai` default features); `--no-default-features` builds without it.                                                                         |
| bcode dependency     | Git, `master` branch of `https://github.com/BSteffaniak/bcode` (pinned by `Cargo.lock`; `cargo update -p bcode` to move).                                                                                                                         |
| Destructive approval | Configurable (`assistant.confirm-destructive`): `bcode` (default; bcode's permission card in the chat) or `bcode-and-bproc` (additionally bproc's own signal dialog).                                          |
| In scope             | Read-only tools, process actions, throttle tools, watch-rule tools, headless `bproc ask`.                                                                                                                      |
| Out of scope (later) | "Open in bcode" hand-off.                                                                                                                                                                                      |

## Architecture

### Crates

- `bproc-assistant` (`bproc_assistant`): `attach`/`Attached` (register, create/observe/submit/cancel, `serve`), the tool table (`tools`), the `system_diagnostics` probes (`diagnostics`), command-line redaction (`redact`), instructions and `TurnContext::blocks`. A port of bdata's `attached.rs`/`tools.rs`, without the in-process SDK (bproc has no inline edits), so it needs only the session bridge and the embedded daemon.
- In `bproc`: `assistant/` (behind the `assistant` feature) holds the session glue (`mod.rs`), the host that answers tool calls from the explorer (`host.rs`), and the snapshot-to-transcript feed (`feed.rs`); `ui/explorer/assistant.rs` is the panel, compiled in every build.

Tools never touch `ProcessStore`. As in bdata they ask the host through a
`HostQuery`, and bproc answers from `explorer.store` (`assistant/host.rs`),
returning JSON. A separate models crate was dropped: bproc is the only
consumer of the query types, and the UI only sees bproc's own transcript
types, so builds without the feature compile the same UI and say why the
assistant is unavailable.

### Dependencies

- Root `[workspace.dependencies]`: `bcode`, `bcode_bundled_plugins`, `bcode_session_bridge`, `bcode_session_bridge_embedded`, `bcode_session_bridge_runtime` as git dependencies on bcode's `master` branch.
- Root `[patch.crates-io]`: bcode resolves bmux/MoosicBox/sshenv crates from crates.io and redirects them with its own patch table, which does not propagate. bproc repeats bcode's table (git master), which also unifies with bproc's own git `bmux_*` dependencies.
- `bproc` features: `assistant` and `embedded-bcode` (both default). The embedded bcode bundles bcode's standard plugins, model providers included. Without `assistant`, the panel reports that the build has no assistant.

### Runtime wiring (`tui_runtime.rs`)

- `Message::Assistant(AssistantMsg)`. bcode's bridge and daemon run on Tokio while the TUI runs on switchy_async, so every bcode call runs as a task on a captured Tokio handle and comes back as a message; bridge events are pumped through a `Subscription` (a new key per connection).
- Connecting is lazy: the first time the panel is shown. A message sent while connecting is queued, and the conversation is created on the first message (one conversation per session; Ctrl+N starts a new one).
- Host queries are answered synchronously in `update()` from `explorer.store` (never blocking), except deep detail (`detail::collect`, via `spawn_blocking` + `Command::replace`).
- Actions go out as `UiRequest::Action` with a request id; the matching `Message::Report` answers the pending `ActionRequest` (`pending_actions: BTreeMap<u64, ActionRequest>`). Throttles go through `Effect::Apply`/`Effect::Remove`; watch rules through the existing watch engine and `UiRequest::SaveSettings`.
- `shutdown_embedded(5s)` on exit, alongside the `ExitSignals` cleanup.

## Tools (`bproc.*`)

Read-only (bcode does not ask by default):

| Tool                                                  | Purpose                                                                                                                                                                      |
| ----------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `system_overview`                                     | CPU total/per-core, load vs cores, memory, swap, task counts (zombie/stopped), uptime, capture availability, `permission_limited`.                                            |
| `list_processes {filter, sort, limit, columns, group_by?}` | Rows matching bproc's filter language (`procs/filter.rs`, syntax in the tool description), each keyed `{pid, start_time}`. `group_by: name \| user \| parent` aggregates. |
| `top_consumers {metric, window_secs}`                 | Averages over `MetricHistory` rings rather than one noisy snapshot.                                                                                                           |
| `process_detail {pid, include?}`                      | Static/dynamic fields, connections, children, optional `detail::collect` sections (threads, files, limits, cgroups). Never the environment.                                   |
| `process_tree {pid}`                                  | Ancestors and descendants.                                                                                                                                                    |
| `recent_events {kinds, since}`                        | Spawns, exits, alerts from `EventLog`.                                                                                                                                         |
| `list_watches`, `list_throttles`                      | Current rules and limits.                                                                                                                                                      |
| `validate_filter {query}`                             | Match count or the parse error and hint.                                                                                                                                       |
| `list_screen`                                         | Screen, filter, sort, selection, paused state.                                                                                                                                 |
| `system_diagnostics {probe}`                          | Fixed allowlist: macOS `vm_stat`, `memory_pressure`, `pmset -g therm`, `iostat`; Linux `/proc/pressure/*`, `vmstat`, `iostat`.                                                |

Navigate (read-only class; UI only): `set_filter`, `set_sort`, `select_process`, `switch_screen`, `open_detail`. (`export`, which writes a file, comes with Phase 3.)

Process actions (Phase 2) are split so that approval always covers exact processes:

| Tool                                                                   | Class       | Does                                                                                                   |
| ---------------------------------------------------------------------- | ----------- | ------------------------------------------------------------------------------------------------------ |
| `plan_action {action, pids \| filter, include_children, confirm_large}` | read_only   | Resolves targets to `{pid, start_time}` now, drops protected ones, enforces caps, returns `plan_id`.    |
| `apply_plan {plan_id}`                                                 | mutating    | Renice, affinity (Linux), and the signals CONT/USR1/USR2.                                               |
| `apply_destructive_plan {plan_id}`                                     | mutating    | TERM, KILL, HUP, INT, QUIT, STOP. bproc never offers "always" for it.                                  |

`action` is `{"kind": "signal", "signal": "term"}`, `{"kind": "renice", "nice": 10}`, or
`{"kind": "affinity", "cpus": [0, 1]}`. Splitting the apply tool by risk keeps an
"always allow" given to a renice from ever covering a kill.

Phase 3, also mutating:

| Tool                                                   | Does                                                                                                                         |
| ------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------- |
| `set_throttle {pid, download_bytes_per_sec, upload_bytes_per_sec, traffic}` | Sent through the runtime's effect service like the throttle dialog; answered from the effect's receipt (by sequence). A backend that cannot limit that traffic returns `NEEDS_USER` (the user picks a backend with `t`). |
| `remove_throttle {pid}`                                | Same path.                                                                                                                   |
| `add_watch_rule`                                       | Notify/log rules: target (any, name glob, command text, user, one process), metric key, above/below, threshold, sustain, cooldown. Saved like the Watches screen. |
| `add_signal_watch_rule`                                | The same plus `signal`; destructive (no "always"). `procs::safety::guard_firings` still protects processes and caps signals.  |
| `remove_watch_rule {id}`, `enable_watch_rule {id, enabled}` | Edit rules by id.                                                                                                       |

Export stays a user action for now.

## Safety

1. **Frozen targets.** `plan_action` resolves the filter or pid list to `ProcessKey`s and keeps the plan in the session (`bproc/src/assistant/plans.rs`; single use, five-minute expiry, 16 kept). bproc writes the permission card for the apply call from the plan, so the user sees the exact processes ("SIGTERM (terminate) → bcode-git (123), …"). On approval only those keys are acted on, each re-verified by `actions::execute` (start time), so reused PIDs are skipped. The filter is never re-evaluated after approval. The plan lives in the session, so the action runs without the request ids on `ActionReport` that the plan originally called for.
2. **Protected processes** (`procs::safety`, moved out of `ui::explorer`): PIDs 0/1 (and 2 on Linux), bproc itself (which hosts the embedded bcode), its parent and ancestors (the terminal). The host refuses them with an error the model can read.
3. **Large batches.** More than 50 targets requires `confirm_large: true` from the model and still asks; more than 500 is refused. With `"confirm_destructive": "bcode_and_bproc"`, bproc asks again in its own card (which bcode never sees) after bcode approves a destructive plan.
4. **No "always" for destructive actions.** An unanswered question means no.
5. **Reports reuse the UI path**: `ExplorerState::apply_report` (toast, event log, "Force kill" escalation). The tool result lists successes and failures and, after a terminating signal, the targets still running three seconds later; escalating to KILL is a new plan that asks again.
6. **Root.** Under `sudo` the assistant, its bcode daemon and its sessions run as the invoking user; privileged work goes through bproc's helper ([Privileges](privileges.md)). A bandwidth limit that needs rights answers `NEEDS_ELEVATION` while bproc asks the user, and is applied once they approve. Only a root login without an invoking user runs the assistant as root (`allow-root = true` by default, with a warning indicator). The `bproc.ops` profile has no bcode shell or edit tools unless `assistant.shell = true`.
7. **Privacy.** `share-cmdline: redacted` (default; strips `--token=`, `password`, `secret`, `key=`, ...) / `always` / `never`. Environment variables are never sent. Credential variables are removed from the embedded runtime (`remove-env`).

## UI

- Shared `assistant::view` widget: transcript from `SessionView` (port of bdata's `feed.rs`), tool cards, permission cards, input line (`bmux_text_edit`).
- Hosted as `Screen::Assistant` (fourth tab, key `4`) and as a panel of the Processes screen's panel layout, beside the table and inspector (under them when the terminal is narrower than 110 columns); like any panel it can be resized, dragged elsewhere, minimized, maximized or closed (undocked). `a` docks and focuses it, focuses it when docked, and hides it when focused; clicking elsewhere returns the keyboard to the table. In the panel: Enter sends, Esc stops a running turn (else leaves), Ctrl+N starts a new conversation, Ctrl+R resumes an earlier bproc conversation, Ctrl+O picks the model for this session, PgUp/PgDn and the wheel scroll. Pickers replace the transcript: arrow keys or j/k move, Enter or a click picks, and Esc closes.
- Permission card keys: `y`/enter allow, `a` always (hidden for destructive), `d` never, `n`/esc deny. When the assistant is not visible, a toast with the `!` action jumps to it.
- Root indicator: status-line badge and chat banner.
- Context blocks per turn: stored — screen, filter, sort, short system summary, selected process; request-only — the selected process's command line (subject to `share-cmdline`).

## Configuration

New `assistant` section in `Config` (`#[serde(default)]`, so existing files load):

```json
"assistant": {
  "enabled": true,
  "runtime": "auto",
  "bcode": null,
  "allow_root": true,
  "shell": false,
  "confirm_destructive": "bcode",
  "share_cmdline": "redacted",
  "model": null
}
```

`BCODE_BIN` outranks `bcode`. `model` (`provider/model`) is the default for new turns; Ctrl+O changes it for the session only, and `bproc ask --model` for one question. `shell` adds bcode's `shell.run` to the `bproc.ops` profile, with an instruction to prefer bproc's tools. bcode still asks before each shell command, as its policy says.

## Headless: `bproc ask`

```sh
bproc ask "what's eating my CPU?"
bproc ask --yes "stop the stuck bcode-git processes"
```

`bproc/src/assistant/ask.rs`. A headless `ExplorerState` fed by the process
collector (one-second samples; `--settle 3s` of history before asking, so
`top_consumers` averages mean something) answers the same read-only tools as
the TUI. Navigation, bandwidth-limit and watch-rule tools answer `UNAVAILABLE`.
Watch rules from the config are listed but not run. Plans work. Every
permission bcode asks is refused unless `--yes`. With `--yes`, each one is
asked on the terminal (`[y/N]`, showing the plan's frozen targets), and still
refused when stdin is not a terminal. The answer goes to stdout; tool lines
and notices go to stderr. Ctrl+C cancels the turn.

## Phases

| Phase                 | Scope                                                                                                                               | Done when                                                                                                               |
| --------------------- | ----------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| 0. Groundwork         | Dependency spike (bproc builds with the embedded bridge); move to current bmux master (`terminal-io`, TUI on switchy_async's native runtime); stable host toolchain with nightly only for eBPF; `procs::safety`; skeleton `bproc-assistant` crate. | Build, clippy, tests, TUI smoke pass with and without `assistant`.                                                        |
| 1. Read-only assistant | Models + assistant crates; `assistant` config section; attach/register/serve; read-only and navigate tools; screen + dock UI; root indicator. | "What is making my computer slow" answers from averaged history, memory pressure, load, and diagnostics.                  |
| 2. Process actions    | Request ids on action reports; signal/renice/affinity via preview then act; permission cards; protected processes; caps; `confirm-destructive`. | "Kill all bcode-git processes" lists frozen targets, asks, sends TERM, reports, offers KILL for survivors.                |
| 3. Throttle + watches | Throttle tools via the effect service; watch-rule tools.                                                                            | "Limit Dropbox to 1 MB/s" and "alert me if node > 80% CPU" work.                                                          |
| 4. Headless           | `bproc ask`.                                                                                                                        | One-shot answers on stdout; mutating tools refused without `--yes`.                                                       |
| 5. Polish             | Conversation history, model picker, shell opt-in, docs/README.                                                                      |                                                                                                                         |

## Testing

- Tool handlers against a fake host built with `ProcessStore::from_entries` fixtures: filter resolution, protected-process refusal, large-batch cap, command-line redaction.
- Bridge: port bdata's scripted-bridge tests (register, claim, re-register after `ToolsLost`) and the single-test embedded-bcode binary.
- TUI: `Application::update` tests with a fake `Attached`: a signal reaches `UiRequest::Action` only after approval.
- Live: against a bcode built with the fake provider (`BPROC_TEST_BCODE_BIN`; skipped without it), and `scripts/smoke-tui.py` with the feature on.
