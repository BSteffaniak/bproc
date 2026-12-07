//! `system_diagnostics`: the operating system's own read-only probes, for
//! what bproc does not measure (memory pressure, swap activity, disk I/O,
//! thermal throttling, pressure stalls). Each probe is a fixed command or a
//! fixed set of files; the model picks a probe, never a command line.

use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::HostAnswer;
use crate::tools::tool_error;

/// Longest a probe runs.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// Most output bytes returned per probe (the tail is kept).
const MAX_OUTPUT: usize = 12 * 1024;

/// A diagnostics probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Probe {
    /// Memory pressure and swap usage (macOS `memory_pressure -Q`, `sysctl
    /// vm.swapusage`; Linux `/proc/meminfo`).
    Memory,
    /// Paging and swapping activity over two seconds (macOS `vm_stat`, Linux
    /// `vmstat`).
    VmStats,
    /// Disk throughput over two seconds (`iostat`).
    DiskIo,
    /// Thermal and power throttling (macOS `pmset -g therm`, Linux thermal
    /// zones).
    Thermal,
    /// Pressure stall information: time tasks waited on CPU, memory, and I/O
    /// (Linux `/proc/pressure`).
    Pressure,
}

/// One step of a probe.
enum Step {
    Command(&'static str, &'static [&'static str]),
    File(&'static str),
    /// Every file matching `dir/*/name`, labelled by its directory.
    Glob(&'static str, &'static str),
}

/// What `probe` runs on this platform (empty: unsupported here).
fn steps(probe: Probe) -> Vec<Step> {
    use Step::{Command, File, Glob};
    if cfg!(target_os = "macos") {
        match probe {
            Probe::Memory => vec![
                Command("memory_pressure", &["-Q"]),
                Command("sysctl", &["vm.swapusage", "vm.compressor_mode"]),
            ],
            Probe::VmStats => vec![Command("vm_stat", &["-c", "3", "1"])],
            Probe::DiskIo => vec![Command("iostat", &["-d", "-c", "3", "-w", "1"])],
            Probe::Thermal => vec![Command("pmset", &["-g", "therm"])],
            Probe::Pressure => Vec::new(),
        }
    } else if cfg!(target_os = "linux") {
        match probe {
            Probe::Memory => vec![File("/proc/meminfo"), File("/proc/swaps")],
            Probe::VmStats => vec![Command("vmstat", &["-w", "1", "3"])],
            Probe::DiskIo => vec![Command("iostat", &["-dxy", "1", "2"])],
            Probe::Thermal => vec![
                Glob("/sys/class/thermal", "type"),
                Glob("/sys/class/thermal", "temp"),
            ],
            Probe::Pressure => vec![
                File("/proc/pressure/cpu"),
                File("/proc/pressure/memory"),
                File("/proc/pressure/io"),
            ],
        }
    } else {
        Vec::new()
    }
}

/// Run `probe` and return its output for the model.
pub async fn run(probe: Probe) -> HostAnswer {
    let steps = steps(probe);
    if steps.is_empty() {
        return Err(tool_error(
            "UNSUPPORTED",
            format!(
                "The {} probe is not available on {}",
                serde_json::to_value(probe)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_string))
                    .unwrap_or_default(),
                std::env::consts::OS
            ),
        ));
    }
    let mut sections = Vec::new();
    for step in steps {
        let (label, output) = match step {
            Step::Command(program, args) => (
                format!("$ {program} {}", args.join(" ")),
                command(program, args).await,
            ),
            Step::File(path) => (path.to_string(), read(path).await),
            Step::Glob(dir, name) => (format!("{dir}/*/{name}"), glob(dir, name).await),
        };
        sections.push(serde_json::json!({
            "source": label,
            "output": tail(&output.unwrap_or_else(|error| format!("unavailable: {error}"))),
        }));
    }
    Ok(serde_json::json!({ "probe": probe, "results": sections }))
}

async fn command(program: &str, args: &[&str]) -> Result<String, String> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(PROBE_TIMEOUT, command.output())
        .await
        .map_err(|_| format!("timed out after {}s", PROBE_TIMEOUT.as_secs()))?
        .map_err(|error| error.to_string())?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.trim().is_empty() {
        text.push_str(&stderr);
    }
    if !output.status.success() && text.trim().is_empty() {
        return Err(format!("exited with {}", output.status));
    }
    Ok(text)
}

async fn read(path: &str) -> Result<String, String> {
    tokio::fs::read_to_string(path)
        .await
        .map_err(|error| error.to_string())
}

async fn glob(dir: &str, name: &str) -> Result<String, String> {
    let mut entries = tokio::fs::read_dir(dir)
        .await
        .map_err(|error| error.to_string())?;
    let mut lines = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path().join(name);
        if let Ok(text) = tokio::fs::read_to_string(&path).await {
            lines.push(format!(
                "{}: {}",
                entry.file_name().to_string_lossy(),
                text.trim()
            ));
        }
    }
    lines.sort();
    Ok(lines.join("\n"))
}

/// The last [`MAX_OUTPUT`] bytes of `text`.
fn tail(text: &str) -> String {
    let text = text.trim_end();
    let mut start = text.len().saturating_sub(MAX_OUTPUT);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_run_fixed_programs_only() {
        let allowed = [
            "memory_pressure",
            "sysctl",
            "vm_stat",
            "iostat",
            "pmset",
            "vmstat",
        ];
        for probe in [
            Probe::Memory,
            Probe::VmStats,
            Probe::DiskIo,
            Probe::Thermal,
            Probe::Pressure,
        ] {
            for step in steps(probe) {
                match step {
                    Step::Command(program, _) => assert!(allowed.contains(&program)),
                    Step::File(path) | Step::Glob(path, _) => {
                        assert!(path.starts_with("/proc/") || path.starts_with("/sys/"));
                    }
                }
            }
        }
    }

    #[test]
    fn output_keeps_the_tail_on_a_char_boundary() {
        let long = format!("{}é", "x".repeat(MAX_OUTPUT));
        let cut = tail(&long);
        assert!(cut.len() <= MAX_OUTPUT && cut.ends_with('é'));
    }

    #[tokio::test]
    async fn unsupported_probes_say_so() {
        if cfg!(target_os = "macos") {
            let Err(error) = run(Probe::Pressure).await else {
                panic!("pressure ran on macOS");
            };
            assert_eq!(error.code, "UNSUPPORTED");
            assert!(error.message.contains("pressure"));
        }
    }
}
