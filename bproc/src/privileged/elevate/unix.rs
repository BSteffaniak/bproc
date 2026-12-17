//! sudo, pkexec and the macOS administrator dialog.

use super::{Elevated, Method, PROMPT_TIMEOUT, Probe, broker_args};
use crate::privileged::build_id;
use bproc_broker::Client;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

/// Find a program even when `PATH` is sudo's minimal one.
fn find(program: &str) -> Option<PathBuf> {
    let extra = [
        "/run/wrappers/bin", // NixOS setuid wrappers
        "/usr/bin",
        "/bin",
        "/usr/sbin",
        "/usr/local/bin",
        "/opt/homebrew/bin",
    ];
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .chain(extra.iter().map(PathBuf::from))
        .map(|dir| dir.join(program))
        .find(|path| path.is_file())
}

fn has_display() -> bool {
    std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

pub async fn probe() -> Probe {
    let mut methods = Vec::new();
    let mut sudo_ready = false;
    if let Some(sudo) = find("sudo") {
        methods.push(Method::Sudo);
        let check = Command::new(sudo)
            .args(["-n", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .status();
        sudo_ready = matches!(
            tokio::time::timeout(Duration::from_secs(5), check).await,
            Ok(Ok(status)) if status.success()
        );
    }
    // macOS: the administrator dialog; Linux: polkit, when a desktop can show it.
    let dialog = if cfg!(target_os = "macos") {
        find("osascript").is_some()
    } else {
        cfg!(target_os = "linux") && find("pkexec").is_some() && has_display()
    };
    if dialog {
        methods.push(Method::Dialog);
    }
    Probe {
        methods,
        sudo_ready,
    }
}

/// Lines a launcher wrote to stderr, kept to explain a failure.
#[derive(Clone, Default)]
struct Diagnostics(Arc<Mutex<Vec<String>>>);

impl Diagnostics {
    /// Drain `child`'s stderr for its whole life (a full pipe would block it).
    fn collect(child: &mut Child) -> Self {
        let diagnostics = Self::default();
        if let Some(stderr) = child.stderr.take() {
            let lines = Arc::clone(&diagnostics.0);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    let mut lines = lines.lock().unwrap_or_else(|p| p.into_inner());
                    if lines.len() < 50 {
                        lines.push(line);
                    }
                }
            });
        }
        diagnostics
    }

    fn explain(&self, fallback: &str) -> String {
        let lines = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let text = lines.join("\n");
        if text.contains("incorrect password") || text.contains("Sorry, try again") {
            "Incorrect password".into()
        } else if text.contains("a password is required") {
            "sudo needs your password".into()
        } else if text.contains("not in the sudoers") || text.contains("may not run sudo") {
            "Your account is not allowed to use sudo".into()
        } else if text.contains("dismissed") || text.contains("Not authorized") {
            "Authorization was cancelled".into()
        } else {
            lines
                .iter()
                .rev()
                .find(|l| !l.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| fallback.to_string())
        }
    }
}

/// A launcher process kept alive (and reaped) for the broker's lifetime.
struct Launcher {
    _child: Mutex<Child>,
}

/// Overwrite a secret before freeing it.
fn wipe(secret: &mut String) {
    // SAFETY: zero bytes are valid UTF-8.
    unsafe { secret.as_bytes_mut().fill(0) };
    secret.clear();
}

/// Connect to a broker on `child`'s stdin/stdout.
async fn connect_child(mut child: Child, diagnostics: Diagnostics) -> Result<Elevated, String> {
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err("the privileged helper has no pipes".into());
    };
    let build = build_id();
    let connected = tokio::time::timeout(PROMPT_TIMEOUT, Client::connect(stdout, stdin, &build));
    tokio::select! {
        connected = connected => match connected {
            Ok(Ok(client)) => Ok(Elevated {
                client,
                keepalive: Some(Box::new(Launcher {
                    _child: Mutex::new(child),
                })),
            }),
            Ok(Err(error)) => {
                let _ = child.kill().await;
                tokio::time::sleep(Duration::from_millis(100)).await;
                Err(diagnostics.explain(&error.to_string()))
            }
            Err(_) => {
                let _ = child.kill().await;
                Err("Timed out waiting for authorization".into())
            }
        },
        // The launcher gave up (wrong password, cancelled prompt).
        status = child.wait() => {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let fallback = match status {
                Ok(status) => format!("authorization failed ({status})"),
                Err(error) => error.to_string(),
            };
            Err(diagnostics.explain(&fallback))
        }
    }
}

fn exe() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| format!("cannot locate bproc's executable: {e}"))
}

pub async fn via_sudo(password: Option<String>) -> Result<Elevated, String> {
    let sudo = find("sudo").ok_or("sudo is not installed")?;
    let exe = exe()?;
    let args = broker_args(&["--stdio"]);

    // A typed password is checked on its own first, so a wrong one fails
    // fast (sudo would otherwise keep reading attempts from the protocol).
    let mut password = password.filter(|p| !p.is_empty());
    if let Some(secret) = password.as_mut() {
        let mut check = Command::new(&sudo)
            .args(["-S", "-p", "", "-v"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|e| format!("cannot run sudo: {e}"))?;
        let diagnostics = Diagnostics::collect(&mut check);
        if let Some(mut stdin) = check.stdin.take() {
            let mut line = format!("{secret}\n");
            let _ = stdin.write_all(line.as_bytes()).await;
            wipe(&mut line);
        }
        let status = tokio::time::timeout(PROMPT_TIMEOUT, check.wait())
            .await
            .map_err(|_| "sudo did not answer".to_string())?
            .map_err(|e| e.to_string())?;
        if !status.success() {
            tokio::time::sleep(Duration::from_millis(50)).await;
            wipe(secret);
            return Err(diagnostics.explain("Incorrect password"));
        }
    }

    // Credentials are cached now (or sudo never needed them).
    let spawn = |non_interactive: bool| {
        let mut command = Command::new(&sudo);
        if non_interactive {
            command.arg("-n");
        } else {
            command.args(["-S", "-p", ""]);
        }
        command
            .arg("--")
            .arg(&exe)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(false)
            .spawn()
            .map_err(|e| format!("cannot run sudo: {e}"))
    };
    let mut child = spawn(true)?;
    let diagnostics = Diagnostics::collect(&mut child);
    let result = connect_child(child, diagnostics.clone()).await;
    let result = match (result, password.as_mut()) {
        // sudoers without credential caching: hand the password over again.
        (Err(_), Some(secret)) => {
            let mut child = spawn(false)?;
            let diagnostics = Diagnostics::collect(&mut child);
            if let Some(stdin) = child.stdin.as_mut() {
                let mut line = format!("{secret}\n");
                let _ = stdin.write_all(line.as_bytes()).await;
                wipe(&mut line);
            }
            connect_child(child, diagnostics).await
        }
        (result, _) => result,
    };
    if let Some(secret) = password.as_mut() {
        wipe(secret);
    }
    result
}

pub async fn via_dialog(reason: &str) -> Result<Elevated, String> {
    if cfg!(target_os = "macos") {
        via_macos_dialog(reason).await
    } else {
        via_pkexec().await
    }
}

async fn via_pkexec() -> Result<Elevated, String> {
    let pkexec = find("pkexec").ok_or("pkexec is not installed")?;
    let mut child = Command::new(pkexec)
        .arg(exe()?)
        .args(broker_args(&["--stdio"]))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(false)
        .spawn()
        .map_err(|e| format!("cannot run pkexec: {e}"))?;
    let diagnostics = Diagnostics::collect(&mut child);
    connect_child(child, diagnostics).await
}

/// AppleScript string literal.
fn applescript_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// POSIX shell single-quoted word.
fn shell_word(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// The administrator dialog runs the broker detached; it connects back to a
/// socket only this user can reach and proves itself with a token.
async fn via_macos_dialog(reason: &str) -> Result<Elevated, String> {
    use std::os::unix::fs::PermissionsExt;
    let token = super::token()?;
    let dir = std::env::temp_dir().join(format!(
        "bproc-elevate-{}-{}",
        std::process::id(),
        &token[..8]
    ));
    std::fs::create_dir(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let cleanup = scopeguard(dir.clone());
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| e.to_string())?;
    let socket = dir.join("broker.sock");
    let listener = tokio::net::UnixListener::bind(&socket).map_err(|e| e.to_string())?;

    let mut words = vec![shell_word(&exe()?.to_string_lossy())];
    let socket_text = socket.to_string_lossy().into_owned();
    words.extend(
        broker_args(&["--connect", &socket_text, "--token", &token])
            .iter()
            .map(|a| shell_word(a)),
    );
    let command = format!("{} >/dev/null 2>&1 &", words.join(" "));
    let script = format!(
        "do shell script {} with prompt {} with administrator privileges",
        applescript_string(&command),
        applescript_string(&format!("bproc needs administrator rights. {reason}"))
    );
    let output = tokio::time::timeout(
        PROMPT_TIMEOUT,
        Command::new("osascript").args(["-e", &script]).output(),
    )
    .await
    .map_err(|_| "Timed out waiting for authorization".to_string())?
    .map_err(|e| format!("cannot run osascript: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(if stderr.contains("-128") {
            "Authorization was cancelled".into()
        } else {
            stderr.trim().to_string()
        });
    }

    let (stream, _) = tokio::time::timeout(Duration::from_secs(15), listener.accept())
        .await
        .map_err(|_| "The privileged helper did not connect".to_string())?
        .map_err(|e| e.to_string())?;
    let credentials = stream.peer_cred().map_err(|e| e.to_string())?;
    if credentials.uid() != 0 {
        return Err("Refused a helper that is not running as root".into());
    }
    let (read, write) = stream.into_split();
    let mut read = BufReader::new(read);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), read.read_line(&mut line))
        .await
        .map_err(|_| "The privileged helper did not identify itself".to_string())?
        .map_err(|e| e.to_string())?;
    if line.trim_end() != token {
        return Err("Refused a helper with the wrong token".into());
    }
    let client = Client::connect(read, write, &build_id())
        .await
        .map_err(|e| e.to_string())?;
    drop(cleanup);
    Ok(Elevated {
        client,
        keepalive: None,
    })
}

/// Removes the rendezvous directory when dropped.
struct DirGuard(PathBuf);
impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn scopeguard(dir: PathBuf) -> DirGuard {
    DirGuard(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_survives_hostile_paths() {
        assert_eq!(shell_word("a'b"), "'a'\\''b'");
        assert_eq!(
            applescript_string(r#"say "hi" \ bye"#),
            r#""say \"hi\" \\ bye""#
        );
    }
}
