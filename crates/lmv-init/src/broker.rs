//! Per-session AWS credentials (`docs/design/CREDENTIAL-BROKER.md` §4.1).
//!
//! A session with `aws` gets credentials for its own role, never the VM's execution role. The
//! daemon assumes the session's role with the execution role's credentials (from the metadata
//! service, which the session's fence refuses to the session itself), narrows it with the
//! session's policy, and serves the result on a loopback container-credentials endpoint:
//! `AWS_CONTAINER_CREDENTIALS_FULL_URI` and `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE`, which AWS
//! SDKs and the AWS CLI read on their own and refresh from before expiry.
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
//! `AssumeRole`, with the session tags and `SourceIdentity`.

use std::collections::HashMap;
use std::io::Read;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use aws_config::BehaviorVersion;
use aws_config::imds::credentials::ImdsCredentialsProvider;
use aws_sdk_sts::error::DisplayErrorContext;
use aws_sdk_sts::primitives::DateTimeFormat;
use aws_sdk_sts::types::Tag;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use lambda_microvm_proto::SessionAws;
use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, OnceCell};

use crate::peer;
use crate::sessions::Session;
use crate::state::Shared;

/// Where session token files live: `<dir>/<session>.aws-token`.
pub const TOKEN_DIR: &str = "/run/lmv/sessions";
/// The endpoint's path on the credentials port.
pub const CREDS_PATH: &str = "/v1/creds/aws";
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

#[derive(Default)]
pub struct Broker {
    sts: OnceCell<aws_sdk_sts::Client>,
    cache: Mutex<HashMap<String, Arc<AsyncMutex<Option<Credentials>>>>>,
    listener: OnceLock<Result<(), String>>,
}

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

/// A fresh random token, 32 bytes as hex.
pub fn new_token() -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Write `token` to the session's token file, readable by its user only.
pub fn write_token(id: &str, token: &str, uid: u32, gid: u32) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(TOKEN_DIR)?;
    let path = Path::new(TOKEN_DIR).join(format!("{id}.aws-token"));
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
    format!("lmv-{id}").chars().take(64).collect()
}

impl Broker {
    async fn sts(&self) -> Result<&aws_sdk_sts::Client, String> {
        self.sts
            .get_or_try_init(|| async {
                let region = std::env::var("AWS_REGION")
                    .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
                    .map_err(|_| "AWS_REGION is not set in the daemon's environment".to_string())?;
                let config = aws_config::defaults(BehaviorVersion::latest())
                    .region(aws_config::Region::new(region))
                    // The execution role, from the metadata service; nothing else.
                    .credentials_provider(ImdsCredentialsProvider::builder().build())
                    .load()
                    .await;
                Ok(aws_sdk_sts::Client::new(&config))
            })
            .await
    }

    /// Drop a session's cached credentials.
    pub fn forget(&self, id: &str) {
        self.cache.lock().expect("broker cache lock").remove(id);
    }

    /// Drop every cached credential. Called by the `/resume` hook.
    pub fn forget_all(&self) {
        self.cache.lock().expect("broker cache lock").clear();
    }

    /// The session's credentials: cached, or freshly assumed when under 5 minutes are left.
    pub async fn credentials(
        &self,
        session: &Session,
        microvm_id: Option<String>,
    ) -> Result<Credentials, String> {
        let Some(aws) = &session.spec.aws else {
            return Err("this session has no AWS credentials".into());
        };
        let slot = self
            .cache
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
        let sts = self.sts().await?;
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
            .tags(tag("lmv:session", &session.id)?);
        if let Some(id) = &microvm_id {
            request = request.tags(tag("lmv:microvm", id)?);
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
                "lmv-init: session {} aws credentials refused: {why}",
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
            "lmv-init: session {} aws credentials for {} as {name}, until {}",
            session.id, aws.role_arn, creds.expiration
        );
        Ok(creds)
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
                    .route(CREDS_PATH, get(serve))
                    .with_state(shared.clone());
                tokio::spawn(async move {
                    let _ = axum::serve(
                        listener,
                        app.into_make_service_with_connect_info::<SocketAddr>(),
                    )
                    .await;
                });
                eprintln!("lmv-init: session credentials on 127.0.0.1:{port}{CREDS_PATH}");
                Ok(())
            })
            .clone()
    }
}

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
    let expected = format!("/lmv/{}", session.id);
    if cgroup != expected {
        return Err(format!(
            "pid {pid} is in {cgroup}, not the session's cgroup"
        ));
    }
    Ok(())
}

async fn serve(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(session) = shared.sessions.by_token(token) else {
        eprintln!("lmv-init: aws credentials refused to {peer}: no session has this token");
        return refuse(StatusCode::FORBIDDEN, "no session has this token".into());
    };
    if let Err(why) = verify_caller(peer, shared.config.creds_port, &session) {
        eprintln!(
            "lmv-init: session {} aws credentials refused: {why}",
            session.id
        );
        return refuse(StatusCode::FORBIDDEN, why);
    }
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
        assert_eq!(sts_name("s-1"), "lmv-s-1");
        assert_eq!(sts_name(&"x".repeat(128)).len(), 64);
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
