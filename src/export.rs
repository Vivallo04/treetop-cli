//! Machine-readable snapshot export (`treetop --json`).
//!
//! The output is a stable, versioned JSON document meant for scripts and AI
//! agents. Bump [`SCHEMA_VERSION`] on any breaking change to field names,
//! types or semantics; adding new optional fields is not breaking.

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::Serialize;

use crate::system::grouping::{self, GroupBy, GroupKind, ProcessClass, ProcessRole};
use crate::system::process::{ProcessInfo, ProcessTree};
use crate::system::snapshot::SystemSnapshot;

/// Version of the JSON document layout (independent of the crate version).
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExportSort {
    #[default]
    Memory,
    Cpu,
    Name,
    /// Disk read + write rate.
    Io,
    /// Dedicated GPU memory.
    Gpu,
}

impl ExportSort {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "memory" | "mem" => Some(Self::Memory),
            "cpu" => Some(Self::Cpu),
            "name" => Some(Self::Name),
            "io" => Some(Self::Io),
            "gpu" => Some(Self::Gpu),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ExportOptions {
    /// Keep only the first N processes after filtering and sorting.
    pub top: Option<usize>,
    /// Case-insensitive substring match on process name or command line.
    pub filter: Option<String>,
    pub sort: ExportSort,
    /// Omit command lines (they can contain tokens or other secrets).
    pub omit_command: bool,
    /// Also emit rolled-up groups (apps/agents, or users).
    pub group_by: Option<GroupBy>,
}

/// One snapshot of the system as seen by treetop.
#[derive(Debug, Serialize, JsonSchema)]
#[schemars(title = "treetop snapshot")]
pub struct JsonSnapshot {
    pub schema_version: u32,
    pub treetop_version: &'static str,
    pub timestamp_unix_ms: u128,
    pub system: JsonSystem,
    /// Processes matching the filter, before `top` was applied.
    pub matched_process_count: usize,
    /// True when `top` dropped some matching processes.
    pub truncated: bool,
    pub processes: Vec<JsonProcess>,
    /// Grouping requested with `--group-by`, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_by: Option<GroupBy>,
    /// Rolled-up groups (present only with `--group-by`). `top` applies to
    /// this list separately from `processes`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub groups: Option<Vec<JsonGroup>>,
}

/// A rollup of related processes: an app with its helpers, a coding agent
/// with everything it spawned, or all processes of one user.
#[derive(Debug, Serialize, JsonSchema)]
pub struct JsonGroup {
    /// Stable key, e.g. `app:firefox`, `agent:4242`, `user:1000`.
    pub key: String,
    pub kind: GroupKind,
    pub label: String,
    pub process_count: usize,
    pub memory_bytes: u64,
    pub cpu_percent: f32,
    /// Sum of members' dedicated GPU memory (0 when unreported).
    pub gpu_memory_bytes: u64,
    /// Sum of members' disk read + write rates.
    pub io_rate_bytes_per_sec: u64,
    /// Sum of members' lifetime CPU time (exited members are not counted).
    pub cpu_time_ms: u64,
    /// Sum of members' peak resident memory: an upper bound for the group's
    /// peak, since members need not peak at the same time.
    pub peak_memory_bytes: u64,
    /// Largest member by memory.
    pub top_pid: u32,
    /// Member PIDs, largest memory first.
    pub pids: Vec<u32>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct JsonSystem {
    pub memory_total_bytes: u64,
    pub memory_used_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_used_bytes: u64,
    pub cpu_usage_percent: f32,
    pub cpu_per_core_percent: Vec<f32>,
    /// 1, 5 and 15 minute load averages (zeros where the OS has none).
    pub load_average: [f64; 3],
    pub process_count: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct JsonProcess {
    pub pid: u32,
    /// 0 when the process has no parent.
    pub ppid: u32,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Resident memory of this process alone.
    pub memory_bytes: u64,
    /// This process plus all descendants (what the treemap sizes by).
    pub subtree_memory_bytes: u64,
    pub cpu_percent: f32,
    pub state: &'static str,
    pub user_id: Option<String>,
    /// cgroup (Linux) or app bundle (macOS) when known.
    pub group_name: Option<String>,
    pub priority: Option<i32>,
    pub io_read_bytes: Option<u64>,
    pub io_write_bytes: Option<u64>,
    pub children: Vec<u32>,
    /// App this process belongs to (helpers resolve to their owning app).
    pub app: String,
    /// What the process is doing, when recognised.
    pub role: Option<ProcessRole>,
    /// PID of the coding agent this process belongs to (itself if it is one).
    pub agent_root_pid: Option<u32>,
    /// Group key under `--group-by`, if grouping was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Sockets this process listens on (TCP LISTEN, bound UDP).
    pub listening_ports: Vec<crate::system::ports::ListenPort>,
    /// Container this process runs in (Linux), else null.
    pub container: Option<crate::system::containers::ContainerInfo>,
    /// Dedicated GPU memory; null where the platform does not report it.
    pub gpu_memory_bytes: Option<u64>,
    /// Disk read + write bytes per second since the previous sample; null
    /// on the first sample or where per-process I/O is unavailable.
    pub io_rate_bytes_per_sec: Option<u64>,
    /// CPU time used over the process's lifetime, in milliseconds.
    pub cpu_time_ms: Option<u64>,
    /// Highest resident memory the process reached; null where unreadable.
    pub peak_memory_bytes: Option<u64>,
}

impl JsonSnapshot {
    pub fn from_snapshot(snapshot: &SystemSnapshot, opts: &ExportOptions) -> Self {
        let tree = &snapshot.process_tree;
        let subtree = tree.all_subtree_sizes();
        let classes = grouping::classify(tree);

        let mut matched: Vec<&ProcessInfo> = select(tree, opts.filter.as_deref());
        sort_processes(&mut matched, opts.sort);

        let matched_process_count = matched.len();
        let groups = opts
            .group_by
            .map(|by| build_groups(&matched, &classes, by, opts.sort, opts.top));
        if let Some(n) = opts.top {
            matched.truncate(n);
        }
        let truncated = matched.len() < matched_process_count;

        let processes = matched
            .into_iter()
            .map(|p| {
                let class = classes.get(&p.pid).cloned().unwrap_or_default();
                let group = opts
                    .group_by
                    .map(|by| grouping::group_of(p, &class, &classes, by).0);
                JsonProcess {
                    pid: p.pid,
                    ppid: p.ppid,
                    name: p.name.clone(),
                    command: if opts.omit_command {
                        None
                    } else {
                        Some(p.command.clone())
                    },
                    memory_bytes: p.memory_bytes,
                    subtree_memory_bytes: subtree.get(&p.pid).copied().unwrap_or(p.memory_bytes),
                    cpu_percent: round2(p.cpu_percent),
                    state: p.status.label(),
                    user_id: p.user_id.clone(),
                    group_name: p.group_name.clone(),
                    priority: p.priority,
                    io_read_bytes: p.io_stats.map(|io| io.read_bytes),
                    io_write_bytes: p.io_stats.map(|io| io.write_bytes),
                    children: p.children.clone(),
                    app: class.app,
                    role: class.role,
                    agent_root_pid: class.agent_root,
                    group,
                    listening_ports: p.extras.listening_ports.clone(),
                    container: p.extras.container.clone(),
                    gpu_memory_bytes: p.extras.gpu_memory_bytes,
                    io_rate_bytes_per_sec: p.extras.io_rate_bytes,
                    cpu_time_ms: p.extras.cpu_time_ms,
                    peak_memory_bytes: p.extras.peak_memory_bytes,
                }
            })
            .collect();

        Self {
            schema_version: SCHEMA_VERSION,
            treetop_version: env!("CARGO_PKG_VERSION"),
            timestamp_unix_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0),
            system: JsonSystem {
                memory_total_bytes: snapshot.memory_total,
                memory_used_bytes: snapshot.memory_used,
                swap_total_bytes: snapshot.swap_total,
                swap_used_bytes: snapshot.swap_used,
                cpu_usage_percent: round2(snapshot.cpu_usage_percent),
                cpu_per_core_percent: snapshot.cpu_per_core.iter().map(|c| round2(*c)).collect(),
                load_average: snapshot.load_average,
                process_count: tree.processes.len(),
            },
            matched_process_count,
            truncated,
            processes,
            group_by: opts.group_by,
            groups,
        }
    }
}

pub fn build_groups(
    procs: &[&ProcessInfo],
    classes: &HashMap<u32, ProcessClass>,
    by: GroupBy,
    sort: ExportSort,
    top: Option<usize>,
) -> Vec<JsonGroup> {
    let mut map: HashMap<String, JsonGroup> = HashMap::new();
    let mut members: HashMap<String, Vec<(u64, u32)>> = HashMap::new();
    for p in procs {
        let class = classes.get(&p.pid).cloned().unwrap_or_default();
        let (key, kind, label) = grouping::group_of(p, &class, classes, by);
        let g = map.entry(key.clone()).or_insert_with(|| JsonGroup {
            key: key.clone(),
            kind,
            label,
            process_count: 0,
            memory_bytes: 0,
            cpu_percent: 0.0,
            gpu_memory_bytes: 0,
            io_rate_bytes_per_sec: 0,
            cpu_time_ms: 0,
            peak_memory_bytes: 0,
            top_pid: p.pid,
            pids: Vec::new(),
        });
        g.process_count += 1;
        g.memory_bytes += p.memory_bytes;
        g.cpu_percent += p.cpu_percent;
        g.gpu_memory_bytes += p.extras.gpu_memory_bytes.unwrap_or(0);
        g.io_rate_bytes_per_sec += p.extras.io_rate_bytes.unwrap_or(0);
        g.cpu_time_ms += p.extras.cpu_time_ms.unwrap_or(0);
        g.peak_memory_bytes += p.extras.peak_memory_bytes.unwrap_or(p.memory_bytes);
        members
            .entry(key)
            .or_default()
            .push((p.memory_bytes, p.pid));
    }
    let mut groups: Vec<JsonGroup> = map
        .into_values()
        .map(|mut g| {
            let mut m = members.remove(&g.key).unwrap_or_default();
            m.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            g.pids = m.iter().map(|(_, pid)| *pid).collect();
            g.top_pid = g.pids.first().copied().unwrap_or(g.top_pid);
            g.cpu_percent = round2(g.cpu_percent);
            g
        })
        .collect();
    match sort {
        ExportSort::Memory => groups.sort_by(|a, b| {
            b.memory_bytes
                .cmp(&a.memory_bytes)
                .then_with(|| a.key.cmp(&b.key))
        }),
        ExportSort::Cpu => groups.sort_by(|a, b| {
            b.cpu_percent
                .total_cmp(&a.cpu_percent)
                .then_with(|| a.key.cmp(&b.key))
        }),
        ExportSort::Name => groups.sort_by(|a, b| {
            a.label
                .to_lowercase()
                .cmp(&b.label.to_lowercase())
                .then_with(|| a.key.cmp(&b.key))
        }),
        ExportSort::Io => groups.sort_by(|a, b| {
            b.io_rate_bytes_per_sec
                .cmp(&a.io_rate_bytes_per_sec)
                .then_with(|| a.key.cmp(&b.key))
        }),
        ExportSort::Gpu => groups.sort_by(|a, b| {
            b.gpu_memory_bytes
                .cmp(&a.gpu_memory_bytes)
                .then_with(|| a.key.cmp(&b.key))
        }),
    }
    if let Some(n) = top {
        groups.truncate(n);
    }
    groups
}

/// Resource use of one coding agent and everything it spawned, for
/// `treetop agents` and the `agent_usage` MCP tool.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct JsonAgentUsage {
    /// Human name, e.g. "Claude Code".
    pub agent: String,
    /// Stable id, e.g. "claude-code".
    pub agent_id: String,
    pub root_pid: u32,
    /// Seconds since the agent process started.
    pub uptime_secs: Option<u64>,
    /// The agent plus every descendant still running.
    pub process_count: usize,
    pub memory_bytes: u64,
    /// Sum of members' peak resident memory (an upper bound for the tree).
    pub peak_memory_bytes: u64,
    /// Lifetime CPU time of the processes still running.
    pub cpu_time_ms: u64,
    pub cpu_percent: f32,
    /// Ports the tree listens on.
    pub listening_ports: Vec<u16>,
    /// Descendant using the most CPU right now (excluding the agent itself
    /// when a child is busier).
    pub busiest_pid: u32,
    pub busiest_name: String,
    /// Breakdown by role; processes with no recognised role are "other".
    pub roles: Vec<JsonRoleUsage>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct JsonRoleUsage {
    /// agent, mcp_server, language_server, dev_server, llm_runtime or other.
    pub role: String,
    pub process_count: usize,
    pub memory_bytes: u64,
    pub cpu_time_ms: u64,
    pub cpu_percent: f32,
}

fn role_name(role: Option<ProcessRole>) -> String {
    role.and_then(|r| serde_json::to_value(r).ok())
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "other".into())
}

/// One row per coding-agent tree, most memory first.
pub fn agent_usage(snapshot: &SystemSnapshot) -> Vec<JsonAgentUsage> {
    let tree = &snapshot.process_tree;
    let classes = grouping::classify(tree);
    let mut rows: HashMap<u32, JsonAgentUsage> = HashMap::new();
    let mut busiest: HashMap<u32, (f32, u32)> = HashMap::new();
    let mut pids: Vec<&u32> = tree.processes.keys().collect();
    pids.sort();
    for pid in pids {
        let p = &tree.processes[pid];
        let Some(class) = classes.get(pid) else {
            continue;
        };
        let Some(root) = class.agent_root else {
            continue;
        };
        let Some(root_proc) = tree.processes.get(&root) else {
            continue;
        };
        let id = classes
            .get(&root)
            .and_then(|c| c.agent_id)
            .unwrap_or("agent");
        let row = rows.entry(root).or_insert_with(|| JsonAgentUsage {
            agent: grouping::agent_label(id).to_string(),
            agent_id: id.to_string(),
            root_pid: root,
            uptime_secs: root_proc.extras.run_time_secs,
            process_count: 0,
            memory_bytes: 0,
            peak_memory_bytes: 0,
            cpu_time_ms: 0,
            cpu_percent: 0.0,
            listening_ports: Vec::new(),
            busiest_pid: root,
            busiest_name: root_proc.name.clone(),
            roles: Vec::new(),
        });
        row.process_count += 1;
        row.memory_bytes += p.memory_bytes;
        row.peak_memory_bytes += p.extras.peak_memory_bytes.unwrap_or(p.memory_bytes);
        row.cpu_time_ms += p.extras.cpu_time_ms.unwrap_or(0);
        row.cpu_percent += p.cpu_percent;
        row.listening_ports
            .extend(p.extras.listening_ports.iter().map(|l| l.port));
        let role = role_name(class.role);
        match row.roles.iter_mut().find(|r| r.role == role) {
            Some(r) => {
                r.process_count += 1;
                r.memory_bytes += p.memory_bytes;
                r.cpu_time_ms += p.extras.cpu_time_ms.unwrap_or(0);
                r.cpu_percent += p.cpu_percent;
            }
            None => row.roles.push(JsonRoleUsage {
                role,
                process_count: 1,
                memory_bytes: p.memory_bytes,
                cpu_time_ms: p.extras.cpu_time_ms.unwrap_or(0),
                cpu_percent: p.cpu_percent,
            }),
        }
        if *pid != root {
            let b = busiest.entry(root).or_insert((-1.0, root));
            if p.cpu_percent > b.0 {
                *b = (p.cpu_percent, *pid);
            }
        }
    }
    let mut out: Vec<JsonAgentUsage> = rows
        .into_values()
        .map(|mut r| {
            let root_cpu = tree.processes[&r.root_pid].cpu_percent;
            if let Some((cpu, pid)) = busiest.get(&r.root_pid)
                && *cpu > root_cpu
            {
                r.busiest_pid = *pid;
                r.busiest_name = tree.processes[pid].name.clone();
            }
            r.cpu_percent = round2(r.cpu_percent);
            r.listening_ports.sort_unstable();
            r.listening_ports.dedup();
            for role in &mut r.roles {
                role.cpu_percent = round2(role.cpu_percent);
            }
            r.roles.sort_by(|a, b| {
                b.memory_bytes
                    .cmp(&a.memory_bytes)
                    .then(a.role.cmp(&b.role))
            });
            r
        })
        .collect();
    out.sort_by(|a, b| {
        b.memory_bytes
            .cmp(&a.memory_bytes)
            .then(a.root_pid.cmp(&b.root_pid))
    });
    out
}

/// One listening socket with its owner, for `treetop ports` and the
/// `find_port` MCP tool.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct JsonPortRow {
    pub port: u16,
    pub protocol: crate::system::ports::Protocol,
    pub address: String,
    pub pid: u32,
    pub name: String,
    pub app: String,
    pub role: Option<ProcessRole>,
    pub agent_root_pid: Option<u32>,
    pub container: Option<crate::system::containers::ContainerInfo>,
    pub memory_bytes: u64,
}

/// Every listening socket (optionally only `port`), sorted by port.
pub fn port_rows(snapshot: &SystemSnapshot, port: Option<u16>) -> Vec<JsonPortRow> {
    let tree = &snapshot.process_tree;
    let classes = grouping::classify(tree);
    let mut rows: Vec<JsonPortRow> = tree
        .processes
        .values()
        .flat_map(|p| {
            let class = classes.get(&p.pid).cloned().unwrap_or_default();
            p.extras
                .listening_ports
                .iter()
                .filter(|lp| port.is_none_or(|want| lp.port == want))
                .map(move |lp| JsonPortRow {
                    port: lp.port,
                    protocol: lp.protocol,
                    address: lp.address.clone(),
                    pid: p.pid,
                    name: p.name.clone(),
                    app: class.app.clone(),
                    role: class.role,
                    agent_root_pid: class.agent_root,
                    container: p.extras.container.clone(),
                    memory_bytes: p.memory_bytes,
                })
                .collect::<Vec<_>>()
        })
        .collect();
    rows.sort_by(|a, b| {
        (a.port, a.protocol, &a.address, a.pid).cmp(&(b.port, b.protocol, &b.address, b.pid))
    });
    rows
}

/// JSON Schema (draft 2020-12) for the `--json` document.
pub fn json_schema() -> serde_json::Value {
    let mut schema =
        serde_json::to_value(schemars::schema_for!(JsonSnapshot)).expect("schema serializes");
    if let Some(obj) = schema.as_object_mut() {
        obj.insert(
            "$id".into(),
            serde_json::Value::String(format!(
                "https://github.com/Vivallo04/treetop-cli/schema/v{SCHEMA_VERSION}/snapshot.json"
            )),
        );
    }
    schema
}

fn select<'a>(tree: &'a ProcessTree, filter: Option<&str>) -> Vec<&'a ProcessInfo> {
    let needle = filter.map(str::to_lowercase).filter(|s| !s.is_empty());
    tree.processes
        .values()
        .filter(|p| match &needle {
            None => true,
            Some(n) => p.name.to_lowercase().contains(n) || p.command.to_lowercase().contains(n),
        })
        .collect()
}

fn sort_processes(procs: &mut [&ProcessInfo], sort: ExportSort) {
    match sort {
        ExportSort::Memory => procs.sort_by(|a, b| {
            b.memory_bytes
                .cmp(&a.memory_bytes)
                .then_with(|| a.pid.cmp(&b.pid))
        }),
        ExportSort::Cpu => procs.sort_by(|a, b| {
            b.cpu_percent
                .total_cmp(&a.cpu_percent)
                .then_with(|| a.pid.cmp(&b.pid))
        }),
        ExportSort::Name => procs.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.pid.cmp(&b.pid))
        }),
        ExportSort::Io => procs.sort_by(|a, b| {
            // Option order puts unknown (None) after every known value.
            b.extras
                .io_rate_bytes
                .cmp(&a.extras.io_rate_bytes)
                .then_with(|| a.pid.cmp(&b.pid))
        }),
        ExportSort::Gpu => procs.sort_by(|a, b| {
            // Option order puts unknown (None) after every known value.
            b.extras
                .gpu_memory_bytes
                .cmp(&a.extras.gpu_memory_bytes)
                .then_with(|| a.pid.cmp(&b.pid))
        }),
    }
}

fn round2(v: f32) -> f32 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::platform::IoStats;
    use crate::system::process::{ProcessState, build_process_tree_from_flat};

    fn proc(pid: u32, ppid: u32, name: &str, mem: u64, cpu: f32) -> ProcessInfo {
        ProcessInfo {
            pid,
            ppid,
            name: name.into(),
            command: format!("/usr/bin/{name} --token=secret"),
            memory_bytes: mem,
            cpu_percent: cpu,
            user_id: Some("1000".into()),
            group_id: None,
            status: ProcessState::Running,
            children: vec![],
            group_name: None,
            priority: Some(0),
            io_stats: Some(IoStats {
                read_bytes: 1,
                write_bytes: 2,
            }),
            extras: Default::default(),
        }
    }

    fn snapshot() -> SystemSnapshot {
        SystemSnapshot {
            cpu_usage_percent: 12.345,
            memory_total: 1000,
            memory_used: 400,
            swap_total: 0,
            swap_used: 0,
            cpu_per_core: vec![10.0, 14.69],
            load_average: [0.5, 0.4, 0.3],
            process_tree: build_process_tree_from_flat(vec![
                proc(1, 0, "init", 10, 0.0),
                proc(2, 1, "Browser", 300, 5.0),
                proc(3, 2, "renderer", 200, 40.0),
                proc(4, 1, "agent", 50, 1.0),
            ]),
        }
    }

    #[test]
    fn default_export_sorts_by_memory_and_includes_tree_data() {
        let out = JsonSnapshot::from_snapshot(&snapshot(), &ExportOptions::default());
        let pids: Vec<u32> = out.processes.iter().map(|p| p.pid).collect();
        assert_eq!(pids, vec![2, 3, 4, 1]);
        assert_eq!(out.schema_version, SCHEMA_VERSION);
        assert_eq!(out.matched_process_count, 4);
        assert!(!out.truncated);
        let browser = &out.processes[0];
        assert_eq!(browser.subtree_memory_bytes, 500);
        assert_eq!(browser.children, vec![3]);
        assert_eq!(out.system.process_count, 4);
        assert_eq!(out.system.cpu_usage_percent, 12.35);
    }

    #[test]
    fn top_filter_and_sort_compose() {
        let opts = ExportOptions {
            top: Some(1),
            filter: Some("R".into()),
            sort: ExportSort::Cpu,
            omit_command: false,
            group_by: None,
        };
        let out = JsonSnapshot::from_snapshot(&snapshot(), &opts);
        // "r" appears in every command line ("/usr/bin/..."), so all 4 match;
        // top=1 by CPU then keeps only the busiest.
        assert_eq!(out.matched_process_count, 4);
        assert!(out.truncated);
        assert_eq!(out.processes.len(), 1);
        assert_eq!(out.processes[0].name, "renderer");
    }

    #[test]
    fn filter_matches_name_case_insensitively() {
        let opts = ExportOptions {
            filter: Some("BROWSER".into()),
            ..Default::default()
        };
        let out = JsonSnapshot::from_snapshot(&snapshot(), &opts);
        assert_eq!(out.processes.len(), 1);
        assert_eq!(out.processes[0].pid, 2);
    }

    #[test]
    fn omit_command_drops_field_from_json() {
        let opts = ExportOptions {
            omit_command: true,
            ..Default::default()
        };
        let out = JsonSnapshot::from_snapshot(&snapshot(), &opts);
        let json = serde_json::to_string(&out).unwrap();
        assert!(!json.contains("\"command\""));
        assert!(!json.contains("secret"));
    }

    #[test]
    fn json_has_stable_top_level_keys() {
        let out = JsonSnapshot::from_snapshot(&snapshot(), &ExportOptions::default());
        let v: serde_json::Value = serde_json::to_value(&out).unwrap();
        for key in [
            "schema_version",
            "treetop_version",
            "timestamp_unix_ms",
            "system",
            "matched_process_count",
            "truncated",
            "processes",
        ] {
            assert!(v.get(key).is_some(), "missing key {key}");
        }
        let p = &v["processes"][0];
        for key in [
            "pid",
            "ppid",
            "name",
            "command",
            "memory_bytes",
            "subtree_memory_bytes",
            "cpu_percent",
            "state",
            "children",
        ] {
            assert!(p.get(key).is_some(), "missing process key {key}");
        }
    }

    #[test]
    fn sort_parse_accepts_aliases() {
        assert_eq!(ExportSort::parse("MEM"), Some(ExportSort::Memory));
        assert_eq!(ExportSort::parse("cpu"), Some(ExportSort::Cpu));
        assert_eq!(ExportSort::parse("name"), Some(ExportSort::Name));
        assert_eq!(ExportSort::parse("bogus"), None);
    }
}
