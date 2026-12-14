//! `lbx sync <local-dir> <vm>:<remote-dir>`: a one-way push of local changes into a VM
//! (`docs/design/LBX-SYNC.md`).
//!
//! A round is one manifest request, an optional remove request and one tar upload, whatever
//! the number of files. The manifest lets the CLI send only what differs; a daemon without the
//! `fs-manifest` feature gets a tar of what changed since this process's last round instead.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use lambox::proto::{FsManifestEntry, FsType};
use lambox::{Daemon, Error, FEATURE_FS_MANIFEST, Result};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use crate::cp::ChannelWriter;

/// A file modified this recently may change again within the same second without its
/// whole-second mtime moving (or, on a FAT volume with 2 s resolution, within the same
/// bucket), so a size-and-mtime match is not proof it is unchanged.
const RACY_SECS: u64 = 3;

/// Most paths a JSON event lists; counts are always exact.
const LISTED: usize = 200;

// ------------------------------------------------------------------------------- host

/// What the machine running `lbx` can and cannot do. The guest is always Linux; these are the
/// rules that bridge from the local file system to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Host {
    /// macOS and Windows file systems treat `A` and `a` as one name.
    pub case_insensitive: bool,
    /// Real permission bits. Without them the mode is derived (see [`derived_mode`]).
    pub unix_modes: bool,
    /// Symlinks can be read and sent. Windows symlinks and junctions are skipped.
    pub symlinks: bool,
}

impl Host {
    pub fn current() -> Host {
        Host {
            case_insensitive: cfg!(any(windows, target_os = "macos")),
            unix_modes: cfg!(unix),
            symlinks: cfg!(unix),
        }
    }
}

/// The path `rel` (always `/`-separated) under `root`, built component by component so it
/// uses the platform's separator. A `\\?\` path takes no `/`, so `root.join("a/b")` is wrong
/// there.
pub fn join_rel(root: &Path, rel: &str) -> PathBuf {
    let mut out = root.to_path_buf();
    for part in rel.split('/').filter(|p| !p.is_empty()) {
        out.push(part);
    }
    out
}

/// Why a name cannot be a file name in the guest, if it cannot. Linux holds any bytes but `/`
/// and NUL, up to 255 in a name and 4096 in a path.
pub fn wire_name_problem(name: &str) -> Option<String> {
    if name.is_empty() || name == "." || name == ".." {
        return Some(format!("{name:?} is not a file name"));
    }
    if name.contains('/') || name.contains('\0') {
        return Some("the name contains / or NUL".into());
    }
    if name.len() > 255 {
        return Some(format!(
            "the name is {} bytes, the guest allows 255",
            name.len()
        ));
    }
    None
}

/// The longest path the guest accepts.
const WIRE_PATH_MAX: usize = 4096;

/// The key two names share when they differ only by case.
pub fn fold(name: &str) -> String {
    name.to_lowercase()
}

/// A written path as `touched` stores it: folded on a case-insensitive host, where the watcher
/// may report a different case than the scan.
pub fn touch_key(path: &str, case_insensitive: bool) -> String {
    if case_insensitive {
        fold(path)
    } else {
        path.to_string()
    }
}

/// The mode of a file that has no Unix permission bits: `0755` for a directory, for programs
/// by extension (`exe`, `com`, `bat`, `cmd`, `ps1`, `sh`) and for what `--executable` names,
/// `0644` for any other file.
pub fn derived_mode(rel: &str, is_dir: bool, executables: &Gitignore, root: &Path) -> u32 {
    if is_dir {
        return 0o755;
    }
    let ext = rel.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    let by_ext = matches!(
        ext.as_deref(),
        Some("exe" | "com" | "bat" | "cmd" | "ps1" | "sh")
    );
    if by_ext || executables.matched(join_rel(root, rel), false).is_ignore() {
        0o755
    } else {
        0o644
    }
}

/// A path for messages: without the `\\?\` prefix Windows adds for long paths.
pub fn display_path(path: &Path) -> String {
    let text = path.display().to_string();
    if let Some(unc) = text.strip_prefix("\\\\?\\UNC\\") {
        return format!("\\\\{unc}");
    }
    text.strip_prefix("\\\\?\\").unwrap_or(&text).to_string()
}

// ---------------------------------------------------------------------------- options

#[derive(Debug, Clone)]
pub struct Options {
    pub local: PathBuf,
    /// The absolute directory in the VM, without a trailing slash.
    pub remote: String,
    pub delete: bool,
    pub dry_run: bool,
    pub checksum: bool,
    pub gitignore: bool,
    pub excludes: Vec<String>,
    pub includes: Vec<String>,
    /// Files to send as `0755` where there are no permission bits (Windows).
    pub executables: Vec<String>,
    pub host: Host,
}

impl Options {
    pub fn filter(&self) -> Result<Filter> {
        Filter::with_host(
            &self.local,
            self.gitignore,
            &self.excludes,
            &self.includes,
            &self.executables,
            self.host,
        )
    }

    /// Refuse what cannot be done safely, before anything reaches the VM.
    pub fn check(&self) -> Result<()> {
        if !self.local.is_dir() {
            return Err(Error::Usage(format!(
                "{} is not a directory",
                self.local.display()
            )));
        }
        if !self.remote.starts_with('/') || self.remote.contains('\0') {
            return Err(Error::Usage(format!(
                "{:?} is not an absolute path in the VM",
                self.remote
            )));
        }
        if self.delete && self.remote == "/" {
            return Err(Error::Usage(
                "--delete on the VM's root directory is refused: name a subdirectory".into(),
            ));
        }
        self.filter().map(|_| ())
    }
}

/// `/a/b/` becomes `/a/b`; the root stays `/`.
pub fn clean_remote(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".into()
    } else {
        trimmed.into()
    }
}

// ----------------------------------------------------------------------------- filter

/// What is left out of a sync. In order: `--include` keeps a path, `--exclude` drops it, then
/// the `.gitignore` files from the directory of the path up to the root decide (the nearest
/// one with a match wins), and a `.git` directory is always dropped. A path under a dropped
/// directory is dropped too: an `--include` has to name the directory to bring it back.
pub struct Filter {
    root: PathBuf,
    pub host: Host,
    gitignore: bool,
    includes: Gitignore,
    excludes: Gitignore,
    executables: Gitignore,
    /// `.gitignore` of each directory (relative, `""` is the root), read on first use.
    files: std::cell::RefCell<HashMap<String, Option<Gitignore>>>,
}

fn patterns(root: &Path, list: &[String], case_insensitive: bool) -> Result<Gitignore> {
    let mut b = GitignoreBuilder::new(root);
    b.case_insensitive(case_insensitive)
        .map_err(|e| Error::Usage(format!("patterns: {e}")))?;
    for p in list {
        b.add_line(None, p)
            .map_err(|e| Error::Usage(format!("pattern {p:?}: {e}")))?;
    }
    b.build()
        .map_err(|e| Error::Usage(format!("patterns: {e}")))
}

impl Filter {
    #[cfg(test)]
    pub fn new(
        root: &Path,
        gitignore: bool,
        excludes: &[String],
        includes: &[String],
    ) -> Result<Filter> {
        Self::with_host(root, gitignore, excludes, includes, &[], Host::current())
    }

    pub fn with_host(
        root: &Path,
        gitignore: bool,
        excludes: &[String],
        includes: &[String],
        executables: &[String],
        host: Host,
    ) -> Result<Filter> {
        let ci = host.case_insensitive;
        Ok(Filter {
            root: root.to_path_buf(),
            host,
            gitignore,
            includes: patterns(root, includes, ci)?,
            excludes: patterns(root, excludes, ci)?,
            executables: patterns(root, executables, ci)?,
            files: Default::default(),
        })
    }

    fn gitignore_of(&self, dir: &str) -> Option<Gitignore> {
        self.files
            .borrow_mut()
            .entry(dir.to_string())
            .or_insert_with(|| {
                let abs = join_rel(&self.root, dir);
                let file = abs.join(".gitignore");
                if !file.is_file() {
                    return None;
                }
                let mut b = GitignoreBuilder::new(&abs);
                let _ = b.case_insensitive(self.host.case_insensitive);
                b.add(&file);
                b.build().ok()
            })
            .clone()
    }

    /// Whether `rel` itself is dropped, ignoring its parents.
    fn dropped(&self, rel: &str, is_dir: bool) -> bool {
        let abs = join_rel(&self.root, rel);
        if self.includes.matched(&abs, is_dir).is_ignore() {
            return false;
        }
        if self.excludes.matched(&abs, is_dir).is_ignore() {
            return true;
        }
        if is_dir && rel.rsplit('/').next() == Some(".git") {
            return true;
        }
        if !self.gitignore {
            return false;
        }
        let mut dir = rel.rsplit_once('/').map_or("", |(d, _)| d);
        loop {
            if let Some(gi) = self.gitignore_of(dir) {
                match gi.matched(&abs, is_dir) {
                    Match::Ignore(_) => return true,
                    Match::Whitelist(_) => return false,
                    Match::None => {}
                }
            }
            match dir.rsplit_once('/') {
                Some((up, _)) => dir = up,
                None if dir.is_empty() => return false,
                None => dir = "",
            }
        }
    }

    /// Whether `rel` is left out: it or any directory above it is dropped. `is_dir` says what
    /// `rel` itself is.
    pub fn ignored(&self, rel: &str, is_dir: bool) -> bool {
        let mut end = 0;
        while let Some(next) = rel[end..].find('/') {
            end += next;
            if self.dropped(&rel[..end], true) {
                return true;
            }
            end += 1;
        }
        self.dropped(rel, is_dir)
    }
}

// -------------------------------------------------------------------------------- scan

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Link,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    pub size: u64,
    /// Whole seconds since the epoch, as a tar header carries it.
    pub mtime: u64,
    /// Permission bits: the file's own on Unix, [`derived_mode`] elsewhere. `None` for a symlink.
    pub mode: Option<u32>,
    pub target: Option<String>,
    pub sha256: Option<String>,
}

#[derive(Debug, Default)]
pub struct Scan {
    pub entries: BTreeMap<String, Entry>,
    /// Paths left out because they cannot be synced safely, with the reason.
    pub skipped: Vec<(String, String)>,
}

#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(meta.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn mode_of(_: &std::fs::Metadata) -> Option<u32> {
    None
}

fn mtime_of(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// Whether a symlink at `member` pointing to `target` stays beneath the sync root: the rule
/// the daemon applies when it extracts the link, so the CLI never sends one it would refuse.
pub fn link_stays_beneath(member: &str, target: &str) -> bool {
    if target.is_empty() || target.starts_with('/') || target.contains('\\') || target.contains(':')
    {
        return false;
    }
    let mut depth = member.split('/').count() as i64 - 1;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => depth += 1,
        }
    }
    true
}

/// Walk `root`, leaving out what `filter` drops. A symlink is recorded, never followed; one
/// whose target would leave the root is skipped, and so is every symlink and junction where
/// the host cannot read them (Windows). A name the guest cannot hold is skipped. Where the
/// host's file system folds case, of two names that differ only by case the first in byte
/// order is kept and the other skipped, so the tree can be copied back to this machine.
pub fn scan(root: &Path, filter: &Filter) -> io::Result<Scan> {
    let host = filter.host;
    let mut out = Scan::default();
    let mut stack = vec![String::new()];
    while let Some(dir) = stack.pop() {
        let mut items = Vec::new();
        for item in std::fs::read_dir(join_rel(root, &dir))? {
            items.push(item?);
        }
        items.sort_by_key(|i| i.file_name());
        let mut seen: HashMap<String, String> = HashMap::new();
        for item in items {
            let Some(name) = item.file_name().to_str().map(String::from) else {
                let shown = item.path().strip_prefix(root).map_or_else(
                    |_| item.path().display().to_string(),
                    |p| p.to_string_lossy().into_owned(),
                );
                out.skipped.push((shown, "the name is not UTF-8".into()));
                continue;
            };
            let rel = if dir.is_empty() {
                name.clone()
            } else {
                format!("{dir}/{name}")
            };
            let Ok(meta) = std::fs::symlink_metadata(item.path()) else {
                continue; // removed while scanning
            };
            let ft = meta.file_type();
            let is_dir = ft.is_dir() && !ft.is_symlink();
            if filter.ignored(&rel, is_dir) {
                continue;
            }
            if let Some(why) = wire_name_problem(&name) {
                out.skipped.push((rel, why));
                continue;
            }
            if rel.len() > WIRE_PATH_MAX {
                out.skipped.push((
                    rel,
                    format!("the path is longer than the guest's {WIRE_PATH_MAX} bytes"),
                ));
                continue;
            }
            if host.case_insensitive
                && let Some(first) = seen.get(&fold(&name))
            {
                out.skipped.push((
                    rel,
                    format!(
                        "{name:?} differs from {first:?} only by case, which this machine's file system cannot hold apart"
                    ),
                ));
                continue;
            }
            seen.insert(fold(&name), name);
            let mode = |is_dir: bool| {
                mode_of(&meta)
                    .filter(|_| host.unix_modes)
                    .or_else(|| Some(derived_mode(&rel, is_dir, &filter.executables, root)))
            };
            if ft.is_symlink() {
                if !host.symlinks {
                    out.skipped.push((
                        rel,
                        "symlinks and junctions are not synced from this machine".into(),
                    ));
                    continue;
                }
                let target = std::fs::read_link(item.path())?
                    .to_string_lossy()
                    .into_owned();
                if !link_stays_beneath(&rel, &target) {
                    out.skipped.push((
                        rel,
                        format!("the symlink to {target:?} would leave the target directory"),
                    ));
                    continue;
                }
                out.entries.insert(
                    rel,
                    Entry {
                        kind: Kind::Link,
                        size: 0,
                        mtime: mtime_of(&meta),
                        mode: None,
                        target: Some(target),
                        sha256: None,
                    },
                );
            } else if ft.is_dir() {
                stack.push(rel.clone());
                out.entries.insert(
                    rel.clone(),
                    Entry {
                        kind: Kind::Dir,
                        size: 0,
                        mtime: 0,
                        mode: mode(true),
                        target: None,
                        sha256: None,
                    },
                );
            } else if ft.is_file() {
                out.entries.insert(
                    rel.clone(),
                    Entry {
                        kind: Kind::File,
                        size: meta.len(),
                        mtime: mtime_of(&meta),
                        mode: mode(false),
                        target: None,
                        sha256: None,
                    },
                );
            } else {
                out.skipped
                    .push((rel, "not a regular file, directory or symlink".into()));
            }
        }
    }
    Ok(out)
}

fn hash_local(path: &Path) -> io::Result<String> {
    let mut file = std::fs::File::open(path)?;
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

// -------------------------------------------------------------------------------- plan

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Directories to create, or to give a new mode, parents first.
    pub dirs: Vec<String>,
    pub files: Vec<String>,
    pub links: Vec<String>,
    /// Remote names to remove first: what `--delete` finds, and anything whose type changes.
    pub remove: Vec<String>,
    pub unchanged: usize,
}

impl Plan {
    pub fn sends(&self) -> usize {
        self.dirs.len() + self.files.len() + self.links.len()
    }
}

fn kind_of(t: FsType) -> Option<Kind> {
    match t {
        FsType::File => Some(Kind::File),
        FsType::Dir => Some(Kind::Dir),
        FsType::Symlink => Some(Kind::Link),
        FsType::Other => None,
    }
}

/// The remote tree as the planner sees it.
pub type Remote = BTreeMap<String, Entry>;

pub fn remote_from_manifest(entries: Vec<FsManifestEntry>) -> Remote {
    entries
        .into_iter()
        .filter_map(|e| {
            Some((
                e.path,
                Entry {
                    kind: kind_of(e.kind)?,
                    size: e.size,
                    mtime: e.mtime,
                    mode: u32::from_str_radix(&e.mode, 8).ok().map(|m| m & 0o777),
                    target: e.target,
                    sha256: e.sha256,
                },
            ))
        })
        .collect()
}

fn has_ancestor(set: &HashSet<&str>, path: &str) -> bool {
    let mut end = 0;
    while let Some(next) = path[end..].find('/') {
        end += next;
        if set.contains(&path[..end]) {
            return true;
        }
        end += 1;
    }
    false
}

/// What a round knows besides the two trees.
#[derive(Debug, Default)]
pub struct Hints {
    /// The wall clock in whole seconds, for the racy-mtime rule.
    pub now: u64,
    /// Apply the racy-mtime rule: a file modified in the last [`RACY_SECS`] seconds is sent
    /// again. Off when `touched` says which files were written.
    pub racy: bool,
    /// Files the watcher saw written since the last round: sent whatever their mtime says.
    pub touched: HashSet<String>,
    /// `touched` holds [`touch_key`] keys folded to lower case.
    pub fold: bool,
}

/// What to send and remove so `remote` matches `local`. `hash` returns a local file's
/// SHA-256 (for `--checksum`).
pub fn plan(
    local: &Scan,
    remote: &Remote,
    options: &Options,
    filter: &Filter,
    hints: &Hints,
    hash: &mut dyn FnMut(&str) -> io::Result<String>,
) -> io::Result<Plan> {
    let mut plan = Plan::default();
    let mut replaced: Vec<String> = Vec::new();
    for (path, l) in &local.entries {
        let r = remote.get(path);
        // A type change cannot be extracted over: the old entry goes first.
        if let Some(r) = r
            && r.kind != l.kind
        {
            replaced.push(path.clone());
        }
        let same_kind = r.filter(|r| r.kind == l.kind);
        let changed = match (l.kind, same_kind) {
            (_, None) => true,
            (Kind::Dir, Some(r)) => l.mode.is_some() && r.mode != l.mode,
            (Kind::Link, Some(r)) => r.target != l.target,
            (Kind::File, Some(r)) => {
                if l.size != r.size
                    || (l.mode.is_some() && r.mode != l.mode)
                    || hints.touched.contains(&touch_key(path, hints.fold))
                {
                    true
                } else if options.checksum {
                    r.sha256.as_deref() != Some(hash(path)?.as_str())
                } else {
                    r.mtime != l.mtime || (hints.racy && l.mtime + RACY_SECS > hints.now)
                }
            }
        };
        if !changed {
            plan.unchanged += 1;
            continue;
        }
        match l.kind {
            Kind::Dir => plan.dirs.push(path.clone()),
            Kind::File => plan.files.push(path.clone()),
            Kind::Link => plan.links.push(path.clone()),
        }
    }

    if options.delete {
        // A remote path stays when it is also local, or left out by the filters. A directory
        // is removed whole only when nothing beneath it stays.
        let mut staying: HashSet<&str> = HashSet::new();
        let mut doomed: Vec<&str> = Vec::new();
        for (path, r) in remote {
            if local.entries.contains_key(path) || filter.ignored(path, r.kind == Kind::Dir) {
                staying.insert(path);
            } else {
                doomed.push(path);
            }
        }
        let mut blocked: HashSet<&str> = HashSet::new();
        for path in &staying {
            let mut end = 0;
            while let Some(next) = path[end..].find('/') {
                end += next;
                blocked.insert(&path[..end]);
                end += 1;
            }
        }
        let whole: Vec<&str> = doomed
            .into_iter()
            .filter(|p| !blocked.contains(p))
            .collect();
        let whole_set: HashSet<&str> = whole.iter().copied().collect();
        for path in whole {
            if !has_ancestor(&whole_set, path) {
                replaced.push(path.to_string());
            }
        }
    }
    replaced.sort();
    replaced.dedup();
    let top: HashSet<&str> = replaced.iter().map(String::as_str).collect();
    plan.remove = replaced
        .iter()
        .filter(|p| !has_ancestor(&top, p))
        .cloned()
        .collect();
    for list in [&mut plan.dirs, &mut plan.files, &mut plan.links] {
        list.sort();
    }
    Ok(plan)
}

// --------------------------------------------------------------------------------- tar

/// Write a tar of what `plan` sends: directories, then files, then symlinks, so every parent
/// exists before its children. Returns the file bytes written.
pub fn build_tar(root: &Path, scan: &Scan, plan: &Plan, out: impl Write) -> io::Result<(u64, u64)> {
    let mut builder = tar::Builder::new(out);
    let mut bytes = 0;
    let mut members = 0;
    for path in &plan.dirs {
        let e = &scan.entries[path];
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_size(0);
        h.set_mode(e.mode.unwrap_or(0o755));
        h.set_mtime(0);
        builder.append_data(&mut h, format!("{path}/"), io::empty())?;
        members += 1;
    }
    for path in &plan.files {
        let e = &scan.entries[path];
        let file = std::fs::File::open(join_rel(root, path))?;
        // The size is what the scan saw; a file that changed since fails the round, which the
        // next one repeats.
        let len = file.metadata()?.len();
        if len != e.size {
            return Err(io::Error::other(format!(
                "{path} changed while it was read"
            )));
        }
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(len);
        h.set_mode(e.mode.unwrap_or(0o644));
        h.set_mtime(e.mtime);
        builder.append_data(&mut h, path, file.take(len))?;
        bytes += len;
        members += 1;
    }
    for path in &plan.links {
        let e = &scan.entries[path];
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        h.set_mode(0o777);
        h.set_mtime(e.mtime);
        builder.append_link(&mut h, path, e.target.as_deref().unwrap_or_default())?;
        members += 1;
    }
    builder.finish()?;
    Ok((members, bytes))
}

// -------------------------------------------------------------------------------- round

/// What one round did.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Summary {
    pub round: u64,
    pub trigger: String,
    pub dry_run: bool,
    pub uploaded: u64,
    pub bytes: u64,
    pub removed: u64,
    pub unchanged: u64,
    pub skipped: Vec<(String, String)>,
    pub requests: u64,
    pub seconds: f64,
    pub upload_paths: Vec<String>,
    pub remove_paths: Vec<String>,
}

impl Summary {
    pub fn json(&self, source: &str, target: &str) -> Value {
        let cap = |v: &[String]| -> Vec<String> { v.iter().take(LISTED).cloned().collect() };
        json!({
            "event": "synced",
            "source": source,
            "target": target,
            "round": self.round,
            "trigger": self.trigger,
            "dry_run": self.dry_run,
            "uploaded": self.uploaded,
            "bytes": self.bytes,
            "removed": self.removed,
            "unchanged": self.unchanged,
            "skipped": self.skipped.iter()
                .map(|(p, why)| json!({"path": p, "reason": why})).collect::<Vec<_>>(),
            "requests": self.requests,
            "seconds": self.seconds,
            "upload_paths": cap(&self.upload_paths),
            "remove_paths": cap(&self.remove_paths),
            "paths_truncated": self.upload_paths.len() > LISTED || self.remove_paths.len() > LISTED,
        })
    }

    /// The line `lbx sync` prints on stderr after a round.
    pub fn line(&self) -> String {
        let verb = if self.dry_run { "would send" } else { "sent" };
        let mut line = format!(
            "{verb} {} files ({}), {} {}, {} unchanged",
            self.uploaded,
            crate::progress::human(self.bytes),
            self.removed,
            if self.dry_run { "to remove" } else { "removed" },
            self.unchanged,
        );
        if !self.skipped.is_empty() {
            line.push_str(&format!(", {} skipped", self.skipped.len()));
        }
        line.push_str(&format!(" in {:.1} s", self.seconds));
        line
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Syncs one directory into one VM, round after round. It remembers what the daemon can do
/// and, for a daemon without a manifest, what the last round sent.
pub struct Syncer {
    daemon: Daemon,
    pub options: Options,
    manifest: bool,
    /// What the last successful round left in the VM, by this process's account.
    last: Option<Remote>,
    rounds: u64,
}

impl Syncer {
    /// Check the VM's daemon and what it serves.
    pub async fn connect(daemon: Daemon, options: Options) -> Result<Syncer> {
        let health = daemon.health().await?;
        let manifest = health.features.iter().any(|f| f == FEATURE_FS_MANIFEST);
        if !manifest && options.delete {
            return Err(Error::Usage(
                "--delete needs a daemon that serves fs-manifest: this VM's image has an older \
                 lambox-init. Rebuild the image on a newer lambox-base, or sync without --delete"
                    .into(),
            ));
        }
        if !manifest {
            eprintln!(
                "note: the VM's daemon has no fs-manifest feature; sending what changed since \
                 this run's last round (the first round sends everything)"
            );
        }
        Ok(Syncer {
            daemon,
            options,
            manifest,
            last: None,
            rounds: 0,
        })
    }

    /// The directories the last scan found, for the watcher.
    pub fn directories(&self) -> Vec<String> {
        self.last
            .iter()
            .flatten()
            .filter(|(_, e)| e.kind == Kind::Dir)
            .map(|(p, _)| p.clone())
            .collect()
    }

    pub async fn round(
        &mut self,
        trigger: &str,
        touched: HashSet<String>,
        racy: bool,
    ) -> Result<Summary> {
        let started = Instant::now();
        let options = self.options.clone();
        let filter_options = options.clone();
        let (found, filter) = tokio::task::spawn_blocking(move || -> Result<(Scan, Filter)> {
            let filter = filter_options.filter()?;
            let found = scan(&filter_options.local, &filter)
                .map_err(|e| Error::Invalid(format!("{}: {e}", filter_options.local.display())))?;
            Ok((found, filter))
        })
        .await
        .map_err(|e| Error::Invalid(e.to_string()))??;

        let mut requests = 0;
        let remote = if self.manifest {
            requests += 1;
            let listing = self
                .daemon
                .fs_manifest(&options.remote, options.checksum)
                .await?;
            remote_from_manifest(listing.entries)
        } else {
            self.last.clone().unwrap_or_default()
        };

        let local_root = options.local.clone();
        let (planned, scan) = tokio::task::spawn_blocking(move || {
            let mut cache: HashMap<String, String> = HashMap::new();
            let hints = Hints {
                now: now_secs(),
                racy,
                touched,
                fold: options.host.case_insensitive,
            };
            let planned = plan(&found, &remote, &options, &filter, &hints, &mut |p| {
                if let Some(h) = cache.get(p) {
                    return Ok(h.clone());
                }
                let h = hash_local(&join_rel(&local_root, p))?;
                cache.insert(p.to_string(), h.clone());
                Ok(h)
            });
            (planned, found)
        })
        .await
        .map_err(|e| Error::Invalid(e.to_string()))?;
        let planned = planned.map_err(|e| Error::Invalid(format!("reading files: {e}")))?;
        let options = self.options.clone();

        if !self.manifest && !planned.remove.is_empty() {
            return Err(Error::Invalid(format!(
                "{} changed type (file, directory or symlink) and this VM's daemon cannot \
                 replace it: rebuild the image on a newer lambox-base",
                planned.remove[0]
            )));
        }

        self.rounds += 1;
        let mut summary = Summary {
            round: self.rounds,
            trigger: trigger.into(),
            dry_run: options.dry_run,
            unchanged: planned.unchanged as u64,
            skipped: scan.skipped.clone(),
            upload_paths: planned
                .dirs
                .iter()
                .chain(&planned.files)
                .chain(&planned.links)
                .cloned()
                .collect(),
            remove_paths: planned.remove.clone(),
            ..Summary::default()
        };
        summary.uploaded = planned.files.len() as u64;

        if options.dry_run {
            summary.removed = planned.remove.len() as u64;
            summary.bytes = planned.files.iter().map(|p| scan.entries[p].size).sum();
            summary.requests = requests;
            summary.seconds = started.elapsed().as_secs_f64();
            return Ok(summary);
        }

        if !planned.remove.is_empty() {
            requests += 1;
            self.daemon
                .fs_remove(&options.remote, &planned.remove)
                .await?;
            summary.removed = planned.remove.len() as u64;
        }
        if planned.sends() > 0 {
            requests += 1;
            summary.bytes = self.upload(&scan, planned).await?;
        }
        summary.requests = requests;
        summary.seconds = started.elapsed().as_secs_f64();
        self.last = Some(scan.entries.into_iter().collect());
        Ok(summary)
    }

    async fn upload(&self, scan: &Scan, planned: Plan) -> Result<u64> {
        let (tx, mut rx) = mpsc::channel::<io::Result<Bytes>>(8);
        let root = self.options.local.clone();
        let entries = Scan {
            entries: scan.entries.clone(),
            skipped: Vec::new(),
        };
        let producer = tokio::task::spawn_blocking(move || -> io::Result<u64> {
            let mut writer = ChannelWriter::new(tx.clone());
            let result =
                build_tar(&root, &entries, &planned, &mut writer).and_then(|(_, bytes)| {
                    writer.flush()?;
                    Ok(bytes)
                });
            if let Err(e) = &result {
                // A read error must fail the request body, or the upload would look complete.
                let _ = tx.blocking_send(Err(io::Error::new(e.kind(), e.to_string())));
            }
            result
        });
        let body =
            reqwest::Body::wrap_stream(futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx)));
        let outcome = self
            .daemon
            .tar_upload(&self.options.remote, body, true, None)
            .await;
        let produced = producer
            .await
            .map_err(|e| Error::Invalid(e.to_string()))?
            .map_err(|e| Error::Invalid(format!("reading {}: {e}", self.options.local.display())));
        let bytes = produced?;
        outcome?;
        Ok(bytes)
    }
}

/// The directories of a local tree as absolute paths, for the watcher.
pub fn absolute_dirs(root: &Path, relative: &[String]) -> Vec<PathBuf> {
    let mut dirs = vec![root.to_path_buf()];
    dirs.extend(relative.iter().map(|d| join_rel(root, d)));
    dirs
}

/// `a/b/c` for a relative path made of components, whatever the platform's separator.
pub fn slash_path(path: &Path) -> Option<String> {
    let mut out = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(p) => out.push(p.to_str()?),
            _ => return None,
        }
    }
    Some(out.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Tmp {
            let path = std::env::temp_dir().join(format!(
                "lbx-sync-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Tmp(path)
        }
        fn write(&self, rel: &str, text: &str) {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn options(root: &Path) -> Options {
        Options {
            local: root.to_path_buf(),
            remote: "/t".into(),
            delete: false,
            dry_run: false,
            checksum: false,
            gitignore: true,
            excludes: vec![],
            includes: vec![],
            executables: vec![],
            host: Host::current(),
        }
    }

    fn filter(root: &Path, excludes: &[&str], includes: &[&str]) -> Filter {
        let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        Filter::new(root, true, &list(excludes), &list(includes)).unwrap()
    }

    fn file(size: u64, mtime: u64) -> Entry {
        Entry {
            kind: Kind::File,
            size,
            mtime,
            mode: Some(0o644),
            target: None,
            sha256: None,
        }
    }

    fn dir() -> Entry {
        Entry {
            kind: Kind::Dir,
            size: 0,
            mtime: 0,
            mode: Some(0o755),
            target: None,
            sha256: None,
        }
    }

    fn scan_of(entries: &[(&str, Entry)]) -> Scan {
        Scan {
            entries: entries
                .iter()
                .map(|(p, e)| (p.to_string(), e.clone()))
                .collect(),
            skipped: vec![],
        }
    }

    fn no_hash(_: &str) -> io::Result<String> {
        panic!("no hash expected")
    }

    fn make_plan(local: &Scan, remote: &Remote, options: &Options, filter: &Filter) -> Plan {
        let hints = Hints {
            now: 10_000,
            racy: true,
            touched: HashSet::new(),
            fold: false,
        };
        plan(local, remote, options, filter, &hints, &mut no_hash).unwrap()
    }

    #[test]
    fn remote_paths_lose_trailing_slashes() {
        assert_eq!(clean_remote("/a/b/"), "/a/b");
        assert_eq!(clean_remote("/a"), "/a");
        assert_eq!(clean_remote("///"), "/");
    }

    #[test]
    fn symlink_targets_must_stay_beneath_the_root() {
        for (member, target, ok) in [
            ("link", "a.txt", true),
            ("link", "./a/b", true),
            ("d/link", "../x", true),
            ("d/link", "../../x", false),
            ("link", "../x", false),
            ("link", "/etc/passwd", false),
            ("link", "", false),
            ("a/b/link", "../../c", true),
            ("link", "C:\\x", false),
            ("link", "a\\b", false),
        ] {
            assert_eq!(
                link_stays_beneath(member, target),
                ok,
                "{member} -> {target}"
            );
        }
    }

    #[test]
    fn the_filter_applies_include_exclude_then_gitignore_then_git() {
        let t = Tmp::new();
        t.write(".gitignore", "*.log\nbuild/\n/top-only\n!keep.log\n");
        t.write("sub/.gitignore", "*.tmp\n!important.log\n/rooted\n");
        let f = filter(&t.0, &["secret/", "*.bak"], &["secret/ok.txt", "force.log"]);
        for (path, dir, ignored) in [
            ("a.rs", false, false),
            ("x.log", false, true),
            ("keep.log", false, false),
            ("sub/x.log", false, true),
            ("sub/important.log", false, false),
            ("build", true, true),
            ("build/out.o", false, true),
            ("sub/build", true, true),
            ("top-only", false, true),
            ("sub/top-only", false, false),
            ("sub/a.tmp", false, true),
            ("a.tmp", false, false),
            ("sub/rooted", false, true),
            ("sub/deeper/rooted", false, false),
            (".git", true, true),
            (".git/config", false, true),
            ("sub/.git", true, true),
            ("a.bak", false, true),
            ("secret", true, true),
            ("secret/ok.txt", false, true), // inside an excluded directory
            ("force.log", false, false),
            ("sub/force.log", false, false),
            (".gitignore", false, false),
        ] {
            assert_eq!(f.ignored(path, dir), ignored, "{path}");
        }
        // An include of the directory brings the directory and what .gitignore allows.
        let f = filter(&t.0, &[], &["build/"]);
        assert!(!f.ignored("build", true));
        assert!(!f.ignored("build/out.o", false));
        // Without .gitignore only .git and the explicit patterns apply.
        let f = Filter::new(&t.0, false, &["*.bak".into()], &[]).unwrap();
        assert!(!f.ignored("x.log", false) && f.ignored("a.bak", false) && f.ignored(".git", true));
    }

    #[test]
    fn a_bad_pattern_is_a_usage_error() {
        let t = Tmp::new();
        let err = Filter::new(&t.0, true, &["[z-a]".into()], &[])
            .err()
            .unwrap();
        assert!(matches!(err, Error::Usage(_)), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn a_scan_records_files_dirs_and_links_and_skips_the_unsafe() {
        let t = Tmp::new();
        t.write("a.txt", "abc");
        t.write("d/b.txt", "b");
        t.write("skip.log", "x");
        t.write(".gitignore", "*.log\n");
        t.write(".git/HEAD", "ref");
        std::os::unix::fs::symlink("a.txt", t.0.join("ok")).unwrap();
        std::os::unix::fs::symlink("../out", t.0.join("bad")).unwrap();
        std::os::unix::fs::symlink("x", t.0.join("ignored.log")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(t.0.join("sock")).unwrap();
        let _ignored_socket = std::os::unix::net::UnixListener::bind(t.0.join("s.log")).unwrap();
        let scanned = scan(&t.0, &filter(&t.0, &[], &[])).unwrap();
        let names: Vec<&str> = scanned.entries.keys().map(String::as_str).collect();
        assert_eq!(names, [".gitignore", "a.txt", "d", "d/b.txt", "ok"]);
        assert_eq!(scanned.entries["a.txt"].size, 3);
        assert_eq!(scanned.entries["ok"].target.as_deref(), Some("a.txt"));
        let mut skipped: Vec<&str> = scanned.skipped.iter().map(|(p, _)| p.as_str()).collect();
        skipped.sort_unstable();
        assert_eq!(skipped, ["bad", "sock"]);
    }

    #[test]
    fn a_plan_sends_what_differs_and_counts_the_rest() {
        let t = Tmp::new();
        let f = filter(&t.0, &[], &[]);
        let local = scan_of(&[
            ("same", file(3, 5_000)),
            ("size", file(4, 5_000)),
            ("mtime", file(3, 5_001)),
            ("racy", file(3, 9_999)),
            ("new", file(1, 5_000)),
            ("d", dir()),
            ("d/f", file(1, 5_000)),
        ]);
        let remote: Remote = [
            ("same", file(3, 5_000)),
            ("size", file(3, 5_000)),
            ("mtime", file(3, 5_000)),
            ("racy", file(3, 9_999)),
            ("d", dir()),
            ("d/f", file(1, 5_000)),
        ]
        .into_iter()
        .map(|(p, e)| (p.to_string(), e))
        .collect();
        let p = make_plan(&local, &remote, &options(&t.0), &f);
        assert_eq!(p.files, ["mtime", "new", "racy", "size"]);
        assert!(p.dirs.is_empty() && p.remove.is_empty());
        assert_eq!(p.unchanged, 3);
        // A mode change resends a file and a directory.
        let mut changed = remote.clone();
        changed.get_mut("same").unwrap().mode = Some(0o600);
        changed.get_mut("d").unwrap().mode = Some(0o700);
        let p = make_plan(&local, &changed, &options(&t.0), &f);
        assert!(p.files.contains(&"same".to_string()) && p.dirs == ["d"]);
        // Without the racy rule the fresh file is trusted, and touched files are not.
        let hints = Hints {
            now: 10_000,
            racy: false,
            touched: ["same".to_string()].into(),
            fold: false,
        };
        let p = plan(&local, &remote, &options(&t.0), &f, &hints, &mut no_hash).unwrap();
        assert_eq!(p.files, ["mtime", "new", "same", "size"]);
    }

    #[test]
    fn checksum_compares_contents_only_when_the_sizes_match() {
        let t = Tmp::new();
        let f = filter(&t.0, &[], &[]);
        let local = scan_of(&[("a", file(3, 1)), ("b", file(3, 2)), ("c", file(9, 3))]);
        let mut remote: Remote = [("a", file(3, 99)), ("b", file(3, 99)), ("c", file(4, 99))]
            .into_iter()
            .map(|(p, e)| (p.to_string(), e))
            .collect();
        remote.get_mut("a").unwrap().sha256 = Some("same".into());
        remote.get_mut("b").unwrap().sha256 = Some("other".into());
        let mut o = options(&t.0);
        o.checksum = true;
        let mut asked = Vec::new();
        let hints = Hints::default();
        let p = plan(&local, &remote, &o, &f, &hints, &mut |path| {
            asked.push(path.to_string());
            Ok("same".into())
        })
        .unwrap();
        assert_eq!(p.files, ["b", "c"]);
        assert_eq!(
            asked,
            ["a", "b"],
            "no hash for a file whose size already differs"
        );
    }

    #[test]
    fn a_link_is_resent_only_when_its_target_changes() {
        let t = Tmp::new();
        let f = filter(&t.0, &[], &[]);
        let link = |to: &str| Entry {
            kind: Kind::Link,
            size: 0,
            mtime: 1,
            mode: None,
            target: Some(to.into()),
            sha256: None,
        };
        let local = scan_of(&[("l1", link("a")), ("l2", link("b"))]);
        let remote: Remote = [("l1", link("a")), ("l2", link("c"))]
            .into_iter()
            .map(|(p, e)| (p.to_string(), e))
            .collect();
        let p = make_plan(&local, &remote, &options(&t.0), &f);
        assert_eq!((p.links, p.unchanged), (vec!["l2".to_string()], 1));
    }

    #[test]
    fn a_changed_type_removes_the_old_entry_first() {
        let t = Tmp::new();
        let f = filter(&t.0, &[], &[]);
        let local = scan_of(&[("x", file(1, 1)), ("y", dir()), ("y/z", file(1, 1))]);
        let remote: Remote = [("x", dir()), ("x/inner", file(1, 1)), ("y", file(1, 1))]
            .into_iter()
            .map(|(p, e)| (p.to_string(), e))
            .collect();
        let p = make_plan(&local, &remote, &options(&t.0), &f);
        assert_eq!(
            p.remove,
            ["x", "y"],
            "the parent is named, not its children"
        );
        assert_eq!(
            (p.files.as_slice(), p.dirs.as_slice()),
            (
                &["x".to_string(), "y/z".to_string()][..],
                &["y".to_string()][..]
            )
        );
    }

    #[test]
    fn delete_keeps_what_is_local_or_ignored_and_names_whole_trees_once() {
        let t = Tmp::new();
        t.write(".gitignore", "cache/\n");
        let f = filter(&t.0, &[], &[]);
        let local = scan_of(&[
            ("keep", file(1, 1)),
            ("dir", dir()),
            ("dir/inner", file(1, 1)),
        ]);
        let remote: Remote = [
            ("keep", file(1, 1)),
            ("dir", dir()),
            ("dir/inner", file(1, 1)),
            ("dir/extra", file(1, 1)),
            ("gone", dir()),
            ("gone/deep", dir()),
            ("gone/deep/f", file(1, 1)),
            ("cache", dir()),
            ("cache/db", file(1, 1)),
            ("mixed", dir()),
            ("mixed/cache", dir()),
            ("mixed/stray", file(1, 1)),
        ]
        .into_iter()
        .map(|(p, e)| (p.to_string(), e))
        .collect();
        let mut o = options(&t.0);
        o.delete = true;
        let p = make_plan(&local, &remote, &o, &f);
        // `mixed/cache` is ignored by `cache/` (it matches at any depth), so it stays, and
        // so does `mixed`.
        assert_eq!(p.remove, ["dir/extra", "gone", "mixed/stray"]);
        // Without --delete nothing is removed.
        o.delete = false;
        assert!(make_plan(&local, &remote, &o, &f).remove.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_tar_holds_dirs_then_files_then_links_with_modes_and_times() {
        let t = Tmp::new();
        t.write("d/f.txt", "hello");
        std::os::unix::fs::symlink("f.txt", t.0.join("d/l")).unwrap();
        let f = filter(&t.0, &[], &[]);
        let scanned = scan(&t.0, &f).unwrap();
        let p = Plan {
            dirs: vec!["d".into()],
            files: vec!["d/f.txt".into()],
            links: vec!["d/l".into()],
            ..Plan::default()
        };
        let mut bytes = Vec::new();
        let (members, size) = build_tar(&t.0, &scanned, &p, &mut bytes).unwrap();
        assert_eq!((members, size), (3, 5));
        let mut archive = tar::Archive::new(bytes.as_slice());
        let got: Vec<(String, tar::EntryType, u64)> = archive
            .entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.path().unwrap().to_string_lossy().into_owned(),
                    e.header().entry_type(),
                    e.header().mtime().unwrap(),
                )
            })
            .collect();
        assert_eq!(got[0].0, "d/");
        assert_eq!(
            (got[1].0.as_str(), got[1].2),
            ("d/f.txt", scanned.entries["d/f.txt"].mtime)
        );
        assert_eq!(
            (got[2].0.as_str(), got[2].1),
            ("d/l", tar::EntryType::Symlink)
        );
        // A file that changed size since the scan fails the round instead of sending a lie.
        std::fs::write(t.0.join("d/f.txt"), "hello world").unwrap();
        let err = build_tar(&t.0, &scanned, &p, io::sink()).unwrap_err();
        assert!(
            err.to_string().contains("changed while it was read"),
            "{err}"
        );
    }

    #[test]
    fn a_summary_reads_in_text_and_caps_its_json_lists() {
        let s = Summary {
            round: 2,
            trigger: "change".into(),
            uploaded: 3,
            bytes: 2048,
            removed: 1,
            unchanged: 9,
            skipped: vec![("x".into(), "why".into())],
            requests: 2,
            seconds: 0.25,
            upload_paths: (0..300).map(|n| n.to_string()).collect(),
            ..Summary::default()
        };
        assert_eq!(
            s.line(),
            "sent 3 files (2.0 KiB), 1 removed, 9 unchanged, 1 skipped in 0.2 s"
        );
        let v = s.json("/src", "/dst");
        assert_eq!(v["upload_paths"].as_array().unwrap().len(), LISTED);
        assert_eq!(
            (
                v["paths_truncated"].as_bool(),
                v["skipped"][0]["reason"].as_str()
            ),
            (Some(true), Some("why"))
        );
        let dry = Summary {
            dry_run: true,
            ..Summary::default()
        };
        assert!(dry.line().starts_with("would send 0 files"));
        assert!(dry.line().contains("to remove"));
    }

    #[test]
    fn options_refuse_what_cannot_be_done_safely() {
        let t = Tmp::new();
        let mut o = options(&t.0);
        assert!(o.check().is_ok());
        o.remote = "relative".into();
        assert!(matches!(o.check(), Err(Error::Usage(_))));
        o.remote = "/".into();
        o.delete = true;
        assert!(matches!(o.check(), Err(Error::Usage(_))));
        o.delete = false;
        assert!(o.check().is_ok());
        o.local = t.0.join("missing");
        assert!(matches!(o.check(), Err(Error::Usage(_))));
    }

    #[test]
    fn paths_become_slash_joined_names() {
        assert_eq!(slash_path(Path::new("a/b/c")).as_deref(), Some("a/b/c"));
        assert_eq!(slash_path(Path::new("")).as_deref(), Some(""));
        assert_eq!(slash_path(Path::new("../x")), None);
        assert_eq!(
            absolute_dirs(Path::new("/r"), &["a".into()]),
            [PathBuf::from("/r"), PathBuf::from("/r/a")]
        );
    }

    fn host(case_insensitive: bool, unix_modes: bool, symlinks: bool) -> Host {
        Host {
            case_insensitive,
            unix_modes,
            symlinks,
        }
    }

    #[test]
    fn names_the_guest_cannot_hold_are_refused() {
        assert_eq!(wire_name_problem("ok name.txt"), None);
        assert_eq!(
            wire_name_problem("back\\slash"),
            None,
            "a backslash is a valid Linux name"
        );
        for bad in ["", ".", "..", "a/b", "nul\0byte"] {
            assert!(wire_name_problem(bad).is_some(), "{bad:?}");
        }
        assert_eq!(wire_name_problem(&"x".repeat(255)), None);
        assert!(wire_name_problem(&"x".repeat(256)).unwrap().contains("255"));
    }

    #[test]
    fn relative_names_join_under_the_root_with_the_platforms_separator() {
        let root = Path::new("root");
        assert_eq!(
            join_rel(root, "a/b/c.txt"),
            root.join("a").join("b").join("c.txt")
        );
        assert_eq!(join_rel(root, ""), root);
        assert_eq!(join_rel(root, "a//b"), root.join("a").join("b"));
    }

    #[test]
    fn long_path_prefixes_are_not_shown() {
        assert_eq!(
            display_path(Path::new("\\\\?\\C:\\Users\\me")),
            "C:\\Users\\me"
        );
        assert_eq!(
            display_path(Path::new("\\\\?\\UNC\\srv\\share")),
            "\\\\srv\\share"
        );
        assert_eq!(display_path(Path::new("/home/me")), "/home/me");
    }

    #[test]
    fn without_permission_bits_programs_are_0755_and_the_rest_0644() {
        let t = Tmp::new();
        let exec = patterns(&t.0, &["tools/*".to_string(), "run".to_string()], false).unwrap();
        for (rel, dir, mode) in [
            ("a.txt", false, 0o644),
            ("setup.EXE", false, 0o755),
            ("x.sh", false, 0o755),
            ("x.bat", false, 0o755),
            ("x.ps1", false, 0o755),
            ("noext", false, 0o644),
            ("d", true, 0o755),
            ("run", false, 0o755),
            ("tools/helper", false, 0o755),
            ("other/helper", false, 0o644),
        ] {
            assert_eq!(derived_mode(rel, dir, &exec, &t.0), mode, "{rel}");
        }
    }

    #[test]
    fn case_folding_hosts_match_patterns_and_written_paths_without_regard_to_case() {
        let t = Tmp::new();
        let excl = ["*.LOG".to_string(), "Build/".to_string()];
        let on = Filter::with_host(&t.0, false, &excl, &[], &[], host(true, true, true)).unwrap();
        let off = Filter::with_host(&t.0, false, &excl, &[], &[], host(false, true, true)).unwrap();
        for (path, dir) in [("x.log", false), ("sub/y.Log", false), ("build", true)] {
            assert!(on.ignored(path, dir), "{path} on a case-folding host");
            assert!(!off.ignored(path, dir), "{path} on a case-sensitive host");
        }
        assert_eq!(touch_key("Lib/F6.TXT", true), "lib/f6.txt");
        assert_eq!(touch_key("Lib/F6.TXT", false), "Lib/F6.TXT");
        // A path the watcher reports in another case still names the file the scan found.
        let local = scan_of(&[("Lib/F6.TXT", file(3, 5_000))]);
        let remote: Remote = [("Lib/F6.TXT".to_string(), file(3, 5_000))].into();
        let o = options(&t.0);
        let hints = Hints {
            now: 10_000,
            racy: false,
            touched: [touch_key("lib/f6.txt", true)].into(),
            fold: true,
        };
        let p = plan(
            &local,
            &remote,
            &o,
            &filter(&t.0, &[], &[]),
            &hints,
            &mut no_hash,
        )
        .unwrap();
        assert_eq!(p.files, ["Lib/F6.TXT"]);
        let hints = Hints {
            fold: false,
            ..hints
        };
        let p = plan(
            &local,
            &remote,
            &o,
            &filter(&t.0, &[], &[]),
            &hints,
            &mut no_hash,
        )
        .unwrap();
        assert!(p.files.is_empty());
    }

    #[test]
    fn hashing_reads_bytes_and_never_translates_line_endings() {
        let t = Tmp::new();
        t.write("crlf.txt", "a\r\nb\r\n");
        t.write("lf.txt", "a\nb\n");
        let want = |bytes: &[u8]| -> String {
            Sha256::digest(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        };
        assert_eq!(
            hash_local(&t.0.join("crlf.txt")).unwrap(),
            want(b"a\r\nb\r\n")
        );
        assert_ne!(
            hash_local(&t.0.join("crlf.txt")).unwrap(),
            hash_local(&t.0.join("lf.txt")).unwrap()
        );
    }

    #[test]
    fn a_host_without_unix_modes_or_symlinks_derives_modes_and_skips_links() {
        let t = Tmp::new();
        t.write("a.txt", "a");
        t.write("go.sh", "x");
        t.write("sub/b.exe", "b");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("a.txt", t.0.join("link")).unwrap();
            std::fs::set_permissions(
                t.0.join("a.txt"),
                std::os::unix::fs::PermissionsExt::from_mode(0o755),
            )
            .unwrap();
        }
        let f = Filter::with_host(&t.0, true, &[], &[], &[], host(true, false, false)).unwrap();
        let scanned = scan(&t.0, &f).unwrap();
        let mode = |p: &str| scanned.entries[p].mode;
        assert_eq!(
            (mode("a.txt"), mode("go.sh"), mode("sub/b.exe"), mode("sub")),
            (Some(0o644), Some(0o755), Some(0o755), Some(0o755)),
            "the file's real bits are not used"
        );
        #[cfg(unix)]
        {
            assert!(!scanned.entries.contains_key("link"));
            assert_eq!(scanned.skipped.len(), 1);
            assert!(
                scanned.skipped[0].1.contains("symlinks and junctions"),
                "{:?}",
                scanned.skipped
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn on_a_case_folding_host_a_name_that_differs_only_by_case_is_skipped() {
        let t = Tmp::new();
        t.write("Readme.md", "one");
        t.write("README.md", "two");
        t.write("other.txt", "x");
        t.write("Dir/a", "x");
        t.write("dir/b", "y");
        let f = Filter::with_host(&t.0, true, &[], &[], &[], host(true, true, true)).unwrap();
        let scanned = scan(&t.0, &f).unwrap();
        let names: Vec<&str> = scanned.entries.keys().map(String::as_str).collect();
        // Byte order puts "README.md" and "Dir" first, so they stay.
        assert_eq!(names, ["Dir", "Dir/a", "README.md", "other.txt"]);
        let skipped: Vec<&str> = scanned.skipped.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(skipped, ["Readme.md", "dir"]);
        assert!(scanned.skipped[0].1.contains("only by case"));
        // A case-sensitive host sends both.
        let f = Filter::with_host(&t.0, true, &[], &[], &[], host(false, true, true)).unwrap();
        assert_eq!(scan(&t.0, &f).unwrap().entries.len(), 7);
    }
}
