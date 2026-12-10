use std::collections::HashMap;

use super::{IoStats, PlatformExtensions};
use crate::system::containers::ContainerInfo;
use crate::system::ports::{self, ListenPort, Protocol};

pub struct Platform;

#[cfg(target_os = "windows")]
use windows_sys::Win32::{
    Foundation::CloseHandle,
    System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
    System::Threading::{
        GetPriorityClass, GetProcessIoCounters, IO_COUNTERS, OpenProcess,
        PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    },
};

impl PlatformExtensions for Platform {
    fn process_group_name(_pid: u32) -> Option<String> {
        // Windows doesn't have Unix-style process groups
        None
    }

    #[cfg(target_os = "windows")]
    fn process_priority(pid: u32) -> Option<i32> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let prio = GetPriorityClass(handle);
            CloseHandle(handle);
            if prio == 0 { None } else { Some(prio as i32) }
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn process_priority(_pid: u32) -> Option<i32> {
        None
    }

    #[cfg(target_os = "windows")]
    fn process_io(pid: u32) -> Option<IoStats> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let mut counters = std::mem::zeroed::<IO_COUNTERS>();
            let ok = GetProcessIoCounters(handle, &mut counters);
            CloseHandle(handle);
            if ok == 0 {
                return None;
            }
            Some(IoStats {
                read_bytes: counters.ReadTransferCount,
                write_bytes: counters.WriteTransferCount,
            })
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn process_io(_pid: u32) -> Option<IoStats> {
        None
    }

    #[cfg(target_os = "windows")]
    fn process_peak_memory(pid: u32) -> Option<u64> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let mut counters = std::mem::zeroed::<PROCESS_MEMORY_COUNTERS>();
            let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            counters.cb = size;
            let ok = GetProcessMemoryInfo(handle, &mut counters, size);
            CloseHandle(handle);
            (ok != 0).then_some(counters.PeakWorkingSetSize as u64)
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn process_peak_memory(_pid: u32) -> Option<u64> {
        None
    }

    #[cfg(target_os = "windows")]
    fn listening_ports() -> HashMap<u32, Vec<ListenPort>> {
        let mut out: HashMap<u32, Vec<ListenPort>> = HashMap::new();
        for (proto, v6) in [
            (Protocol::Tcp, false),
            (Protocol::Tcp, true),
            (Protocol::Udp, false),
            (Protocol::Udp, true),
        ] {
            for (pid, port) in owner_table(proto, v6) {
                out.entry(pid).or_default().push(port);
            }
        }
        for list in out.values_mut() {
            ports::normalize(list);
        }
        out
    }

    #[cfg(not(target_os = "windows"))]
    fn listening_ports() -> HashMap<u32, Vec<ListenPort>> {
        HashMap::new()
    }

    fn process_container(_pid: u32) -> Option<ContainerInfo> {
        // Docker Desktop runs Linux containers in a VM: not host processes.
        None
    }

    fn container_names() -> HashMap<String, String> {
        HashMap::new()
    }

    #[cfg(target_os = "windows")]
    fn gpu_memory() -> HashMap<u32, u64> {
        super::nvml::gpu_memory()
    }

    #[cfg(not(target_os = "windows"))]
    fn gpu_memory() -> HashMap<u32, u64> {
        HashMap::new()
    }
}

/// Read one IP Helper owner-PID table. The buffer is a u32 entry count
/// followed by fixed-size rows of u32/u8 fields (4-byte aligned).
#[cfg(target_os = "windows")]
fn owner_table(proto: Protocol, v6: bool) -> Vec<(u32, ListenPort)> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, GetExtendedUdpTable, MIB_TCP_STATE_LISTEN, MIB_TCP6ROW_OWNER_PID,
        MIB_TCPROW_OWNER_PID, MIB_UDP6ROW_OWNER_PID, MIB_UDPROW_OWNER_PID,
        TCP_TABLE_OWNER_PID_LISTENER, UDP_TABLE_OWNER_PID,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

    let af = if v6 { AF_INET6 } else { AF_INET } as u32;
    let call = |buf: *mut core::ffi::c_void, size: &mut u32| unsafe {
        match proto {
            Protocol::Tcp => GetExtendedTcpTable(buf, size, 0, af, TCP_TABLE_OWNER_PID_LISTENER, 0),
            Protocol::Udp => GetExtendedUdpTable(buf, size, 0, af, UDP_TABLE_OWNER_PID, 0),
        }
    };
    let mut size = 0u32;
    let _ = call(std::ptr::null_mut(), &mut size);
    if size == 0 {
        return Vec::new();
    }
    // u32-aligned buffer, with headroom in case the table grew.
    let mut buf = vec![0u32; (size as usize).div_ceil(4) + 256];
    size = (buf.len() * 4) as u32;
    if call(buf.as_mut_ptr().cast(), &mut size) != 0 {
        return Vec::new();
    }
    let count = buf[0] as usize;
    let rows = unsafe { buf.as_ptr().add(1).cast::<u8>() };
    let port_of = |raw: u32| u16::from_be(raw as u16);
    let mut out = Vec::new();
    for i in 0..count {
        let (pid, port, address) = unsafe {
            match (proto, v6) {
                (Protocol::Tcp, false) => {
                    let r = &*rows.cast::<MIB_TCPROW_OWNER_PID>().add(i);
                    if r.dwState != MIB_TCP_STATE_LISTEN as u32 {
                        continue;
                    }
                    (
                        r.dwOwningPid,
                        port_of(r.dwLocalPort),
                        Ipv4Addr::from(u32::from_be(r.dwLocalAddr)).to_string(),
                    )
                }
                (Protocol::Tcp, true) => {
                    let r = &*rows.cast::<MIB_TCP6ROW_OWNER_PID>().add(i);
                    if r.dwState != MIB_TCP_STATE_LISTEN as u32 {
                        continue;
                    }
                    (
                        r.dwOwningPid,
                        port_of(r.dwLocalPort),
                        Ipv6Addr::from(r.ucLocalAddr).to_string(),
                    )
                }
                (Protocol::Udp, false) => {
                    let r = &*rows.cast::<MIB_UDPROW_OWNER_PID>().add(i);
                    (
                        r.dwOwningPid,
                        port_of(r.dwLocalPort),
                        Ipv4Addr::from(u32::from_be(r.dwLocalAddr)).to_string(),
                    )
                }
                (Protocol::Udp, true) => {
                    let r = &*rows.cast::<MIB_UDP6ROW_OWNER_PID>().add(i);
                    (
                        r.dwOwningPid,
                        port_of(r.dwLocalPort),
                        Ipv6Addr::from(r.ucLocalAddr).to_string(),
                    )
                }
            }
        };
        if port != 0 {
            out.push((
                pid,
                ListenPort {
                    port,
                    protocol: proto,
                    address,
                },
            ));
        }
    }
    out
}
