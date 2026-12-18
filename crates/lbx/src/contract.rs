//! The error contract: how a failure becomes a code, an exit status and a message an agent
//! can act on. Documented in `docs/book/src/reference/exit-codes.md`.
//!
//! `lbx exec` and `lbx agent run` pass the remote command's own exit status through, so a
//! status from this table and a remote status can look alike. With `--json`, a failure of
//! `lbx` itself always comes with the error object on stderr, and `exec`'s `exit` event says
//! what the remote command did.

use lambox::Error;
use lambox::error::AwsKind;
use lambox::proto::ErrorCode;
use serde_json::{Value, json};

/// Exit statuses of `lbx` itself.
pub mod exit {
    /// Any failure without a more specific status below.
    pub const FAILURE: u8 = 1;
    /// The command line or a setting is wrong.
    pub const USAGE: u8 = 2;
    /// AWS credentials are missing, expired or invalid.
    pub const CREDENTIALS: u8 = 3;
    /// The caller may not do this.
    pub const ACCESS_DENIED: u8 = 4;
    /// The service is limiting the request rate.
    pub const THROTTLED: u8 = 5;
    /// The VM, image, version or path does not exist.
    pub const NOT_FOUND: u8 = 6;
    /// A wait ran out of time.
    pub const TIMEOUT: u8 = 7;
    /// The platform or the VM's daemon failed, or could not be reached.
    pub const PLATFORM: u8 = 8;
}

/// Every exit status of `lbx` itself, with the name and meaning `lbx schema` prints. The
/// `--help` footer and the exit-codes page say the same; a test compares the footer.
pub const EXIT_TABLE: [(u8, &str, &str); 9] = [
    (0, "SUCCESS", "success"),
    (
        exit::FAILURE,
        "FAILURE",
        "failure with no more specific code",
    ),
    (
        exit::USAGE,
        "USAGE",
        "the command line or a setting is wrong",
    ),
    (
        exit::CREDENTIALS,
        "CREDENTIALS",
        "AWS credentials missing, expired or invalid",
    ),
    (exit::ACCESS_DENIED, "ACCESS_DENIED", "access denied"),
    (
        exit::THROTTLED,
        "THROTTLED",
        "throttled: wait and run it again",
    ),
    (
        exit::NOT_FOUND,
        "NOT_FOUND",
        "the VM, image, version or path does not exist",
    ),
    (exit::TIMEOUT, "TIMEOUT", "timed out waiting for a state"),
    (
        exit::PLATFORM,
        "PLATFORM",
        "the platform or the VM's daemon failed or could not be reached",
    ),
];

/// What `lbx` reports about a failure.
#[derive(Debug, PartialEq, Eq)]
pub struct Failure {
    pub code: String,
    pub exit: u8,
    pub retryable: bool,
    pub hint: Option<&'static str>,
}

const HINT_NO_CREDENTIALS: &str = "Set AWS_PROFILE (or pass --profile), run `aws sso login`, or export AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY and AWS_SESSION_TOKEN.";
const HINT_BAD_CREDENTIALS: &str = "The AWS credentials are expired or invalid. Refresh them (for example `aws sso login`) and run the command again.";
const HINT_ACCESS_DENIED: &str = "The caller is not allowed to do this. The message names the action when the service gives it. `lbx run --execution-role` also needs iam:PassRole on the role.";
const HINT_THROTTLED: &str =
    "The service is limiting requests. Wait a few seconds and run the command again.";
const HINT_NOT_FOUND: &str = "Check the id or name, and that --region is the region it lives in.";
const HINT_TIMEOUT: &str = "The wait ran out of time. Check the state with `lbx get ID` or `lbx image get NAME`, then wait again.";
const HINT_PLATFORM: &str = "The platform or the VM failed, or could not be reached. Run the command again; if it keeps failing, check `lbx get ID` and `lbx health ID`.";
const HINT_USAGE: &str = "Run the command with --help for its arguments.";

fn from_api(code: ErrorCode) -> (u8, Option<&'static str>) {
    // No wildcard: a new daemon error code must be placed here.
    match code {
        ErrorCode::ForbiddenPeer | ErrorCode::FsDenied | ErrorCode::TcpPortDenied => {
            (exit::ACCESS_DENIED, None)
        }
        ErrorCode::FsNotFound | ErrorCode::ExecNotFound | ErrorCode::SessionNotFound => {
            (exit::NOT_FOUND, Some(HINT_NOT_FOUND))
        }
        ErrorCode::TcpLimit | ErrorCode::ExecLimit => (exit::THROTTLED, Some(HINT_THROTTLED)),
        ErrorCode::NotReady
        | ErrorCode::TcpConnect
        | ErrorCode::FsIo
        | ErrorCode::HomeFailed
        | ErrorCode::Internal => (exit::PLATFORM, Some(HINT_PLATFORM)),
        ErrorCode::BadRequest
        | ErrorCode::ExecConflict
        | ErrorCode::ExecStart
        | ErrorCode::ExecEvicted
        | ErrorCode::FsLimit
        | ErrorCode::FsInvalid
        | ErrorCode::SessionConflict
        | ErrorCode::HomeConflict
        | ErrorCode::SessionUnfenced => (exit::FAILURE, None),
    }
}

fn from_http(status: u16) -> (u8, Option<&'static str>) {
    match status {
        401 | 403 => (exit::ACCESS_DENIED, Some(HINT_ACCESS_DENIED)),
        404 => (exit::NOT_FOUND, Some(HINT_NOT_FOUND)),
        429 => (exit::THROTTLED, Some(HINT_THROTTLED)),
        500..=599 => (exit::PLATFORM, Some(HINT_PLATFORM)),
        _ => (exit::FAILURE, None),
    }
}

/// The code, exit status, retry advice and hint for `e`. `retryable` is the SDK's own
/// answer (`Error::retryable`), so the CLI and the SDKs never disagree.
pub fn classify(e: &Error) -> Failure {
    let (code, exit, hint) = match e {
        Error::Api { error, .. } => {
            let code = serde_json::to_value(error.code)
                .ok()
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_else(|| "E_API".into());
            let (exit, hint) = from_api(error.code);
            (code, exit, hint)
        }
        Error::Http { status, .. } => {
            let (exit, hint) = from_http(*status);
            ("E_HTTP".into(), exit, hint)
        }
        Error::Transport(_) => ("E_TRANSPORT".into(), exit::PLATFORM, Some(HINT_PLATFORM)),
        Error::Aws { kind, .. } => match kind {
            AwsKind::NoCredentials => (
                "E_NO_CREDENTIALS".into(),
                exit::CREDENTIALS,
                Some(HINT_NO_CREDENTIALS),
            ),
            AwsKind::BadCredentials => (
                "E_BAD_CREDENTIALS".into(),
                exit::CREDENTIALS,
                Some(HINT_BAD_CREDENTIALS),
            ),
            AwsKind::AccessDenied => (
                "E_ACCESS_DENIED".into(),
                exit::ACCESS_DENIED,
                Some(HINT_ACCESS_DENIED),
            ),
            AwsKind::Throttled => ("E_THROTTLED".into(), exit::THROTTLED, Some(HINT_THROTTLED)),
            AwsKind::NotFound => ("E_NOT_FOUND".into(), exit::NOT_FOUND, Some(HINT_NOT_FOUND)),
            AwsKind::Platform => ("E_PLATFORM".into(), exit::PLATFORM, Some(HINT_PLATFORM)),
            AwsKind::Other => ("E_AWS".into(), exit::FAILURE, None),
        },
        Error::Proto(_) => ("E_PROTOCOL".into(), exit::FAILURE, None),
        Error::Io(_) => ("E_IO".into(), exit::FAILURE, None),
        Error::Invalid(_) => ("E_INVALID".into(), exit::FAILURE, None),
        Error::Usage(_) => ("E_USAGE".into(), exit::USAGE, Some(HINT_USAGE)),
        Error::NotFound(_) => ("E_NOT_FOUND".into(), exit::NOT_FOUND, Some(HINT_NOT_FOUND)),
        Error::Timeout(_) => ("E_TIMEOUT".into(), exit::TIMEOUT, Some(HINT_TIMEOUT)),
    };
    Failure {
        code,
        exit,
        retryable: e.retryable(),
        hint,
    }
}

/// The failure of a command line clap refused.
pub fn usage() -> Failure {
    Failure {
        code: "E_USAGE".into(),
        exit: exit::USAGE,
        retryable: false,
        hint: Some(HINT_USAGE),
    }
}

impl Failure {
    /// The object written to stderr with `--json`.
    pub fn json(&self, message: &str) -> Value {
        json!({
            "event": "error",
            "code": self.code,
            "message": message,
            "retryable": self.retryable,
            "hint": self.hint,
            "exitCode": self.exit,
        })
    }

    /// The lines written to stderr without `--json`: the message, then the hint.
    pub fn text(&self, message: &str) -> String {
        match self.hint {
            Some(h) => format!("lbx: {message}\nlbx: hint: {h}"),
            None => format!("lbx: {message}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lambox::proto::ApiError;

    fn api(code: ErrorCode, retryable: bool) -> Error {
        Error::Api {
            status: 400,
            error: ApiError {
                code,
                message: "m".into(),
                retryable,
            },
        }
    }

    fn aws(kind: AwsKind) -> Error {
        Error::Aws {
            kind,
            message: "m".into(),
        }
    }

    #[test]
    fn the_help_footer_lists_every_exit_status() {
        for (code, _, meaning) in EXIT_TABLE {
            let prefix = format!("  {code}  ");
            assert!(
                crate::EXIT_CODES
                    .lines()
                    .any(|l| l.starts_with(&prefix) && l.contains(meaning)),
                "the footer has no line for {code}: {meaning}"
            );
        }
    }

    #[test]
    fn every_daemon_code_has_a_status() {
        use ErrorCode::*;
        let table = [
            (ForbiddenPeer, exit::ACCESS_DENIED),
            (FsDenied, exit::ACCESS_DENIED),
            (TcpPortDenied, exit::ACCESS_DENIED),
            (FsNotFound, exit::NOT_FOUND),
            (ExecNotFound, exit::NOT_FOUND),
            (SessionNotFound, exit::NOT_FOUND),
            (TcpLimit, exit::THROTTLED),
            (ExecLimit, exit::THROTTLED),
            (NotReady, exit::PLATFORM),
            (TcpConnect, exit::PLATFORM),
            (FsIo, exit::PLATFORM),
            (Internal, exit::PLATFORM),
            (BadRequest, exit::FAILURE),
            (ExecConflict, exit::FAILURE),
            (ExecStart, exit::FAILURE),
            (ExecEvicted, exit::FAILURE),
            (FsLimit, exit::FAILURE),
            (FsInvalid, exit::FAILURE),
            (SessionConflict, exit::FAILURE),
            (SessionUnfenced, exit::FAILURE),
            (HomeConflict, exit::FAILURE),
            (HomeFailed, exit::PLATFORM),
        ];
        for (code, want) in table {
            let f = classify(&api(code, false));
            assert_eq!(f.exit, want, "{code:?}");
            assert_eq!(
                f.code,
                serde_json::to_value(code).unwrap().as_str().unwrap(),
                "the daemon's own code is kept"
            );
        }
    }

    #[test]
    fn retryable_is_what_the_sdk_says() {
        assert!(classify(&api(ErrorCode::TcpConnect, true)).retryable);
        assert!(!classify(&api(ErrorCode::TcpConnect, false)).retryable);
        for kind in [
            AwsKind::NoCredentials,
            AwsKind::BadCredentials,
            AwsKind::AccessDenied,
            AwsKind::NotFound,
            AwsKind::Other,
        ] {
            assert!(!classify(&aws(kind)).retryable, "{kind:?}");
        }
        for kind in [AwsKind::Throttled, AwsKind::Platform] {
            assert!(classify(&aws(kind)).retryable, "{kind:?}");
        }
        assert!(classify(&Error::Transport("x".into())).retryable);
        for e in [
            Error::Usage("x".into()),
            Error::NotFound("x".into()),
            Error::Timeout("x".into()),
            Error::Invalid("x".into()),
        ] {
            assert!(!classify(&e).retryable, "{e}");
        }
        for status in [429, 502, 503, 504] {
            let e = Error::Http {
                status,
                body: String::new(),
            };
            assert!(classify(&e).retryable, "{status}");
        }
    }

    #[test]
    fn each_failure_class_has_its_code_and_status() {
        let table: Vec<(Error, &str, u8)> = vec![
            (aws(AwsKind::NoCredentials), "E_NO_CREDENTIALS", 3),
            (aws(AwsKind::BadCredentials), "E_BAD_CREDENTIALS", 3),
            (aws(AwsKind::AccessDenied), "E_ACCESS_DENIED", 4),
            (aws(AwsKind::Throttled), "E_THROTTLED", 5),
            (aws(AwsKind::NotFound), "E_NOT_FOUND", 6),
            (aws(AwsKind::Platform), "E_PLATFORM", 8),
            (aws(AwsKind::Other), "E_AWS", 1),
            (Error::Usage("x".into()), "E_USAGE", 2),
            (Error::NotFound("x".into()), "E_NOT_FOUND", 6),
            (Error::Timeout("x".into()), "E_TIMEOUT", 7),
            (Error::Transport("x".into()), "E_TRANSPORT", 8),
            (Error::Invalid("x".into()), "E_INVALID", 1),
            (Error::Io(std::io::Error::other("x")), "E_IO", 1),
            (
                Error::Proto(lambox::ProtoMismatch {
                    daemon: 9,
                    supported: 1..=1,
                }),
                "E_PROTOCOL",
                1,
            ),
        ];
        for (e, code, status) in table {
            let f = classify(&e);
            assert_eq!((f.code.as_str(), f.exit), (code, status), "{e}");
        }
    }

    #[test]
    fn http_answers_map_by_status() {
        for (status, want) in [
            (401, exit::ACCESS_DENIED),
            (403, exit::ACCESS_DENIED),
            (404, exit::NOT_FOUND),
            (429, exit::THROTTLED),
            (500, exit::PLATFORM),
            (503, exit::PLATFORM),
            (400, exit::FAILURE),
            (409, exit::FAILURE),
        ] {
            let e = Error::Http {
                status,
                body: String::new(),
            };
            let f = classify(&e);
            assert_eq!((f.exit, f.code.as_str()), (want, "E_HTTP"), "{status}");
        }
    }

    #[test]
    fn the_error_object_has_the_documented_fields() {
        let f = classify(&aws(AwsKind::Throttled));
        let v = f.json("ThrottlingException: slow down");
        assert_eq!(
            v,
            json!({
                "event": "error",
                "code": "E_THROTTLED",
                "message": "ThrottlingException: slow down",
                "retryable": true,
                "hint": HINT_THROTTLED,
                "exitCode": 5,
            })
        );
        // No hint is null, not a missing key.
        let v = classify(&aws(AwsKind::Other)).json("m");
        assert!(v.as_object().unwrap().contains_key("hint") && v["hint"].is_null());
        assert_eq!(f.text("m"), format!("lbx: m\nlbx: hint: {HINT_THROTTLED}"));
        assert_eq!(classify(&aws(AwsKind::Other)).text("m"), "lbx: m");
    }

    const DOC: &str = include_str!("../../../docs/book/src/reference/exit-codes.md");

    #[test]
    fn the_documented_table_matches_the_code() {
        use ErrorCode::*;
        let daemon = [
            ForbiddenPeer,
            NotReady,
            BadRequest,
            ExecConflict,
            ExecStart,
            ExecNotFound,
            ExecEvicted,
            ExecLimit,
            FsLimit,
            FsNotFound,
            FsDenied,
            FsInvalid,
            FsIo,
            TcpConnect,
            TcpLimit,
            SessionNotFound,
            SessionConflict,
            SessionUnfenced,
            HomeConflict,
            HomeFailed,
            Internal,
        ];
        for code in daemon {
            let name = serde_json::to_value(code).unwrap();
            let (status, _) = from_api(code);
            let row = DOC
                .lines()
                .find(|l| l.contains(&format!("`{}`", name.as_str().unwrap())))
                .unwrap_or_else(|| panic!("{name} is not in the exit code table"));
            assert!(row.starts_with(&format!("| {status} |")), "{name}: {row}");
        }
        for (code, status) in [
            ("E_USAGE", 2),
            ("E_NO_CREDENTIALS", 3),
            ("E_BAD_CREDENTIALS", 3),
            ("E_ACCESS_DENIED", 4),
            ("E_THROTTLED", 5),
            ("E_NOT_FOUND", 6),
            ("E_TIMEOUT", 7),
            ("E_PLATFORM", 8),
            ("E_TRANSPORT", 8),
            ("E_AWS", 1),
            ("E_INVALID", 1),
            ("E_IO", 1),
            ("E_PROTOCOL", 1),
        ] {
            let row = DOC
                .lines()
                .find(|l| l.contains(&format!("`{code}`")))
                .unwrap_or_else(|| panic!("{code} is not in the exit code table"));
            assert!(row.starts_with(&format!("| {status} |")), "{code}: {row}");
        }
        for (n, name) in [
            (exit::FAILURE, "1"),
            (exit::USAGE, "2"),
            (exit::CREDENTIALS, "3"),
            (exit::ACCESS_DENIED, "4"),
            (exit::THROTTLED, "5"),
            (exit::NOT_FOUND, "6"),
            (exit::TIMEOUT, "7"),
            (exit::PLATFORM, "8"),
        ] {
            assert_eq!(n.to_string(), name);
            assert!(DOC.contains(&format!("| {name} |")));
        }
    }

    #[test]
    fn a_usage_failure_exits_2() {
        let f = usage();
        assert_eq!(
            (f.exit, f.code.as_str(), f.retryable),
            (2, "E_USAGE", false)
        );
    }
}
