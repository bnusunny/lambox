//! Packaging a MicroVM image's build context (`docs/design/IMAGES.md` §5): the `lambox-init`
//! binary check, `.dockerignore`, and a deterministic zip. No AWS calls.

use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

/// The largest build context `lbx` uploads. The platform's own limit is not documented
/// (`IMAGES.md` §9).
pub const CONTEXT_MAX: u64 = 512 * 1024 * 1024;
/// Where the Dockerfile finds `lambox-init` in the build context.
pub const LAMBOX_INIT_NAME: &str = "lambox-init";

// ------------------------------------------------------------------------------ ELF

const EM_AARCH64: u16 = 183;
const EM_X86_64: u16 = 62;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const DT_NULL: i64 = 0;
const DT_NEEDED: i64 = 1;

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// The CPU architecture of an image's build, and so of the `lambox-init` it carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    Arm64,
    X86_64,
}

impl Arch {
    /// The ELF `e_machine` of a binary for this architecture.
    pub fn elf_machine(self) -> u16 {
        match self {
            Arch::Arm64 => EM_AARCH64,
            Arch::X86_64 => EM_X86_64,
        }
    }

    /// The Rust target of its static `lambox-init`.
    pub fn musl_target(self) -> &'static str {
        match self {
            Arch::Arm64 => "aarch64-unknown-linux-musl",
            Arch::X86_64 => "x86_64-unknown-linux-musl",
        }
    }

    /// What `uname -m` prints on this architecture.
    pub fn machine_name(self) -> &'static str {
        match self {
            Arch::Arm64 => "aarch64",
            Arch::X86_64 => "x86_64",
        }
    }

    fn from_elf_machine(machine: u16) -> Option<Arch> {
        [Arch::Arm64, Arch::X86_64]
            .into_iter()
            .find(|a| a.elf_machine() == machine)
    }
}

impl std::fmt::Display for Arch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Arch::Arm64 => "arm64",
            Arch::X86_64 => "x86_64",
        })
    }
}

/// Check that `bytes` is a binary the guest of `arch` can run: a 64-bit little-endian ELF
/// executable for that architecture that is statically linked (no program interpreter, no
/// `DT_NEEDED` library).
pub fn check_static(bytes: &[u8], arch: Arch) -> std::result::Result<(), String> {
    if bytes.get(..4) != Some(b"\x7fELF") {
        return Err("not an ELF file".into());
    }
    if bytes.get(4) != Some(&2) || bytes.get(5) != Some(&1) {
        return Err("not a 64-bit little-endian ELF".into());
    }
    let machine = u16_at(bytes, 18).ok_or("truncated ELF header")?;
    if machine != arch.elf_machine() {
        let built = Arch::from_elf_machine(machine)
            .map(|a| a.machine_name().to_string())
            .unwrap_or_else(|| format!("ELF machine {machine}"));
        return Err(format!(
            "built for {built}, but the image is {arch} and needs {} (ELF machine {})",
            arch.machine_name(),
            arch.elf_machine()
        ));
    }
    let phoff = u64_at(bytes, 32).ok_or("truncated ELF header")? as usize;
    let phentsize = u16_at(bytes, 54).ok_or("truncated ELF header")? as usize;
    let phnum = u16_at(bytes, 56).ok_or("truncated ELF header")? as usize;
    if phentsize < 56 {
        return Err("bad program header size".into());
    }
    for i in 0..phnum {
        let ph = phoff + i * phentsize;
        let kind = u32_at(bytes, ph).ok_or("truncated program headers")?;
        if kind == PT_INTERP {
            return Err("dynamically linked (it names a program interpreter)".into());
        }
        if kind == PT_DYNAMIC {
            let offset = u64_at(bytes, ph + 8).ok_or("truncated program headers")? as usize;
            let size = u64_at(bytes, ph + 32).ok_or("truncated program headers")? as usize;
            let mut at = offset;
            while at + 16 <= offset + size {
                let tag = u64_at(bytes, at).ok_or("truncated dynamic section")? as i64;
                if tag == DT_NULL {
                    break;
                }
                if tag == DT_NEEDED {
                    return Err("dynamically linked (it needs a shared library)".into());
                }
                at += 16;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------- .dockerignore

/// One `.dockerignore` rule.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    segments: Vec<String>,
    exclude: bool,
}

/// The rules of a `.dockerignore` file, in order: the last rule that matches a path decides.
#[derive(Debug, Clone, Default)]
pub struct Ignore {
    rules: Vec<Rule>,
}

impl Ignore {
    pub fn parse(text: &str) -> Self {
        let rules = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| {
                let (exclude, pattern) = match l.strip_prefix('!') {
                    Some(rest) => (false, rest.trim()),
                    None => (true, l),
                };
                let segments = pattern
                    .trim_start_matches("./")
                    .trim_matches('/')
                    .split('/')
                    .filter(|s| !s.is_empty() && *s != ".")
                    .map(String::from)
                    .collect();
                Rule { segments, exclude }
            })
            .filter(|r| !r.segments.is_empty())
            .collect();
        Self { rules }
    }

    /// Whether `path` (relative, `/`-separated) is excluded. A rule that matches one of the
    /// path's directories matches the path too.
    pub fn excludes(&self, path: &str) -> bool {
        let parts: Vec<&str> = path.split('/').collect();
        let mut excluded = false;
        for rule in &self.rules {
            let hit = (1..=parts.len()).any(|n| matches(&rule.segments, &parts[..n]));
            if hit {
                excluded = rule.exclude;
            }
        }
        excluded
    }
}

/// Glob match of pattern segments against path segments: `**` is any number of segments,
/// `*` any run of characters within one, `?` one character.
fn matches(pattern: &[String], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((first, rest)) if first == "**" => {
            (0..=path.len()).any(|skip| matches(rest, &path[skip..]))
        }
        Some((first, rest)) => match path.split_first() {
            Some((p, path_rest)) => segment_matches(first, p) && matches(rest, path_rest),
            None => false,
        },
    }
}

fn segment_matches(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    fn go(p: &[char], t: &[char]) -> bool {
        match p.split_first() {
            None => t.is_empty(),
            Some(('*', rest)) => (0..=t.len()).any(|i| go(rest, &t[i..])),
            Some(('?', rest)) => !t.is_empty() && go(rest, &t[1..]),
            Some((c, rest)) => t.first() == Some(c) && go(rest, &t[1..]),
        }
    }
    go(&p, &t)
}

// ------------------------------------------------------------------------------- zip

/// One file of a build context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative, `/`-separated.
    pub name: String,
    pub data: Vec<u8>,
    pub executable: bool,
}

/// A packaged build context.
#[derive(Debug, Clone)]
pub struct Package {
    pub zip: Vec<u8>,
    /// Hex SHA-256 of `zip`.
    pub sha256: String,
    pub files: usize,
    /// Bytes before compression.
    pub bytes: u64,
}

/// MS-DOS date for 1980-01-01, the earliest a zip can say: every entry gets it, so the zip
/// does not depend on when the files were written.
const DOS_DATE: u16 = (1 << 5) | 1;

/// A zip of `entries`, sorted by name, deflated, with fixed times and modes (0755 or 0644):
/// the same files always give the same bytes.
pub fn zip(mut entries: Vec<Entry>) -> Result<Vec<u8>> {
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let mut out = Vec::new();
    let mut central = Vec::new();
    for e in &entries {
        let mut deflate =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        deflate.write_all(&e.data)?;
        let packed = deflate.finish()?;
        let crc = crc32fast::hash(&e.data);
        let (csize, usize_) = (
            u32::try_from(packed.len())
                .map_err(|_| Error::Invalid(format!("{} is too large", e.name)))?,
            u32::try_from(e.data.len())
                .map_err(|_| Error::Invalid(format!("{} is too large", e.name)))?,
        );
        let offset = u32::try_from(out.len())
            .map_err(|_| Error::Invalid("the build context is too large".into()))?;
        let name = e.name.as_bytes();
        let mode: u32 = if e.executable { 0o100755 } else { 0o100644 };
        // Local file header.
        out.extend(0x0403_4b50u32.to_le_bytes());
        out.extend(20u16.to_le_bytes()); // version needed
        out.extend(0u16.to_le_bytes()); // flags
        out.extend(8u16.to_le_bytes()); // deflate
        out.extend(0u16.to_le_bytes()); // time
        out.extend(DOS_DATE.to_le_bytes());
        out.extend(crc.to_le_bytes());
        out.extend(csize.to_le_bytes());
        out.extend(usize_.to_le_bytes());
        out.extend((name.len() as u16).to_le_bytes());
        out.extend(0u16.to_le_bytes()); // extra
        out.extend(name);
        out.extend(&packed);
        // Central directory entry.
        central.extend(0x0201_4b50u32.to_le_bytes());
        central.extend(((3u16 << 8) | 20).to_le_bytes()); // made by Unix, 2.0
        central.extend(20u16.to_le_bytes());
        central.extend(0u16.to_le_bytes());
        central.extend(8u16.to_le_bytes());
        central.extend(0u16.to_le_bytes());
        central.extend(DOS_DATE.to_le_bytes());
        central.extend(crc.to_le_bytes());
        central.extend(csize.to_le_bytes());
        central.extend(usize_.to_le_bytes());
        central.extend((name.len() as u16).to_le_bytes());
        central.extend(0u16.to_le_bytes()); // extra
        central.extend(0u16.to_le_bytes()); // comment
        central.extend(0u16.to_le_bytes()); // disk
        central.extend(0u16.to_le_bytes()); // internal attributes
        central.extend((mode << 16).to_le_bytes()); // external: Unix mode
        central.extend(offset.to_le_bytes());
        central.extend(name);
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend(central);
    let count = u16::try_from(entries.len())
        .map_err(|_| Error::Invalid("more than 65535 files in the build context".into()))?;
    out.extend(0x0605_4b50u32.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out.extend(count.to_le_bytes());
    out.extend(count.to_le_bytes());
    out.extend(cd_size.to_le_bytes());
    out.extend(cd_offset.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    Ok(out)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ---------------------------------------------------------------------------- context

/// What a directory's build context holds.
#[derive(Debug, Clone)]
pub struct Context {
    pub entries: Vec<Entry>,
    /// The Dockerfile's text.
    pub dockerfile: String,
}

/// Read `dir` as a build context: every regular file, except what `.dockerignore` excludes
/// and `.git`. The Dockerfile and `.dockerignore` are always kept, as Docker does. A symbolic
/// link is refused, because the build would not see what it points to.
pub fn read_context(dir: &Path) -> Result<Context> {
    let dockerfile = std::fs::read_to_string(dir.join("Dockerfile")).map_err(|e| {
        Error::Invalid(format!("{} has no readable Dockerfile: {e}", dir.display()))
    })?;
    let ignore = match std::fs::read_to_string(dir.join(".dockerignore")) {
        Ok(text) => Ignore::parse(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ignore::default(),
        Err(e) => return Err(e.into()),
    };
    let mut entries = Vec::new();
    let mut total = 0u64;
    let mut stack: Vec<PathBuf> = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        for item in std::fs::read_dir(dir.join(&rel))? {
            let item = item?;
            let name = item.file_name().to_string_lossy().into_owned();
            let path = rel.join(&name);
            let shown = path.to_string_lossy().replace('\\', "/");
            let kind = item.file_type()?;
            if rel.as_os_str().is_empty() && name == ".git" {
                continue;
            }
            let always =
                rel.as_os_str().is_empty() && (name == "Dockerfile" || name == ".dockerignore");
            if !always && ignore.excludes(&shown) {
                continue;
            }
            if kind.is_symlink() {
                return Err(Error::Invalid(format!(
                    "{shown} is a symbolic link; copy the file in, or list it in .dockerignore"
                )));
            }
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                let meta = item.metadata()?;
                total += meta.len();
                if total > CONTEXT_MAX {
                    return Err(Error::Invalid(format!(
                        "the build context is over {} MiB; list large paths in .dockerignore",
                        CONTEXT_MAX >> 20
                    )));
                }
                entries.push(Entry {
                    name: shown,
                    data: std::fs::read(item.path())?,
                    executable: is_executable(&meta),
                });
            }
        }
    }
    Ok(Context {
        entries,
        dockerfile,
    })
}

/// Whether a context file keeps its executable bit in the image. Windows has no such bit, so
/// there a file is plain unless the Dockerfile sets its mode (`COPY --chmod`, `RUN chmod`).
#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    false
}

/// Whether the Dockerfile gets `lambox-init`: it names it (a `COPY` of it, or the `ENTRYPOINT`),
/// or its image is `lambox-base`, which has it.
pub fn mentions_lambox_init(dockerfile: &str) -> bool {
    from_lambox_base(dockerfile)
        || dockerfile
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with('#'))
            .any(|l| l.contains("lambox-init"))
}

/// Whether the Dockerfile's final stage starts `FROM` a `lambox-base` image, of any registry
/// and tag, which already has `lambox-init` as its entrypoint.
pub fn from_lambox_base(dockerfile: &str) -> bool {
    dockerfile
        .lines()
        .filter_map(|l| {
            let mut words = l.split_whitespace();
            words
                .next()
                .filter(|w| w.eq_ignore_ascii_case("FROM"))
                .and_then(|_| words.find(|w| !w.starts_with("--")))
        })
        .next_back()
        .is_some_and(|image| {
            let name = image.rsplit('/').next().unwrap_or(image);
            let name = name.split(['@', ':']).next().unwrap_or(name);
            name == "lambox-base"
        })
}

/// Package `ctx`, with `lambox_init` added as `./lambox-init` when given (checked first, for
/// `arch`). A file of that name already in the directory is replaced.
pub fn package(mut ctx: Context, lambox_init: Option<Vec<u8>>, arch: Arch) -> Result<Package> {
    if let Some(bin) = lambox_init {
        check_static(&bin, arch).map_err(|why| {
            Error::Invalid(format!(
                "the lambox-init binary cannot run in a MicroVM: {why}"
            ))
        })?;
        ctx.entries.retain(|e| e.name != LAMBOX_INIT_NAME);
        ctx.entries.push(Entry {
            name: LAMBOX_INIT_NAME.into(),
            data: bin,
            executable: true,
        });
    }
    let files = ctx.entries.len();
    let bytes = ctx.entries.iter().map(|e| e.data.len() as u64).sum();
    let zip = zip(ctx.entries)?;
    let sha256 = sha256_hex(&zip);
    Ok(Package {
        zip,
        sha256,
        files,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal 64-bit ELF: a header, `ph` program headers, and an optional dynamic section.
    fn elf(machine: u16, ph: &[u32], needed: bool) -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b[..4].copy_from_slice(b"\x7fELF");
        b[4] = 2;
        b[5] = 1;
        b[18..20].copy_from_slice(&machine.to_le_bytes());
        b[32..40].copy_from_slice(&64u64.to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes());
        b[56..58].copy_from_slice(&(ph.len() as u16).to_le_bytes());
        let dyn_at = 64 + 56 * ph.len();
        for kind in ph {
            let mut h = vec![0u8; 56];
            h[..4].copy_from_slice(&kind.to_le_bytes());
            if *kind == PT_DYNAMIC {
                h[8..16].copy_from_slice(&(dyn_at as u64).to_le_bytes());
                h[32..40].copy_from_slice(&32u64.to_le_bytes());
            }
            b.extend(h);
        }
        let mut d = vec![0u8; 32];
        let tag: i64 = if needed { DT_NEEDED } else { 0x6fff_fffb }; // DT_FLAGS_1, harmless
        d[..8].copy_from_slice(&tag.to_le_bytes());
        b.extend(d);
        b
    }

    #[test]
    fn only_static_binaries_of_the_images_architecture_pass() {
        use Arch::{Arm64, X86_64};
        for (arch, machine) in [(Arm64, EM_AARCH64), (X86_64, EM_X86_64)] {
            assert!(
                check_static(&elf(machine, &[1, 1], false), arch).is_ok(),
                "static"
            );
            assert!(
                check_static(&elf(machine, &[1, PT_DYNAMIC], false), arch).is_ok(),
                "static-pie"
            );
            let dynamic = check_static(&elf(machine, &[1, PT_DYNAMIC], true), arch).unwrap_err();
            assert!(dynamic.contains("shared library"), "{dynamic}");
            let interp = check_static(&elf(machine, &[PT_INTERP, 1], false), arch).unwrap_err();
            assert!(interp.contains("interpreter"), "{interp}");
            assert!(check_static(b"#!/bin/sh\n", arch).is_err());
            assert!(
                check_static(&elf(machine, &[1], false)[..40], arch).is_err(),
                "truncated"
            );
        }
        // A binary of the other architecture is refused, and the message names both.
        let x86_for_arm = check_static(&elf(EM_X86_64, &[1], false), Arm64).unwrap_err();
        assert!(
            x86_for_arm.contains("built for x86_64") && x86_for_arm.contains("image is arm64"),
            "{x86_for_arm}"
        );
        assert!(x86_for_arm.contains("needs aarch64"), "{x86_for_arm}");
        let arm_for_x86 = check_static(&elf(EM_AARCH64, &[1], false), X86_64).unwrap_err();
        assert!(
            arm_for_x86.contains("built for aarch64") && arm_for_x86.contains("image is x86_64"),
            "{arm_for_x86}"
        );
        let other = check_static(&elf(243, &[1], false), X86_64).unwrap_err();
        assert!(other.contains("ELF machine 243"), "{other}");
    }

    #[test]
    fn arch_prints_and_names_its_target() {
        assert_eq!(Arch::X86_64.to_string(), "x86_64");
        assert_eq!(Arch::X86_64.musl_target(), "x86_64-unknown-linux-musl");
        assert_eq!(Arch::Arm64.machine_name(), "aarch64");
    }

    #[test]
    fn the_real_lambox_init_passes_when_it_was_built() {
        // The musl build image/probe/build-init.sh makes, when this checkout has one.
        for arch in [Arch::Arm64, Arch::X86_64] {
            let path = format!(
                "{}/../../target/{}/release/lambox-init",
                env!("CARGO_MANIFEST_DIR"),
                arch.musl_target()
            );
            if let Ok(bin) = std::fs::read(path) {
                assert_eq!(check_static(&bin, arch), Ok(()));
            }
        }
    }

    #[test]
    fn dockerignore_rules_follow_docker() {
        let ig = Ignore::parse(
            "# comment\nnode_modules\n*.log\n/build/\n**/secret*\n!keep.log\ndocs/**/*.png\n",
        );
        assert!(ig.excludes("node_modules"));
        assert!(
            ig.excludes("node_modules/a/b.js"),
            "inside an excluded directory"
        );
        assert!(
            !ig.excludes("src/node_modules"),
            "a bare name matches at the root only"
        );
        assert!(ig.excludes("app.log"));
        assert!(!ig.excludes("keep.log"), "a later ! rule wins");
        assert!(!ig.excludes("logs/app.log"), "* does not cross /");
        assert!(ig.excludes("build/out"));
        assert!(ig.excludes("a/b/secret.txt") && ig.excludes("secret"));
        assert!(ig.excludes("docs/x/y/z.png") && ig.excludes("docs/z.png"));
        assert!(!ig.excludes("docs/z.svg"));
        assert!(!ig.excludes("src/main.rs"));
        assert!(!Ignore::parse("").excludes("anything"));
    }

    fn entry(name: &str, data: &[u8]) -> Entry {
        Entry {
            name: name.into(),
            data: data.to_vec(),
            executable: false,
        }
    }

    #[test]
    fn zips_are_deterministic_and_readable() {
        let a = zip(vec![
            entry("b.txt", b"two"),
            entry("a/x.txt", b"one one one one"),
        ])
        .unwrap();
        let b = zip(vec![
            entry("a/x.txt", b"one one one one"),
            entry("b.txt", b"two"),
        ])
        .unwrap();
        assert_eq!(sha256_hex(&a), sha256_hex(&b), "order does not matter");
        let c = zip(vec![
            entry("a/x.txt", b"one one one ONE"),
            entry("b.txt", b"two"),
        ])
        .unwrap();
        assert_ne!(sha256_hex(&a), sha256_hex(&c), "content does");
        // The end record counts two entries, and its central directory offset points at one.
        let end = a.len() - 22;
        assert_eq!(u32_at(&a, end), Some(0x0605_4b50));
        assert_eq!(u16_at(&a, end + 10), Some(2));
        let cd = u32_at(&a, end + 16).unwrap() as usize;
        assert_eq!(u32_at(&a, cd), Some(0x0201_4b50));
        // The first entry is a/x.txt, deflated, and inflates back.
        assert_eq!(&a[30..37], b"a/x.txt");
        let csize = u32_at(&a, 18).unwrap() as usize;
        let mut out = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::DeflateDecoder::new(&a[37..37 + csize]),
            &mut out,
        )
        .unwrap();
        assert_eq!(out, b"one one one one");
        assert_eq!(u32_at(&a, 14), Some(crc32fast::hash(b"one one one one")));
    }

    #[test]
    fn executables_keep_their_mode() {
        let z = zip(vec![Entry {
            name: "run".into(),
            data: b"x".to_vec(),
            executable: true,
        }])
        .unwrap();
        let cd = u32_at(&z, z.len() - 22 + 16).unwrap() as usize;
        assert_eq!(u32_at(&z, cd + 38).map(|m| m >> 16), Some(0o100755));
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lambox-package-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_directory_becomes_a_context() {
        let d = scratch("ctx");
        std::fs::write(
            d.join("Dockerfile"),
            "FROM x\nCOPY lambox-init /usr/local/bin/lambox-init\n",
        )
        .unwrap();
        std::fs::write(d.join(".dockerignore"), "*.log\ncache\n").unwrap();
        std::fs::write(d.join("app.py"), "print(1)").unwrap();
        std::fs::write(d.join("debug.log"), "noise").unwrap();
        std::fs::create_dir_all(d.join("cache/deep")).unwrap();
        std::fs::write(d.join("cache/deep/blob"), "big").unwrap();
        std::fs::create_dir_all(d.join(".git")).unwrap();
        std::fs::write(d.join(".git/HEAD"), "ref").unwrap();
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(d.join("src/lib.py"), "x = 1").unwrap();
        let ctx = read_context(&d).unwrap();
        let mut names: Vec<&str> = ctx.entries.iter().map(|e| e.name.as_str()).collect();
        names.sort();
        assert_eq!(
            names,
            [".dockerignore", "Dockerfile", "app.py", "src/lib.py"]
        );
        assert!(mentions_lambox_init(&ctx.dockerfile));
        assert!(!mentions_lambox_init(
            "FROM x\n# lambox-init later\nCMD [\"app\"]\n"
        ));
        for base in [
            "FROM ghcr.io/bnusunny/lambox-base:0\nCOPY app.py /app/\n",
            "from --platform=linux/arm64 lambox-base@sha256:ab AS final\n",
            "FROM x AS build\nFROM lambox-base:0.1.0\n",
        ] {
            assert!(from_lambox_base(base), "{base}");
            assert!(mentions_lambox_init(base), "{base}");
        }
        for other in [
            "FROM lambox-base:0 AS build\nFROM x\n",
            "FROM ghcr.io/x/not-lambox-base:0\n",
            "FROM x\n# FROM lambox-base\nCOPY lambox-base /x\n",
        ] {
            assert!(!from_lambox_base(other), "{other}");
        }
        std::os::unix::fs::symlink(d.join("app.py"), d.join("link.py")).unwrap();
        assert!(
            read_context(&d)
                .unwrap_err()
                .to_string()
                .contains("symbolic link")
        );
        std::fs::remove_dir_all(&d).unwrap();
        assert!(
            read_context(&scratch("empty"))
                .unwrap_err()
                .to_string()
                .contains("no readable Dockerfile")
        );
    }

    #[test]
    fn packaging_adds_a_checked_lambox_init() {
        let ctx = || Context {
            entries: vec![entry("Dockerfile", b"FROM x"), entry("lambox-init", b"old")],
            dockerfile: "FROM x".into(),
        };
        let p = package(ctx(), Some(elf(EM_AARCH64, &[1], false)), Arch::Arm64).unwrap();
        assert_eq!(p.files, 2, "the directory's own lambox-init is replaced");
        assert!(
            package(ctx(), Some(b"not a binary".to_vec()), Arch::Arm64)
                .unwrap_err()
                .to_string()
                .contains("cannot run in a MicroVM")
        );
        let same = package(ctx(), Some(elf(EM_AARCH64, &[1], false)), Arch::Arm64).unwrap();
        assert_eq!(p.sha256, same.sha256);
        assert_eq!(package(ctx(), None, Arch::Arm64).unwrap().files, 2);
        // The arch the image is built for decides which binary is accepted.
        let x86 = elf(EM_X86_64, &[1], false);
        assert!(package(ctx(), Some(x86.clone()), Arch::X86_64).is_ok());
        let err = package(ctx(), Some(x86), Arch::Arm64)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("built for x86_64") && err.contains("image is arm64"),
            "{err}"
        );
        let err = package(ctx(), Some(elf(EM_AARCH64, &[1], false)), Arch::X86_64)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("built for aarch64") && err.contains("image is x86_64"),
            "{err}"
        );
    }
}
