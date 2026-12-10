use std::collections::HashMap;
use std::fmt;

use crate::system::platform::IoStats;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessState {
    Running,
    Sleeping,
    Stopped,
    Zombie,
    Idle,
    Unknown,
}

impl ProcessState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Sleeping => "Sleeping",
            Self::Stopped => "Stopped",
            Self::Zombie => "Zombie",
            Self::Idle => "Idle",
            Self::Unknown => "Unknown",
        }
    }
}

impl fmt::Display for ProcessState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// sysinfo ids only expose a Debug form (`Uid(1000)`, `Gid(20)`); keep the
/// bare value (`1000`). Values without the wrapper (Windows SIDs) are kept.
pub fn plain_id(raw: &str) -> String {
    raw.strip_suffix(')')
        .and_then(|r| r.split_once('(').map(|(_, inner)| inner))
        .unwrap_or(raw)
        .to_string()
}

#[derive(Clone, Debug)]
pub struct ProcessInfo {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub command: String,
    pub memory_bytes: u64,
    pub cpu_percent: f32,
    pub user_id: Option<String>,
    pub group_id: Option<String>,
    pub status: ProcessState,
    pub children: Vec<u32>,
    pub group_name: Option<String>,
    pub priority: Option<i32>,
    pub io_stats: Option<IoStats>,
    /// v0.5 extras: ports, container, GPU memory, I/O rate.
    pub extras: ProcessExtras,
}

/// Data that comes from system-wide scans rather than per-process reads.
#[derive(Clone, Debug, Default)]
pub struct ProcessExtras {
    pub listening_ports: Vec<crate::system::ports::ListenPort>,
    pub container: Option<crate::system::containers::ContainerInfo>,
    /// Dedicated GPU memory, where the platform reports it.
    pub gpu_memory_bytes: Option<u64>,
    /// Disk read + write bytes per second since the previous refresh.
    pub io_rate_bytes: Option<u64>,
    /// CPU time used over the process's lifetime, in milliseconds.
    pub cpu_time_ms: Option<u64>,
    /// Highest resident memory the process has reached.
    pub peak_memory_bytes: Option<u64>,
    /// Seconds since the process started.
    pub run_time_secs: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct ProcessTree {
    pub processes: HashMap<u32, ProcessInfo>,
}

pub fn build_process_tree_from_flat(processes: Vec<ProcessInfo>) -> ProcessTree {
    let mut by_pid = HashMap::with_capacity(processes.len());
    for mut process in processes {
        // Build parent-child links from pid/ppid only.
        process.children.clear();
        by_pid.insert(process.pid, process);
    }

    let pids: Vec<u32> = by_pid.keys().copied().collect();
    for pid in pids {
        let ppid = by_pid.get(&pid).map(|p| p.ppid).unwrap_or(0);
        // Some OSes report a process as its own parent (Windows lists the
        // System Idle Process as PID 0 with parent 0). A self-link would make
        // the "tree" cyclic, so skip it.
        if ppid == pid {
            continue;
        }
        if let Some(parent) = by_pid.get_mut(&ppid) {
            parent.children.push(pid);
        }
    }

    for process in by_pid.values_mut() {
        process.children.sort_unstable();
    }

    ProcessTree { processes: by_pid }
}

impl ProcessTree {
    /// Compute subtree sizes for all processes, returned as a map.
    ///
    /// Iterative post-order walk: safe on arbitrarily deep trees (no
    /// recursion, so no stack overflow) and on malformed parent links that
    /// form cycles (PID reuse can make a recorded parent a descendant). A
    /// back-edge into a node still being visited contributes nothing.
    pub fn all_subtree_sizes(&self) -> HashMap<u32, u64> {
        self.all_subtree_values(|p| p.memory_bytes)
    }

    /// Like [`all_subtree_sizes`](Self::all_subtree_sizes) for any per-process
    /// value (CPU, I/O rate, GPU memory).
    pub fn all_subtree_values(&self, value: impl Fn(&ProcessInfo) -> u64) -> HashMap<u32, u64> {
        const VISITING: u8 = 1;
        const DONE: u8 = 2;

        let mut sizes: HashMap<u32, u64> = HashMap::with_capacity(self.processes.len());
        let mut state: HashMap<u32, u8> = HashMap::with_capacity(self.processes.len());
        let mut stack: Vec<(u32, bool)> = Vec::new();

        for &root in self.processes.keys() {
            if state.contains_key(&root) {
                continue;
            }
            stack.push((root, false));
            while let Some((pid, expanded)) = stack.pop() {
                let Some(proc) = self.processes.get(&pid) else {
                    continue;
                };
                if expanded {
                    let children_sum: u64 = proc
                        .children
                        .iter()
                        .filter(|c| state.get(c) == Some(&DONE))
                        .filter_map(|c| sizes.get(c))
                        .sum();
                    sizes.insert(pid, value(proc) + children_sum);
                    state.insert(pid, DONE);
                    continue;
                }
                if state.contains_key(&pid) {
                    continue;
                }
                state.insert(pid, VISITING);
                stack.push((pid, true));
                for &child in &proc.children {
                    if !state.contains_key(&child) {
                        stack.push((child, false));
                    }
                }
            }
        }
        sizes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bare(pid: u32, ppid: u32, mem: u64) -> ProcessInfo {
        ProcessInfo {
            pid,
            ppid,
            name: format!("p{pid}"),
            command: String::new(),
            memory_bytes: mem,
            cpu_percent: 0.0,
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

    #[test]
    fn plain_id_strips_debug_wrapper_only() {
        assert_eq!(plain_id("Uid(1000)"), "1000");
        assert_eq!(plain_id("Gid(20)"), "20");
        assert_eq!(plain_id("1000"), "1000");
        assert_eq!(plain_id("S-1-5-18"), "S-1-5-18");
    }

    #[test]
    fn self_parent_is_not_its_own_child() {
        // Windows: System Idle Process is PID 0 with parent 0.
        let tree = build_process_tree_from_flat(vec![bare(0, 0, 8), bare(4, 0, 100)]);
        assert_eq!(tree.processes[&0].children, vec![4]);
        let sizes = tree.all_subtree_sizes();
        assert_eq!(sizes[&0], 108);
        assert_eq!(sizes[&4], 100);
    }

    #[test]
    fn parent_cycle_terminates() {
        // PID reuse can produce 10 -> 20 -> 10.
        let tree = build_process_tree_from_flat(vec![bare(10, 20, 1), bare(20, 10, 2)]);
        let sizes = tree.all_subtree_sizes();
        assert_eq!(sizes.len(), 2);
        // Each node counts itself; the back-edge contributes nothing.
        assert!(sizes[&10] >= 1 && sizes[&20] >= 2);
        assert!(sizes[&10] + sizes[&20] <= 6);
    }

    #[test]
    fn very_deep_chain_does_not_overflow_stack() {
        let depth = 200_000u32;
        let procs: Vec<ProcessInfo> = (1..=depth).map(|pid| bare(pid, pid - 1, 1)).collect();
        let tree = build_process_tree_from_flat(procs);
        let sizes = tree.all_subtree_sizes();
        assert_eq!(sizes[&1], depth as u64);
        assert_eq!(sizes[&depth], 1);
    }

    fn build_tree() -> ProcessTree {
        let processes = vec![
            // Parent with 100 bytes, two children with 50 each, one grandchild with 25
            ProcessInfo {
                pid: 1,
                ppid: 0,
                name: "parent".into(),
                command: String::new(),
                memory_bytes: 100,
                cpu_percent: 0.0,
                user_id: None,
                group_id: None,
                status: ProcessState::Running,
                children: vec![],
                group_name: None,
                priority: None,
                io_stats: None,
                extras: Default::default(),
            },
            ProcessInfo {
                pid: 2,
                ppid: 1,
                name: "child_a".into(),
                command: String::new(),
                memory_bytes: 50,
                cpu_percent: 0.0,
                user_id: None,
                group_id: None,
                status: ProcessState::Running,
                children: vec![],
                group_name: None,
                priority: None,
                io_stats: None,
                extras: Default::default(),
            },
            ProcessInfo {
                pid: 3,
                ppid: 1,
                name: "child_b".into(),
                command: String::new(),
                memory_bytes: 50,
                cpu_percent: 0.0,
                user_id: None,
                group_id: None,
                status: ProcessState::Running,
                children: vec![],
                group_name: None,
                priority: None,
                io_stats: None,
                extras: Default::default(),
            },
            ProcessInfo {
                pid: 4,
                ppid: 2,
                name: "grandchild".into(),
                command: String::new(),
                memory_bytes: 25,
                cpu_percent: 0.0,
                user_id: None,
                group_id: None,
                status: ProcessState::Running,
                children: vec![],
                group_name: None,
                priority: None,
                io_stats: None,
                extras: Default::default(),
            },
        ];
        build_process_tree_from_flat(processes)
    }

    #[test]
    fn all_subtree_sizes_complete() {
        let tree = build_tree();
        let sizes = tree.all_subtree_sizes();
        assert_eq!(sizes[&1], 225);
        assert_eq!(sizes[&2], 75);
        assert_eq!(sizes[&3], 50);
        assert_eq!(sizes[&4], 25);
    }

    #[test]
    fn all_subtree_values_uses_the_given_metric() {
        let tree = build_tree();
        // One unit per process: a subtree's value is its process count.
        let counts = tree.all_subtree_values(|_| 1);
        assert_eq!(counts[&1], 4);
        assert_eq!(counts[&2], 2);
        assert_eq!(counts[&4], 1);
        let none = tree.all_subtree_values(|_| 0);
        assert!(none.values().all(|&v| v == 0));
    }

    #[test]
    fn process_state_display_round_trip() {
        let states = [
            (ProcessState::Running, "Running"),
            (ProcessState::Sleeping, "Sleeping"),
            (ProcessState::Stopped, "Stopped"),
            (ProcessState::Zombie, "Zombie"),
            (ProcessState::Idle, "Idle"),
            (ProcessState::Unknown, "Unknown"),
        ];
        for (state, expected) in states {
            assert_eq!(state.to_string(), expected);
            assert_eq!(state.label(), expected);
        }
    }
}
