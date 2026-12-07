# bproc assistant (embedded bcode) — plan

Status: planned. Phase 0 in progress.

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
| Running as root      | Configurable (`assistant.allow-root`), **allowed by default**, with a visible warning indicator (status-line badge and a banner in the chat) while the assistant runs as root.                                  |
| Diagnostics          | `bproc.system_diagnostics` (a fixed allowlist of read-only probes) by default; bcode's shell tool can be added to the `bproc.ops` profile with `assistant.shell = true`, still gated by bcode's permissions.   |
| Build                | In the default build (`assistant`, `embedded-bcode`, `assistant-openai` default features); `--no-default-features` builds without it.                                                                         |
| bcode dependency     | Sibling path `../bcode` during development (like bdata); switch to git once published.                                                                                                                         |
| Destructive approval | Configurable (`assistant.confirm-destructive`): `bcode` (default; bcode's permission card in the chat) or `bcode-and-bproc` (additionally bproc's own signal dialog).                                          |
| In scope             | Read-only tools, process actions, throttle tools, watch-rule tools, headless `bproc ask`.                                                                                                                      |
| Out of scope (later) | "Open in bcode" hand-off.                                                                                                                                                                                      |

## Architecture

### Crates

- `bproc-assistant-models` (`bproc_assistant_models`): wire types only (serde + schemars): `SystemSummary`, `ProcessSummary`, `ProcessGroup`, `EventSummary`, `WatchSummary`, `ThrottleSummary`, `ScreenSummary`, `AppAction`, `ActionRisk { Navigate, Setup, Destructive }`, `ActionPreview`, `AssistantSettings` and its policy enums.
- `bproc-assistant` (`bproc_assistant`): `attach`/`Attached` (register, create/list/observe/submit/cancel, `serve`), tool specs and handlers, instructions, `TurnContext::blocks`. A port of bdata's `attached.rs`, `lib.rs`, and `tools.rs`.

Tools never touch `ProcessStore`. As in bdata they ask the host through
`AssistantUpdate::{Host, Act, Ask}` channels, and the bproc binary answers from
`explorer.store` in a new `bproc/src/assistant/` module that maps `Row` to the
summary types. So the assistant crates depend only on the models crate and
bcode, and bproc needs no library split.

### Dependencies

- Root `[workspace.dependencies]`: `bcode`, `bcode_bundled_plugins`, `bcode_session_bridge`, `bcode_session_bridge_embedded`, `bcode_session_bridge_runtime` as path dependencies on `../bcode/packages/...`.
- Root `[patch.crates-io]`: bcode resolves bmux/MoosicBox/sshenv crates from crates.io and redirects them with its own patch table, which does not propagate. bproc repeats bcode's table (git master), which also unifies with bproc's own git `bmux_*` dependencies.
- `bproc` features: `assistant` (default), `embedded-bcode` (default), `assistant-openai` (default), `assistant-bedrock`. Without `assistant`, a stub module reports that the build has no assistant.

### Runtime wiring (`tui_runtime.rs`)

- `Message::Assistant(AssistantMsg)`; attach + register via `Command::concurrent`; `Attached::serve` as `Subscription` key `"assistant"`.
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

Navigate (read-only class; UI only): `set_filter`, `set_sort`, `select_process`, `switch_screen`, `open_detail`, `export`.

Mutating (bcode asks):

| Tool                                                        | Risk                                                    |
| ----------------------------------------------------------- | ------------------------------------------------------- |
| `signal_processes {targets \| filter, signal, include_children}` | Destructive for TERM/KILL/STOP; Setup for CONT/HUP/INT/USR* |
| `renice`, `set_affinity` (Linux)                            | Setup                                                   |
| `throttle_process`, `remove_throttle`                       | Setup                                                   |
| `add_watch_rule`, `remove_watch_rule`                       | Setup; a rule whose action signals is Destructive       |

## Safety

1. **Frozen targets.** A mutating tool first sends `HostQuery::Preview`; the host resolves the filter or pid list to `ProcessKey`s and the permission question lists exactly those. On approval only those keys are acted on, each re-verified by `actions::execute` (start time), so reused PIDs are skipped. The filter is never re-evaluated after approval.
2. **Protected processes** (`procs::safety`, moved out of `ui::explorer`): PIDs 0/1 (and 2 on Linux), bproc itself (which hosts the embedded bcode), its parent and ancestors (the terminal). The host refuses them with an error the model can read.
3. **Large batches.** More than 50 targets requires `confirm_large: true` from the model and still asks. With `confirm-destructive = "bcode-and-bproc"`, bproc's `SignalDialog` (second press for large trees) is shown after bcode approves.
4. **No "always" for destructive actions.** An unanswered question means no.
5. **Reports reuse the UI path**: report, toast, event log, "Force kill" escalation. The tool result lists successes, failures, and permission errors; escalating to KILL is a new call that asks again.
6. **Root.** Allowed by default (`allow-root = true`) with a warning indicator; bcode's store and credentials come from the invoking user's home (`sudo_invoker`). The `bproc.ops` profile has no bcode shell or edit tools unless `assistant.shell = true`.
7. **Privacy.** `share-cmdline: redacted` (default; strips `--token=`, `password`, `secret`, `key=`, ...) / `always` / `never`. Environment variables are never sent. Credential variables are removed from the embedded runtime (`remove-env`).

## UI

- Shared `assistant::view` widget: transcript from `SessionView` (port of bdata's `feed.rs`), tool cards, permission cards, input line (`bmux_text_edit`).
- Hosted as `Screen::Assistant` (fourth tab) and as a dock panel beside the table using the dock layout; focus moves in and out of the dock (`a` toggles/focuses, `esc` stops a turn or returns focus).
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
  "allow-root": true,
  "shell": false,
  "confirm-destructive": "bcode",
  "share-cmdline": "redacted",
  "max-tool-rounds": null
}
```

Plus `--bcode <path>` and `BCODE_BIN` (precedence: flag, env, config), editable policies in the F2 settings overlay.

## Headless: `bproc ask`

`bproc ask "what's eating my CPU?"` runs the collector and network monitor in
process, attaches the same runtime and tools, streams the answer to stdout, and
refuses mutating tools unless `--yes` (then still subject to bcode's
permissions, answered on the terminal). Requires making `cli::sample_store`
reusable and a host implementation that is not the TUI.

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
