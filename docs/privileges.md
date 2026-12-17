# Privileges

bproc's interface and the assistant it hosts always run as you. Work that needs root or administrator rights runs in a small helper process, the **broker**. bproc talks to it over a private connection that no other process can reach.

## Why

Before this design, `sudo bproc` ran everything as root, including the embedded bcode daemon behind the assistant. That caused several problems:

- The assistant's session files ended up owned by root, so your normal bcode could not read them.
- A root daemon could take over your bcode socket.
- With `assistant.shell` on, the model had a root shell.

Now only the operations that need privileges run privileged, and each one is a typed request that the broker checks.

## Getting administrator rights

| How you start | What happens |
| --- | --- |
| `bproc` | Everything runs as you. When something needs rights (a bandwidth limit, signalling another user's process), bproc asks. You can also ask at any time with `A`, or by clicking the **Admin…** chip. |
| `sudo bproc` | Before anything else starts, bproc forks the broker (which keeps root) and drops itself to your user for good: groups, gid, uid, `HOME`, `USER`. The UI never runs as root. |
| Root login (no `SUDO_USER`), elevated Windows console | There is no user to drop to, so everything runs in-process with full rights, as before. |

The elevation dialog offers the methods this machine supports:

- **sudo**: uses cached credentials when there are any. Otherwise bproc shows a masked password field, checks the password with `sudo -v` first so a wrong one fails right away, then starts the broker. The password is wiped from memory after use.
- **System dialog**: on macOS, the administrator dialog (which offers Touch ID where it is set up). On Linux, `pkexec`, when a polkit agent can show a prompt.
- **UAC**: on Windows.

bproc stays in the terminal for all of these. Cancelling, or a wrong password, leaves bproc unprivileged with a clear message.

The **Admin** chip shows the current state and how the rights were obtained, for example `Admin (sudo)`. Clicking it, or pressing `A` while elevated, offers **Give back**: this stops the broker, and its limits wait until bproc is elevated again.

## What the broker does

Each capability is an operation in `bproc/src/privileged/ops`:

| Area | Operations | Without the broker |
| --- | --- | --- |
| Bandwidth limits | apply, remove, list, backend selection and info, cleanup, availability | Asks for elevation |
| Processes | signal, renice, affinity, deep details, process-table samples | Run as you, limited to your processes |
| Network | packet capture with socket attribution (a feed), socket-mapper switching | Run as you (capture may be unavailable) |
| Housekeeping | `RepairOwnership`: gives back files that earlier `sudo bproc` runs left owned by root | Asks for elevation |

The broker re-checks every process target (PID plus start time) and refuses to signal itself, the UI, the UI's ancestors (your shell and terminal) and PID 0/1, even when asked to.

When bproc exits, crashes or gives the rights back, the connection closes. The broker then removes every limit it applied, stops capture and exits. It ignores terminal signals (Ctrl+C, hangup), so it is never interrupted halfway through cleanup.

### Files left over from earlier versions

At startup bproc looks for files owned by root in bcode's state and config directories (`~/.local/state/bcode`, `~/.config/bcode`, or their `XDG_*` equivalents) and in bproc's own config directory. If it finds any, a toast offers **Fix**. The broker then hands them back to you. It only touches paths inside your home directory, only changes files owned by root, and never follows symlinks.

## The connection

The protocol is in the `bproc-broker` crate. Messages are length-prefixed JSON frames carrying requests (one answer each) and feeds (a stream of items with a control channel). The connection is always private to the bproc that started the broker:

| Launch | Transport | Why only this bproc can use it |
| --- | --- | --- |
| `sudo bproc` | A `socketpair` created before `fork` | Nothing else holds either end. |
| sudo, pkexec | The broker's stdin/stdout | Pipes owned by the launching bproc. A preamble marks where the protocol starts, so a password line sudo left unread is skipped. |
| macOS dialog | A Unix socket in a fresh `0700` directory | Peer credentials must be root, and the broker must present a one-time token. |
| Windows UAC | A named pipe (`FIRST_PIPE_INSTANCE`, no remote clients) | The client's process ID must be the one UAC started, and it must present a one-time token. |

Both sides exchange a build ID (version, executable size and modification time) and refuse a mismatch, so a broker from a binary that was rebuilt in the meantime never serves a newer UI.

## Adding a privileged operation

1. Define a request type with `NAME`, `PRIVILEGE` (`Required` or `Preferred`) and `Output`, and implement `Handler<BrokerCtx>` for it in `privileged/ops`. Put any state it needs in `BrokerCtx`.
2. Register it in `privileged::registry()`.
3. Call it with `privileges().call(request)` from a plain or blocking thread, or `call_async` from async code. It runs in the broker when there is one, and otherwise in-process, or fails with `NeedsElevation` if it is `Required`. A broker call blocks on a channel, so do not make one on a runtime worker thread (the UI's update loop).

For a continuous source, implement `Stream` plus `StreamHandler<BrokerCtx>` instead, and open it with `privileges().open(…)`.

Tests can run any operation in-process (`bproc_broker::Local`), or through bproc's real broker over an in-memory pipe (`privileged::tests`), or through the real `bproc __broker --stdio` process (`tests/broker_process.rs`; the helper refuses to start without rights unless `BPROC_BROKER_UNPRIVILEGED` is set, which only tests do).
