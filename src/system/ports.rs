//! Listening sockets per process ("what is on :3000?").
//!
//! Platform code (`platform::listening_ports`) returns a map from PID to
//! the ports it listens on. This module holds the shared types and the
//! pure parser for Linux's `/proc/net/{tcp,udp}{,6}` tables, which is kept
//! here so it can be unit-tested on any platform.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use schemars::JsonSchema;
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Tcp,
    Udp,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
pub struct ListenPort {
    pub port: u16,
    pub protocol: Protocol,
    /// Local address the socket is bound to ("0.0.0.0", "::", "127.0.0.1").
    pub address: String,
}

impl ListenPort {
    /// "tcp :3000" or "tcp 127.0.0.1:3000".
    pub fn short(&self) -> String {
        let proto = match self.protocol {
            Protocol::Tcp => "tcp",
            Protocol::Udp => "udp",
        };
        match self.address.as_str() {
            "0.0.0.0" | "::" | "*" => format!("{proto} :{}", self.port),
            a if a.contains(':') => format!("{proto} [{a}]:{}", self.port),
            a => format!("{proto} {a}:{}", self.port),
        }
    }
}

/// Sort and drop duplicates (the same port on v4 and v6 stays as two
/// entries only if the addresses differ).
pub fn normalize(ports: &mut Vec<ListenPort>) {
    ports.sort();
    ports.dedup();
}

#[allow(dead_code)] // only the Linux backend reads procfs
fn decode_addr(hex: &str) -> Option<IpAddr> {
    match hex.len() {
        8 => {
            let v = u32::from_str_radix(hex, 16).ok()?;
            Some(IpAddr::V4(Ipv4Addr::from(v.swap_bytes())))
        }
        32 => {
            // Four 32-bit words, each in host (little-endian) byte order.
            let mut bytes = [0u8; 16];
            for (i, chunk) in hex.as_bytes().chunks(8).enumerate() {
                let word = u32::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()?;
                bytes[i * 4..i * 4 + 4].copy_from_slice(&word.swap_bytes().to_be_bytes());
            }
            Some(IpAddr::V6(Ipv6Addr::from(bytes)))
        }
        _ => None,
    }
}

/// Parse one `/proc/net/{tcp,tcp6,udp,udp6}` table into (socket inode,
/// port). TCP sockets count when in LISTEN (0A); UDP sockets when bound
/// with no remote peer (state 07, remote port 0).
#[allow(dead_code)] // only the Linux backend reads procfs
pub fn parse_proc_net(text: &str, protocol: Protocol) -> Vec<(u64, ListenPort)> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 {
            continue;
        }
        let (Some((laddr, lport)), Some((_, rport))) = (f[1].split_once(':'), f[2].split_once(':'))
        else {
            continue;
        };
        let listening = match protocol {
            Protocol::Tcp => f[3] == "0A",
            Protocol::Udp => f[3] == "07" && rport == "0000",
        };
        if !listening {
            continue;
        }
        let (Ok(port), Some(addr), Ok(inode)) = (
            u16::from_str_radix(lport, 16),
            decode_addr(laddr),
            f[9].parse::<u64>(),
        ) else {
            continue;
        };
        if port == 0 || inode == 0 {
            continue;
        }
        out.push((
            inode,
            ListenPort {
                port,
                protocol,
                address: addr.to_string(),
            },
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:B13B 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 3202 1 0000000000000000 100 0 0 10 0
   1: 00000000:1435 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 4711 1 0000000000000000 100 0 0 10 0
   2: 0100007F:1435 0100007F:C350 01 00000000:00000000 00:00000000 00000000  1000        0 4800 1 0000000000000000 20 4 30 10 -1
";

    const TCP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000000000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 5150 1 0000000000000000 100 0 0 10 0
   1: 00000000000000000000000001000000:0050 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 5151 1 0000000000000000 100 0 0 10 0
";

    const UDP: &str = "   sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops
  100: 00000000:14E9 00000000:0000 07 00000000:00000000 00:00000000 00000000   107        0 6001 2 0000000000000000 0
  101: 0100007F:E3A1 0100007F:0035 01 00000000:00000000 00:00000000 00000000  1000        0 6002 2 0000000000000000 0
";

    #[test]
    fn tcp_listeners_only() {
        let got = parse_proc_net(TCP, Protocol::Tcp);
        assert_eq!(got.len(), 2, "established socket skipped: {got:?}");
        assert_eq!(got[0].0, 3202);
        assert_eq!(got[0].1.port, 0xB13B);
        assert_eq!(got[0].1.address, "127.0.0.1");
        assert_eq!(got[1].1.port, 5173);
        assert_eq!(got[1].1.address, "0.0.0.0");
        assert_eq!(got[1].1.short(), "tcp :5173");
    }

    #[test]
    fn tcp6_addresses_decode() {
        let got = parse_proc_net(TCP6, Protocol::Tcp);
        assert_eq!(got[0].1.port, 8080);
        assert_eq!(got[0].1.address, "::");
        assert_eq!(got[1].1.address, "::1");
        assert_eq!(got[1].1.short(), "tcp [::1]:80");
    }

    #[test]
    fn udp_bound_unconnected_only() {
        let got = parse_proc_net(UDP, Protocol::Udp);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1.port, 5353);
        assert_eq!(got[0].1.protocol, Protocol::Udp);
    }

    #[test]
    fn garbage_is_ignored() {
        assert!(parse_proc_net("header\nnot a row\n", Protocol::Tcp).is_empty());
    }
}
