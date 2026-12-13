//! One error type for the SDK.

use std::fmt;

use lambox_proto::{ApiError, ErrorCode};

use crate::ProtoMismatch;

#[derive(Debug)]
pub enum Error {
    /// The daemon answered with its error body.
    Api {
        status: u16,
        error: ApiError,
    },
    /// Any other non-success HTTP answer (from the platform's proxy, for example).
    Http {
        status: u16,
        body: String,
    },
    /// The request did not complete: connection, TLS, timeout.
    Transport(String),
    /// The AWS control plane refused or failed.
    Aws(String),
    Proto(ProtoMismatch),
    Io(std::io::Error),
    /// The VM, its token or a response was not what this client needs.
    Invalid(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    /// Whether repeating the same request may succeed.
    pub fn retryable(&self) -> bool {
        match self {
            Error::Api { error, .. } => error.retryable,
            // The platform proxy answers 502 and 503 while a VM resumes (TEST-PLAN T11), and 429
            // when the VM's endpoint is over its request rate (PLATFORM-FINDINGS.md).
            Error::Http { status, .. } => matches!(status, 429 | 502..=504),
            Error::Transport(_) => true,
            _ => false,
        }
    }

    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Error::Api { error, .. } => Some(error.code),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Api { status, error } => {
                let code = serde_json::to_value(error.code)
                    .ok()
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_default();
                write!(f, "{code} ({status}): {}", error.message)
            }
            Error::Http { status, body } => {
                let body: String = body.chars().take(300).collect();
                write!(f, "HTTP {status}: {body}")
            }
            Error::Transport(m) => write!(f, "connection failed: {m}"),
            Error::Aws(m) => write!(f, "{m}"),
            Error::Proto(e) => write!(f, "{e}"),
            Error::Io(e) => write!(f, "{e}"),
            Error::Invalid(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        Error::Transport(e.to_string())
    }
}

impl From<tokio_tungstenite::tungstenite::Error> for Error {
    fn from(e: tokio_tungstenite::tungstenite::Error) -> Self {
        use tokio_tungstenite::tungstenite::Error as W;
        match e {
            W::Http(response) => {
                let status = response.status().as_u16();
                let body = response
                    .body()
                    .as_ref()
                    .map(|b| String::from_utf8_lossy(b).into_owned())
                    .unwrap_or_default();
                match serde_json::from_str::<ApiError>(&body) {
                    Ok(error) => Error::Api { status, error },
                    Err(_) => Error::Http { status, body },
                }
            }
            other => Error::Transport(other.to_string()),
        }
    }
}

/// Turn an AWS SDK error into ours, keeping the service's message.
pub(crate) fn aws<E, R>(e: aws_sdk_lambdamicrovms::error::SdkError<E, R>) -> Error
where
    E: std::error::Error + aws_sdk_lambdamicrovms::error::ProvideErrorMetadata + 'static,
    R: fmt::Debug,
{
    match &e {
        aws_sdk_lambdamicrovms::error::SdkError::ServiceError(service) => {
            let err = service.err();
            Error::Aws(format!(
                "{}: {}",
                err.code().unwrap_or("error"),
                err.message().unwrap_or("no message")
            ))
        }
        _ => Error::Aws(aws_sdk_lambdamicrovms::error::DisplayErrorContext(&e).to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::{Error as W, http};

    fn api(retryable: bool) -> Error {
        Error::Api {
            status: 409,
            error: ApiError {
                code: ErrorCode::TcpConnect,
                message: "nothing listens".into(),
                retryable,
            },
        }
    }

    #[test]
    fn errors_say_what_happened() {
        assert_eq!(
            api(false).to_string(),
            "E_TCP_CONNECT (409): nothing listens"
        );
        let long = Error::Http {
            status: 502,
            body: "x".repeat(400),
        };
        assert_eq!(long.to_string(), format!("HTTP 502: {}", "x".repeat(300)));
        assert_eq!(
            Error::Transport("reset".into()).to_string(),
            "connection failed: reset"
        );
        assert_eq!(Error::Aws("Denied: no".into()).to_string(), "Denied: no");
        assert_eq!(Error::Invalid("bad".into()).to_string(), "bad");
        let io: Error = std::io::Error::other("disk").into();
        assert_eq!(io.to_string(), "disk");
        assert!(matches!(io, Error::Io(_)));
        let proto = Error::Proto(ProtoMismatch {
            daemon: 9,
            supported: 1..=1,
        });
        assert!(proto.to_string().contains("speaks protocol 9"), "{proto}");
    }

    #[test]
    fn only_some_errors_are_worth_repeating() {
        assert!(api(true).retryable() && !api(false).retryable());
        for status in [429, 502, 503, 504] {
            assert!(
                Error::Http {
                    status,
                    body: String::new()
                }
                .retryable(),
                "{status}"
            );
        }
        for status in [400, 403, 404, 500, 501] {
            assert!(
                !Error::Http {
                    status,
                    body: String::new()
                }
                .retryable(),
                "{status}"
            );
        }
        assert!(Error::Transport(String::new()).retryable());
        for e in [Error::Aws(String::new()), Error::Invalid(String::new())] {
            assert!(!e.retryable());
        }
    }

    #[test]
    fn only_a_daemon_answer_has_a_code() {
        assert_eq!(api(false).code(), Some(ErrorCode::TcpConnect));
        assert_eq!(Error::Invalid(String::new()).code(), None);
    }

    fn refused(status: u16, body: &str) -> Error {
        let response = http::Response::builder()
            .status(status)
            .body(Some(body.as_bytes().to_vec()))
            .unwrap();
        W::Http(Box::new(response)).into()
    }

    #[test]
    fn a_refused_websocket_open_carries_the_daemons_error_or_the_raw_answer() {
        let e = refused(
            502,
            r#"{"code":"E_TCP_CONNECT","message":"no listener","retryable":true}"#,
        );
        assert_eq!(e.code(), Some(ErrorCode::TcpConnect));
        assert!(matches!(e, Error::Api { status: 502, .. }), "{e}");
        let e = refused(503, "Service Unavailable");
        assert!(matches!(&e, Error::Http { status: 503, body } if body == "Service Unavailable"));
        let empty: Error = W::Http(Box::new(
            http::Response::builder().status(403).body(None).unwrap(),
        ))
        .into();
        assert!(matches!(&empty, Error::Http { status: 403, body } if body.is_empty()));
        let other: Error = W::ConnectionClosed.into();
        assert!(matches!(other, Error::Transport(_)), "{other}");
    }

    #[test]
    fn an_sdk_failure_without_a_service_answer_is_described_in_full() {
        use aws_sdk_lambdamicrovms::error::SdkError;
        use aws_sdk_lambdamicrovms::operation::get_microvm::GetMicrovmError;
        let e: SdkError<GetMicrovmError, ()> = SdkError::construction_failure("no identifier");
        let e = aws(e);
        assert!(
            matches!(&e, Error::Aws(m) if m.contains("no identifier")),
            "{e}"
        );
    }

    #[tokio::test]
    async fn a_failed_request_is_a_transport_error() {
        let e: Error = reqwest::Client::new()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .unwrap_err()
            .into();
        assert!(matches!(e, Error::Transport(_)) && e.retryable(), "{e}");
    }
}
