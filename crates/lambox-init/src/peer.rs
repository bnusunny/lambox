//! Who is on the other end of a connection to the daemon, and whether to serve it.
//!
//! The daemon has no token of its own. The platform's endpoint is the gate: reaching it needs
//! an auth token from `CreateMicrovmAuthToken`, which IAM controls. But processes inside the
//! guest can reach the daemon's port too, and the daemon runs as root, so it must not become
//! a way for an unprivileged process in the VM to act as root. Source addresses do not help:
//! platform traffic also arrives from `127.0.0.1` (`PLATFORM-FINDINGS.md`, T13).
//!
//! The kernel does tell them apart. For a loopback connection, `/proc/net/tcp` lists the
//! peer's socket with the uid that created it. Measured in a VM: the platform's side of each
//! connection is owned by a system uid (991, 994) that no process in this container runs as;
//! its proxy lives outside the container's PID namespace. A process in the container creates
//! its sockets with its own uid.
//!
//! Which process holds a socket cannot be used: in the MicroVM container even root lacks
//! `CAP_SYS_PTRACE` and cannot read other users' `/proc/<pid>/fd` (measured). Every process's
//! uids are world-readable in `/proc/<pid>/status`, so the rule is about uids:
//!
//! - serve a loopback peer whose socket belongs to root or to the daemon's own uid;
//! - refuse it when any process in this container runs as the socket's uid (real, effective,
//!   saved or file-system uid);
//! - otherwise serve it: the socket belongs to a uid foreign to this container, the
//!   platform's proxy.
//!
//! Anything else is refused: a peer that is not loopback, or a connection the tables do not
//! show. The daemon never does for a caller what the caller could not do itself.
//!
//! Limits, both failing closed or needing two cooperating unprivileged users: an image that
//! runs a process as the proxy's uid makes the daemon refuse the platform's own traffic (a
//! clear 403, not a silent pass); and a socket created by one unprivileged uid that then has
//! no process left, handed to a process of a second unprivileged uid, would be served.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketRow {
    pub local: SocketAddr,
    pub remote: SocketAddr,
    pub uid: u32,
    pub inode: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Deny(String),
}

/// A process running as some uid: its pid and name.
pub type Process = (u32, String);

fn hex_u32(text: &str) -> Option<u32> {
    u32::from_str_radix(text, 16).ok()
}

/// `0100007F:238C` (IPv4) or 32 hex digits and a port (IPv6). The kernel prints each 32-bit
/// word of the address in the machine's byte order.
fn parse_addr(text: &str) -> Option<SocketAddr> {
    let (addr, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let ip = match addr.len() {
        8 => IpAddr::V4(Ipv4Addr::from(hex_u32(addr)?.to_ne_bytes())),
        32 => {
            let mut bytes = [0u8; 16];
            for (i, chunk) in bytes.chunks_mut(4).enumerate() {
                chunk.copy_from_slice(&hex_u32(&addr[i * 8..i * 8 + 8])?.to_ne_bytes());
            }
            IpAddr::V6(Ipv6Addr::from(bytes))
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

/// Rows of `/proc/net/tcp` or `/proc/net/tcp6`. Malformed lines are skipped.
pub fn parse_table(text: &str) -> Vec<SocketRow> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 10 {
                return None;
            }
            Some(SocketRow {
                local: parse_addr(f[1])?,
                remote: parse_addr(f[2])?,
                uid: f[7].parse().ok()?,
                inode: f[9].parse().ok()?,
            })
        })
        .collect()
}

/// The four uids on a `Uid:` line of `/proc/<pid>/status`.
pub fn status_uids(status: &str) -> Vec<u32> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .map(|rest| {
            rest.split_whitespace()
                .filter_map(|u| u.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Decide about `peer`, a connection to the daemon's `port`. `running_as` finds a process
/// in this container running as a uid, if any.
pub fn decide(
    peer: SocketAddr,
    port: u16,
    own_uid: u32,
    rows: &[SocketRow],
    running_as: impl Fn(u32) -> Option<Process>,
) -> Verdict {
    if !peer.ip().is_loopback() {
        return Verdict::Deny(format!(
            "{} is not a loopback address; the daemon serves only through the platform's endpoint",
            peer.ip()
        ));
    }
    let Some(row) = rows
        .iter()
        .find(|r| r.local == peer && r.remote.port() == port && r.remote.ip().is_loopback())
    else {
        return Verdict::Deny(format!(
            "the connection from {peer} is not in /proc/net/tcp"
        ));
    };
    if row.uid == 0 || row.uid == own_uid {
        return Verdict::Allow;
    }
    match running_as(row.uid) {
        Some((pid, name)) => Verdict::Deny(format!(
            "the connection belongs to uid {}, which a process in this guest runs as (pid {pid}, {name})",
            row.uid
        )),
        None => Verdict::Allow,
    }
}

/// A process in this PID namespace running as `uid` (any of its four uids), from
/// `/proc/<pid>/status`, which every user can read.
pub fn find_process_with_uid(uid: u32) -> Option<Process> {
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        if status_uids(&status).contains(&uid) {
            let comm = status
                .lines()
                .find_map(|l| l.strip_prefix("Name:"))
                .unwrap_or("")
                .trim()
                .to_string();
            return Some((pid, comm));
        }
    }
    None
}

fn tables() -> Vec<SocketRow> {
    let mut rows = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        if let Ok(text) = std::fs::read_to_string(table) {
            rows.extend(parse_table(&text));
        }
    }
    rows
}

/// The kernel's row for a loopback connection from `peer` to this host's `port`.
pub fn socket_of(peer: SocketAddr, port: u16) -> Option<SocketRow> {
    tables()
        .into_iter()
        .find(|r| r.local == peer && r.remote.port() == port && r.remote.ip().is_loopback())
}

/// The pid of a process that holds the socket with `inode`. Reading other users' fd links
/// needs `CAP_SYS_PTRACE`, which root has in a privileged image (sessions exist only there).
pub fn pid_holding(inode: u64) -> Option<u32> {
    let target = format!("socket:[{inode}]");
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if std::fs::read_link(fd.path()).is_ok_and(|l| l.as_os_str() == target.as_str()) {
                return Some(pid);
            }
        }
    }
    None
}

/// The cgroup v2 path of `pid`, as this daemon sees it (`0::/lambox/s-1` gives `/lambox/s-1`).
pub fn cgroup_of(pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .map(str::to_string)
}

/// Check a live connection against the kernel's tables.
pub fn check(peer: SocketAddr, port: u16) -> Verdict {
    let rows = tables();
    decide(
        peer,
        port,
        rustix::process::geteuid().as_raw(),
        &rows,
        find_process_with_uid,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // Lines from a MicroVM (2026-12-10, PLATFORM-FINDINGS.md): the daemon's listener, a
    // platform connection (uid 994, which no process in the container runs as) and the
    // daemon's side of it, plus in-guest connections from uid 65534 and from root.
    const TABLE: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:238C 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 2788 1 0000000000000000 100 0 0 10 0
   1: 0100007F:D492 0100007F:238C 01 00000000:00000000 00:00000000 00000000   994        0 3317 1 0000000000000000 20 4 30 10 -1
   2: 0100007F:238C 0100007F:D492 01 00000000:00000000 00:00000000 00000000     0        0 3318 1 0000000000000000 20 4 30 10 -1
   3: 0100007F:9C40 0100007F:238C 01 00000000:00000000 00:00000000 00000000 65534        0 4001 1 0000000000000000 20 4 30 10 -1
   4: 0100007F:9C41 0100007F:238C 01 00000000:00000000 00:00000000 00000000     0        0 4002 1 0000000000000000 20 4 30 10 -1
";

    fn peer(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    /// The container: lambox-init as root and a probe as nobody.
    fn container(uid: u32) -> Option<Process> {
        match uid {
            0 => Some((1, "lambox-init".into())),
            65534 => Some((14, "lambox-probe".into())),
            _ => None,
        }
    }

    #[test]
    fn rows_parse_with_native_byte_order_addresses() {
        let rows = parse_table(TABLE);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[1].local, peer(0xD492));
        assert_eq!(rows[1].remote, peer(9100));
        assert_eq!((rows[1].uid, rows[1].inode), (994, 3317));
        let v6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 5 1";
        assert_eq!(
            parse_table(v6)[0].local,
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 8080)
        );
    }

    #[test]
    fn status_lines_give_all_four_uids() {
        let status = "Name:\tlbx-probe\nState:\tS (sleeping)\nUid:\t65534\t65534\t65534\t65534\nGid:\t65534\t65534\t65534\t65534\n";
        assert_eq!(status_uids(status), [65534; 4]);
        assert_eq!(status_uids("Uid:\t1000\t0\t0\t1000\n"), [1000, 0, 0, 1000]);
        assert!(status_uids("Name:\tx\n").is_empty());
    }

    #[test]
    fn the_platforms_connections_are_served() {
        assert_eq!(
            decide(peer(0xD492), 9100, 0, &parse_table(TABLE), container),
            Verdict::Allow
        );
    }

    #[test]
    fn root_and_the_daemons_own_user_are_served() {
        let rows = parse_table(TABLE);
        assert_eq!(
            decide(peer(0x9C41), 9100, 0, &rows, container),
            Verdict::Allow
        );
        // A daemon running as 65534 serves its own uid (the local tests run this way).
        assert_eq!(
            decide(peer(0x9C40), 9100, 65534, &rows, container),
            Verdict::Allow
        );
    }

    #[test]
    fn an_unprivileged_process_in_the_guest_is_refused() {
        match decide(peer(0x9C40), 9100, 0, &parse_table(TABLE), container) {
            Verdict::Deny(why) => {
                assert!(why.contains("uid 65534") && why.contains("pid 14"), "{why}")
            }
            Verdict::Allow => panic!("an unprivileged guest process was served"),
        }
    }

    #[test]
    fn a_container_process_with_the_proxys_uid_blocks_the_platform_and_fails_closed() {
        let with_994 = |uid: u32| {
            (uid == 994)
                .then(|| (30, "svc".to_string()))
                .or_else(|| container(uid))
        };
        assert!(matches!(
            decide(peer(0xD492), 9100, 0, &parse_table(TABLE), with_994),
            Verdict::Deny(_)
        ));
    }

    #[test]
    fn what_cannot_be_checked_is_refused() {
        let rows = parse_table(TABLE);
        assert!(matches!(
            decide(
                SocketAddr::from(([10, 0, 0, 5], 5000)),
                9100,
                0,
                &rows,
                container
            ),
            Verdict::Deny(_)
        ));
        assert!(matches!(
            decide(peer(1234), 9100, 0, &rows, container),
            Verdict::Deny(_)
        ));
    }

    #[test]
    fn a_live_connection_from_this_process_is_found_and_served() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (_server_side, peer_addr) = listener.accept().unwrap();
        assert_eq!(peer_addr, client.local_addr().unwrap());
        assert_eq!(check(peer_addr, port), Verdict::Allow);
    }

    #[test]
    fn a_live_connection_is_traced_to_this_process_and_its_cgroup() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (_server_side, peer_addr) = listener.accept().unwrap();
        let row = socket_of(peer_addr, port).expect("the client's row");
        assert_eq!(row.uid, rustix::process::geteuid().as_raw());
        assert_eq!(pid_holding(row.inode), Some(std::process::id()));
        // cgroup v2 hosts give a path; a v1-only host gives none.
        if let Some(cg) = cgroup_of(std::process::id()) {
            assert!(cg.starts_with('/'), "{cg}");
        }
        drop(client);
    }

    #[test]
    fn this_process_is_found_by_its_uid() {
        let own = rustix::process::geteuid().as_raw();
        let found = find_process_with_uid(own).expect("this test process runs as its own uid");
        assert!(found.0 > 0);
    }
}
