//! `lambox-init git-credential`: git's credential helper in a session
//! (`docs/design/CREDENTIAL-BROKER.md` §4.2).
//!
//! The daemon configures git, through the environment of each exec in a session with `git`,
//! to run this helper for the session's hosts. git sends `get` with `protocol`, `host` and
//! `path` on stdin; the helper asks the broker on the loopback credentials port, with the
//! session's token, and prints `username` and `password`. The broker checks the token, that the
//! caller is a process of the session, and that the repository is one of the session's.
//!
//! `store` and `erase` do nothing: the broker caches and renews, and a credential git rejects
//! is not one the helper can fix.

use std::collections::BTreeMap;
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// The first argument that turns `lambox-init` into git's credential helper.
pub const HELPER_ARG: &str = "git-credential";
/// The broker's base URL, `http://127.0.0.1:<port>`.
pub const URL_ENV: &str = "LAMBOX_CREDS_URL";
/// The session's token file.
pub const TOKEN_FILE_ENV: &str = "LAMBOX_CREDS_TOKEN_FILE";
const TIMEOUT: Duration = Duration::from_secs(60);

/// Point git at this helper for each of the session's hosts, with `GIT_CONFIG_*` entries
/// after any the request set. The empty value first drops helpers configured elsewhere, so git
/// asks no other helper (or a person) for these hosts. `useHttpPath` makes git send the
/// repository's path, which the broker checks.
pub fn configure(env: &mut BTreeMap<String, String>, helper: &Path, hosts: &[String]) {
    let mut n: usize = env
        .get("GIT_CONFIG_COUNT")
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let command = format!("{} {HELPER_ARG}", helper.display());
    for host in hosts {
        let scope = format!("credential.https://{host}");
        for (key, value) in [
            (format!("{scope}.helper"), String::new()),
            (format!("{scope}.helper"), command.clone()),
            (format!("{scope}.useHttpPath"), "true".to_string()),
        ] {
            env.insert(format!("GIT_CONFIG_KEY_{n}"), key);
            env.insert(format!("GIT_CONFIG_VALUE_{n}"), value);
            n += 1;
        }
    }
    env.insert("GIT_CONFIG_COUNT".into(), n.to_string());
}

/// Parse git's `key=value` lines, up to a blank line or the end.
fn read_request(input: impl BufRead) -> std::io::Result<BTreeMap<String, String>> {
    let mut fields = BTreeMap::new();
    for line in input.lines() {
        let line = line?;
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once('=') {
            fields.insert(k.to_string(), v.to_string());
        }
    }
    Ok(fields)
}

fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// `127.0.0.1:<port>` from `http://127.0.0.1:<port>`; the broker is loopback only.
fn address_of(url: &str) -> Result<&str, String> {
    url.strip_prefix("http://")
        .map(|rest| rest.trim_end_matches('/'))
        .filter(|addr| addr.starts_with("127.0.0.1:"))
        .ok_or_else(|| format!("{URL_ENV}={url:?} is not http://127.0.0.1:<port>"))
}

/// The status and body of a response.
fn parse_response(raw: &[u8]) -> Result<(u16, &[u8]), String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("the broker's answer has no header end")?;
    let head =
        std::str::from_utf8(&raw[..split]).map_err(|_| "the broker's headers are not text")?;
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or("the broker's answer has no status")?;
    if head
        .lines()
        .any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:"))
    {
        return Err("the broker's answer is chunked".into());
    }
    Ok((status, &raw[split + 4..]))
}

/// What git should print: `username`, `password` and, for git 2.41 and later, the expiry.
fn answer(body: &[u8]) -> Result<String, String> {
    let cred: crate::broker::GitCredential = serde_json::from_slice(body)
        .map_err(|e| format!("the broker's answer is not a credential: {e}"))?;
    if [&cred.username, &cred.password]
        .iter()
        .any(|v| v.contains('\n') || v.contains('\0'))
    {
        return Err("the credential has a newline or NUL in it".into());
    }
    let mut out = format!("username={}\npassword={}\n", cred.username, cred.password);
    if let Some(secs) = crate::broker::parse_time(&cred.expires_at)
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
    {
        out.push_str(&format!("password_expiry_utc={}\n", secs.as_secs()));
    }
    Ok(out)
}

fn get(fields: &BTreeMap<String, String>) -> Result<Option<String>, String> {
    // The broker vends HTTPS tokens only; leave other protocols to git.
    if fields.get("protocol").map(String::as_str) != Some("https") {
        return Ok(None);
    }
    let Some(host) = fields.get("host") else {
        return Ok(None);
    };
    let url = std::env::var(URL_ENV)
        .map_err(|_| format!("{URL_ENV} is not set: not in a session with git"))?;
    let address = address_of(&url)?;
    let token_file =
        std::env::var(TOKEN_FILE_ENV).map_err(|_| format!("{TOKEN_FILE_ENV} is not set"))?;
    let token = std::fs::read_to_string(&token_file)
        .map_err(|e| format!("cannot read {token_file}: {e}"))?;
    let mut target = format!("{}?host={}", crate::broker::GIT_PATH, percent_encode(host));
    if let Some(path) = fields.get("path") {
        target.push_str(&format!("&path={}", percent_encode(path)));
    }
    let mut stream = std::net::TcpStream::connect(address)
        .map_err(|e| format!("cannot reach the broker at {address}: {e}"))?;
    stream
        .set_read_timeout(Some(TIMEOUT))
        .map_err(|e| e.to_string())?;
    write!(
        stream,
        "GET {target} HTTP/1.1\r\nHost: {address}\r\nAuthorization: {}\r\nConnection: close\r\n\r\n",
        token.trim()
    )
    .map_err(|e| format!("cannot ask the broker: {e}"))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("no answer from the broker: {e}"))?;
    let (status, body) = parse_response(&raw)?;
    if status != 200 {
        let message = serde_json::from_slice::<serde_json::Value>(body)
            .ok()
            .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(String::from))
            .unwrap_or_else(|| String::from_utf8_lossy(body).into_owned());
        return Err(format!("the broker refused ({status}): {message}"));
    }
    answer(body).map(Some)
}

/// The helper's entry point: `lambox-init git-credential <get|store|erase>`.
pub fn main(args: &[String]) -> i32 {
    let fields = match read_request(std::io::stdin().lock()) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("lambox-init git-credential: cannot read git's request: {e}");
            return 1;
        }
    };
    match args.first().map(String::as_str) {
        Some("get") => match get(&fields) {
            Ok(Some(out)) => {
                print!("{out}");
                0
            }
            Ok(None) => 0,
            Err(e) => {
                eprintln!("lambox-init git-credential: {e}");
                1
            }
        },
        Some("store" | "erase") => 0,
        _ => {
            eprintln!("usage: lambox-init git-credential <get|store|erase>");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_is_configured_after_the_requests_own_entries() {
        let mut env = BTreeMap::from([
            ("GIT_CONFIG_COUNT".to_string(), "1".to_string()),
            ("GIT_CONFIG_KEY_0".to_string(), "user.name".to_string()),
            ("GIT_CONFIG_VALUE_0".to_string(), "agent".to_string()),
        ]);
        configure(
            &mut env,
            Path::new("/usr/local/bin/lambox-init"),
            &["github.com".into()],
        );
        assert_eq!(env["GIT_CONFIG_COUNT"], "4");
        assert_eq!(env["GIT_CONFIG_KEY_0"], "user.name");
        assert_eq!(
            env["GIT_CONFIG_KEY_1"],
            "credential.https://github.com.helper"
        );
        assert_eq!(env["GIT_CONFIG_VALUE_1"], "");
        assert_eq!(
            env["GIT_CONFIG_VALUE_2"],
            "/usr/local/bin/lambox-init git-credential"
        );
        assert_eq!(
            env["GIT_CONFIG_KEY_3"],
            "credential.https://github.com.useHttpPath"
        );
    }

    #[test]
    fn git_requests_parse_to_the_blank_line() {
        let input = b"protocol=https\nhost=github.com\npath=org/app.git\n\nignored=1\n";
        let fields = read_request(&input[..]).unwrap();
        assert_eq!(fields.len(), 3);
        assert_eq!(fields["path"], "org/app.git");
    }

    #[test]
    fn only_https_is_brokered() {
        let fields = BTreeMap::from([
            ("protocol".to_string(), "ssh".to_string()),
            ("host".to_string(), "github.com".to_string()),
        ]);
        assert_eq!(get(&fields), Ok(None));
    }

    #[test]
    fn query_values_are_encoded() {
        assert_eq!(percent_encode("org/app.git"), "org%2Fapp.git");
        assert_eq!(percent_encode("a&b=c d"), "a%26b%3Dc%20d");
    }

    #[test]
    fn the_broker_must_be_loopback() {
        assert_eq!(address_of("http://127.0.0.1:9180"), Ok("127.0.0.1:9180"));
        assert!(address_of("http://169.254.169.254:80").is_err());
        assert!(address_of("https://127.0.0.1:9180").is_err());
    }

    #[test]
    fn answers_print_for_git() {
        let raw = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\r\n{\"username\":\"x-access-token\",\"password\":\"ghs_1\",\"expires_at\":\"2026-12-10T18:00:00Z\"}";
        let (status, body) = parse_response(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(
            answer(body).unwrap(),
            "username=x-access-token\npassword=ghs_1\npassword_expiry_utc=1796925600\n"
        );
        let bad =
            br#"{"username":"u","password":"p\nhost=evil","expires_at":"2026-12-10T18:00:00Z"}"#;
        assert!(answer(bad).is_err());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\n").is_err());
    }
}
