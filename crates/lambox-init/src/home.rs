//! A persistent home on an S3 Files mount (`docs/design/S3-FILES.md`).
//!
//! `PUT /v1/home` mounts the file system, restores the newest verified generation of a home
//! and makes `path` usable. Two layouts, both with their working copy on local disk:
//!
//! - **tar**: `path` is a local directory. A flush archives all of it as one `tar.zst` (or
//!   `tar.gz` when `zstd` is missing) and a restore unpacks it.
//! - **overlay**: `path` is an overlayfs. Its lower layer is the home's base, copied once to
//!   the mount before any overlay exists; its upper and work directories are local. A flush
//!   archives the upper only, so flush and restore follow the changes, not the home's size.
//!
//! Rules that hold for every code path here:
//!
//! - An overlay is only ever mounted by a process whose bounding set lacks
//!   `CAP_DAC_READ_SEARCH`, checked in that process before it execs `mount`. With the
//!   capability overlayfs tries to encode the NFS file handle of the lower file, which does not
//!   fit, and every copy-up fails with `EIO`.
//! - Every mount of an upper uses `metacopy=on`, and a flush archives the upper with
//!   `tar --sparse`, so a file whose data is still in the lower stays a hole in the archive.
//! - The lower is written before the mount and never while an overlay uses it.
//! - A generation is one archive plus a `manifest.json` written last. A restore uses the newest
//!   generation whose manifest parses and whose archive has the recorded size and SHA-256, and
//!   does so before it unpacks or mounts anything.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use tokio::sync::oneshot;

use crate::reaper::Reaper;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use lambox_proto::{ErrorCode, HomeFlush, HomeInfo, HomeMode, HomeSpec};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api_error;
use crate::state::Shared;

/// The first argument that turns `lambox-init` into the capability-dropping exec helper.
pub const CAP_EXEC_ARG: &str = "__cap-exec";
/// `CAP_DAC_READ_SEARCH`.
const CAP_DAC_READ_SEARCH: u32 = 2;
const DEFAULT_MOUNT: &str = "/mnt/lambox-home";
const DEFAULT_STATE: &str = "/var/lib/lambox-home";
/// Overlay from 2 GiB. Probe 7 measured restore at 7.2 s (tar) and 4.9 s (overlay) for 1 GB,
/// 49 s and 10.8 s for 5 GB, with a cold-read cost for small files that does not depend on the
/// size. Below about 1 GB tar wins on simplicity, above about 5 GB overlay wins clearly; 2 GiB
/// is the point where tar's restore passes 15 s.
pub const DEFAULT_THRESHOLD: u64 = 2 << 30;
const DEFAULT_INTERVAL: u64 = 300;
const DEFAULT_KEEP: u32 = 3;
const MOUNT_TIMEOUT: Duration = Duration::from_secs(50);
/// A flush before suspend or at terminate must fit the platform's 60 s hook limit.
const HOOK_FLUSH_BUDGET: Duration = Duration::from_secs(45);
/// Threads that copy a new lower to the mount. One writer costs about 11 ms per file there;
/// 16 threads wrote 51,000 files in 82 s (probe 7).
const SEED_THREADS: usize = 16;
const OVERLAY_XATTRS: [&str; 3] = [
    "--xattrs",
    "--xattrs-include=trusted.overlay.*",
    "--xattrs-include=user.overlay.*",
];
/// Overlay option on every mount of an upper: a chmod, chown or touch of a lower file copies
/// only the metadata up, and the upper holds a marker (`trusted.overlay.metacopy`) instead of
/// the data. An upper that holds markers and is mounted without the option shows empty files.
const METACOPY: &str = "metacopy=on";

// ---------------------------------------------------------------------------- errors

#[derive(Debug, PartialEq, Eq)]
pub struct HomeError {
    pub status: StatusCode,
    pub code: ErrorCode,
    pub message: String,
}

fn bad(message: impl Into<String>) -> HomeError {
    HomeError {
        status: StatusCode::BAD_REQUEST,
        code: ErrorCode::BadRequest,
        message: message.into(),
    }
}

fn conflict(message: impl Into<String>) -> HomeError {
    HomeError {
        status: StatusCode::CONFLICT,
        code: ErrorCode::HomeConflict,
        message: message.into(),
    }
}

fn failed(message: impl Into<String>) -> HomeError {
    HomeError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        code: ErrorCode::HomeFailed,
        message: message.into(),
    }
}

fn io_failed(what: &str, e: &io::Error) -> HomeError {
    failed(format!("{what}: {e}"))
}

impl IntoResponse for HomeError {
    fn into_response(self) -> Response {
        api_error(self.status, self.code, &self.message, false)
    }
}

// ---------------------------------------------------------------------------- on-disk format

/// `gen/<generation>/manifest.json`, written after the archive. Its presence commits the
/// generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    pub home_id: String,
    pub mode: HomeMode,
    pub generation: String,
    pub taken_at_ms: u64,
    /// File name inside the generation directory.
    pub archive: String,
    pub archive_bytes: u64,
    pub sha256: String,
    pub files: u64,
    /// Bytes of the whole home: the lower plus the upper in overlay mode.
    pub home_bytes: u64,
    /// The lower this upper belongs to. Overlay only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lower_id: Option<String>,
}

/// `lower/<lower_id>.json`, written after the lower's files. Its presence commits the lower.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LowerMeta {
    pub schema: u32,
    pub lower_id: String,
    pub files: u64,
    pub bytes: u64,
}

const SCHEMA: u32 = 1;

fn home_root(mount: &Path, home_id: &str) -> PathBuf {
    mount.join("homes").join(home_id)
}

fn gen_dir(root: &Path, generation: &str) -> PathBuf {
    root.join("gen").join(generation)
}

fn lower_dir(root: &Path, lower_id: &str) -> PathBuf {
    root.join("lower").join(lower_id)
}

fn lower_meta_path(root: &Path, lower_id: &str) -> PathBuf {
    root.join("lower").join(format!("{lower_id}.json"))
}

/// 13 digits, so generations sort as strings.
fn gen_name(ms: u64) -> String {
    format!("{ms:013}")
}

fn is_gen_name(name: &str) -> bool {
    name.len() == 13 && name.bytes().all(|b| b.is_ascii_digit())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

// ---------------------------------------------------------------------------- the spec

struct Resolved {
    path: PathBuf,
    mount: PathBuf,
    state: PathBuf,
    threshold: u64,
    interval: u64,
    keep: usize,
}

fn id_ok(value: &str, prefix: &str) -> bool {
    value.starts_with(prefix)
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn dir_arg(label: &str, text: &str) -> Result<PathBuf, HomeError> {
    let path = Path::new(text);
    if !path.is_absolute() || text.len() > 512 {
        return Err(bad(format!("{label} must be an absolute path")));
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(bad(format!("{label} must not contain . or .. components")));
    }
    // The paths end up in mount options, where these characters split or escape.
    if text.contains([',', ':', '\\', '\n', '\0']) {
        return Err(bad(format!("{label} must not contain , : \\ or newlines")));
    }
    if path.parent().is_none() {
        return Err(bad(format!("{label} must not be /")));
    }
    for banned in ["/proc", "/sys", "/dev", "/run"] {
        if path.starts_with(banned) {
            return Err(bad(format!("{label} must not be under {banned}")));
        }
    }
    Ok(path.components().collect())
}

fn resolve(spec: &HomeSpec) -> Result<Resolved, HomeError> {
    if !id_ok(&spec.fs, "fs-") {
        return Err(bad("fs must be a file system id (fs-...)"));
    }
    if spec.ap.as_deref().is_some_and(|ap| !id_ok(ap, "fsap-")) {
        return Err(bad("ap must be an access point id (fsap-...)"));
    }
    let id = &spec.home_id;
    if id.is_empty()
        || id.len() > 64
        || id.starts_with('.')
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(bad(
            "home_id must be 1 to 64 letters, digits, . _ -, not starting with .",
        ));
    }
    let path = dir_arg("path", &spec.path)?;
    let mount = dir_arg(
        "mount_path",
        spec.mount_path.as_deref().unwrap_or(DEFAULT_MOUNT),
    )?;
    let state = dir_arg(
        "state_dir",
        spec.state_dir.as_deref().unwrap_or(DEFAULT_STATE),
    )?;
    // Nesting any of the three in another would mount a file system over its own data, or
    // put the local state on the mount.
    for (a, b) in [(&path, &mount), (&path, &state), (&mount, &state)] {
        if a.starts_with(b) || b.starts_with(a) {
            return Err(bad(
                "path, mount_path and state_dir must not contain one another",
            ));
        }
    }
    let keep = spec.keep_generations.unwrap_or(DEFAULT_KEEP);
    if keep == 0 {
        return Err(bad("keep_generations must be at least 1"));
    }
    Ok(Resolved {
        path,
        mount,
        state,
        threshold: spec.auto_threshold_bytes.unwrap_or(DEFAULT_THRESHOLD),
        interval: spec.flush_interval_seconds.unwrap_or(DEFAULT_INTERVAL),
        keep: keep as usize,
    })
}

// ---------------------------------------------------------------------------- the decision

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// A new home. Whatever is in `path` stays as it is.
    Fresh,
    /// A new overlay home whose lower is copied from what is in `path`.
    Seed,
    /// Unpack the stored generation (and mount the overlay, for an overlay home).
    Restore,
    /// A tar home that is an overlay home from now on: unpack it, copy it to a new lower.
    Promote,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub mode: HomeMode,
    pub action: Action,
    pub note: Option<String>,
}

/// Pick the layout. `stored` is the mode and size of the newest valid generation, if any;
/// `local_bytes` is the size of what is in `path` now. A home that has a generation keeps its
/// layout, except that a tar home grows into an overlay when the request or the size says so.
/// Turning an overlay back into a tar home is not offered.
pub fn decide(
    requested: HomeMode,
    threshold: u64,
    stored: Option<(HomeMode, u64)>,
    local_bytes: u64,
) -> Decision {
    let big = |bytes: u64| bytes >= threshold;
    match (stored, requested) {
        (None, HomeMode::Tar) => Decision {
            mode: HomeMode::Tar,
            action: Action::Fresh,
            note: None,
        },
        (None, req) => {
            if req == HomeMode::Overlay || big(local_bytes) {
                let action = if local_bytes > 0 {
                    Action::Seed
                } else {
                    Action::Fresh
                };
                Decision {
                    mode: HomeMode::Overlay,
                    action,
                    note: None,
                }
            } else {
                Decision {
                    mode: HomeMode::Tar,
                    action: Action::Fresh,
                    note: None,
                }
            }
        }
        (Some((HomeMode::Overlay, _)), req) => Decision {
            mode: HomeMode::Overlay,
            action: Action::Restore,
            note: (req == HomeMode::Tar)
                .then(|| "the home is an overlay; mode tar was ignored".to_string()),
        },
        (Some((_, bytes)), req) => {
            if req == HomeMode::Overlay || (req == HomeMode::Auto && big(bytes)) {
                Decision {
                    mode: HomeMode::Overlay,
                    action: Action::Promote,
                    note: Some(format!("the tar home ({bytes} bytes) became an overlay")),
                }
            } else {
                Decision {
                    mode: HomeMode::Tar,
                    action: Action::Restore,
                    note: None,
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------- capability check

/// Whether `cap` is in the bounding set, from the text of `/proc/<pid>/status`.
pub fn bounding_has(status: &str, cap: u32) -> Result<bool, String> {
    let line = status
        .lines()
        .find_map(|l| l.strip_prefix("CapBnd:"))
        .ok_or("no CapBnd line in the process status")?;
    let bits = u64::from_str_radix(line.trim(), 16).map_err(|_| "unreadable CapBnd value")?;
    Ok(cap < 64 && bits >> cap & 1 == 1)
}

/// The command that mounts with `CAP_DAC_READ_SEARCH` out of reach. `setpriv` clears the bit
/// when it is installed; otherwise this program clears it itself. Either way `lambox-init
/// __cap-exec` checks the bit in the process that then runs `inner`, and refuses if it is set.
pub fn cap_exec_argv(setpriv: Option<&Path>, exe: &Path, inner: &[String]) -> Vec<String> {
    let exe = exe.display().to_string();
    let mut argv = Vec::new();
    match setpriv {
        Some(setpriv) => argv.extend([
            setpriv.display().to_string(),
            "--bounding-set=-dac_read_search".to_string(),
            exe,
            CAP_EXEC_ARG.to_string(),
        ]),
        None => argv.extend([exe, CAP_EXEC_ARG.to_string(), "--drop".to_string()]),
    }
    argv.push("--".to_string());
    argv.extend(inner.iter().cloned());
    argv
}

/// The helper behind [`CAP_EXEC_ARG`]: `[--drop] -- PROGRAM ARGS...`. Returns only on failure.
pub fn cap_exec_main(args: &[String]) -> i32 {
    use std::os::unix::process::CommandExt;
    let (drop, rest) = match args {
        [first, rest @ ..] if first == "--drop" => (true, rest),
        _ => (false, args),
    };
    let [dashes, program, argv @ ..] = rest else {
        eprintln!("usage: lambox-init {CAP_EXEC_ARG} [--drop] -- PROGRAM [ARG...]");
        return 99;
    };
    if dashes != "--" {
        eprintln!("usage: lambox-init {CAP_EXEC_ARG} [--drop] -- PROGRAM [ARG...]");
        return 99;
    }
    if drop && let Err(e) = lambox_bpf::drop_bounding_cap(CAP_DAC_READ_SEARCH) {
        eprintln!("lambox-init: refusing to run: cannot drop CAP_DAC_READ_SEARCH: {e}");
        return 97;
    }
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    match bounding_has(&status, CAP_DAC_READ_SEARCH) {
        Ok(false) => {}
        Ok(true) => {
            eprintln!(
                "lambox-init: refusing to run: CAP_DAC_READ_SEARCH is still in the bounding set"
            );
            return 98;
        }
        Err(e) => {
            eprintln!("lambox-init: refusing to run: {e}");
            return 98;
        }
    }
    let e = Command::new(program).args(argv).exec();
    eprintln!("lambox-init: cannot run {program}: {e}");
    99
}

// ---------------------------------------------------------------------------- commands

#[derive(Debug, Default, Clone)]
pub struct Output {
    pub ok: bool,
    /// The end of the standard error of the commands that ran.
    pub stderr: String,
}

/// Runs the programs the home needs. Tests replace it.
pub trait Runner: Send + Sync {
    /// Run one program to the end, or kill it after `timeout`.
    fn run(&self, argv: &[String], timeout: Duration) -> io::Result<Output>;
    /// Run `stages` connected by pipes, the first reading `stdin` and the last writing
    /// `stdout`, when given.
    fn pipeline(
        &self,
        stages: &[Vec<String>],
        stdin: Option<&Path>,
        stdout: Option<&Path>,
    ) -> io::Result<Output>;
    /// Whether `program` is on `PATH`.
    fn which(&self, program: &str) -> Option<PathBuf>;
}

pub struct SysRunner;

fn tail(mut text: String) -> String {
    if text.len() > 600 {
        let mut cut = text.len() - 600;
        while !text.is_char_boundary(cut) {
            cut += 1;
        }
        text.drain(..cut);
    }
    text.trim().to_string()
}

/// The reaper collects every child of the process, so a child is never waited for here: its
/// pid is registered and its status arrives on a channel.
fn pid_of(child: &Child) -> i32 {
    i32::try_from(child.id()).expect("a pid fits in an i32")
}

fn drain(stderr: Option<std::process::ChildStderr>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut s) = stderr {
            let mut bytes = Vec::new();
            let _ = s.read_to_end(&mut bytes);
            text = String::from_utf8_lossy(&bytes).into_owned();
        }
        tail(text)
    })
}

impl Runner for SysRunner {
    fn run(&self, argv: &[String], timeout: Duration) -> io::Result<Output> {
        let (program, args) = argv.split_first().ok_or(io::ErrorKind::InvalidInput)?;
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let stderr = drain(child.stderr.take());
        let mut exit = Reaper::global().register(pid_of(&child));
        let start = Instant::now();
        let status = loop {
            match exit.try_recv() {
                Ok(info) => break Some(info),
                Err(oneshot::error::TryRecvError::Closed) => break None,
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
            if start.elapsed() > timeout {
                let _ = child.kill();
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut stderr = stderr.join().unwrap_or_default();
        if status.is_none() {
            stderr = format!("timed out after {} s. {stderr}", timeout.as_secs());
        }
        Ok(Output {
            ok: status.is_some_and(|s| s.code == Some(0)),
            stderr,
        })
    }

    fn pipeline(
        &self,
        stages: &[Vec<String>],
        stdin: Option<&Path>,
        stdout: Option<&Path>,
    ) -> io::Result<Output> {
        let mut exits = Vec::new();
        let mut errors = Vec::new();
        let mut previous: Option<std::process::ChildStdout> = None;
        for (i, stage) in stages.iter().enumerate() {
            let (program, args) = stage.split_first().ok_or(io::ErrorKind::InvalidInput)?;
            let mut command = Command::new(program);
            command.args(args).stderr(Stdio::piped());
            match previous.take() {
                Some(out) => command.stdin(Stdio::from(out)),
                None => match stdin {
                    Some(path) => command.stdin(Stdio::from(File::open(path)?)),
                    None => command.stdin(Stdio::null()),
                },
            };
            if i + 1 == stages.len() {
                match stdout {
                    Some(path) => command.stdout(Stdio::from(File::create(path)?)),
                    None => command.stdout(Stdio::null()),
                };
            } else {
                command.stdout(Stdio::piped());
            }
            let mut child = command.spawn()?;
            previous = child.stdout.take();
            errors.push(drain(child.stderr.take()));
            exits.push(Reaper::global().register(pid_of(&child)));
        }
        let mut ok = true;
        let mut codes = Vec::new();
        for exit in exits {
            codes.push(exit.blocking_recv().ok().and_then(|info| info.code));
        }
        let errors: Vec<String> = errors
            .into_iter()
            .map(|h| h.join().unwrap_or_default())
            .collect();
        for ((stage, code), text) in stages.iter().zip(codes).zip(&errors) {
            ok &= code == Some(0) || tar_saw_changes(stage, code, text);
        }
        let stderr = stages
            .iter()
            .zip(errors)
            .map(|(stage, text)| without_tar_notes(stage, &text))
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("; ");
        Ok(Output { ok, stderr })
    }

    fn which(&self, program: &str) -> Option<PathBuf> {
        let paths = std::env::var_os("PATH")?;
        std::env::split_paths(&paths)
            .map(|dir| dir.join(program))
            .find(|p| {
                p.is_file()
                    && p.metadata()
                        .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
            })
    }
}

const TAR_CHANGED: &str = "file changed as we read it";
const TAR_NOTES: [&str; 2] = [TAR_CHANGED, "socket ignored"];

fn is_tar(stage: &[String]) -> bool {
    stage
        .first()
        .is_some_and(|p| p.rsplit('/').next() == Some("tar"))
}

/// GNU tar exits 1 when a file changed while it was read, which a live home does. The archive
/// is complete for every other file, so that exit is a success whose only messages are such
/// notes (a changed file, an ignored socket). Any other message or exit status is a failure.
fn tar_saw_changes(stage: &[String], code: Option<i32>, stderr: &str) -> bool {
    let mut lines = stderr.lines().filter(|l| !l.trim().is_empty());
    let (all, changed) = lines.by_ref().fold((true, false), |(all, changed), l| {
        (
            all && TAR_NOTES.iter().any(|n| l.contains(n)),
            changed || l.contains(TAR_CHANGED),
        )
    });
    is_tar(stage) && code == Some(1) && all && changed
}

/// The stderr of a stage, without the notes tar prints about a live home, which are not
/// worth a warning on every flush.
fn without_tar_notes(stage: &[String], stderr: &str) -> String {
    if !is_tar(stage) {
        return stderr.to_string();
    }
    stderr
        .lines()
        .filter(|l| !TAR_NOTES.iter().any(|n| l.contains(n)))
        .collect::<Vec<_>>()
        .join("\n")
}

struct Codec {
    ext: &'static str,
    compress: Vec<String>,
    decompress: Vec<String>,
}

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_string()).collect()
}

fn codec_for_ext(ext: &str) -> Option<Codec> {
    match ext {
        "zst" => Some(Codec {
            ext: "zst",
            compress: words(&["zstd", "-q", "-3", "-T0", "-c"]),
            decompress: words(&["zstd", "-q", "-dc"]),
        }),
        "gz" => Some(Codec {
            ext: "gz",
            compress: words(&["gzip", "-c"]),
            decompress: words(&["gzip", "-dc"]),
        }),
        _ => None,
    }
}

/// zstd when the image has it, else gzip.
fn pick_codec(runner: &dyn Runner) -> Codec {
    let ext = if runner.which("zstd").is_some() {
        "zst"
    } else {
        "gz"
    };
    codec_for_ext(ext).expect("a known extension")
}

fn overlay_options(lower: &Path, upper: &Path, work: &Path) -> String {
    format!(
        "lowerdir={},upperdir={},workdir={},{METACOPY}",
        lower.display(),
        upper.display(),
        work.display()
    )
}

/// An upper that holds metacopy markers and is mounted without the option shows empty files,
/// so no mount goes out without it.
fn require_metacopy(options: &str) -> Result<(), HomeError> {
    if options.split(',').any(|o| o == METACOPY) {
        Ok(())
    } else {
        Err(failed("an overlay is only mounted with metacopy=on"))
    }
}

fn tar_create(src: &Path, overlay: bool, exclude: &[String]) -> Vec<String> {
    let mut argv = words(&["tar", "--format=posix", "--numeric-owner"]);
    if overlay {
        argv.push("--sparse".into());
        argv.extend(OVERLAY_XATTRS.iter().map(|s| (*s).to_string()));
    }
    argv.extend(exclude.iter().map(|p| format!("--exclude={p}")));
    argv.extend([
        "-C".into(),
        src.display().to_string(),
        "-cf".into(),
        "-".into(),
        ".".into(),
    ]);
    argv
}

fn tar_extract(dest: &Path, overlay: bool) -> Vec<String> {
    let mut argv = words(&["tar", "--numeric-owner", "--same-owner", "-p"]);
    if overlay {
        argv.extend(OVERLAY_XATTRS.iter().map(|s| (*s).to_string()));
    }
    argv.extend([
        "-C".into(),
        dest.display().to_string(),
        "-xf".into(),
        "-".into(),
    ]);
    argv
}

// ---------------------------------------------------------------------------- tree helpers

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct TreeStats {
    entries: u64,
    bytes: u64,
    newest: Option<SystemTime>,
}

/// Count what is under `root` without following symlinks. Stops early once `stop_at` bytes
/// are counted, so sizing a big home for the mode decision does not walk all of it.
fn scan_tree(root: &Path, stop_at: u64) -> io::Result<TreeStats> {
    let mut stats = TreeStats::default();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            stats.entries += 1;
            if let Ok(m) = meta.modified() {
                stats.newest = stats.newest.max(Some(m));
            }
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                stats.bytes += meta.len();
                if stats.bytes >= stop_at {
                    return Ok(stats);
                }
            }
        }
    }
    Ok(stats)
}

/// Copy `src` into the new, empty directory `dst`: directories first, then files on
/// `SEED_THREADS` threads, then symlinks, then directory modes. Ownership is not set, since
/// the access point decides who owns files on the mount. Sockets, pipes and devices are skipped.
fn populate_lower(src: &Path, dst: &Path) -> io::Result<LowerStats> {
    let mut dirs: Vec<(PathBuf, u32)> = Vec::new();
    let mut files: Vec<PathBuf> = Vec::new();
    let mut links: Vec<PathBuf> = Vec::new();
    let mut stack = vec![PathBuf::new()];
    fs::create_dir_all(dst)?;
    while let Some(rel) = stack.pop() {
        for entry in fs::read_dir(src.join(&rel))? {
            let entry = entry?;
            let rel = rel.join(entry.file_name());
            let meta = entry.metadata()?;
            if meta.is_dir() {
                fs::create_dir(dst.join(&rel))?;
                dirs.push((rel.clone(), meta.mode() & 0o7777));
                stack.push(rel);
            } else if meta.is_file() {
                files.push(rel);
            } else if meta.file_type().is_symlink() {
                links.push(rel);
            }
        }
    }
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let bytes = AtomicUsize::new(0);
    let first_error: Mutex<Option<io::Error>> = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..SEED_THREADS.min(files.len().max(1)) {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(rel) = files.get(i) else { return };
                    match copy_file(&src.join(rel), &dst.join(rel)) {
                        Ok(n) => {
                            bytes.fetch_add(n as usize, Ordering::Relaxed);
                        }
                        Err(e) => {
                            stop.store(true, Ordering::Relaxed);
                            first_error.lock().expect("error lock").get_or_insert(e);
                        }
                    }
                }
            });
        }
    });
    if let Some(e) = first_error.into_inner().expect("error lock") {
        return Err(e);
    }
    for rel in &links {
        std::os::unix::fs::symlink(fs::read_link(src.join(rel))?, dst.join(rel))?;
    }
    // Children first, so a read-only directory is closed after its contents are written.
    for (rel, mode) in dirs.iter().rev() {
        fs::set_permissions(dst.join(rel), fs::Permissions::from_mode(*mode))?;
    }
    Ok(LowerStats {
        files: (files.len() + links.len()) as u64,
        bytes: bytes.load(Ordering::Relaxed) as u64,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LowerStats {
    files: u64,
    bytes: u64,
}

fn copy_file(from: &Path, to: &Path) -> io::Result<u64> {
    let n = fs::copy(from, to)?;
    if let Ok(modified) = fs::metadata(from).and_then(|m| m.modified()) {
        let _ = File::options()
            .write(true)
            .open(to)
            .and_then(|f| f.set_modified(modified));
    }
    Ok(n)
}

fn sync_dir(dir: &Path) {
    // Best effort: some mounts refuse fsync on a directory.
    let _ = File::open(dir).and_then(|d| d.sync_all());
}

/// Write `bytes` to `dir/name` through `name.part`, fsync, then rename: the name never holds
/// half a file.
fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let part = dir.join(format!("{name}.part"));
    let mut file = File::create(&part)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&part, dir.join(name))?;
    sync_dir(dir);
    Ok(())
}

/// Copy `src` to `dir/name` through `name.part` and hash it on the way. Returns the SHA-256 in
/// hex and the size.
fn copy_commit(src: &Path, dir: &Path, name: &str) -> io::Result<(String, u64)> {
    let part = dir.join(format!("{name}.part"));
    let mut from = File::open(src)?;
    let mut to = File::create(&part)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = from.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        to.write_all(&buf[..n])?;
        total += n as u64;
    }
    to.sync_all()?;
    fs::rename(&part, dir.join(name))?;
    sync_dir(dir);
    Ok((hex(&hasher.finalize()), total))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hex(&hasher.finalize()));
        }
        hasher.update(&buf[..n]);
    }
}

// ---------------------------------------------------------------------------- generations

/// Check one generation against its manifest: the archive is a plain file name, it has the
/// recorded size and its SHA-256 matches.
fn verify_generation(root: &Path, home_id: &str, generation: &str) -> Result<Manifest, String> {
    let dir = gen_dir(root, generation);
    let text =
        fs::read_to_string(dir.join("manifest.json")).map_err(|e| format!("manifest: {e}"))?;
    let m: Manifest = serde_json::from_str(&text).map_err(|e| format!("manifest: {e}"))?;
    if m.schema != SCHEMA || m.home_id != home_id || m.generation != generation {
        return Err("manifest does not describe this generation".into());
    }
    if m.archive.contains(['/', '\\']) || m.archive.starts_with('.') || m.archive.is_empty() {
        return Err("manifest names an archive outside its generation".into());
    }
    let archive = dir.join(&m.archive);
    let size = fs::metadata(&archive)
        .map_err(|e| format!("archive: {e}"))?
        .len();
    if size != m.archive_bytes {
        return Err(format!(
            "archive has {size} bytes, the manifest says {}",
            m.archive_bytes
        ));
    }
    let sum = sha256_file(&archive).map_err(|e| format!("archive: {e}"))?;
    if sum != m.sha256 {
        return Err("archive does not match the manifest's SHA-256".into());
    }
    Ok(m)
}

fn list_generations(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(root.join("gen"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| is_gen_name(n))
        .collect();
    names.sort();
    names
}

struct Picked {
    manifest: Option<Manifest>,
    skipped: u64,
}

/// A generation that verifies and, for an overlay, whose lower is committed.
fn usable_generation(root: &Path, home_id: &str, generation: &str) -> Result<Manifest, String> {
    let m = verify_generation(root, home_id, generation)?;
    match (&m.mode, &m.lower_id) {
        (HomeMode::Overlay, Some(id)) if lower_meta_path(root, id).is_file() => Ok(m),
        (HomeMode::Overlay, _) => Err("its lower is missing".to_string()),
        _ => Ok(m),
    }
}

/// Whether any generation has a manifest, that is, was committed.
fn has_committed(root: &Path) -> bool {
    list_generations(root)
        .iter()
        .any(|g| gen_dir(root, g).join("manifest.json").is_file())
}

/// The newest generation that verifies, and an overlay generation also needs its lower to be
/// committed. Each rejected one is counted and skipped.
fn pick_generation(root: &Path, home_id: &str) -> Picked {
    let mut skipped = 0;
    for generation in list_generations(root).iter().rev() {
        match usable_generation(root, home_id, generation) {
            Ok(m) => {
                return Picked {
                    manifest: Some(m),
                    skipped,
                };
            }
            Err(why) => {
                skipped += 1;
                eprintln!("lambox-init: home generation {generation} skipped: {why}");
            }
        }
    }
    Picked {
        manifest: None,
        skipped,
    }
}

/// Remove what is older than the `keep`-th newest generation that verifies. `written` is the
/// generation just flushed, known good; with fewer than `keep` good ones nothing is removed.
/// Only called after the new manifest is in place.
fn prune(root: &Path, home_id: &str, keep: usize, written: &str) {
    let all = list_generations(root);
    let mut good = 0;
    let mut oldest_kept = None;
    for g in all.iter().rev() {
        if g == written || usable_generation(root, home_id, g).is_ok() {
            good += 1;
            if good == keep {
                oldest_kept = Some(g);
                break;
            }
        }
    }
    let Some(oldest_kept) = oldest_kept else {
        return;
    };
    for g in all.iter().filter(|g| *g < oldest_kept) {
        let _ = fs::remove_dir_all(gen_dir(root, g));
    }
}

// ---------------------------------------------------------------------------- the home

struct Active {
    spec: HomeSpec,
    info: HomeInfo,
    mode: HomeMode,
    lower_id: Option<String>,
    lower_bytes: u64,
    root: PathBuf,
    upper: PathBuf,
    path: PathBuf,
    stage: PathBuf,
    keep: usize,
    exclude: Vec<String>,
    interval: u64,
    /// When the last flush started, or when the restored generation was taken.
    covered_until: Option<SystemTime>,
}

pub struct Home {
    runner: Arc<dyn Runner>,
    active: Mutex<Option<Active>>,
    setup: Mutex<()>,
    flushing: Mutex<()>,
    timer: AtomicBool,
    /// Where the kernel lists mounts; a test points it at a file.
    mounts_file: PathBuf,
}

impl Default for Home {
    fn default() -> Self {
        Self::with_runner(Arc::new(SysRunner))
    }
}

fn is_mounted(proc_mounts: &str, target: &Path) -> bool {
    proc_mounts.lines().any(|l| {
        l.split_whitespace()
            .nth(1)
            .is_some_and(|m| Path::new(&m.replace("\\040", " ")) == target)
    })
}

impl Home {
    pub fn with_runner(runner: Arc<dyn Runner>) -> Self {
        Self {
            runner,
            active: Mutex::new(None),
            setup: Mutex::new(()),
            flushing: Mutex::new(()),
            timer: AtomicBool::new(false),
            mounts_file: PathBuf::from("/proc/mounts"),
        }
    }

    pub fn info(&self) -> Option<HomeInfo> {
        self.active
            .lock()
            .expect("home lock")
            .as_ref()
            .map(|a| a.info.clone())
    }

    fn mount_fs(&self, spec: &HomeSpec, mount: &Path) -> Result<(), HomeError> {
        let mounts = fs::read_to_string(&self.mounts_file).unwrap_or_default();
        if is_mounted(&mounts, mount) {
            return Ok(());
        }
        fs::create_dir_all(mount).map_err(|e| io_failed("mount point", &e))?;
        fs::set_permissions(mount, fs::Permissions::from_mode(0o700))
            .map_err(|e| io_failed("mount point", &e))?;
        let mut argv = words(&["mount", "-t", "s3files"]);
        if let Some(ap) = &spec.ap {
            argv.extend(["-o".into(), format!("accesspoint={ap}")]);
        }
        argv.extend([spec.fs.clone(), mount.display().to_string()]);
        match self.runner.run(&argv, MOUNT_TIMEOUT) {
            Ok(out) if out.ok => Ok(()),
            Ok(out) => Err(failed(format!(
                "mounting {} failed (the image needs amazon-efs-utils 4.0.0 or later, the \
                 capabilities to mount, and an execution role that may mount it): {}",
                spec.fs, out.stderr
            ))),
            Err(e) => Err(io_failed("mount", &e)),
        }
    }

    /// Mount the overlay, only through the capability-dropping helper.
    fn mount_overlay(
        &self,
        lower: &Path,
        upper: &Path,
        work: &Path,
        at: &Path,
    ) -> Result<(), HomeError> {
        let exe = std::env::current_exe().map_err(|e| io_failed("current_exe", &e))?;
        let options = overlay_options(lower, upper, work);
        require_metacopy(&options)?;
        let inner = vec![
            "mount".to_string(),
            "-t".into(),
            "overlay".into(),
            "overlay".into(),
            "-o".into(),
            options,
            at.display().to_string(),
        ];
        let setpriv = self.runner.which("setpriv");
        let argv = cap_exec_argv(setpriv.as_deref(), &exe, &inner);
        match self.runner.run(&argv, MOUNT_TIMEOUT) {
            Ok(out) if out.ok => Ok(()),
            Ok(out) => Err(failed(format!(
                "the overlay was not mounted (it is never mounted with CAP_DAC_READ_SEARCH, and always \
                 with metacopy=on, which the kernel must support): {}",
                out.stderr
            ))),
            Err(e) => Err(io_failed("overlay mount", &e)),
        }
    }

    fn unpack(&self, archive: &Path, dest: &Path, overlay: bool) -> Result<(), HomeError> {
        let ext = archive.extension().and_then(|e| e.to_str()).unwrap_or("");
        let codec =
            codec_for_ext(ext).ok_or_else(|| failed("the archive has an unknown compression"))?;
        if self.runner.which(&codec.decompress[0]).is_none() {
            return Err(failed(format!(
                "{} is not installed, so the archive cannot be read",
                codec.decompress[0]
            )));
        }
        fs::create_dir_all(dest).map_err(|e| io_failed("restore directory", &e))?;
        let out = self
            .runner
            .pipeline(
                &[codec.decompress, tar_extract(dest, overlay)],
                Some(archive),
                None,
            )
            .map_err(|e| io_failed("unpack", &e))?;
        if out.ok {
            Ok(())
        } else {
            Err(failed(format!(
                "unpacking {} failed: {}",
                archive.display(),
                out.stderr
            )))
        }
    }

    /// `PUT /v1/home`.
    pub fn up(&self, spec: &HomeSpec) -> Result<HomeInfo, HomeError> {
        let _setup = self.setup.lock().expect("setup lock");
        if let Some(active) = self.active.lock().expect("home lock").as_ref() {
            return if &active.spec == spec {
                Ok(active.info.clone())
            } else {
                Err(conflict("a different home is already set up on this VM"))
            };
        }
        let start = Instant::now();
        let r = resolve(spec)?;
        let mounts = fs::read_to_string(&self.mounts_file).unwrap_or_default();
        if is_mounted(&mounts, &r.path) {
            return Err(conflict("something is already mounted at path"));
        }
        self.mount_fs(spec, &r.mount)?;
        let root = home_root(&r.mount, &spec.home_id);
        fs::create_dir_all(root.join("gen")).map_err(|e| io_failed("home directory", &e))?;
        fs::create_dir_all(root.join("lower")).map_err(|e| io_failed("home directory", &e))?;
        fs::create_dir_all(&r.path).map_err(|e| io_failed("path", &e))?;
        let picked = pick_generation(&root, &spec.home_id);
        if picked.manifest.is_none() && has_committed(&root) {
            return Err(failed(format!(
                "no stored generation of the home verifies ({} skipped); not starting an empty home",
                picked.skipped
            )));
        }
        let local = scan_tree(
            &r.path,
            if spec.mode == HomeMode::Tar {
                0
            } else {
                r.threshold
            },
        )
        .map_err(|e| io_failed("path", &e))?;
        let stored = picked.manifest.as_ref().map(|m| (m.mode, m.home_bytes));
        let decision = decide(spec.mode, r.threshold, stored, local.bytes);

        let state_home = r.state.join(&spec.home_id);
        let (upper, work) = (state_home.join("upper"), state_home.join("work"));
        let stage = state_home.join("stage");
        fs::create_dir_all(&stage).map_err(|e| io_failed("state_dir", &e))?;
        let mut lower_id = None;
        let mut lower_bytes = 0;
        let mut home_bytes = local.bytes;
        let restored = picked
            .manifest
            .as_ref()
            .filter(|_| decision.action != Action::Fresh);

        // Verified above; nothing is unpacked or mounted before this point.
        if let Some(m) = restored {
            let archive = gen_dir(&root, &m.generation).join(&m.archive);
            home_bytes = m.home_bytes;
            if decision.mode == HomeMode::Overlay && decision.action == Action::Restore {
                reset_dir(&upper)?;
                self.unpack(&archive, &upper, true)?;
                lower_id = m.lower_id.clone();
                lower_bytes = read_lower_meta(&root, m.lower_id.as_deref())?.bytes;
            } else {
                self.unpack(&archive, &r.path, false)?;
            }
        }
        if decision.mode == HomeMode::Overlay {
            if lower_id.is_none() {
                let (id, bytes) = self.new_lower(&root, &r.path, decision.action)?;
                lower_id = Some(id);
                lower_bytes = bytes;
                reset_dir(&upper)?;
            }
            reset_dir(&work)?;
            let lower = lower_dir(&root, lower_id.as_deref().expect("a lower"));
            self.mount_overlay(&lower, &upper, &work, &r.path)?;
        }
        let info = HomeInfo {
            home_id: spec.home_id.clone(),
            path: spec.path.clone(),
            fs: spec.fs.clone(),
            ap: spec.ap.clone(),
            mount_path: r.mount.display().to_string(),
            mode: decision.mode,
            cap_dropped: decision.mode == HomeMode::Overlay,
            restored_generation: restored.map(|m| m.generation.clone()),
            skipped_generations: picked.skipped,
            home_bytes,
            setup_millis: start.elapsed().as_millis() as u64,
            note: decision.note,
            last_flush: None,
        };
        let covered_until = restored.map(|m| UNIX_EPOCH + Duration::from_millis(m.taken_at_ms));
        *self.active.lock().expect("home lock") = Some(Active {
            spec: spec.clone(),
            info: info.clone(),
            mode: decision.mode,
            lower_id,
            lower_bytes,
            root,
            upper,
            path: r.path,
            stage,
            keep: r.keep,
            exclude: spec.exclude.clone(),
            interval: r.interval,
            covered_until,
        });
        Ok(info)
    }

    /// Write a new lower before any overlay uses it: a copy of `path` when the home brings
    /// content, an empty one otherwise. Committed by its meta file, written last.
    fn new_lower(
        &self,
        root: &Path,
        path: &Path,
        action: Action,
    ) -> Result<(String, u64), HomeError> {
        let id = gen_name(now_ms());
        let dir = lower_dir(root, &id);
        let stats = if matches!(action, Action::Seed | Action::Promote) {
            populate_lower(path, &dir)
                .map_err(|e| io_failed("copying the home to the mount", &e))?
        } else {
            fs::create_dir_all(&dir).map_err(|e| io_failed("lower", &e))?;
            LowerStats { files: 0, bytes: 0 }
        };
        let meta = LowerMeta {
            schema: SCHEMA,
            lower_id: id.clone(),
            files: stats.files,
            bytes: stats.bytes,
        };
        let json = serde_json::to_vec_pretty(&meta).expect("meta serializes");
        write_atomic(&root.join("lower"), &format!("{id}.json"), &json)
            .map_err(|e| io_failed("lower meta", &e))?;
        Ok((id, stats.bytes))
    }

    /// `POST /v1/home/flush`, and the timer and hooks with `force` false.
    pub fn flush(&self, force: bool) -> Result<Option<HomeFlush>, HomeError> {
        let Ok(_flushing) = self.flushing.try_lock() else {
            return Err(conflict("a flush is already running"));
        };
        let start = Instant::now();
        let (snapshot, root) = {
            let guard = self.active.lock().expect("home lock");
            let Some(a) = guard.as_ref() else {
                return Ok(None);
            };
            (Snapshot::of(a), a.root.clone())
        };
        let source = if snapshot.mode == HomeMode::Overlay {
            &snapshot.upper
        } else {
            &snapshot.path
        };
        let began = SystemTime::now();
        let stats = scan_tree(source, u64::MAX).map_err(|e| io_failed("scanning the home", &e))?;
        if !force
            && let Some(covered) = snapshot.covered_until
            && stats.newest.is_none_or(|n| n <= covered)
        {
            return Ok(Some(self.last_flush_or_skipped()));
        }
        let codec = pick_codec(self.runner.as_ref());
        if self.runner.which(&codec.compress[0]).is_none() || self.runner.which("tar").is_none() {
            return Err(failed("tar and zstd or gzip must be installed to flush"));
        }
        let generation = gen_name(now_ms());
        let overlay = snapshot.mode == HomeMode::Overlay;
        let (archive, label) = (
            format!(
                "{}.tar.{}",
                if overlay { "upper" } else { "home" },
                codec.ext
            ),
            "archive",
        );
        fs::create_dir_all(&snapshot.stage).map_err(|e| io_failed("staging", &e))?;
        let staged = snapshot.stage.join(&archive);
        let out = self
            .runner
            .pipeline(
                &[
                    tar_create(source, overlay, &snapshot.exclude),
                    codec.compress,
                ],
                None,
                Some(&staged),
            )
            .map_err(|e| io_failed("packing", &e))?;
        if !out.ok {
            return Err(failed(format!(
                "packing the {label} failed: {}",
                out.stderr
            )));
        }
        if !out.stderr.is_empty() {
            eprintln!("lambox-init: home flush warning: {}", out.stderr);
        }
        let dir = gen_dir(&root, &generation);
        fs::create_dir_all(&dir).map_err(|e| io_failed("generation directory", &e))?;
        let (sha256, archive_bytes) = copy_commit(&staged, &dir, &archive)
            .map_err(|e| io_failed("copying to the mount", &e))?;
        let _ = fs::remove_file(&staged);
        let manifest = Manifest {
            schema: SCHEMA,
            home_id: snapshot.home_id.clone(),
            mode: snapshot.mode,
            generation: generation.clone(),
            taken_at_ms: began
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
            archive,
            archive_bytes,
            sha256: sha256.clone(),
            files: stats.entries,
            home_bytes: stats.bytes + snapshot.lower_bytes,
            lower_id: snapshot.lower_id.clone(),
        };
        let json = serde_json::to_vec_pretty(&manifest).expect("manifest serializes");
        // The manifest is the commit: it goes in last, and nothing is pruned before it.
        write_atomic(&dir, "manifest.json", &json).map_err(|e| io_failed("manifest", &e))?;
        prune(&root, &snapshot.home_id, snapshot.keep, &generation);
        let flush = HomeFlush {
            generation,
            written: true,
            archive_bytes,
            sha256,
            files: stats.entries,
            millis: start.elapsed().as_millis() as u64,
        };
        if let Some(a) = self.active.lock().expect("home lock").as_mut() {
            a.covered_until = Some(began);
            a.info.last_flush = Some(flush.clone());
        }
        Ok(Some(flush))
    }

    fn last_flush_or_skipped(&self) -> HomeFlush {
        let last = self.info().and_then(|i| i.last_flush);
        let restored = self.info().and_then(|i| i.restored_generation);
        let mut flush = last.unwrap_or(HomeFlush {
            generation: restored.unwrap_or_default(),
            written: false,
            archive_bytes: 0,
            sha256: String::new(),
            files: 0,
            millis: 0,
        });
        flush.written = false;
        flush
    }

    /// The interval of the automatic flush, when there is a home and it is on.
    pub fn interval(&self) -> Option<Duration> {
        let a = self.active.lock().expect("home lock");
        a.as_ref()
            .filter(|a| a.interval > 0)
            .map(|a| Duration::from_secs(a.interval))
    }
}

struct Snapshot {
    home_id: String,
    mode: HomeMode,
    lower_id: Option<String>,
    lower_bytes: u64,
    upper: PathBuf,
    path: PathBuf,
    stage: PathBuf,
    keep: usize,
    exclude: Vec<String>,
    covered_until: Option<SystemTime>,
}

impl Snapshot {
    fn of(a: &Active) -> Self {
        Self {
            home_id: a.info.home_id.clone(),
            mode: a.mode,
            lower_id: a.lower_id.clone(),
            lower_bytes: a.lower_bytes,
            upper: a.upper.clone(),
            path: a.path.clone(),
            stage: a.stage.clone(),
            keep: a.keep,
            exclude: a.exclude.clone(),
            covered_until: a.covered_until,
        }
    }
}

fn reset_dir(dir: &Path) -> Result<(), HomeError> {
    match fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_failed("local state", &e)),
    }
    fs::create_dir_all(dir).map_err(|e| io_failed("local state", &e))
}

fn read_lower_meta(root: &Path, lower_id: Option<&str>) -> Result<LowerMeta, HomeError> {
    let id = lower_id.ok_or_else(|| failed("the generation has no lower"))?;
    let text =
        fs::read_to_string(lower_meta_path(root, id)).map_err(|e| io_failed("lower meta", &e))?;
    serde_json::from_str(&text).map_err(|e| failed(format!("lower meta: {e}")))
}

// ---------------------------------------------------------------------------- routes and hooks

/// `PUT /v1/home`.
pub async fn put(State(shared): State<Arc<Shared>>, body: Bytes) -> Response {
    let Ok(spec) = serde_json::from_slice::<HomeSpec>(&body) else {
        return bad(
            "expected a home spec: {\"fs\":\"fs-...\",\"home_id\":\"...\",\"path\":\"/...\"}",
        )
        .into_response();
    };
    let s = shared.clone();
    let result = tokio::task::spawn_blocking(move || s.home.up(&spec)).await;
    match result {
        Ok(Ok(info)) => {
            start_timer(&shared);
            Json(info).into_response()
        }
        Ok(Err(e)) => e.into_response(),
        Err(e) => failed(format!("the setup task ended: {e}")).into_response(),
    }
}

/// `GET /v1/home`.
pub async fn get(State(shared): State<Arc<Shared>>) -> Response {
    match shared.home.info() {
        Some(info) => Json(info).into_response(),
        None => api_error(
            StatusCode::NOT_FOUND,
            ErrorCode::FsNotFound,
            "no home is set up",
            false,
        ),
    }
}

/// `POST /v1/home/flush`.
pub async fn flush(State(shared): State<Arc<Shared>>) -> Response {
    let s = shared.clone();
    match tokio::task::spawn_blocking(move || s.home.flush(true)).await {
        Ok(Ok(Some(flush))) => Json(flush).into_response(),
        Ok(Ok(None)) => api_error(
            StatusCode::NOT_FOUND,
            ErrorCode::FsNotFound,
            "no home is set up",
            false,
        ),
        Ok(Err(e)) => e.into_response(),
        Err(e) => failed(format!("the flush task ended: {e}")).into_response(),
    }
}

fn start_timer(shared: &Arc<Shared>) {
    let Some(every) = shared.home.interval() else {
        return;
    };
    if shared.home.timer.swap(true, Ordering::SeqCst) {
        return;
    }
    let shared = Arc::downgrade(shared);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            let Some(shared) = shared.upgrade() else {
                return;
            };
            let _ = flush_for_hook(&shared, Duration::from_secs(600)).await;
        }
    });
}

/// A flush that skips when nothing changed, for the timer and the suspend and terminate
/// hooks. It never fails the hook: the platform's limit is 60 s, and a flush that does not fit
/// keeps running on its own thread while the hook goes on.
pub async fn flush_for_hook(shared: &Arc<Shared>, budget: Duration) -> Option<HomeFlush> {
    shared.home.info()?;
    let s = shared.clone();
    let task = tokio::task::spawn_blocking(move || s.home.flush(false));
    match tokio::time::timeout(budget, task).await {
        Ok(Ok(Ok(flush))) => flush,
        Ok(Ok(Err(e))) => {
            eprintln!("lambox-init: home flush failed: {}", e.message);
            None
        }
        Ok(Err(_)) | Err(_) => {
            eprintln!(
                "lambox-init: home flush did not finish in {} s",
                budget.as_secs()
            );
            None
        }
    }
}

pub const HOOK_BUDGET: Duration = HOOK_FLUSH_BUDGET;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    fn scratch(name: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lambox-home-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn spec(base: &Path) -> HomeSpec {
        HomeSpec {
            fs: "fs-0123".into(),
            ap: Some("fsap-0456".into()),
            home_id: "crew-1".into(),
            path: base.join("home").display().to_string(),
            mode: HomeMode::Auto,
            auto_threshold_bytes: None,
            mount_path: Some(base.join("mnt").display().to_string()),
            state_dir: Some(base.join("state").display().to_string()),
            exclude: vec![],
            flush_interval_seconds: Some(0),
            keep_generations: None,
        }
    }

    /// Real tar and compressors, a fake `mount`: the mount point is a plain directory, so
    /// the "S3 Files" side is local too. Every mount command is recorded and checked.
    struct Fake {
        calls: Mutex<Vec<Vec<String>>>,
        violations: Mutex<Vec<String>>,
        mount_fails: bool,
        overlay_fails: bool,
        hide: Vec<&'static str>,
        lower_to_check: Mutex<Option<PathBuf>>,
    }

    impl Fake {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::default(),
                violations: Mutex::default(),
                mount_fails: false,
                overlay_fails: false,
                hide: vec![],
                lower_to_check: Mutex::default(),
            })
        }
        fn with(f: impl FnOnce(&mut Self)) -> Arc<Self> {
            let mut fake = Arc::try_unwrap(Self::new()).ok().unwrap();
            f(&mut fake);
            Arc::new(fake)
        }
        fn overlay_mounts(&self) -> Vec<Vec<String>> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.iter().any(|a| a == "overlay"))
                .cloned()
                .collect()
        }
        fn count(&self, word: &str) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.iter().any(|a| a == word))
                .count()
        }
    }

    impl Runner for Fake {
        fn run(&self, argv: &[String], _t: Duration) -> io::Result<Output> {
            self.calls.lock().unwrap().push(argv.to_vec());
            let is_overlay = argv.iter().any(|a| a == "overlay");
            if is_overlay {
                // Only through the helper, which verifies the bit, and the lower is committed.
                let at = argv.iter().position(|a| a == CAP_EXEC_ARG);
                let guarded = match at {
                    Some(1) => argv[0].ends_with("lambox-init") || argv[0].contains("lambox_init"),
                    Some(3) => argv[1] == "--bounding-set=-dac_read_search",
                    _ => false,
                };
                if !guarded {
                    self.violations
                        .lock()
                        .unwrap()
                        .push(format!("unguarded overlay mount: {argv:?}"));
                }
                if let Some(dir) = self.lower_to_check.lock().unwrap().as_ref() {
                    let committed = fs::read_dir(dir)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .any(|e| e.path().extension().is_some_and(|x| x == "json"));
                    if !committed {
                        self.violations
                            .lock()
                            .unwrap()
                            .push("mounted before the lower was committed".into());
                    }
                }
                return Ok(Output {
                    ok: !self.overlay_fails,
                    stderr: "overlay failed".into(),
                });
            }
            Ok(Output {
                ok: !self.mount_fails,
                stderr: "access denied".into(),
            })
        }
        fn pipeline(
            &self,
            s: &[Vec<String>],
            i: Option<&Path>,
            o: Option<&Path>,
        ) -> io::Result<Output> {
            SysRunner.pipeline(s, i, o)
        }
        fn which(&self, program: &str) -> Option<PathBuf> {
            if self.hide.contains(&program) {
                return None;
            }
            SysRunner.which(program)
        }
    }

    fn home(fake: &Arc<Fake>) -> Home {
        Home::with_runner(fake.clone())
    }

    // ------------------------------------------------------------------ the spec

    #[test]
    fn a_spec_is_checked_before_anything_runs() {
        let base = scratch("spec");
        let ok = spec(&base);
        assert!(resolve(&ok).is_ok());
        let mut cases: Vec<HomeSpec> = Vec::new();
        for edit in [
            |s: &mut HomeSpec| s.fs = "-o".into(),
            |s: &mut HomeSpec| s.fs = "fs-1;rm".into(),
            |s: &mut HomeSpec| s.ap = Some("fsap-1,x".into()),
            |s: &mut HomeSpec| s.ap = Some("x".into()),
            |s: &mut HomeSpec| s.home_id = "../x".into(),
            |s: &mut HomeSpec| s.home_id = ".hidden".into(),
            |s: &mut HomeSpec| s.home_id = String::new(),
            |s: &mut HomeSpec| s.path = "relative".into(),
            |s: &mut HomeSpec| s.path = "/".into(),
            |s: &mut HomeSpec| s.path = "/a/../b".into(),
            |s: &mut HomeSpec| s.path = "/a,b".into(),
            |s: &mut HomeSpec| s.path = "/proc/x".into(),
            |s: &mut HomeSpec| s.mount_path = Some("/dev/shm/m".into()),
            |s: &mut HomeSpec| s.keep_generations = Some(0),
        ] {
            let mut s = ok.clone();
            edit(&mut s);
            cases.push(s);
        }
        for s in cases {
            assert_eq!(
                resolve(&s).err().map(|e| e.code),
                Some(ErrorCode::BadRequest),
                "{s:?}"
            );
        }
    }

    #[test]
    fn the_path_the_mount_and_the_state_do_not_nest() {
        let base = scratch("nest");
        let mut s = spec(&base);
        s.state_dir = Some(format!("{}/inside", s.mount_path.clone().unwrap()));
        assert!(resolve(&s).is_err());
        let mut s = spec(&base);
        s.mount_path = Some(format!("{}/inside", s.path));
        assert!(resolve(&s).is_err());
        let mut s = spec(&base);
        s.state_dir = Some(base.display().to_string());
        assert!(resolve(&s).is_err());
    }

    // ------------------------------------------------------------------ the decision

    #[test]
    fn the_mode_follows_the_request_the_stored_home_and_the_size() {
        use Action::*;
        use HomeMode::*;
        let t = 100;
        let d = |req, stored, local| {
            let x = decide(req, t, stored, local);
            (x.mode, x.action)
        };
        // New homes.
        assert_eq!(d(Auto, None, 0), (Tar, Fresh));
        assert_eq!(d(Auto, None, 99), (Tar, Fresh));
        assert_eq!(d(Auto, None, 100), (Overlay, Seed));
        assert_eq!(d(Overlay, None, 0), (Overlay, Fresh));
        assert_eq!(d(Overlay, None, 5), (Overlay, Seed));
        assert_eq!(d(Tar, None, 10_000), (Tar, Fresh));
        // Stored overlay stays an overlay.
        assert_eq!(d(Auto, Some((Overlay, 1)), 0), (Overlay, Restore));
        let kept = decide(Tar, t, Some((Overlay, 1)), 0);
        assert_eq!((kept.mode, kept.action), (Overlay, Restore));
        assert!(kept.note.is_some());
        // Stored tar grows into an overlay by request or by size, never the other way.
        assert_eq!(d(Auto, Some((Tar, 99)), 0), (Tar, Restore));
        assert_eq!(d(Auto, Some((Tar, 100)), 0), (Overlay, Promote));
        assert_eq!(d(Overlay, Some((Tar, 1)), 0), (Overlay, Promote));
        assert_eq!(d(Tar, Some((Tar, 10_000)), 0), (Tar, Restore));
    }

    // ------------------------------------------------------------------ the capability

    #[test]
    fn the_bounding_set_is_read_from_the_status_text() {
        let with = "Name:\tx\nCapBnd:\t000001ffffffffff\n";
        let without = "CapBnd:\t000001fffffffffb\n";
        assert_eq!(bounding_has(with, 2), Ok(true));
        assert_eq!(bounding_has(without, 2), Ok(false));
        assert_eq!(bounding_has(without, 0), Ok(true));
        assert!(bounding_has("Name:\tx\n", 2).is_err());
        assert!(bounding_has("CapBnd:\tzz\n", 2).is_err());
        assert_eq!(bounding_has(with, 70), Ok(false));
    }

    #[test]
    fn the_helper_runs_the_mount_after_the_cap_is_dropped_and_checked() {
        let inner = vec!["mount".to_string(), "-t".into(), "overlay".into()];
        let exe = Path::new("/sbin/lambox-init");
        let a = cap_exec_argv(Some(Path::new("/usr/bin/setpriv")), exe, &inner);
        assert_eq!(
            a[..5],
            [
                "/usr/bin/setpriv",
                "--bounding-set=-dac_read_search",
                "/sbin/lambox-init",
                CAP_EXEC_ARG,
                "--"
            ]
        );
        assert_eq!(a[5..], inner);
        let b = cap_exec_argv(None, exe, &inner);
        assert_eq!(b[..4], ["/sbin/lambox-init", CAP_EXEC_ARG, "--drop", "--"]);
        assert_eq!(b[4..], inner);
    }

    #[test]
    fn the_helper_refuses_a_bad_command_line() {
        assert_eq!(cap_exec_main(&[]), 99);
        assert_eq!(cap_exec_main(&["--drop".into()]), 99);
        assert_eq!(cap_exec_main(&["true".into(), "x".into()]), 99);
    }

    // ------------------------------------------------------------------ generations

    fn commit(
        root: &Path,
        generation: &str,
        mode: HomeMode,
        lower: Option<&str>,
        body: &[u8],
    ) -> Manifest {
        let dir = gen_dir(root, generation);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("home.tar.gz"), body).unwrap();
        let m = Manifest {
            schema: SCHEMA,
            home_id: "crew-1".into(),
            mode,
            generation: generation.into(),
            taken_at_ms: 1,
            archive: "home.tar.gz".into(),
            archive_bytes: body.len() as u64,
            sha256: hex(&Sha256::digest(body)),
            files: 1,
            home_bytes: 1,
            lower_id: lower.map(String::from),
        };
        fs::write(dir.join("manifest.json"), serde_json::to_vec(&m).unwrap()).unwrap();
        m
    }

    #[test]
    fn a_restore_takes_the_newest_generation_that_verifies() {
        let root = scratch("pick");
        commit(&root, "0000000000001", HomeMode::Tar, None, b"one");
        commit(&root, "0000000000002", HomeMode::Tar, None, b"two");
        let newest = commit(&root, "0000000000003", HomeMode::Tar, None, b"three");
        let picked = pick_generation(&root, "crew-1");
        assert_eq!(picked.manifest, Some(newest));
        assert_eq!(picked.skipped, 0);
        // Same size, different bytes: only the hash can tell.
        fs::write(
            gen_dir(&root, "0000000000003").join("home.tar.gz"),
            b"threx",
        )
        .unwrap();
        let picked = pick_generation(&root, "crew-1");
        assert_eq!(picked.manifest.unwrap().generation, "0000000000002");
        assert_eq!(picked.skipped, 1);
        // A different size.
        fs::write(
            gen_dir(&root, "0000000000002").join("home.tar.gz"),
            b"too long",
        )
        .unwrap();
        assert_eq!(
            pick_generation(&root, "crew-1")
                .manifest
                .unwrap()
                .generation,
            "0000000000001"
        );
    }

    #[test]
    fn a_generation_without_a_manifest_or_for_another_home_is_not_used() {
        let root = scratch("uncommitted");
        commit(&root, "0000000000001", HomeMode::Tar, None, b"one");
        let dir = gen_dir(&root, "0000000000002");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("home.tar.gz.part"), b"half").unwrap();
        assert_eq!(
            pick_generation(&root, "crew-1")
                .manifest
                .unwrap()
                .generation,
            "0000000000001"
        );
        assert_eq!(pick_generation(&root, "other").manifest, None);
    }

    #[test]
    fn a_manifest_cannot_name_an_archive_outside_its_generation() {
        let root = scratch("escape");
        let mut m = commit(&root, "0000000000001", HomeMode::Tar, None, b"one");
        fs::write(root.join("evil"), b"one").unwrap();
        for name in ["../../evil", "/etc/passwd", ".hidden", ""] {
            m.archive = name.into();
            fs::write(
                gen_dir(&root, "0000000000001").join("manifest.json"),
                serde_json::to_vec(&m).unwrap(),
            )
            .unwrap();
            assert!(
                verify_generation(&root, "crew-1", "0000000000001").is_err(),
                "{name}"
            );
        }
    }

    #[test]
    fn an_overlay_generation_needs_its_lower_to_be_committed() {
        let root = scratch("lower");
        fs::create_dir_all(root.join("lower")).unwrap();
        commit(&root, "0000000000001", HomeMode::Overlay, Some("L1"), b"up");
        assert_eq!(pick_generation(&root, "crew-1").manifest, None);
        fs::write(lower_meta_path(&root, "L1"), b"{}").unwrap();
        assert!(pick_generation(&root, "crew-1").manifest.is_some());
        commit(&root, "0000000000002", HomeMode::Overlay, None, b"up2");
        assert_eq!(
            pick_generation(&root, "crew-1")
                .manifest
                .unwrap()
                .generation,
            "0000000000001"
        );
    }

    #[test]
    fn pruning_keeps_the_newest_committed_generations() {
        let root = scratch("prune");
        for g in 1..=4 {
            commit(&root, &gen_name(g), HomeMode::Tar, None, b"x");
        }
        // An abandoned write older than the oldest kept goes; a newer one may be in flight.
        fs::create_dir_all(gen_dir(&root, &gen_name(2)).join("x")).unwrap();
        fs::remove_file(gen_dir(&root, &gen_name(2)).join("manifest.json")).unwrap();
        fs::create_dir_all(gen_dir(&root, &gen_name(9))).unwrap();
        prune(&root, "crew-1", 2, &gen_name(4));
        assert_eq!(
            list_generations(&root),
            [gen_name(3), gen_name(4), gen_name(9)]
        );
        prune(&root, "crew-1", 1, &gen_name(4));
        assert_eq!(list_generations(&root), [gen_name(4), gen_name(9)]);
        prune(&scratch("empty"), "crew-1", 1, &gen_name(1));
    }

    #[test]
    fn pruning_counts_only_generations_that_verify_and_keeps_the_last_good_one() {
        let root = scratch("prune-good");
        for g in 1..=4 {
            commit(&root, &gen_name(g), HomeMode::Tar, None, b"x");
        }
        // The two newest committed generations have a bad archive; 4 was just written.
        fs::write(gen_dir(&root, &gen_name(3)).join("home.tar.gz"), b"y").unwrap();
        fs::write(gen_dir(&root, &gen_name(4)).join("home.tar.gz"), b"y").unwrap();
        prune(&root, "crew-1", 2, &gen_name(4));
        // Good: 4 (written) and 2. Everything older than 2 goes; the bad 3 is not counted.
        assert_eq!(
            list_generations(&root),
            [gen_name(2), gen_name(3), gen_name(4)]
        );
        // Fewer good ones than `keep`: nothing is removed.
        fs::write(gen_dir(&root, &gen_name(2)).join("home.tar.gz"), b"y").unwrap();
        prune(&root, "crew-1", 2, &gen_name(9));
        assert_eq!(list_generations(&root).len(), 3);
        // Keeping one never removes the last good generation, however many bad ones are newer.
        commit(&root, &gen_name(1), HomeMode::Tar, None, b"x");
        prune(&root, "crew-1", 1, &gen_name(9));
        assert!(list_generations(&root).contains(&gen_name(1)));
    }

    fn tool(dir: &Path, name: &str, script: &str) -> String {
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    #[test]
    fn a_pipeline_accepts_a_tar_that_saw_a_file_change_and_nothing_else() {
        let dir = scratch("tar-changed");
        let out = dir.join("out");
        // A script just written can be "text file busy" while another test forks.
        let pipe = |stages: &[Vec<String>]| {
            for _ in 0..50 {
                match SysRunner.pipeline(stages, None, Some(&out)) {
                    Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    other => return other.unwrap(),
                }
            }
            panic!("still busy");
        };
        let run = |tar: &str| pipe(&[vec![tar.to_string()], vec!["cat".to_string()]]);
        let msg = "echo 'tar: a/log: file changed as we read it' >&2";
        let changed = tool(&dir.join("a"), "tar", &format!("echo data; {msg}; exit 1"));
        let r = run(&changed);
        assert!(r.ok, "{r:?}");
        assert_eq!(r.stderr, "", "a benign note is not a warning");
        assert_eq!(fs::read_to_string(&out).unwrap(), "data\n");
        // A socket in the tree adds a second benign line; any other line stays fatal.
        let sock = "echo 'tar: ./sock: socket ignored' >&2";
        let both = tool(&dir.join("f"), "tar", &format!("{msg}; {sock}; exit 1"));
        assert!(run(&both).ok);
        let sock_only = tool(&dir.join("g"), "tar", &format!("{sock}; exit 1"));
        assert!(!run(&sock_only).ok);
        let sock_zero = tool(&dir.join("h"), "tar", &format!("{sock}; exit 0"));
        let r = run(&sock_zero);
        assert!((r.ok, r.stderr.as_str()) == (true, ""), "{r:?}");
        // Another message, another status, another program, or no message: still a failure.
        let other = tool(
            &dir.join("b"),
            "tar",
            &format!("{msg}; echo 'tar: x: Cannot open' >&2; exit 1"),
        );
        let r = run(&other);
        assert!(!r.ok && r.stderr.contains("Cannot open"), "{r:?}");
        let two = tool(&dir.join("c"), "tar", &format!("{msg}; exit 2"));
        assert!(!run(&two).ok);
        let silent = tool(&dir.join("d"), "tar", "exit 1");
        assert!(!run(&silent).ok);
        let not_tar = tool(&dir.join("e"), "other", &format!("{msg}; exit 1"));
        assert!(!run(&not_tar).ok);
        // A later stage failing is not forgiven.
        let r = pipe(&[vec![changed], vec!["false".to_string()]]);
        assert!(!r.ok);
    }

    // ------------------------------------------------------------------ a tar home

    #[test]
    fn a_tar_home_comes_back_on_a_new_vm() {
        let base = scratch("tar");
        let fake = Fake::new();
        let mut s = spec(&base);
        s.exclude = vec!["target".into()];
        let first = home(&fake).up(&s).unwrap();
        assert_eq!(
            (first.mode, first.restored_generation.clone()),
            (HomeMode::Tar, None)
        );
        let path = base.join("home");
        write(&path.join("a/b.txt"), "hello");
        write(&path.join("target/big"), "junk");
        std::os::unix::fs::symlink("a/b.txt", path.join("link")).unwrap();
        fs::set_permissions(path.join("a/b.txt"), fs::Permissions::from_mode(0o640)).unwrap();
        let h = home(&fake);
        h.up(&s).unwrap();
        let flush = h.flush(true).unwrap().unwrap();
        assert!(flush.written && flush.archive_bytes > 0 && flush.files >= 3);
        assert_eq!(fake.count("s3files"), 2);
        let mounted: Vec<String> = fake.calls.lock().unwrap()[0].clone();
        assert_eq!(
            mounted[..5],
            ["mount", "-t", "s3files", "-o", "accesspoint=fsap-0456"]
        );
        // A second VM: the same mount, an empty home directory.
        fs::remove_dir_all(&path).unwrap();
        fs::remove_dir_all(base.join("state")).unwrap();
        let info = home(&fake).up(&s).unwrap();
        assert_eq!(info.restored_generation, Some(flush.generation));
        assert_eq!(fs::read_to_string(path.join("a/b.txt")).unwrap(), "hello");
        assert_eq!(
            fs::read_link(path.join("link")).unwrap(),
            Path::new("a/b.txt")
        );
        assert_eq!(
            fs::metadata(path.join("a/b.txt")).unwrap().mode() & 0o777,
            0o640
        );
        assert!(!path.join("target").exists(), "excluded");
        assert!(fake.overlay_mounts().is_empty());
        assert!(fake.violations.lock().unwrap().is_empty());
    }

    #[test]
    fn the_same_spec_is_idempotent_and_another_one_conflicts() {
        let base = scratch("idem");
        let fake = Fake::new();
        let h = home(&fake);
        let s = spec(&base);
        let a = h.up(&s).unwrap();
        assert_eq!(h.up(&s).unwrap(), a);
        assert_eq!(fake.count("s3files"), 1);
        let mut other = s.clone();
        other.home_id = "crew-2".into();
        assert_eq!(h.up(&other).unwrap_err().code, ErrorCode::HomeConflict);
        assert_eq!(h.info(), Some(a));
    }

    #[test]
    fn a_failed_mount_is_reported_and_leaves_no_home() {
        let base = scratch("mountfail");
        let fake = Fake::with(|f| f.mount_fails = true);
        let h = home(&fake);
        let err = h.up(&spec(&base)).unwrap_err();
        assert_eq!(err.code, ErrorCode::HomeFailed);
        assert!(err.message.contains("access denied"), "{}", err.message);
        assert!(h.info().is_none());
        assert_eq!(h.flush(true).unwrap(), None);
    }

    #[test]
    fn a_flush_skips_when_nothing_changed_and_a_forced_one_does_not() {
        let base = scratch("skip");
        let fake = Fake::new();
        let h = home(&fake);
        let s = spec(&base);
        h.up(&s).unwrap();
        write(&base.join("home/f"), "1");
        let first = h.flush(false).unwrap().unwrap();
        assert!(first.written);
        let again = h.flush(false).unwrap().unwrap();
        assert!(!again.written);
        assert_eq!(again.generation, first.generation);
        assert_eq!(
            list_generations(&home_root(&base.join("mnt"), "crew-1")).len(),
            1
        );
        std::thread::sleep(Duration::from_millis(30));
        write(&base.join("home/g"), "2");
        assert!(h.flush(false).unwrap().unwrap().written);
        std::thread::sleep(Duration::from_millis(3));
        assert!(h.flush(true).unwrap().unwrap().written);
    }

    #[test]
    fn a_flush_keeps_only_the_newest_generations() {
        let base = scratch("keep");
        let fake = Fake::new();
        let h = home(&fake);
        let mut s = spec(&base);
        s.keep_generations = Some(2);
        h.up(&s).unwrap();
        for i in 0..4 {
            write(&base.join("home/f"), &i.to_string());
            std::thread::sleep(Duration::from_millis(3));
            h.flush(true).unwrap();
        }
        assert_eq!(
            list_generations(&home_root(&base.join("mnt"), "crew-1")).len(),
            2
        );
    }

    #[test]
    fn a_flush_that_cannot_pack_leaves_no_generation() {
        let base = scratch("nopack");
        let fake = Fake::with(|f| f.hide = vec!["zstd", "gzip"]);
        let h = home(&fake);
        h.up(&spec(&base)).unwrap();
        assert_eq!(h.flush(true).unwrap_err().code, ErrorCode::HomeFailed);
        assert!(list_generations(&home_root(&base.join("mnt"), "crew-1")).is_empty());
    }

    #[test]
    fn gzip_is_the_fallback_and_the_archive_name_says_which() {
        let base = scratch("gzip");
        let fake = Fake::with(|f| f.hide = vec!["zstd"]);
        let h = home(&fake);
        h.up(&spec(&base)).unwrap();
        write(&base.join("home/f"), "1");
        let flush = h.flush(true).unwrap().unwrap();
        let dir = gen_dir(&home_root(&base.join("mnt"), "crew-1"), &flush.generation);
        assert!(dir.join("home.tar.gz").is_file());
        let m: Manifest =
            serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(
            (m.archive.as_str(), m.sha256),
            ("home.tar.gz", flush.sha256)
        );
    }

    #[test]
    fn a_corrupt_generation_is_never_unpacked() {
        let base = scratch("corrupt");
        let fake = Fake::new();
        let h = home(&fake);
        let s = spec(&base);
        h.up(&s).unwrap();
        write(&base.join("home/f"), "1");
        let flush = h.flush(true).unwrap().unwrap();
        let root = home_root(&base.join("mnt"), "crew-1");
        let archive = fs::read_dir(gen_dir(&root, &flush.generation))
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().starts_with("home.tar"))
            .unwrap()
            .path();
        let mut bytes = fs::read(&archive).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(&archive, bytes).unwrap();
        fs::remove_dir_all(base.join("home")).unwrap();
        let err = home(&fake).up(&s).unwrap_err();
        assert_eq!(err.code, ErrorCode::HomeFailed, "{}", err.message);
        assert!(!base.join("home/f").exists());
        // A generation that was never committed is not a stored generation: start empty.
        fs::remove_file(gen_dir(&root, &flush.generation).join("manifest.json")).unwrap();
        let info = home(&fake).up(&s).unwrap();
        assert_eq!(
            (info.restored_generation, info.skipped_generations),
            (None, 1)
        );
    }

    // ------------------------------------------------------------------ an overlay home

    fn big(base: &Path) -> HomeSpec {
        let mut s = spec(base);
        s.mode = HomeMode::Overlay;
        s
    }

    #[test]
    fn an_overlay_is_seeded_mounted_flushed_and_restored_with_the_cap_dropped() {
        let base = scratch("overlay");
        let fake = Fake::new();
        let s = big(&base);
        let path = base.join("home");
        write(&path.join("src/main.rs"), "fn main() {}");
        write(&path.join("README"), "hi");
        std::os::unix::fs::symlink("README", path.join("link")).unwrap();
        let root = home_root(&base.join("mnt"), "crew-1");
        let h = home(&fake);
        let info = h.up(&s).unwrap();
        assert_eq!((info.mode, info.cap_dropped), (HomeMode::Overlay, true));
        // The lower holds the home, committed by its meta file.
        let lowers: Vec<_> = fs::read_dir(root.join("lower"))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(lowers.len(), 2);
        let id = fs::read_dir(root.join("lower"))
            .unwrap()
            .flatten()
            .find_map(|e| {
                e.file_name()
                    .to_string_lossy()
                    .strip_suffix(".json")
                    .map(String::from)
            })
            .unwrap();
        assert_eq!(
            fs::read_to_string(lower_dir(&root, &id).join("src/main.rs")).unwrap(),
            "fn main() {}"
        );
        assert_eq!(
            fs::read_link(lower_dir(&root, &id).join("link")).unwrap(),
            Path::new("README")
        );
        let meta = read_lower_meta(&root, Some(&id)).unwrap();
        assert_eq!((meta.files, meta.bytes), (3, 14));
        // One mount, through the helper, with the lower, upper and work on the right sides.
        let mounts = fake.overlay_mounts();
        assert_eq!(mounts.len(), 1);
        let opts = mounts[0]
            .iter()
            .find(|a| a.starts_with("lowerdir="))
            .unwrap();
        assert!(opts.contains(&format!("lowerdir={}", lower_dir(&root, &id).display())));
        assert!(opts.contains(&format!(
            "upperdir={}",
            base.join("state/crew-1/upper").display()
        )));
        assert!(opts.contains(&format!(
            "workdir={}",
            base.join("state/crew-1/work").display()
        )));
        // The crew writes through the overlay: here, straight into the upper.
        write(&base.join("state/crew-1/upper/new.txt"), "n");
        let flush = h.flush(true).unwrap().unwrap();
        let m: Manifest = serde_json::from_slice(
            &fs::read(gen_dir(&root, &flush.generation).join("manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            (m.mode, m.lower_id.as_deref()),
            (HomeMode::Overlay, Some(id.as_str()))
        );
        assert!(m.archive.starts_with("upper.tar."));
        assert_eq!(m.home_bytes, 14 + 1);
        // A new VM: the upper comes back, the same lower is mounted again, nothing is copied.
        fs::remove_dir_all(base.join("state")).unwrap();
        let again = home(&fake).up(&s).unwrap();
        assert_eq!(again.restored_generation, Some(flush.generation));
        assert_eq!(
            fs::read_to_string(base.join("state/crew-1/upper/new.txt")).unwrap(),
            "n"
        );
        assert_eq!(fake.overlay_mounts().len(), 2);
        assert_eq!(fs::read_dir(root.join("lower")).unwrap().count(), 2);
        assert!(
            fake.violations.lock().unwrap().is_empty(),
            "{:?}",
            fake.violations.lock().unwrap()
        );
    }

    #[test]
    fn every_overlay_mount_uses_metacopy_on_through_the_helper() {
        let base = scratch("metacopy");
        let fake = Fake::new();
        write(&base.join("home/f"), "x");
        let s = big(&base);
        let h = home(&fake);
        h.up(&s).unwrap();
        write(&base.join("state/crew-1/upper/new.txt"), "n");
        let flush = h.flush(true).unwrap().unwrap();
        fs::remove_dir_all(base.join("state")).unwrap();
        // Restore on a new VM: a second mount of the same upper.
        let again = home(&fake).up(&s).unwrap();
        assert_eq!(again.restored_generation, Some(flush.generation));
        let mounts = fake.overlay_mounts();
        assert_eq!(mounts.len(), 2);
        for m in &mounts {
            let opts = m.iter().find(|a| a.starts_with("lowerdir=")).unwrap();
            assert!(opts.split(',').any(|o| o == "metacopy=on"), "{opts}");
        }
        assert!(fake.violations.lock().unwrap().is_empty());
    }

    #[test]
    fn a_mount_without_metacopy_is_refused() {
        assert!(require_metacopy("lowerdir=/a,upperdir=/b,workdir=/c,metacopy=on").is_ok());
        for bad in [
            "lowerdir=/a,upperdir=/b,workdir=/c",
            "lowerdir=/a,upperdir=/b,workdir=/c,metacopy=off",
            "lowerdir=/a,xmetacopy=on",
        ] {
            let e = require_metacopy(bad).unwrap_err();
            assert_eq!(e.code, ErrorCode::HomeFailed);
        }
        let o = overlay_options(Path::new("/l"), Path::new("/u"), Path::new("/w"));
        assert_eq!(o, "lowerdir=/l,upperdir=/u,workdir=/w,metacopy=on");
    }

    #[test]
    fn only_an_overlay_flush_is_sparse_and_keeps_the_overlay_xattrs() {
        let overlay = tar_create(Path::new("/u"), true, &[]);
        for flag in ["--sparse", "--xattrs", "--xattrs-include=trusted.overlay.*"] {
            assert!(overlay.iter().any(|a| a == flag), "{flag}");
        }
        let tar = tar_create(Path::new("/h"), false, &[]);
        assert!(
            !tar.iter()
                .any(|a| a == "--sparse" || a.starts_with("--xattrs"))
        );
        assert!(
            !tar_extract(Path::new("/h"), false)
                .iter()
                .any(|a| a.starts_with("--xattrs"))
        );
    }

    /// Run `tar_create` or `tar_extract` for real, uncompressed, through files.
    fn run_tar(argv: &[String], stdin: Option<&[u8]>) -> Vec<u8> {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = scratch(&format!("tar{}", N.fetch_add(1, Ordering::Relaxed)));
        let (inp, outp) = (dir.join("in"), dir.join("out"));
        fs::write(&inp, stdin.unwrap_or_default()).unwrap();
        // SysRunner waits the way the daemon does, which other tests' reaper threads allow.
        let out = SysRunner
            .pipeline(&[argv.to_vec()], Some(&inp), Some(&outp))
            .unwrap();
        assert!(out.ok, "{argv:?}: {}", out.stderr);
        fs::read(&outp).unwrap()
    }

    #[test]
    fn a_hole_stays_a_hole_through_flush_and_restore() {
        use std::os::unix::fs::MetadataExt as _;
        let base = scratch("sparse");
        let (src, dst) = (base.join("upper"), base.join("back"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        let len: u64 = 64 << 20;
        // What a metacopy file looks like in the upper: full size, no data.
        File::create(src.join("big")).unwrap().set_len(len).unwrap();
        if fs::metadata(src.join("big")).unwrap().blocks() * 512 > len / 2 {
            return; // this file system has no holes, nothing to check
        }
        write(&src.join("small"), "s");
        let archive = run_tar(&tar_create(&src, true, &[]), None);
        assert!(archive.len() < 1 << 20, "archived {} bytes", archive.len());
        run_tar(&tar_extract(&dst, true), Some(&archive));
        let back = fs::metadata(dst.join("big")).unwrap();
        assert_eq!(back.len(), len);
        assert!(back.blocks() * 512 < len / 2, "{} blocks", back.blocks());
        assert_eq!(fs::read_to_string(dst.join("small")).unwrap(), "s");
        // The same tree archived the old way (no --sparse, what v0.2.1 wrote) still unpacks.
        let old: Vec<String> = tar_create(&src, true, &[])
            .into_iter()
            .filter(|a| a != "--sparse")
            .collect();
        let old_archive = run_tar(&old, None);
        assert!(old_archive.len() > len as usize);
        let dst2 = base.join("back2");
        fs::create_dir_all(&dst2).unwrap();
        run_tar(&tar_extract(&dst2, true), Some(&old_archive));
        assert_eq!(fs::metadata(dst2.join("big")).unwrap().len(), len);
        assert_eq!(fs::read_to_string(dst2.join("small")).unwrap(), "s");
    }

    #[test]
    fn the_overlay_is_mounted_after_the_lower_is_committed() {
        let base = scratch("order");
        let fake = Fake::new();
        write(&base.join("home/f"), "x");
        // At mount time the fake checks that a lower meta file exists in this directory.
        *fake.lower_to_check.lock().unwrap() =
            Some(home_root(&base.join("mnt"), "crew-1").join("lower"));
        home(&fake).up(&big(&base)).unwrap();
        let root = home_root(&base.join("mnt"), "crew-1");
        let metas = fs::read_dir(root.join("lower"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some())
            .count();
        assert_eq!(metas, 1);
        assert!(fake.violations.lock().unwrap().is_empty());
    }

    #[test]
    fn the_cap_is_dropped_by_the_wrapper_when_setpriv_is_missing() {
        let base = scratch("nosetpriv");
        let fake = Fake::with(|f| f.hide = vec!["setpriv"]);
        home(&fake).up(&big(&base)).unwrap();
        let mount = &fake.overlay_mounts()[0];
        assert_eq!(mount[1], CAP_EXEC_ARG);
        assert_eq!(mount[2], "--drop");
        assert!(fake.violations.lock().unwrap().is_empty());
    }

    #[test]
    fn a_refused_overlay_mount_fails_the_setup() {
        let base = scratch("refused");
        let fake = Fake::with(|f| f.overlay_fails = true);
        let h = home(&fake);
        let err = h.up(&big(&base)).unwrap_err();
        assert_eq!(err.code, ErrorCode::HomeFailed);
        assert!(err.message.contains("CAP_DAC_READ_SEARCH"));
        assert!(h.info().is_none());
    }

    #[test]
    fn auto_makes_a_big_new_home_an_overlay_and_a_small_one_tar() {
        let base = scratch("auto");
        write(&base.join("home/f"), &"x".repeat(1000));
        let fake = Fake::new();
        let mut s = spec(&base);
        s.auto_threshold_bytes = Some(1001);
        assert_eq!(home(&fake).up(&s).unwrap().mode, HomeMode::Tar);
        let base = scratch("auto2");
        write(&base.join("home/f"), &"x".repeat(1000));
        let mut s = spec(&base);
        s.auto_threshold_bytes = Some(1000);
        assert_eq!(home(&fake).up(&s).unwrap().mode, HomeMode::Overlay);
    }

    #[test]
    fn a_tar_home_that_grew_becomes_an_overlay() {
        let base = scratch("promote");
        let fake = Fake::new();
        let mut s = spec(&base);
        s.mode = HomeMode::Tar;
        let h = home(&fake);
        h.up(&s).unwrap();
        write(&base.join("home/f"), &"x".repeat(2000));
        h.flush(true).unwrap();
        fs::remove_dir_all(base.join("home")).unwrap();
        let mut s = spec(&base);
        s.auto_threshold_bytes = Some(1000);
        let info = home(&fake).up(&s).unwrap();
        assert_eq!(info.mode, HomeMode::Overlay);
        assert!(info.note.unwrap().contains("became an overlay"));
        let root = home_root(&base.join("mnt"), "crew-1");
        let lower = fs::read_dir(root.join("lower"))
            .unwrap()
            .flatten()
            .find(|e| e.path().is_dir())
            .unwrap()
            .path();
        assert_eq!(fs::read(lower.join("f")).unwrap().len(), 2000);
        assert!(fake.violations.lock().unwrap().is_empty());
    }

    #[test]
    fn something_already_mounted_at_path_is_not_covered() {
        let mounts = "overlay /srv/home overlay rw 0 0\nx /a\\040b nfs4 rw 0 0\n";
        assert!(is_mounted(mounts, Path::new("/srv/home")));
        assert!(is_mounted(mounts, Path::new("/a b")));
        assert!(!is_mounted(mounts, Path::new("/srv")));
    }

    #[test]
    fn copying_the_lower_stops_at_the_first_error() {
        let base = scratch("seederr");
        write(&base.join("src/ok"), "1");
        std::os::unix::fs::symlink("/nonexistent", base.join("src/dangling")).unwrap();
        let stats = populate_lower(&base.join("src"), &base.join("dst")).unwrap();
        assert_eq!(stats.files, 2);
        assert!(populate_lower(&base.join("missing"), &base.join("dst2")).is_err());
    }

    #[test]
    fn read_only_directories_are_copied_with_their_contents() {
        let base = scratch("rodir");
        write(&base.join("src/d/f"), "1");
        fs::set_permissions(base.join("src/d"), fs::Permissions::from_mode(0o555)).unwrap();
        populate_lower(&base.join("src"), &base.join("dst")).unwrap();
        assert_eq!(
            fs::metadata(base.join("dst/d")).unwrap().mode() & 0o777,
            0o555
        );
        assert!(base.join("dst/d/f").is_file());
        fs::set_permissions(base.join("src/d"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(base.join("dst/d"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn sizing_stops_early_and_counts_what_it_saw() {
        let base = scratch("size");
        write(&base.join("a"), "12345");
        write(&base.join("d/b"), "123");
        let all = scan_tree(&base, u64::MAX).unwrap();
        assert_eq!((all.entries, all.bytes), (3, 8));
        assert!(all.newest.is_some());
        assert!(scan_tree(&base, 5).unwrap().bytes >= 5);
        assert!(scan_tree(&base.join("missing"), 1).is_err());
    }

    #[test]
    fn the_runner_reports_failures_timeouts_and_pipelines() {
        let r = SysRunner;
        let sh = |s: &str| words(&["sh", "-c", s]);
        assert!(r.run(&sh("exit 0"), Duration::from_secs(5)).unwrap().ok);
        let out = r
            .run(&sh("echo boom >&2; exit 3"), Duration::from_secs(5))
            .unwrap();
        assert!(!out.ok && out.stderr.contains("boom"));
        let out = r.run(&sh("sleep 5"), Duration::from_millis(100)).unwrap();
        assert!(!out.ok && out.stderr.contains("timed out"));
        assert!(r.run(&[], Duration::from_secs(1)).is_err());
        assert!(
            r.run(&["/nonexistent/x".into()], Duration::from_secs(1))
                .is_err()
        );
        let base = scratch("pipe");
        write(&base.join("in"), "hello");
        let out = base.join("out");
        let ok = r
            .pipeline(
                &[words(&["cat"]), words(&["tr", "a-z", "A-Z"])],
                Some(&base.join("in")),
                Some(&out),
            )
            .unwrap();
        assert!(ok.ok);
        assert_eq!(fs::read_to_string(&out).unwrap(), "HELLO");
        let bad = r
            .pipeline(&[sh("echo no >&2; exit 1"), words(&["cat"])], None, None)
            .unwrap();
        assert!(!bad.ok && bad.stderr.contains("no"));
        assert!(r.which("sh").is_some() && r.which("no-such-program-xyz").is_none());
        assert_eq!(tail("é".repeat(700)).chars().count(), 300);
    }

    #[test]
    fn a_second_flush_at_the_same_time_is_refused() {
        let base = scratch("busy");
        let fake = Fake::new();
        let h = home(&fake);
        h.up(&spec(&base)).unwrap();
        let held = h.flushing.lock().unwrap();
        assert_eq!(h.flush(true).unwrap_err().code, ErrorCode::HomeConflict);
        drop(held);
        assert!(h.flush(true).unwrap().is_some());
    }

    #[test]
    fn the_timer_interval_is_there_only_for_a_home_that_wants_one() {
        let base = scratch("interval");
        let fake = Fake::new();
        let h = home(&fake);
        assert_eq!(h.interval(), None);
        let mut s = spec(&base);
        s.flush_interval_seconds = Some(7);
        h.up(&s).unwrap();
        assert_eq!(h.interval(), Some(Duration::from_secs(7)));
        let other = Home::with_runner(fake.clone());
        other.up(&spec(&scratch("interval2"))).unwrap();
        assert_eq!(other.interval(), None);
    }

    #[test]
    fn a_path_that_is_already_a_mount_point_is_not_covered() {
        let base = scratch("covered");
        let fake = Fake::new();
        let mut h = home(&fake);
        let s = spec(&base);
        fs::write(
            base.join("mounts"),
            format!("overlay {} overlay rw 0 0\n", s.path),
        )
        .unwrap();
        h.mounts_file = base.join("mounts");
        assert_eq!(h.up(&s).unwrap_err().code, ErrorCode::HomeConflict);
        assert!(fake.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_file_system_that_is_already_mounted_is_not_mounted_again() {
        let base = scratch("mounted");
        let fake = Fake::new();
        let mut h = home(&fake);
        let s = spec(&base);
        fs::write(
            base.join("mounts"),
            format!(
                "127.0.0.1:/ {} nfs4 rw 0 0\n",
                s.mount_path.as_ref().unwrap()
            ),
        )
        .unwrap();
        h.mounts_file = base.join("mounts");
        h.up(&s).unwrap();
        assert_eq!(fake.count("s3files"), 0);
    }

    #[test]
    fn an_unknown_archive_type_or_a_missing_decompressor_fails_the_restore() {
        let base = scratch("codec");
        let fake = Fake::with(|f| f.hide = vec!["zstd"]);
        let h = home(&fake);
        assert!(
            h.unpack(&base.join("x.tar.xz"), &base.join("d"), false)
                .is_err()
        );
        let err = h
            .unpack(&base.join("x.tar.zst"), &base.join("d"), false)
            .unwrap_err();
        assert!(err.message.contains("zstd is not installed"));
    }
}
