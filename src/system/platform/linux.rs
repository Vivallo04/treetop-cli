use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::time::Duration;

use super::{IoStats, PlatformExtensions};
use crate::system::containers::{self, ContainerInfo};
use crate::system::gpu::parse_drm_fdinfo;
use crate::system::ports::{self, ListenPort, Protocol};

pub struct Platform;

/// `VmHWM` (peak resident set) from `/proc/<pid>/status`, in bytes.
fn parse_vm_hwm(status: &str) -> Option<u64> {
    let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:"))?;
    let kb: u64 = line.split_whitespace().next()?.parse().ok()?;
    Some(kb * 1024)
}

impl PlatformExtensions for Platform {
    fn process_group_name(pid: u32) -> Option<String> {
        // Read /proc/{pid}/cgroup and parse the last path segment
        let path = format!("/proc/{pid}/cgroup");
        let contents = std::fs::read_to_string(path).ok()?;
        // cgroup v2: single line "0::/path/to/group"
        // cgroup v1: multiple lines "hierarchy-id:controller-list:path"
        for line in contents.lines().rev() {
            let parts: Vec<&str> = line.splitn(3, ':').collect();
            if parts.len() == 3 {
                let cgroup_path = parts[2].trim_start_matches('/');
                if !cgroup_path.is_empty()
                    && let Some(name) = cgroup_path.rsplit('/').next()
                    && !name.is_empty()
                {
                    return Some(name.to_string());
                }
            }
        }
        None
    }

    fn process_priority(pid: u32) -> Option<i32> {
        // Read /proc/{pid}/stat and parse priority (field 18, 0-indexed from stat)
        let path = format!("/proc/{pid}/stat");
        let contents = std::fs::read_to_string(path).ok()?;
        // comm field may contain spaces and parens, so find the closing )
        let after_comm = contents.rfind(')')? + 1;
        let fields: Vec<&str> = contents[after_comm..].split_whitespace().collect();
        // Fields after comm: state(0) ppid(1) pgrp(2) session(3) tty_nr(4)
        // tpgid(5) flags(6) minflt(7) cminflt(8) majflt(9) cmajflt(10)
        // utime(11) stime(12) cutime(13) cstime(14) priority(15) nice(16)
        fields.get(15)?.parse().ok()
    }

    fn process_io(pid: u32) -> Option<IoStats> {
        // Read /proc/{pid}/io
        let path = format!("/proc/{pid}/io");
        let contents = std::fs::read_to_string(path).ok()?;
        let mut read_bytes = None;
        let mut write_bytes = None;
        for line in contents.lines() {
            if let Some(val) = line.strip_prefix("read_bytes: ") {
                read_bytes = val.trim().parse().ok();
            } else if let Some(val) = line.strip_prefix("write_bytes: ") {
                write_bytes = val.trim().parse().ok();
            }
        }
        Some(IoStats {
            read_bytes: read_bytes?,
            write_bytes: write_bytes?,
        })
    }

    fn process_peak_memory(pid: u32) -> Option<u64> {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        parse_vm_hwm(&status)
    }

    fn listening_ports() -> HashMap<u32, Vec<ListenPort>> {
        // Socket tables are per network namespace: read them once for each
        // namespace in use (containers have their own), through a member
        // process's /proc/<pid>/net. Namespaces we cannot inspect are skipped.
        let mut net_dirs = vec!["/proc/net".to_string()];
        let mut seen_ns = std::collections::HashSet::new();
        if let Ok(own) = std::fs::read_link("/proc/self/ns/net") {
            seen_ns.insert(own);
        }
        if let Ok(procs) = std::fs::read_dir("/proc") {
            for entry in procs.flatten() {
                let name = entry.file_name();
                let Some(pid) = name.to_str().filter(|s| s.parse::<u32>().is_ok()) else {
                    continue;
                };
                if let Ok(ns) = std::fs::read_link(entry.path().join("ns/net"))
                    && seen_ns.insert(ns)
                {
                    net_dirs.push(format!("/proc/{pid}/net"));
                }
            }
        }
        let mut by_inode: HashMap<u64, ListenPort> = HashMap::new();
        for dir in &net_dirs {
            for (file, proto) in [
                ("tcp", Protocol::Tcp),
                ("tcp6", Protocol::Tcp),
                ("udp", Protocol::Udp),
                ("udp6", Protocol::Udp),
            ] {
                if let Ok(text) = std::fs::read_to_string(format!("{dir}/{file}")) {
                    by_inode.extend(ports::parse_proc_net(&text, proto));
                }
            }
        }
        let mut out: HashMap<u32, Vec<ListenPort>> = HashMap::new();
        if by_inode.is_empty() {
            return out;
        }
        // Map socket inodes to the processes holding them. Other users'
        // fd directories are unreadable without privileges and skipped.
        let Ok(procs) = std::fs::read_dir("/proc") else {
            return out;
        };
        for entry in procs.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
                continue;
            };
            for fd in fds.flatten() {
                let Ok(target) = std::fs::read_link(fd.path()) else {
                    continue;
                };
                let target = target.to_string_lossy();
                if let Some(inode) = target
                    .strip_prefix("socket:[")
                    .and_then(|s| s.strip_suffix(']'))
                    .and_then(|s| s.parse::<u64>().ok())
                    && let Some(port) = by_inode.get(&inode)
                {
                    out.entry(pid).or_default().push(port.clone());
                }
            }
        }
        for list in out.values_mut() {
            ports::normalize(list);
        }
        out
    }

    fn process_container(pid: u32) -> Option<ContainerInfo> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
        containers::parse_cgroup(&text)
    }

    fn container_names() -> HashMap<String, String> {
        let mut sockets = vec![
            "/var/run/docker.sock".to_string(),
            "/run/podman/podman.sock".to_string(),
        ];
        if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
            sockets.push(format!("{dir}/podman/podman.sock"));
            sockets.push(format!("{dir}/docker.sock"));
        }
        let mut names = HashMap::new();
        for path in sockets {
            if let Some(resp) = http_get_unix(&path, "/containers/json") {
                names.extend(containers::parse_containers_response(&resp));
            }
        }
        names
    }

    fn gpu_memory() -> HashMap<u32, u64> {
        let mut out = super::nvml::gpu_memory();
        // DRM clients: one fd per client may be duplicated across fds and
        // processes (fork, dup); count each client (device + id) once, for
        // the first process seen holding it.
        let mut seen: HashSet<crate::system::gpu::DrmClientKey> = HashSet::new();
        let Ok(procs) = std::fs::read_dir("/proc") else {
            return out;
        };
        for entry in procs.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            let Ok(fds) = std::fs::read_dir(entry.path().join("fdinfo")) else {
                continue;
            };
            let mut total = 0u64;
            for fd in fds.flatten() {
                // Cheap pre-check: only DRM device fds are interesting.
                let link = entry.path().join("fd").join(fd.file_name());
                if !std::fs::read_link(&link)
                    .map(|t| t.to_string_lossy().starts_with("/dev/dri/"))
                    .unwrap_or(false)
                {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(fd.path())
                    && let Some((client, bytes)) = parse_drm_fdinfo(&text)
                    && seen.insert(client)
                {
                    total += bytes;
                }
            }
            if total > 0 {
                *out.entry(pid).or_default() += total;
            }
        }
        out
    }
}

/// Minimal HTTP/1.0 GET over a Unix socket (Docker/Podman API).
fn http_get_unix(path: &str, request_path: &str) -> Option<String> {
    let mut stream = std::os::unix::net::UnixStream::connect(path).ok()?;
    let timeout = Some(Duration::from_millis(300));
    stream.set_read_timeout(timeout).ok()?;
    stream.set_write_timeout(timeout).ok()?;
    write!(
        stream,
        "GET {request_path} HTTP/1.0\r\nHost: localhost\r\n\r\n"
    )
    .ok()?;
    let mut buf = Vec::new();
    stream.take(4 * 1024 * 1024).read_to_end(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_hwm_is_read_in_bytes() {
        let status = "Name:\tcat\nVmPeak:\t  8000 kB\nVmHWM:\t    1536 kB\nVmRSS:\t 1024 kB\n";
        assert_eq!(parse_vm_hwm(status), Some(1536 * 1024));
        assert_eq!(parse_vm_hwm("Name:\tkthreadd\n"), None);
    }
}
