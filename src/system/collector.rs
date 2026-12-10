use std::collections::HashMap;
use std::time::{Duration, Instant};

use sysinfo::{ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};

use super::containers::ContainerInfo;
use super::ports::ListenPort;

use super::platform;
use super::process::{
    ProcessExtras, ProcessInfo, ProcessState, build_process_tree_from_flat, plain_id,
};
use super::snapshot::SystemSnapshot;

fn map_process_status(status: ProcessStatus) -> ProcessState {
    match status {
        ProcessStatus::Run => ProcessState::Running,
        ProcessStatus::Sleep
        | ProcessStatus::UninterruptibleDiskSleep
        | ProcessStatus::LockBlocked => ProcessState::Sleeping,
        ProcessStatus::Stop | ProcessStatus::Tracing => ProcessState::Stopped,
        ProcessStatus::Zombie | ProcessStatus::Dead => ProcessState::Zombie,
        ProcessStatus::Idle | ProcessStatus::Parked => ProcessState::Idle,
        _ => ProcessState::Unknown,
    }
}

/// System-wide scans (every socket, every DRM fd, the container API) are
/// much costlier than per-process reads, so they refresh less often.
const SCAN_INTERVAL: Duration = Duration::from_secs(5);
const CONTAINER_NAMES_INTERVAL: Duration = Duration::from_secs(10);

struct Cached<T> {
    value: T,
    at: Option<Instant>,
}

impl<T: Default> Default for Cached<T> {
    fn default() -> Self {
        Self {
            value: T::default(),
            at: None,
        }
    }
}

impl<T> Cached<T> {
    fn get(&mut self, max_age: Duration, load: impl FnOnce() -> T) -> &T {
        if self.at.is_none_or(|t| t.elapsed() >= max_age) {
            self.value = load();
            self.at = Some(Instant::now());
        }
        &self.value
    }
}

pub struct Collector {
    sys: System,
    ports: Cached<HashMap<u32, Vec<ListenPort>>>,
    gpu: Cached<HashMap<u32, u64>>,
    container_names: Cached<HashMap<String, String>>,
    /// Container per PID, with the process start time it was read for (a
    /// reused PID is re-read).
    containers: HashMap<u32, (u64, Option<ContainerInfo>)>,
    /// (read+write bytes, when) at the previous refresh, for I/O rates.
    prev_io: HashMap<u32, (u64, Instant)>,
}

impl Default for Collector {
    fn default() -> Self {
        Self::new()
    }
}

impl Collector {
    pub fn new() -> Self {
        let mut sys = System::new();
        sys.refresh_memory();
        sys.refresh_cpu_all();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::everything().without_tasks(),
        );
        Self {
            sys,
            ports: Cached::default(),
            gpu: Cached::default(),
            container_names: Cached::default(),
            containers: HashMap::new(),
            prev_io: HashMap::new(),
        }
        .with_io_baseline()
    }

    /// Record I/O counters now, so the first refresh already has a rate
    /// (one-shot `--json` and `diagnose` take a single sample).
    fn with_io_baseline(mut self) -> Self {
        let now = Instant::now();
        self.prev_io = self
            .sys
            .processes()
            .keys()
            .filter_map(|pid| {
                let io = platform::process_io(pid.as_u32())?;
                Some((pid.as_u32(), (io.read_bytes + io.write_bytes, now)))
            })
            .collect();
        self
    }

    /// Make the next refresh rescan ports, GPU memory and container names
    /// instead of using cached results (for "what is on :3000 right now?").
    pub fn invalidate_scans(&mut self) {
        self.ports.at = None;
        self.gpu.at = None;
        self.container_names.at = None;
    }

    pub fn system(&self) -> &System {
        &self.sys
    }

    pub fn refresh(&mut self) -> SystemSnapshot {
        #[cfg(feature = "perf-tracing")]
        let _refresh_span = tracing::debug_span!("collector.refresh").entered();

        self.sys.refresh_memory();
        self.sys.refresh_cpu_all();
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_memory()
                .with_cpu()
                .without_tasks(),
        );
        self.build_snapshot()
    }

    fn build_snapshot(&mut self) -> SystemSnapshot {
        #[cfg(feature = "perf-tracing")]
        let _snapshot_span = tracing::debug_span!("collector.build_snapshot").entered();

        let total_memory = self.sys.total_memory();
        let used_memory = self.sys.used_memory();

        let mut flat_processes = Vec::new();
        let now = Instant::now();
        let ports = self
            .ports
            .get(SCAN_INTERVAL, platform::listening_ports)
            .clone();
        let gpu = self.gpu.get(SCAN_INTERVAL, platform::gpu_memory).clone();
        let gpu_reported = !gpu.is_empty();
        let names = self
            .container_names
            .get(CONTAINER_NAMES_INTERVAL, platform::container_names)
            .clone();
        let mut next_io = HashMap::with_capacity(self.prev_io.len());

        for (pid, process) in self.sys.processes() {
            let pid_u32 = pid.as_u32();
            let ppid_u32 = process.parent().map(|p| p.as_u32()).unwrap_or(0);

            let name = process.name().to_string_lossy().to_string();
            let command = process
                .cmd()
                .iter()
                .map(|s| s.to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join(" ");

            let user_id = process.user_id().map(|uid| plain_id(&format!("{uid:?}")));
            let group_id = process.group_id().map(|gid| plain_id(&format!("{gid:?}")));
            let status = map_process_status(process.status());
            let io_stats = platform::process_io(pid_u32);

            // A process's cgroup rarely changes: read it once per process
            // (PID + start time). A runtime moves a new container's init into
            // its cgroup just after start, so "no container" is re-checked
            // while the process is young.
            let started = process.start_time();
            let young = process.run_time() < 10;
            let cached = self.containers.get(&pid_u32);
            let stale = match cached {
                Some((t, c)) => *t != started || (c.is_none() && young),
                None => true,
            };
            if stale {
                self.containers
                    .insert(pid_u32, (started, platform::process_container(pid_u32)));
            }
            let container = self.containers[&pid_u32].1.clone().map(|mut c| {
                c.name = names.get(&c.id).cloned();
                c
            });
            let io_rate_bytes = io_stats.and_then(|io| {
                let total = io.read_bytes + io.write_bytes;
                next_io.insert(pid_u32, (total, now));
                let (prev, at) = self.prev_io.get(&pid_u32)?;
                let secs = now.duration_since(*at).as_secs_f64();
                (secs > 0.05).then(|| (total.saturating_sub(*prev) as f64 / secs) as u64)
            });
            let extras = ProcessExtras {
                listening_ports: ports.get(&pid_u32).cloned().unwrap_or_default(),
                container,
                gpu_memory_bytes: if gpu_reported {
                    Some(gpu.get(&pid_u32).copied().unwrap_or(0))
                } else {
                    None
                },
                io_rate_bytes,
                cpu_time_ms: Some(process.accumulated_cpu_time()),
                peak_memory_bytes: platform::process_peak_memory(pid_u32),
                run_time_secs: Some(process.run_time()),
            };

            let info = ProcessInfo {
                pid: pid_u32,
                ppid: ppid_u32,
                name,
                command,
                memory_bytes: process.memory(),
                cpu_percent: process.cpu_usage(),
                user_id,
                group_id,
                status,
                children: Vec::new(),
                group_name: platform::process_group_name(pid_u32),
                priority: platform::process_priority(pid_u32),
                io_stats,
                extras,
            };

            flat_processes.push(info);
        }

        self.prev_io = next_io;
        let alive: std::collections::HashSet<u32> = flat_processes.iter().map(|p| p.pid).collect();
        self.containers.retain(|pid, _| alive.contains(pid));
        let process_tree = build_process_tree_from_flat(flat_processes);

        let cpu_per_core: Vec<f32> = self.sys.cpus().iter().map(|c| c.cpu_usage()).collect();

        let load_avg = System::load_average();
        let load_average = [load_avg.one, load_avg.five, load_avg.fifteen];

        SystemSnapshot {
            cpu_usage_percent: self.sys.global_cpu_usage(),
            memory_total: total_memory,
            memory_used: used_memory,
            swap_total: self.sys.total_swap(),
            swap_used: self.sys.used_swap(),
            cpu_per_core,
            load_average,
            process_tree,
        }
    }
}
