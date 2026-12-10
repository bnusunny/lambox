//! cgroup BPF fences for `lmv-init` sessions (`docs/design/CREDENTIAL-BROKER.md` §5).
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

// ---------------------------------------------------------------------------- bpf(2)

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
                (Hook::Connect4, DENY_METADATA_4, "lmv_md4"),
                (Hook::Connect6, DENY_METADATA_6, "lmv_md6"),
            ],
            Fence::LoopbackOnly => &[
                (Hook::Connect4, LOOPBACK_ONLY_4, "lmv_lo4"),
                (Hook::Connect6, LOOPBACK_ONLY_6, "lmv_lo6"),
                (Hook::Sendmsg4, LOOPBACK_ONLY_4, "lmv_lo4u"),
                (Hook::Sendmsg6, LOOPBACK_ONLY_6, "lmv_lo6u"),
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
    load(DENY_METADATA_4, Hook::Connect4, "lmv_probe").map(drop)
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

    /// A tiny interpreter for the instructions these programs use, so their logic is tested
    /// without a kernel: it runs a program on a fake `bpf_sock_addr`.
    fn run(prog: &[Insn], ip4: [u8; 4], ip6: [u8; 16]) -> u64 {
        run_port(prog, ip4, ip6, 443)
    }

    fn run_port(prog: &[Insn], ip4: [u8; 4], ip6: [u8; 16], port: u16) -> u64 {
        let mut ctx = [0u8; 64];
        ctx[4..8].copy_from_slice(&ip4);
        ctx[8..24].copy_from_slice(&ip6);
        // user_port: the port in network order in the low two bytes of the field.
        ctx[24..26].copy_from_slice(&port.to_be_bytes());
        let mut r = [0u64; 11];
        let mut pc = 0usize;
        loop {
            let i = prog[pc];
            let (dst, src) = ((i.regs & 0x0f) as usize, (i.regs >> 4) as usize);
            pc += 1;
            match i.code {
                LDX_MEM_W => {
                    assert_eq!(src, 1, "loads are from the context");
                    let at = i.off as usize;
                    r[dst] = u64::from(u32::from_le_bytes(ctx[at..at + 4].try_into().unwrap()));
                }
                MOV64_K => r[dst] = i.imm as i64 as u64,
                AND32_K => r[dst] = u64::from(r[dst] as u32 & i.imm as u32),
                JA => pc = (pc as i64 + i64::from(i.off)) as usize,
                JEQ32_K if r[dst] as u32 == i.imm as u32 => {
                    pc = (pc as i64 + i64::from(i.off)) as usize
                }
                JNE32_K if r[dst] as u32 != i.imm as u32 => {
                    pc = (pc as i64 + i64::from(i.off)) as usize
                }
                JEQ32_K | JNE32_K => {}
                EXIT => return r[0],
                other => panic!("unexpected opcode {other:#x}"),
            }
        }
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
}
