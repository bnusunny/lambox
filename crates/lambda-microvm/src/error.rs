//! One error type for the SDK.

use std::fmt;

use lambda_microvm_proto::{ApiError, ErrorCode};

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
