//! File routes (protocol draft, section 7).
//!
//! Single-file routes take any absolute guest path: the caller can already run commands as
//! root, so they do not pretend to confine paths. Uploads are atomic: the body goes to a
//! temporary file in the target directory, which is synced and renamed over the target, so a
//! failed upload never leaves a partial target. Tar uploads are confined to their target
//! directory (see `tarx`).

use std::io::{self, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use axum::Json;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::StreamExt;
use lambox_proto::{
    ErrorCode, FsManifest, FsRemoveRequest, FsRemoveResult, FsStat, FsTarResult, FsType,
    FsWriteResult,
};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::{ReaderStream, StreamReader, SyncIoBridge};

use crate::exec::{Failure, rfc3339};
use crate::state::Shared;
use crate::syncfs;
use crate::tarx::{self, Limits, Owner};
use crate::users;

fn failure(status: StatusCode, code: ErrorCode, message: impl Into<String>) -> Failure {
    Failure(status, code, message.into(), false)
}

fn invalid(message: impl Into<String>) -> Failure {
    failure(StatusCode::BAD_REQUEST, ErrorCode::FsInvalid, message)
}

fn from_io(e: &io::Error, what: &Path) -> Failure {
    let message = format!("{}: {e}", what.display());
    match e.kind() {
        io::ErrorKind::NotFound => failure(StatusCode::NOT_FOUND, ErrorCode::FsNotFound, message),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            failure(StatusCode::FORBIDDEN, ErrorCode::FsDenied, message)
        }
        io::ErrorKind::IsADirectory
        | io::ErrorKind::NotADirectory
        | io::ErrorKind::AlreadyExists => invalid(message),
        _ => failure(StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::FsIo, message),
    }
}

fn from_tar(e: tarx::Error) -> Failure {
    let message = format!(
        "{} (after {} members, {} bytes)",
        e.message, e.written.members, e.written.bytes
    );
    match e.kind {
        tarx::Kind::Invalid => invalid(message),
        tarx::Kind::Limit => failure(StatusCode::PAYLOAD_TOO_LARGE, ErrorCode::FsLimit, message),
        tarx::Kind::Denied => failure(StatusCode::FORBIDDEN, ErrorCode::FsDenied, message),
        tarx::Kind::NotFound => failure(StatusCode::NOT_FOUND, ErrorCode::FsNotFound, message),
        tarx::Kind::Io => failure(StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::FsIo, message),
    }
}

fn absolute(path: &str) -> Result<PathBuf, Failure> {
    if !path.starts_with('/') || path.contains('\0') {
        return Err(invalid(format!("{path:?} is not an absolute path")));
    }
    Ok(PathBuf::from(path))
}

/// Who created files should belong to: `?user=`, else the daemon's default user, else the
/// daemon itself (`None`, no chown).
fn owner(shared: &Shared, user: Option<&str>) -> Result<Owner, Failure> {
    let Some(who) = user
        .map(str::to_string)
        .or_else(|| shared.config.default_user.clone())
    else {
        return Ok(None);
    };
    let account = users::lookup_user(&who).map_err(invalid)?;
    let own = rustix::process::getuid().as_raw();
    if account.uid == own {
        return Ok(None);
    }
    if own != 0 {
        return Err(failure(
            StatusCode::FORBIDDEN,
            ErrorCode::FsDenied,
            format!("the daemon runs as uid {own}, not root, so it cannot give files to {who:?}"),
        ));
    }
    Ok(Some((account.uid, account.gid)))
}

fn body_reader(body: Body) -> impl tokio::io::AsyncRead + Send + Unpin + 'static {
    StreamReader::new(
        body.into_data_stream()
            .map(|chunk| chunk.map_err(io::Error::other)),
    )
}

fn limits(shared: &Shared) -> Limits {
    Limits {
        members: shared.config.fs_max_members,
        bytes: shared.config.fs_max_bytes,
    }
}

fn join_error(e: tokio::task::JoinError) -> Failure {
    failure(
        StatusCode::INTERNAL_SERVER_ERROR,
        ErrorCode::FsIo,
        format!("the transfer task failed: {e}"),
    )
}

// -------------------------------------------------------------------------------- stat

#[derive(Deserialize)]
pub struct PathQuery {
    path: String,
}

pub fn stat_path(path: &Path) -> io::Result<FsStat> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(FsStat {
                exists: false,
                kind: None,
                size: None,
                mode: None,
                mtime: None,
                uid: None,
                gid: None,
                target: None,
            });
        }
        Err(e) => return Err(e),
    };
    let ft = meta.file_type();
    let kind = if ft.is_symlink() {
        FsType::Symlink
    } else if ft.is_dir() {
        FsType::Dir
    } else if ft.is_file() {
        FsType::File
    } else {
        FsType::Other
    };
    let mtime = meta.modified().ok().map(rfc3339).or_else(|| {
        u64::try_from(meta.mtime())
            .ok()
            .map(|s| rfc3339(UNIX_EPOCH + Duration::from_secs(s)))
    });
    Ok(FsStat {
        exists: true,
        kind: Some(kind),
        size: Some(meta.len()),
        mode: Some(format!("{:04o}", meta.permissions().mode() & 0o7777)),
        mtime,
        uid: Some(meta.uid()),
        gid: Some(meta.gid()),
        target: if ft.is_symlink() {
            std::fs::read_link(path)
                .ok()
                .map(|t| t.to_string_lossy().into_owned())
        } else {
            None
        },
    })
}

pub async fn stat(Query(q): Query<PathQuery>) -> Response {
    let path = match absolute(&q.path) {
        Ok(p) => p,
        Err(f) => return f.into_response(),
    };
    match tokio::task::spawn_blocking(move || stat_path(&path).map_err(|e| from_io(&e, &path)))
        .await
    {
        Ok(Ok(s)) => Json(s).into_response(),
        Ok(Err(f)) => f.into_response(),
        Err(e) => join_error(e).into_response(),
    }
}

// ---------------------------------------------------------------------------- download

/// The inclusive byte range a `Range: bytes=...` header asks for in a file of `len` bytes,
/// or `None` when it cannot be satisfied. One range only.
pub fn parse_range(value: &str, len: u64) -> Option<(u64, u64)> {
    let spec = value.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    let (start, end) = match (start.trim(), end.trim()) {
        ("", suffix) => {
            let n: u64 = suffix.parse().ok()?;
            if n == 0 || len == 0 {
                return None;
            }
            (len.saturating_sub(n), len - 1)
        }
        (s, "") => (s.parse().ok()?, len.saturating_sub(1)),
        (s, e) => (
            s.parse().ok()?,
            e.parse::<u64>().ok()?.min(len.saturating_sub(1)),
        ),
    };
    (start < len && start <= end).then_some((start, end))
}

pub async fn download(Query(q): Query<PathQuery>, headers: HeaderMap) -> Response {
    let path = match absolute(&q.path) {
        Ok(p) => p,
        Err(f) => return f.into_response(),
    };
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => return from_io(&e, &path).into_response(),
    };
    let len = match file.metadata().await {
        Ok(m) if m.is_file() => m.len(),
        Ok(_) => {
            return invalid(format!("{} is not a regular file", path.display())).into_response();
        }
        Err(e) => return from_io(&e, &path).into_response(),
    };
    let range = match headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        None => None,
        Some(value) => match parse_range(value, len) {
            Some(r) => Some(r),
            None => {
                let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                if let Ok(v) = HeaderValue::from_str(&format!("bytes */{len}")) {
                    response.headers_mut().insert(header::CONTENT_RANGE, v);
                }
                return response;
            }
        },
    };
    let (status, start, count) = match range {
        Some((start, end)) => (StatusCode::PARTIAL_CONTENT, start, end - start + 1),
        None => (StatusCode::OK, 0, len),
    };
    if start > 0
        && let Err(e) = file.seek(SeekFrom::Start(start)).await
    {
        return from_io(&e, &path).into_response();
    }
    let body = Body::from_stream(ReaderStream::with_capacity(file.take(count), 64 * 1024));
    let mut response = (status, body).into_response();
    let h = response.headers_mut();
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(count));
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if status == StatusCode::PARTIAL_CONTENT
        && let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{}/{len}", start + count - 1))
    {
        h.insert(header::CONTENT_RANGE, v);
    }
    response
}

// ------------------------------------------------------------------------------ upload

#[derive(Deserialize)]
pub struct PutQuery {
    path: String,
    mode: Option<String>,
    #[serde(default)]
    mkdirs: Option<String>,
    user: Option<String>,
}

fn flag(value: &Option<String>) -> bool {
    matches!(value.as_deref(), Some("1" | "true" | "yes"))
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Make every missing directory of `dir`, owned by `owner`.
fn mkdirs(dir: &Path, owner: Owner) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut cursor = Some(dir);
    while let Some(d) = cursor {
        if d.exists() {
            break;
        }
        missing.push(d.to_path_buf());
        cursor = d.parent();
    }
    for d in missing.into_iter().rev() {
        match std::fs::create_dir(&d) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
        if let Some((uid, gid)) = owner {
            std::os::unix::fs::chown(&d, Some(uid), Some(gid))?;
        }
    }
    Ok(())
}

fn write_atomically(
    target: &Path,
    mut body: impl io::Read,
    mode: u32,
    make_dirs: bool,
    owner: Owner,
    max_bytes: u64,
) -> Result<u64, Failure> {
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| invalid("the path has no parent directory"))?;
    let name = target
        .file_name()
        .ok_or_else(|| invalid("the path has no file name"))?;
    if let Ok(meta) = std::fs::symlink_metadata(target)
        && meta.is_dir()
    {
        return Err(invalid(format!("{} is a directory", target.display())));
    }
    if make_dirs {
        mkdirs(dir, owner).map_err(|e| from_io(&e, dir))?;
    }
    // A name nobody else uses: pid, a counter and the clock, with O_EXCL as the backstop.
    let (temp, mut file) = loop {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let temp = dir.join(format!(
            ".{}.lambox-{}-{n}-{nanos}.tmp",
            name.to_string_lossy(),
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
        {
            Ok(f) => break (temp, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(from_io(&e, dir)),
        }
    };
    let result = (|| -> Result<u64, Failure> {
        let mut limited = <&mut _ as io::Read>::take(&mut body, max_bytes + 1);
        let written = io::copy(&mut limited, &mut file).map_err(|e| {
            failure(
                StatusCode::BAD_REQUEST,
                ErrorCode::FsIo,
                format!("the upload ended early: {e}"),
            )
        })?;
        if written > max_bytes {
            return Err(failure(
                StatusCode::PAYLOAD_TOO_LARGE,
                ErrorCode::FsLimit,
                format!("more than {max_bytes} bytes"),
            ));
        }
        file.set_permissions(std::fs::Permissions::from_mode(mode))
            .map_err(|e| from_io(&e, &temp))?;
        if let Some((uid, gid)) = owner {
            std::os::unix::fs::fchown(&file, Some(uid), Some(gid))
                .map_err(|e| from_io(&e, &temp))?;
        }
        file.sync_all().map_err(|e| from_io(&e, &temp))?;
        std::fs::rename(&temp, target).map_err(|e| from_io(&e, target))?;
        // Make the rename itself durable.
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(written)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn parse_mode(text: Option<&str>, default: u32) -> Result<u32, Failure> {
    match text {
        None => Ok(default),
        Some(t) => u32::from_str_radix(t, 8)
            .ok()
            .filter(|m| *m <= 0o7777)
            .ok_or_else(|| invalid(format!("mode {t:?} is not an octal permission like 0644"))),
    }
}

pub async fn upload(
    State(shared): State<Arc<Shared>>,
    Query(q): Query<PutQuery>,
    body: Body,
) -> Response {
    let prepared = (|| {
        let path = absolute(&q.path)?;
        let mode = parse_mode(q.mode.as_deref(), 0o644)?;
        let owner = owner(&shared, q.user.as_deref())?;
        Ok::<_, Failure>((path, mode, owner))
    })();
    let (path, mode, owner) = match prepared {
        Ok(p) => p,
        Err(f) => return f.into_response(),
    };
    let make_dirs = flag(&q.mkdirs);
    let max = shared.config.fs_max_bytes;
    let reader = SyncIoBridge::new(body_reader(body));
    let target = path.clone();
    match tokio::task::spawn_blocking(move || {
        write_atomically(&target, reader, mode, make_dirs, owner, max)
    })
    .await
    {
        Ok(Ok(size)) => (
            StatusCode::CREATED,
            Json(FsWriteResult {
                path: path.to_string_lossy().into_owned(),
                size,
            }),
        )
            .into_response(),
        Ok(Err(f)) => f.into_response(),
        Err(e) => join_error(e).into_response(),
    }
}

// --------------------------------------------------------------------------------- tar

#[derive(Deserialize)]
pub struct TarQuery {
    path: String,
    #[serde(default)]
    mkdirs: Option<String>,
    user: Option<String>,
}

pub async fn tar_upload(
    State(shared): State<Arc<Shared>>,
    Query(q): Query<TarQuery>,
    body: Body,
) -> Response {
    let prepared = (|| {
        let path = absolute(&q.path)?;
        let owner = owner(&shared, q.user.as_deref())?;
        Ok::<_, Failure>((path, owner))
    })();
    let (path, owner) = match prepared {
        Ok(p) => p,
        Err(f) => return f.into_response(),
    };
    let make_dirs = flag(&q.mkdirs);
    let limits = limits(&shared);
    let reader = SyncIoBridge::new(body_reader(body));
    let outcome = tokio::task::spawn_blocking(move || {
        if make_dirs {
            mkdirs(&path, owner).map_err(|e| from_io(&e, &path))?;
        }
        tarx::extract(&path, reader, owner, limits).map_err(from_tar)
    })
    .await;
    match outcome {
        Ok(Ok(stats)) => Json(FsTarResult {
            members: stats.members,
            bytes: stats.bytes,
        })
        .into_response(),
        Ok(Err(f)) => f.into_response(),
        Err(e) => join_error(e).into_response(),
    }
}

/// Bytes written by the blocking tar builder, handed to the response body in chunks.
struct ChannelWriter {
    tx: tokio::sync::mpsc::Sender<Result<Bytes, io::Error>>,
    buf: Vec<u8>,
}

const CHUNK: usize = 64 * 1024;

impl ChannelWriter {
    fn send(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = Bytes::from(std::mem::replace(&mut self.buf, Vec::with_capacity(CHUNK)));
        self.tx
            .blocking_send(Ok(chunk))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the client went away"))
    }
}

impl io::Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= CHUNK {
            self.send()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send()
    }
}

pub async fn tar_download(
    State(shared): State<Arc<Shared>>,
    Query(q): Query<PathQuery>,
) -> Response {
    let path = match absolute(&q.path) {
        Ok(p) => p,
        Err(f) => return f.into_response(),
    };
    // Report a missing path as an error now, before the 200 and the first byte go out.
    if let Err(e) = tokio::fs::symlink_metadata(&path).await {
        return from_io(&e, &path).into_response();
    }
    let limits = limits(&shared);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(8);
    let error_tx = tx.clone();
    tokio::task::spawn_blocking(move || {
        let writer = ChannelWriter {
            tx,
            buf: Vec::with_capacity(CHUNK),
        };
        if let Err(e) = tarx::archive(&path, writer, limits) {
            // Headers are already sent: fail the body, so the client sees a broken transfer
            // rather than a short archive that looks complete.
            let _ = error_tx.blocking_send(Err(io::Error::other(e.message)));
        }
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let mut response = Body::from_stream(stream).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-tar"),
    );
    response
}

// ------------------------------------------------------------------------ manifest, remove

#[derive(Deserialize)]
pub struct ManifestQuery {
    path: String,
    #[serde(default)]
    hash: Option<String>,
}

/// `GET /v1/fs/manifest?path=&hash=1`: what is under a directory, for `lbx sync`.
pub async fn manifest(
    State(shared): State<Arc<Shared>>,
    Query(q): Query<ManifestQuery>,
) -> Response {
    let path = match absolute(&q.path) {
        Ok(p) => p,
        Err(f) => return f.into_response(),
    };
    let hashes = flag(&q.hash);
    let max = shared.config.fs_max_members;
    match tokio::task::spawn_blocking(move || syncfs::manifest(&path, hashes, max)).await {
        Ok(Ok(found)) => Json(FsManifest {
            exists: found.is_some(),
            entries: found.unwrap_or_default(),
        })
        .into_response(),
        Ok(Err(e)) => from_tar(e).into_response(),
        Err(e) => join_error(e).into_response(),
    }
}

/// `POST /v1/fs/remove`: remove names beneath a directory, confined to it.
pub async fn remove(State(shared): State<Arc<Shared>>, body: Bytes) -> Response {
    let Ok(request) = serde_json::from_slice::<FsRemoveRequest>(&body) else {
        return invalid("expected {\"path\":\"/dir\",\"names\":[...]}").into_response();
    };
    let path = match absolute(&request.path) {
        Ok(p) => p,
        Err(f) => return f.into_response(),
    };
    if request.names.len() as u64 > shared.config.fs_max_members {
        return failure(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::FsLimit,
            format!("more than {} names", shared.config.fs_max_members),
        )
        .into_response();
    }
    match tokio::task::spawn_blocking(move || syncfs::remove(&path, &request.names)).await {
        Ok(Ok(removed)) => Json(FsRemoveResult { removed }).into_response(),
        Ok(Err(e)) => from_tar(e).into_response(),
        Err(e) => join_error(e).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_byte_ranges_are_parsed_and_clamped() {
        assert_eq!(parse_range("bytes=2-4", 10), Some((2, 4)));
        assert_eq!(parse_range("bytes=5-", 10), Some((5, 9)));
        assert_eq!(parse_range("bytes=-3", 10), Some((7, 9)));
        assert_eq!(parse_range("bytes=-30", 10), Some((0, 9)));
        assert_eq!(parse_range("bytes=8-100", 10), Some((8, 9)));
        assert_eq!(parse_range("bytes=10-", 10), None);
        assert_eq!(parse_range("bytes=4-2", 10), None);
        assert_eq!(parse_range("bytes=0-1,4-5", 10), None);
        assert_eq!(parse_range("items=0-1", 10), None);
        assert_eq!(parse_range("bytes=-0", 10), None);
    }

    #[test]
    fn modes_are_octal_permissions() {
        assert_eq!(parse_mode(Some("0640"), 0).ok(), Some(0o640));
        assert_eq!(parse_mode(None, 0o644).ok(), Some(0o644));
        assert!(parse_mode(Some("rwx"), 0).is_err());
        assert!(parse_mode(Some("17777"), 0).is_err());
    }

    // ------------------------------------------------------------------ errors and helpers

    use std::sync::atomic::AtomicUsize;

    struct Tmp(PathBuf);

    impl Tmp {
        fn new() -> Tmp {
            static N: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "lambox-fs-{}-{}",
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

    #[test]
    fn io_errors_map_to_protocol_errors() {
        let code = |kind: io::ErrorKind| {
            let f = from_io(&io::Error::from(kind), Path::new("/p"));
            (f.0, f.1)
        };
        assert_eq!(
            code(io::ErrorKind::NotFound),
            (StatusCode::NOT_FOUND, ErrorCode::FsNotFound)
        );
        assert_eq!(
            code(io::ErrorKind::PermissionDenied),
            (StatusCode::FORBIDDEN, ErrorCode::FsDenied)
        );
        assert_eq!(
            code(io::ErrorKind::ReadOnlyFilesystem),
            (StatusCode::FORBIDDEN, ErrorCode::FsDenied)
        );
        for kind in [
            io::ErrorKind::IsADirectory,
            io::ErrorKind::NotADirectory,
            io::ErrorKind::AlreadyExists,
        ] {
            assert_eq!(code(kind), (StatusCode::BAD_REQUEST, ErrorCode::FsInvalid));
        }
        assert_eq!(
            code(io::ErrorKind::BrokenPipe),
            (StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::FsIo)
        );
        assert!(
            from_io(&io::Error::from(io::ErrorKind::NotFound), Path::new("/p"))
                .2
                .starts_with("/p: ")
        );
    }

    #[test]
    fn tar_errors_map_to_protocol_errors() {
        let code = |kind: tarx::Kind| {
            let f = from_tar(tarx::Error {
                kind,
                message: "m".into(),
                written: tarx::Stats {
                    members: 2,
                    bytes: 9,
                },
            });
            (f.0, f.1, f.2)
        };
        assert_eq!(
            code(tarx::Kind::Invalid),
            (
                StatusCode::BAD_REQUEST,
                ErrorCode::FsInvalid,
                "m (after 2 members, 9 bytes)".to_string()
            )
        );
        assert_eq!(code(tarx::Kind::Limit).0, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(code(tarx::Kind::Denied).1, ErrorCode::FsDenied);
        assert_eq!(code(tarx::Kind::NotFound).1, ErrorCode::FsNotFound);
        assert_eq!(code(tarx::Kind::Io).1, ErrorCode::FsIo);
    }

    #[test]
    fn paths_must_be_absolute() {
        assert!(absolute("/tmp/x").is_ok());
        assert!(absolute("tmp/x").is_err());
        assert!(absolute("/tmp/x\0y").is_err());
        assert!(absolute("").is_err());
    }

    #[test]
    fn the_owner_of_new_files_comes_from_the_request_or_the_default_user() {
        let shared = Shared::new(crate::config::Config::default());
        assert_eq!(owner(&shared, None).ok(), Some(None));
        assert_eq!(
            owner(&shared, Some("no-such-user-x")).unwrap_err().1,
            ErrorCode::FsInvalid
        );
        // The daemon's own user needs no chown.
        let me = rustix::process::getuid().as_raw().to_string();
        assert_eq!(owner(&shared, Some(&me)).ok(), Some(None));
        let configured = Shared::new(crate::config::Config {
            default_user: Some(me.clone()),
            ..Default::default()
        });
        assert_eq!(owner(&configured, None).ok(), Some(None));
        // Another user is another uid: only root may hand files over.
        let other = if me == "0" { "nobody" } else { "root" };
        match owner(&shared, Some(other)) {
            Ok(Some((_, _))) => assert!(is_root()),
            Ok(None) => panic!("{other} is the daemon's own user"),
            Err(f) => {
                assert!(!is_root());
                assert_eq!((f.0, f.1), (StatusCode::FORBIDDEN, ErrorCode::FsDenied));
            }
        }
    }

    #[test]
    fn stat_names_every_kind_of_file() {
        let tmp = Tmp::new();
        std::fs::write(tmp.path("f"), "abc").unwrap();
        std::fs::create_dir(tmp.path("d")).unwrap();
        std::os::unix::fs::symlink("f", tmp.path("l")).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            tmp.path("p"),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        let kind = |n: &str| stat_path(&tmp.path(n)).unwrap();
        assert_eq!(kind("f").kind, Some(FsType::File));
        assert_eq!(kind("f").size, Some(3));
        assert_eq!(kind("d").kind, Some(FsType::Dir));
        assert_eq!(kind("l").kind, Some(FsType::Symlink));
        assert_eq!(kind("l").target.as_deref(), Some("f"));
        assert_eq!(kind("p").kind, Some(FsType::Other));
        let missing = kind("nope");
        assert!(!missing.exists);
        assert!(missing.kind.is_none() && missing.mtime.is_none());
        // A path through a file is not "missing": the error is reported.
        assert!(stat_path(&tmp.path("f/x")).is_err());
    }

    #[test]
    fn an_atomic_write_checks_its_target_and_cleans_up() {
        let tmp = Tmp::new();
        let write = |target: &Path, data: &[u8], make_dirs: bool, max: u64| {
            write_atomically(target, data, 0o640, make_dirs, None, max)
        };
        assert_eq!(write(&tmp.path("a"), b"hello", false, 100).ok(), Some(5));
        assert_eq!(
            std::fs::metadata(tmp.path("a"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        assert_eq!(
            write(Path::new("/"), b"", false, 1).unwrap_err().1,
            ErrorCode::FsInvalid
        );
        assert_eq!(
            write(Path::new("rel"), b"", false, 1).unwrap_err().1,
            ErrorCode::FsInvalid
        );
        std::fs::create_dir(tmp.path("dir")).unwrap();
        assert!(
            write(&tmp.path("dir"), b"", false, 1)
                .unwrap_err()
                .2
                .contains("is a directory")
        );
        assert_eq!(
            write(&tmp.path("x/y/z"), b"1", false, 9).unwrap_err().1,
            ErrorCode::FsNotFound
        );
        assert_eq!(write(&tmp.path("x/y/z"), b"1", true, 9).ok(), Some(1));
        // An existing directory path with make_dirs is fine.
        assert_eq!(write(&tmp.path("x/y/w"), b"12", true, 9).ok(), Some(2));

        let big = write(&tmp.path("big"), b"0123456789", false, 4).unwrap_err();
        assert_eq!(
            (big.0, big.1),
            (StatusCode::PAYLOAD_TOO_LARGE, ErrorCode::FsLimit)
        );
        // A refused write leaves no temporary file and no target.
        assert!(!tmp.path("big").exists());
        let leftovers: Vec<_> = std::fs::read_dir(&tmp.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        struct Broken;
        impl io::Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("connection reset"))
            }
        }
        let cut = write_atomically(&tmp.path("cut"), Broken, 0o644, false, None, 10).unwrap_err();
        assert_eq!((cut.0, cut.1), (StatusCode::BAD_REQUEST, ErrorCode::FsIo));
        assert!(cut.2.contains("ended early"), "{}", cut.2);

        if !is_root() {
            std::fs::set_permissions(tmp.path("dir"), std::fs::Permissions::from_mode(0o500))
                .unwrap();
            let denied = write(&tmp.path("dir/f"), b"x", false, 9).unwrap_err();
            assert_eq!(denied.1, ErrorCode::FsDenied);
            let denied = write(&tmp.path("dir/sub/f"), b"x", true, 9).unwrap_err();
            assert_eq!(denied.1, ErrorCode::FsDenied);
        }
    }

    #[test]
    fn missing_directories_are_made_with_the_owner() {
        let tmp = Tmp::new();
        let me = (
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        );
        mkdirs(&tmp.path("a/b/c"), Some(me)).unwrap();
        assert!(tmp.path("a/b/c").is_dir());
        mkdirs(&tmp.path("a/b/c"), Some(me)).unwrap();
    }

    #[test]
    fn a_closed_client_ends_the_tar_writer() {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let mut w = ChannelWriter {
            tx,
            buf: Vec::new(),
        };
        io::Write::flush(&mut w).unwrap();
        io::Write::write_all(&mut w, b"abc").unwrap();
        io::Write::flush(&mut w).unwrap();
        drop(rx);
        io::Write::write_all(&mut w, b"def").unwrap();
        let e = io::Write::flush(&mut w).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe);
        // A full chunk is sent on its own, and fails the same way.
        let e = io::Write::write_all(&mut w, &vec![0u8; CHUNK]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe);
    }

    async fn status_of(response: Response) -> StatusCode {
        response.status()
    }

    #[tokio::test]
    async fn routes_refuse_relative_paths_and_odd_targets() {
        let tmp = Tmp::new();
        let rel = || PathQuery { path: "rel".into() };
        assert_eq!(
            status_of(stat(Query(rel())).await).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status_of(download(Query(rel()), HeaderMap::new()).await).await,
            StatusCode::BAD_REQUEST
        );
        let shared = Arc::new(Shared::new(crate::config::Config::default()));
        assert_eq!(
            status_of(tar_download(State(shared.clone()), Query(rel())).await).await,
            StatusCode::BAD_REQUEST
        );
        let dir = PathQuery {
            path: tmp.0.to_string_lossy().into_owned(),
        };
        // A directory is not a file to download.
        assert_eq!(
            status_of(download(Query(dir), HeaderMap::new()).await).await,
            StatusCode::BAD_REQUEST
        );
        let missing = PathQuery {
            path: tmp.path("nope").to_string_lossy().into_owned(),
        };
        assert_eq!(
            status_of(tar_download(State(shared.clone()), Query(missing)).await).await,
            StatusCode::NOT_FOUND
        );
        let put = |path: &str| PutQuery {
            path: path.into(),
            mode: None,
            mkdirs: None,
            user: None,
        };
        let refused = |q: PutQuery| {
            let shared = shared.clone();
            async move { status_of(upload(State(shared), Query(q), Body::empty()).await).await }
        };
        assert_eq!(refused(put("rel")).await, StatusCode::BAD_REQUEST);
        let mut bad_mode = put("/tmp/x");
        bad_mode.mode = Some("rwx".into());
        assert_eq!(refused(bad_mode).await, StatusCode::BAD_REQUEST);
        let mut bad_user = put("/tmp/x");
        bad_user.user = Some("no-such-user-x".into());
        assert_eq!(refused(bad_user).await, StatusCode::BAD_REQUEST);
        let tar = |path: &str, user: Option<&str>| TarQuery {
            path: path.into(),
            mkdirs: None,
            user: user.map(String::from),
        };
        assert_eq!(
            status_of(
                tar_upload(
                    State(shared.clone()),
                    Query(tar("rel", None)),
                    Body::empty()
                )
                .await
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status_of(
                tar_upload(
                    State(shared.clone()),
                    Query(tar("/tmp", Some("no-such-user-x"))),
                    Body::empty()
                )
                .await
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        // mkdirs under a file fails before any extraction starts.
        std::fs::write(tmp.path("file"), "").unwrap();
        let mut under_file = tar(&tmp.path("file/sub").to_string_lossy(), None);
        under_file.mkdirs = Some("1".into());
        let status =
            status_of(tar_upload(State(shared.clone()), Query(under_file), Body::empty()).await)
                .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn an_unreadable_file_is_forbidden() {
        if is_root() {
            return;
        }
        let tmp = Tmp::new();
        std::fs::write(tmp.path("secret"), "x").unwrap();
        std::fs::set_permissions(tmp.path("secret"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let q = PathQuery {
            path: tmp.path("secret").to_string_lossy().into_owned(),
        };
        assert_eq!(
            status_of(download(Query(q), HeaderMap::new()).await).await,
            StatusCode::FORBIDDEN
        );
        // A directory the daemon cannot search hides what is beneath it.
        std::fs::create_dir(tmp.path("closed")).unwrap();
        std::fs::set_permissions(tmp.path("closed"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let q = PathQuery {
            path: tmp.path("closed/x").to_string_lossy().into_owned(),
        };
        assert_eq!(status_of(stat(Query(q)).await).await, StatusCode::FORBIDDEN);
    }
}
