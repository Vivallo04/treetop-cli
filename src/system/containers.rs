//! Container membership from cgroup paths (Linux), plus optional names
//! from the Docker/Podman API socket.
//!
//! On macOS and Windows, Docker runs containers inside a VM, so their
//! processes are not visible to the host and `container` is always null.

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ContainerInfo {
    /// docker, podman, kubernetes, lxc, nspawn.
    pub runtime: &'static str,
    /// Full container id (or name, for lxc/nspawn).
    pub id: String,
    /// Name from the runtime's API when its socket is reachable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl ContainerInfo {
    /// Display label: the name if known, else a 12-character id.
    pub fn label(&self) -> String {
        match &self.name {
            Some(n) => n.clone(),
            None => self.id.chars().take(12).collect(),
        }
    }
}

#[allow(dead_code)] // only the Linux backend reads procfs
fn hex_id(s: &str) -> Option<String> {
    let id: String = s.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
    (id.len() >= 12).then_some(id)
}

/// Find the container a process belongs to from `/proc/<pid>/cgroup`.
#[allow(dead_code)] // only the Linux backend reads procfs
pub fn parse_cgroup(text: &str) -> Option<ContainerInfo> {
    for line in text.lines() {
        let path = line.splitn(3, ':').nth(2)?;
        for seg in path.split('/').rev() {
            let found = if let Some(rest) = seg.strip_prefix("docker-") {
                hex_id(rest).map(|id| ("docker", id))
            } else if let Some(rest) = seg.strip_prefix("libpod-") {
                hex_id(rest).map(|id| ("podman", id))
            } else if let Some(rest) = seg
                .strip_prefix("cri-containerd-")
                .or_else(|| seg.strip_prefix("crio-"))
            {
                hex_id(rest).map(|id| ("kubernetes", id))
            } else {
                None
            };
            if let Some((runtime, id)) = found {
                return Some(ContainerInfo {
                    runtime,
                    id,
                    name: None,
                });
            }
        }
        // cgroup v1 layouts: /docker/<id>, /kubepods/.../<id>, /lxc/<name>,
        // /machine.slice/systemd-nspawn@<name>.service
        let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        for (i, seg) in segs.iter().enumerate() {
            let next = segs.get(i + 1).copied();
            let found = match (*seg, next) {
                ("docker", Some(n)) => hex_id(n).map(|id| ("docker", id)),
                ("kubepods" | "kubepods.slice", _) => segs
                    .last()
                    .and_then(|l| hex_id(l))
                    .map(|id| ("kubernetes", id)),
                ("lxc" | "lxc.payload", Some(n)) => Some(("lxc", n.to_string())),
                // LXC 4+ / LXD: one segment, `lxc.payload.<name>`.
                _ if seg.starts_with("lxc.payload.") => {
                    Some(("lxc", seg["lxc.payload.".len()..].to_string()))
                }
                _ => seg
                    .strip_prefix("systemd-nspawn@")
                    .map(|n| ("nspawn", n.trim_end_matches(".service").to_string())),
            };
            if let Some((runtime, id)) = found {
                return Some(ContainerInfo {
                    runtime,
                    id,
                    name: None,
                });
            }
        }
    }
    None
}

/// Parse a Docker/Podman `GET /containers/json` HTTP response into
/// id -> name (leading '/' stripped).
#[allow(dead_code)] // only the Linux backend reads procfs
pub fn parse_containers_response(response: &str) -> HashMap<String, String> {
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .unwrap_or(response);
    // Tolerate chunked encoding by starting at the first '['.
    let body = &body[body.find('[').unwrap_or(0)..];
    let end = body.rfind(']').map(|i| i + 1).unwrap_or(body.len());
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str(&body[..end]) else {
        return HashMap::new();
    };
    items
        .iter()
        .filter_map(|c| {
            let id = c.get("Id")?.as_str()?.to_string();
            let name = c
                .get("Names")?
                .as_array()?
                .first()?
                .as_str()?
                .trim_start_matches('/')
                .to_string();
            Some((id, name))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "4f1c2a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f7";

    #[test]
    fn cgroup_v2_docker_podman_kubernetes() {
        let d = parse_cgroup(&format!("0::/system.slice/docker-{ID}.scope\n")).unwrap();
        assert_eq!((d.runtime, d.id.as_str()), ("docker", ID));
        let p = parse_cgroup(&format!("0::/user.slice/user-1000.slice/user@1000.service/user.slice/libpod-{ID}.scope/container\n")).unwrap();
        assert_eq!(p.runtime, "podman");
        let k = parse_cgroup(&format!("0::/kubepods.slice/kubepods-burstable.slice/kubepods-burstable-pod1.slice/cri-containerd-{ID}.scope\n")).unwrap();
        assert_eq!(k.runtime, "kubernetes");
    }

    #[test]
    fn cgroup_v1_layouts() {
        let d = parse_cgroup(&format!("12:pids:/docker/{ID}\n11:memory:/docker/{ID}\n")).unwrap();
        assert_eq!((d.runtime, d.label().as_str()), ("docker", &ID[..12]));
        let l = parse_cgroup("5:memory:/lxc/web01\n").unwrap();
        assert_eq!((l.runtime, l.id.as_str()), ("lxc", "web01"));
        let lxd = parse_cgroup("0::/lxc.payload.web02/system.slice/nginx.service\n").unwrap();
        assert_eq!((lxd.runtime, lxd.id.as_str()), ("lxc", "web02"));
        // The LXC monitor runs on the host.
        assert_eq!(parse_cgroup("0::/lxc.monitor.web02\n"), None);
        let n = parse_cgroup("0::/machine.slice/systemd-nspawn@arch.service/payload\n").unwrap();
        assert_eq!((n.runtime, n.id.as_str()), ("nspawn", "arch"));
    }

    #[test]
    fn host_processes_are_not_containers() {
        for host in [
            "0::/user.slice/user-1000.slice/session-2.scope\n",
            "0::/init.scope\n",
            "4:memory:/process_api/01a25d2a/claude-code-bash\n0::/\n",
            "0::/system.slice/docker.service\n",
        ] {
            assert_eq!(parse_cgroup(host), None, "{host}");
        }
    }

    #[test]
    fn api_response_maps_ids_to_names() {
        let resp = format!(
            "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n[{{\"Id\":\"{ID}\",\"Names\":[\"/web\"]}},{{\"Id\":\"abc\",\"Names\":[\"/db\"]}}]\n"
        );
        let m = parse_containers_response(&resp);
        assert_eq!(m.get(ID).map(String::as_str), Some("web"));
        assert_eq!(m.len(), 2);
        assert!(parse_containers_response("HTTP/1.0 500\r\n\r\noops").is_empty());
    }
}
