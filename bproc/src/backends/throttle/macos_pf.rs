//! Shared PF + dummynet controller behind the macOS `dnctl` throttle backends.
//!
//! macOS shapes traffic with dummynet pipes (`dnctl`) that PF rules feed
//! packets into. PF cannot match by process, so every throttled process gets
//! one pipe per direction and one rule per socket it (or any descendant)
//! owns. A background thread rescans sockets once a second and reloads the
//! rules when they change, so new connections are picked up and closed ones
//! drop out.
//!
//! Safety properties:
//! - The main PF ruleset is never replaced. All rules live in our own anchor,
//!   `com.apple/bproc`, which the stock `/etc/pf.conf` already evaluates via
//!   `dummynet-anchor "com.apple/*"`. Other tools' anchors keep working.
//! - PF is enabled with a reference (`pfctl -E`) and released with that token
//!   (`pfctl -X`), so PF returns to whatever state it was in before.
//! - Upload and download share one ruleset; loading one never drops the other.
//! - Pipes come from a reserved range, and leftovers from a crashed run are
//!   removed before the first throttle is applied.

use crate::process::TrafficType;
use anyhow::{Context, Result, anyhow, bail};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::net::IpAddr;
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

/// PF anchor holding every bproc rule. Nested under `com.apple` because the
/// stock main ruleset only evaluates dummynet rules in anchors it references.
pub const ANCHOR: &str = "com.apple/bproc";

/// Reserved dummynet pipe numbers.
const PIPE_BASE: u32 = 45_000;
const PIPE_END: u32 = 46_000;

const PFCTL: &str = "/sbin/pfctl";
const DNCTL: &str = "/usr/sbin/dnctl";

/// Whether the PF and dummynet tools exist (cheap: no process is spawned).
pub fn tools_installed() -> bool {
    std::path::Path::new(PFCTL).exists() && std::path::Path::new(DNCTL).exists()
}

/// Why bandwidth limits cannot be applied right now, phrased for the user.
pub fn unavailable_reason_now() -> Option<String> {
    unavailable_reason(&SystemHost)
}

/// How often connections are rescanned.
const RESCAN_INTERVAL: Duration = Duration::from_secs(1);

/// Addresses bproc calls "local" (see `traffic_classifier`), as a PF table.
const LOCAL_TABLE: &str = "table <bproc_local> const { 10.0.0.0/8, 172.16.0.0/12, \
192.168.0.0/16, 127.0.0.0/8, 169.254.0.0/16, 192.0.2.0/24, 198.51.100.0/24, \
203.0.113.0/24, 255.255.255.255, 0.0.0.0, ::1, ::, fe80::/10, fc00::/7 }";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Direction {
    Upload,
    Download,
}

impl Direction {
    fn label(self) -> &'static str {
        match self {
            Direction::Upload => "upload",
            Direction::Download => "download",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Protocol {
    Tcp,
    Udp,
}

/// One Internet socket, as seen from the process that owns it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Socket {
    pub protocol: Protocol,
    pub local: IpAddr,
    pub local_port: u16,
    /// Unspecified for listening TCP and unconnected UDP sockets.
    pub remote: IpAddr,
    pub remote_port: u16,
}

impl Socket {
    fn is_connected(&self) -> bool {
        !self.remote.is_unspecified() && self.remote_port != 0
    }
}

/// What the controller needs from the operating system. Faked in tests.
pub trait Host: Send {
    fn is_root(&self) -> bool;
    fn tools_installed(&self) -> bool;
    fn run(&self, program: &str, args: &[&str], stdin: Option<&str>) -> Result<Output>;
    /// Sockets per throttled PID, including those of descendants that are not
    /// themselves throttled (a descendant is attributed to its nearest
    /// throttled ancestor).
    fn sockets(&self, roots: &BTreeSet<i32>) -> Result<BTreeMap<i32, BTreeSet<Socket>>>;
}

#[derive(Debug, Clone)]
struct Throttle {
    name: String,
    pipe: u32,
    limit: u64,
    traffic: TrafficType,
}

pub struct Controller {
    host: Box<dyn Host>,
    throttles: BTreeMap<(i32, Direction), Throttle>,
    /// Rules currently loaded into the anchor (`None`: anchor not ours yet).
    loaded: Option<String>,
    /// PF enable reference held while any throttle exists.
    token: Option<String>,
    /// Stale state from an earlier run has been cleared.
    prepared: bool,
    monitor_running: bool,
}

impl Controller {
    pub fn new(host: Box<dyn Host>) -> Self {
        Self {
            host,
            throttles: BTreeMap::new(),
            loaded: None,
            token: None,
            prepared: false,
            monitor_running: false,
        }
    }

    /// Why throttling cannot work right now, phrased for the user.
    pub fn unavailable_reason(&self) -> Option<String> {
        unavailable_reason(self.host.as_ref())
    }

    /// Apply or change a limit. Changing an existing limit reconfigures its
    /// pipe in place, so the process is never briefly unthrottled.
    pub fn set_limit(
        &mut self,
        pid: i32,
        name: String,
        direction: Direction,
        limit: u64,
        traffic: TrafficType,
    ) -> Result<()> {
        if limit == 0 {
            bail!("A bandwidth limit must be greater than zero");
        }
        if let Some(reason) = self.unavailable_reason() {
            bail!(reason);
        }
        self.prepare()?;

        let pipe = match self.throttles.get(&(pid, direction)) {
            Some(existing) => existing.pipe,
            None => self.free_pipe()?,
        };
        self.configure_pipe(pipe, limit)?;
        let previous = self.throttles.insert(
            (pid, direction),
            Throttle {
                name,
                pipe,
                limit,
                traffic,
            },
        );
        if let Err(error) = self.refresh() {
            // Leave things as they were before this call.
            match previous {
                Some(previous) => {
                    let _ = self.configure_pipe(pipe, previous.limit);
                    self.throttles.insert((pid, direction), previous);
                }
                None => {
                    self.throttles.remove(&(pid, direction));
                    self.delete_pipe(pipe);
                }
            }
            let _ = self.refresh();
            return Err(error);
        }
        Ok(())
    }

    pub fn remove(&mut self, pid: i32, direction: Direction) -> Result<()> {
        let throttle = self
            .throttles
            .remove(&(pid, direction))
            .ok_or_else(|| anyhow!("PID {pid} has no {} limit", direction.label()))?;
        // Drop the rules before the pipe so no rule points at a missing pipe.
        let result = self.refresh();
        self.delete_pipe(throttle.pipe);
        result
    }

    /// Remove every limit in one direction (backend shutdown).
    pub fn remove_all(&mut self, direction: Direction) -> Result<()> {
        let removed: Vec<_> = self
            .throttles
            .keys()
            .filter(|(_, d)| *d == direction)
            .copied()
            .collect();
        let pipes: Vec<u32> = removed
            .iter()
            .filter_map(|key| self.throttles.remove(key))
            .map(|t| t.pipe)
            .collect();
        let result = self.refresh();
        for pipe in pipes {
            self.delete_pipe(pipe);
        }
        result
    }

    pub fn limits(&self, direction: Direction) -> HashMap<i32, u64> {
        self.throttles
            .iter()
            .filter(|((_, d), _)| *d == direction)
            .map(|((pid, _), t)| (*pid, t.limit))
            .collect()
    }

    pub fn limit(&self, pid: i32, direction: Direction) -> Option<u64> {
        self.throttles.get(&(pid, direction)).map(|t| t.limit)
    }

    /// Bring the anchor in line with current throttles and sockets. With no
    /// throttles left this tears everything down and releases PF.
    pub fn refresh(&mut self) -> Result<()> {
        if self.throttles.is_empty() {
            self.teardown();
            return Ok(());
        }
        let roots: BTreeSet<i32> = self.throttles.keys().map(|(pid, _)| *pid).collect();
        let sockets = self
            .host
            .sockets(&roots)
            .context("Failed to list the throttled processes' connections")?;
        let rules = render(&self.throttles, &sockets);
        if self.loaded.as_deref() != Some(rules.as_str()) {
            self.load(&rules)?;
            self.loaded = Some(rules);
        }
        self.enable()
    }

    fn prepare(&mut self) -> Result<()> {
        if self.prepared {
            return Ok(());
        }
        self.check_anchor_point()?;
        // Leftovers from a run that crashed or was killed.
        let _ = self.pfctl(&["-a", ANCHOR, "-F", "all"], None);
        if let Ok(output) = self.host.run("dnctl", &["list"], None) {
            for pipe in parse_pipe_numbers(&String::from_utf8_lossy(&output.stdout)) {
                if (PIPE_BASE..PIPE_END).contains(&pipe) {
                    log::info!("Removing leftover dummynet pipe {pipe}");
                    self.delete_pipe(pipe);
                }
            }
        }
        self.prepared = true;
        Ok(())
    }

    /// The stock ruleset evaluates `com.apple/*` dummynet anchors. A tool that
    /// replaced the main ruleset (e.g. `pfctl -f` with its own file) removes
    /// that hook, and our rules would load without effect.
    fn check_anchor_point(&self) -> Result<()> {
        let Ok(output) = self.pfctl(&["-s", "dummynet"], None) else {
            return Ok(()); // Older pfctl without this view: assume stock.
        };
        let text = String::from_utf8_lossy(&output.stdout);
        if text
            .lines()
            .any(|l| l.contains("dummynet-anchor") && l.contains("com.apple"))
        {
            return Ok(());
        }
        bail!(
            "PF's main ruleset no longer has Apple's dummynet anchor point, so limits \
             would have no effect. Restore it with `sudo pfctl -f /etc/pf.conf` and try again."
        )
    }

    fn enable(&mut self) -> Result<()> {
        if self.token.is_some() {
            return Ok(());
        }
        let output = self.host.run("pfctl", &["-E"], None)?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if !output.status.success() {
            bail!("Could not enable PF: {}", text.trim());
        }
        self.token = Some(parse_token(&text).ok_or_else(|| {
            anyhow!(
                "Enabled PF but could not read its reference token: {}",
                text.trim()
            )
        })?);
        Ok(())
    }

    fn teardown(&mut self) {
        if self.loaded.take().is_some()
            && let Err(error) = self.pfctl(&["-a", ANCHOR, "-F", "all"], None)
        {
            log::warn!("Failed to flush PF anchor {ANCHOR}: {error}");
        }
        if let Some(token) = self.token.take()
            && let Err(error) = self.pfctl(&["-X", &token], None)
        {
            log::warn!("Failed to release PF reference {token}: {error}");
        }
    }

    fn load(&self, rules: &str) -> Result<()> {
        self.pfctl(&["-a", ANCHOR, "-f", "-"], Some(rules))
            .context("PF rejected bproc's throttle rules")
            .map(|_| ())
    }

    fn pfctl(&self, args: &[&str], stdin: Option<&str>) -> Result<Output> {
        let output = self.host.run("pfctl", args, stdin)?;
        if output.status.success() {
            return Ok(output);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("pfctl {}: {}", args.join(" "), pf_errors(&stderr))
    }

    fn free_pipe(&self) -> Result<u32> {
        let used: BTreeSet<u32> = self.throttles.values().map(|t| t.pipe).collect();
        (PIPE_BASE..PIPE_END)
            .find(|pipe| !used.contains(pipe))
            .ok_or_else(|| anyhow!("Too many bandwidth limits at once"))
    }

    fn configure_pipe(&self, pipe: u32, limit: u64) -> Result<()> {
        let pipe = pipe.to_string();
        let bandwidth = pipe_bandwidth(limit);
        let output = self
            .host
            .run("dnctl", &["pipe", &pipe, "config", "bw", &bandwidth], None)?;
        if !output.status.success() {
            bail!(
                "dnctl could not configure pipe {pipe}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    fn delete_pipe(&self, pipe: u32) {
        let pipe = pipe.to_string();
        match self.host.run("dnctl", &["pipe", "delete", &pipe], None) {
            Ok(output) if output.status.success() => {}
            Ok(output) => log::warn!(
                "dnctl could not delete pipe {pipe}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Err(error) => log::warn!("dnctl could not delete pipe {pipe}: {error}"),
        }
    }
}

fn unavailable_reason(host: &dyn Host) -> Option<String> {
    if !host.is_root() {
        return Some("Bandwidth limits on macOS need root: restart bproc with sudo".into());
    }
    if !host.tools_installed() {
        return Some(format!(
            "Bandwidth limits need {PFCTL} and {DNCTL}, which were not found"
        ));
    }
    None
}

/// Keep only PF's real errors; it also prints harmless notes such as ALTQ.
fn pf_errors(stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.contains("ALTQ"))
        .collect();
    if lines.is_empty() {
        "failed".into()
    } else {
        lines.join("; ")
    }
}

/// `pfctl -E` prints `Token : 12345`.
fn parse_token(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == "Token")
            .then(|| value.trim().to_string())
            .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()))
    })
}

/// Pipe numbers from `dnctl list`, whose pipe lines start with `NNNNN:`.
fn parse_pipe_numbers(text: &str) -> Vec<u32> {
    text.lines()
        .filter(|line| !line.starts_with(char::is_whitespace))
        .filter_map(|line| line.split_once(':')?.0.trim().parse().ok())
        .collect()
}

/// dummynet bandwidth argument for a limit in bytes per second.
fn pipe_bandwidth(bytes_per_sec: u64) -> String {
    let bits = bytes_per_sec.saturating_mul(8);
    if bits <= i32::MAX as u64 {
        format!("{bits}bit/s")
    } else {
        format!("{}Kbit/s", bits.div_ceil(1000).min(i32::MAX as u64))
    }
}

fn pf_address(address: IpAddr) -> String {
    let address = address.to_canonical();
    if address.is_unspecified() {
        "any".into()
    } else {
        address.to_string()
    }
}

/// One rule for a socket, or `None` if the traffic class cannot match it.
fn rule(direction: Direction, socket: &Socket, traffic: TrafficType, pipe: u32) -> Option<String> {
    if socket.local_port == 0 {
        return None; // Not bound yet: nothing to match.
    }
    let protocol = match socket.protocol {
        Protocol::Tcp => "tcp",
        Protocol::Udp => "udp",
    };
    let local = format!("{} port {}", pf_address(socket.local), socket.local_port);
    let remote = if socket.is_connected() {
        let is_local = crate::traffic_classifier::is_local_traffic(&socket.remote.to_canonical());
        match traffic {
            TrafficType::Internet if is_local => return None,
            TrafficType::Local if !is_local => return None,
            _ => {}
        }
        format!("{} port {}", pf_address(socket.remote), socket.remote_port)
    } else {
        // Listening or unconnected: let PF classify each peer.
        match traffic {
            TrafficType::All => "any".into(),
            TrafficType::Internet => "! <bproc_local>".into(),
            TrafficType::Local => "<bproc_local>".into(),
        }
    };
    Some(match direction {
        Direction::Upload => {
            format!("dummynet out proto {protocol} from {local} to {remote} pipe {pipe}")
        }
        Direction::Download => {
            format!("dummynet in proto {protocol} from {remote} to {local} pipe {pipe}")
        }
    })
}

fn render(
    throttles: &BTreeMap<(i32, Direction), Throttle>,
    sockets: &BTreeMap<i32, BTreeSet<Socket>>,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Managed by bproc; removed when bproc exits.");
    let _ = writeln!(out, "{LOCAL_TABLE}");
    for ((pid, direction), throttle) in throttles {
        let _ = writeln!(
            out,
            "# {} (PID {pid}): {} {} B/s, {:?} traffic, pipe {}",
            throttle.name.replace(['\n', '\r'], " "),
            direction.label(),
            throttle.limit,
            throttle.traffic,
            throttle.pipe
        );
        let mut seen = BTreeSet::new();
        for socket in sockets.get(pid).into_iter().flatten() {
            if let Some(rule) = rule(*direction, socket, throttle.traffic, throttle.pipe)
                && seen.insert(rule.clone())
            {
                let _ = writeln!(out, "{rule}");
            }
        }
    }
    out
}

/// The real system: runs `pfctl`/`dnctl` and reads sockets through libproc.
struct SystemHost;

impl Host for SystemHost {
    fn is_root(&self) -> bool {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }

    fn tools_installed(&self) -> bool {
        tools_installed()
    }

    fn run(&self, program: &str, args: &[&str], stdin: Option<&str>) -> Result<Output> {
        use std::io::Write;
        let path = match program {
            "pfctl" => PFCTL,
            "dnctl" => DNCTL,
            other => other,
        };
        let mut child = Command::new(path)
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("Failed to run {program}"))?;
        if let Some(input) = stdin {
            child
                .stdin
                .take()
                .ok_or_else(|| anyhow!("{program} has no stdin"))?
                .write_all(input.as_bytes())
                .with_context(|| format!("Failed to write to {program}"))?;
        }
        child
            .wait_with_output()
            .with_context(|| format!("Failed to wait for {program}"))
    }

    fn sockets(&self, roots: &BTreeSet<i32>) -> Result<BTreeMap<i32, BTreeSet<Socket>>> {
        use crate::backends::process::socket_mapper::macos::{LibprocSocketMapper, SocketProtocol};
        let parents = LibprocSocketMapper::parent_pids()?;
        let pids: BTreeSet<i32> = parents.keys().chain(roots).copied().collect();
        let mut result: BTreeMap<i32, BTreeSet<Socket>> = BTreeMap::new();
        for pid in pids {
            let Some(root) = nearest_root(pid, roots, &parents) else {
                continue;
            };
            let sockets = result.entry(root).or_default();
            for (protocol, entry) in LibprocSocketMapper::process_sockets(pid) {
                sockets.insert(Socket {
                    protocol: match protocol {
                        SocketProtocol::Tcp => Protocol::Tcp,
                        SocketProtocol::Udp => Protocol::Udp,
                    },
                    local: entry.local_addr,
                    local_port: entry.local_port,
                    remote: entry.remote_addr,
                    remote_port: entry.remote_port,
                });
            }
        }
        Ok(result)
    }
}

/// The throttled PID that `pid` counts toward: itself, or its closest
/// throttled ancestor.
fn nearest_root(pid: i32, roots: &BTreeSet<i32>, parents: &HashMap<i32, i32>) -> Option<i32> {
    let mut current = pid;
    for _ in 0..64 {
        if roots.contains(&current) {
            return Some(current);
        }
        match parents.get(&current) {
            Some(&parent) if parent > 0 && parent != current => current = parent,
            _ => return None,
        }
    }
    None
}

static CONTROLLER: OnceLock<Mutex<Controller>> = OnceLock::new();

/// The process-wide controller shared by the upload and download backends.
pub fn controller() -> MutexGuard<'static, Controller> {
    CONTROLLER
        .get_or_init(|| Mutex::new(Controller::new(Box::new(SystemHost))))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Start the rescan thread if throttles exist and it is not running. It exits
/// on its own once the last throttle is removed.
pub fn ensure_monitor() {
    {
        let mut controller = controller();
        if controller.monitor_running || controller.throttles.is_empty() {
            return;
        }
        controller.monitor_running = true;
    }
    std::thread::Builder::new()
        .name("bproc-pf-rescan".into())
        .spawn(|| {
            loop {
                std::thread::sleep(RESCAN_INTERVAL);
                let mut controller = controller();
                if controller.throttles.is_empty() {
                    controller.monitor_running = false;
                    return;
                }
                if let Err(error) = controller.refresh() {
                    log::warn!("Failed to update throttle rules: {error:#}");
                }
            }
        })
        .map(|_| ())
        .unwrap_or_else(|error| {
            log::error!("Failed to start throttle rescan thread: {error}");
            controller().monitor_running = false;
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;
    use std::sync::Arc;

    #[derive(Default)]
    struct FakeState {
        root: bool,
        calls: Vec<String>,
        stdin: Vec<String>,
        sockets: BTreeMap<i32, BTreeSet<Socket>>,
        fail_load: bool,
        dummynet_view: String,
        pipes: String,
    }

    #[derive(Clone, Default)]
    struct Fake(Arc<std::sync::Mutex<FakeState>>);

    impl Fake {
        fn root() -> Self {
            let fake = Fake::default();
            {
                let mut s = fake.0.lock().unwrap();
                s.root = true;
                s.dummynet_view = "dummynet-anchor \"com.apple/*\" all\n".into();
            }
            fake
        }
        fn calls(&self) -> Vec<String> {
            self.0.lock().unwrap().calls.clone()
        }
        fn last_rules(&self) -> String {
            self.0
                .lock()
                .unwrap()
                .stdin
                .last()
                .cloned()
                .unwrap_or_default()
        }
        fn set_sockets(&self, pid: i32, sockets: &[Socket]) {
            self.0
                .lock()
                .unwrap()
                .sockets
                .insert(pid, sockets.iter().cloned().collect());
        }
    }

    fn output(code: i32, stdout: &str, stderr: &str) -> Output {
        Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    impl Host for Fake {
        fn is_root(&self) -> bool {
            self.0.lock().unwrap().root
        }
        fn tools_installed(&self) -> bool {
            true
        }
        fn run(&self, program: &str, args: &[&str], stdin: Option<&str>) -> Result<Output> {
            let mut s = self.0.lock().unwrap();
            let call = format!("{program} {}", args.join(" "));
            s.calls.push(call.clone());
            if let Some(input) = stdin {
                s.stdin.push(input.to_string());
                if s.fail_load {
                    return Ok(output(1, "", "stdin:3: syntax error\n"));
                }
            }
            Ok(match call.as_str() {
                "pfctl -E" => output(
                    0,
                    "",
                    "No ALTQ support in kernel\npf enabled\nToken : 4242\n",
                ),
                "pfctl -s dummynet" => output(0, &s.dummynet_view.clone(), ""),
                "dnctl list" => output(0, &s.pipes.clone(), ""),
                _ => output(0, "", ""),
            })
        }
        fn sockets(&self, roots: &BTreeSet<i32>) -> Result<BTreeMap<i32, BTreeSet<Socket>>> {
            let s = self.0.lock().unwrap();
            Ok(roots
                .iter()
                .map(|pid| (*pid, s.sockets.get(pid).cloned().unwrap_or_default()))
                .collect())
        }
    }

    fn tcp(local: &str, lport: u16, remote: &str, rport: u16) -> Socket {
        Socket {
            protocol: Protocol::Tcp,
            local: local.parse().unwrap(),
            local_port: lport,
            remote: remote.parse().unwrap(),
            remote_port: rport,
        }
    }

    fn udp(local: &str, lport: u16, remote: &str, rport: u16) -> Socket {
        Socket {
            protocol: Protocol::Udp,
            ..tcp(local, lport, remote, rport)
        }
    }

    #[test]
    fn rules_point_the_right_way_and_skip_interfaces() {
        let s = tcp("192.168.1.5", 50000, "1.2.3.4", 443);
        assert_eq!(
            rule(Direction::Upload, &s, TrafficType::All, 7).unwrap(),
            "dummynet out proto tcp from 192.168.1.5 port 50000 to 1.2.3.4 port 443 pipe 7"
        );
        assert_eq!(
            rule(Direction::Download, &s, TrafficType::All, 7).unwrap(),
            "dummynet in proto tcp from 1.2.3.4 port 443 to 192.168.1.5 port 50000 pipe 7"
        );
    }

    #[test]
    fn mapped_and_unspecified_addresses_are_normalized() {
        let s = udp("::", 5353, "::ffff:8.8.8.8", 53);
        assert_eq!(
            rule(Direction::Upload, &s, TrafficType::All, 1).unwrap(),
            "dummynet out proto udp from any port 5353 to 8.8.8.8 port 53 pipe 1"
        );
        let listener = tcp("0.0.0.0", 8080, "0.0.0.0", 0);
        assert_eq!(
            rule(Direction::Download, &listener, TrafficType::All, 1).unwrap(),
            "dummynet in proto tcp from any to any port 8080 pipe 1"
        );
        assert!(
            rule(
                Direction::Upload,
                &tcp("0.0.0.0", 0, "::", 0),
                TrafficType::All,
                1
            )
            .is_none()
        );
    }

    #[test]
    fn traffic_type_filters_connected_and_unconnected_sockets() {
        let lan = tcp("192.168.1.5", 1, "192.168.1.9", 22);
        let wan = tcp("192.168.1.5", 2, "1.1.1.1", 443);
        assert!(rule(Direction::Upload, &lan, TrafficType::Internet, 1).is_none());
        assert!(rule(Direction::Upload, &wan, TrafficType::Internet, 1).is_some());
        assert!(rule(Direction::Upload, &wan, TrafficType::Local, 1).is_none());
        assert!(rule(Direction::Upload, &lan, TrafficType::Local, 1).is_some());
        let quic = udp("::", 61000, "::", 0);
        assert_eq!(
            rule(Direction::Upload, &quic, TrafficType::Internet, 3).unwrap(),
            "dummynet out proto udp from any port 61000 to ! <bproc_local> pipe 3"
        );
    }

    #[test]
    fn pipe_bandwidth_is_exact_and_bounded() {
        assert_eq!(pipe_bandwidth(125_000), "1000000bit/s");
        assert_eq!(pipe_bandwidth(1), "8bit/s");
        assert_eq!(pipe_bandwidth(1_000_000_000), "8000000Kbit/s");
    }

    #[test]
    fn parses_token_and_pipes() {
        assert_eq!(
            parse_token("No ALTQ support in kernel\npf enabled\nToken : 18446744\n").as_deref(),
            Some("18446744")
        );
        assert_eq!(parse_token("pf enabled\n"), None);
        let list = "45000:   1.000 Mbit/s    0 ms   50 sl. 1 queues (1 buckets) droptail\n    \
                    mask: 0x00 0x00000000/0x0000 -> 0x00000000/0x0000\n\
                    00001:  unlimited    0 ms   50 sl. 0 queues\n";
        assert_eq!(parse_pipe_numbers(list), vec![45000, 1]);
    }

    #[test]
    fn upload_and_download_share_one_ruleset_and_release_pf() {
        let fake = Fake::root();
        fake.set_sockets(10, &[tcp("10.0.0.2", 5000, "1.2.3.4", 443)]);
        let mut c = Controller::new(Box::new(fake.clone()));

        c.set_limit(10, "curl".into(), Direction::Upload, 1000, TrafficType::All)
            .unwrap();
        c.set_limit(
            10,
            "curl".into(),
            Direction::Download,
            2000,
            TrafficType::All,
        )
        .unwrap();
        let rules = fake.last_rules();
        assert!(rules.contains("dummynet out proto tcp"), "{rules}");
        assert!(rules.contains("dummynet in proto tcp"), "{rules}");
        let calls = fake.calls();
        // Only our anchor is ever loaded; the main ruleset is never replaced.
        assert!(
            calls.iter().all(|c| !c.starts_with("pfctl -f")),
            "{calls:?}"
        );
        assert_eq!(calls.iter().filter(|c| *c == "pfctl -E").count(), 1);
        assert_eq!(c.limits(Direction::Upload), HashMap::from([(10, 1000)]));

        c.remove(10, Direction::Upload).unwrap();
        assert!(!fake.last_rules().contains("dummynet out"));
        assert!(fake.last_rules().contains("dummynet in"));
        assert!(!fake.calls().contains(&"pfctl -X 4242".to_string()));

        c.remove(10, Direction::Download).unwrap();
        let calls = fake.calls();
        assert!(calls.contains(&format!("pfctl -a {ANCHOR} -F all")));
        assert_eq!(calls.last().unwrap(), "dnctl pipe delete 45001");
        assert!(calls.contains(&"pfctl -X 4242".to_string()));
    }

    #[test]
    fn changing_a_limit_reuses_its_pipe() {
        let fake = Fake::root();
        let mut c = Controller::new(Box::new(fake.clone()));
        c.set_limit(1, "a".into(), Direction::Upload, 100, TrafficType::All)
            .unwrap();
        c.set_limit(1, "a".into(), Direction::Upload, 200, TrafficType::All)
            .unwrap();
        let configs: Vec<_> = fake
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("dnctl pipe"))
            .collect();
        assert_eq!(
            configs,
            vec![
                "dnctl pipe 45000 config bw 800bit/s",
                "dnctl pipe 45000 config bw 1600bit/s"
            ]
        );
        assert_eq!(c.limit(1, Direction::Upload), Some(200));
    }

    #[test]
    fn new_connections_are_picked_up_on_refresh_only_when_changed() {
        let fake = Fake::root();
        let mut c = Controller::new(Box::new(fake.clone()));
        c.set_limit(5, "app".into(), Direction::Upload, 100, TrafficType::All)
            .unwrap();
        let loads = |f: &Fake| f.0.lock().unwrap().stdin.len();
        assert_eq!(loads(&fake), 1);
        c.refresh().unwrap();
        assert_eq!(loads(&fake), 1, "unchanged rules are not reloaded");
        fake.set_sockets(5, &[udp("10.0.0.2", 6000, "9.9.9.9", 443)]);
        c.refresh().unwrap();
        assert_eq!(loads(&fake), 2);
        assert!(
            fake.last_rules()
                .contains("proto udp from 10.0.0.2 port 6000")
        );
    }

    #[test]
    fn stale_state_is_cleared_once_before_first_use() {
        let fake = Fake::root();
        fake.0.lock().unwrap().pipes = "45003: 1.000 Mbit/s\n00007: unlimited\n".into();
        let mut c = Controller::new(Box::new(fake.clone()));
        c.set_limit(1, "a".into(), Direction::Upload, 100, TrafficType::All)
            .unwrap();
        c.set_limit(2, "b".into(), Direction::Upload, 100, TrafficType::All)
            .unwrap();
        let calls = fake.calls();
        assert_eq!(calls.iter().filter(|c| *c == "dnctl list").count(), 1);
        assert!(calls.contains(&"dnctl pipe delete 45003".to_string()));
        assert!(!calls.contains(&"dnctl pipe delete 7".to_string()));
    }

    #[test]
    fn failures_explain_themselves_and_roll_back() {
        let fake = Fake::default();
        let mut c = Controller::new(Box::new(fake.clone()));
        let error = c
            .set_limit(1, "a".into(), Direction::Upload, 100, TrafficType::All)
            .unwrap_err();
        assert!(error.to_string().contains("sudo"), "{error}");

        let fake = Fake::root();
        fake.0.lock().unwrap().dummynet_view = String::new();
        let mut c = Controller::new(Box::new(fake.clone()));
        let error = c
            .set_limit(1, "a".into(), Direction::Upload, 100, TrafficType::All)
            .unwrap_err();
        assert!(error.to_string().contains("/etc/pf.conf"), "{error}");

        let fake = Fake::root();
        fake.0.lock().unwrap().fail_load = true;
        let mut c = Controller::new(Box::new(fake.clone()));
        let error = c
            .set_limit(1, "a".into(), Direction::Upload, 100, TrafficType::All)
            .unwrap_err();
        assert!(format!("{error:#}").contains("syntax error"), "{error:#}");
        assert!(c.limits(Direction::Upload).is_empty());
        assert!(
            fake.calls()
                .contains(&"dnctl pipe delete 45000".to_string())
        );
    }

    #[test]
    fn descendants_count_toward_their_nearest_throttled_ancestor() {
        let parents = HashMap::from([(2, 1), (3, 2), (4, 3), (9, 1)]);
        let roots = BTreeSet::from([2, 4]);
        assert_eq!(nearest_root(3, &roots, &parents), Some(2));
        assert_eq!(nearest_root(4, &roots, &parents), Some(4));
        assert_eq!(nearest_root(9, &roots, &parents), None);
    }
}
