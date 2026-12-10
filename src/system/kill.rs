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
