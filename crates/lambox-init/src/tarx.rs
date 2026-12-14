//! Tar upload and download (protocol draft, section 7). Blocking code, run on the blocking
//! pool.
//!
//! Member names come from an archive, not from the caller's intent, so extraction never
//! resolves a path by string. Absolute names, `..`, devices and FIFOs are refused up front.
//! Then every step opens exactly one plain component relative to the directory before it,
//! with `O_NOFOLLOW` (see `open_beneath`), so no symlink on the way is ever followed,
//! including symlinks that were in the target directory before the upload. Links are created
//! only when their targets stay beneath the target directory.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Component, Path, PathBuf};

use rustix::fs::{AtFlags, CWD, Mode, OFlags, Timespec, Timestamps};
use rustix::io::Errno;

/// Owner to give created files: `None` keeps the daemon's own.
pub type Owner = Option<(u32, u32)>;

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub members: u64,
    pub bytes: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub members: u64,
    pub bytes: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Kind {
    /// The archive asks for something not allowed (or is malformed).
    Invalid,
    Limit,
    Denied,
    NotFound,
    Io,
}

#[derive(Debug)]
pub struct Error {
    pub kind: Kind,
    pub message: String,
    pub written: Stats,
}

pub(crate) fn io_kind(e: &io::Error) -> Kind {
    if e.kind() == io::ErrorKind::InvalidInput {
        return Kind::Invalid;
    }
    match e.raw_os_error().map(Errno::from_raw_os_error) {
        Some(Errno::ACCESS | Errno::PERM | Errno::ROFS) => Kind::Denied,
        Some(Errno::NOENT) => Kind::NotFound,
        // ELOOP or ENOTDIR: a symlink where a file or directory was expected.
        Some(
            Errno::XDEV
            | Errno::LOOP
            | Errno::NOTDIR
            | Errno::ISDIR
            | Errno::EXIST
            | Errno::NOTEMPTY,
        ) => Kind::Invalid,
        _ => Kind::Io,
    }
}

/// A member name as a relative path of plain components, or why it is refused.
pub fn clean_member(name: &Path) -> Result<PathBuf, String> {
    let mut out = PathBuf::new();
    for component in name.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => return Err(format!("{name:?} contains '..'")),
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("{name:?} is absolute"));
            }
        }
    }
    Ok(out)
}

/// Whether a symlink at `member` pointing to `target` stays beneath the extraction root.
pub fn link_target_beneath(member: &Path, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }
    let mut depth: i64 = member.components().count() as i64 - 1;
    for component in target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

/// Whether `name` is exactly one plain path component: no `/`, not `.` or `..`.
fn single_component(name: &Path) -> bool {
    let mut parts = name.components();
    matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    )
}

/// Open one name in `dir` without following a symlink. Every caller passes a single plain
/// component, so there is no `..` or `/` to escape through, and `O_NOFOLLOW` refuses a
/// symlink at this step. Walking a path one component at a time this way gives the same
/// guarantee as `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`, without needing a
/// syscall that seccomp filters can hide (measured: a sandbox returned `ENOSYS` for it).
pub(crate) fn open_beneath(
    dir: impl AsFd,
    name: &Path,
    flags: OFlags,
    mode: Mode,
) -> io::Result<OwnedFd> {
    if !single_component(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name:?} is not a single path component"),
        ));
    }
    Ok(rustix::fs::openat(
        dir,
        name,
        flags | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        mode,
    )?)
}

fn chown_fd(fd: impl AsFd, owner: Owner) -> io::Result<()> {
    if let Some((uid, gid)) = owner {
        rustix::fs::fchown(
            fd,
            Some(rustix::fs::Uid::from_raw(uid)),
            Some(rustix::fs::Gid::from_raw(gid)),
        )?;
    }
    Ok(())
}

/// Open (creating as needed) each directory of `rel` beneath `root`, returning the last one.
fn ensure_dirs(root: &OwnedFd, rel: &Path, owner: Owner) -> io::Result<OwnedFd> {
    let mut current = rustix::io::fcntl_dupfd_cloexec(root, 0)?;
    for part in rel.components() {
        let part = Path::new(part.as_os_str());
        let next = match open_beneath(
            &current,
            part,
            OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                rustix::fs::mkdirat(&current, part, Mode::from_raw_mode(0o755))?;
                let fd = open_beneath(
                    &current,
                    part,
                    OFlags::RDONLY | OFlags::DIRECTORY,
                    Mode::empty(),
                )?;
                chown_fd(&fd, owner)?;
                fd
            }
            Err(e) => return Err(e),
        };
        current = next;
    }
    Ok(current)
}

/// Run `make`; if the name exists and is not a directory, remove it and run `make` once more.
/// `unlinkat` never follows a symlink, so a pre-existing symlink is replaced, not written
/// through.
fn replacing<T>(
    dir: &OwnedFd,
    name: &Path,
    mut make: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    match make() {
        Err(e)
            if matches!(
                e.raw_os_error().map(Errno::from_raw_os_error),
                Some(Errno::EXIST | Errno::LOOP)
            ) =>
        {
            rustix::fs::unlinkat(dir, name, AtFlags::empty())?;
            make()
        }
        other => other,
    }
}

fn set_mtime(fd: impl AsFd, mtime: u64) -> io::Result<()> {
    let t = Timespec {
        tv_sec: mtime as i64,
        tv_nsec: 0,
    };
    rustix::fs::futimens(
        fd,
        &Timestamps {
            last_access: t,
            last_modification: t,
        },
    )?;
    Ok(())
}

/// Extract `archive` beneath the directory `root`.
pub fn extract(
    root: &Path,
    archive: impl Read,
    owner: Owner,
    limits: Limits,
) -> Result<Stats, Error> {
    let mut stats = Stats::default();
    let mut dir_modes: Vec<(PathBuf, u32)> = Vec::new();
    let fail = |kind: Kind, message: String, stats: Stats| Error {
        kind,
        message,
        written: stats,
    };
    let root_fd = rustix::fs::openat(
        CWD,
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| {
        let e = io::Error::from(e);
        fail(
            io_kind(&e),
            format!("cannot open {}: {e}", root.display()),
            stats,
        )
    })?;

    let mut archive = tar::Archive::new(archive);
    let entries = archive
        .entries()
        .map_err(|e| fail(Kind::Invalid, format!("not a tar stream: {e}"), stats))?;
    for entry in entries {
        let mut entry =
            entry.map_err(|e| fail(Kind::Invalid, format!("bad tar member: {e}"), stats))?;
        if stats.members >= limits.members {
            return Err(fail(
                Kind::Limit,
                format!("more than {} members", limits.members),
                stats,
            ));
        }
        let raw_name = entry
            .path()
            .map_err(|e| fail(Kind::Invalid, format!("bad member name: {e}"), stats))?
            .into_owned();
        let rel = clean_member(&raw_name).map_err(|m| fail(Kind::Invalid, m, stats))?;
        let kind = entry.header().entry_type();
        let mode = entry.header().mode().unwrap_or(0o644);
        let mtime = entry.header().mtime().unwrap_or(0);
        let (Some(name), parent) = (
            rel.file_name().map(PathBuf::from),
            rel.parent().unwrap_or(Path::new("")),
        ) else {
            if kind.is_dir() {
                continue; // "./" itself
            }
            return Err(fail(
                Kind::Invalid,
                format!("{raw_name:?} has no name"),
                stats,
            ));
        };
        let io_fail = |e: io::Error, stats: Stats| {
            fail(io_kind(&e), format!("{}: {e}", rel.display()), stats)
        };
        let dir = ensure_dirs(&root_fd, parent, owner).map_err(|e| io_fail(e, stats))?;

        if kind.is_file() || kind == tar::EntryType::Continuous {
            let size = entry.header().size().unwrap_or(0);
            if stats.bytes + size > limits.bytes {
                return Err(fail(
                    Kind::Limit,
                    format!("more than {} bytes", limits.bytes),
                    stats,
                ));
            }
            let fd = replacing(&dir, &name, || {
                open_beneath(
                    &dir,
                    &name,
                    OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC,
                    Mode::from_raw_mode(0o600),
                )
            })
            .map_err(|e| io_fail(e, stats))?;
            let mut file = File::from(fd);
            let copied =
                io::copy(&mut (&mut entry).take(size), &mut file).map_err(|e| io_fail(e, stats))?;
            // Set-id bits are dropped: an archive does not get to make setuid programs.
            rustix::fs::fchmod(&file, Mode::from_raw_mode(mode & 0o777))
                .map_err(|e| io_fail(e.into(), stats))?;
            chown_fd(&file, owner).map_err(|e| io_fail(e, stats))?;
            set_mtime(&file, mtime).map_err(|e| io_fail(e, stats))?;
            stats.bytes += copied;
        } else if kind.is_dir() {
            match rustix::fs::mkdirat(&dir, &name, Mode::from_raw_mode(0o700)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(io_fail(e.into(), stats)),
            }
            let fd = open_beneath(
                &dir,
                &name,
                OFlags::RDONLY | OFlags::DIRECTORY,
                Mode::empty(),
            )
            .map_err(|e| io_fail(e, stats))?;
            chown_fd(&fd, owner).map_err(|e| io_fail(e, stats))?;
            // Applied after every member is written, as GNU tar does: a mode without the
            // owner's write or search bit would otherwise block the directory's own members.
            dir_modes.push((rel.clone(), mode & 0o1777));
        } else if kind.is_symlink() {
            let target = entry
                .link_name()
                .map_err(|e| fail(Kind::Invalid, format!("bad link name: {e}"), stats))?
                .ok_or_else(|| {
                    fail(
                        Kind::Invalid,
                        format!("{} has no link target", rel.display()),
                        stats,
                    )
                })?
                .into_owned();
            if !link_target_beneath(&rel, &target) {
                return Err(fail(
                    Kind::Invalid,
                    format!(
                        "symlink {} -> {} leaves the target",
                        rel.display(),
                        target.display()
                    ),
                    stats,
                ));
            }
            replacing(&dir, &name, || {
                rustix::fs::symlinkat(&target, &dir, &name).map_err(io::Error::from)
            })
            .map_err(|e| io_fail(e, stats))?;
            if let Some((uid, gid)) = owner {
                rustix::fs::chownat(
                    &dir,
                    &name,
                    Some(rustix::fs::Uid::from_raw(uid)),
                    Some(rustix::fs::Gid::from_raw(gid)),
                    AtFlags::SYMLINK_NOFOLLOW,
                )
                .map_err(|e| io_fail(e.into(), stats))?;
            }
        } else if kind.is_hard_link() {
            let target = entry
                .link_name()
                .map_err(|e| fail(Kind::Invalid, format!("bad link name: {e}"), stats))?
                .ok_or_else(|| {
                    fail(
                        Kind::Invalid,
                        format!("{} has no link target", rel.display()),
                        stats,
                    )
                })?
                .into_owned();
            // Hard link targets are archive paths, relative to the root.
            let source = clean_member(&target)
                .map_err(|m| fail(Kind::Invalid, format!("hard link target {m}"), stats))?;
            let (Some(source_name), source_parent) =
                (source.file_name(), source.parent().unwrap_or(Path::new("")))
            else {
                return Err(fail(
                    Kind::Invalid,
                    format!("hard link {} has an empty target", rel.display()),
                    stats,
                ));
            };
            let mut source_dir = rustix::io::fcntl_dupfd_cloexec(&root_fd, 0)
                .map_err(|e| io_fail(e.into(), stats))?;
            for part in source_parent.components() {
                source_dir = open_beneath(
                    &source_dir,
                    Path::new(part.as_os_str()),
                    OFlags::RDONLY | OFlags::DIRECTORY,
                    Mode::empty(),
                )
                .map_err(|e| io_fail(e, stats))?;
            }
            replacing(&dir, &name, || {
                rustix::fs::linkat(&source_dir, source_name, &dir, &name, AtFlags::empty())
                    .map_err(io::Error::from)
            })
            .map_err(|e| io_fail(e, stats))?;
        } else if matches!(
            kind,
            tar::EntryType::Char | tar::EntryType::Block | tar::EntryType::Fifo
        ) {
            return Err(fail(
                Kind::Invalid,
                format!("{} is a device or FIFO", rel.display()),
                stats,
            ));
        } else {
            return Err(fail(
                Kind::Invalid,
                format!("{} has an unsupported member type {kind:?}", rel.display()),
                stats,
            ));
        }
        stats.members += 1;
    }
    // Deepest first, so a parent's restrictive mode cannot block reaching its children.
    dir_modes.sort_by_key(|(rel, _)| std::cmp::Reverse(rel.components().count()));
    for (rel, mode) in dir_modes {
        let mut fd = rustix::io::fcntl_dupfd_cloexec(&root_fd, 0)
            .map_err(|e| fail(Kind::Io, e.to_string(), stats))?;
        for part in rel.components() {
            fd = open_beneath(
                &fd,
                Path::new(part.as_os_str()),
                OFlags::RDONLY | OFlags::DIRECTORY,
                Mode::empty(),
            )
            .map_err(|e| fail(io_kind(&e), format!("{}: {e}", rel.display()), stats))?;
        }
        rustix::fs::fchmod(&fd, Mode::from_raw_mode(mode))
            .map_err(|e| fail(Kind::Io, format!("{}: {e}", rel.display()), stats))?;
    }
    Ok(stats)
}

/// Write a tar of `path` to `out`. A directory's contents are named relative to it (as
/// `tar -C path .` would, without the `./`); a single file is named by its base name.
/// Symlinks are stored as symlinks. Sockets, devices and FIFOs are skipped.
pub fn archive(path: &Path, out: impl Write, limits: Limits) -> Result<Stats, Error> {
    let mut stats = Stats::default();
    let mut builder = tar::Builder::new(out);
    builder.follow_symlinks(false);
    let meta = std::fs::symlink_metadata(path).map_err(|e| Error {
        kind: io_kind(&e),
        message: format!("{}: {e}", path.display()),
        written: stats,
    })?;
    if meta.is_dir() {
        walk(&mut builder, path, Path::new(""), &mut stats, limits)?;
    } else {
        let name = path
            .file_name()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("file"));
        add(&mut builder, path, &name, &meta, &mut stats, limits)?;
    }
    builder
        .into_inner()
        .and_then(|mut w| w.flush())
        .map_err(|e| Error {
            kind: Kind::Io,
            message: format!("finishing the tar: {e}"),
            written: stats,
        })?;
    Ok(stats)
}

fn add<W: Write>(
    builder: &mut tar::Builder<W>,
    path: &Path,
    name: &Path,
    meta: &std::fs::Metadata,
    stats: &mut Stats,
    limits: Limits,
) -> Result<(), Error> {
    let kind = meta.file_type();
    if !(kind.is_file() || kind.is_dir() || kind.is_symlink()) {
        return Ok(());
    }
    if stats.members >= limits.members {
        return Err(Error {
            kind: Kind::Limit,
            message: format!("more than {} members", limits.members),
            written: *stats,
        });
    }
    if kind.is_file() && stats.bytes + meta.len() > limits.bytes {
        return Err(Error {
            kind: Kind::Limit,
            message: format!("more than {} bytes", limits.bytes),
            written: *stats,
        });
    }
    builder
        .append_path_with_name(path, name)
        .map_err(|e| Error {
            kind: io_kind(&e),
            message: format!("{}: {e}", path.display()),
            written: *stats,
        })?;
    stats.members += 1;
    if kind.is_file() {
        stats.bytes += meta.len();
    }
    Ok(())
}

fn walk<W: Write>(
    builder: &mut tar::Builder<W>,
    dir: &Path,
    rel: &Path,
    stats: &mut Stats,
    limits: Limits,
) -> Result<(), Error> {
    let read = std::fs::read_dir(dir).map_err(|e| Error {
        kind: io_kind(&e),
        message: format!("{}: {e}", dir.display()),
        written: *stats,
    })?;
    let mut names: Vec<_> = read.filter_map(|e| e.ok().map(|e| e.file_name())).collect();
    names.sort();
    for name in names {
        let path = dir.join(&name);
        let child = rel.join(&name);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        add(builder, &path, &child, &meta, stats, limits)?;
        if meta.is_dir() {
            walk(builder, &path, &child, stats, limits)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_names_must_be_plain_relative_paths() {
        assert_eq!(clean_member(Path::new("./a/b")).unwrap(), Path::new("a/b"));
        assert_eq!(clean_member(Path::new("a//b/")).unwrap(), Path::new("a/b"));
        assert!(clean_member(Path::new("../x")).is_err());
        assert!(clean_member(Path::new("a/../../x")).is_err());
        assert!(clean_member(Path::new("/etc/passwd")).is_err());
    }

    #[test]
    fn symlink_targets_must_stay_beneath_the_root() {
        assert!(link_target_beneath(Path::new("a/link"), Path::new("../b")));
        assert!(link_target_beneath(
            Path::new("link"),
            Path::new("sub/file")
        ));
        assert!(!link_target_beneath(Path::new("link"), Path::new("../x")));
        assert!(!link_target_beneath(
            Path::new("a/link"),
            Path::new("../../x")
        ));
        assert!(!link_target_beneath(
            Path::new("a/link"),
            Path::new("x/../../../y")
        ));
        assert!(!link_target_beneath(Path::new("link"), Path::new("/etc")));
    }

    // --------------------------------------------------------------- extract and archive

    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const NO_LIMIT: Limits = Limits {
        members: 1_000,
        bytes: 1 << 30,
    };

    /// A scratch directory that goes away with it.
    struct Tmp(PathBuf);

    impl Tmp {
        fn new() -> Tmp {
            static N: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "lambox-tarx-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Tmp(dir)
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            // Directories the tests made read-only must be writable to be removed.
            let _ = std::process::Command::new("chmod")
                .args(["-R", "u+rwx"])
                .arg(&self.0)
                .status();
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn is_root() -> bool {
        rustix::process::geteuid().as_raw() == 0
    }

    /// A header whose name and link name are written as given, with none of the library's
    /// checks on `..` or absolute paths, as a hostile archive would have them.
    fn header(name: &str, kind: tar::EntryType, size: u64, link: Option<&str>) -> tar::Header {
        let mut h = tar::Header::new_gnu();
        h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        if let Some(link) = link {
            h.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
        }
        h.set_entry_type(kind);
        h.set_size(size);
        h.set_mode(if kind.is_dir() { 0o755 } else { 0o644 });
        h.set_mtime(1_700_000_000);
        h.set_cksum();
        h
    }

    #[allow(clippy::large_enum_variant)]
    enum Member<'a> {
        File(&'a str, &'a [u8]),
        FileMode(&'a str, u32, &'a [u8]),
        Dir(&'a str, u32),
        Symlink(&'a str, &'a str),
        Hardlink(&'a str, &'a str),
        Raw(tar::Header),
    }

    fn tarball(members: &[Member]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for m in members {
            match m {
                Member::File(n, data) => {
                    b.append(
                        &header(n, tar::EntryType::Regular, data.len() as u64, None),
                        *data,
                    )
                    .unwrap();
                }
                Member::FileMode(n, mode, data) => {
                    let mut h = header(n, tar::EntryType::Regular, data.len() as u64, None);
                    h.set_mode(*mode);
                    h.set_cksum();
                    b.append(&h, *data).unwrap();
                }
                Member::Dir(n, mode) => {
                    let mut h = header(n, tar::EntryType::Directory, 0, None);
                    h.set_mode(*mode);
                    h.set_cksum();
                    b.append(&h, std::io::empty()).unwrap();
                }
                Member::Symlink(n, t) => {
                    b.append(
                        &header(n, tar::EntryType::Symlink, 0, Some(t)),
                        std::io::empty(),
                    )
                    .unwrap();
                }
                Member::Hardlink(n, t) => {
                    b.append(
                        &header(n, tar::EntryType::Link, 0, Some(t)),
                        std::io::empty(),
                    )
                    .unwrap();
                }
                Member::Raw(h) => b.append(h, std::io::empty()).unwrap(),
            }
        }
        b.into_inner().unwrap()
    }

    fn unpack(
        root: &Path,
        members: &[Member],
        owner: Owner,
        limits: Limits,
    ) -> Result<Stats, Error> {
        extract(root, &tarball(members)[..], owner, limits)
    }

    fn refused(result: Result<Stats, Error>) -> Error {
        match result {
            Err(e) => e,
            Ok(stats) => panic!("extracted {stats:?}"),
        }
    }

    #[test]
    fn a_tree_extracts_with_modes_times_and_replaced_names() {
        let tmp = Tmp::new();
        std::fs::write(tmp.path("old"), "old").unwrap();
        symlink("/etc/hostname", tmp.path("viaduct")).unwrap();
        let stats = unpack(
            &tmp.0,
            &[
                Member::Dir("./", 0o755),
                Member::Dir("src/", 0o500),
                Member::File("src/a.txt", b"hello"),
                Member::FileMode("run.sh", 0o4755, b"#!/bin/sh\n"),
                Member::File("old", b"new"),
                // A symlink in the way is replaced, not written through.
                Member::File("viaduct", b"mine"),
                Member::Symlink("src/up", "../old"),
                Member::Hardlink("src/hard", "old"),
                Member::Symlink("src/up", "../run.sh"),
            ],
            None,
            NO_LIMIT,
        )
        .unwrap();
        assert_eq!(stats.members, 8);
        assert_eq!(stats.bytes, 5 + 10 + 3 + 4);
        assert_eq!(
            std::fs::read_to_string(tmp.path("src/a.txt")).unwrap(),
            "hello"
        );
        assert_eq!(std::fs::read_to_string(tmp.path("old")).unwrap(), "new");
        assert_eq!(
            std::fs::read_to_string(tmp.path("viaduct")).unwrap(),
            "mine"
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path("src/hard")).unwrap(),
            "new"
        );
        assert_eq!(
            std::fs::read_link(tmp.path("src/up")).unwrap(),
            Path::new("../run.sh")
        );
        let run = std::fs::metadata(tmp.path("run.sh")).unwrap();
        assert_eq!(run.mode() & 0o7777, 0o755, "set-id bits are dropped");
        assert_eq!(run.mtime(), 1_700_000_000);
        // The directory's own mode is applied after its members were written.
        assert_eq!(
            std::fs::metadata(tmp.path("src")).unwrap().mode() & 0o7777,
            0o500
        );
    }

    #[test]
    fn extracted_files_can_be_given_to_an_owner() {
        let tmp = Tmp::new();
        let (uid, gid) = (
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        );
        let owner = Some((uid, gid));
        unpack(
            &tmp.0,
            &[
                Member::File("deep/er/file", b"x"),
                Member::Dir("made/", 0o755),
                Member::Symlink("deep/link", "er/file"),
            ],
            owner,
            NO_LIMIT,
        )
        .unwrap();
        let meta = std::fs::symlink_metadata(tmp.path("deep/link")).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (uid, gid));
        assert!(tmp.path("made").is_dir());
    }

    #[test]
    fn a_bad_root_or_stream_is_refused() {
        let tmp = Tmp::new();
        let e = refused(extract(
            &tmp.path("missing"),
            &tarball(&[])[..],
            None,
            NO_LIMIT,
        ));
        assert_eq!(e.kind, Kind::NotFound);
        std::fs::write(tmp.path("plain"), "").unwrap();
        let e = refused(extract(
            &tmp.path("plain"),
            &tarball(&[])[..],
            None,
            NO_LIMIT,
        ));
        assert_eq!(e.kind, Kind::Invalid);

        let junk = vec![0x41u8; 2048];
        let e = refused(extract(&tmp.0, &junk[..], None, NO_LIMIT));
        assert_eq!(e.kind, Kind::Invalid);
        assert!(e.message.contains("tar"), "{}", e.message);
        // An empty archive is a valid, empty upload.
        assert_eq!(
            extract(&tmp.0, &tarball(&[])[..], None, NO_LIMIT).unwrap(),
            Stats::default()
        );
    }

    #[test]
    fn members_that_could_escape_or_are_not_files_are_refused() {
        let tmp = Tmp::new();
        let cases: Vec<(Vec<Member>, &str)> = vec![
            (vec![Member::File("../x", b"")], "'..'"),
            (vec![Member::File("/etc/x", b"")], "absolute"),
            (vec![Member::Symlink("l", "../out")], "leaves the target"),
            (vec![Member::Symlink("l", "/etc")], "leaves the target"),
            (
                vec![Member::Raw(header("l", tar::EntryType::Symlink, 0, None))],
                "no link target",
            ),
            (
                vec![Member::Raw(header("l", tar::EntryType::Link, 0, None))],
                "no link target",
            ),
            (vec![Member::Hardlink("h", "../x")], "hard link target"),
            (vec![Member::Hardlink("h", "./")], "empty target"),
            (
                vec![Member::Raw(header("d", tar::EntryType::Char, 0, None))],
                "device or FIFO",
            ),
            (
                vec![Member::Raw(header("f", tar::EntryType::Fifo, 0, None))],
                "device or FIFO",
            ),
            (
                vec![Member::Raw(header("x", tar::EntryType::new(b'Z'), 0, None))],
                "unsupported member type",
            ),
            (
                vec![Member::Raw(header("./", tar::EntryType::Regular, 0, None))],
                "has no name",
            ),
        ];
        for (members, why) in cases {
            let e = refused(unpack(&tmp.0, &members, None, NO_LIMIT));
            assert_eq!(e.kind, Kind::Invalid, "{why}: {}", e.message);
            assert!(e.message.contains(why), "{why}: {}", e.message);
        }
        // Nothing the refused archives named was created.
        assert_eq!(std::fs::read_dir(&tmp.0).unwrap().count(), 0);
    }

    #[test]
    fn a_hard_link_needs_an_existing_source() {
        let tmp = Tmp::new();
        let e = refused(unpack(
            &tmp.0,
            &[Member::Hardlink("h", "nope/file")],
            None,
            NO_LIMIT,
        ));
        assert_eq!(e.kind, Kind::NotFound);
        unpack(
            &tmp.0,
            &[
                Member::File("sub/src", b"data"),
                Member::Hardlink("copy", "./sub/src"),
            ],
            None,
            NO_LIMIT,
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(tmp.path("copy")).unwrap(), "data");
    }

    #[test]
    fn a_symlink_already_in_the_way_is_never_followed() {
        let tmp = Tmp::new();
        let outside = Tmp::new();
        symlink(&outside.0, tmp.path("exit")).unwrap();
        let e = refused(unpack(
            &tmp.0,
            &[Member::File("exit/pwned", b"x")],
            None,
            NO_LIMIT,
        ));
        assert_eq!(e.kind, Kind::Invalid);
        assert!(!outside.path("pwned").exists());
        // A directory member where a symlink is.
        let e = refused(unpack(
            &tmp.0,
            &[Member::Dir("exit/", 0o755)],
            None,
            NO_LIMIT,
        ));
        assert_eq!(e.kind, Kind::Invalid);
        // A directory member where a file is: mkdir says it exists, open says not a directory.
        std::fs::write(tmp.path("file"), "").unwrap();
        let e = refused(unpack(
            &tmp.0,
            &[Member::Dir("file/", 0o755)],
            None,
            NO_LIMIT,
        ));
        assert_eq!(e.kind, Kind::Invalid);
    }

    #[test]
    fn limits_stop_an_upload_and_report_what_was_written() {
        let tmp = Tmp::new();
        let members = [
            Member::File("a", b"12345"),
            Member::File("b", b"12345"),
            Member::File("c", b"12345"),
        ];
        let e = refused(unpack(
            &tmp.0,
            &members,
            None,
            Limits {
                members: 2,
                bytes: 1 << 20,
            },
        ));
        assert_eq!(e.kind, Kind::Limit);
        assert_eq!(
            e.written,
            Stats {
                members: 2,
                bytes: 10
            }
        );
        let e = refused(unpack(
            &tmp.0,
            &members,
            None,
            Limits {
                members: 10,
                bytes: 12,
            },
        ));
        assert_eq!(e.kind, Kind::Limit);
        assert_eq!(e.written.members, 2);
    }

    #[test]
    fn a_read_only_target_is_denied() {
        if is_root() {
            return;
        }
        let tmp = Tmp::new();
        std::fs::set_permissions(&tmp.0, std::fs::Permissions::from_mode(0o500)).unwrap();
        let e = refused(unpack(&tmp.0, &[Member::File("a", b"x")], None, NO_LIMIT));
        assert_eq!(e.kind, Kind::Denied);
        let e = refused(unpack(&tmp.0, &[Member::Dir("d/", 0o755)], None, NO_LIMIT));
        assert_eq!(e.kind, Kind::Denied);
        let e = refused(unpack(&tmp.0, &[Member::File("d/a", b"x")], None, NO_LIMIT));
        assert_eq!(e.kind, Kind::Denied);
        let e = refused(unpack(&tmp.0, &[Member::Symlink("s", "a")], None, NO_LIMIT));
        assert_eq!(e.kind, Kind::Denied);
    }

    #[test]
    fn errors_map_to_kinds() {
        let kind = |errno: Errno| io_kind(&io::Error::from_raw_os_error(errno.raw_os_error()));
        assert_eq!(kind(Errno::ACCESS), Kind::Denied);
        assert_eq!(kind(Errno::ROFS), Kind::Denied);
        assert_eq!(kind(Errno::PERM), Kind::Denied);
        assert_eq!(kind(Errno::NOENT), Kind::NotFound);
        assert_eq!(kind(Errno::LOOP), Kind::Invalid);
        assert_eq!(kind(Errno::IO), Kind::Io);
        assert_eq!(
            io_kind(&io::Error::new(io::ErrorKind::InvalidInput, "x")),
            Kind::Invalid
        );
        assert_eq!(io_kind(&io::Error::other("x")), Kind::Io);
    }

    fn archive_to_vec(path: &Path, limits: Limits) -> Result<(Stats, Vec<u8>), Error> {
        let mut out = Vec::new();
        archive(path, &mut out, limits).map(|stats| (stats, out))
    }

    fn names_in(bytes: &[u8]) -> Vec<String> {
        tar::Archive::new(bytes)
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().display().to_string())
            .collect()
    }

    #[test]
    fn a_directory_archives_relative_to_itself_and_a_file_by_name() {
        let tmp = Tmp::new();
        std::fs::create_dir_all(tmp.path("tree/sub")).unwrap();
        std::fs::write(tmp.path("tree/sub/b.txt"), "bb").unwrap();
        std::fs::write(tmp.path("tree/a.txt"), "a").unwrap();
        symlink("a.txt", tmp.path("tree/link")).unwrap();
        // Sockets and FIFOs are left out.
        rustix::fs::mknodat(
            CWD,
            tmp.path("tree/fifo"),
            rustix::fs::FileType::Fifo,
            Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        let (stats, bytes) = archive_to_vec(&tmp.path("tree"), NO_LIMIT).unwrap();
        assert_eq!(
            stats,
            Stats {
                members: 4,
                bytes: 3
            }
        );
        assert_eq!(names_in(&bytes), ["a.txt", "link", "sub", "sub/b.txt"]);

        let (stats, bytes) = archive_to_vec(&tmp.path("tree/a.txt"), NO_LIMIT).unwrap();
        assert_eq!(
            stats,
            Stats {
                members: 1,
                bytes: 1
            }
        );
        assert_eq!(names_in(&bytes), ["a.txt"]);
        // And what it wrote extracts back to the same tree.
        let back = Tmp::new();
        let (_, bytes) = archive_to_vec(&tmp.path("tree"), NO_LIMIT).unwrap();
        extract(&back.0, &bytes[..], None, NO_LIMIT).unwrap();
        assert_eq!(
            std::fs::read_to_string(back.path("sub/b.txt")).unwrap(),
            "bb"
        );
    }

    #[test]
    fn archive_limits_and_failures_are_reported() {
        let tmp = Tmp::new();
        std::fs::create_dir_all(tmp.path("tree")).unwrap();
        std::fs::write(tmp.path("tree/a"), "12345").unwrap();
        std::fs::write(tmp.path("tree/b"), "12345").unwrap();
        let e = archive_to_vec(
            &tmp.path("tree"),
            Limits {
                members: 1,
                bytes: 1 << 20,
            },
        )
        .unwrap_err();
        assert_eq!((e.kind, e.written.members), (Kind::Limit, 1));
        let e = archive_to_vec(
            &tmp.path("tree"),
            Limits {
                members: 10,
                bytes: 7,
            },
        )
        .unwrap_err();
        assert_eq!((e.kind, e.written.bytes), (Kind::Limit, 5));
        let e = archive_to_vec(&tmp.path("missing"), NO_LIMIT).unwrap_err();
        assert_eq!(e.kind, Kind::NotFound);
    }

    #[test]
    fn unreadable_sources_are_denied() {
        if is_root() {
            return;
        }
        let tmp = Tmp::new();
        std::fs::create_dir_all(tmp.path("tree/closed")).unwrap();
        std::fs::write(tmp.path("tree/secret"), "x").unwrap();
        std::fs::set_permissions(
            tmp.path("tree/secret"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        let e = archive_to_vec(&tmp.path("tree"), NO_LIMIT).unwrap_err();
        assert_eq!(e.kind, Kind::Denied);
        std::fs::remove_file(tmp.path("tree/secret")).unwrap();
        std::fs::set_permissions(
            tmp.path("tree/closed"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        let e = archive_to_vec(&tmp.path("tree"), NO_LIMIT).unwrap_err();
        assert_eq!(e.kind, Kind::Denied);
    }

    /// A sink that fails after `ok` bytes.
    struct Failing {
        ok: usize,
        flush: bool,
    }

    impl Write for Failing {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.ok == 0 {
                return Err(io::Error::other("sink full"));
            }
            let n = buf.len().min(self.ok);
            self.ok -= n;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.flush {
                Err(io::Error::other("flush failed"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn a_sink_that_fails_fails_the_archive() {
        let tmp = Tmp::new();
        std::fs::write(tmp.path("f"), "data").unwrap();
        let e = archive(
            &tmp.path("f"),
            Failing {
                ok: 0,
                flush: false,
            },
            NO_LIMIT,
        )
        .unwrap_err();
        assert_eq!(e.kind, Kind::Io);
        let e = archive(
            &tmp.path("f"),
            Failing {
                ok: 1 << 20,
                flush: true,
            },
            NO_LIMIT,
        )
        .unwrap_err();
        assert!(e.message.contains("finishing the tar"), "{}", e.message);
    }
}
