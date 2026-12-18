//! Wire types for the `lambox-init` protocol (draft v0, see `docs/design/PROTOCOL-DRAFT.md`).
//!
//! This crate does no I/O. Every other crate depends on it, so the daemon, the SDK and the
//! CLI agree on one definition of each request, response and error. The JSON Schemas under
//! `schema/` are generated from these types (`cargo xtask schema`), and the Python and Node.js
//! SDKs generate their types from those schemas.
//!
//! Compatibility rule (protocol draft section 4): within a major version only additive
//! changes, so no type here uses `deny_unknown_fields`, and every new field must be optional
//! or defaulted.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The protocol major version this workspace speaks.
pub const PROTO_VERSION: u32 = 1;

/// Request header that carries the protocol major version.
pub const PROTO_HEADER: &str = "X-Lambox-Proto";

/// The daemon's lifecycle as reported by `GET /v1/health`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum DaemonState {
    /// Started, no per-VM bootstrap yet.
    Waiting,
    /// Bootstrapped by the platform's run hook.
    Ready,
}

/// Body of the unauthenticated `GET /v1/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Health {
    pub proto: u32,
    pub daemon: String,
    pub state: DaemonState,
    #[serde(default)]
    pub resumed: bool,
    #[serde(default)]
    pub features: Vec<String>,
    /// Exit status of the app when it has ended and the daemon keeps running
    /// (`LAMBOX_INIT_ON_CHILD_EXIT=keep`): the code, or 128 plus the signal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_exited: Option<i32>,
}

/// Stable error codes. Clients branch on these, never on the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ErrorCode {
    /// The connection comes from a process inside the guest that is neither root nor the
    /// daemon's own user, or from an address the daemon does not serve. HTTP 403. The daemon
    /// never does for a caller what the caller could not do itself.
    #[serde(rename = "E_FORBIDDEN_PEER")]
    ForbiddenPeer,
    /// The VM has not been started yet (no `/run` hook). HTTP 503, retryable.
    #[serde(rename = "E_NOT_READY")]
    NotReady,
    /// The request is malformed or names something the daemon does not support. HTTP 400.
    #[serde(rename = "E_BAD_REQUEST")]
    BadRequest,
    /// An exec with this id exists with a different request, or the operation needs a
    /// finished exec. HTTP 409.
    #[serde(rename = "E_EXEC_CONFLICT")]
    ExecConflict,
    /// The exec could not be started: no such program, directory or user. HTTP 400.
    /// Nothing is recorded, so the same id may be used again.
    #[serde(rename = "E_EXEC_START")]
    ExecStart,
    #[serde(rename = "E_EXEC_NOT_FOUND")]
    ExecNotFound,
    #[serde(rename = "E_EXEC_EVICTED")]
    ExecEvicted,
    #[serde(rename = "E_EXEC_LIMIT")]
    ExecLimit,
    #[serde(rename = "E_FS_LIMIT")]
    FsLimit,
    /// The path does not exist. HTTP 404.
    #[serde(rename = "E_FS_NOT_FOUND")]
    FsNotFound,
    /// The guest refused the operation (permissions, or the daemon is not root and was asked
    /// to give files to another user). HTTP 403.
    #[serde(rename = "E_FS_DENIED")]
    FsDenied,
    /// The path or an archive member is not acceptable: not absolute, the wrong type, or a
    /// tar member that would land outside the target. HTTP 400.
    #[serde(rename = "E_FS_INVALID")]
    FsInvalid,
    /// Any other file system error. HTTP 500.
    #[serde(rename = "E_FS_IO")]
    FsIo,
    /// Nothing accepted the connection to the guest port. HTTP 502, retryable: the service
    /// may still be starting.
    #[serde(rename = "E_TCP_CONNECT")]
    TcpConnect,
    /// Too many tunnels are open. HTTP 429, retryable.
    #[serde(rename = "E_TCP_LIMIT")]
    TcpLimit,
    /// The port is not in the image's `LAMBOX_INIT_TCP_ALLOWED_PORTS`. HTTP 403, not
    /// retryable: the image's setting decides, not the VM's state.
    #[serde(rename = "E_TCP_PORT_DENIED")]
    TcpPortDenied,
    /// No session with that id. HTTP 404.
    #[serde(rename = "E_SESSION_NOT_FOUND")]
    SessionNotFound,
    /// A session with this id exists with a different spec, or too many sessions exist.
    /// HTTP 409.
    #[serde(rename = "E_SESSION_CONFLICT")]
    SessionConflict,
    /// This VM cannot fence a session: the daemon is not root, the cgroup v2 hierarchy is not
    /// writable, or BPF programs cannot be loaded (the image needs
    /// `additionalOsCapabilities: ["ALL"]`). HTTP 501. Nothing is created: the daemon never
    /// runs a session without its fence.
    #[serde(rename = "E_SESSION_UNFENCED")]
    SessionUnfenced,
    /// A home is already set up with a different spec, or a flush is already running.
    /// HTTP 409.
    #[serde(rename = "E_HOME_CONFLICT")]
    HomeConflict,
    /// Setting up or flushing a home failed: the mount, a stored generation that cannot be
    /// verified, a missing `tar`, or an overlay that could not be mounted without
    /// `CAP_DAC_READ_SEARCH`. Nothing is mounted over the path when this is returned. HTTP 500.
    #[serde(rename = "E_HOME_FAILED")]
    HomeFailed,
    /// The daemon failed in a way the request cannot fix, for example a cgroup it could not
    /// remove. HTTP 500.
    #[serde(rename = "E_INTERNAL")]
    Internal,
}

/// Body of every non-2xx response under `/v1/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
    /// Whether repeating the same request unchanged may succeed.
    pub retryable: bool,
}

/// Body of `POST /v1/exec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExecStartRequest {
    /// Client-chosen id. Repeating an identical request returns the existing exec.
    pub id: String,
    /// The program and its arguments. The daemon never invokes a shell on its own.
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Added to an otherwise empty environment.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub inherit_image_env: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default)]
    pub stdin: bool,
    /// Enforced by the daemon, so a client disconnect never leaves an unbounded process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_sec: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kill_grace_sec: Option<u32>,
    /// Run in this session (`PUT /v1/sessions/{id}`): in its cgroup, under its fence, as its
    /// user. `user` must then be unset or the session's user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

/// Coarse state of an exec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ExecState {
    Running,
    Exited,
    Failed,
}

/// How a finished exec ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ExecResultKind {
    Exited,
    Signaled,
    Timeout,
    Killed,
}

/// The result of a finished exec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExecResult {
    pub kind: ExecResultKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    /// Signal name without the `SIG` prefix, for example `TERM`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    #[serde(default)]
    pub truncated: bool,
}

/// Body of `GET /v1/exec/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExecInfo {
    pub id: String,
    pub state: ExecState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ExecResult>,
    /// The program and arguments, as started. Present in `GET /v1/exec` listings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub argv: Vec<String>,
}

/// Body of `GET /v1/exec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExecList {
    pub execs: Vec<ExecInfo>,
}

/// Body of `POST /v1/exec/{id}/signal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExecSignalRequest {
    /// Signal name without the `SIG` prefix: one of HUP, INT, QUIT, KILL, USR1, USR2, TERM,
    /// CONT, STOP, WINCH.
    pub sig: String,
}

/// Kind of file system object, as `GET /v1/fs/stat` reports it. The path itself is not
/// followed: a symlink is reported as `symlink`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum FsType {
    File,
    Dir,
    Symlink,
    /// A device, FIFO or socket.
    Other,
}

/// Body of `GET /v1/fs/stat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FsStat {
    pub exists: bool,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "type")]
    pub kind: Option<FsType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Permission bits in octal, for example `0644`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// RFC 3339, UTC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    /// Where a symlink points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// Body of a successful `PUT /v1/fs/file`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FsWriteResult {
    pub path: String,
    pub size: u64,
}

/// Body of a successful `PUT /v1/fs/tar`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FsTarResult {
    /// Archive members written.
    pub members: u64,
    /// File content bytes written.
    pub bytes: u64,
}

/// One entry of `GET /v1/fs/manifest`. A symlink is reported, never followed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FsManifestEntry {
    /// Path relative to the manifest's root, with `/` separators and no leading `./`.
    pub path: String,
    #[serde(rename = "type")]
    pub kind: FsType,
    /// File content bytes (0 for other kinds).
    pub size: u64,
    /// Permission bits in octal, for example `0644`.
    pub mode: String,
    /// Modification time, whole seconds since the Unix epoch.
    pub mtime: u64,
    /// SHA-256 of a file's content, hex. Present only when the request asked for hashes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Where a symlink points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// Body of `GET /v1/fs/manifest`: what is under a directory, sorted by path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FsManifest {
    /// False when the root does not exist (then `entries` is empty).
    pub exists: bool,
    pub entries: Vec<FsManifestEntry>,
}

/// Body of `POST /v1/fs/remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FsRemoveRequest {
    /// The directory the names are relative to.
    pub path: String,
    /// Names beneath `path`. A directory is removed with its contents. A name that does not
    /// exist is skipped.
    pub names: Vec<String>,
}

/// Body of a successful `POST /v1/fs/remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FsRemoveResult {
    /// Names that existed and were removed.
    pub removed: u64,
}

/// What a session's processes may reach over the network. Every policy refuses the metadata
/// service, where the VM's execution-role credentials are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Egress {
    /// Everything the VM can reach, except the metadata service.
    #[default]
    Open,
    /// Loopback only: every TCP connect and UDP send to another address is refused, and so is
    /// port 53 on loopback too, because the guest's resolver (127.0.0.2) forwards out. So
    /// names do not resolve. Unix sockets are not affected.
    None,
    /// Only what `allow` lists, and loopback. Names resolve through the session's own resolver
    /// in the daemon, which answers only for allowed names and lets the session reach the
    /// addresses it returned. IPv4 only: no AAAA answers, and IPv6 is loopback only.
    Allow,
}

/// Body of `PUT /v1/sessions/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionSpec {
    /// The user the session's execs run as: a name or uid in the guest's `/etc/passwd`. Not
    /// root, which could leave the session's cgroup.
    pub user: String,
    #[serde(default)]
    pub egress: Egress,
    /// With `egress: allow`, what the session may reach. Each entry is a host name
    /// (`github.com`), a wildcard for its subdomains (`*.amazonaws.com`, not the name itself),
    /// an IPv4 address or network (`10.0.0.0/16`), optionally with `:port` (names and single
    /// addresses only). Nothing that covers the metadata service.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    /// AWS credentials for the session's processes. The daemon assumes this role with the VM's
    /// execution role and serves the result to the session only, through a container-credentials
    /// endpoint that AWS SDKs read on their own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aws: Option<SessionAws>,
    /// Git hosts the session may authenticate to. Execs get a git credential helper that asks
    /// the daemon, which asks each host's token vendor for a short-lived token scoped to the
    /// listed repositories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub git: Vec<SessionGit>,
}

/// Git access for a session (`docs/design/CREDENTIAL-BROKER.md` §4.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionGit {
    /// The git host, for example `github.com`.
    pub host: String,
    /// `owner/name` of each repository the token may reach.
    pub repositories: Vec<String>,
    /// Permissions to ask the vendor for, for example `{"contents": "write"}`. The vendor
    /// decides what it grants.
    #[serde(default)]
    pub permissions: BTreeMap<String, String>,
    /// The Lambda function (name or ARN) that mints tokens for this host. The daemon invokes it
    /// with the VM's execution role; it holds the host's long-lived secret.
    pub vendor: String,
}

/// How a session gets AWS credentials (`docs/design/CREDENTIAL-BROKER.md` §4.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionAws {
    /// The role to assume. Its trust policy must let the VM's execution role call
    /// `sts:AssumeRole`, `sts:TagSession` and `sts:SetSourceIdentity` on it.
    pub role_arn: String,
    /// An IAM policy document, as JSON text, that narrows the role further for this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
    /// How long each credential lasts: 900 to 3600. Assuming a role from a role caps it at one
    /// hour; the daemon renews before expiry. Default 3600.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<u32>,
}

/// Body of `GET /v1/sessions/{id}`, and of a successful `PUT`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionInfo {
    pub id: String,
    pub user: String,
    pub uid: u32,
    pub egress: Egress,
    /// With `egress: allow`, the allow list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    /// The session's cgroup, as the daemon sees it.
    pub cgroup: String,
    /// RFC 3339, UTC.
    pub created_at: String,
    /// The role the session's AWS credentials come from, when it has any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aws_role_arn: Option<String>,
    /// The git hosts the session has credentials for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub git_hosts: Vec<String>,
}

/// Body of `GET /v1/sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionList {
    pub sessions: Vec<SessionInfo>,
}

/// How a home's working copy is laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum HomeMode {
    /// Pick by the size of the home: `overlay` at or above `auto_threshold_bytes`, `tar`
    /// below it. Only a request; a [`HomeInfo`] never reports `auto`.
    #[default]
    Auto,
    /// An overlayfs mounted at `path`. The lower layer is the home's base, written once on the
    /// S3 Files mount before the overlay exists. The upper and work directories are on local
    /// disk, and a flush archives the upper only. Starts and flushes in time that follows the
    /// changes, not the size of the home.
    Overlay,
    /// `path` is a plain local directory. A flush archives the whole of it, and a restore
    /// unpacks it. Simplest, and fastest to read, for a small home.
    Tar,
}

/// Body of `PUT /v1/home`: make a directory persistent in an S3 Files file system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HomeSpec {
    /// The S3 Files file system id (`fs-...`).
    pub fs: String,
    /// The access point id (`fsap-...`). Its POSIX user is what owns the files on the mount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ap: Option<String>,
    /// Names this home under the mount: `homes/<home_id>/`. Letters, digits, `.`, `_`, `-`.
    pub home_id: String,
    /// The absolute directory that is persisted. It is the overlay's mount point in overlay mode.
    pub path: String,
    /// What layout to use for a new home. A home that already has generations keeps its mode.
    #[serde(default)]
    pub mode: HomeMode,
    /// With `mode: auto`, the size from which a home is an overlay. Default 2 GiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_threshold_bytes: Option<u64>,
    /// Where the S3 Files file system is mounted. Default `/mnt/lambox-home`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_path: Option<String>,
    /// Local directory for the overlay's upper and work directories and for staging archives.
    /// Default `/var/lib/lambox-home`. Never on the S3 Files mount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<String>,
    /// Patterns for `tar --exclude`, applied to a tar-mode flush only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// Seconds between automatic flushes, skipped when nothing changed. 0 turns them off.
    /// Default 300. A flush also runs before suspend and at terminate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flush_interval_seconds: Option<u64>,
    /// How many generations to keep after a flush (at least 1). Default 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_generations: Option<u32>,
}

/// One flush, as `POST /v1/home/flush` and `GET /v1/home` report it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HomeFlush {
    /// The generation written: its time in milliseconds since the epoch, 13 digits.
    pub generation: String,
    /// False when nothing had changed since the last flush and no generation was written.
    pub written: bool,
    /// Size of the archive on the mount, in bytes.
    pub archive_bytes: u64,
    /// SHA-256 of the archive, in hex.
    pub sha256: String,
    /// Entries in the archive.
    pub files: u64,
    /// Wall time of the flush in milliseconds.
    pub millis: u64,
}

/// Body of `GET /v1/home`, and of a successful `PUT /v1/home`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HomeInfo {
    pub home_id: String,
    pub path: String,
    pub fs: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ap: Option<String>,
    pub mount_path: String,
    /// The layout in use: `overlay` or `tar`, never `auto`.
    pub mode: HomeMode,
    /// Whether the overlay was mounted by a process without `CAP_DAC_READ_SEARCH` in its
    /// bounding set, which the daemon verified before it mounted. Always true for an overlay.
    pub cap_dropped: bool,
    /// The generation restored, when the home had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_generation: Option<String>,
    /// Stored generations that failed verification and were skipped.
    pub skipped_generations: u64,
    /// Size of the home when it was set up, in bytes.
    pub home_bytes: u64,
    /// Milliseconds the setup took: mount, verify, restore.
    pub setup_millis: u64,
    /// Why the layout is not the one the request named, when it is not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_flush: Option<HomeFlush>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_spec_needs_only_a_user() {
        let spec: SessionSpec = serde_json::from_str(r#"{"user":"agent"}"#).unwrap();
        assert_eq!(spec.egress, Egress::Open);
        let none: SessionSpec =
            serde_json::from_str(r#"{"user":"agent","egress":"none"}"#).unwrap();
        assert_eq!(none.egress, Egress::None);
        assert!(serde_json::from_str::<SessionSpec>(r#"{"user":"a","egress":"some"}"#).is_err());
    }

    #[test]
    fn health_matches_the_draft_example() {
        let body = r#"{"proto":1,"daemon":"0.1.0","state":"waiting","resumed":false,"features":["exec","fs","tcp"]}"#;
        let health: Health = serde_json::from_str(body).unwrap();
        assert_eq!(health.proto, PROTO_VERSION);
        assert_eq!(health.state, DaemonState::Waiting);
        assert_eq!(health.features, ["exec", "fs", "tcp"]);
        assert_eq!(serde_json::to_string(&health).unwrap(), body);
    }

    #[test]
    fn health_tolerates_missing_optional_fields() {
        let health: Health =
            serde_json::from_str(r#"{"proto":1,"daemon":"x","state":"ready"}"#).unwrap();
        assert!(!health.resumed);
        assert!(health.features.is_empty());
    }

    #[test]
    fn error_body_matches_the_draft_example() {
        let body =
            r#"{"code":"E_EXEC_NOT_FOUND","message":"no exec with that id","retryable":false}"#;
        let err: ApiError = serde_json::from_str(body).unwrap();
        assert_eq!(err.code, ErrorCode::ExecNotFound);
        assert!(!err.retryable);
        assert_eq!(serde_json::to_string(&err).unwrap(), body);
    }

    #[test]
    fn unknown_error_code_is_rejected_rather_than_guessed() {
        let body = r#"{"code":"E_NOPE","message":"m","retryable":false}"#;
        assert!(serde_json::from_str::<ApiError>(body).is_err());
    }

    #[test]
    fn exec_request_needs_only_id_and_argv() {
        let req: ExecStartRequest =
            serde_json::from_str(r#"{"id":"01J","argv":["echo","hi"]}"#).unwrap();
        assert!(req.env.is_empty());
        assert!(!req.stdin && !req.inherit_image_env);
        assert_eq!(req.timeout_sec, None);
    }
}
