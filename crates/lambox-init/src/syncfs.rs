//! What `lbx sync` needs beyond tar upload (protocol draft, section 7): a manifest of a
//! directory tree and a confined remove. Blocking code, run on the blocking pool.
//!
//! The manifest only reads. The remove takes names from the caller, so like tar extraction it
//! never resolves a path by string: every step opens one plain component relative to the
//! directory before it, with `O_NOFOLLOW`.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use lambox_proto::{FsManifestEntry, FsType};
use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags};
use rustix::io::Errno;
use sha2::{Digest, Sha256};

use crate::tarx::{Error, Kind, Stats, clean_member, io_kind, open_beneath};

fn fail(kind: Kind, message: String) -> Error {
    Error {
        kind,
        message,
        written: Stats::default(),
    }
}

fn hash_file(path: &Path) -> io::Result<String> {
    // `O_NOFOLLOW`: a file replaced by a symlink between the listing and the read is refused.
    let fd = rustix::fs::openat(
        CWD,
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut file = File::from(fd);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Every file, directory and symlink beneath `root`, sorted by path. `None` when `root` does
/// not exist. Symlinks are listed, never followed; sockets, devices and FIFOs are left out,
/// as are names that are not UTF-8. More than `max_entries` entries is `Kind::Limit`.
pub fn manifest(
    root: &Path,
    hashes: bool,
    max_entries: u64,
) -> Result<Option<Vec<FsManifestEntry>>, Error> {
    match std::fs::metadata(root) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            return Err(fail(
                Kind::Invalid,
                format!("{} is not a directory", root.display()),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(fail(io_kind(&e), format!("{}: {e}", root.display()))),
    }
    let mut out = Vec::new();
    walk(root, Path::new(""), hashes, max_entries, &mut out)?;
    Ok(Some(out))
}

fn walk(
    dir: &Path,
    rel: &Path,
    hashes: bool,
    max_entries: u64,
    out: &mut Vec<FsManifestEntry>,
) -> Result<(), Error> {
    let io_fail = |e: io::Error, path: &Path| fail(io_kind(&e), format!("{}: {e}", path.display()));
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| io_fail(e, dir))?
        .filter_map(|e| e.ok().map(|e| e.file_name()))
        .collect();
    names.sort();
    for name in names {
        let path = dir.join(&name);
        let child = rel.join(&name);
        let Some(text) = child.to_str() else { continue };
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue; // removed while listing
        };
        let ft = meta.file_type();
        let kind = if ft.is_symlink() {
            FsType::Symlink
        } else if ft.is_dir() {
            FsType::Dir
        } else if ft.is_file() {
            FsType::File
        } else {
            continue;
        };
        if out.len() as u64 >= max_entries {
            return Err(fail(
                Kind::Limit,
                format!("more than {max_entries} entries"),
            ));
        }
        let is_file = kind == FsType::File;
        out.push(FsManifestEntry {
            path: text.to_string(),
            kind,
            size: if is_file { meta.len() } else { 0 },
            mode: format!("{:04o}", meta.mode() & 0o7777),
            mtime: u64::try_from(meta.mtime()).unwrap_or(0),
            sha256: if hashes && is_file {
                Some(hash_file(&path).map_err(|e| io_fail(e, &path))?)
            } else {
                None
            },
            target: if ft.is_symlink() {
                std::fs::read_link(&path)
                    .ok()
                    .map(|t| t.to_string_lossy().into_owned())
            } else {
                None
            },
        });
        if kind == FsType::Dir {
            walk(&path, &child, hashes, max_entries, out)?;
        }
    }
    Ok(())
}

/// Deepest directory `remove` descends into; a tree deeper than this is refused rather than
/// risking the stack.
const MAX_DEPTH: usize = 256;

/// Remove each of `names` beneath `root`, a directory with its contents. Returns how many
/// existed. A name is refused if it is absolute, has `..`, or names `root` itself. A name
/// that is missing, or that goes through a symlink, is skipped: nothing outside `root` is
/// ever touched, because no symlink is followed at any step.
pub fn remove(root: &Path, names: &[String]) -> Result<u64, Error> {
    let root_fd = rustix::fs::openat(
        CWD,
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| {
        let e = io::Error::from(e);
        fail(io_kind(&e), format!("cannot open {}: {e}", root.display()))
    })?;
    let mut removed = 0;
    for name in names {
        let rel = clean_member(Path::new(name)).map_err(|m| fail(Kind::Invalid, m))?;
        let Some(leaf) = rel.file_name().map(PathBuf::from) else {
            return Err(fail(
                Kind::Invalid,
                format!("{name:?} does not name anything beneath the directory"),
            ));
        };
        let mut dir = rustix::io::fcntl_dupfd_cloexec(&root_fd, 0)
            .map_err(|e| fail(Kind::Io, e.to_string()))?;
        let mut reachable = true;
        for part in rel.parent().unwrap_or(Path::new("")).components() {
            match open_beneath(
                &dir,
                Path::new(part.as_os_str()),
                OFlags::RDONLY | OFlags::DIRECTORY,
                Mode::empty(),
            ) {
                Ok(next) => dir = next,
                Err(e) if matches!(io_kind(&e), Kind::NotFound | Kind::Invalid) => {
                    reachable = false;
                    break;
                }
                Err(e) => return Err(fail(io_kind(&e), format!("{name}: {e}"))),
            }
        }
        if !reachable {
            continue;
        }
        match remove_entry(&dir, &leaf, 0) {
            Ok(true) => removed += 1,
            Ok(false) => {}
            Err(e) => return Err(fail(io_kind(&e), format!("{name}: {e}"))),
        }
    }
    Ok(removed)
}

/// Remove `name` in `dir`. `Ok(false)` when it does not exist.
fn remove_entry(dir: &OwnedFd, name: &Path, depth: usize) -> io::Result<bool> {
    let stat = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(s) => s,
        Err(Errno::NOENT) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        rustix::fs::unlinkat(dir, name, AtFlags::empty())?;
        return Ok(true);
    }
    if depth >= MAX_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the tree is too deep to remove",
        ));
    }
    let child = open_beneath(dir, name, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())?;
    let listing = rustix::fs::Dir::read_from(child.as_fd())?;
    let mut entries = Vec::new();
    for entry in listing {
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if bytes != b"." && bytes != b".." {
            entries.push(PathBuf::from(OsStr::from_bytes(bytes)));
        }
    }
    for entry in entries {
        remove_entry(&child, &entry, depth + 1)?;
    }
    rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Tmp {
            let path = std::env::temp_dir().join(format!(
                "lambox-syncfs-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Tmp(path)
        }
        fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_manifest_lists_files_dirs_and_symlinks_without_following() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.path("root/sub")).unwrap();
        std::fs::write(t.path("root/sub/a.txt"), b"abc").unwrap();
        std::fs::write(t.path("outside.txt"), b"secret").unwrap();
        symlink("../outside.txt", t.path("root/link")).unwrap();
        symlink("sub", t.path("root/dirlink")).unwrap();
        let list = manifest(&t.path("root"), true, 100).unwrap().unwrap();
        let names: Vec<_> = list.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(names, ["dirlink", "link", "sub", "sub/a.txt"]);
        let file = &list[3];
        assert_eq!(file.size, 3);
        assert_eq!(
            file.sha256.as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(list[1].target.as_deref(), Some("../outside.txt"));
        assert_eq!(list[1].kind, FsType::Symlink);
        assert!(list[2].sha256.is_none());
        let plain = manifest(&t.path("root"), false, 100).unwrap().unwrap();
        assert!(plain.iter().all(|e| e.sha256.is_none()));
    }

    #[test]
    fn a_manifest_of_a_missing_root_is_none_and_of_a_file_is_refused() {
        let t = Tmp::new();
        assert!(manifest(&t.path("nope"), false, 10).unwrap().is_none());
        std::fs::write(t.path("f"), b"x").unwrap();
        assert!(matches!(
            manifest(&t.path("f"), false, 10),
            Err(Error {
                kind: Kind::Invalid,
                ..
            })
        ));
    }

    #[test]
    fn a_manifest_over_the_entry_limit_is_refused() {
        let t = Tmp::new();
        for n in 0..3 {
            std::fs::write(t.path(&format!("f{n}")), b"x").unwrap();
        }
        assert!(matches!(
            manifest(&t.0, false, 2),
            Err(Error {
                kind: Kind::Limit,
                ..
            })
        ));
        assert_eq!(manifest(&t.0, false, 3).unwrap().unwrap().len(), 3);
    }

    #[test]
    fn remove_deletes_files_and_trees_and_skips_what_is_missing() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.path("root/a/b")).unwrap();
        std::fs::write(t.path("root/a/b/f"), b"1").unwrap();
        std::fs::write(t.path("root/keep"), b"2").unwrap();
        std::fs::write(t.path("root/gone"), b"3").unwrap();
        let names = ["a", "gone", "missing", "nodir/x"].map(String::from);
        assert_eq!(remove(&t.path("root"), &names).unwrap(), 2);
        assert!(!t.path("root/a").exists());
        assert!(!t.path("root/gone").exists());
        assert!(t.path("root/keep").exists());
    }

    #[test]
    fn remove_never_leaves_the_directory() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.path("root")).unwrap();
        std::fs::create_dir_all(t.path("outside")).unwrap();
        std::fs::write(t.path("outside/victim"), b"x").unwrap();
        std::fs::write(t.path("sibling"), b"x").unwrap();
        symlink("../outside", t.path("root/out")).unwrap();
        let root = t.path("root");
        // Through a symlink: skipped, and the target survives.
        assert_eq!(remove(&root, &["out/victim".into()]).unwrap(), 0);
        assert!(t.path("outside/victim").exists());
        // The symlink itself is removed, not its target.
        assert_eq!(remove(&root, &["out".into()]).unwrap(), 1);
        assert!(t.path("outside/victim").exists());
        for bad in ["../sibling", "/etc/passwd", "", ".", "a/.."] {
            let r = remove(&root, &[bad.into()]);
            assert!(
                matches!(
                    r,
                    Err(Error {
                        kind: Kind::Invalid,
                        ..
                    })
                ),
                "{bad:?}"
            );
        }
        assert!(t.path("sibling").exists());
    }

    #[test]
    fn remove_refuses_a_missing_root_and_a_tree_that_is_too_deep() {
        let t = Tmp::new();
        assert!(matches!(
            remove(&t.path("nope"), &["a".into()]),
            Err(Error {
                kind: Kind::NotFound,
                ..
            })
        ));
        let mut deep = t.path("root");
        for _ in 0..(MAX_DEPTH + 2) {
            deep.push("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        assert!(matches!(
            remove(&t.path("root"), &["d".into()]),
            Err(Error {
                kind: Kind::Invalid,
                ..
            })
        ));
    }
}
