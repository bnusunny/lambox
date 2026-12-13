//! The credential broker (`docs/design/CREDENTIAL-BROKER.md`): short-lived credentials for a
//! session's processes, never the VM's execution role.
//!
//! - AWS (§4.1): the daemon assumes the session's role with the execution role's credentials
//!   (from the metadata service, which the session's fence refuses to the session itself),
//!   narrows it with the session's policy, and serves the result on a loopback
//!   container-credentials endpoint: `AWS_CONTAINER_CREDENTIALS_FULL_URI` and
//!   `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE`, which AWS SDKs read and refresh from on their own.
//! - Git (§4.2): git runs `lambox-init git-credential` (see `gitcred`) as its credential helper,
//!   which asks this endpoint. The daemon invokes the host's token vendor, a Lambda function that
//!   holds the host's long-lived secret, for a token scoped to the session's repositories.
//!
//! Who gets them: the request must carry the session's token, which is in a file only the
//! session's user can read, and the connection must come from a process of that user in that
//! session's cgroup. A copied token used from anywhere else is refused.
//!
//! When: lazily, on the first request, then again 5 minutes before expiry. After a resume
//! every cached credential is dropped, because a suspended VM can sleep past its expiry.
//! Nothing is minted before the snapshot.
//!
//! Audit: one line per mint and per refusal on the daemon's stderr, which the platform ships
//! to the VM's runtime log stream. Credential values are never logged. CloudTrail records each
//! `AssumeRole`, with the session tags and `SourceIdentity`, and each vendor `Invoke`.

use std::collections::HashMap;
use std::io::Read;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use aws_config::imds::credentials::ImdsCredentialsProvider;
use aws_config::{BehaviorVersion, SdkConfig};
use aws_sdk_sts::error::DisplayErrorContext;
use aws_sdk_sts::primitives::DateTimeFormat;
use aws_sdk_sts::types::Tag;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use lambox_proto::{SessionAws, SessionGit};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, OnceCell};

use crate::peer;
use crate::sessions::Session;
use crate::state::Shared;

/// Where session token files live: `<dir>/<session>.token`.
pub const TOKEN_DIR: &str = "/run/lambox/sessions";
/// The AWS endpoint's path on the credentials port.
pub const CREDS_PATH: &str = "/v1/creds/aws";
/// The git endpoint's path.
pub const GIT_PATH: &str = "/v1/creds/git";
const RENEW_BEFORE: Duration = Duration::from_secs(5 * 60);
/// Assuming a role from a role caps the session at one hour.
pub const DURATION_MAX: u32 = 3600;
pub const DURATION_MIN: u32 = 900;

/// The container-credentials document AWS SDKs read.
#[derive(Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Credentials {
    access_key_id: String,
    secret_access_key: String,
    token: String,
    /// RFC 3339, UTC.
    expiration: String,
    #[serde(skip)]
    expires_at: SystemTime,
}

/// A git credential, as the vendor returns it and the helper reads it.
#[derive(Clone, Serialize, Deserialize)]
pub struct GitCredential {
    pub username: String,
    pub password: String,
    /// RFC 3339, UTC.
    pub expires_at: String,
    #[serde(skip)]
    expires: Option<SystemTime>,
}

type Slot<T> = Arc<AsyncMutex<Option<T>>>;

#[derive(Default)]
pub struct Broker {
    config: OnceCell<SdkConfig>,
    aws: Mutex<HashMap<String, Slot<Credentials>>>,
    git: Mutex<HashMap<(String, String), Slot<GitCredential>>>,
    listener: OnceLock<Result<(), String>>,
}

// --------------------------------------------------------------------------- checks

/// Check a session's AWS settings, before anything is created.
pub fn validate(aws: &SessionAws) -> Result<(), String> {
    if !(aws.role_arn.starts_with("arn:aws") && aws.role_arn.contains(":role/")) {
        return Err(format!("{:?} is not an IAM role ARN", aws.role_arn));
    }
    if let Some(d) = aws.duration_seconds
        && !(DURATION_MIN..=DURATION_MAX).contains(&d)
    {
        return Err(format!(
            "duration_seconds must be {DURATION_MIN} to {DURATION_MAX}, not {d}"
        ));
    }
    if let Some(policy) = &aws.policy {
        match serde_json::from_str::<serde_json::Value>(policy) {
            Ok(v) if v.is_object() => {}
            _ => return Err("policy must be an IAM policy document as JSON text".into()),
        }
    }
    Ok(())
}

fn valid_part(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Check a session's git settings, before anything is created.
pub fn validate_git(git: &[SessionGit]) -> Result<(), String> {
    let mut hosts = Vec::new();
    for g in git {
        if !valid_part(&g.host) || !g.host.contains('.') {
            return Err(format!("{:?} is not a git host name", g.host));
        }
        if hosts.contains(&g.host.to_ascii_lowercase()) {
            return Err(format!("{} is listed twice", g.host));
        }
        hosts.push(g.host.to_ascii_lowercase());
        if g.repositories.is_empty() {
            return Err(format!("{}: list at least one repository", g.host));
        }
        for repo in &g.repositories {
            match repo.split_once('/') {
                Some((owner, name)) if valid_part(owner) && valid_part(name) => {}
                _ => return Err(format!("{repo:?} is not owner/name")),
            }
        }
        if g.vendor.is_empty() {
            return Err(format!("{}: name the token vendor function", g.host));
        }
    }
    Ok(())
}

/// The repository a git URL path names: `owner/name`, without a leading slash or `.git`.
pub fn repository_of(path: &str) -> String {
    let path = path.trim_start_matches('/').trim_end_matches('/');
    path.strip_suffix(".git").unwrap_or(path).to_string()
}

/// Whether the session may have a credential for `repo` on `host`. With no path, git asks
/// for the host; the token is scoped to the listed repositories anyway.
fn allowed<'a>(
    session: &'a Session,
    host: &str,
    path: Option<&str>,
) -> Result<&'a SessionGit, String> {
    let entry = session
        .spec
        .git
        .iter()
        .find(|g| g.host.eq_ignore_ascii_case(host))
        .ok_or_else(|| format!("the session has no git access to {host}"))?;
    if let Some(path) = path.filter(|p| !p.is_empty()) {
        let repo = repository_of(path);
        if !entry
            .repositories
            .iter()
            .any(|r| r.eq_ignore_ascii_case(&repo))
        {
            return Err(format!(
                "{repo} is not one of the session's repositories on {host}"
            ));
        }
    }
    Ok(entry)
}

// ---------------------------------------------------------------------------- tokens

/// A fresh random token, 32 bytes as hex.
pub fn new_token() -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Write `token` to the session's token file, readable by its user only.
pub fn write_token(id: &str, token: &str, uid: u32, gid: u32) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(TOKEN_DIR)?;
    let path = Path::new(TOKEN_DIR).join(format!("{id}.token"));
    let _ = std::fs::remove_file(&path);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(&path)?;
    std::io::Write::write_all(&mut file, token.as_bytes())?;
    std::os::unix::fs::chown(&path, Some(uid), Some(gid))?;
    Ok(path)
}

/// Compare tokens without stopping at the first difference.
pub fn same_token(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// STS's limits: role session names and source identities are 2 to 64 characters.
fn sts_name(id: &str) -> String {
    format!("lambox-{id}").chars().take(64).collect()
}

pub(crate) fn parse_time(text: &str) -> Option<SystemTime> {
    aws_sdk_sts::primitives::DateTime::from_str(text, DateTimeFormat::DateTimeWithOffset)
        .ok()
        .and_then(|t| SystemTime::try_from(t).ok())
}

// ---------------------------------------------------------------------------- broker

impl Broker {
    async fn config(&self) -> Result<&SdkConfig, String> {
        self.config
            .get_or_try_init(|| async {
                let region = std::env::var("AWS_REGION")
                    .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
                    .map_err(|_| "AWS_REGION is not set in the daemon's environment".to_string())?;
                Ok(aws_config::defaults(BehaviorVersion::latest())
                    .region(aws_config::Region::new(region))
                    // The execution role, from the metadata service; nothing else.
                    .credentials_provider(ImdsCredentialsProvider::builder().build())
                    .load()
                    .await)
            })
            .await
    }

    /// Drop a session's cached credentials.
    pub fn forget(&self, id: &str) {
        self.aws.lock().expect("broker cache lock").remove(id);
        self.git
            .lock()
            .expect("broker cache lock")
            .retain(|(session, _), _| session != id);
    }

    /// Drop every cached credential. Called by the `/resume` hook.
    pub fn forget_all(&self) {
        self.aws.lock().expect("broker cache lock").clear();
        self.git.lock().expect("broker cache lock").clear();
    }

    /// The session's AWS credentials: cached, or freshly assumed when under 5 minutes are left.
    pub async fn credentials(
        &self,
        session: &Session,
        microvm_id: Option<String>,
    ) -> Result<Credentials, String> {
        let Some(aws) = &session.spec.aws else {
            return Err("this session has no AWS credentials".into());
        };
        let slot = self
            .aws
            .lock()
            .expect("broker cache lock")
            .entry(session.id.clone())
            .or_default()
            .clone();
        let mut cached = slot.lock().await;
        if let Some(c) = cached.as_ref()
            && c.expires_at > SystemTime::now() + RENEW_BEFORE
        {
            return Ok(c.clone());
        }
        let fresh = self.assume(session, aws, microvm_id).await?;
        *cached = Some(fresh.clone());
        Ok(fresh)
    }

    async fn assume(
        &self,
        session: &Session,
        aws: &SessionAws,
        microvm_id: Option<String>,
    ) -> Result<Credentials, String> {
        let sts = aws_sdk_sts::Client::new(self.config().await?);
        let name = sts_name(&session.id);
        let tag = |k: &str, v: &str| {
            Tag::builder()
                .key(k)
                .value(v)
                .build()
                .map_err(|e| e.to_string())
        };
        let mut request = sts
            .assume_role()
            .role_arn(&aws.role_arn)
            .role_session_name(&name)
            .source_identity(&name)
            .duration_seconds(aws.duration_seconds.unwrap_or(DURATION_MAX) as i32)
            .tags(tag("lambox:session", &session.id)?);
        if let Some(id) = &microvm_id {
            request = request.tags(tag("lambox:microvm", id)?);
        }
        if let Some(policy) = &aws.policy {
            request = request.policy(policy);
        }
        let out = request.send().await.map_err(|e| {
            let why = format!(
                "AssumeRole {} failed: {}",
                aws.role_arn,
                DisplayErrorContext(&e)
            );
            eprintln!(
                "lambox-init: session {} aws credentials refused: {why}",
                session.id
            );
            why
        })?;
        let c = out
            .credentials()
            .ok_or("AssumeRole returned no credentials")?;
        let expiration = c.expiration();
        let creds = Credentials {
            access_key_id: c.access_key_id().to_string(),
            secret_access_key: c.secret_access_key().to_string(),
            token: c.session_token().to_string(),
            expiration: expiration
                .fmt(DateTimeFormat::DateTime)
                .map_err(|e| e.to_string())?,
            expires_at: SystemTime::try_from(*expiration).map_err(|e| e.to_string())?,
        };
        eprintln!(
            "lambox-init: session {} aws credentials for {} as {name}, until {}",
            session.id, aws.role_arn, creds.expiration
        );
        Ok(creds)
    }

    /// A git credential for `host` (and the repository in `path`, when git sends one): cached,
    /// or freshly minted by the host's vendor when under 5 minutes are left.
    pub async fn git_credential(
        &self,
        session: &Session,
        host: &str,
        path: Option<&str>,
        microvm_id: Option<String>,
    ) -> Result<GitCredential, String> {
        let entry = allowed(session, host, path)?;
        let slot = self
            .git
            .lock()
            .expect("broker cache lock")
            .entry((session.id.clone(), entry.host.to_ascii_lowercase()))
            .or_default()
            .clone();
        let mut cached = slot.lock().await;
        if let Some(c) = cached.as_ref()
            && c.expires
                .is_some_and(|t| t > SystemTime::now() + RENEW_BEFORE)
        {
            return Ok(c.clone());
        }
        let fresh = self.vend(session, entry, microvm_id).await?;
        *cached = Some(fresh.clone());
        Ok(fresh)
    }

    async fn vend(
        &self,
        session: &Session,
        entry: &SessionGit,
        microvm_id: Option<String>,
    ) -> Result<GitCredential, String> {
        let lambda = aws_sdk_lambda::Client::new(self.config().await?);
        let payload = serde_json::json!({
            "host": entry.host,
            "repositories": entry.repositories,
            "permissions": entry.permissions,
            "session": session.id,
            "microvm_id": microvm_id,
        });
        let refused = |why: String| {
            eprintln!(
                "lambox-init: session {} git credentials for {} refused: {why}",
                session.id, entry.host
            );
            why
        };
        let out = lambda
            .invoke()
            .function_name(&entry.vendor)
            .payload(aws_sdk_lambda::primitives::Blob::new(payload.to_string()))
            .send()
            .await
            .map_err(|e| {
                refused(format!(
                    "Invoke {} failed: {}",
                    entry.vendor,
                    DisplayErrorContext(&e)
                ))
            })?;
        let body = out
            .payload()
            .map(|b| b.as_ref().to_vec())
            .unwrap_or_default();
        if let Some(kind) = out.function_error() {
            return Err(refused(format!(
                "the vendor failed ({kind}): {}",
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(300)
                    .collect::<String>()
            )));
        }
        let value: serde_json::Value = serde_json::from_slice(&body)
            .map_err(|e| refused(format!("the vendor's answer is not JSON: {e}")))?;
        if let Some(error) = value.get("error").and_then(|e| e.as_str()) {
            return Err(refused(format!("the vendor refused: {error}")));
        }
        let mut cred: GitCredential = serde_json::from_value(value).map_err(|e| {
            refused(format!(
                "the vendor's answer lacks username, password or expires_at: {e}"
            ))
        })?;
        cred.expires = parse_time(&cred.expires_at);
        if cred.expires.is_none() {
            return Err(refused(format!(
                "the vendor's expires_at {:?} is not RFC 3339",
                cred.expires_at
            )));
        }
        eprintln!(
            "lambox-init: session {} git credentials for {} ({}) from {}, until {}",
            session.id,
            entry.host,
            entry.repositories.join(", "),
            entry.vendor,
            cred.expires_at
        );
        Ok(cred)
    }

    /// Open the credentials endpoint, once. Needs the runtime (called from a request).
    pub fn ensure_listener(&self, shared: &Arc<Shared>) -> Result<(), String> {
        self.listener
            .get_or_init(|| {
                let port = shared.config.creds_port;
                let std_listener = std::net::TcpListener::bind(("127.0.0.1", port))
                    .map_err(|e| format!("cannot listen on 127.0.0.1:{port}: {e}"))?;
                std_listener
                    .set_nonblocking(true)
                    .map_err(|e| e.to_string())?;
                let listener =
                    tokio::net::TcpListener::from_std(std_listener).map_err(|e| e.to_string())?;
                let app = Router::new()
                    .route(CREDS_PATH, get(serve_aws))
                    .route(GIT_PATH, get(serve_git))
                    .with_state(shared.clone());
                tokio::spawn(async move {
                    let _ = axum::serve(
                        listener,
                        app.into_make_service_with_connect_info::<SocketAddr>(),
                    )
                    .await;
                });
                eprintln!("lambox-init: session credentials on 127.0.0.1:{port}");
                Ok(())
            })
            .clone()
    }
}

// --------------------------------------------------------------------------- serving

fn refuse(status: StatusCode, message: String) -> Response {
    (status, Json(serde_json::json!({ "message": message }))).into_response()
}

/// Whether `peer` is a process of `session`: its user, in its cgroup.
fn verify_caller(peer: SocketAddr, port: u16, session: &Session) -> Result<(), String> {
    if !peer.ip().is_loopback() {
        return Err(format!("{} is not loopback", peer.ip()));
    }
    let row = peer::socket_of(peer, port).ok_or("the connection is not in /proc/net/tcp")?;
    if row.uid != session.account.uid {
        return Err(format!(
            "the connection belongs to uid {}, not the session's {}",
            row.uid, session.account.uid
        ));
    }
    let pid = peer::pid_holding(row.inode).ok_or("no process holds the connection")?;
    let cgroup = peer::cgroup_of(pid).ok_or_else(|| format!("pid {pid} has no cgroup"))?;
    let expected = format!("/lambox/{}", session.id);
    if cgroup != expected {
        return Err(format!(
            "pid {pid} is in {cgroup}, not the session's cgroup"
        ));
    }
    Ok(())
}

/// The session a request comes from, or the refusal to send.
fn authorize(
    shared: &Shared,
    peer: SocketAddr,
    headers: &HeaderMap,
    kind: &str,
) -> Result<Arc<Session>, Response> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(session) = shared.sessions.by_token(token) else {
        eprintln!("lambox-init: {kind} credentials refused to {peer}: no session has this token");
        return Err(refuse(
            StatusCode::FORBIDDEN,
            "no session has this token".into(),
        ));
    };
    if let Err(why) = verify_caller(peer, shared.config.creds_port, &session) {
        eprintln!(
            "lambox-init: session {} {kind} credentials refused: {why}",
            session.id
        );
        return Err(refuse(StatusCode::FORBIDDEN, why));
    }
    Ok(session)
}

async fn serve_aws(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let session = match authorize(&shared, peer, &headers, "aws") {
        Ok(s) => s,
        Err(r) => return r,
    };
    let microvm_id = shared.boot.lock().expect("boot lock").microvm_id.clone();
    match shared
        .sessions
        .broker
        .credentials(&session, microvm_id)
        .await
    {
        Ok(c) => Json(c).into_response(),
        Err(why) => refuse(StatusCode::BAD_GATEWAY, why),
    }
}

#[derive(Deserialize)]
struct GitQuery {
    host: String,
    #[serde(default)]
    path: Option<String>,
}

async fn serve_git(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<GitQuery>,
) -> Response {
    let session = match authorize(&shared, peer, &headers, "git") {
        Ok(s) => s,
        Err(r) => return r,
    };
    if let Err(why) = allowed(&session, &query.host, query.path.as_deref()) {
        eprintln!(
            "lambox-init: session {} git credentials refused: {why}",
            session.id
        );
        return refuse(StatusCode::FORBIDDEN, why);
    }
    let microvm_id = shared.boot.lock().expect("boot lock").microvm_id.clone();
    match shared
        .sessions
        .broker
        .git_credential(&session, &query.host, query.path.as_deref(), microvm_id)
        .await
    {
        Ok(c) => Json(c).into_response(),
        Err(why) => refuse(StatusCode::BAD_GATEWAY, why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aws(role: &str) -> SessionAws {
        SessionAws {
            role_arn: role.into(),
            policy: None,
            duration_seconds: None,
        }
    }

    fn git(host: &str, repos: &[&str]) -> SessionGit {
        SessionGit {
            host: host.into(),
            repositories: repos.iter().map(|r| r.to_string()).collect(),
            permissions: Default::default(),
            vendor: "lambox-git-vendor".into(),
        }
    }

    #[test]
    fn session_aws_settings_are_checked() {
        assert!(validate(&aws("arn:aws:iam::123456789012:role/agent")).is_ok());
        assert!(validate(&aws("agent")).is_err());
        assert!(validate(&aws("arn:aws:iam::123456789012:user/me")).is_err());
        let mut a = aws("arn:aws:iam::1:role/r");
        a.duration_seconds = Some(899);
        assert!(validate(&a).is_err());
        a.duration_seconds = Some(3601);
        assert!(validate(&a).is_err());
        a.duration_seconds = Some(900);
        assert!(validate(&a).is_ok());
        a.policy = Some("not json".into());
        assert!(validate(&a).is_err());
        a.policy = Some(r#"["a list"]"#.into());
        assert!(validate(&a).is_err());
        a.policy = Some(r#"{"Version":"2012-10-17","Statement":[]}"#.into());
        assert!(validate(&a).is_ok());
    }

    #[test]
    fn session_git_settings_are_checked() {
        assert!(validate_git(&[git("github.com", &["org/app", "org/lib.rs"])]).is_ok());
        assert!(
            validate_git(&[git("github", &["org/app"])]).is_err(),
            "not a host name"
        );
        assert!(
            validate_git(&[git("github.com", &[])]).is_err(),
            "no repositories"
        );
        assert!(
            validate_git(&[git("github.com", &["app"])]).is_err(),
            "not owner/name"
        );
        assert!(validate_git(&[git("github.com", &["org/a/b"])]).is_err());
        assert!(validate_git(&[git("github.com", &["../x"])]).is_err());
        assert!(
            validate_git(&[git("github.com", &["o/a"]), git("GitHub.com", &["o/b"])]).is_err(),
            "a host twice"
        );
        let mut no_vendor = git("github.com", &["o/a"]);
        no_vendor.vendor.clear();
        assert!(validate_git(&[no_vendor]).is_err());
    }

    #[test]
    fn git_paths_name_repositories() {
        assert_eq!(repository_of("org/app.git"), "org/app");
        assert_eq!(repository_of("/org/app"), "org/app");
        assert_eq!(repository_of("org/app/"), "org/app");
    }

    #[test]
    fn tokens_are_random_hex_and_compare_exactly() {
        let a = new_token().unwrap();
        let b = new_token().unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert!(same_token(&a, &a.clone()));
        assert!(!same_token(&a, &b));
        assert!(!same_token(&a, &a[..63]));
        assert!(!same_token("", "x"));
    }

    #[test]
    fn sts_names_fit_its_limits() {
        assert_eq!(sts_name("s-1"), "lambox-s-1");
        assert_eq!(sts_name(&"x".repeat(128)).len(), 64);
    }

    #[test]
    fn vendor_times_parse_with_or_without_fractions_and_offsets() {
        assert!(parse_time("2026-12-10T17:00:00Z").is_some());
        assert!(parse_time("2026-12-10T17:00:00.123Z").is_some());
        assert!(parse_time("2026-12-10T17:00:00+00:00").is_some());
        assert!(parse_time("tomorrow").is_none());
    }

    #[test]
    fn the_document_has_the_field_names_sdks_read() {
        let c = Credentials {
            access_key_id: "AKID".into(),
            secret_access_key: "SECRET".into(),
            token: "TOKEN".into(),
            expiration: "2026-12-10T17:00:00Z".into(),
            expires_at: SystemTime::UNIX_EPOCH,
        };
        assert_eq!(
            serde_json::to_value(c).unwrap(),
            serde_json::json!({"AccessKeyId": "AKID", "SecretAccessKey": "SECRET", "Token": "TOKEN", "Expiration": "2026-12-10T17:00:00Z"})
        );
    }
}
