//! One error type for the SDK.

use std::fmt;

use lambox_proto::{ApiError, ErrorCode};

use crate::ProtoMismatch;

/// What an AWS control-plane failure was, from the service's error code or the way the call
/// failed. `lbx` turns it into an exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AwsKind {
    /// No credentials were found at all.
    NoCredentials,
    /// Credentials were found but are expired, invalid or could not be loaded.
    BadCredentials,
    /// The caller is not allowed to do this.
    AccessDenied,
    /// The service is limiting the request rate.
    Throttled,
    /// The named resource does not exist.
    NotFound,
    /// The service failed (HTTP 5xx).
    Platform,
    /// Anything else, for example a rejected parameter.
    Other,
}

impl AwsKind {
    /// The kind for an AWS error code, as `ErrorMetadata::code` reports it.
    pub fn from_code(code: &str) -> Self {
        match code {
            "AccessDeniedException" | "AccessDenied" | "UnauthorizedOperation" => {
                Self::AccessDenied
            }
            "ExpiredTokenException"
            | "ExpiredToken"
            | "UnrecognizedClientException"
            | "InvalidClientTokenId"
            | "InvalidSignatureException"
            | "SignatureDoesNotMatch"
            | "IncompleteSignature"
            | "MissingAuthenticationToken"
            | "InvalidAccessKeyId"
            | "InvalidToken" => Self::BadCredentials,
            "ThrottlingException"
            | "Throttling"
            | "ThrottledException"
            | "TooManyRequestsException"
            | "RequestLimitExceeded"
            | "SlowDown"
            | "RequestThrottled" => Self::Throttled,
            "ResourceNotFoundException"
            | "NotFoundException"
            | "NoSuchKey"
            | "NoSuchBucket"
            | "NoSuchEntity" => Self::NotFound,
            "InternalServerException"
            | "InternalFailure"
            | "InternalError"
            | "ServiceException"
            | "ServiceUnavailable"
            | "ServiceUnavailableException" => Self::Platform,
            _ => Self::Other,
        }
    }
}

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
    /// The AWS control plane refused or failed. `message` is the service's `Code: message`.
    Aws {
        kind: AwsKind,
        message: String,
    },
    Proto(ProtoMismatch),
    Io(std::io::Error),
    /// The VM, its token or a response was not what this client needs.
    Invalid(String),
    /// The caller's arguments or settings are wrong.
    Usage(String),
    /// A named image, version or VM does not exist.
    NotFound(String),
    /// A wait ran out of time.
    Timeout(String),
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
            // The AWS SDK has already retried these; the service may still recover.
            Error::Aws { kind, .. } => matches!(kind, AwsKind::Throttled | AwsKind::Platform),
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
            Error::Aws { message, .. } => write!(f, "{message}"),
            Error::Proto(e) => write!(f, "{e}"),
            Error::Io(e) => write!(f, "{e}"),
            Error::Invalid(m) | Error::Usage(m) | Error::NotFound(m) | Error::Timeout(m) => {
                write!(f, "{m}")
            }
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
    R: fmt::Debug + 'static,
{
    use aws_sdk_lambdamicrovms::error::SdkError;
    match &e {
        SdkError::ServiceError(service) => {
            let err = service.err();
            let code = err.code().unwrap_or("error");
            Error::Aws {
                kind: AwsKind::from_code(code),
                message: format!("{code}: {}", err.message().unwrap_or("no message")),
            }
        }
        SdkError::TimeoutError(_) => {
            Error::Transport(aws_sdk_lambdamicrovms::error::DisplayErrorContext(&e).to_string())
        }
        SdkError::DispatchFailure(failure) if failure.is_io() || failure.is_timeout() => {
            Error::Transport(aws_sdk_lambdamicrovms::error::DisplayErrorContext(&e).to_string())
        }
        _ => match credentials_failure(&e) {
            Some(failure) => failure,
            None => Error::Aws {
                kind: AwsKind::Other,
                message: aws_sdk_lambdamicrovms::error::DisplayErrorContext(&e).to_string(),
            },
        },
    }
}

/// `Some` when a credentials provider failure sits anywhere in the error's source chain.
/// The SDK's own text is a dump of every provider tried, so the message is short and the first
/// line of the provider's answer.
fn credentials_failure(e: &(dyn std::error::Error + 'static)) -> Option<Error> {
    use aws_credential_types::provider::error::CredentialsError;
    let mut cur = Some(e);
    while let Some(err) = cur {
        if let Some(c) = err.downcast_ref::<CredentialsError>() {
            let first = c.to_string();
            let first = first
                .lines()
                .next()
                .unwrap_or_default()
                .trim_end_matches(':');
            return Some(match c {
                CredentialsError::CredentialsNotLoaded(_) => Error::Aws {
                    kind: AwsKind::NoCredentials,
                    message: "no AWS credentials found".into(),
                },
                _ => Error::Aws {
                    kind: AwsKind::BadCredentials,
                    message: format!("AWS credentials could not be used: {first}"),
                },
            });
        }
        cur = err.source();
    }
    None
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
        assert_eq!(
            Error::Aws {
                kind: AwsKind::Other,
                message: "Denied: no".into()
            }
            .to_string(),
            "Denied: no"
        );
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
        for e in [
            Error::Aws {
                kind: AwsKind::AccessDenied,
                message: String::new(),
            },
            Error::Invalid(String::new()),
            Error::Usage(String::new()),
            Error::NotFound(String::new()),
            Error::Timeout(String::new()),
        ] {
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
            matches!(&e, Error::Aws { kind: AwsKind::Other, message } if message.contains("no identifier")),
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
