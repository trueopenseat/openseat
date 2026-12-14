//! Sockets in the pod that listen on an address other than loopback (C62).
//!
//! The pod's network namespace is shared by both containers, and nothing in
//! a network policy stops a node, or a pod on the host network, from
//! reaching any port of a content pod. The agent's own port is protected by
//! the Hub's certificate; for every other socket the agent reads
//! `/proc/net/tcp`, `tcp6`, `udp` and `udp6` and reports each listening
//! socket that is not on loopback and is not its own port. The Hub then
//! ends the instance.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Listener {
    /// `tcp` or `udp`.
    pub proto: &'static str,
    pub address: String,
    pub port: u16,
}

fn word(s: &str) -> Option<[u8; 4]> {
    u32::from_str_radix(s, 16).ok().map(u32::to_ne_bytes)
}

/// The address of a `local_address` column's `ADDR:PORT`.
fn parse_addr(s: &str) -> Option<(IpAddr, u16)> {
    let (a, p) = s.split_once(':')?;
    let port = u16::from_str_radix(p, 16).ok()?;
    let ip = match a.len() {
        8 => IpAddr::V4(Ipv4Addr::from(word(a)?)),
        32 => {
            let mut b = [0u8; 16];
            for i in 0..4 {
                b[i * 4..i * 4 + 4].copy_from_slice(&word(&a[i * 8..i * 8 + 8])?);
            }
            IpAddr::V6(Ipv6Addr::from(b))
        }
        _ => return None,
    };
    Some((ip, port))
}

/// Whether an address is loopback, a v4-mapped loopback address included.
pub fn is_loopback(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => a.is_loopback(),
        IpAddr::V6(a) => a.is_loopback() || a.to_ipv4_mapped().is_some_and(|m| m.is_loopback()),
    }
}

/// The listening sockets of one `/proc/net` file. TCP: state `0A`
/// (LISTEN). UDP: state `07` (bound, not connected). Only the agent's own
/// listening socket, found by its inode, is left out: a workload that
/// binds the agent's port number on another protocol or address is
/// reported.
pub fn parse(text: &str, proto: &'static str, own_inode: Option<u64>) -> Vec<Listener> {
    let want = if proto == "tcp" { "0A" } else { "07" };
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 || cols[3] != want {
            continue;
        }
        let Some((ip, port)) = parse_addr(cols[1]) else {
            continue;
        };
        if is_loopback(&ip) {
            continue;
        }
        if proto == "tcp"
            && own_inode.is_some()
            && cols.get(9).and_then(|c| c.parse::<u64>().ok()) == own_inode
        {
            continue;
        }
        out.push(Listener {
            proto,
            address: ip.to_string(),
            port,
        });
    }
    out
}

/// Reads the four files. A file that cannot be read (no IPv6, say) is
/// skipped.
pub fn scan(own_inode: Option<u64>) -> Vec<Listener> {
    let mut all = Vec::new();
    for (file, proto) in [
        ("tcp", "tcp"),
        ("tcp6", "tcp"),
        ("udp", "udp"),
        ("udp6", "udp"),
    ] {
        if let Ok(t) = std::fs::read_to_string(format!("/proc/net/{file}")) {
            all.extend(parse(&t, proto, own_inode));
        }
    }
    all.sort();
    all.dedup();
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 1 1 0 100 0 0 10 0\n\
   1: 00000000:1D23 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 2 1 0 100 0 0 10 0\n\
   2: 0A00020F:2328 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 3 1 0 100 0 0 10 0\n\
   3: 0A00020F:C000 0A000210:01BB 01 00000000:00000000 00:00000000 00000000  1000 0 4 1 0 100 0 0 10 0\n";

    #[test]
    fn loopback_own_port_and_connections_are_not_reported() {
        // The wildcard listener is the agent's own, inode 2.
        let l = parse(TCP, "tcp", Some(2));
        assert_eq!(
            l,
            vec![Listener {
                proto: "tcp",
                address: Ipv4Addr::from(0x0A00020Fu32.to_ne_bytes()).to_string(),
                port: 0x2328
            }]
        );
        // Without it excluded, the wildcard listener shows.
        assert_eq!(parse(TCP, "tcp", None).len(), 2);
        // Another socket on the same port number is not the agent's.
        assert_eq!(parse(TCP, "tcp", Some(99)).len(), 2);
    }

    #[test]
    fn ipv6_and_mapped_loopback() {
        let t = "  sl  local_address rem_address st\n\
   0: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A x\n\
   1: 00000000000000000000000000000000:1F91 00000000000000000000000000000000:0000 0A x\n\
   2: 0000000000000000FFFF00000100007F:1F92 00000000000000000000000000000000:0000 0A x\n";
        let l = parse(t, "tcp", None);
        assert_eq!(l.len(), 1, "{l:?}");
        assert_eq!(l[0].address, "::");
        assert_eq!(l[0].port, 0x1F91);
    }

    #[test]
    fn udp_counts_bound_sockets_only() {
        let t = "  sl  local_address rem_address st\n\
   0: 00000000:0035 00000000:0000 07 x\n\
   1: 00000000:0036 0A000210:01BB 01 x\n";
        let l = parse(t, "udp", None);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].port, 0x35);
        // A UDP socket is never the agent's TCP socket, whatever its inode.
        assert_eq!(parse(t, "udp", Some(0)).len(), 1);
    }
}
