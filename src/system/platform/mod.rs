#[derive(Clone, Copy, Debug)]
pub struct IoStats {
    pub read_bytes: u64,
    pub write_bytes: u64,
}

use std::collections::HashMap;

use crate::system::containers::ContainerInfo;
use crate::system::ports::ListenPort;

pub trait PlatformExtensions {
    fn process_group_name(pid: u32) -> Option<String>;
    fn process_priority(pid: u32) -> Option<i32>;
    fn process_io(pid: u32) -> Option<IoStats>;
    /// Highest resident memory the process has reached, in bytes.
    fn process_peak_memory(pid: u32) -> Option<u64>;
    /// Every listening socket on the system, keyed by owning PID.
    fn listening_ports() -> HashMap<u32, Vec<ListenPort>>;
    /// The container a process runs in (Linux only).
    fn process_container(pid: u32) -> Option<ContainerInfo>;
    /// Container id -> name from the Docker/Podman API, when reachable.
    fn container_names() -> HashMap<String, String>;
    /// Dedicated GPU memory per PID, where the platform reports it.
    fn gpu_memory() -> HashMap<u32, u64>;
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
mod nvml;

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod fallback;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
use fallback as platform_impl;
#[cfg(target_os = "linux")]
use linux as platform_impl;
#[cfg(target_os = "macos")]
use macos as platform_impl;
#[cfg(target_os = "windows")]
use windows as platform_impl;

pub fn process_group_name(pid: u32) -> Option<String> {
    platform_impl::Platform::process_group_name(pid)
}

pub fn process_priority(pid: u32) -> Option<i32> {
    platform_impl::Platform::process_priority(pid)
}

pub fn process_io(pid: u32) -> Option<IoStats> {
    platform_impl::Platform::process_io(pid)
}

pub fn process_peak_memory(pid: u32) -> Option<u64> {
    platform_impl::Platform::process_peak_memory(pid)
}

pub fn listening_ports() -> HashMap<u32, Vec<ListenPort>> {
    platform_impl::Platform::listening_ports()
}

pub fn process_container(pid: u32) -> Option<ContainerInfo> {
    platform_impl::Platform::process_container(pid)
}

pub fn container_names() -> HashMap<String, String> {
    platform_impl::Platform::container_names()
}

pub fn gpu_memory() -> HashMap<u32, u64> {
    platform_impl::Platform::gpu_memory()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrappers_do_not_panic_for_current_pid() {
        let pid = std::process::id();
        let _ = process_group_name(pid);
        let _ = process_priority(pid);
        let _ = process_io(pid);
        let _ = process_container(pid);
        let _ = gpu_memory();
    }

    #[test]
    fn own_listening_socket_is_found() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let ports = listening_ports();
        if cfg!(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "windows"
        )) {
            let mine = ports.get(&std::process::id()).cloned().unwrap_or_default();
            assert!(
                mine.iter().any(|p| p.port == port),
                "port {port} not in {mine:?}"
            );
        }
    }
}
