//! Per-process GPU memory.
//!
//! Sources: Linux DRM fdinfo (amdgpu, i915/xe, nouveau, ...) and NVIDIA's
//! NVML on Linux and Windows (loaded at runtime; absent means unavailable).
//! macOS has no public per-process GPU memory API; Apple Silicon's unified
//! memory is already part of resident memory there.

/// A DRM client: client ids are only unique per device, so the device
/// (`drm-pdev`, else the driver name) is part of its identity.
#[allow(dead_code)] // only the Linux backend reads procfs
pub type DrmClientKey = (String, u64);

/// Parse one `/proc/<pid>/fdinfo/<fd>` file. Returns (client key,
/// dedicated GPU memory in bytes) for DRM file descriptors. Only device-
/// local memory is counted (VRAM / "local" regions); system-memory regions
/// are already part of the process's resident memory.
#[allow(dead_code)] // only the Linux backend reads procfs
pub fn parse_drm_fdinfo(text: &str) -> Option<(DrmClientKey, u64)> {
    let mut client = None;
    let mut pdev = None;
    let mut driver = None;
    let mut legacy_vram = None;
    let mut resident = 0u64;
    let mut saw_resident = false;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if key == "drm-client-id" {
            client = value.parse::<u64>().ok();
        } else if key == "drm-pdev" {
            pdev = Some(value.to_string());
        } else if key == "drm-driver" {
            driver = Some(value.to_string());
        } else if key == "drm-memory-vram" {
            legacy_vram = parse_size(value);
        } else if let Some(region) = key.strip_prefix("drm-resident-")
            && (region.starts_with("vram") || region.starts_with("local"))
        {
            saw_resident = true;
            resident += parse_size(value).unwrap_or(0);
        }
    }
    let bytes = if saw_resident {
        resident
    } else {
        legacy_vram.unwrap_or(0)
    };
    let device = pdev.or(driver).unwrap_or_default();
    client.map(|c| ((device, c), bytes))
}

/// "1024 KiB", "3 MiB", "512" (bytes).
#[allow(dead_code)] // only the Linux backend reads procfs
fn parse_size(v: &str) -> Option<u64> {
    let mut parts = v.split_whitespace();
    let n: u64 = parts.next()?.parse().ok()?;
    let mult = match parts.next() {
        None => 1,
        Some("KiB") => 1024,
        Some("MiB") => 1024 * 1024,
        Some("GiB") => 1024 * 1024 * 1024,
        Some(_) => return None,
    };
    Some(n * mult)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amdgpu_legacy_keys() {
        let t = "pos:\t0\nflags:\t02100002\ndrm-driver:\tamdgpu\ndrm-client-id:\t42\ndrm-memory-vram:\t2097152 KiB\ndrm-memory-gtt:\t4096 KiB\n";
        assert_eq!(
            parse_drm_fdinfo(t).map(|((_, id), b)| (id, b)),
            Some((42, 2 * 1024 * 1024 * 1024))
        );
    }

    #[test]
    fn region_keys_count_local_memory_only() {
        let t = "drm-driver:\txe\ndrm-client-id:\t7\ndrm-resident-system:\t900 MiB\ndrm-resident-vram0:\t300 MiB\ndrm-resident-vram1:\t100 MiB\ndrm-total-vram0:\t999 MiB\n";
        assert_eq!(
            parse_drm_fdinfo(t).map(|((_, id), b)| (id, b)),
            Some((7, 400 * 1024 * 1024))
        );
        let i915 = "drm-driver:\ti915\ndrm-client-id:\t3\ndrm-resident-local0:\t64 MiB\n";
        assert_eq!(
            parse_drm_fdinfo(i915),
            Some((("i915".to_string(), 3), 64 * 1024 * 1024))
        );
        // Same client id on another device is a different client.
        let amd = "drm-driver:\tamdgpu\ndrm-pdev:\t0000:03:00.0\ndrm-client-id:\t3\ndrm-memory-vram:\t1 GiB\n";
        let (key, _) = parse_drm_fdinfo(amd).unwrap();
        assert_eq!(key, ("0000:03:00.0".to_string(), 3));
    }

    #[test]
    fn non_drm_fds_are_ignored() {
        assert_eq!(
            parse_drm_fdinfo("pos:\t0\nflags:\t0100002\nmnt_id:\t25\n"),
            None
        );
        assert_eq!(
            parse_drm_fdinfo("drm-client-id:\t9\n"),
            Some(((String::new(), 9), 0))
        );
    }
}
