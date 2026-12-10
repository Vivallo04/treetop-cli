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

/// Current niceness (-20..=19) of a process, where it can be read.
pub fn current_niceness(pid: u32) -> Option<i32> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        parse_stat_nice(&stat)
    }
    #[cfg(target_os = "macos")]
    {
        // getpriority returns -1 both on error and for nice -1: use errno.
        unsafe { *libc::__error() = 0 };
        let prio = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t) };
        let errno = unsafe { *libc::__error() };
        if prio == -1 && errno != 0 {
            None
        } else {
            Some(prio)
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Set a process's niceness. Unix: `setpriority`. Windows: the nearest
/// priority class (idle, below normal, normal, above normal, high).
pub fn set_niceness(pid: u32, nice: i8) -> Result<String, String> {
    #[cfg(unix)]
    {
        let set = |id: u32| -> Result<(), std::io::Error> {
            let rc = unsafe {
                libc::setpriority(
                    libc::PRIO_PROCESS,
                    id as libc::id_t,
                    libc::c_int::from(nice),
                )
            };
            if rc == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        };
        set(pid).map_err(|e| format!("could not renice PID {pid}: {e}"))?;
        // Linux keeps niceness per thread: renice every thread, or a
        // multi-threaded program keeps its workers at the old priority.
        #[cfg(target_os = "linux")]
        {
            let mut failed = 0usize;
            let mut threads = 1usize;
            if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
                for tid in tasks
                    .flatten()
                    .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
                    .filter(|&tid| tid != pid)
                {
                    threads += 1;
                    // A thread that exited meanwhile is not a failure.
                    if let Err(e) = set(tid)
                        && e.raw_os_error() != Some(libc::ESRCH)
                    {
                        failed += 1;
                    }
                }
            }
            if failed > 0 {
                return Err(format!(
                    "reniced PID {pid} but {failed} of {threads} threads refused"
                ));
            }
            if threads > 1 {
                return Ok(format!("set nice {nice} on {pid} ({threads} threads)"));
            }
        }
        Ok(format!("set nice {nice} on {pid}"))
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, HIGH_PRIORITY_CLASS,
            IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, OpenProcess, PROCESS_SET_INFORMATION,
            SetPriorityClass,
        };
        let (class, name) = match nice {
            15.. => (IDLE_PRIORITY_CLASS, "idle"),
            1..=14 => (BELOW_NORMAL_PRIORITY_CLASS, "below normal"),
            0 => (NORMAL_PRIORITY_CLASS, "normal"),
            -9..=-1 => (ABOVE_NORMAL_PRIORITY_CLASS, "above normal"),
            _ => (HIGH_PRIORITY_CLASS, "high"),
        };
        unsafe {
            let handle = OpenProcess(PROCESS_SET_INFORMATION, 0, pid);
            if handle.is_null() {
                let err = std::io::Error::last_os_error();
                return Err(format!("could not open PID {pid}: {err}"));
            }
            let ok = SetPriorityClass(handle, class);
            let err = std::io::Error::last_os_error();
            CloseHandle(handle);
            if ok != 0 {
                Ok(format!("set priority class {name} on {pid}"))
            } else {
                Err(format!("could not renice PID {pid}: {err}"))
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pid, nice);
        Err("renice is not supported on this platform".into())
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

/// Field 19 (`nice`) of /proc/<pid>/stat, counted from the last ')'.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_stat_nice(stat: &str) -> Option<i32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(16)?.parse().ok()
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
        assert_eq!(parse_stat_nice(stat), Some(0));
        let niced = "7 (x) S 1 7 7 0 -1 0 0 0 0 0 1 2 0 0 30 10 1 0 5 1000 50";
        assert_eq!(parse_stat_nice(niced), Some(10));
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
