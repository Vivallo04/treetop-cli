use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use libproc::libproc::bsd_info::BSDInfo;
use libproc::libproc::file_info::{ListFDs, ProcFDType, pidfdinfo};
use libproc::libproc::net_info::{SocketFDInfo, SocketInfoKind, TcpSIState};
use libproc::libproc::pid_rusage::{RUsageInfoV2, RUsageInfoV4, pidrusage};
use libproc::libproc::proc_pid::{listpidinfo, pidinfo};
use libproc::processes::{ProcFilter, pids_by_type};

use super::{IoStats, PlatformExtensions};
use crate::system::containers::ContainerInfo;
use crate::system::ports::{self, ListenPort, Protocol};

const IPPROTO_UDP: i32 = 17;
const INI_IPV4: u8 = 0x1;

pub struct Platform;

impl PlatformExtensions for Platform {
    fn process_group_name(pid: u32) -> Option<String> {
        // Use libproc to get the process name (bundle/app name)
        libproc::libproc::proc_pid::name(pid as i32).ok()
    }

    fn process_priority(pid: u32) -> Option<i32> {
        // Use libc getpriority (libc is a transitive dep of sysinfo)
        // Clear errno before call
        unsafe { *libc::__error() = 0 };
        let prio = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t) };
        // getpriority returns -1 on error, but -1 can also be a valid priority
        // Check errno to distinguish
        let errno = unsafe { *libc::__error() };
        if prio == -1 && errno != 0 {
            None
        } else {
            Some(prio)
        }
    }

    fn process_io(pid: u32) -> Option<IoStats> {
        let usage = pidrusage::<RUsageInfoV2>(pid as i32).ok()?;
        Some(IoStats {
            read_bytes: usage.ri_diskio_bytesread,
            write_bytes: usage.ri_diskio_byteswritten,
        })
    }

    fn process_peak_memory(pid: u32) -> Option<u64> {
        let usage = pidrusage::<RUsageInfoV4>(pid as i32).ok()?;
        Some(usage.ri_lifetime_max_phys_footprint).filter(|&b| b > 0)
    }

    fn listening_ports() -> HashMap<u32, Vec<ListenPort>> {
        let mut out: HashMap<u32, Vec<ListenPort>> = HashMap::new();
        let Ok(pids) = pids_by_type(ProcFilter::All) else {
            return out;
        };
        for pid in pids {
            let pid_i = pid as i32;
            let Ok(info) = pidinfo::<BSDInfo>(pid_i, 0) else {
                continue;
            };
            let Ok(fds) = listpidinfo::<ListFDs>(pid_i, info.pbi_nfiles as usize) else {
                continue;
            };
            for fd in fds {
                if !matches!(ProcFDType::from(fd.proc_fdtype), ProcFDType::Socket) {
                    continue;
                }
                let Ok(sock) = pidfdinfo::<SocketFDInfo>(pid_i, fd.proc_fd) else {
                    continue;
                };
                let kind = SocketInfoKind::from(sock.psi.soi_kind);
                // SAFETY: the union member read matches soi_kind.
                let (ini, protocol) = match kind {
                    SocketInfoKind::Tcp => {
                        let tcp = unsafe { sock.psi.soi_proto.pri_tcp };
                        if !matches!(TcpSIState::from(tcp.tcpsi_state), TcpSIState::Listen) {
                            continue;
                        }
                        (tcp.tcpsi_ini, Protocol::Tcp)
                    }
                    SocketInfoKind::In if sock.psi.soi_protocol == IPPROTO_UDP => {
                        let ini = unsafe { sock.psi.soi_proto.pri_in };
                        if ini.insi_fport != 0 {
                            continue;
                        }
                        (ini, Protocol::Udp)
                    }
                    _ => continue,
                };
                let port = u16::from_be(ini.insi_lport as u16);
                if port == 0 {
                    continue;
                }
                let address: IpAddr = if ini.insi_vflag & INI_IPV4 != 0 {
                    let raw = unsafe { ini.insi_laddr.ina_46.i46a_addr4.s_addr };
                    IpAddr::V4(Ipv4Addr::from(u32::from_be(raw)))
                } else {
                    let raw = unsafe { ini.insi_laddr.ina_6.s6_addr };
                    IpAddr::V6(Ipv6Addr::from(raw))
                };
                out.entry(pid).or_default().push(ListenPort {
                    port,
                    protocol,
                    address: address.to_string(),
                });
            }
        }
        for list in out.values_mut() {
            ports::normalize(list);
        }
        out
    }

    fn process_container(_pid: u32) -> Option<ContainerInfo> {
        // Docker Desktop runs containers in a Linux VM: not host processes.
        None
    }

    fn container_names() -> HashMap<String, String> {
        HashMap::new()
    }

    fn gpu_memory() -> HashMap<u32, u64> {
        // No public per-process GPU memory API on macOS.
        HashMap::new()
    }
}
