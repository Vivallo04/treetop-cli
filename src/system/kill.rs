use sysinfo::{Pid, Signal, System};

pub enum KillResult {
    Success(u32, &'static str),
    Failed(String),
    NotFound(u32),
}

pub fn kill_process(sys: &System, pid: u32, signal: Signal) -> KillResult {
    let sysinfo_pid = Pid::from_u32(pid);
    match sys.process(sysinfo_pid) {
        Some(process) => {
            let signal_name = if cfg!(windows) {
                match signal {
                    Signal::Term | Signal::Kill => "Terminate",
                    _ => "signal",
                }
            } else {
                match signal {
                    Signal::Term => "SIGTERM",
                    Signal::Kill => "SIGKILL",
                    _ => "signal",
                }
            };
            match process.kill_with(signal) {
                Some(true) => KillResult::Success(pid, signal_name),
                // The OS refused this signal. Never escalate on the caller's
                // behalf (SIGTERM must not silently become SIGKILL).
                Some(false) => KillResult::Failed(format!(
                    "Failed to send {signal_name} to PID {pid} (permission denied?)"
                )),
                None => {
                    // Signal not representable on this platform. On Windows,
                    // "terminate" is TerminateProcess, which kill() performs.
                    if cfg!(windows) && process.kill() {
                        KillResult::Success(pid, signal_name)
                    } else {
                        KillResult::Failed(format!(
                            "{signal_name} is not supported for PID {pid} on this platform"
                        ))
                    }
                }
            }
        }
        None => KillResult::NotFound(pid),
    }
}

/// A value that identifies one process instance across separate treetop
/// runs, so a reused PID is detected.
///
/// On Linux this is the start time in clock ticks since boot from
/// `/proc/<pid>/stat`. sysinfo's `start_time()` adds the boot time, which
/// the kernel derives from the wall clock and which can move by a second
/// between reads on some hosts; that made valid tokens fail to verify.
/// macOS and Windows report a fixed absolute start time.
pub fn process_start_id(sys: &System, pid: u32) -> u64 {
    #[cfg(target_os = "linux")]
    if let Some(ticks) = linux_start_ticks(pid) {
        return ticks;
    }
    sys.process(Pid::from_u32(pid))
        .map(|sp| sp.start_time())
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
fn linux_start_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat_start_ticks(&stat)
}

/// Field 22 (`starttime`) of /proc/<pid>/stat. The command name (field 2)
/// is in parentheses and may contain spaces or ')', so count from the last
/// ')'.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_stat_start_ticks(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(test)]
mod start_id_tests {
    use super::*;

    #[test]
    fn stat_start_ticks_survive_odd_command_names() {
        let stat = "4242 (my (weird) proc) S 1 4242 4242 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 50";
        assert_eq!(parse_stat_start_ticks(stat), Some(987654));
        assert_eq!(parse_stat_start_ticks("garbage"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn own_start_ticks_are_stable() {
        let me = std::process::id();
        let a = linux_start_ticks(me).expect("own /proc stat");
        assert!(a > 0);
        assert_eq!(linux_start_ticks(me), Some(a));
    }
}
