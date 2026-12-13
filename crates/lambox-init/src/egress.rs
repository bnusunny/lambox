//! Allow-list egress for sessions (`egress: allow`, `docs/design/CREDENTIAL-BROKER.md` §7, §16).
//!
//! The session's fence (`lambox_bpf::attach_allow`) lets IPv4 connects and sends through only to
//! loopback and to what the session's map has, and sends every DNS query, to any address, to
//! the session's resolver here, on 127.0.0.1. The resolver answers only for allowed names. For
//! an `A` query it asks the guest's resolver and, before answering, adds the addresses it got
//! to the map, with the rule's port when it has one. Other query types for allowed names get
//! an empty answer (so no AAAA: the fence is IPv4 only), and other names `NXDOMAIN`.
//!
//! An address learned from DNS stays in the map for the record's TTL (at least a minute) plus
//! [`GRACE`], renewed by every answer that has it, then a sweep removes it: new connections to
//! it are refused until a lookup allows it again, and connections already open are not cut.
//! Addresses from the allow list itself never expire. Link-local and `0.0.0.0/8` answers are
//! never added, so an allowed name that resolves to the metadata service does not open it.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lambox_proto::{Egress, SessionSpec};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::task::AbortHandle;

/// Allow-list entries at most.
pub const RULES_MAX: usize = 256;
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(4);
/// How long past its TTL a learned address stays allowed: clients cache answers for a while
/// (the JVM for 30 s by default) and connect late.
pub const GRACE: Duration = Duration::from_secs(120);
/// The shortest TTL honoured, so a TTL of 0 does not expire an address before it is used.
pub const TTL_FLOOR: u32 = 60;
const SWEEP_EVERY: Duration = Duration::from_secs(15);

/// How long an answer with `ttl` keeps its address allowed.
pub fn hold(ttl: u32) -> Duration {
    Duration::from_secs(u64::from(ttl.max(TTL_FLOOR))) + GRACE
}

/// An address the map allows, with the port it allows (`None`: any).
type Learned = (Ipv4Addr, Option<u16>);

/// The learned addresses whose time is up at `now`.
pub fn expired(table: &HashMap<Learned, Instant>, now: Instant) -> Vec<Learned> {
    table
        .iter()
        .filter(|(_, until)| **until <= now)
        .map(|(k, _)| *k)
        .collect()
}
const METADATA: Ipv4Addr = Ipv4Addr::new(169, 254, 169, 254);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rule {
    /// A host name, or with `wildcard` its subdomains (not the name itself).
    Name {
        name: String,
        wildcard: bool,
        port: Option<u16>,
    },
    Net {
        network: Ipv4Addr,
        prefix: u8,
        port: Option<u16>,
    },
}

fn valid_name(name: &str) -> bool {
    name.len() <= 253
        && name.contains('.')
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

fn contains(network: Ipv4Addr, prefix: u8, addr: Ipv4Addr) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    };
    u32::from(network) & mask == u32::from(addr) & mask
}

/// Parse one allow-list entry.
pub fn parse_rule(text: &str) -> Result<Rule, String> {
    let lower = text.trim().to_ascii_lowercase();
    let (body, port) = match lower.rsplit_once(':') {
        Some((body, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            let port: u16 = p.parse().map_err(|_| format!("{text:?}: bad port"))?;
            if port == 0 {
                return Err(format!("{text:?}: port 0"));
            }
            (body.to_string(), Some(port))
        }
        Some(_) => {
            return Err(format!(
                "{text:?}: IPv6 is not supported; use IPv4 or a name"
            ));
        }
        None => (lower.clone(), None),
    };
    let (addr, prefix) = match body.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (body.as_str(), None),
    };
    if let Ok(network) = addr.parse::<Ipv4Addr>() {
        let prefix: u8 = match prefix {
            Some(p) => p
                .parse()
                .ok()
                .filter(|p| *p <= 32)
                .ok_or_else(|| format!("{text:?}: a prefix is 0 to 32"))?,
            None => 32,
        };
        if port.is_some() && prefix != 32 {
            return Err(format!(
                "{text:?}: a port needs a single address, not a network"
            ));
        }
        if contains(network, prefix, METADATA) {
            return Err(format!("{text:?} covers the metadata service"));
        }
        let mask = if prefix == 0 {
            0
        } else {
            u32::MAX << (32 - u32::from(prefix))
        };
        let network = Ipv4Addr::from(u32::from(network) & mask);
        return Ok(Rule::Net {
            network,
            prefix,
            port,
        });
    }
    if prefix.is_some() {
        return Err(format!("{text:?}: a network needs an IPv4 address"));
    }
    let (name, wildcard) = match body.strip_prefix("*.") {
        Some(rest) => (rest.to_string(), true),
        None => (body.clone(), false),
    };
    if !valid_name(&name) {
        return Err(format!(
            "{text:?} is not a host name, *.name, or IPv4 address or network"
        ));
    }
    Ok(Rule::Name {
        name,
        wildcard,
        port,
    })
}

/// Check a spec's egress settings and parse its allow list, before anything is created.
pub fn rules_of(spec: &SessionSpec) -> Result<Vec<Rule>, String> {
    if spec.egress != Egress::Allow {
        if !spec.allow.is_empty() {
            return Err("allow needs egress: allow".into());
        }
        return Ok(Vec::new());
    }
    if spec.allow.len() > RULES_MAX {
        return Err(format!("at most {RULES_MAX} allow entries"));
    }
    spec.allow.iter().map(|r| parse_rule(r)).collect()
}

/// The ports an allowed name may be reached on: `None` in the set means any port. Empty when
/// the name is not allowed.
pub fn ports_for(rules: &[Rule], name: &str) -> BTreeSet<Option<u16>> {
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    rules
        .iter()
        .filter_map(|r| match r {
            Rule::Name {
                name: n,
                wildcard: false,
                port,
            } if *n == name => Some(*port),
            Rule::Name {
                name: n,
                wildcard: true,
                port,
            } if name.len() > n.len() && name.ends_with(&format!(".{n}")) => Some(*port),
            _ => None,
        })
        .collect()
}

/// Whether a DNS answer's address may go in the map.
fn addable(addr: Ipv4Addr) -> bool {
    !(addr.is_link_local() || addr.octets()[0] == 0 || addr.is_broadcast() || addr.is_multicast())
}

// ------------------------------------------------------------------------------- DNS

const TYPE_A: u16 = 1;
const RCODE_NXDOMAIN: u8 = 3;
const RCODE_SERVFAIL: u8 = 2;
const RCODE_FORMERR: u8 = 1;

/// A query's name (lower case, no trailing dot) and type, and where its question ends.
#[derive(Debug, PartialEq, Eq)]
pub struct Question {
    pub name: String,
    pub qtype: u16,
    end: usize,
}

/// Read a (possibly compressed) name at `at`. Returns it and the offset after it in place.
fn read_name(msg: &[u8], mut at: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut end = None;
    for _ in 0..128 {
        let len = *msg.get(at)? as usize;
        if len & 0xc0 == 0xc0 {
            let ptr = ((len & 0x3f) << 8) | *msg.get(at + 1)? as usize;
            end.get_or_insert(at + 2);
            at = ptr;
            continue;
        }
        if len == 0 {
            return Some((labels.join("."), end.unwrap_or(at + 1)));
        }
        let label = msg.get(at + 1..at + 1 + len)?;
        labels.push(String::from_utf8_lossy(label).to_ascii_lowercase());
        at += 1 + len;
    }
    None
}

fn u16_at(msg: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*msg.get(at)?, *msg.get(at + 1)?]))
}

/// The one question of a standard query.
pub fn question(msg: &[u8]) -> Option<Question> {
    if msg.len() < 12 || msg[2] & 0x80 != 0 || (msg[2] >> 3) & 0x0f != 0 || u16_at(msg, 4)? != 1 {
        return None;
    }
    let (name, at) = read_name(msg, 12)?;
    let qtype = u16_at(msg, at)?;
    u16_at(msg, at + 2)?;
    Some(Question {
        name,
        qtype,
        end: at + 4,
    })
}

/// A reply to `query` with no answers: the header and the question, with `rcode`.
pub fn empty_reply(query: &[u8], end: usize, rcode: u8) -> Vec<u8> {
    let end = end.min(query.len()).max(12.min(query.len()));
    let mut out = query[..end].to_vec();
    if out.len() < 12 {
        out.resize(12, 0);
    }
    out[2] = 0x80 | (query.get(2).copied().unwrap_or(0) & 0x01); // QR, keep RD
    out[3] = 0x80 | rcode; // RA
    let qd: u16 = if end > 12 { 1 } else { 0 };
    out[4..6].copy_from_slice(&qd.to_be_bytes());
    out[6..12].fill(0);
    out
}

/// The `A` addresses in a response's answer section, with their TTLs.
pub fn a_records(msg: &[u8]) -> Option<Vec<(Ipv4Addr, u32)>> {
    let qd = u16_at(msg, 4)?;
    let an = u16_at(msg, 6)?;
    let mut at = 12;
    for _ in 0..qd {
        at = read_name(msg, at)?.1 + 4;
    }
    let mut out = Vec::new();
    for _ in 0..an {
        at = read_name(msg, at)?.1;
        let rtype = u16_at(msg, at)?;
        let ttl = u32::from(u16_at(msg, at + 4)?) << 16 | u32::from(u16_at(msg, at + 6)?);
        let rdlen = u16_at(msg, at + 8)? as usize;
        let rdata = msg.get(at + 10..at + 10 + rdlen)?;
        if rtype == TYPE_A && rdlen == 4 {
            out.push((Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]), ttl));
        }
        at += 10 + rdlen;
    }
    Some(out)
}

/// The guest's resolver: the first IPv4 `nameserver` in `/etc/resolv.conf`.
fn upstream() -> SocketAddr {
    std::fs::read_to_string("/etc/resolv.conf")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|l| {
                l.strip_prefix("nameserver")
                    .and_then(|a| a.trim().parse::<Ipv4Addr>().ok())
            })
        })
        .map(|a| SocketAddr::from((a, 53)))
        .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 2], 53)))
}

struct Resolver {
    session: String,
    rules: Vec<Rule>,
    map: lambox_bpf::AllowMap,
    upstream: SocketAddr,
    /// Addresses learned from DNS, and until when each stays allowed.
    learned: Mutex<HashMap<Learned, Instant>>,
    /// Single addresses the allow list names, which never expire.
    fixed: HashSet<Learned>,
}

impl Resolver {
    async fn forward(&self, query: &[u8]) -> Option<Vec<u8>> {
        let sock = UdpSocket::bind("0.0.0.0:0").await.ok()?;
        sock.send_to(query, self.upstream).await.ok()?;
        let mut buf = vec![0u8; 4096];
        loop {
            let (n, from) = tokio::time::timeout(UPSTREAM_TIMEOUT, sock.recv_from(&mut buf))
                .await
                .ok()?
                .ok()?;
            if from == self.upstream && n >= 2 && buf[..2] == query[..2] {
                buf.truncate(n);
                return Some(buf);
            }
        }
    }

    async fn answer(&self, query: &[u8]) -> Vec<u8> {
        let Some(q) = question(query) else {
            return empty_reply(query, 12, RCODE_FORMERR);
        };
        let ports = ports_for(&self.rules, &q.name);
        if ports.is_empty() {
            eprintln!(
                "lambox-init: session {} egress refused: {} is not allowed",
                self.session, q.name
            );
            return empty_reply(query, q.end, RCODE_NXDOMAIN);
        }
        if q.qtype != TYPE_A {
            return empty_reply(query, q.end, 0);
        }
        let Some(reply) = self.forward(query).await else {
            return empty_reply(query, q.end, RCODE_SERVFAIL);
        };
        for (addr, ttl) in a_records(&reply).unwrap_or_default() {
            if !addable(addr) {
                eprintln!(
                    "lambox-init: session {} egress refused: {} resolved to {addr}, which is never allowed",
                    self.session, q.name
                );
                continue;
            }
            for port in &ports {
                self.learn(addr, *port, ttl);
            }
        }
        reply
    }
}

impl Resolver {
    /// Allow `addr` (on `port`) until `hold(ttl)` from now, or longer if it already was.
    fn learn(&self, addr: Ipv4Addr, port: Option<u16>, ttl: u32) {
        let key = (addr, port);
        if self.fixed.contains(&key) || self.fixed.contains(&(addr, None)) {
            return;
        }
        let until = Instant::now() + hold(ttl);
        let mut learned = self.learned.lock().expect("egress table lock");
        let entry = learned.entry(key).or_insert(until);
        *entry = (*entry).max(until);
        if let Err(e) = self.map.allow(addr, 32, port) {
            eprintln!(
                "lambox-init: session {} egress: cannot allow {addr}: {e}",
                self.session
            );
        }
    }

    /// Remove the addresses whose time is up. The lock is held across the removal, so an
    /// answer that renews an address cannot be undone by a sweep that saw it expired.
    fn sweep(&self) {
        let mut learned = self.learned.lock().expect("egress table lock");
        let gone = expired(&learned, Instant::now());
        for key in &gone {
            if let Err(e) = self.map.remove(key.0, 32, key.1) {
                eprintln!(
                    "lambox-init: session {} egress: cannot remove {}: {e}",
                    self.session, key.0
                );
                continue;
            }
            learned.remove(key);
        }
        if !gone.is_empty() {
            eprintln!(
                "lambox-init: session {} egress: {} learned address(es) expired, {} remain",
                self.session,
                gone.len(),
                learned.len()
            );
        }
    }
}

/// A session's resolver and map. Dropping it stops the resolver; the fence keeps the map.
pub struct Guard {
    pub port: u16,
    resolver: Arc<Resolver>,
    tasks: Vec<AbortHandle>,
}

impl Guard {
    pub fn map(&self) -> &lambox_bpf::AllowMap {
        &self.resolver.map
    }

    /// Stop the resolver: the session's names stop resolving.
    pub fn stop(&self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Bind UDP and TCP on the same free loopback port.
fn bind_pair() -> std::io::Result<(std::net::UdpSocket, std::net::TcpListener)> {
    let mut last = None;
    for _ in 0..16 {
        let udp = std::net::UdpSocket::bind("127.0.0.1:0")?;
        let port = udp.local_addr()?.port();
        match std::net::TcpListener::bind(("127.0.0.1", port)) {
            Ok(tcp) => return Ok((udp, tcp)),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no free port")))
}

/// Create the session's map with its address rules, and start its resolver. Needs the runtime.
pub fn start(session: &str, rules: &[Rule]) -> Result<Guard, String> {
    let map = lambox_bpf::AllowMap::new()
        .map_err(|e| format!("cannot create the allow-list map: {e}"))?;
    for rule in rules {
        if let Rule::Net {
            network,
            prefix,
            port,
        } = rule
        {
            map.allow(*network, *prefix, *port)
                .map_err(|e| format!("cannot allow {network}/{prefix}: {e}"))?;
        }
    }
    let (udp, tcp) = bind_pair().map_err(|e| format!("cannot open the session's resolver: {e}"))?;
    let port = udp.local_addr().map_err(|e| e.to_string())?.port();
    udp.set_nonblocking(true).map_err(|e| e.to_string())?;
    tcp.set_nonblocking(true).map_err(|e| e.to_string())?;
    let udp = UdpSocket::from_std(udp).map_err(|e| e.to_string())?;
    let tcp = TcpListener::from_std(tcp).map_err(|e| e.to_string())?;
    let fixed = rules
        .iter()
        .filter_map(|r| match r {
            Rule::Net {
                network,
                prefix: 32,
                port,
            } => Some((*network, *port)),
            _ => None,
        })
        .collect();
    let resolver = Arc::new(Resolver {
        session: session.to_string(),
        rules: rules.to_vec(),
        map,
        upstream: upstream(),
        learned: Mutex::new(HashMap::new()),
        fixed,
    });
    let r = resolver.clone();
    let sweep_task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP_EVERY);
        loop {
            tick.tick().await;
            r.sweep();
        }
    });

    let r = resolver.clone();
    let udp = Arc::new(udp);
    let udp_task = tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        loop {
            let Ok((n, from)) = udp.recv_from(&mut buf).await else {
                continue;
            };
            let query = buf[..n].to_vec();
            let (r, udp) = (r.clone(), udp.clone());
            tokio::spawn(async move {
                let reply = r.answer(&query).await;
                let _ = udp.send_to(&reply, from).await;
            });
        }
    });
    let r = resolver.clone();
    let tcp_task = tokio::spawn(async move {
        loop {
            let Ok((mut conn, _)) = tcp.accept().await else {
                continue;
            };
            let r = r.clone();
            tokio::spawn(async move {
                loop {
                    let mut len = [0u8; 2];
                    if conn.read_exact(&mut len).await.is_err() {
                        return;
                    }
                    let mut query = vec![0u8; u16::from_be_bytes(len) as usize];
                    if conn.read_exact(&mut query).await.is_err() {
                        return;
                    }
                    let reply = r.answer(&query).await;
                    let mut out = (reply.len() as u16).to_be_bytes().to_vec();
                    out.extend(reply);
                    if conn.write_all(&out).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    eprintln!(
        "lambox-init: session {session} egress allow list ({} entries), resolver on 127.0.0.1:{port}",
        rules.len()
    );
    Ok(Guard {
        port,
        resolver,
        tasks: vec![
            udp_task.abort_handle(),
            tcp_task.abort_handle(),
            sweep_task.abort_handle(),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(n: &str, wildcard: bool, port: Option<u16>) -> Rule {
        Rule::Name {
            name: n.into(),
            wildcard,
            port,
        }
    }

    #[test]
    fn rules_parse() {
        assert_eq!(
            parse_rule("GitHub.com").unwrap(),
            name("github.com", false, None)
        );
        assert_eq!(
            parse_rule("*.amazonaws.com:443").unwrap(),
            name("amazonaws.com", true, Some(443))
        );
        assert_eq!(
            parse_rule("10.1.2.3/16").unwrap(),
            Rule::Net {
                network: Ipv4Addr::new(10, 1, 0, 0),
                prefix: 16,
                port: None
            }
        );
        assert_eq!(
            parse_rule("52.1.2.3:5432").unwrap(),
            Rule::Net {
                network: Ipv4Addr::new(52, 1, 2, 3),
                prefix: 32,
                port: Some(5432)
            }
        );
        for bad in [
            "169.254.169.254",
            "169.254.0.0/16",
            "0.0.0.0/0",
            "10.0.0.0/8:443",
            "localhost",
            "a..b",
            "*.",
            "github.com:0",
            "github.com:99999",
            "::1",
            "[2600::1]:443",
            "github.com/24",
            "1.2.3.4/33",
            "ex ample.com",
        ] {
            assert!(parse_rule(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn names_match_exactly_or_as_subdomains() {
        let rules = [
            name("github.com", false, None),
            name("amazonaws.com", true, Some(443)),
            name("api.github.com", false, Some(443)),
        ];
        assert_eq!(ports_for(&rules, "GitHub.com."), BTreeSet::from([None]));
        assert_eq!(
            ports_for(&rules, "bedrock-runtime.us-west-2.amazonaws.com"),
            BTreeSet::from([Some(443)])
        );
        assert!(
            ports_for(&rules, "amazonaws.com").is_empty(),
            "a wildcard is not the name itself"
        );
        assert!(ports_for(&rules, "evilamazonaws.com").is_empty());
        assert!(ports_for(&rules, "codeload.github.com").is_empty());
        assert_eq!(
            ports_for(&rules, "api.github.com"),
            BTreeSet::from([Some(443)])
        );
    }

    #[test]
    fn specs_are_checked() {
        let mut spec: SessionSpec =
            serde_json::from_value(serde_json::json!({"user": "agent", "allow": ["github.com"]}))
                .unwrap();
        assert!(rules_of(&spec).is_err(), "allow without egress: allow");
        spec.egress = Egress::Allow;
        assert_eq!(rules_of(&spec).unwrap().len(), 1);
        spec.allow = vec!["169.254.169.254".into()];
        assert!(rules_of(&spec).is_err());
    }

    /// A query for `name` with type `qtype`, as a resolver sends it.
    fn query(name: &str, qtype: u16) -> Vec<u8> {
        let mut q = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            q.push(label.len() as u8);
            q.extend(label.as_bytes());
        }
        q.push(0);
        q.extend(qtype.to_be_bytes());
        q.extend(1u16.to_be_bytes());
        q
    }

    #[test]
    fn questions_parse_and_refusals_echo_them() {
        let q = query("Api.GitHub.com", 1);
        let parsed = question(&q).unwrap();
        assert_eq!(
            (parsed.name.as_str(), parsed.qtype, parsed.end),
            ("api.github.com", 1, q.len())
        );
        let r = empty_reply(&q, parsed.end, RCODE_NXDOMAIN);
        assert_eq!(&r[..2], &[0x12, 0x34]);
        assert_eq!(r[2] & 0x80, 0x80, "a response");
        assert_eq!(r[2] & 0x01, 0x01, "recursion desired kept");
        assert_eq!(r[3] & 0x0f, RCODE_NXDOMAIN);
        assert_eq!(u16_at(&r, 4), Some(1));
        assert_eq!(u16_at(&r, 6), Some(0));
        assert_eq!(&r[12..], &q[12..]);
        let mut response = q.clone();
        response[2] |= 0x80;
        assert!(question(&response).is_none(), "a response is not a query");
        assert!(question(&q[..10]).is_none());
        assert_eq!(empty_reply(&q[..5], 12, RCODE_FORMERR).len(), 12);
    }

    #[test]
    fn a_records_are_read_through_cnames_and_compression() {
        let mut r = query("www.example.com", 1);
        r[2] = 0x81;
        r[3] = 0x80;
        r[6..8].copy_from_slice(&2u16.to_be_bytes());
        // CNAME www.example.com -> e.example.com (compressed), then A e.example.com.
        r.extend([0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 4, 1, b'e', 0xc0, 16]);
        let cname_target = r.len() - 4;
        r.extend([
            0xc0,
            cname_target as u8,
            0,
            1,
            0,
            1,
            0,
            0,
            0,
            60,
            0,
            4,
            93,
            184,
            216,
            34,
        ]);
        assert_eq!(
            a_records(&r),
            Some(vec![(Ipv4Addr::new(93, 184, 216, 34), 60)])
        );
        assert_eq!(read_name(&r, cname_target).unwrap().0, "e.example.com");
        assert!(a_records(&r[..r.len() - 2]).is_none(), "truncated");
        let mut looping = query("a.b", 1);
        looping.extend([0xc0, looping.len() as u8]);
        assert!(read_name(&looping, looping.len() - 2).is_none());
    }

    #[test]
    fn learned_addresses_expire_after_their_ttl_and_the_grace() {
        assert_eq!(
            hold(0),
            Duration::from_secs(60) + GRACE,
            "a TTL of 0 gets the floor"
        );
        assert_eq!(hold(300), Duration::from_secs(300) + GRACE);
        let now = Instant::now();
        let a = (Ipv4Addr::new(140, 82, 112, 3), None);
        let b = (Ipv4Addr::new(52, 1, 2, 3), Some(443));
        let table = HashMap::from([(a, now + hold(60)), (b, now + hold(3600))]);
        assert!(expired(&table, now).is_empty());
        assert_eq!(expired(&table, now + hold(60)), vec![a]);
        let mut both = expired(&table, now + hold(3600));
        both.sort();
        assert_eq!(both, {
            let mut v = vec![a, b];
            v.sort();
            v
        });
    }

    #[test]
    fn link_local_answers_are_never_added() {
        assert!(!addable(METADATA));
        assert!(!addable(Ipv4Addr::new(0, 0, 0, 0)));
        assert!(addable(Ipv4Addr::new(140, 82, 112, 3)));
    }
}
