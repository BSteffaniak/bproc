#[cfg(feature = "assistant")]
mod assistant;
mod backends;
mod cli;
mod config;
mod history;
mod keybindings;

// NetworkMonitor module - conditionally compiled based on available backends
#[cfg(feature = "monitor-pnet")]
mod monitor;

// Windows polling monitor wrapper when pnet is not available
#[cfg(all(target_os = "windows", not(feature = "monitor-pnet")))]
mod monitor {
    use crate::backends::monitor::MonitorBackend;
    use crate::backends::monitor::windows_poll::WindowsPollingMonitor;
    use crate::process::{InterfaceMap, ProcessMap};
    use anyhow::Result;
    use std::collections::HashMap;
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc;

    /// Commands sent from UI thread to monitoring thread
    pub enum MonitorCommand {
        /// Switch to a different socket mapper backend
        SwitchSocketMapper {
            backend_name: String,
            /// Channel to send back success or error (hot-swap, no thread restart)
            response_tx: tokio::sync::oneshot::Sender<Result<()>>,
        },
        /// Signal to shutdown the monitoring thread
        Shutdown,
    }

    /// Update data sent from monitoring thread to UI thread
    #[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
    pub struct MonitorUpdateData {
        pub acquired_at: u64,
        pub process_map: ProcessMap,
        pub interface_map: InterfaceMap,
        pub socket_mapper_name: String,
        pub socket_mapper_capabilities: crate::backends::BackendCapabilities,
    }

    /// Update messages sent from monitoring thread to UI thread
    pub type MonitorUpdate = MonitorUpdateData;

    pub struct NetworkMonitor {
        backend: WindowsPollingMonitor,
    }

    pub struct ProcessBandwidth {
        name: String,
        rx_bytes: u64,
        tx_bytes: u64,
        last_rx_bytes: u64,
        last_tx_bytes: u64,
    }

    impl NetworkMonitor {
        pub fn with_socket_mapper(_: Option<&str>) -> Result<Self> {
            log::info!("Using Windows polling monitor backend");
            Ok(NetworkMonitor {
                backend: WindowsPollingMonitor::new()?,
            })
        }

        pub fn get_monitoring_backend_name(&self) -> &'static str {
            "windows-poll"
        }

        pub fn get_socket_mapper_info(&self) -> (&str, &crate::backends::BackendCapabilities) {
            // Windows polling monitor uses iphelper socket mapper
            static CAPS: crate::backends::BackendCapabilities =
                crate::backends::BackendCapabilities {
                    ipv4_support: true,
                    ipv6_support: true,
                    per_process: true,
                    per_connection: true,
                };
            ("iphelper", &CAPS)
        }

        pub fn update(&mut self) -> Result<(ProcessMap, InterfaceMap)> {
            self.backend.update()
        }

        pub fn extract_bandwidth_data(
            &self,
        ) -> (HashMap<i32, ProcessBandwidth>, HashMap<i32, Instant>) {
            // Not implemented for polling backend
            (HashMap::new(), HashMap::new())
        }

        pub fn restore_bandwidth_data(
            &mut self,
            _: HashMap<i32, ProcessBandwidth>,
            _: HashMap<i32, Instant>,
        ) {
            // No-op for polling backend
        }

        pub fn get_bandwidth_data(&self) -> HashMap<i32, Vec<crate::history::BandwidthSample>> {
            // Not implemented for polling backend
            HashMap::new()
        }

        /// Run the monitoring loop in a background thread
        pub fn run_monitoring_loop(
            mut self,
            mut cmd_rx: mpsc::UnboundedReceiver<MonitorCommand>,
            update_tx: mpsc::Sender<MonitorUpdate>,
        ) {
            log::info!("Starting monitoring background thread (windows-poll)");
            let mut last_update = Instant::now();

            loop {
                // Check for commands (non-blocking)
                match cmd_rx.try_recv() {
                    Ok(MonitorCommand::Shutdown) => {
                        log::info!("Monitoring thread received shutdown command");
                        break;
                    }
                    Ok(MonitorCommand::SwitchSocketMapper {
                        backend_name: _,
                        response_tx,
                    }) => {
                        log::warn!("Socket mapper switching not supported in windows-poll backend");
                        let _ = response_tx.send(Err(anyhow::anyhow!("Not supported")));
                    }
                    Err(mpsc::error::TryRecvError::Empty) => {
                        // No command, continue monitoring
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        log::warn!("Command channel disconnected, shutting down monitoring thread");
                        break;
                    }
                }

                // Perform update approximately once per second
                let now = Instant::now();
                if now.duration_since(last_update) >= Duration::from_secs(1) {
                    match self.update() {
                        Ok((process_map, interface_map)) => {
                            // Send update to UI thread (non-blocking) with socket mapper info
                            let update_data = MonitorUpdateData {
                                acquired_at: std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_secs(),
                                process_map,
                                interface_map,
                                socket_mapper_name: "iphelper".to_string(),
                                socket_mapper_capabilities: crate::backends::BackendCapabilities {
                                    ipv4_support: true,
                                    ipv6_support: true,
                                    per_process: true,
                                    per_connection: true,
                                },
                            };

                            if update_tx.blocking_send(update_data).is_err() {
                                log::warn!(
                                    "Update channel disconnected, shutting down monitoring thread"
                                );
                                break;
                            }
                        }
                        Err(e) => {
                            log::error!("Monitor update failed: {}", e);
                        }
                    }

                    last_update = now;
                }

                // Sleep briefly to avoid busy-waiting
                std::thread::sleep(Duration::from_millis(100));
            }

            log::info!("Monitoring background thread exiting");
        }
    }
}

// Stub monitor module when no backends are available (non-Windows without pnet)
#[cfg(not(any(feature = "monitor-pnet", target_os = "windows")))]
mod monitor {
    use crate::process::{InterfaceMap, ProcessMap};
    use anyhow::Result;
    use std::collections::HashMap;
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc;

    /// Commands sent from UI thread to monitoring thread
    pub enum MonitorCommand {
        /// Switch to a different socket mapper backend
        SwitchSocketMapper {
            // The disabled backend rejects every switch, irrespective of the name.
            #[allow(dead_code)]
            backend_name: String,
            /// Channel to send back success or error (hot-swap, no thread restart)
            response_tx: tokio::sync::oneshot::Sender<Result<()>>,
        },
        /// Signal to shutdown the monitoring thread
        Shutdown,
    }

    /// Update data sent from monitoring thread to UI thread
    #[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
    pub struct MonitorUpdateData {
        pub acquired_at: u64,
        pub process_map: ProcessMap,
        pub interface_map: InterfaceMap,
        pub socket_mapper_name: String,
        pub socket_mapper_capabilities: crate::backends::BackendCapabilities,
    }

    /// Update messages sent from monitoring thread to UI thread
    pub type MonitorUpdate = MonitorUpdateData;

    pub struct NetworkMonitor;

    impl NetworkMonitor {
        pub fn with_socket_mapper(_: Option<&str>) -> Result<Self> {
            log::warn!("No monitoring backend available - monitoring disabled");
            Ok(NetworkMonitor)
        }

        pub fn run_monitoring_loop(
            self,
            mut cmd_rx: mpsc::UnboundedReceiver<MonitorCommand>,
            update_tx: mpsc::Sender<MonitorUpdate>,
        ) {
            log::warn!("Monitoring background thread started but no backend available");

            loop {
                // Check for commands
                match cmd_rx.try_recv() {
                    Ok(MonitorCommand::Shutdown) => {
                        break;
                    }
                    Ok(MonitorCommand::SwitchSocketMapper {
                        backend_name: _,
                        response_tx,
                    }) => {
                        let _ = response_tx.send(Err(anyhow::anyhow!("No backend available")));
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        break;
                    }
                    _ => {}
                }

                // Send empty updates periodically
                let _now = Instant::now();
                std::thread::sleep(Duration::from_secs(1));

                let update_data = MonitorUpdateData {
                    acquired_at: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                    process_map: HashMap::new(),
                    interface_map: HashMap::new(),
                    socket_mapper_name: "none".to_string(),
                    socket_mapper_capabilities: crate::backends::BackendCapabilities {
                        ipv4_support: false,
                        ipv6_support: false,
                        per_process: false,
                        per_connection: false,
                    },
                };

                if update_tx.blocking_send(update_data).is_err() {
                    break;
                }
            }

            log::info!("Stub monitoring thread exiting");
        }
    }
}

mod privileged;
mod process;
mod procs;
#[cfg(any(
    feature = "monitor-pnet",
    target_os = "windows",
    target_os = "macos",
    test
))]
mod traffic_classifier;
mod tui_runtime;
mod ui;

use anyhow::Result;
use clap::Parser;
use std::time::Duration;

use crate::backends::throttle::ThrottleManager;
use crate::backends::throttle::{
    detect_download_backends, detect_upload_backends, select_download_backend,
    select_upload_backend,
};
use crate::monitor::{MonitorCommand, MonitorUpdate};
use crate::process::ThrottleLimit;
use crate::ui::AppState;

/// Format bytes as human-readable string (e.g., "1.5 MB", "500 KB")
fn human_readable(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}

/// bproc - A TUI network monitor and throttler for Linux
#[derive(Parser, Debug)]
#[command(name = "bproc")]
#[command(version = "0.6.0")]
#[command(about = "Per-process network monitoring and bandwidth control for Linux", long_about = None)]
struct Args {
    /// Upload throttling backend to use
    #[arg(long, value_name = "BACKEND")]
    upload_backend: Option<String>,

    /// Download throttling backend to use
    #[arg(long, value_name = "BACKEND")]
    download_backend: Option<String>,

    /// Socket mapper backend to use for network monitoring
    #[arg(long, value_name = "BACKEND")]
    socket_mapper: Option<String>,

    /// List all available backends and exit
    #[arg(long)]
    list_backends: bool,

    /// Don't restore saved throttles on startup (default: restore is enabled)
    #[arg(long)]
    no_restore: bool,

    /// Don't save throttles on exit
    #[arg(long)]
    no_save: bool,

    // CLI mode arguments
    /// PID to throttle (CLI mode - skips TUI)
    #[arg(long, value_name = "PID")]
    pid: Option<i32>,

    /// Download limit (e.g., "1M", "500K", "1.5M") - requires --pid
    #[arg(long, value_name = "LIMIT")]
    download_limit: Option<String>,

    /// Upload limit (e.g., "1M", "500K", "1.5M") - requires --pid
    #[arg(long, value_name = "LIMIT")]
    upload_limit: Option<String>,

    /// Duration to run throttle in seconds (default: run until Ctrl+C)
    #[arg(long, value_name = "SECONDS")]
    duration: Option<u64>,

    /// BPF attach method: auto (try link, fallback to legacy), link (bpf_link_create), legacy (bpf_prog_attach)
    #[arg(long, value_name = "METHOD")]
    bpf_attach_method: Option<String>,

    /// Headless subcommand (ps, tree, signal, watch); omit to start the TUI
    #[command(subcommand)]
    command: Option<cli::Command>,
}

fn print_available_backends() {
    use crate::backends::process::socket_mapper::detect_socket_mappers;

    println!("bproc v0.6.0 - Available Backends\n");

    // Socket mapper backends
    println!("Socket Mapper Backends:");
    let socket_mappers = detect_socket_mappers();
    if socket_mappers.is_empty() {
        println!("  (none compiled in)");
    } else {
        for backend in socket_mappers {
            let status = if backend.available {
                "✅ available"
            } else {
                "❌ unavailable"
            };
            println!(
                "  {:20} [priority: {:?}] {}",
                backend.name, backend.priority, status
            );
        }
    }

    println!();

    // Upload backends
    println!("Upload Backends:");
    let upload_backends = detect_upload_backends();
    if upload_backends.is_empty() {
        println!("  (none compiled in)");
    } else {
        for backend in upload_backends {
            let status = if backend.available {
                "✅ available"
            } else {
                "❌ unavailable"
            };
            println!(
                "  {:20} [priority: {:?}] {}",
                backend.name, backend.priority, status
            );
        }
    }

    println!();

    // Download backends
    println!("Download Backends:");
    let download_backends = detect_download_backends();
    if download_backends.is_empty() {
        println!("  (none compiled in)");
    } else {
        for backend in download_backends {
            let status = if backend.available {
                "✅ available"
            } else {
                "❌ unavailable"
            };
            println!(
                "  {:20} [priority: {:?}] {}",
                backend.name, backend.priority, status
            );
        }
    }

    println!();
    println!("Usage:");
    println!("  TUI Mode:");
    println!(
        "    bproc [--upload-backend <name>] [--download-backend <name>] [--socket-mapper <name>]"
    );
    println!();
    println!("  CLI Mode:");
    println!(
        "    bproc --pid <PID> [--download-limit <LIMIT>] [--upload-limit <LIMIT>] [--duration <SECONDS>]"
    );
    println!("    Examples:");
    println!("      bproc --pid 1234 --download-limit 1M --upload-limit 500K");
    println!("      bproc --pid 1234 --download-limit 1.5M --duration 60");
    println!();
    println!("  BPF Options:");
    println!(
        "    --bpf-attach-method <METHOD>   BPF attach method: auto, link, legacy (default: auto)"
    );
    println!("      auto   - Try modern method, fallback to legacy on error");
    println!("      link   - Use bpf_link_create only");
    println!("      legacy - Use bpf_prog_attach only");
}

/// Parse bandwidth limit string (e.g., "1M", "500K", "1.5M") to bytes per second
fn parse_bandwidth_limit(limit_str: &str) -> Result<u64> {
    let limit_str = limit_str.trim().to_uppercase();

    // Try to split into number and unit
    let (num_str, unit) = if limit_str.ends_with("M") || limit_str.ends_with("MB") {
        if limit_str.ends_with("MB") {
            (&limit_str[..limit_str.len() - 2], "M")
        } else {
            (&limit_str[..limit_str.len() - 1], "M")
        }
    } else if limit_str.ends_with("K") || limit_str.ends_with("KB") {
        if limit_str.ends_with("KB") {
            (&limit_str[..limit_str.len() - 2], "K")
        } else {
            (&limit_str[..limit_str.len() - 1], "K")
        }
    } else if limit_str.ends_with("G") || limit_str.ends_with("GB") {
        if limit_str.ends_with("GB") {
            (&limit_str[..limit_str.len() - 2], "G")
        } else {
            (&limit_str[..limit_str.len() - 1], "G")
        }
    } else {
        // Assume bytes if no unit
        return limit_str
            .parse::<u64>()
            .map_err(|_| anyhow::anyhow!("Invalid bandwidth limit: {}", limit_str));
    };

    let number: f64 = num_str
        .parse()
        .map_err(|_| anyhow::anyhow!("Invalid bandwidth limit number: {}", num_str))?;

    let bytes_per_sec = match unit {
        "K" => (number * 1024.0) as u64,
        "M" => (number * 1024.0 * 1024.0) as u64,
        "G" => (number * 1024.0 * 1024.0 * 1024.0) as u64,
        _ => return Err(anyhow::anyhow!("Unknown unit: {}", unit)),
    };

    Ok(bytes_per_sec)
}

/// Run CLI mode - apply throttle and wait
async fn run_cli_mode(args: &Args) -> Result<()> {
    use tokio::signal;

    let pid = args.pid.unwrap();

    // Parse bandwidth limits
    let download_limit = if let Some(ref limit_str) = args.download_limit {
        Some(parse_bandwidth_limit(limit_str)?)
    } else {
        None
    };

    let upload_limit = if let Some(ref limit_str) = args.upload_limit {
        Some(parse_bandwidth_limit(limit_str)?)
    } else {
        None
    };

    if download_limit.is_none() && upload_limit.is_none() {
        return Err(anyhow::anyhow!(
            "At least one of --download-limit or --upload-limit is required with --pid"
        ));
    }

    // Get process name using platform-specific utils
    use crate::backends::process::create_process_utils;
    let process_utils = create_process_utils();
    let process_name = process_utils
        .get_process_name(pid)
        .unwrap_or_else(|_| format!("PID {}", pid));

    println!("bproc v0.6.0 - CLI Mode");
    println!();
    println!("Throttling process: {} (PID {})", process_name, pid);
    if let Some(dl) = download_limit {
        println!("  Download limit: {}/s", human_readable(dl));
    }
    if let Some(ul) = upload_limit {
        println!("  Upload limit:   {}/s", human_readable(ul));
    }
    if let Some(dur) = args.duration {
        println!("  Duration:       {} seconds", dur);
    } else {
        println!("  Duration:       Until Ctrl+C");
    }
    println!();

    // Load config to get backend preferences (CLI mode also respects config)
    let config = config::Config::load().unwrap_or_else(|e| {
        eprintln!("bproc: ignoring unreadable config: {e:#}");
        config::Config::default()
    });

    // Determine backend preferences: CLI args override config file preferences
    let upload_preference = args
        .upload_backend
        .as_deref()
        .or(config.preferred_upload_backend.as_deref());
    let download_preference = args
        .download_backend
        .as_deref()
        .or(config.preferred_download_backend.as_deref());

    // Select backends
    let upload_backend = select_upload_backend(upload_preference);
    let download_backend = select_download_backend(download_preference);

    if let Some(ref backend) = upload_backend {
        println!("Using upload backend:   {}", backend.name());
    } else {
        println!("Upload backend:         Not available");
    }

    if let Some(ref backend) = download_backend {
        println!("Using download backend: {}", backend.name());
    } else {
        println!("Download backend:       Not available");
    }
    println!();

    // Create throttle manager
    let mut throttle_manager = ThrottleManager::new(upload_backend, download_backend);

    // Apply throttle
    let limit = ThrottleLimit {
        upload_limit,
        download_limit,
        traffic_type: crate::process::TrafficType::All, // Default to all traffic in CLI mode
    };

    throttle_manager.throttle_process(pid, process_name.clone(), &limit)?;
    println!("✅ Throttle applied successfully!");
    println!();

    // Wait for duration or Ctrl+C
    if let Some(duration) = args.duration {
        println!(
            "Running for {} seconds... (Press Ctrl+C to stop early)",
            duration
        );
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(duration)) => {
                println!("\n⏱️  Duration elapsed, removing throttle...");
            }
            _ = signal::ctrl_c() => {
                println!("\n🛑 Received Ctrl+C, removing throttle...");
            }
        }
    } else {
        println!("Press Ctrl+C to stop and remove throttle...");
        signal::ctrl_c().await?;
        println!("\n🛑 Received Ctrl+C, removing throttle...");
    }

    // Remove throttle
    throttle_manager.remove_throttle(pid)?;
    println!("✅ Throttle removed successfully!");

    Ok(())
}

fn main() -> Result<()> {
    // Parse CLI arguments
    let args = Args::parse();

    if std::env::var("RUST_LOG").is_ok() {
        pretty_env_logger::formatted_builder()
            .parse_default_env()
            .init();
    }

    // The privileged helper (started by `sudo bproc`, sudo, pkexec, the
    // macOS dialog or UAC) runs its own runtime.
    if let Some(cli::Command::Broker(broker)) = &args.command {
        return privileged::broker::main(broker.clone());
    }

    // `sudo bproc`: fork the privileged helper and continue as the invoking
    // user, before any thread exists. The UI and the assistant never run as
    // root; privileged work goes to the helper.
    #[cfg(unix)]
    let split = if hosts_assistant_or_ui(&args) {
        privileged::split::invoker()
            .map(|invoker| privileged::split::split(&invoker))
            .transpose()?
    } else {
        None
    };
    #[cfg(not(unix))]
    let split: Option<()> = None;

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main(args, split))
}

/// Interactive explorer or `bproc ask`: the modes that host the assistant.
#[cfg(unix)]
fn hosts_assistant_or_ui(args: &Args) -> bool {
    let interactive = args.command.is_none() && args.pid.is_none() && !args.list_backends;
    #[cfg(feature = "assistant")]
    let ask = matches!(args.command, Some(cli::Command::Ask(_)));
    #[cfg(not(feature = "assistant"))]
    let ask = false;
    interactive || ask
}

#[cfg(unix)]
type Split = privileged::split::Split;
#[cfg(not(unix))]
type Split = ();

/// Connect the UI to the helper `split` forked.
#[cfg(unix)]
async fn attach_split(split: Split) -> Result<()> {
    let Split { stream, broker_pid } = split;
    let client = privileged::on_connection_runtime(async move {
        stream.set_nonblocking(true).map_err(|e| e.to_string())?;
        let stream = tokio::net::UnixStream::from_std(stream).map_err(|e| e.to_string())?;
        let (read, write) = stream.into_split();
        bproc_broker::Client::connect(read, write, &privileged::build_id())
            .await
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|error| anyhow::anyhow!("connecting to bproc's privileged helper: {error}"))?;
    privileged::split::reap(broker_pid);
    privileged::privileges().attach(client, "sudo", None);
    Ok(())
}

async fn async_main(mut args: Args, split: Option<Split>) -> Result<()> {
    #[cfg(unix)]
    if let Some(split) = split {
        attach_split(split).await?;
    }
    #[cfg(not(unix))]
    let _ = split;

    if let Some(command) = args.command.take() {
        return cli::run(command).await;
    }

    // Initialize BPF configuration
    #[cfg(feature = "throttle-ebpf")]
    {
        use crate::backends::throttle::{BpfAttachMethod, BpfConfig, init_bpf_config};

        // Parse attach method from CLI arg or environment
        let attach_method = BpfAttachMethod::from_env_and_arg(args.bpf_attach_method.as_deref());
        init_bpf_config(BpfConfig::new(attach_method));

        log::info!("BPF attach method: {:?}", attach_method);
    }

    // Handle --list-backends
    if args.list_backends {
        print_available_backends();
        return Ok(());
    }

    // Handle CLI mode (--pid specified)
    if args.pid.is_some() {
        return run_cli_mode(&args).await;
    }

    // Load config FIRST to get backend preferences. An unreadable file is
    // moved aside (never silently overwritten) and reported in the UI.
    let config::Loaded {
        config,
        warning: config_warning,
    } = config::Config::load_checked();

    // Create app state
    let mut app = AppState::new();
    app.explorer =
        ui::explorer::ExplorerState::new(config.explorer.clone(), config.watch_rules.clone());
    if let Some(warning) = config_warning {
        eprintln!("bproc: {warning}");
        app.explorer
            .toasts
            .push(ui::explorer::toasts::Severity::Warning, warning);
    }
    // A first guess; the runtime clears it as soon as packets are attributed
    // (e.g. macOS with ChmodBPF access works without root).
    #[cfg(all(unix, feature = "monitor-pnet"))]
    if !privileged::privileges().level().is_privileged() {
        app.explorer.network_note = Some(ui::explorer::CAPTURE_PRIVILEGE_NOTE.into());
    }
    // Windows polls per-process traffic without pnet.
    #[cfg(not(any(feature = "monitor-pnet", target_os = "windows")))]
    {
        app.explorer.network_note = Some("Built without network monitoring".into());
    }

    // Load interface filter from config
    if let Some(ref filters) = config.filtered_interfaces {
        app.active_interface_filters = Some(filters.clone());

        if filters.is_empty() {
            log::info!("Loaded filter: showing no interfaces");
            app.status_message = "Loaded filter: showing no interfaces".to_string();
        } else {
            log::info!("Loaded interface filter: {}", filters.join(", "));
            app.status_message = format!("Loaded interface filter: {}", filters.join(", "));
        }
    }

    // Load traffic view mode from config
    if let Some(traffic_type) = config.traffic_view_mode {
        app.traffic_view_mode = match traffic_type {
            crate::process::TrafficType::All => ui::TrafficViewMode::All,
            crate::process::TrafficType::Internet => ui::TrafficViewMode::Internet,
            crate::process::TrafficType::Local => ui::TrafficViewMode::Local,
        };
        log::info!("Loaded traffic view mode: {:?}", app.traffic_view_mode);
    }

    // Determine backend preferences: CLI args override config file preferences
    let upload_preference = args
        .upload_backend
        .as_deref()
        .or(config.preferred_upload_backend.as_deref());
    let download_preference = args
        .download_backend
        .as_deref()
        .or(config.preferred_download_backend.as_deref());
    let socket_mapper_preference_str = args
        .socket_mapper
        .clone()
        .or_else(|| config.preferred_socket_mapper.clone());
    let socket_mapper_preference = socket_mapper_preference_str.as_deref();

    // Log which preference source is being used
    if let Some(pref) = upload_preference {
        if args.upload_backend.is_some() {
            log::info!("Using upload backend from CLI: {}", pref);
        } else {
            log::info!("Using upload backend from config: {}", pref);
        }
    }
    if let Some(pref) = download_preference {
        if args.download_backend.is_some() {
            log::info!("Using download backend from CLI: {}", pref);
        } else {
            log::info!("Using download backend from config: {}", pref);
        }
    }
    if let Some(pref) = socket_mapper_preference {
        if args.socket_mapper.is_some() {
            log::info!("Using socket mapper from CLI: {}", pref);
        } else {
            log::info!("Using socket mapper from config: {}", pref);
        }
    }
    if let Some(pref) = socket_mapper_preference {
        log::info!("Using socket mapper from CLI: {}", pref);
    }

    // Bandwidth limits live with the privileged helper; the throttle service
    // hands it these preferences whenever one connects.
    let throttle_preferences = (
        upload_preference.map(String::from),
        download_preference.map(String::from),
    );

    // Network monitoring runs wherever bproc sees the most traffic: in the
    // helper once there is one, in this process until then.
    let (monitor_cmd_tx, monitor_cmd_rx) = tokio::sync::mpsc::unbounded_channel::<MonitorCommand>();
    let (monitor_update_tx, monitor_update_rx) = tokio::sync::mpsc::channel::<MonitorUpdate>(32);
    let monitor_thread = privileged::network::spawn(
        socket_mapper_preference.map(String::from),
        monitor_cmd_rx,
        monitor_update_tx,
    );

    // Saved throttles are restored by the throttle service once the TUI is
    // up (and re-applied whenever a matching process starts), so failures
    // reach the user as toasts instead of only the log.
    if args.no_restore {
        log::info!("Skipping throttle restoration (--no-restore flag)");
    }

    let refresh = std::time::Duration::from_millis(config.explorer.refresh_ms.max(250));
    let (collector, procs) = crate::procs::collector::spawn_with(
        Box::new(privileged::ops::process::RoutedSampler::new()),
        refresh,
    );

    // Run the app with channel receivers. bmux's TUI runtime runs on
    // switchy_async's native executor; bproc's own commands still use Tokio
    // (spawn_blocking, timers), so drive the native runtime on this thread
    // while it stays inside Tokio's context.
    let startup = tui_runtime::Startup {
        collector,
        procs,
        app,
        throttle_preferences,
        config,
        monitor: monitor_update_rx,
        monitor_commands: monitor_cmd_tx,
        monitor_thread,
        save: !args.no_save,
        restore: !args.no_restore,
        socket_mapper: socket_mapper_preference_str,
    };
    tokio::task::block_in_place(|| {
        switchy_async::runtime::Runtime::new().block_on(tui_runtime::run(startup))
    })
}

/// Re-targeting saved throttles after a restart. PIDs do not survive a
/// restart, so a saved entry applies to the same process (PID + start time)
/// or to exactly one unambiguous match by executable; never to every process
/// sharing a name.
mod restore {
    use crate::config::SavedThrottle;
    use std::collections::{HashMap, HashSet};

    /// A running process as seen at startup (threads already excluded).
    #[derive(Debug, Clone)]
    pub struct Running {
        pub pid: i32,
        pub name: String,
        pub exe: Option<String>,
        pub cmdline: Option<String>,
        pub start_time: u64,
    }

    /// Every running process (threads excluded: a TID must never receive
    /// its own limit).
    pub fn running_processes() -> Vec<Running> {
        let system = sysinfo::System::new_with_specifics(
            sysinfo::RefreshKind::nothing().with_processes(
                sysinfo::ProcessRefreshKind::nothing()
                    .with_exe(sysinfo::UpdateKind::Always)
                    .with_cmd(sysinfo::UpdateKind::Always)
                    .without_tasks(),
            ),
        );
        system
            .processes()
            .iter()
            .filter(|(_, p)| p.thread_kind().is_none())
            .map(|(pid, p)| Running {
                pid: pid.as_u32() as i32,
                name: p.name().to_string_lossy().into_owned(),
                exe: p.exe().map(|e| e.display().to_string()),
                cmdline: {
                    let cmd: Vec<String> = p
                        .cmd()
                        .iter()
                        .map(|a| a.to_string_lossy().into_owned())
                        .collect();
                    (!cmd.is_empty()).then(|| cmd.join(" "))
                },
                start_time: p.start_time(),
            })
            .collect()
    }

    #[derive(Debug, Default)]
    pub struct Plan<'a> {
        /// Each PID at most once.
        pub targets: Vec<(i32, &'a SavedThrottle)>,
        /// Human explanations for entries that were not restored.
        pub skipped: Vec<String>,
    }

    pub fn plan<'a>(saved: &'a HashMap<i32, SavedThrottle>, running: &[Running]) -> Plan<'a> {
        let mut plan = Plan::default();
        let mut seen = HashSet::new();
        // Deterministic order for logs and tests.
        let mut entries: Vec<_> = saved.iter().collect();
        entries.sort_by_key(|(pid, _)| **pid);
        for (saved_pid, throttle) in entries {
            let same = running.iter().find(|r| {
                r.pid == *saved_pid
                    && r.name == throttle.process_name
                    && throttle.start_time.is_some_and(|t| t == r.start_time)
            });
            let target = match same {
                Some(r) => Some(r.pid),
                None => match &throttle.exe {
                    None => {
                        plan.skipped.push(format!(
                            "Saved throttle for {} (was PID {saved_pid}) has no executable path; not re-targeted",
                            throttle.process_name
                        ));
                        None
                    }
                    Some(exe) => {
                        let matches: Vec<&Running> = running
                            .iter()
                            .filter(|r| {
                                r.name == throttle.process_name
                                    && r.exe.as_deref() == Some(exe.as_str())
                                    && throttle
                                        .cmdline
                                        .as_ref()
                                        .is_none_or(|c| r.cmdline.as_ref() == Some(c))
                            })
                            .collect();
                        match matches.as_slice() {
                            [only] => Some(only.pid),
                            [] => {
                                log::info!(
                                    "Saved throttle for {} (was PID {saved_pid}) has no running match",
                                    throttle.process_name
                                );
                                None
                            }
                            many => {
                                plan.skipped.push(format!(
                                    "Saved throttle for {} (was PID {saved_pid}) matches {} processes; not restored",
                                    throttle.process_name,
                                    many.len()
                                ));
                                None
                            }
                        }
                    }
                },
            };
            if let Some(pid) = target
                && seen.insert(pid)
            {
                plan.targets.push((pid, throttle));
            }
        }
        plan
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn saved(name: &str, exe: Option<&str>, start: Option<u64>) -> SavedThrottle {
            SavedThrottle {
                process_name: name.into(),
                exe: exe.map(String::from),
                start_time: start,
                cmdline: None,
                upload_limit: Some(1),
                download_limit: None,
                ..Default::default()
            }
        }

        fn running(pid: i32, name: &str, exe: &str, start: u64) -> Running {
            Running {
                pid,
                name: name.into(),
                exe: Some(exe.into()),
                cmdline: None,
                start_time: start,
            }
        }

        #[test]
        fn same_process_is_restored_alone_even_when_others_share_its_name() {
            let saved: HashMap<_, _> =
                [(4242, saved("node", Some("/usr/bin/node"), Some(77)))].into();
            let procs: Vec<_> = (0..12)
                .map(|i| running(4000 + i, "node", "/usr/bin/node", 10 + i as u64))
                .chain([running(4242, "node", "/usr/bin/node", 77)])
                .collect();
            let plan = plan(&saved, &procs);
            assert_eq!(
                plan.targets.iter().map(|(p, _)| *p).collect::<Vec<_>>(),
                vec![4242]
            );
        }

        #[test]
        fn ambiguous_or_exe_less_entries_are_skipped() {
            let saved: HashMap<_, _> = [
                (1, saved("node", Some("/usr/bin/node"), Some(5))),
                (2, saved("python", None, None)),
            ]
            .into();
            let procs = vec![
                running(10, "node", "/usr/bin/node", 1),
                running(11, "node", "/usr/bin/node", 2),
                running(12, "python", "/usr/bin/python", 3),
            ];
            let plan = plan(&saved, &procs);
            assert!(plan.targets.is_empty());
            assert_eq!(plan.skipped.len(), 2);
        }

        #[test]
        fn a_unique_exe_match_is_retargeted_once() {
            let saved: HashMap<_, _> = [
                (1, saved("db", Some("/opt/db"), Some(5))),
                (2, saved("db", Some("/opt/db"), Some(6))),
            ]
            .into();
            let procs = vec![running(99, "db", "/opt/db", 1)];
            let plan = plan(&saved, &procs);
            assert_eq!(
                plan.targets.iter().map(|(p, _)| *p).collect::<Vec<_>>(),
                vec![99],
                "a PID is never throttled twice"
            );
        }

        #[test]
        fn a_reused_pid_with_another_start_time_is_not_the_same_process() {
            let saved: HashMap<_, _> = [(7, saved("db", Some("/opt/db"), Some(5)))].into();
            let procs = vec![
                running(7, "db", "/opt/db", 6),
                running(8, "db", "/opt/db", 9),
            ];
            let plan = plan(&saved, &procs);
            assert!(plan.targets.is_empty());
            assert_eq!(plan.skipped.len(), 1);
        }
    }
}
