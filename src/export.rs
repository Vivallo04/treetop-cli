//! Machine-readable snapshot export (`treetop --json`).
//!
//! The output is a stable, versioned JSON document meant for scripts and AI
//! agents. Bump [`SCHEMA_VERSION`] on any breaking change to field names,
//! types or semantics; adding new optional fields is not breaking.

use serde::Serialize;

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
}

impl ExportSort {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "memory" | "mem" => Some(Self::Memory),
            "cpu" => Some(Self::Cpu),
            "name" => Some(Self::Name),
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
}

#[derive(Debug, Serialize)]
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
}

#[derive(Debug, Serialize)]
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

#[derive(Debug, Serialize)]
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
}

impl JsonSnapshot {
    pub fn from_snapshot(snapshot: &SystemSnapshot, opts: &ExportOptions) -> Self {
        let tree = &snapshot.process_tree;
        let subtree = tree.all_subtree_sizes();

        let mut matched: Vec<&ProcessInfo> = select(tree, opts.filter.as_deref());
        sort_processes(&mut matched, opts.sort);

        let matched_process_count = matched.len();
        if let Some(n) = opts.top {
            matched.truncate(n);
        }
        let truncated = matched.len() < matched_process_count;

        let processes = matched
            .into_iter()
            .map(|p| JsonProcess {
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
                user_id: p.user_id.as_deref().map(plain_id),
                group_name: p.group_name.clone(),
                priority: p.priority,
                io_read_bytes: p.io_stats.map(|io| io.read_bytes),
                io_write_bytes: p.io_stats.map(|io| io.write_bytes),
                children: p.children.clone(),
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
        }
    }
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
    }
}

/// sysinfo ids are stored via their Debug form (e.g. `Uid(1000)`); export
/// the bare value so consumers get `"1000"`.
fn plain_id(raw: &str) -> String {
    raw.strip_suffix(')')
        .and_then(|r| r.split_once('(').map(|(_, inner)| inner))
        .unwrap_or(raw)
        .to_string()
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
    fn user_id_is_exported_without_debug_wrapper() {
        assert_eq!(plain_id("Uid(1000)"), "1000");
        assert_eq!(plain_id("1000"), "1000");
        assert_eq!(plain_id("S-1-5-18"), "S-1-5-18");
    }

    #[test]
    fn sort_parse_accepts_aliases() {
        assert_eq!(ExportSort::parse("MEM"), Some(ExportSort::Memory));
        assert_eq!(ExportSort::parse("cpu"), Some(ExportSort::Cpu));
        assert_eq!(ExportSort::parse("name"), Some(ExportSort::Name));
        assert_eq!(ExportSort::parse("bogus"), None);
    }
}
