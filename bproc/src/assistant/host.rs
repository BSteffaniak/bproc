//! Answers the assistant's questions from the explorer's live state: the
//! process store, the event log, watch rules, throttles, and the screen.
//! Everything here is synchronous and reads (navigation aside); the deep
//! process scan is the one answer that needs a blocking task (see
//! [`Reply::Deep`]).
use std::collections::{BTreeMap, HashMap, HashSet};

use bproc_assistant::tools::{
    DetailSection, EventKindArg, GroupBy, ListProcesses, Metric, ProcessDetail, RecentEvents,
    ScreenArg, TopConsumers,
};
use bproc_assistant::{HostAnswer, HostQuery, Navigate, tool_error};
use serde_json::{Value, json};

use crate::backends::ActiveThrottle;
use crate::config::{AssistantSettings, ShareCmdline};
use crate::procs::columns::{ColumnCtx, ColumnId};
use crate::procs::detail::DeepDetail;
use crate::procs::filter::Filter;
use crate::procs::model::fmt;
use crate::procs::store::{Row, SortSpec, UserScope, ViewSpec};
use crate::procs::watch::EventKind;
use crate::procs::{ProcessKey, model::now_ms};
use crate::ui::explorer::ExplorerState;
use crate::ui::explorer::hits::Screen;

/// Default rows of a listing.
const DEFAULT_LIMIT: usize = 25;
/// Most rows of any listing.
const MAX_LIMIT: usize = 200;
/// Most children, connections, files, or threads in a detail answer.
const MAX_ITEMS: usize = 40;
/// Longest command line sent.
const MAX_COMMAND: usize = 600;

/// What the host needs besides the explorer.
pub struct HostEnv<'a> {
    pub settings: &'a AssistantSettings,
    pub throttles: &'a HashMap<i32, ActiveThrottle>,
}

/// How a query is answered.
pub enum Reply {
    /// Right away.
    Now(HostAnswer),
    /// After a deep scan of `key` (blocking); finish with [`finish_detail`].
    Deep {
        key: ProcessKey,
        summary: Value,
        sections: Vec<DetailSection>,
    },
}

/// Answer `query` from the explorer's state.
pub fn answer(explorer: &mut ExplorerState, env: &HostEnv<'_>, query: HostQuery) -> Reply {
    let now = |answer: HostAnswer| Reply::Now(answer);
    match query {
        HostQuery::SystemOverview => now(Ok(system_overview(explorer))),
        HostQuery::ListProcesses(args) => now(list_processes(explorer, env, &args)),
        HostQuery::TopConsumers(args) => now(Ok(top_consumers(explorer, env, &args))),
        HostQuery::ProcessDetail(args) => process_detail(explorer, env, &args),
        HostQuery::ProcessTree { pid } => now(process_tree(explorer, pid)),
        HostQuery::RecentEvents(args) => now(Ok(recent_events(explorer, &args))),
        HostQuery::ListWatches => now(Ok(list_watches(explorer))),
        HostQuery::ListThrottles => now(Ok(list_throttles(explorer, env))),
        HostQuery::ValidateFilter { query } => now(Ok(validate_filter(explorer, &query))),
        HostQuery::Screen => now(Ok(screen_summary(explorer))),
        HostQuery::Navigate(navigate) => now(self::navigate(explorer, navigate)),
        // The session and runtime answer these; see `mod.rs`.
        HostQuery::PlanAction(_)
        | HostQuery::ApplyPlan { .. }
        | HostQuery::SetThrottle(_)
        | HostQuery::RemoveThrottle { .. }
        | HostQuery::AddWatchRule(_)
        | HostQuery::RemoveWatchRule { .. }
        | HostQuery::EnableWatchRule { .. } => now(Err(tool_error(
            "UNAVAILABLE",
            "bproc cannot act on processes here",
        ))),
    }
}

// ---- helpers -----------------------------------------------------------------------

pub(super) fn ctx(explorer: &ExplorerState) -> ColumnCtx {
    ColumnCtx {
        traffic: explorer.traffic,
        now_ms: explorer.store.acquired_at_ms(),
        mem_total: explorer.store.system().mem_total,
    }
}

/// History samples covering `secs` at the configured refresh rate.
fn samples_for(explorer: &ExplorerState, secs: u64) -> usize {
    let refresh_ms = explorer.settings.refresh_ms.max(250);
    ((secs * 1000) / refresh_ms).clamp(1, 10_000) as usize
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn live(explorer: &ExplorerState, pid: i32) -> Result<&Row, bproc_assistant::ToolError> {
    explorer
        .store
        .by_pid(pid)
        .filter(|row| !row.is_ghost())
        .ok_or_else(|| tool_error("NOT_FOUND", format!("No running process has PID {pid}")))
}

/// The command line as the user's settings allow it to be shared.
pub fn shared_command(row: &Row, settings: &AssistantSettings) -> Option<String> {
    let record = &row.entry.record;
    let text = match settings.share_cmdline {
        ShareCmdline::Never => return None,
        ShareCmdline::Always => record.command(),
        ShareCmdline::Redacted if record.cmdline.is_empty() => record.name.clone(),
        ShareCmdline::Redacted => bproc_assistant::redact::redact_args(&record.cmdline).join(" "),
    };
    Some(crate::ui::explorer::paint::truncate(&text, MAX_COMMAND))
}

/// The fields every process row carries.
pub(super) fn row_summary(row: &Row, ctx: &ColumnCtx) -> serde_json::Map<String, Value> {
    let sample = &row.entry.sample;
    let mut map = serde_json::Map::new();
    map.insert("pid".into(), json!(row.key().pid));
    map.insert("start_time".into(), json!(row.key().start_time));
    map.insert("name".into(), json!(row.name()));
    map.insert(
        "user".into(),
        json!(row.entry.record.user.clone().unwrap_or_default()),
    );
    map.insert(
        "cpu_percent".into(),
        json!(round1(f64::from(sample.cpu_percent))),
    );
    map.insert("mem".into(), json!(fmt::bytes(sample.mem_rss)));
    map.insert(
        "mem_percent".into(),
        json!(round1(f64::from(sample.mem_percent))),
    );
    if row.is_ghost() {
        map.insert("exited".into(), json!(true));
    }
    let _ = ctx;
    map
}

fn column_value(column: ColumnId, row: &Row, ctx: &ColumnCtx) -> Value {
    match column.numeric(row, ctx) {
        Some(value) if !matches!(column, ColumnId::Rss | ColumnId::Virt) => json!(round1(value)),
        _ => {
            let text = column.text(row, ctx);
            if text.is_empty() || text == "–" {
                Value::Null
            } else {
                json!(text)
            }
        }
    }
}

// ---- system ------------------------------------------------------------------------

/// Average and peak of the last `n` values.
fn stats(values: &[f64]) -> Option<(f64, f64)> {
    if values.is_empty() {
        return None;
    }
    let avg = values.iter().sum::<f64>() / values.len() as f64;
    let max = values.iter().copied().fold(f64::MIN, f64::max);
    Some((avg, max))
}

fn byte_trend(ring: &crate::procs::history::Ring<u64>, n: usize, rate: bool) -> Value {
    let values: Vec<f64> = ring.tail(n).into_iter().map(|v| v as f64).collect();
    let human = |v: f64| {
        if rate {
            fmt::rate(v as u64)
        } else {
            fmt::bytes(v as u64)
        }
    };
    match stats(&values) {
        Some((avg, max)) => json!({
            "now": human(*values.last().unwrap_or(&0.0)),
            "avg": human(avg),
            "peak": human(max),
            "first": human(values[0]),
        }),
        None => Value::Null,
    }
}

fn system_overview(explorer: &ExplorerState) -> Value {
    let store = &explorer.store;
    let system = store.system();
    let cores = system.cpus.len().max(1);
    let history = store.system_history();
    let window = 60;
    let n = samples_for(explorer, window);
    let cpu: Vec<f64> = history
        .cpu_total
        .tail(n)
        .into_iter()
        .map(f64::from)
        .collect();
    let load: Vec<f64> = history.load1.tail(n).into_iter().map(f64::from).collect();
    let mut caveats = Vec::new();
    if let Some(note) = &explorer.network_note {
        caveats.push(note.clone());
    }
    let hidden = explorer.permission_limited;
    if hidden > 0 {
        caveats.push(format!(
            "{hidden} processes are partly hidden by permissions (the user can press A in bproc to grant administrator rights)"
        ));
    }
    if store.rows().is_empty() {
        caveats.push("bproc has not sampled processes yet".to_string());
    }
    let mem_used_percent = if system.mem_total > 0 {
        round1(system.mem_used as f64 * 100.0 / system.mem_total as f64)
    } else {
        0.0
    };
    json!({
        "hostname": system.hostname,
        "os": system.os,
        "uptime": fmt::duration_secs(system.uptime_secs),
        "cores": cores,
        "cpu_total_percent": round1(f64::from(system.cpu_total)),
        "per_core_percent": system.cpus.iter().map(|c| c.round() as i64).collect::<Vec<_>>(),
        "load_average": system.load_average.map(round1),
        "load_per_core": round1(system.load_average[0] / cores as f64),
        "memory": {
            "total": fmt::bytes(system.mem_total),
            "used": fmt::bytes(system.mem_used),
            "available": fmt::bytes(system.mem_available),
            "used_percent": mem_used_percent,
        },
        "swap": {
            "total": fmt::bytes(system.swap_total),
            "used": fmt::bytes(system.swap_used),
        },
        "tasks": {
            "total": system.tasks.total,
            "running": system.tasks.running,
            "sleeping": system.tasks.sleeping,
            "stopped": system.tasks.stopped,
            "zombie": system.tasks.zombie,
            "threads": system.tasks.threads,
        },
        "trends_last_60s": {
            "cpu_total_percent": stats(&cpu).map(|(avg, max)| json!({"avg": round1(avg), "peak": round1(max)})),
            "load1": stats(&load).map(|(avg, max)| json!({"avg": round1(avg), "peak": round1(max)})),
            "mem_used": byte_trend(&history.mem_used, n, false),
            "swap_used": byte_trend(&history.swap_used, n, false),
            "disk_read": byte_trend(&history.disk_read, n, true),
            "disk_write": byte_trend(&history.disk_write, n, true),
            "net_down": byte_trend(&history.net_down, n, true),
            "net_up": byte_trend(&history.net_up, n, true),
        },
        "processes": store.len_live(),
        "caveats": caveats,
    })
}

// ---- listings ----------------------------------------------------------------------

pub(super) fn parse_filter(
    query: Option<&str>,
) -> Result<Option<Filter>, bproc_assistant::ToolError> {
    match query.map(str::trim) {
        Some(q) if !q.is_empty() => Filter::parse(q).map(Some).map_err(|e| {
            tool_error(
                "INVALID_FILTER",
                format!(
                    "{} (at \"{}\"). Check it with validate_filter.",
                    e.message,
                    q.get(e.span.0..e.span.1).unwrap_or(q)
                ),
            )
        }),
        _ => Ok(None),
    }
}

fn sort_column(key: Option<&str>) -> Result<ColumnId, bproc_assistant::ToolError> {
    match key {
        None => Ok(ColumnId::Cpu),
        Some(key) => ColumnId::from_filter_key(key)
            .ok_or_else(|| tool_error("INVALID_ARGUMENTS", format!("Unknown column key {key}"))),
    }
}

/// Live processes matching `filter`, sorted by `column`.
pub(super) fn matching_rows<'a>(
    explorer: &'a ExplorerState,
    filter: Option<&Filter>,
    column: ColumnId,
    descending: bool,
    include_kernel_threads: bool,
) -> Vec<&'a Row> {
    let collapsed = HashSet::new();
    explorer
        .store
        .view(&ViewSpec {
            sort: SortSpec { column, descending },
            filter,
            tree: false,
            collapsed: &collapsed,
            hide_kernel_threads: !include_kernel_threads,
            users: UserScope::All,
            net_active_only: false,
            pinned: &[],
            frozen_order: None,
            ctx: ctx(explorer),
        })
        .iter()
        .filter_map(|view| explorer.store.get(&view.key))
        .filter(|row| !row.is_ghost())
        .collect()
}

fn list_processes(explorer: &ExplorerState, env: &HostEnv<'_>, args: &ListProcesses) -> HostAnswer {
    let filter = parse_filter(args.filter.as_deref())?;
    let column = sort_column(args.sort.as_deref())?;
    let columns: Vec<ColumnId> = args
        .columns
        .iter()
        .flatten()
        .map(|key| {
            ColumnId::from_filter_key(key)
                .ok_or_else(|| tool_error("INVALID_ARGUMENTS", format!("Unknown column key {key}")))
        })
        .collect::<Result<_, _>>()?;
    let ctx = ctx(explorer);
    let rows = matching_rows(
        explorer,
        filter.as_ref(),
        column,
        !args.ascending && column.default_descending(),
        args.include_kernel_threads,
    );
    let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let total = rows.len();
    if let Some(group_by) = args.group_by {
        return Ok(groups(explorer, &rows, group_by, column, limit, total));
    }
    let processes: Vec<Value> = rows
        .iter()
        .take(limit)
        .map(|row| {
            let mut map = row_summary(row, &ctx);
            for &column in &columns {
                if column == ColumnId::Command {
                    map.insert("cmd".into(), json!(shared_command(row, env.settings)));
                } else {
                    map.insert(column.filter_key().into(), column_value(column, row, &ctx));
                }
            }
            Value::Object(map)
        })
        .collect();
    Ok(json!({
        "total_matches": total,
        "shown": processes.len(),
        "sorted_by": column.filter_key(),
        "processes": processes,
    }))
}

#[derive(Default)]
struct Group {
    processes: usize,
    cpu: f64,
    rss: u64,
    disk: u64,
    net: u64,
    pids: Vec<i32>,
}

fn groups(
    explorer: &ExplorerState,
    rows: &[&Row],
    by: GroupBy,
    column: ColumnId,
    limit: usize,
    total: usize,
) -> Value {
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    for row in rows {
        let key = match by {
            GroupBy::Name => row.name().to_string(),
            GroupBy::User => row.entry.record.user.clone().unwrap_or_else(|| "?".into()),
            GroupBy::Parent => match row.entry.record.ppid {
                Some(ppid) => explorer
                    .store
                    .by_pid(ppid)
                    .map(|parent| format!("{} ({ppid})", parent.name()))
                    .unwrap_or_else(|| format!("PID {ppid}")),
                None => "(no parent)".into(),
            },
        };
        let sample = &row.entry.sample;
        let group = groups.entry(key).or_default();
        group.processes += 1;
        group.cpu += f64::from(sample.cpu_percent);
        group.rss += sample.mem_rss;
        group.disk += sample.disk_read_rate + sample.disk_write_rate;
        group.net += row
            .net
            .as_ref()
            .map_or(0, |net| net.download_rate + net.upload_rate);
        if group.pids.len() < 10 {
            group.pids.push(row.key().pid);
        }
    }
    let mut groups: Vec<(String, Group)> = groups.into_iter().collect();
    let by_memory = matches!(column, ColumnId::Mem | ColumnId::Rss | ColumnId::Virt);
    groups.sort_by(|(_, a), (_, b)| {
        if by_memory {
            b.rss.cmp(&a.rss)
        } else {
            b.cpu.total_cmp(&a.cpu)
        }
    });
    let shown: Vec<Value> = groups
        .iter()
        .take(limit)
        .map(|(key, group)| {
            json!({
                "group": key,
                "processes": group.processes,
                "cpu_percent": round1(group.cpu),
                "mem": fmt::bytes(group.rss),
                "disk": fmt::rate(group.disk),
                "net": fmt::rate(group.net),
                "some_pids": group.pids,
            })
        })
        .collect();
    json!({
        "total_matches": total,
        "total_groups": groups.len(),
        "sorted_by": if by_memory { "mem" } else { "cpu" },
        "groups": shown,
    })
}

fn metric_label(metric: Metric) -> &'static str {
    match metric {
        Metric::Cpu => "cpu_percent",
        Metric::Mem => "mem",
        Metric::Disk => "disk",
        Metric::DiskRead => "disk_read",
        Metric::DiskWrite => "disk_write",
        Metric::Net => "net",
    }
}

fn top_consumers(explorer: &ExplorerState, env: &HostEnv<'_>, args: &TopConsumers) -> Value {
    let window = u64::from(args.window_secs.unwrap_or(60).clamp(1, 3600));
    let n = samples_for(explorer, window);
    let limit = args.limit.unwrap_or(10).clamp(1, MAX_LIMIT);
    let ctx = ctx(explorer);
    let mut ranked: Vec<(f64, f64, f64, &Row)> = explorer
        .store
        .rows()
        .iter()
        .filter(|row| !row.is_ghost() && !row.entry.record.kernel_thread)
        .filter_map(|row| {
            let history = explorer.store.history(&row.key())?;
            let values: Vec<f64> = match args.metric {
                Metric::Cpu => history.cpu.tail(n).into_iter().map(f64::from).collect(),
                Metric::Mem => history
                    .mem_rss
                    .tail(n)
                    .into_iter()
                    .map(|v| v as f64)
                    .collect(),
                Metric::DiskRead => history
                    .disk_read
                    .tail(n)
                    .into_iter()
                    .map(|v| v as f64)
                    .collect(),
                Metric::DiskWrite => history
                    .disk_write
                    .tail(n)
                    .into_iter()
                    .map(|v| v as f64)
                    .collect(),
                Metric::Disk => history
                    .disk_read
                    .tail(n)
                    .into_iter()
                    .zip(history.disk_write.tail(n))
                    .map(|(r, w)| (r + w) as f64)
                    .collect(),
                Metric::Net => history
                    .net_down
                    .tail(n)
                    .into_iter()
                    .zip(history.net_up.tail(n))
                    .map(|(d, u)| (d + u) as f64)
                    .collect(),
            };
            let (avg, peak) = stats(&values)?;
            let now = *values.last()?;
            Some((avg, peak, now, row))
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
    let human = |value: f64| match args.metric {
        Metric::Cpu => json!(round1(value)),
        Metric::Mem => json!(fmt::bytes(value as u64)),
        _ => json!(fmt::rate(value as u64)),
    };
    let processes: Vec<Value> = ranked
        .iter()
        .take(limit)
        .map(|(avg, peak, now, row)| {
            let mut map = row_summary(row, &ctx);
            map.insert("avg".into(), human(*avg));
            map.insert("peak".into(), human(*peak));
            map.insert("now".into(), human(*now));
            map.insert("cmd".into(), json!(shared_command(row, env.settings)));
            Value::Object(map)
        })
        .collect();
    let covered = explorer.store.system_history().cpu_total.len().min(n) as u64
        * explorer.settings.refresh_ms.max(250)
        / 1000;
    json!({
        "metric": metric_label(args.metric),
        "window_secs": window,
        "history_covered_secs": covered,
        "processes": processes,
    })
}

// ---- one process -------------------------------------------------------------------

fn process_detail(explorer: &ExplorerState, env: &HostEnv<'_>, args: &ProcessDetail) -> Reply {
    let row = match explorer.store.by_pid(args.pid) {
        Some(row) => row,
        None => {
            return Reply::Now(Err(tool_error(
                "NOT_FOUND",
                format!("No process has PID {}", args.pid),
            )));
        }
    };
    if let Some(start_time) = args.start_time
        && start_time != row.key().start_time
    {
        return Reply::Now(Err(tool_error(
            "PID_REUSED",
            format!(
                "PID {} is now a different process ({}); the one you meant has exited",
                args.pid,
                row.name()
            ),
        )));
    }
    let ctx = ctx(explorer);
    let record = &row.entry.record;
    let sample = &row.entry.sample;
    let mut map = row_summary(row, &ctx);
    map.insert("cmd".into(), json!(shared_command(row, env.settings)));
    map.insert("exe".into(), json!(record.exe));
    map.insert("cwd".into(), json!(record.cwd));
    map.insert("tty".into(), json!(record.tty));
    map.insert("group".into(), json!(record.group));
    map.insert("state".into(), json!(sample.state.label()));
    map.insert("age".into(), column_value(ColumnId::Started, row, &ctx));
    map.insert("cpu_time".into(), json!(fmt::cpu_time(sample.cpu_time_ms)));
    map.insert("virtual_mem".into(), json!(fmt::bytes(sample.mem_virtual)));
    map.insert("threads".into(), json!(sample.threads));
    map.insert("nice".into(), json!(sample.nice));
    map.insert("open_fds".into(), json!(sample.open_fds));
    map.insert(
        "disk".into(),
        json!({
            "read": fmt::rate(sample.disk_read_rate),
            "write": fmt::rate(sample.disk_write_rate),
            "read_total": fmt::bytes(sample.disk_read_total),
            "write_total": fmt::bytes(sample.disk_write_total),
        }),
    );
    if let Some(net) = &row.net {
        let connections: Vec<Value> = net
            .connections
            .iter()
            .take(MAX_ITEMS)
            .map(|c| {
                json!(
                    format!(
                        "{} {}:{} → {}:{} {}",
                        c.protocol,
                        c.local_addr,
                        c.local_port,
                        c.remote_addr,
                        c.remote_port,
                        c.state
                    )
                    .trim_end()
                    .to_string()
                )
            })
            .collect();
        map.insert(
            "network".into(),
            json!({
                "down": fmt::rate(net.download_rate),
                "up": fmt::rate(net.upload_rate),
                "received_total": fmt::bytes(net.total_download),
                "sent_total": fmt::bytes(net.total_upload),
                "connections": net.connections.len(),
                "some_connections": connections,
            }),
        );
    }
    if let Some(throttle) = env.throttles.get(&args.pid) {
        map.insert("throttle".into(), throttle_json(throttle));
    }
    if let Some(ppid) = record.ppid {
        map.insert(
            "parent".into(),
            json!({
                "pid": ppid,
                "name": explorer.store.by_pid(ppid).map(|p| p.name().to_string()),
            }),
        );
    }
    let children = explorer.store.children(&row.key());
    map.insert(
        "children".into(),
        json!({
            "count": children.len(),
            "some": children
                .iter()
                .take(MAX_ITEMS)
                .filter_map(|key| explorer.store.get(key))
                .map(|child| json!({"pid": child.key().pid, "name": child.name(), "cpu_percent": round1(f64::from(child.entry.sample.cpu_percent))}))
                .collect::<Vec<_>>(),
        }),
    );
    if let Some(history) = explorer.store.history(&row.key()) {
        let n = samples_for(explorer, 60);
        let cpu: Vec<f64> = history.cpu.tail(n).into_iter().map(f64::from).collect();
        map.insert(
            "last_60s".into(),
            json!({
                "cpu_percent": stats(&cpu).map(|(avg, max)| json!({"avg": round1(avg), "peak": round1(max)})),
                "mem": byte_trend(&history.mem_rss, n, false),
            }),
        );
    }
    let summary = Value::Object(map);
    if args.include.is_empty() || row.is_ghost() {
        return Reply::Now(Ok(summary));
    }
    Reply::Deep {
        key: row.key(),
        summary,
        sections: args.include.clone(),
    }
}

/// Add the deep sections of `detail` to `summary`.
pub fn finish_detail(mut summary: Value, sections: &[DetailSection], detail: &DeepDetail) -> Value {
    fn section<T>(items: &Result<Vec<T>, String>, f: impl Fn(&T) -> Value) -> Value {
        match items {
            Ok(items) => json!({
                "count": items.len(),
                "items": items.iter().take(MAX_ITEMS).map(f).collect::<Vec<_>>(),
            }),
            Err(why) => json!({ "unavailable": why }),
        }
    }
    let Some(map) = summary.as_object_mut() else {
        return summary;
    };
    for section_kind in sections {
        let (key, value) = match section_kind {
            DetailSection::Threads => (
                "threads_detail",
                section(&detail.threads, |t| {
                    json!({
                        "tid": t.tid,
                        "name": t.name,
                        "state": t.state.label(),
                        "cpu_percent": t.cpu_percent.map(|c| round1(f64::from(c))),
                    })
                }),
            ),
            DetailSection::Files => (
                "open_files",
                section(
                    &detail.files,
                    |f| json!({ "fd": f.fd, "kind": format!("{:?}", f.kind).to_lowercase(), "target": f.target }),
                ),
            ),
            DetailSection::Limits => (
                "limits",
                section(
                    &detail.limits,
                    |l| json!({ "name": l.name, "soft": l.soft, "hard": l.hard, "unit": l.unit }),
                ),
            ),
            DetailSection::Cgroups => ("cgroups", section(&detail.cgroups, |c| json!(c))),
        };
        map.insert(key.into(), value);
    }
    summary
}

fn process_tree(explorer: &ExplorerState, pid: i32) -> HostAnswer {
    let row = live(explorer, pid)?;
    let store = &explorer.store;
    let brief = |key: &ProcessKey| {
        store.get(key).map(|r| {
            json!({
                "pid": key.pid,
                "name": r.name(),
                "cpu_percent": round1(f64::from(r.entry.sample.cpu_percent)),
                "mem": fmt::bytes(r.entry.sample.mem_rss),
            })
        })
    };
    let ancestors: Vec<Value> = store
        .ancestors(&row.key())
        .iter()
        .filter_map(brief)
        .collect();
    let descendants = store.descendants(&row.key());
    let (mut cpu, mut rss) = (
        f64::from(row.entry.sample.cpu_percent),
        row.entry.sample.mem_rss,
    );
    for key in &descendants {
        if let Some(r) = store.get(key) {
            cpu += f64::from(r.entry.sample.cpu_percent);
            rss += r.entry.sample.mem_rss;
        }
    }
    Ok(json!({
        "process": brief(&row.key()),
        "ancestors": ancestors,
        "descendants": descendants.len(),
        "some_descendants": descendants.iter().take(MAX_LIMIT).filter_map(brief).collect::<Vec<_>>(),
        "subtree_cpu_percent": round1(cpu),
        "subtree_mem": fmt::bytes(rss),
    }))
}

// ---- events, watches, throttles ----------------------------------------------------

fn event_kind(kind: EventKind) -> Option<EventKindArg> {
    match kind {
        EventKind::Started => Some(EventKindArg::Started),
        EventKind::Exited => Some(EventKindArg::Exited),
        EventKind::Alert => Some(EventKindArg::Alert),
        EventKind::Action => Some(EventKindArg::Action),
        EventKind::Info => None,
    }
}

fn ago(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 120 {
        format!("{secs}s ago")
    } else if secs < 7200 {
        format!("{}m ago", secs / 60)
    } else {
        format!("{}h ago", secs / 3600)
    }
}

fn recent_events(explorer: &ExplorerState, args: &RecentEvents) -> Value {
    let now = now_ms();
    let since = args.since_secs.unwrap_or(600).saturating_mul(1000);
    let limit = args.limit.unwrap_or(50).clamp(1, MAX_LIMIT);
    let name = args.name.as_deref().map(str::to_lowercase);
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let events: Vec<Value> = explorer
        .events
        .iter()
        .rev()
        .take_while(|event| now.saturating_sub(event.at_ms) <= since)
        .filter(|event| {
            let kind = event_kind(event.kind);
            (args.kinds.is_empty() || kind.is_some_and(|k| args.kinds.contains(&k)))
                && name
                    .as_deref()
                    .is_none_or(|name| event.name.to_lowercase().contains(name))
        })
        .inspect(|event| {
            if matches!(event.kind, EventKind::Started | EventKind::Exited) {
                *counts.entry(event.name.clone()).or_default() += 1;
            }
        })
        .take(limit)
        .map(|event| {
            json!({
                "when": ago(now.saturating_sub(event.at_ms)),
                "kind": format!("{:?}", event.kind).to_lowercase(),
                "pid": event.key.map(|k| k.pid),
                "name": event.name,
                "message": event.message,
            })
        })
        .collect();
    let mut churn: Vec<(String, usize)> = counts.into_iter().filter(|(_, n)| *n >= 4).collect();
    churn.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    churn.truncate(10);
    json!({
        "window_secs": since / 1000,
        "events": events,
        "frequent_starts_and_exits": churn
            .into_iter()
            .map(|(name, n)| json!({"name": name, "events": n}))
            .collect::<Vec<_>>(),
    })
}

fn list_watches(explorer: &ExplorerState) -> Value {
    let rules: Vec<Value> = explorer
        .watch
        .rules
        .iter()
        .map(|rule| {
            json!({
                "id": rule.id,
                "name": rule.name,
                "enabled": rule.enabled,
                "rule": rule.describe(),
                "action": rule.action.label(),
            })
        })
        .collect();
    let alerting: Vec<Value> = explorer
        .alerting
        .iter()
        .map(|key| json!({"pid": key.pid, "name": explorer.name_of(key)}))
        .collect();
    json!({ "rules": rules, "alerting": alerting })
}

fn throttle_json(throttle: &ActiveThrottle) -> Value {
    json!({
        "download_limit": throttle.download_limit.map(fmt::rate),
        "upload_limit": throttle.upload_limit.map(fmt::rate),
        "traffic": format!("{:?}", throttle.traffic_type).to_lowercase(),
    })
}

fn list_throttles(explorer: &ExplorerState, env: &HostEnv<'_>) -> Value {
    let mut throttles: Vec<(&i32, &ActiveThrottle)> = env.throttles.iter().collect();
    throttles.sort_by_key(|(pid, _)| **pid);
    json!({
        "throttles": throttles
            .into_iter()
            .map(|(pid, throttle)| {
                let mut value = throttle_json(throttle);
                value["pid"] = json!(pid);
                value["name"] = json!(explorer
                    .store
                    .by_pid(*pid)
                    .map_or(throttle.process_name.as_str(), |row| row.name()));
                value
            })
            .collect::<Vec<_>>(),
        "network_monitoring": explorer.network_note.clone().unwrap_or_else(|| "active".into()),
    })
}

fn validate_filter(explorer: &ExplorerState, query: &str) -> Value {
    match Filter::parse(query.trim()) {
        Ok(filter) => {
            let ctx = ctx(explorer);
            let matches = explorer
                .store
                .rows()
                .iter()
                .filter(|row| !row.is_ghost() && filter.matches(row, &ctx).is_some())
                .count();
            json!({
                "valid": true,
                "matches": matches,
                "hint": filter.hint(),
            })
        }
        Err(error) => json!({
            "valid": false,
            "error": error.message,
            "at": query.get(error.span.0..error.span.1),
        }),
    }
}

// ---- the screen --------------------------------------------------------------------

fn screen_label(screen: Screen) -> &'static str {
    match screen {
        Screen::Processes => "processes",
        Screen::Events => "events",
        Screen::Watches => "watches",
        Screen::Assistant => "assistant",
    }
}

fn screen_summary(explorer: &ExplorerState) -> Value {
    let sort = explorer.table.sort();
    let selected = explorer.table.selected().and_then(|key| {
        explorer
            .store
            .get(&key)
            .map(|row| json!({"pid": key.pid, "start_time": key.start_time, "name": row.name()}))
    });
    json!({
        "screen": screen_label(explorer.screen),
        "filter": (!explorer.search.text.is_empty()).then(|| explorer.search.text.clone()),
        "filter_error": explorer.search.error,
        "sort": {"column": sort.column.filter_key(), "descending": sort.descending},
        "selected": selected,
        "marked": explorer.table.marked().len(),
        "visible_rows": explorer.table.rows().len(),
        "tree": explorer.settings.tree,
        "paused": explorer.paused,
        "details_open_for": explorer.detail.key().filter(|_| explorer.detail.is_open()).map(|k| k.pid),
        "assistant_docked": explorer.assistant.docked,
    })
}

/// The screen as context lines for each message.
pub fn context_lines(explorer: &ExplorerState) -> Vec<String> {
    let system = explorer.store.system();
    let mut lines = vec![format!(
        "Screen: {}{}",
        screen_label(explorer.screen),
        if explorer.assistant.docked {
            " (assistant docked beside the table)"
        } else {
            ""
        }
    )];
    if !explorer.search.text.is_empty() {
        lines.push(format!("Table filter: {}", explorer.search.text));
    }
    let sort = explorer.table.sort();
    lines.push(format!(
        "Sorted by {}{}",
        sort.column.filter_key(),
        if sort.descending { " (descending)" } else { "" }
    ));
    if let Some(row) = explorer
        .table
        .selected()
        .and_then(|k| explorer.store.get(&k))
    {
        lines.push(format!(
            "Selected: {} (pid {}, start_time {})",
            row.name(),
            row.key().pid,
            row.key().start_time
        ));
    }
    if system.mem_total > 0 {
        lines.push(format!(
            "Machine: {} cores, CPU {:.0}%, load {:.1}, memory {} of {} used, swap {} used",
            system.cpus.len(),
            system.cpu_total,
            system.load_average[0],
            fmt::bytes(system.mem_used),
            fmt::bytes(system.mem_total),
            fmt::bytes(system.swap_used)
        ));
    }
    if is_root() {
        lines.push("bproc runs as root".into());
    }
    if let Some(note) = &explorer.network_note {
        lines.push(format!("Network: {note}"));
    }
    lines
}

/// The selected process's command line, for this turn only.
pub fn selection_block(explorer: &ExplorerState, settings: &AssistantSettings) -> Option<String> {
    let row = explorer
        .table
        .selected()
        .and_then(|k| explorer.store.get(&k))?;
    let command = shared_command(row, settings)?;
    Some(format!(
        "Selected process {} (pid {}): {command}",
        row.name(),
        row.key().pid
    ))
}

pub fn is_root() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

// ---- navigation --------------------------------------------------------------------

fn navigate(explorer: &mut ExplorerState, navigate: Navigate) -> HostAnswer {
    use crate::ui::explorer::UiRequest;
    match navigate {
        Navigate::SetFilter { query } => {
            if let Some(Err(error)) = (!query.trim().is_empty()).then(|| Filter::parse(&query)) {
                return Err(tool_error(
                    "INVALID_FILTER",
                    format!("{} — the table's filter was not changed", error.message),
                ));
            }
            explorer.search.set_text(&query);
            explorer.screen = Screen::Processes;
            explorer.table.mark_dirty();
            let ctx = ctx(explorer);
            let matches = explorer
                .search
                .filter()
                .map_or(explorer.store.len_live(), |filter| {
                    explorer
                        .store
                        .rows()
                        .iter()
                        .filter(|row| !row.is_ghost() && filter.matches(row, &ctx).is_some())
                        .count()
                });
            Ok(json!({
                "done": if query.trim().is_empty() {
                    "Filter cleared".to_string()
                } else {
                    format!("Table filtered to `{query}`")
                },
                "matches": matches,
            }))
        }
        Navigate::SetSort { column, ascending } => {
            let column = sort_column(Some(&column))?;
            let descending = !ascending && column.default_descending();
            explorer.table.set_sort(SortSpec { column, descending });
            explorer.settings.sort_column = Some(column);
            explorer.settings.sort_descending = descending;
            explorer.request(UiRequest::SaveSettings);
            explorer.screen = Screen::Processes;
            Ok(json!({"done": format!("Sorted by {}", column.filter_key())}))
        }
        Navigate::SelectProcess { pid } | Navigate::OpenDetail { pid } => {
            let open = matches!(navigate, Navigate::OpenDetail { .. });
            let key = live(explorer, pid)?.key();
            let name = explorer.name_of(&key);
            explorer.screen = Screen::Processes;
            if explorer.detail.is_full() && !open {
                explorer.detail.set_full(false);
            }
            // A filter that hides the process would leave the selection
            // invisible: clear it.
            let ctx = ctx(explorer);
            let hidden = explorer.search.filter().is_some_and(|filter| {
                explorer
                    .store
                    .get(&key)
                    .is_some_and(|row| filter.matches(row, &ctx).is_none())
            });
            if hidden {
                explorer.search.clear();
            }
            explorer.table.mark_dirty();
            explorer.table.select(key);
            if open {
                explorer.detail.open(key, false);
                explorer.request(UiRequest::LoadDetail(key));
            }
            Ok(json!({
                "done": format!(
                    "{} {name} (PID {pid}){}",
                    if open { "Opened details for" } else { "Selected" },
                    if hidden { "; cleared the filter that hid it" } else { "" }
                )
            }))
        }
        Navigate::SwitchScreen { screen } => {
            explorer.screen = match screen {
                ScreenArg::Processes => Screen::Processes,
                ScreenArg::Events => Screen::Events,
                ScreenArg::Watches => Screen::Watches,
            };
            Ok(json!({"done": format!("Showing {}", screen_label(explorer.screen))}))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::explorer::table::fixtures::{entry, key, many, state_with};

    fn env(settings: &AssistantSettings) -> HostEnv<'_> {
        static NONE: std::sync::OnceLock<HashMap<i32, ActiveThrottle>> = std::sync::OnceLock::new();
        HostEnv {
            settings,
            throttles: NONE.get_or_init(HashMap::new),
        }
    }

    fn now(reply: Reply) -> HostAnswer {
        match reply {
            Reply::Now(answer) => answer,
            Reply::Deep { .. } => panic!("expected an immediate answer"),
        }
    }

    fn ask(state: &mut ExplorerState, query: HostQuery) -> HostAnswer {
        let settings = AssistantSettings::default();
        now(answer(state, &env(&settings), query))
    }

    #[test]
    fn listings_use_the_filter_language_and_sort() {
        let mut state = state_with(many(5));
        let value = ask(
            &mut state,
            HostQuery::ListProcesses(ListProcesses {
                filter: Some("cpu>2".into()),
                ..ListProcesses::default()
            }),
        )
        .unwrap();
        assert_eq!(value["total_matches"], 3);
        let pids: Vec<i64> = value["processes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["pid"].as_i64().unwrap())
            .collect();
        assert_eq!(pids, [1, 2, 3], "highest cpu first");
        assert_eq!(value["processes"][0]["start_time"], 1001);
    }

    #[test]
    fn bad_filters_explain_themselves() {
        let mut state = state_with(many(2));
        let error = ask(
            &mut state,
            HostQuery::ListProcesses(ListProcesses {
                filter: Some("cpu>>".into()),
                ..ListProcesses::default()
            }),
        )
        .unwrap_err();
        assert_eq!(error.code, "INVALID_FILTER");
        let value = ask(
            &mut state,
            HostQuery::ValidateFilter {
                query: "cpu>>".into(),
            },
        )
        .unwrap();
        assert_eq!(value["valid"], false);
        let value = ask(
            &mut state,
            HostQuery::ValidateFilter {
                query: "proc1".into(),
            },
        )
        .unwrap();
        assert_eq!(value["valid"], true);
        assert_eq!(value["matches"], 1);
    }

    #[test]
    fn groups_sum_apps_made_of_many_processes() {
        let mut entries = vec![
            entry(10, "Helper", "helper --type=renderer", 5.0, 100 << 20),
            entry(11, "Helper", "helper --type=gpu", 7.0, 300 << 20),
            entry(12, "editor", "editor", 20.0, 50 << 20),
        ];
        entries.extend(many(1));
        let mut state = state_with(entries);
        let value = ask(
            &mut state,
            HostQuery::ListProcesses(ListProcesses {
                group_by: Some(GroupBy::Name),
                sort: Some("mem".into()),
                ..ListProcesses::default()
            }),
        )
        .unwrap();
        assert_eq!(value["groups"][0]["group"], "Helper");
        assert_eq!(value["groups"][0]["processes"], 2);
        assert_eq!(value["groups"][0]["cpu_percent"], 12.0);
        assert_eq!(value["groups"][0]["mem"], "400M");
    }

    #[test]
    fn command_lines_follow_the_share_setting() {
        let state = state_with(vec![entry(7, "node", "node app.js --token=abc", 1.0, 1)]);
        let row = state.store.by_pid(7).unwrap();
        let mut settings = AssistantSettings::default();
        assert_eq!(
            shared_command(row, &settings).unwrap(),
            "node app.js --token=[redacted]"
        );
        settings.share_cmdline = ShareCmdline::Always;
        assert!(shared_command(row, &settings).unwrap().contains("abc"));
        settings.share_cmdline = ShareCmdline::Never;
        assert!(shared_command(row, &settings).is_none());
    }

    #[test]
    fn details_refuse_reused_pids_and_defer_deep_sections() {
        let mut state = state_with(many(3));
        let settings = AssistantSettings::default();
        let error = now(answer(
            &mut state,
            &env(&settings),
            HostQuery::ProcessDetail(ProcessDetail {
                pid: 2,
                start_time: Some(1),
                include: Vec::new(),
            }),
        ))
        .unwrap_err();
        assert_eq!(error.code, "PID_REUSED");
        let value = now(answer(
            &mut state,
            &env(&settings),
            HostQuery::ProcessDetail(ProcessDetail {
                pid: 2,
                start_time: None,
                include: Vec::new(),
            }),
        ))
        .unwrap();
        assert_eq!(value["name"], "proc2");
        assert_eq!(value["cmd"], "/usr/bin/proc2 --flag");
        let reply = answer(
            &mut state,
            &env(&settings),
            HostQuery::ProcessDetail(ProcessDetail {
                pid: 2,
                start_time: None,
                include: vec![DetailSection::Files],
            }),
        );
        assert!(matches!(reply, Reply::Deep { key: k, .. } if k == key(2)));
    }

    #[test]
    fn deep_sections_report_what_permissions_hid() {
        let detail = DeepDetail::unavailable(key(2), "permission denied");
        let value = finish_detail(json!({"pid": 2}), &[DetailSection::Files], &detail);
        assert_eq!(value["open_files"]["unavailable"], "permission denied");
    }

    #[test]
    fn navigation_moves_the_table() {
        let mut state = state_with(many(5));
        state.screen = Screen::Assistant;
        let value = ask(
            &mut state,
            HostQuery::Navigate(Navigate::SetFilter {
                query: "proc3".into(),
            }),
        )
        .unwrap();
        assert_eq!(value["matches"], 1);
        assert_eq!(state.search.text, "proc3");
        assert_eq!(state.screen, Screen::Processes);
        // Selecting a process the filter hides clears the filter.
        let value = ask(
            &mut state,
            HostQuery::Navigate(Navigate::OpenDetail { pid: 5 }),
        )
        .unwrap();
        assert!(
            value["done"]
                .as_str()
                .unwrap()
                .contains("cleared the filter")
        );
        assert!(state.search.text.is_empty());
        assert_eq!(state.table.selected(), Some(key(5)));
        assert!(state.detail.is_open());
        assert!(
            ask(
                &mut state,
                HostQuery::Navigate(Navigate::SetFilter {
                    query: "cpu>>".into()
                })
            )
            .is_err()
        );
        assert!(
            state.search.text.is_empty(),
            "a bad filter leaves the table alone"
        );
    }

    #[test]
    fn the_overview_and_context_describe_the_machine() {
        let mut state = state_with(many(3));
        let value = ask(&mut state, HostQuery::SystemOverview).unwrap();
        assert_eq!(value["cores"], 8);
        assert_eq!(value["processes"], 3);
        state.table.select(key(2));
        let lines = context_lines(&state);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("Selected: proc2 (pid 2"))
        );
        let block = selection_block(&state, &AssistantSettings::default()).unwrap();
        assert!(block.contains("/usr/bin/proc2"));
    }

    #[test]
    fn missing_processes_are_not_found() {
        let mut state = state_with(many(1));
        let error = ask(&mut state, HostQuery::ProcessTree { pid: 999 }).unwrap_err();
        assert_eq!(error.code, "NOT_FOUND");
    }
}
