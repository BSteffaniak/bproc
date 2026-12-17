//! User Account Control: start `bproc __broker` elevated and let it connect
//! back over a named pipe that only it can claim (the client's process ID
//! must be the one UAC started, and it must present the token).

use super::{Elevated, PROMPT_TIMEOUT, broker_args};
use crate::privileged::build_id;
use bproc_broker::Client;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::windows::named_pipe::ServerOptions;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Pipes::GetNamedPipeClientProcessId;
use windows::Win32::System::Threading::GetProcessId;
use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::PCWSTR;

/// Whether this process runs elevated.
pub fn is_elevated() -> bool {
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    // SAFETY: querying our own token into a correctly sized buffer.
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut length = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(std::ptr::from_mut(&mut elevation).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut length,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Quote one argument the way `CommandLineToArgvW` reads it back.
fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut quoted = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            c => {
                quoted.push_str(&"\\".repeat(backslashes));
                quoted.push(c);
                backslashes = 0;
            }
        }
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}

/// Ask UAC to start `file params` elevated; the started process and its ID.
fn launch(file: &str, params: &str) -> Result<(Launched, u32), String> {
    let verb = wide("runas");
    let file = wide(file);
    let params = wide(params);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: `info` and the strings it points to outlive the call.
    unsafe { ShellExecuteExW(&mut info) }.map_err(|e| {
        if e.code().0 as u32 == 0x800704C7 {
            "Authorization was cancelled".to_string()
        } else {
            format!("UAC failed: {e}")
        }
    })?;
    let launched = Launched(info.hProcess);
    // SAFETY: valid process handle from ShellExecuteExW.
    let pid = unsafe { GetProcessId(launched.0) };
    Ok((launched, pid))
}

/// The process UAC started; closed when dropped.
struct Launched(HANDLE);
// SAFETY: a process handle may be used and closed from any thread.
unsafe impl Send for Launched {}
unsafe impl Sync for Launched {}
impl Drop for Launched {
    fn drop(&mut self) {
        // SAFETY: we own this handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub async fn via_uac(_reason: &str) -> Result<Elevated, String> {
    let token = super::token()?;
    let name = format!(
        r"\\.\pipe\bproc-broker-{}-{}",
        std::process::id(),
        &token[..12]
    );
    let server = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .create(&name)
        .map_err(|e| format!("cannot create {name}: {e}"))?;

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let params = broker_args(&["--pipe", &name, "--token", &token])
        .iter()
        .map(|a| quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    let (launched, expected_pid) = launch(&exe.to_string_lossy(), &params)?;

    tokio::time::timeout(PROMPT_TIMEOUT, server.connect())
        .await
        .map_err(|_| "The privileged helper did not connect".to_string())?
        .map_err(|e| e.to_string())?;
    let mut client_pid = 0u32;
    {
        use std::os::windows::io::AsRawHandle;
        let handle = HANDLE(server.as_raw_handle());
        // SAFETY: querying a connected pipe we own.
        unsafe { GetNamedPipeClientProcessId(handle, &mut client_pid) }
            .map_err(|e| e.to_string())?;
    }
    if client_pid != expected_pid {
        return Err("Refused a helper that UAC did not start".into());
    }
    let (read, write) = tokio::io::split(server);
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
    Ok(Elevated {
        client,
        keepalive: Some(Box::new(launched)),
    })
}

#[cfg(test)]
mod tests {
    use super::quote;

    #[test]
    fn quoting_round_trips_spaces_and_quotes() {
        assert_eq!(quote("plain"), "plain");
        assert_eq!(
            quote(r"C:\Program Files\bproc.exe"),
            r#""C:\Program Files\bproc.exe""#
        );
        assert_eq!(quote(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote(r"trailing\ "), r#""trailing\ ""#);
    }
}
