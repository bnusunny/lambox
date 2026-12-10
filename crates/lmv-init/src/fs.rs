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
use lambda_microvm_proto::{ErrorCode, FsStat, FsTarResult, FsType, FsWriteResult};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::{ReaderStream, StreamReader, SyncIoBridge};

use crate::exec::{Failure, rfc3339};
use crate::state::Shared;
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
            ".{}.lmv-{}-{n}-{nanos}.tmp",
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
}
