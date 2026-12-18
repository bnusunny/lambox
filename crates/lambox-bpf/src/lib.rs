//! cgroup BPF fences for `lambox-init` sessions (`docs/design/CREDENTIAL-BROKER.md` §5).
//!
//! A fence is a set of `cgroup/sock_addr` programs attached to one cgroup. They decide, for
//! every TCP connect and UDP send by a process in that cgroup, whether the destination is
//! allowed: the kernel refuses a denied call with `EPERM` before any packet leaves. The guest
//! kernel has no BTF and no JIT, and the image has no BPF toolchain, so the programs are a few
//! hand-assembled instructions loaded with raw `bpf(2)` calls.
//!
//! This is the only crate in the workspace with `unsafe` code: one block per system call,
//! each on a `#[repr(C)]` attribute struct that outlives the call.

use std::ffi::c_long;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

// ------------------------------------------------------------------------- instructions

/// One BPF instruction (`struct bpf_insn`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    code: u8,
    /// Destination register in the low four bits, source in the high four.
    regs: u8,
    off: i16,
    imm: i32,
}

const LDX_MEM_W: u8 = 0x61; // BPF_LDX | BPF_MEM | BPF_W
const MOV64_K: u8 = 0xb7; // BPF_ALU64 | BPF_MOV | BPF_K
const AND32_K: u8 = 0x54; // BPF_ALU | BPF_AND | BPF_K
const JA: u8 = 0x05; // BPF_JMP | BPF_JA
const JEQ32_K: u8 = 0x16; // BPF_JMP32 | BPF_JEQ | BPF_K
const JNE32_K: u8 = 0x56; // BPF_JMP32 | BPF_JNE | BPF_K
const EXIT: u8 = 0x95; // BPF_JMP | BPF_EXIT

const fn insn(code: u8, dst: u8, src: u8, off: i16, imm: i32) -> Insn {
    Insn {
        code,
        regs: dst | (src << 4),
        off,
        imm,
    }
}

/// `dst = *(u32 *)(src + off)`.
const fn ldx_w(dst: u8, src: u8, off: i16) -> Insn {
    insn(LDX_MEM_W, dst, src, off, 0)
}
const fn mov(dst: u8, imm: i32) -> Insn {
    insn(MOV64_K, dst, 0, 0, imm)
}
const fn and32(dst: u8, imm: i32) -> Insn {
    insn(AND32_K, dst, 0, 0, imm)
}
const fn ja(off: i16) -> Insn {
    insn(JA, 0, 0, off, 0)
}
/// Jump `off` instructions ahead when the low 32 bits of `dst` equal `imm`.
const fn jeq32(dst: u8, imm: i32, off: i16) -> Insn {
    insn(JEQ32_K, dst, 0, off, imm)
}
const fn jne32(dst: u8, imm: i32, off: i16) -> Insn {
    insn(JNE32_K, dst, 0, off, imm)
}
const fn exit() -> Insn {
    insn(EXIT, 0, 0, 0, 0)
}

const MOV64_X: u8 = 0xbf; // BPF_ALU64 | BPF_MOV | BPF_X
const ADD64_K: u8 = 0x07; // BPF_ALU64 | BPF_ADD | BPF_K
const STX_MEM_W: u8 = 0x63; // BPF_STX | BPF_MEM | BPF_W
const ST_MEM_W: u8 = 0x62; // BPF_ST | BPF_MEM | BPF_W
const JNE_K: u8 = 0x55; // BPF_JMP | BPF_JNE | BPF_K (64-bit, for pointers)
const CALL: u8 = 0x85; // BPF_JMP | BPF_CALL
const LD_IMM64: u8 = 0x18; // BPF_LD | BPF_IMM | BPF_DW
/// `src` of a `LD_IMM64` whose immediate is a map's file descriptor.
const PSEUDO_MAP_FD: u8 = 1;
/// `bpf_map_lookup_elem`.
const FN_MAP_LOOKUP: i32 = 1;
/// `bpf_map_update_elem`.
const FN_MAP_UPDATE: i32 = 2;
/// `bpf_get_socket_cookie`.
const FN_SOCKET_COOKIE: i32 = 46;
const STX_MEM_DW: u8 = 0x7b; // BPF_STX | BPF_MEM | BPF_DW
const JEQ_K: u8 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K (64-bit)

/// `*(u64 *)(dst + off) = src`.
const fn stx_dw(dst: u8, src: u8, off: i16) -> Insn {
    insn(STX_MEM_DW, dst, src, off, 0)
}
const fn jeq(dst: u8, imm: i32, off: i16) -> Insn {
    insn(JEQ_K, dst, 0, off, imm)
}

const fn mov_reg(dst: u8, src: u8) -> Insn {
    insn(MOV64_X, dst, src, 0, 0)
}
const fn add(dst: u8, imm: i32) -> Insn {
    insn(ADD64_K, dst, 0, 0, imm)
}
/// `*(u32 *)(dst + off) = src`.
const fn stx_w(dst: u8, src: u8, off: i16) -> Insn {
    insn(STX_MEM_W, dst, src, off, 0)
}
/// `*(u32 *)(dst + off) = imm`.
const fn st_w(dst: u8, off: i16, imm: i32) -> Insn {
    insn(ST_MEM_W, dst, 0, off, imm)
}
const fn jne(dst: u8, imm: i32, off: i16) -> Insn {
    insn(JNE_K, dst, 0, off, imm)
}
const fn call(helper: i32) -> Insn {
    insn(CALL, 0, 0, 0, helper)
}
/// `dst = map` (two instruction slots).
const fn ld_map(dst: u8, fd: i32) -> [Insn; 2] {
    [
        insn(LD_IMM64, dst, PSEUDO_MAP_FD, 0, fd),
        insn(0, 0, 0, 0, 0),
    ]
}

/// Offsets in `struct bpf_sock_addr`, the context of these programs.
const USER_IP4: i16 = 4;
const USER_IP6: i16 = 8;
/// The destination port: a 4-byte field holding the 16-bit port in network order.
const USER_PORT: i16 = 24;
/// Port 53 as `user_port` holds it, read as a little-endian u32.
const DNS_PORT: i32 = u16::from_be_bytes([0, 53]).swap_bytes() as i32;

/// An address as `user_ip4` (or one `user_ip6` word) holds it, in network order, read as a
/// little-endian u32: the first octet is the low byte.
const fn word(a: u8, b: u8, c: u8, d: u8) -> i32 {
    u32::from_le_bytes([a, b, c, d]) as i32
}
const METADATA: i32 = word(169, 254, 169, 254);
/// The third word of `::ffff:0:0/96`.
const MAPPED: i32 = word(0, 0, 0xff, 0xff);
/// The last word of `::1`.
const LOOPBACK6: i32 = word(0, 0, 0, 1);

/// IPv4: refuse 169.254.169.254, allow the rest.
pub const DENY_METADATA_4: &[Insn] = &[
    ldx_w(2, 1, USER_IP4),
    mov(0, 1),
    jne32(2, METADATA, 1),
    mov(0, 0),
    exit(),
];

/// IPv6: refuse ::ffff:169.254.169.254, allow the rest. The metadata service has no IPv6
/// address (measured), so its mapped form is the only way to it over an IPv6 socket.
pub const DENY_METADATA_6: &[Insn] = &[
    ldx_w(2, 1, USER_IP6 + 12),
    ldx_w(3, 1, USER_IP6 + 8),
    mov(0, 1),
    jne32(2, METADATA, 2),
    jne32(3, MAPPED, 1),
    mov(0, 0),
    exit(),
];

/// IPv4: allow 127.0.0.0/8 except port 53, refuse the rest. The guest's resolver listens on
/// loopback (127.0.0.2) and forwards out, so DNS through it would be a way out.
pub const LOOPBACK_ONLY_4: &[Insn] = &[
    ldx_w(3, 1, USER_PORT),
    mov(0, 0),
    jeq32(3, DNS_PORT, 4), // 2: port 53 -> refuse (7)
    ldx_w(2, 1, USER_IP4),
    and32(2, 0xff),
    jne32(2, 0x7f, 1), // 5: not 127/8 -> refuse (7)
    mov(0, 1),         // 6: allow
    exit(),            // 7
];

/// IPv6: allow ::1 and ::ffff:127.0.0.0/104 except port 53, refuse the rest.
pub const LOOPBACK_ONLY_6: &[Insn] = &[
    ldx_w(6, 1, USER_PORT),
    ldx_w(2, 1, USER_IP6),
    ldx_w(3, 1, USER_IP6 + 4),
    ldx_w(4, 1, USER_IP6 + 8),
    ldx_w(5, 1, USER_IP6 + 12),
    mov(0, 0),
    jeq32(6, DNS_PORT, 9),  // 6: port 53 -> refuse (16)
    jne32(2, 0, 8),         // 7: not ::/64 -> refuse (16)
    jne32(3, 0, 7),         // 8: -> refuse (16)
    jne32(4, 0, 2),         // 9: not ::/96 -> maybe mapped (12)
    jne32(5, LOOPBACK6, 5), // 10: not ::1 -> refuse (16)
    ja(3),                  // 11: ::1 -> allow (15)
    jne32(4, MAPPED, 3),    // 12: not mapped -> refuse (16)
    and32(5, 0xff),         // 13
    jne32(5, 0x7f, 1),      // 14: not 127/8 -> refuse (16)
    mov(0, 1),              // 15: allow
    exit(),                 // 16
];

/// The loopback address the allow-list program sends DNS to.
const LOOPBACK4: i32 = word(127, 0, 0, 1);

/// IPv4, for an allow list: DNS (port 53, to any address) goes to the session's resolver on
/// 127.0.0.1:`dns_port`; loopback is allowed; anything else only when the map has it.
///
/// The map is an LPM trie keyed by `{prefixlen, address, port}` (see [`AllowMap`]): the lookup
/// key has the full 64-bit prefix, so it matches an entry for the exact address and port, or
/// for the address (or a network) with any port. Before it redirects DNS, the program records
/// the socket's original destination in `orig`, keyed by socket cookie, for [`dns_reply_4`].
pub fn allow_list_4(map_fd: i32, orig_fd: i32, dns_port: u16) -> Vec<Insn> {
    let dns_to = u32::from(dns_port.to_be()) as i32;
    let mut p = vec![
        mov_reg(6, 1),          // 0: r6 = ctx
        ldx_w(7, 6, USER_PORT), // 1
        ldx_w(8, 6, USER_IP4),  // 2
        jeq32(7, DNS_PORT, 14), // 3: port 53 -> resolver (18)
        mov_reg(2, 8),          // 4
        and32(2, 0xff),         // 5
        jeq32(2, 0x7f, 28),     // 6: 127/8 -> allow (35)
        st_w(10, -16, 64),      // 7: key.prefixlen = 64
        stx_w(10, 8, -12),      // 8: key.address
        stx_w(10, 7, -8),       // 9: key.port
    ];
    p.extend(ld_map(1, map_fd)); // 10, 11
    p.extend([
        mov_reg(2, 10),         // 12
        add(2, -16),            // 13: r2 = &key
        call(FN_MAP_LOOKUP),    // 14
        jne(0, 0, 19),          // 15: found -> allow (35)
        mov(0, 0),              // 16: refuse
        exit(),                 // 17
        mov_reg(1, 6),          // 18: resolver: remember where it was going
        call(FN_SOCKET_COOKIE), // 19
        stx_dw(10, 0, -8),      // 20: key = cookie
        stx_w(10, 8, -16),      // 21: value.address
        stx_w(10, 7, -12),      // 22: value.port
    ]);
    p.extend(ld_map(1, orig_fd)); // 23, 24
    p.extend([
        mov_reg(2, 10),         // 25
        add(2, -8),             // 26
        mov_reg(3, 10),         // 27
        add(3, -16),            // 28
        mov(4, 0),              // 29
        call(FN_MAP_UPDATE),    // 30
        mov(2, LOOPBACK4),      // 31
        stx_w(6, 2, USER_IP4),  // 32
        mov(2, dns_to),         // 33
        stx_w(6, 2, USER_PORT), // 34
        mov(0, 1),              // 35: allow
        exit(),                 // 36
    ]);
    p
}

/// IPv4 `recvmsg`, for an allow list: a datagram from the session's resolver shows as coming
/// from where the socket sent its query (from `orig`), because resolvers such as c-ares drop
/// answers from any other address. Always lets the datagram through.
pub fn dns_reply_4(orig_fd: i32, dns_port: u16) -> Vec<Insn> {
    let dns_to = u32::from(dns_port.to_be()) as i32;
    let mut p = vec![
        mov_reg(6, 1),           // 0
        ldx_w(7, 6, USER_PORT),  // 1
        ldx_w(8, 6, USER_IP4),   // 2
        jne32(8, LOOPBACK4, 14), // 3: not the resolver -> out (18)
        jne32(7, dns_to, 13),    // 4
        mov_reg(1, 6),           // 5
        call(FN_SOCKET_COOKIE),  // 6
        stx_dw(10, 0, -8),       // 7
    ];
    p.extend(ld_map(1, orig_fd)); // 8, 9
    p.extend([
        mov_reg(2, 10),         // 10
        add(2, -8),             // 11
        call(FN_MAP_LOOKUP),    // 12
        jeq(0, 0, 4),           // 13: not recorded -> out (18)
        ldx_w(2, 0, 0),         // 14
        stx_w(6, 2, USER_IP4),  // 15
        ldx_w(2, 0, 4),         // 16
        stx_w(6, 2, USER_PORT), // 17
        mov(0, 1),              // 18: out
        exit(),                 // 19
    ]);
    p
}

// ---------------------------------------------------------------------------- bpf(2)

const BPF_MAP_CREATE: c_long = 0;
const BPF_MAP_UPDATE_ELEM: c_long = 2;
const BPF_MAP_DELETE_ELEM: c_long = 3;
const BPF_MAP_TYPE_LPM_TRIE: u32 = 11;
const BPF_MAP_TYPE_LRU_HASH: u32 = 9;
const BPF_F_NO_PREALLOC: u32 = 1;
const BPF_PROG_LOAD: c_long = 5;
const BPF_PROG_ATTACH: c_long = 8;
const BPF_PROG_QUERY: c_long = 16;
const BPF_PROG_TYPE_CGROUP_SOCK_ADDR: u32 = 18;
const BPF_F_ALLOW_MULTI: u32 = 2;

/// Where a program hooks in (`enum bpf_attach_type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Hook {
    Connect4 = 10,
    Connect6 = 11,
    Sendmsg4 = 14,
    Sendmsg6 = 15,
    Recvmsg4 = 19,
}

#[repr(C)]
struct ProgLoad {
    prog_type: u32,
    insn_cnt: u32,
    insns: u64,
    license: u64,
    log_level: u32,
    log_size: u32,
    log_buf: u64,
    kern_version: u32,
    prog_flags: u32,
    prog_name: [u8; 16],
    prog_ifindex: u32,
    expected_attach_type: u32,
}

#[repr(C)]
struct ProgAttach {
    target_fd: u32,
    attach_bpf_fd: u32,
    attach_type: u32,
    attach_flags: u32,
    replace_bpf_fd: u32,
}

#[repr(C)]
struct ProgQuery {
    target_fd: u32,
    attach_type: u32,
    query_flags: u32,
    attach_flags: u32,
    prog_ids: u64,
    prog_cnt: u32,
    _pad: u32,
}

#[repr(C)]
struct MapCreate {
    map_type: u32,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
    map_flags: u32,
}

#[repr(C)]
struct MapElem {
    map_fd: u32,
    _pad: u32,
    key: u64,
    value: u64,
    flags: u64,
}

/// An allow list's map: an LPM trie of IPv4 networks, each with any port or one port.
/// Programs that use it hold their own reference, so the map lives as long as the longer of
/// this handle and the cgroup's programs.
#[derive(Debug)]
pub struct AllowMap {
    lpm: OwnedFd,
    /// Socket cookie -> where its DNS query was going (`{address, port}`).
    orig: OwnedFd,
}

/// `{prefixlen, address, port}`: `port` as `user_port` holds it (network order in the low two
/// bytes, as a little-endian u32).
#[repr(C)]
struct LpmKey {
    prefixlen: u32,
    address: [u8; 4],
    port: u32,
}

impl AllowMap {
    pub const MAX_ENTRIES: u32 = 16 * 1024;

    pub fn new() -> io::Result<Self> {
        let lpm = create_map(
            BPF_MAP_TYPE_LPM_TRIE,
            std::mem::size_of::<LpmKey>() as u32,
            4,
            Self::MAX_ENTRIES,
            BPF_F_NO_PREALLOC,
        )?;
        let orig = create_map(BPF_MAP_TYPE_LRU_HASH, 8, 8, 4096, 0)?;
        Ok(Self { lpm, orig })
    }

    pub fn fd(&self) -> i32 {
        self.lpm.as_raw_fd()
    }

    pub fn orig_fd(&self) -> i32 {
        self.orig.as_raw_fd()
    }

    /// Allow `network/prefix` with any port, or the one address with `port`.
    pub fn allow(
        &self,
        network: std::net::Ipv4Addr,
        prefix: u8,
        port: Option<u16>,
    ) -> io::Result<()> {
        let (prefixlen, port) = match port {
            Some(p) if prefix == 32 => (48, u32::from(p.to_be())),
            Some(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a port needs a single address",
                ));
            }
            None if prefix <= 32 => (u32::from(prefix), 0),
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "an IPv4 prefix is at most 32",
                ));
            }
        };
        let key = LpmKey {
            prefixlen,
            address: network.octets(),
            port,
        };
        let value: u32 = 1;
        let mut attr = MapElem {
            map_fd: self.lpm.as_raw_fd() as u32,
            _pad: 0,
            key: &key as *const LpmKey as u64,
            value: &value as *const u32 as u64,
            flags: 0,
        };
        bpf(BPF_MAP_UPDATE_ELEM, &mut attr).map(|_| ())
    }

    /// Remove what [`AllowMap::allow`] added for the same arguments. Removing an entry that is
    /// not there is not an error.
    pub fn remove(
        &self,
        network: std::net::Ipv4Addr,
        prefix: u8,
        port: Option<u16>,
    ) -> io::Result<()> {
        let (prefixlen, port) = match port {
            Some(p) => (48, u32::from(p.to_be())),
            None => (u32::from(prefix.min(32)), 0),
        };
        let key = LpmKey {
            prefixlen,
            address: network.octets(),
            port,
        };
        let mut attr = MapElem {
            map_fd: self.lpm.as_raw_fd() as u32,
            _pad: 0,
            key: &key as *const LpmKey as u64,
            value: 0,
            flags: 0,
        };
        match bpf(BPF_MAP_DELETE_ELEM, &mut attr) {
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(()),
            other => other.map(|_| ()),
        }
    }
}

fn create_map(
    map_type: u32,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
    map_flags: u32,
) -> io::Result<OwnedFd> {
    let mut attr = MapCreate {
        map_type,
        key_size,
        value_size,
        max_entries,
        map_flags,
    };
    let fd = bpf(BPF_MAP_CREATE, &mut attr)?;
    // SAFETY: a successful BPF_MAP_CREATE returns a new file descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

/// Attach an allow-list fence: [`allow_list_4`] for IPv4 TCP connects and UDP sends,
/// [`dns_reply_4`] for IPv4 UDP receives, and [`LOOPBACK_ONLY_6`] for IPv6 (an allow list is
/// IPv4 only; the session's resolver answers no AAAA records, so clients use IPv4).
pub fn attach_allow(cgroup: &Path, map: &AllowMap, dns_port: u16) -> io::Result<()> {
    let dir = File::open(cgroup)?;
    let v4 = allow_list_4(map.fd(), map.orig_fd(), dns_port);
    let reply = dns_reply_4(map.orig_fd(), dns_port);
    let loaded = [
        (Hook::Connect4, v4.as_slice(), "lambox_al4"),
        (Hook::Sendmsg4, v4.as_slice(), "lambox_al4u"),
        (Hook::Recvmsg4, reply.as_slice(), "lambox_dns4r"),
        (Hook::Connect6, LOOPBACK_ONLY_6, "lambox_lo6"),
        (Hook::Sendmsg6, LOOPBACK_ONLY_6, "lambox_lo6u"),
    ]
    .iter()
    .map(|(hook, insns, name)| load(insns, *hook, name).map(|fd| (*hook, fd)))
    .collect::<io::Result<Vec<_>>>()?;
    for (hook, fd) in &loaded {
        attach_fd(&dir, fd, *hook)?;
    }
    Ok(())
}

fn bpf<T>(cmd: c_long, attr: &mut T) -> io::Result<c_long> {
    // SAFETY: `attr` is a live, exclusively borrowed `#[repr(C)]` struct laid out as the
    // kernel's `union bpf_attr` member for `cmd`, and the size passed is its own. Pointers
    // inside it (instructions, license, log buffer) point at memory that outlives the call.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_bpf,
            cmd,
            attr as *mut T as *mut libc::c_void,
            std::mem::size_of::<T>() as libc::c_uint,
        )
    };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// Load one program for `hook`. A verifier refusal carries the verifier's log.
pub fn load(insns: &[Insn], hook: Hook, name: &str) -> io::Result<OwnedFd> {
    let mut log = vec![0u8; 16 * 1024];
    let license = b"GPL\0";
    let mut prog_name = [0u8; 16];
    for (dst, src) in prog_name.iter_mut().zip(name.bytes().take(15)) {
        *dst = src;
    }
    let mut attr = ProgLoad {
        prog_type: BPF_PROG_TYPE_CGROUP_SOCK_ADDR,
        insn_cnt: insns.len() as u32,
        insns: insns.as_ptr() as u64,
        license: license.as_ptr() as u64,
        log_level: 1,
        log_size: log.len() as u32,
        log_buf: log.as_mut_ptr() as u64,
        kern_version: 0,
        prog_flags: 0,
        prog_name,
        prog_ifindex: 0,
        expected_attach_type: hook as u32,
    };
    match bpf(BPF_PROG_LOAD, &mut attr) {
        // SAFETY: a successful BPF_PROG_LOAD returns a new file descriptor that nothing
        // else owns.
        Ok(fd) => Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) }),
        Err(e) => {
            let end = log.iter().position(|&b| b == 0).unwrap_or(log.len());
            let text = String::from_utf8_lossy(&log[..end]).trim().to_string();
            Err(if text.is_empty() {
                e
            } else {
                io::Error::new(e.kind(), format!("{e}; verifier: {text}"))
            })
        }
    }
}

fn attach_fd(cgroup: &File, prog: &OwnedFd, hook: Hook) -> io::Result<()> {
    let mut attr = ProgAttach {
        target_fd: cgroup.as_raw_fd() as u32,
        attach_bpf_fd: prog.as_raw_fd() as u32,
        attach_type: hook as u32,
        attach_flags: BPF_F_ALLOW_MULTI,
        replace_bpf_fd: 0,
    };
    bpf(BPF_PROG_ATTACH, &mut attr).map(|_| ())
}

/// How many programs are attached to `cgroup` at `hook`.
pub fn attached(cgroup: &Path, hook: Hook) -> io::Result<u32> {
    let dir = File::open(cgroup)?;
    let mut attr = ProgQuery {
        target_fd: dir.as_raw_fd() as u32,
        attach_type: hook as u32,
        query_flags: 0,
        attach_flags: 0,
        prog_ids: 0,
        prog_cnt: 0,
        _pad: 0,
    };
    bpf(BPF_PROG_QUERY, &mut attr)?;
    Ok(attr.prog_cnt)
}

// ----------------------------------------------------------------------------- fences

/// What a fenced cgroup's processes may reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fence {
    /// Everything except the metadata service.
    DenyMetadata,
    /// Loopback only, for TCP connects and UDP sends alike.
    LoopbackOnly,
}

impl Fence {
    /// The programs of this fence, with their hooks.
    pub fn programs(self) -> &'static [(Hook, &'static [Insn], &'static str)] {
        match self {
            Fence::DenyMetadata => &[
                (Hook::Connect4, DENY_METADATA_4, "lambox_md4"),
                (Hook::Connect6, DENY_METADATA_6, "lambox_md6"),
            ],
            Fence::LoopbackOnly => &[
                (Hook::Connect4, LOOPBACK_ONLY_4, "lambox_lo4"),
                (Hook::Connect6, LOOPBACK_ONLY_6, "lambox_lo6"),
                (Hook::Sendmsg4, LOOPBACK_ONLY_4, "lambox_lo4u"),
                (Hook::Sendmsg6, LOOPBACK_ONLY_6, "lambox_lo6u"),
            ],
        }
    }
}

/// Load the fence's programs and attach them to the cgroup v2 directory `cgroup`. They stay
/// attached after this returns, for as long as the cgroup exists. Every program loads before
/// any attaches, so a verifier refusal leaves the cgroup unchanged.
pub fn attach(cgroup: &Path, fence: Fence) -> io::Result<()> {
    let dir = File::open(cgroup)?;
    let loaded = fence
        .programs()
        .iter()
        .map(|(hook, insns, name)| load(insns, *hook, name).map(|fd| (*hook, fd)))
        .collect::<io::Result<Vec<_>>>()?;
    for (hook, fd) in &loaded {
        attach_fd(&dir, fd, *hook)?;
    }
    Ok(())
}

/// Whether this process may load the fence programs: it loads one and drops it.
pub fn probe() -> io::Result<()> {
    load(DENY_METADATA_4, Hook::Connect4, "lambox_probe").map(drop)
}

/// Remove `cap` from this process's capability bounding set (`prctl(PR_CAPBSET_DROP)`), for
/// good: no exec or later call can add it back. Needs `CAP_SETPCAP`, which root has.
pub fn drop_bounding_cap(cap: u32) -> io::Result<()> {
    // SAFETY: PR_CAPBSET_DROP takes one integer and no pointers; the other arguments are
    // ignored zeros.
    let rc = unsafe { libc::prctl(libc::PR_CAPBSET_DROP, libc::c_ulong::from(cap), 0, 0, 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(insns: &[Insn]) -> Vec<u8> {
        insns
            .iter()
            .flat_map(|i| {
                let mut b = vec![i.code, i.regs];
                b.extend(i.off.to_le_bytes());
                b.extend(i.imm.to_le_bytes());
                b
            })
            .collect()
    }

    #[test]
    fn instructions_are_eight_bytes_as_the_kernel_reads_them() {
        assert_eq!(std::mem::size_of::<Insn>(), 8);
        // r2 = *(u32 *)(r1 + 4): code 0x61, dst 2 | src 1 << 4.
        assert_eq!(bytes(&[ldx_w(2, 1, 4)]), [0x61, 0x12, 4, 0, 0, 0, 0, 0]);
        // if w2 != 169.254.169.254 goto +1: the same encoding as image/probe's bpf-fence.c,
        // which loaded and refused the metadata service in a real VM.
        assert_eq!(
            bytes(&[jne32(2, METADATA, 1)]),
            [0x56, 0x02, 1, 0, 0xa9, 0xfe, 0xa9, 0xfe]
        );
        assert_eq!(bytes(&[exit()]), [0x95, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn attribute_structs_match_the_kernel_layout() {
        assert_eq!(std::mem::size_of::<ProgLoad>(), 72);
        assert_eq!(std::mem::size_of::<ProgAttach>(), 20);
        assert_eq!(std::mem::size_of::<ProgQuery>(), 32);
    }

    fn run(prog: &[Insn], ip4: [u8; 4], ip6: [u8; 16]) -> u64 {
        run_port(prog, ip4, ip6, 443)
    }

    fn run_port(prog: &[Insn], ip4: [u8; 4], ip6: [u8; 16], port: u16) -> u64 {
        exec(prog, &mut ctx_of(ip4, ip6, port), &[])
    }

    fn ctx_of(ip4: [u8; 4], ip6: [u8; 16], port: u16) -> [u8; 64] {
        let mut ctx = [0u8; 64];
        ctx[4..8].copy_from_slice(&ip4);
        ctx[8..24].copy_from_slice(&ip6);
        // user_port: the port in network order in the low two bytes of the field.
        ctx[24..26].copy_from_slice(&port.to_be_bytes());
        ctx
    }

    /// An LPM entry: `(prefixlen, the 8 data bytes)`.
    type Entry = (u32, [u8; 8]);

    fn lpm_match(map: &[Entry], key: &[u8]) -> bool {
        let want = u32::from_le_bytes(key[..4].try_into().unwrap());
        let data = &key[4..12];
        map.iter().any(|(len, entry)| {
            *len <= want
                && (0..*len as usize).all(|bit| {
                    let mask = 0x80u8 >> (bit % 8);
                    data[bit / 8] & mask == entry[bit / 8] & mask
                })
        })
    }

    /// What the interpreter's helpers see: the allow list's entries, the `orig` map, and the
    /// socket's cookie.
    #[derive(Default)]
    struct World {
        lpm: Vec<Entry>,
        orig: std::collections::HashMap<u64, [u8; 8]>,
        cookie: u64,
    }

    const LPM_FD: i32 = 7;
    const ORIG_FD: i32 = 8;

    /// A tiny interpreter for the instructions these programs use, so their logic is tested
    /// without a kernel: it runs a program on a fake `bpf_sock_addr`, with a 64-byte stack and
    /// the helpers the programs call.
    fn exec(prog: &[Insn], ctx: &mut [u8; 64], map: &[Entry]) -> u64 {
        let mut world = World {
            lpm: map.to_vec(),
            ..World::default()
        };
        exec_in(prog, ctx, &mut world)
    }

    fn exec_in(prog: &[Insn], ctx: &mut [u8; 64], world: &mut World) -> u64 {
        const CTX: u64 = 1 << 40;
        const STACK_TOP: u64 = 2 << 40;
        const VALUE: u64 = 3 << 40;
        const MAP: u64 = 0xfe00;
        let mut stack = [0u8; 64];
        let mut value = [0u8; 8];
        let mut r = [0u64; 11];
        r[1] = CTX;
        r[10] = STACK_TOP;
        let mut pc = 0usize;
        // Which buffer an address is in (0 ctx, 1 stack, 2 a map value), and where.
        let mem = |base: u64, off: i16| -> (u8, usize) {
            let at = base.wrapping_add(off as i64 as u64);
            if (CTX..CTX + 64).contains(&at) {
                (0, (at - CTX) as usize)
            } else if (VALUE..VALUE + 8).contains(&at) {
                (2, (at - VALUE) as usize)
            } else {
                assert!((STACK_TOP - 64..STACK_TOP).contains(&at), "out of bounds");
                (1, (at - (STACK_TOP - 64)) as usize)
            }
        };
        loop {
            let i = prog[pc];
            let (dst, src) = ((i.regs & 0x0f) as usize, (i.regs >> 4) as usize);
            pc += 1;
            let jump = |pc: usize| (pc as i64 + i64::from(i.off)) as usize;
            match i.code {
                LDX_MEM_W => {
                    let (region, at) = mem(r[src], i.off);
                    let buf: &[u8] = match region {
                        0 => ctx,
                        1 => &stack,
                        _ => &value,
                    };
                    r[dst] = u64::from(u32::from_le_bytes(buf[at..at + 4].try_into().unwrap()));
                }
                STX_MEM_W | ST_MEM_W | STX_MEM_DW => {
                    let bytes = match i.code {
                        ST_MEM_W => (i.imm as u32).to_le_bytes().to_vec(),
                        STX_MEM_W => (r[src] as u32).to_le_bytes().to_vec(),
                        _ => r[src].to_le_bytes().to_vec(),
                    };
                    let (region, at) = mem(r[dst], i.off);
                    let buf: &mut [u8] = match region {
                        0 => ctx,
                        1 => &mut stack,
                        _ => panic!("the programs do not write map values"),
                    };
                    buf[at..at + bytes.len()].copy_from_slice(&bytes);
                }
                MOV64_K => r[dst] = i.imm as i64 as u64,
                MOV64_X => r[dst] = r[src],
                ADD64_K => r[dst] = r[dst].wrapping_add(i.imm as i64 as u64),
                AND32_K => r[dst] = u64::from(r[dst] as u32 & i.imm as u32),
                LD_IMM64 => {
                    assert_eq!(src, PSEUDO_MAP_FD as usize);
                    r[dst] = MAP + i.imm as u64;
                    pc += 1;
                }
                CALL => {
                    let key = |reg: u64, len: usize| {
                        let (region, at) = mem(reg, 0);
                        assert_eq!(region, 1, "keys and values are on the stack");
                        stack[at..at + len].to_vec()
                    };
                    r[0] = match (i.imm, r[1]) {
                        (FN_SOCKET_COOKIE, CTX) => world.cookie,
                        (FN_MAP_LOOKUP, m) if m == MAP + LPM_FD as u64 => {
                            u64::from(lpm_match(&world.lpm, &key(r[2], 12)))
                        }
                        (FN_MAP_LOOKUP, m) if m == MAP + ORIG_FD as u64 => {
                            let k = u64::from_le_bytes(key(r[2], 8).try_into().unwrap());
                            match world.orig.get(&k) {
                                Some(v) => {
                                    value = *v;
                                    VALUE
                                }
                                None => 0,
                            }
                        }
                        (FN_MAP_UPDATE, m) if m == MAP + ORIG_FD as u64 => {
                            assert_eq!(r[4], 0);
                            let k = u64::from_le_bytes(key(r[2], 8).try_into().unwrap());
                            let v: [u8; 8] = key(r[3], 8).try_into().unwrap();
                            world.orig.insert(k, v);
                            0
                        }
                        other => panic!("unexpected call {other:?}"),
                    };
                }
                JA => pc = jump(pc),
                JEQ32_K if r[dst] as u32 == i.imm as u32 => pc = jump(pc),
                JNE32_K if r[dst] as u32 != i.imm as u32 => pc = jump(pc),
                JNE_K if r[dst] != i.imm as i64 as u64 => pc = jump(pc),
                JEQ_K if r[dst] == i.imm as i64 as u64 => pc = jump(pc),
                JEQ32_K | JNE32_K | JNE_K | JEQ_K => {}
                EXIT => return r[0],
                other => panic!("unexpected opcode {other:#x}"),
            }
        }
    }

    fn entry(a: [u8; 4], prefix: u32, port: Option<u16>) -> Entry {
        let mut data = [0u8; 8];
        data[..4].copy_from_slice(&a);
        match port {
            Some(p) => {
                data[4..6].copy_from_slice(&p.to_be_bytes());
                (48, data)
            }
            None => (prefix, data),
        }
    }

    #[test]
    fn allow_list_allows_what_the_map_has_and_sends_dns_to_the_resolver() {
        let prog = allow_list_4(LPM_FD, ORIG_FD, 9353);
        let map = [
            entry([140, 82, 112, 3], 32, None),  // github.com, any port
            entry([10, 1, 0, 0], 16, None),      // a network
            entry([52, 1, 2, 3], 32, Some(443)), // one port
        ];
        let go = |ip: [u8; 4], port: u16| exec(&prog, &mut ctx_of(ip, [0; 16], port), &map);
        assert_eq!(go([140, 82, 112, 3], 443), 1);
        assert_eq!(go([140, 82, 112, 3], 22), 1);
        assert_eq!(go([140, 82, 112, 4], 443), 0);
        assert_eq!(go([10, 1, 200, 9], 8080), 1);
        assert_eq!(go([10, 2, 0, 1], 8080), 0);
        assert_eq!(go([52, 1, 2, 3], 443), 1);
        assert_eq!(go([52, 1, 2, 3], 80), 0);
        assert_eq!(go([169, 254, 169, 254], 80), 0, "the metadata service");
        assert_eq!(go([127, 0, 0, 1], 9180), 1, "loopback");
        // DNS to anywhere goes to 127.0.0.1:9353 and is allowed.
        let mut ctx = ctx_of([8, 8, 8, 8], [0; 16], 53);
        assert_eq!(exec(&prog, &mut ctx, &map), 1);
        assert_eq!(ctx[4..8], [127, 0, 0, 1]);
        assert_eq!(ctx[24..26], 9353u16.to_be_bytes());
        let mut ctx = ctx_of([127, 0, 0, 2], [0; 16], 53);
        assert_eq!(exec(&prog, &mut ctx, &map), 1);
        assert_eq!(
            ctx[24..26],
            9353u16.to_be_bytes(),
            "the guest's own resolver too"
        );
        assert_eq!(
            exec(&prog, &mut ctx_of([1, 1, 1, 1], [0; 16], 443), &[]),
            0,
            "empty map"
        );
    }

    #[test]
    fn dns_replies_show_the_address_the_query_went_to() {
        let send = allow_list_4(LPM_FD, ORIG_FD, 9353);
        let recv = dns_reply_4(ORIG_FD, 9353);
        let mut world = World {
            cookie: 42,
            ..World::default()
        };
        let mut out = ctx_of([8, 8, 8, 8], [0; 16], 53);
        assert_eq!(exec_in(&send, &mut out, &mut world), 1);
        assert_eq!(out[4..8], [127, 0, 0, 1]);
        // The reply comes from the resolver; the program shows 8.8.8.8:53 instead.
        let mut reply = ctx_of([127, 0, 0, 1], [0; 16], 9353);
        assert_eq!(exec_in(&recv, &mut reply, &mut world), 1);
        assert_eq!(reply[4..8], [8, 8, 8, 8]);
        assert_eq!(reply[24..26], 53u16.to_be_bytes());
        // Another socket's datagram from the resolver is left alone, and so is anything else.
        world.cookie = 43;
        let mut other = ctx_of([127, 0, 0, 1], [0; 16], 9353);
        assert_eq!(exec_in(&recv, &mut other, &mut world), 1);
        assert_eq!(other[4..8], [127, 0, 0, 1]);
        world.cookie = 42;
        let mut elsewhere = ctx_of([1, 1, 1, 1], [0; 16], 443);
        assert_eq!(exec_in(&recv, &mut elsewhere, &mut world), 1);
        assert_eq!(elsewhere[4..8], [1, 1, 1, 1]);
    }

    #[test]
    fn map_structs_match_the_kernel_layout() {
        assert_eq!(std::mem::size_of::<MapCreate>(), 20);
        assert_eq!(std::mem::size_of::<MapElem>(), 32);
        assert_eq!(std::mem::size_of::<LpmKey>(), 12);
    }

    fn v4(a: [u8; 4]) -> u64 {
        run(DENY_METADATA_4, a, [0; 16])
    }

    fn mapped(a: [u8; 4]) -> [u8; 16] {
        let mut ip = [0u8; 16];
        ip[10] = 0xff;
        ip[11] = 0xff;
        ip[12..].copy_from_slice(&a);
        ip
    }

    #[test]
    fn deny_metadata_refuses_only_the_metadata_address() {
        assert_eq!(v4([169, 254, 169, 254]), 0);
        assert_eq!(v4([169, 254, 169, 253]), 1);
        assert_eq!(v4([34, 223, 16, 239]), 1);
        assert_eq!(
            run(DENY_METADATA_6, [0; 4], mapped([169, 254, 169, 254])),
            0
        );
        assert_eq!(run(DENY_METADATA_6, [0; 4], mapped([10, 0, 0, 1])), 1);
        let mut v6 = [0u8; 16];
        v6[..2].copy_from_slice(&[0x26, 0x00]);
        v6[12..].copy_from_slice(&[169, 254, 169, 254]);
        assert_eq!(run(DENY_METADATA_6, [0; 4], v6), 1, "not the mapped form");
    }

    #[test]
    fn loopback_only_allows_loopback_alone() {
        assert_eq!(run(LOOPBACK_ONLY_4, [127, 0, 0, 1], [0; 16]), 1);
        assert_eq!(run(LOOPBACK_ONLY_4, [127, 9, 8, 7], [0; 16]), 1);
        assert_eq!(run(LOOPBACK_ONLY_4, [169, 254, 53, 53], [0; 16]), 0);
        assert_eq!(run(LOOPBACK_ONLY_4, [34, 223, 16, 239], [0; 16]), 0);
        let mut one = [0u8; 16];
        one[15] = 1;
        assert_eq!(run(LOOPBACK_ONLY_6, [0; 4], one), 1, "::1");
        assert_eq!(run(LOOPBACK_ONLY_6, [0; 4], mapped([127, 0, 0, 1])), 1);
        assert_eq!(
            run(LOOPBACK_ONLY_6, [0; 4], mapped([169, 254, 169, 254])),
            0
        );
        assert_eq!(run(LOOPBACK_ONLY_6, [0; 4], [0; 16]), 0, "::");
        let mut two = [0u8; 16];
        two[15] = 2;
        assert_eq!(run(LOOPBACK_ONLY_6, [0; 4], two), 0, "::2");
        let mut global = [0u8; 16];
        global[0] = 0x26;
        global[15] = 1;
        assert_eq!(run(LOOPBACK_ONLY_6, [0; 4], global), 0);
    }

    #[test]
    fn loopback_only_refuses_dns_even_on_loopback() {
        // The guest's resolver is 127.0.0.2:53 and forwards out (measured).
        assert_eq!(run_port(LOOPBACK_ONLY_4, [127, 0, 0, 2], [0; 16], 53), 0);
        assert_eq!(run_port(LOOPBACK_ONLY_4, [127, 0, 0, 1], [0; 16], 9100), 1);
        assert_eq!(run_port(LOOPBACK_ONLY_4, [127, 0, 0, 1], [0; 16], 5300), 1);
        assert_eq!(
            run_port(LOOPBACK_ONLY_4, [127, 0, 0, 1], [0; 16], 13568),
            1,
            "0x3500: the other byte order"
        );
        let mut one = [0u8; 16];
        one[15] = 1;
        assert_eq!(run_port(LOOPBACK_ONLY_6, [0; 4], one, 53), 0);
        assert_eq!(
            run_port(LOOPBACK_ONLY_6, [0; 4], mapped([127, 0, 0, 2]), 53),
            0
        );
        assert_eq!(
            run_port(LOOPBACK_ONLY_6, [0; 4], mapped([127, 0, 0, 2]), 8080),
            1
        );
        assert_eq!(DNS_PORT, 0x3500);
    }

    #[test]
    fn dropping_a_bounding_capability_needs_privilege() {
        if is_root() {
            return;
        }
        assert!(drop_bounding_cap(2).is_err());
    }

    #[test]
    fn loading_without_privilege_fails_cleanly() {
        if is_root() {
            return;
        }
        assert!(probe().is_err());
    }

    fn is_root() -> bool {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    // ------------------------------------------------ the system-call wrappers, unprivileged

    /// A map handle backed by files that are not BPF maps: every map operation on it reaches
    /// the kernel and fails, which is what the argument checks and error paths are for.
    fn not_a_map() -> AllowMap {
        let fd = || OwnedFd::from(File::open("/dev/null").unwrap());
        AllowMap {
            lpm: fd(),
            orig: fd(),
        }
    }

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lambox-bpf-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn const_helpers_encode_what_the_programs_use() {
        assert_eq!(ja(3), insn(JA, 0, 0, 3, 0));
        assert_eq!(word(169, 254, 169, 254), METADATA);
        assert_eq!(word(1, 0, 0, 0), 1);
    }

    #[test]
    fn a_fence_names_its_hooks() {
        let hooks = |f: Fence| f.programs().iter().map(|p| p.0).collect::<Vec<_>>();
        assert_eq!(hooks(Fence::DenyMetadata), [Hook::Connect4, Hook::Connect6]);
        assert_eq!(
            hooks(Fence::LoopbackOnly),
            [
                Hook::Connect4,
                Hook::Connect6,
                Hook::Sendmsg4,
                Hook::Sendmsg6
            ]
        );
    }

    #[test]
    fn allow_list_entries_are_checked_before_the_kernel_sees_them() {
        let map = not_a_map();
        let addr = std::net::Ipv4Addr::new(10, 0, 0, 1);
        let invalid = |r: io::Result<()>| r.unwrap_err().kind() == io::ErrorKind::InvalidInput;
        // A port belongs to a single address, not a network.
        assert!(invalid(map.allow(addr, 24, Some(443))));
        assert!(invalid(map.allow(addr, 33, None)));
        // The shapes that are valid reach the kernel, which refuses a file that is no map.
        assert!(map.allow(addr, 32, Some(443)).is_err());
        assert!(map.allow(addr, 8, None).is_err());
        assert!(map.remove(addr, 32, Some(443)).is_err());
        assert!(map.remove(addr, 40, None).is_err());
        assert_ne!(map.fd(), map.orig_fd());
    }

    #[test]
    fn maps_cannot_be_made_without_privilege() {
        if is_root() {
            return;
        }
        assert!(AllowMap::new().is_err());
    }

    #[test]
    fn fences_do_not_attach_without_a_cgroup_or_privilege() {
        let missing = Path::new("/nonexistent/cgroup");
        assert_eq!(
            attach(missing, Fence::DenyMetadata).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            attach_allow(missing, &not_a_map(), 5353)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            attached(missing, Hook::Connect4).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        // A plain directory is no cgroup: whatever stops first, nothing is attached.
        let dir = scratch_dir("attach");
        assert!(attach(&dir, Fence::LoopbackOnly).is_err());
        assert!(attach_allow(&dir, &not_a_map(), 5353).is_err());
        assert!(attached(&dir, Hook::Connect4).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_program_the_kernel_refuses_reports_why() {
        // No instructions at all: refused for any caller, with or without privilege.
        let err = load(&[], Hook::Connect4, "a-name-longer-than-fifteen").unwrap_err();
        assert!(!err.to_string().is_empty());
        // Missing r0 on exit: as root the verifier says so in its log.
        if is_root() {
            let err = load(&[exit()], Hook::Connect4, "lambox_bad").unwrap_err();
            assert!(err.to_string().contains("verifier"), "{err}");
        }
    }

    #[test]
    fn the_probe_returns_instead_of_panicking() {
        // Privileged runners may or may not allow BPF (seccomp, lockdown): only the
        // unprivileged answer is certain, and it is checked in another test.
        let _ = probe();
    }
}
