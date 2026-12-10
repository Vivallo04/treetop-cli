//! `treetop diagnose`: turn a few samples into findings an agent can act on.
//!
//! Each finding has a severity, a stable `kind`, the PIDs involved and a
//! suggested next step. The report's `status` is the worst severity found,
//! so scripts can gate on it (`--fail-on warning`).

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::Serialize;

use crate::export::{ExportSort, build_groups};
use crate::system::grouping::{self, GroupBy, GroupKind, ProcessRole};
use crate::system::process::{ProcessInfo, ProcessState};
use crate::system::snapshot::SystemSnapshot;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Ok,
    Info,
    Warning,
    Critical,
}

impl Severity {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "info" => Some(Self::Info),
            "warning" | "warn" => Some(Self::Warning),
            "critical" | "crit" => Some(Self::Critical),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct Finding {
    pub severity: Severity,
    /// Stable identifier: memory_pressure, swap_pressure, runaway_cpu,
    /// zombies, memory_growth, duplicate_dev_servers, heavy_agent, dominant_app.
    pub kind: &'static str,
    pub summary: String,
    pub pids: Vec<u32>,
    /// A concrete next step (often a `treetop kill` dry run).
    pub suggestion: String,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct Report {
    pub schema_version: u32,
    pub treetop_version: &'static str,
    pub status: Severity,
    pub samples: usize,
    pub duration_ms: u64,
    pub memory_used_percent: f64,
    pub findings: Vec<Finding>,
}

const MB: u64 = 1024 * 1024;

fn pct(a: u64, b: u64) -> f64 {
    if b == 0 {
        0.0
    } else {
        (a as f64 / b as f64 * 1000.0).round() / 10.0
    }
}

fn human(bytes: u64) -> String {
    if bytes >= 1024 * MB {
        format!("{:.1} GB", bytes as f64 / (1024 * MB) as f64)
    } else {
        format!("{} MB", bytes / MB)
    }
}

/// Analyse samples taken `duration_ms` apart in total (oldest first).
pub fn analyse(samples: &[SystemSnapshot], duration_ms: u64, self_pid: u32) -> Report {
    let last = samples.last().expect("at least one sample");
    let tree = &last.process_tree;
    let mut findings = Vec::new();

    // Memory pressure.
    let mem_pct = pct(last.memory_used, last.memory_total);
    let biggest: Vec<&ProcessInfo> = {
        let mut v: Vec<&ProcessInfo> = tree.processes.values().collect();
        v.sort_by_key(|p| std::cmp::Reverse(p.memory_bytes));
        v.into_iter().take(3).collect()
    };
    if mem_pct >= 80.0 {
        let names: Vec<String> = biggest
            .iter()
            .map(|p| format!("{} [{}] {}", p.name, p.pid, human(p.memory_bytes)))
            .collect();
        findings.push(Finding {
            severity: if mem_pct >= 90.0 {
                Severity::Critical
            } else {
                Severity::Warning
            },
            kind: "memory_pressure",
            summary: format!(
                "memory {mem_pct}% used ({} of {}); largest: {}",
                human(last.memory_used),
                human(last.memory_total),
                names.join(", ")
            ),
            pids: biggest.iter().map(|p| p.pid).collect(),
            suggestion: "review the largest apps with `treetop --json --group-by app --top 5`"
                .into(),
        });
    }

    // Swap.
    if last.swap_total > 0 {
        let swap_pct = pct(last.swap_used, last.swap_total);
        if swap_pct >= 50.0 {
            findings.push(Finding {
                severity: if swap_pct >= 80.0 {
                    Severity::Critical
                } else {
                    Severity::Warning
                },
                kind: "swap_pressure",
                summary: format!(
                    "swap {swap_pct}% used ({} of {})",
                    human(last.swap_used),
                    human(last.swap_total)
                ),
                pids: vec![],
                suggestion: "free memory before starting new heavy work".into(),
            });
        }
    }

    // Runaway CPU: >= 90% of a core in every sample after the first (the
    // first sample has no CPU delta).
    let cpu_samples: Vec<&SystemSnapshot> = samples.iter().skip(1).collect();
    let cpu_samples = if cpu_samples.is_empty() {
        vec![last]
    } else {
        cpu_samples
    };
    for p in tree.processes.values() {
        if p.pid == self_pid {
            continue;
        }
        let hot = cpu_samples.iter().all(|s| {
            s.process_tree
                .processes
                .get(&p.pid)
                .is_some_and(|q| q.cpu_percent >= 90.0)
        });
        if hot {
            findings.push(Finding {
                severity: Severity::Warning,
                kind: "runaway_cpu",
                summary: format!(
                    "{} [{}] at {:.0}% CPU across {} sample(s)",
                    p.name,
                    p.pid,
                    p.cpu_percent,
                    cpu_samples.len()
                ),
                pids: vec![p.pid],
                suggestion: format!("check it, then `treetop kill {}` (dry run)", p.pid),
            });
        }
    }

    // Zombies, grouped by parent (the parent has to reap them).
    let mut zombies: HashMap<u32, Vec<u32>> = HashMap::new();
    for p in tree.processes.values() {
        if p.status == ProcessState::Zombie {
            zombies.entry(p.ppid).or_default().push(p.pid);
        }
    }
    for (parent, mut pids) in zombies {
        pids.sort_unstable();
        let pname = tree
            .processes
            .get(&parent)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "?".into());
        findings.push(Finding {
            severity: if pids.len() >= 10 {
                Severity::Warning
            } else {
                Severity::Info
            },
            kind: "zombies",
            summary: format!(
                "{} zombie process(es) not reaped by {pname} [{parent}]",
                pids.len()
            ),
            pids,
            suggestion: format!(
                "zombies hold no memory; restart {pname} [{parent}] if the count keeps growing"
            ),
        });
    }

    // Memory growth between first and last sample.
    if samples.len() >= 2 {
        let first = &samples[0].process_tree;
        let mut growth: Vec<(&ProcessInfo, u64, u64)> = tree
            .processes
            .values()
            .filter_map(|p| {
                let before = first.processes.get(&p.pid)?.memory_bytes;
                let grew = p.memory_bytes.saturating_sub(before);
                (grew >= 50 * MB && grew * 5 >= before).then_some((p, before, grew))
            })
            .collect();
        growth.sort_by_key(|g| std::cmp::Reverse(g.2));
        for (p, before, grew) in growth.into_iter().take(5) {
            findings.push(Finding {
                severity: Severity::Warning,
                kind: "memory_growth",
                summary: format!(
                    "{} [{}] grew {} in {:.1}s ({} -> {}); possible leak",
                    p.name,
                    p.pid,
                    human(grew),
                    duration_ms as f64 / 1000.0,
                    human(before),
                    human(p.memory_bytes)
                ),
                pids: vec![p.pid],
                suggestion: format!(
                    "confirm with a longer `treetop diagnose --duration-ms 30000`, then plan `treetop kill {}`",
                    p.pid
                ),
            });
        }
    }

    // Duplicate dev servers and agent weight need classification.
    let classes = grouping::classify(tree);
    let mut dev: HashMap<String, Vec<u32>> = HashMap::new();
    for (pid, c) in &classes {
        if c.role == Some(ProcessRole::DevServer) {
            let cmd = tree
                .processes
                .get(pid)
                .map(|p| p.command.clone())
                .unwrap_or_default();
            dev.entry(cmd).or_default().push(*pid);
        }
    }
    for (_, mut pids) in dev {
        if pids.len() > 1 {
            pids.sort_unstable();
            let name = tree.processes[&pids[0]].name.clone();
            findings.push(Finding {
                severity: Severity::Info,
                kind: "duplicate_dev_servers",
                summary: format!("{} identical dev servers running ({name})", pids.len()),
                suggestion: format!("keep one; `treetop kill {}` (dry run)", pids[1]),
                pids,
            });
        }
    }

    let procs: Vec<&ProcessInfo> = tree.processes.values().collect();
    let groups = build_groups(&procs, &classes, GroupBy::App, ExportSort::Memory, None);
    for g in &groups {
        let share = pct(g.memory_bytes, last.memory_total);
        if g.kind == GroupKind::Agent && (g.memory_bytes >= 2048 * MB || share >= 25.0) {
            let root = g
                .key
                .strip_prefix("agent:")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(g.top_pid);
            findings.push(Finding {
                severity: Severity::Warning,
                kind: "heavy_agent",
                summary: format!(
                    "{} uses {} ({share}% of RAM) across {} processes",
                    g.label,
                    human(g.memory_bytes),
                    g.process_count
                ),
                pids: g.pids.iter().take(10).copied().collect(),
                suggestion: format!(
                    "inspect with the process_tree tool (pid {root}); stop idle MCP servers it spawned"
                ),
            });
        } else if g.kind == GroupKind::App && share >= 30.0 {
            findings.push(Finding {
                severity: Severity::Info,
                kind: "dominant_app",
                summary: format!(
                    "{} uses {} ({share}% of RAM) across {} processes",
                    g.label,
                    human(g.memory_bytes),
                    g.process_count
                ),
                pids: g.pids.iter().take(10).copied().collect(),
                suggestion: "close what you don't need in it".into(),
            });
        }
    }

    findings.sort_by(|a, b| b.severity.cmp(&a.severity).then(a.kind.cmp(b.kind)));
    Report {
        schema_version: SCHEMA_VERSION,
        treetop_version: env!("CARGO_PKG_VERSION"),
        status: findings
            .iter()
            .map(|f| f.severity)
            .max()
            .unwrap_or(Severity::Ok),
        samples: samples.len(),
        duration_ms,
        memory_used_percent: mem_pct,
        findings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::process::build_process_tree_from_flat;

    fn p(pid: u32, ppid: u32, name: &str, mem_mb: u64, cpu: f32) -> ProcessInfo {
        ProcessInfo {
            pid,
            ppid,
            name: name.into(),
            command: name.into(),
            memory_bytes: mem_mb * MB,
            cpu_percent: cpu,
            user_id: None,
            group_id: None,
            status: ProcessState::Running,
            children: vec![],
            group_name: None,
            priority: None,
            io_stats: None,
        }
    }

    fn snap(total_mb: u64, used_mb: u64, procs: Vec<ProcessInfo>) -> SystemSnapshot {
        SystemSnapshot {
            cpu_usage_percent: 0.0,
            memory_total: total_mb * MB,
            memory_used: used_mb * MB,
            swap_total: 0,
            swap_used: 0,
            cpu_per_core: vec![],
            load_average: [0.0; 3],
            process_tree: build_process_tree_from_flat(procs),
        }
    }

    fn kinds(r: &Report) -> Vec<&'static str> {
        r.findings.iter().map(|f| f.kind).collect()
    }

    #[test]
    fn healthy_system_is_ok() {
        let s = snap(
            16000,
            4000,
            vec![p(1, 0, "init", 10, 0.0), p(2, 1, "bash", 5, 0.0)],
        );
        let r = analyse(&[s], 0, 999);
        assert_eq!(r.status, Severity::Ok);
        assert!(r.findings.is_empty());
    }

    #[test]
    fn pressure_cpu_zombies_and_growth_are_found() {
        let mut z = p(30, 20, "defunct", 0, 0.0);
        z.status = ProcessState::Zombie;
        let a = snap(
            1000,
            950,
            vec![
                p(1, 0, "init", 1, 0.0),
                p(10, 1, "spin", 5, 99.0),
                p(20, 1, "leaky", 100, 0.0),
                z.clone(),
            ],
        );
        let b = snap(
            1000,
            950,
            vec![
                p(1, 0, "init", 1, 0.0),
                p(10, 1, "spin", 5, 99.0),
                p(20, 1, "leaky", 300, 0.0),
                z,
            ],
        );
        let r = analyse(&[a, b], 5000, 999);
        assert_eq!(r.status, Severity::Critical);
        let k = kinds(&r);
        for want in ["memory_pressure", "runaway_cpu", "zombies", "memory_growth"] {
            assert!(k.contains(&want), "missing {want}: {k:?}");
        }
        assert_eq!(r.findings[0].kind, "memory_pressure", "critical first");
    }

    #[test]
    fn treetop_itself_is_not_runaway() {
        let s = snap(
            16000,
            1000,
            vec![p(1, 0, "init", 1, 0.0), p(5, 1, "treetop", 5, 100.0)],
        );
        assert!(analyse(&[s], 0, 5).findings.is_empty());
    }

    #[test]
    fn severity_parse_and_order() {
        assert_eq!(Severity::parse("warning"), Some(Severity::Warning));
        assert!(Severity::Critical > Severity::Warning);
        assert_eq!(Severity::parse("nope"), None);
    }
}
