//! Wire types for the `lmv-init` protocol (draft v0, see `docs/design/PROTOCOL-DRAFT.md`).
//!
//! This crate does no I/O. Every other crate depends on it, so the daemon, the SDK and the
//! CLI agree on one definition of each request, response and error.

use serde::{Deserialize, Serialize};

/// The protocol major version this workspace speaks.
pub const PROTO_VERSION: u32 = 1;

/// Request header that carries the protocol major version.
pub const PROTO_HEADER: &str = "X-Lmv-Proto";

/// Prefix of the WebSocket subprotocol that carries the daemon bearer credential when the
/// ingress proxy does not forward an `Authorization` header on an upgrade (open item T1).
pub const WS_AUTH_SUBPROTOCOL_PREFIX: &str = "lmv.token.";

/// The daemon's lifecycle as reported by `GET /v1/health`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DaemonState {
    /// Started, no per-VM bootstrap yet.
    Waiting,
    /// Bootstrapped by the platform's run hook.
    Ready,
}

/// Body of the unauthenticated `GET /v1/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub proto: u32,
    pub daemon: String,
    pub state: DaemonState,
    #[serde(default)]
    pub resumed: bool,
    #[serde(default)]
    pub features: Vec<String>,
}

/// Stable error codes. Clients branch on these, never on the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode {
    #[serde(rename = "E_EXEC_NOT_FOUND")]
    ExecNotFound,
    #[serde(rename = "E_EXEC_EVICTED")]
    ExecEvicted,
    #[serde(rename = "E_EXEC_LIMIT")]
    ExecLimit,
    #[serde(rename = "E_FS_LIMIT")]
    FsLimit,
}

/// Body of every non-2xx response under `/v1/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
    /// Whether repeating the same request unchanged may succeed.
    pub retryable: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
