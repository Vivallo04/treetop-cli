//! Fallback for platforms without dedicated introspection (FreeBSD, NetBSD,
//! OpenBSD, illumos, ...). Core process data still comes from `sysinfo`;
//! only the optional extras below are unavailable and reported as `None`.

use std::collections::HashMap;

use super::{IoStats, PlatformExtensions};
use crate::system::containers::ContainerInfo;
use crate::system::ports::ListenPort;

pub struct Platform;

impl PlatformExtensions for Platform {
    fn process_group_name(_pid: u32) -> Option<String> {
        None
    }

    fn process_priority(_pid: u32) -> Option<i32> {
        None
    }

    fn process_peak_memory(_pid: u32) -> Option<u64> {
        None
    }

    fn process_io(_pid: u32) -> Option<IoStats> {
        None
    }

    fn listening_ports() -> HashMap<u32, Vec<ListenPort>> {
        HashMap::new()
    }

    fn process_container(_pid: u32) -> Option<ContainerInfo> {
        None
    }

    fn container_names() -> HashMap<String, String> {
        HashMap::new()
    }

    fn gpu_memory() -> HashMap<u32, u64> {
        HashMap::new()
    }
}
