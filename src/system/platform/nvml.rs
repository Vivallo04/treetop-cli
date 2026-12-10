//! NVIDIA GPU memory per process through NVML, loaded at runtime. Without
//! an NVIDIA driver the library is missing and this reports nothing.

use std::collections::HashMap;
use std::sync::OnceLock;

use nvml_wrapper::Nvml;
use nvml_wrapper::enums::device::UsedGpuMemory;

fn nvml() -> Option<&'static Nvml> {
    static NVML: OnceLock<Option<Nvml>> = OnceLock::new();
    NVML.get_or_init(|| Nvml::init().ok()).as_ref()
}

pub fn gpu_memory() -> HashMap<u32, u64> {
    let mut out = HashMap::new();
    let Some(nvml) = nvml() else {
        return out;
    };
    let count = nvml.device_count().unwrap_or(0);
    for i in 0..count {
        let Ok(device) = nvml.device_by_index(i) else {
            continue;
        };
        let compute = device.running_compute_processes().unwrap_or_default();
        let graphics = device.running_graphics_processes().unwrap_or_default();
        // A process can appear in both lists for one device; count it once
        // per device, then sum across devices.
        let mut per_device: HashMap<u32, u64> = HashMap::new();
        for p in compute.into_iter().chain(graphics) {
            if let UsedGpuMemory::Used(bytes) = p.used_gpu_memory {
                let e = per_device.entry(p.pid).or_default();
                *e = (*e).max(bytes);
            }
        }
        for (pid, bytes) in per_device {
            *out.entry(pid).or_default() += bytes;
        }
    }
    out
}
