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
    /// zombies, memory_growth, duplicate_dev_servers, heavy_agent, dominant_app,
    /// heavy_container, idle_llm_runtime, agent_cpu_hog.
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
            let mut ports: Vec<u16> = pids
                .iter()
                .flat_map(|pid| tree.processes[pid].extras.listening_ports.iter())
                .map(|lp| lp.port)
                .collect();
            ports.sort_unstable();
            ports.dedup();
            let on = if ports.is_empty() {
                String::new()
            } else {
                let list: Vec<String> = ports.iter().map(|p| format!(":{p}")).collect();
                format!(" on {}", list.join(", "))
            };
            findings.push(Finding {
                severity: Severity::Info,
                kind: "duplicate_dev_servers",
                summary: format!("{} identical dev servers running ({name}){on}", pids.len()),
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

    // Containers: the host can only see them on Linux.
    if tree
        .processes
        .values()
        .any(|p| p.extras.container.is_some())
    {
        let by_ctr = build_groups(
            &procs,
            &classes,
            GroupBy::Container,
            ExportSort::Memory,
            None,
        );
        for g in by_ctr.iter().filter(|g| g.kind == GroupKind::Container) {
            let share = pct(g.memory_bytes, last.memory_total);
            if g.memory_bytes < 2048 * MB && share < 25.0 {
                continue;
            }
            let ctr = tree
                .processes
                .get(&g.top_pid)
                .and_then(|p| p.extras.container.as_ref());
            let suggestion = match ctr {
                Some(c) if c.runtime == "docker" || c.runtime == "podman" => format!(
                    "stop it with `{} stop {}` rather than killing its processes",
                    c.runtime,
                    c.name
                        .clone()
                        .unwrap_or_else(|| c.id.chars().take(12).collect())
                ),
                Some(c) if c.runtime == "kubernetes" => {
                    "scale the pod down with kubectl rather than killing its processes".into()
                }
                _ => "stop the container with its runtime rather than killing its processes".into(),
            };
            findings.push(Finding {
                severity: Severity::Info,
                kind: "heavy_container",
                summary: format!(
                    "container {} uses {} ({share}% of RAM) across {} processes",
                    g.label,
                    human(g.memory_bytes),
                    g.process_count
                ),
                pids: g.pids.iter().take(10).copied().collect(),
                suggestion,
            });
        }
    }

    // Coding agents keeping 1.5 or more cores busy (builds, test loops,
    // watchers they forgot). Renicing keeps the machine responsive without
    // losing the agent's work.
    let mut trees: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, c) in &classes {
        if let Some(root) = c.agent_root
            && *pid != self_pid
        {
            trees.entry(root).or_default().push(*pid);
        }
    }
    let mut roots: Vec<&u32> = trees.keys().collect();
    roots.sort();
    for root in roots {
        let members = &trees[root];
        let tree_cpu = |s: &SystemSnapshot| -> f32 {
            members
                .iter()
                .filter_map(|m| s.process_tree.processes.get(m))
                .map(|q| q.cpu_percent)
                .sum()
        };
        if !cpu_samples.iter().all(|s| tree_cpu(s) >= 150.0) {
            continue;
        }
        let avg = |pid: u32| -> f32 {
            cpu_samples
                .iter()
                .filter_map(|s| s.process_tree.processes.get(&pid))
                .map(|q| q.cpu_percent)
                .sum::<f32>()
                / cpu_samples.len() as f32
        };
        let Some(busiest) = members
            .iter()
            .copied()
            .max_by(|a, b| avg(*a).total_cmp(&avg(*b)).then(b.cmp(a)))
        else {
            continue;
        };
        let label = classes
            .get(root)
            .and_then(|c| c.agent_id)
            .map(grouping::agent_label)
            .unwrap_or("agent");
        let name = tree
            .processes
            .get(&busiest)
            .map(|p| p.name.as_str())
            .unwrap_or("?");
        let cores = tree_cpu(last) / 100.0;
        let mut pids = vec![busiest];
        pids.extend(members.iter().copied().filter(|m| *m != busiest).take(9));
        findings.push(Finding {
            severity: Severity::Warning,
            kind: "agent_cpu_hog",
            summary: format!(
                "{label} [{root}] keeps {cores:.1} cores busy across {} sample(s); busiest: {name} [{busiest}] at {:.0}%",
                cpu_samples.len(),
                avg(busiest)
            ),
            pids,
            suggestion: match crate::system::kill::current_niceness(busiest) {
                Some(n) if n >= 19 => format!(
                    "{name} is already at the lowest priority; if it should not be running, plan `treetop kill {busiest}` (dry run)"
                ),
                // Never suggest a value that would raise its priority.
                Some(n) => format!(
                    "lower its priority with `treetop renice {busiest} --nice {}` (dry run) before stopping anything",
                    (n + 5).clamp(10, 19)
                ),
                None => format!(
                    "lower its priority with `treetop renice {busiest} --nice 10` (dry run) before stopping anything"
                ),
            },
        });
    }

    // Local LLM runtimes holding a model while doing nothing.
    for (pid, c) in &classes {
        if c.role != Some(ProcessRole::LlmRuntime) {
            continue;
        }
        let Some(p) = tree.processes.get(pid) else {
            continue;
        };
        let held = p.memory_bytes + p.extras.gpu_memory_bytes.unwrap_or(0);
        let idle = cpu_samples.iter().all(|s| {
            s.process_tree
                .processes
                .get(pid)
                .is_some_and(|q| q.cpu_percent < 2.0)
        });
        if held < 2048 * MB || !idle {
            continue;
        }
        let vram = match p.extras.gpu_memory_bytes {
            Some(v) if v > 0 => format!(" + {} VRAM", human(v)),
            _ => String::new(),
        };
        let unload = if p.name.to_lowercase().contains("ollama") {
            "unload the model with `ollama stop <model>`".to_string()
        } else {
            "unload the model in its UI".to_string()
        };
        findings.push(Finding {
            severity: Severity::Info,
            kind: "idle_llm_runtime",
            summary: format!(
                "{} [{pid}] holds {}{vram} while idle (<2% CPU across {} sample(s))",
                p.name,
                human(p.memory_bytes),
                cpu_samples.len()
            ),
            pids: vec![*pid],
            suggestion: format!("{unload}, or plan `treetop kill {pid}` (dry run)"),
        });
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
            extras: Default::default(),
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
    fn agent_cpu_hog_points_at_the_busiest_descendant() {
        let agent = || {
            let mut a = p(10, 1, "claude", 300, 5.0);
            a.command = "claude".into();
            a
        };
        let hog = |cpu: f32| {
            vec![
                p(1, 0, "init", 1, 0.0),
                agent(),
                p(11, 10, "cargo", 90, 20.0),
                p(12, 10, "rustc", 400, cpu),
            ]
        };
        let r = analyse(
            &[snap(64000, 8000, hog(390.0)), snap(64000, 8000, hog(390.0))],
            2000,
            999,
        );
        let f = r
            .findings
            .iter()
            .find(|f| f.kind == "agent_cpu_hog")
            .expect("agent_cpu_hog");
        assert_eq!(f.pids[0], 12);
        assert!(
            f.suggestion.contains("treetop renice 12"),
            "{}",
            f.suggestion
        );
        // One busy sample is not enough.
        let r = analyse(
            &[snap(64000, 8000, hog(390.0)), snap(64000, 8000, hog(10.0))],
            2000,
            999,
        );
        assert!(!kinds(&r).contains(&"agent_cpu_hog"));
    }

    #[test]
    fn idle_llm_runtime_and_heavy_container_are_found() {
        let mut ollama = p(30, 1, "ollama", 4000, 0.5);
        ollama.command = "ollama serve".into();
        let mut busy = p(31, 1, "llama-server", 4000, 60.0);
        busy.command = "llama-server -m model.gguf".into();
        let mut db = p(40, 1, "postgres", 3000, 1.0);
        db.extras.container = Some(crate::system::containers::ContainerInfo {
            runtime: "docker",
            id: "abcdef0123456789".into(),
            name: Some("db".into()),
        });
        let procs = || {
            vec![
                p(1, 0, "init", 1, 0.0),
                ollama.clone(),
                busy.clone(),
                db.clone(),
            ]
        };
        let r = analyse(
            &[snap(64000, 20000, procs()), snap(64000, 20000, procs())],
            2000,
            999,
        );
        let idle: Vec<&Finding> = r
            .findings
            .iter()
            .filter(|f| f.kind == "idle_llm_runtime")
            .collect();
        assert_eq!(idle.len(), 1, "{:?}", kinds(&r));
        assert_eq!(idle[0].pids, vec![30]);
        assert!(idle[0].suggestion.contains("ollama stop"));
        let ctr = r
            .findings
            .iter()
            .find(|f| f.kind == "heavy_container")
            .expect("heavy_container");
        assert!(
            ctr.suggestion.contains("docker stop db"),
            "{}",
            ctr.suggestion
        );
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
