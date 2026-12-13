//! Exec: running a command in the guest on a client's behalf (protocol draft, section 6).
//!
//! Each exec is its own process group, started from an empty environment, with stdout and
//! stderr kept in a bounded ring per channel so a client can reconnect and resume from the
//! last byte it saw. The daemon enforces the timeout itself, so a client that disappears
//! never leaves an unbounded process. Finished execs are kept until acknowledged or until
//! the retention window passes.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use lambox_proto::{
    ErrorCode, ExecInfo, ExecList, ExecResult, ExecResultKind, ExecSignalRequest, ExecStartRequest,
    ExecState,
};
use rustix::process::{Pid, Signal, kill_process_group};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::sync::{Mutex as AsyncMutex, oneshot, watch};

use crate::config::ENV_PREFIX;
use crate::reaper::{ExitInfo, Reaper};
use crate::ring::Ring;
use crate::state::Shared;
use crate::{api_error, users};

/// Finished, unacknowledged execs kept at most.
pub const RETAIN_MAX: usize = 64;
/// How long a finished, unacknowledged exec is kept.
pub const RETAIN_FOR: Duration = Duration::from_secs(600);
/// Evicted ids remembered, so a late `GET` says evicted rather than unknown.
const EVICTED_MEMORY: usize = 1024;
/// Grace between TERM and KILL when the request names none.
const DEFAULT_KILL_GRACE: Duration = Duration::from_secs(5);
/// After the process exits, how long to wait for its pipes to drain. A background child that
/// keeps the pipe open would otherwise hold the result back forever.
const DRAIN_AFTER_EXIT: Duration = Duration::from_secs(2);
/// Largest output frame on the stream.
const FRAME_MAX: usize = 64 * 1024;
/// Used when the exec's environment has no `PATH`, so bare program names resolve.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

pub const CH_STDOUT: u8 = 0x01;
pub const CH_STDERR: u8 = 0x02;
pub const CH_EVENT: u8 = 0x03;
pub const CH_STDIN: u8 = 0x04;
pub const CH_CONTROL: u8 = 0x05;

const SIGNALS: &[(&str, Signal)] = &[
    ("HUP", Signal::HUP),
    ("INT", Signal::INT),
    ("QUIT", Signal::QUIT),
    ("KILL", Signal::KILL),
    ("USR1", Signal::USR1),
    ("USR2", Signal::USR2),
    ("TERM", Signal::TERM),
    ("CONT", Signal::CONT),
    ("STOP", Signal::STOP),
    ("WINCH", Signal::WINCH),
];

/// Signals a client may send, by name.
pub fn parse_signal(name: &str) -> Option<Signal> {
    let name = name.strip_prefix("SIG").unwrap_or(name);
    SIGNALS.iter().find(|(n, _)| *n == name).map(|(_, s)| *s)
}

/// Name of a signal number for results, without the `SIG` prefix.
pub fn signal_name(raw: i32) -> String {
    const MORE: &[(&str, i32)] = &[
        ("ILL", 4),
        ("TRAP", 5),
        ("ABRT", 6),
        ("BUS", 7),
        ("FPE", 8),
        ("SEGV", 11),
        ("PIPE", 13),
        ("ALRM", 14),
    ];
    SIGNALS
        .iter()
        .map(|(n, s)| (*n, s.as_raw()))
        .chain(MORE.iter().copied())
        .find(|(_, r)| *r == raw)
        .map_or_else(|| raw.to_string(), |(n, _)| n.to_string())
}

/// UTC time as RFC 3339, to the second.
pub fn rfc3339(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

// ---------------------------------------------------------------------------------- exec

struct Inner {
    stdout: Ring,
    stderr: Ring,
    exited: Option<ExitInfo>,
    /// Why the daemon ended it, when it did.
    forced: Option<ExecResultKind>,
    result: Option<ExecResult>,
    finished_at: Option<Instant>,
}

pub struct Exec {
    pub id: String,
    request: ExecStartRequest,
    started_at: String,
    pgid: i32,
    grace: Duration,
    inner: Mutex<Inner>,
    /// Bumped on every change, so streams wake up.
    version: watch::Sender<u64>,
    stdin: AsyncMutex<Option<pipe::Sender>>,
}

impl Exec {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("exec lock")
    }

    fn bump(&self) {
        self.version.send_modify(|v| *v += 1);
    }

    pub fn is_finished(&self) -> bool {
        self.lock().result.is_some()
    }

    pub fn info(&self, with_argv: bool) -> ExecInfo {
        let inner = self.lock();
        ExecInfo {
            id: self.id.clone(),
            state: if inner.result.is_some() {
                ExecState::Exited
            } else {
                ExecState::Running
            },
            started_at: Some(self.started_at.clone()),
            result: inner.result.clone(),
            argv: if with_argv {
                self.request.argv.clone()
            } else {
                Vec::new()
            },
        }
    }

    /// Send `signal` to the process group, unless the exec has finished (its pgid may since
    /// have been reused).
    fn signal(&self, signal: Signal) -> bool {
        if self.lock().exited.is_some() {
            return false;
        }
        if let Some(pid) = Pid::from_raw(self.pgid) {
            let _ = kill_process_group(pid, signal);
        }
        true
    }

    /// TERM, then KILL after the grace period, recording why.
    async fn stop(self: Arc<Self>, why: ExecResultKind) {
        {
            let mut inner = self.lock();
            if inner.exited.is_some() {
                return;
            }
            inner.forced.get_or_insert(why);
        }
        self.signal(Signal::TERM);
        let deadline = Instant::now() + self.grace;
        while Instant::now() < deadline {
            if self.lock().exited.is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.signal(Signal::KILL);
    }

    async fn write_stdin(&self, data: &[u8]) {
        let mut stdin = self.stdin.lock().await;
        if let Some(pipe) = stdin.as_mut()
            && pipe.write_all(data).await.is_err()
        {
            *stdin = None;
        }
    }

    async fn close_stdin(&self) {
        *self.stdin.lock().await = None;
    }
}

async fn pump(exec: Arc<Exec>, mut from: pipe::Receiver, channel: u8) {
    let mut buf = vec![0u8; FRAME_MAX];
    loop {
        match from.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                {
                    let mut inner = exec.lock();
                    let ring = if channel == CH_STDOUT {
                        &mut inner.stdout
                    } else {
                        &mut inner.stderr
                    };
                    ring.push(&buf[..n]);
                }
                exec.bump();
            }
        }
    }
}

async fn supervise(
    exec: Arc<Exec>,
    exit: oneshot::Receiver<ExitInfo>,
    pumps: Vec<tokio::task::JoinHandle<()>>,
) {
    let info = exit.await.unwrap_or(ExitInfo {
        code: None,
        signal: None,
    });
    exec.lock().exited = Some(info);
    exec.bump();
    for mut pump in pumps {
        if tokio::time::timeout(DRAIN_AFTER_EXIT, &mut pump)
            .await
            .is_err()
        {
            pump.abort();
        }
    }
    exec.close_stdin().await;
    {
        let mut inner = exec.lock();
        let kind = inner.forced.unwrap_or(if info.signal.is_some() {
            ExecResultKind::Signaled
        } else {
            ExecResultKind::Exited
        });
        inner.result = Some(ExecResult {
            kind,
            code: info.code,
            signal: info.signal.map(signal_name),
            stdout_bytes: inner.stdout.end(),
            stderr_bytes: inner.stderr.end(),
            truncated: inner.stdout.truncated() || inner.stderr.truncated(),
        });
        inner.finished_at = Some(Instant::now());
    }
    exec.bump();
}

// ------------------------------------------------------------------------------ registry

#[derive(Default)]
struct Table {
    execs: HashMap<String, Arc<Exec>>,
    evicted: VecDeque<String>,
}

pub struct Registry {
    table: Mutex<Table>,
    /// The daemon's environment at start, without its own settings: what
    /// `inherit_image_env` adds.
    image_env: BTreeMap<String, String>,
}

pub enum Lookup {
    Found(Arc<Exec>),
    Evicted,
    Missing,
}

pub struct Failure(
    pub(crate) StatusCode,
    pub(crate) ErrorCode,
    pub(crate) String,
    pub(crate) bool,
);

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        api_error(self.0, self.1, &self.2, self.3)
    }
}

fn bad(code: ErrorCode, message: impl Into<String>) -> Failure {
    Failure(StatusCode::BAD_REQUEST, code, message.into(), false)
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    pub fn new() -> Self {
        let image_env = std::env::vars()
            .filter(|(k, _)| !k.starts_with(ENV_PREFIX))
            .collect();
        Self {
            table: Mutex::new(Table::default()),
            image_env,
        }
    }

    fn table(&self) -> std::sync::MutexGuard<'_, Table> {
        let mut table = self.table.lock().expect("exec table lock");
        evict(&mut table);
        table
    }

    pub fn get(&self, id: &str) -> Lookup {
        let table = self.table();
        match table.execs.get(id) {
            Some(exec) => Lookup::Found(exec.clone()),
            None if table.evicted.iter().any(|e| e == id) => Lookup::Evicted,
            None => Lookup::Missing,
        }
    }

    pub fn list(&self) -> Vec<ExecInfo> {
        let mut infos: Vec<ExecInfo> = self.table().execs.values().map(|e| e.info(true)).collect();
        infos.sort_by(|a, b| a.started_at.cmp(&b.started_at).then(a.id.cmp(&b.id)));
        infos
    }

    pub fn running(&self) -> usize {
        self.table()
            .execs
            .values()
            .filter(|e| !e.is_finished())
            .count()
    }

    /// Remove a finished exec. `Err` names why not.
    pub fn ack(&self, id: &str) -> Result<(), Failure> {
        let mut table = self.table();
        match table.execs.get(id) {
            Some(exec) if exec.is_finished() => {
                table.execs.remove(id);
                Ok(())
            }
            Some(_) => Err(Failure(
                StatusCode::CONFLICT,
                ErrorCode::ExecConflict,
                "the exec is still running".into(),
                true,
            )),
            None => Err(not_found(table.evicted.iter().any(|e| e == id))),
        }
    }

    /// TERM every running exec's group. Used by the terminate hook.
    pub fn signal_all(&self, signal: Signal) {
        for exec in self.table().execs.values() {
            exec.signal(signal);
        }
    }

    /// Start an exec, or return the existing one for a repeated identical request.
    pub fn start(
        &self,
        shared: &Shared,
        request: ExecStartRequest,
    ) -> Result<(StatusCode, ExecInfo), Failure> {
        if !valid_id(&request.id) {
            return Err(bad(
                ErrorCode::BadRequest,
                "id must be 1 to 128 characters of A-Z, a-z, 0-9, '-', '_' or '.'",
            ));
        }
        if request.argv.is_empty() || request.argv[0].is_empty() {
            return Err(bad(ErrorCode::BadRequest, "argv must name a program"));
        }
        let exec_max = shared.config.exec_max;

        let mut table = self.table();
        if let Some(existing) = table.execs.get(&request.id) {
            return if existing.request == request {
                Ok((StatusCode::OK, existing.info(false)))
            } else {
                Err(Failure(
                    StatusCode::CONFLICT,
                    ErrorCode::ExecConflict,
                    "an exec with this id exists with a different request".into(),
                    false,
                ))
            };
        }
        if table.execs.values().filter(|e| !e.is_finished()).count() >= exec_max {
            return Err(Failure(
                StatusCode::TOO_MANY_REQUESTS,
                ErrorCode::ExecLimit,
                format!("{exec_max} execs are already running"),
                true,
            ));
        }

        let exec = self.spawn(shared, request)?;
        table.execs.insert(exec.id.clone(), exec.clone());
        table.evicted.retain(|e| e != &exec.id);
        Ok((StatusCode::CREATED, exec.info(false)))
    }

    fn spawn(&self, shared: &Shared, request: ExecStartRequest) -> Result<Arc<Exec>, Failure> {
        let start_error = |m: String| bad(ErrorCode::ExecStart, m);

        let mut env: BTreeMap<String, String> = BTreeMap::new();
        if request.inherit_image_env {
            env.extend(self.image_env.clone());
        }

        // A session decides the user, and the exec starts inside its cgroup (see `sessions`).
        let session = match &request.session {
            Some(id) => Some(
                shared
                    .sessions
                    .get(id)
                    .ok_or_else(crate::sessions::not_found)?,
            ),
            None => None,
        };

        // Who it runs as. Switching needs root; staying the daemon's own user does not.
        let own_uid = rustix::process::getuid().as_raw();
        let own_gid = rustix::process::getgid().as_raw();
        let mut ids: Option<(u32, u32)> = None;
        let mut home = None;
        let account = if let Some(session) = &session {
            if let Some(who) = &request.user {
                let asked = users::lookup_user(who).map_err(start_error)?;
                if asked.uid != session.account.uid {
                    return Err(start_error(format!(
                        "session {} runs as {}; leave user unset or name the same user",
                        session.id, session.account.name
                    )));
                }
            }
            Some(session.account.clone())
        } else if let Some(who) = request
            .user
            .clone()
            .or_else(|| shared.config.default_user.clone())
        {
            Some(users::lookup_user(&who).map_err(start_error)?)
        } else {
            None
        };
        if let Some(account) = account {
            if account.uid != own_uid {
                if own_uid != 0 {
                    return Err(start_error(format!(
                        "the daemon runs as uid {own_uid}, not root, so it cannot run as {:?}",
                        account.name
                    )));
                }
                ids = Some((account.uid, account.gid));
            }
            env.insert("HOME".into(), account.home.clone());
            env.insert("USER".into(), account.name.clone());
            env.insert("LOGNAME".into(), account.name.clone());
            home = Some(account.home);
        }
        let mut group = None;
        if let Some(name) = &request.group {
            let gid = users::lookup_group(name).map_err(start_error)?;
            if gid != own_gid {
                if own_uid != 0 {
                    return Err(start_error(format!(
                        "the daemon is not root, so it cannot run as group {name:?}"
                    )));
                }
                group = Some(gid);
            }
        }
        env.extend(request.env.clone());
        env.entry("PATH".into())
            .or_insert_with(|| DEFAULT_PATH.into());
        if let Some(session) = &session {
            env.insert("LAMBOX_SESSION".into(), session.id.clone());
            if let Some(token_file) = &session.token_file {
                // Where the session's helpers find the broker. No credential is ever in the
                // environment, and these are set by the daemon, not the request.
                env.insert(
                    crate::gitcred::URL_ENV.into(),
                    format!("http://127.0.0.1:{}", shared.config.creds_port),
                );
                env.insert(
                    crate::gitcred::TOKEN_FILE_ENV.into(),
                    token_file.display().to_string(),
                );
            }
            if !session.spec.git.is_empty() {
                let helper = std::env::current_exe()
                    .map_err(|e| start_error(format!("cannot find lambox-init itself: {e}")))?;
                let hosts: Vec<String> = session.spec.git.iter().map(|g| g.host.clone()).collect();
                crate::gitcred::configure(&mut env, &helper, &hosts);
            }
            if let Some(token_file) = session
                .token_file
                .as_ref()
                .filter(|_| session.spec.aws.is_some())
            {
                // Where AWS SDKs find the session's credentials.
                env.insert(
                    "AWS_CONTAINER_CREDENTIALS_FULL_URI".into(),
                    format!(
                        "http://127.0.0.1:{}{}",
                        shared.config.creds_port,
                        crate::broker::CREDS_PATH
                    ),
                );
                env.insert(
                    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE".into(),
                    token_file.display().to_string(),
                );
                for name in ["AWS_REGION", "AWS_DEFAULT_REGION"] {
                    if !env.contains_key(name)
                        && let Ok(region) = std::env::var("AWS_REGION")
                    {
                        env.insert(name.into(), region);
                    }
                }
            }
        }

        // A bare program name resolves with the exec's own PATH, not the daemon's.
        let program = if request.argv[0].contains('/') {
            std::path::PathBuf::from(&request.argv[0])
        } else {
            env["PATH"]
                .split(':')
                .filter(|dir| !dir.is_empty())
                .map(|dir| std::path::Path::new(dir).join(&request.argv[0]))
                .find(|p| p.is_file())
                .ok_or_else(|| start_error(format!("{:?} is not in PATH", request.argv[0])))?
        };
        let mut command = if let Some(session) = &session {
            // The helper joins the cgroup and drops to the user before the program runs.
            let (uid, gid) = ids.unwrap_or((session.account.uid, session.account.gid));
            let gid = group.unwrap_or(gid);
            let helper = std::env::current_exe()
                .map_err(|e| start_error(format!("cannot find lambox-init itself: {e}")))?;
            let mut c = Command::new(helper);
            c.args(crate::sessions::helper_args(
                &session.cgroup,
                uid,
                gid,
                &program,
                &request.argv,
            ));
            c
        } else {
            let mut c = Command::new(program);
            c.arg0(&request.argv[0]).args(&request.argv[1..]);
            if let Some((uid, gid)) = ids {
                // As root, std drops the supplementary groups before switching.
                c.uid(uid).gid(gid);
            }
            if let Some(gid) = group {
                c.gid(gid);
            }
            c
        };
        command.env_clear().envs(&env);

        let cwd = match &request.cwd {
            Some(dir) => {
                if !std::path::Path::new(dir).is_dir() {
                    return Err(start_error(format!("cwd {dir:?} is not a directory")));
                }
                dir.clone()
            }
            None => home
                .filter(|h| std::path::Path::new(h).is_dir())
                .unwrap_or_else(|| "/".into()),
        };
        command.current_dir(cwd);
        command
            .stdin(if request.stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);

        let mut child = command
            .spawn()
            .map_err(|e| start_error(format!("cannot start {:?}: {e}", request.argv[0])))?;
        let pid = child.id() as i32;
        let exit = Reaper::global().register(pid);
        let receiver =
            |fd: Option<OwnedFd>| fd.and_then(|fd| pipe::Receiver::from_owned_fd(fd).ok());
        let stdout = receiver(child.stdout.take().map(OwnedFd::from));
        let stderr = receiver(child.stderr.take().map(OwnedFd::from));
        let stdin = child
            .stdin
            .take()
            .and_then(|s| pipe::Sender::from_owned_fd(OwnedFd::from(s)).ok());
        // Dropping the handle neither kills nor waits: the reaper collects the status.
        drop(child);

        let ring = shared.config.exec_ring_bytes;
        let exec = Arc::new(Exec {
            id: request.id.clone(),
            started_at: rfc3339(SystemTime::now()),
            pgid: pid,
            grace: request
                .kill_grace_sec
                .map_or(DEFAULT_KILL_GRACE, |s| Duration::from_secs(u64::from(s))),
            inner: Mutex::new(Inner {
                stdout: Ring::new(ring),
                stderr: Ring::new(ring),
                exited: None,
                forced: None,
                result: None,
                finished_at: None,
            }),
            version: watch::channel(0).0,
            stdin: AsyncMutex::new(stdin),
            request,
        });
        let mut pumps = Vec::new();
        if let Some(out) = stdout {
            pumps.push(tokio::spawn(pump(exec.clone(), out, CH_STDOUT)));
        }
        if let Some(err) = stderr {
            pumps.push(tokio::spawn(pump(exec.clone(), err, CH_STDERR)));
        }
        tokio::spawn(supervise(exec.clone(), exit, pumps));
        if let Some(secs) = exec.request.timeout_sec {
            let exec = exec.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(u64::from(secs))).await;
                exec.stop(ExecResultKind::Timeout).await;
            });
        }
        Ok(exec)
    }
}

fn evict(table: &mut Table) {
    let now = Instant::now();
    let mut finished: Vec<(Instant, String)> = table
        .execs
        .values()
        .filter_map(|e| e.lock().finished_at.map(|t| (t, e.id.clone())))
        .collect();
    finished.sort();
    let excess = finished.len().saturating_sub(RETAIN_MAX);
    for (i, (at, id)) in finished.into_iter().enumerate() {
        if i < excess || now.duration_since(at) > RETAIN_FOR {
            table.execs.remove(&id);
            table.evicted.push_back(id);
        }
    }
    while table.evicted.len() > EVICTED_MEMORY {
        table.evicted.pop_front();
    }
}

fn not_found(evicted: bool) -> Failure {
    if evicted {
        Failure(
            StatusCode::NOT_FOUND,
            ErrorCode::ExecEvicted,
            "the exec finished and its output was released".into(),
            false,
        )
    } else {
        Failure(
            StatusCode::NOT_FOUND,
            ErrorCode::ExecNotFound,
            "no exec with that id".into(),
            false,
        )
    }
}

fn find(shared: &Shared, id: &str) -> Result<Arc<Exec>, Failure> {
    match shared.execs.get(id) {
        Lookup::Found(exec) => Ok(exec),
        Lookup::Evicted => Err(not_found(true)),
        Lookup::Missing => Err(not_found(false)),
    }
}

// -------------------------------------------------------------------------------- routes

/// Start an exec from a request: what both `POST /v1/exec` and a start frame do.
fn start_request(
    shared: &Shared,
    request: ExecStartRequest,
) -> Result<(StatusCode, ExecInfo), Failure> {
    if shared.lifecycle.lock().expect("lifecycle lock").suspended {
        return Err(Failure(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::NotReady,
            "the VM is suspending".into(),
            true,
        ));
    }
    shared.execs.start(shared, request)
}

pub async fn start(State(shared): State<Arc<Shared>>, body: Bytes) -> Response {
    let request: ExecStartRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return bad(ErrorCode::BadRequest, format!("not an exec request: {e}")).into_response();
        }
    };
    match start_request(&shared, request) {
        Ok((status, info)) => (status, Json(info)).into_response(),
        Err(f) => f.into_response(),
    }
}

pub async fn list(State(shared): State<Arc<Shared>>) -> Response {
    Json(ExecList {
        execs: shared.execs.list(),
    })
    .into_response()
}

pub async fn get(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Response {
    match find(&shared, &id) {
        Ok(exec) => Json(exec.info(false)).into_response(),
        Err(f) => f.into_response(),
    }
}

pub async fn signal(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let exec = match find(&shared, &id) {
        Ok(e) => e,
        Err(f) => return f.into_response(),
    };
    let Ok(request) = serde_json::from_slice::<ExecSignalRequest>(&body) else {
        return bad(ErrorCode::BadRequest, "expected {\"sig\":\"TERM\"}").into_response();
    };
    let Some(sig) = parse_signal(&request.sig) else {
        return bad(
            ErrorCode::BadRequest,
            format!("unsupported signal {:?}", request.sig),
        )
        .into_response();
    };
    if !exec.signal(sig) {
        return Failure(
            StatusCode::CONFLICT,
            ErrorCode::ExecConflict,
            "the exec has finished".into(),
            false,
        )
        .into_response();
    }
    Json(exec.info(false)).into_response()
}

pub async fn kill(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Response {
    let exec = match find(&shared, &id) {
        Ok(e) => e,
        Err(f) => return f.into_response(),
    };
    if exec.is_finished() {
        return Json(exec.info(false)).into_response();
    }
    tokio::spawn(exec.clone().stop(ExecResultKind::Killed));
    (StatusCode::ACCEPTED, Json(exec.info(false))).into_response()
}

pub async fn ack(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Response {
    match shared.execs.ack(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(f) => f.into_response(),
    }
}

#[derive(Deserialize, Default, Clone, Copy)]
pub struct Offsets {
    #[serde(default)]
    stdout: u64,
    #[serde(default)]
    stderr: u64,
}

#[derive(Deserialize, Default)]
pub struct StreamQuery {
    #[serde(default)]
    stdout: u64,
    #[serde(default)]
    stderr: u64,
    /// `start=1`: the socket starts the exec from its first frame (`EXEC-ONE-REQUEST.md`).
    #[serde(default)]
    start: Option<String>,
}

/// How long a `start=1` socket waits for its start frame.
const START_FRAME_WAIT: Duration = Duration::from_secs(10);
/// How long a `start=1` socket waits for the client's ack after the exit event.
const ACK_WAIT: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
struct StartFrame {
    op: String,
    request: ExecStartRequest,
}

pub async fn stream(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
    Query(query): Query<StreamQuery>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let offsets = Offsets {
        stdout: query.stdout,
        stderr: query.stderr,
    };
    if matches!(query.start.as_deref(), Some("1" | "true")) {
        return upgrade.on_upgrade(move |socket| start_stream(shared, id, socket, offsets));
    }
    match find(&shared, &id) {
        Ok(exec) => upgrade.on_upgrade(move |socket| run_stream(exec, socket, offsets, None)),
        Err(f) => f.into_response(),
    }
}

/// A `start=1` socket: read the start frame, start (or attach to) the exec under the same
/// rules as `POST /v1/exec`, then stream it and release it on the client's ack.
async fn start_stream(shared: Arc<Shared>, id: String, mut socket: WebSocket, offsets: Offsets) {
    let first = tokio::time::timeout(START_FRAME_WAIT, socket.recv()).await;
    let start = match first {
        Ok(Some(Ok(Message::Binary(b)))) if b.first() == Some(&CH_CONTROL) => {
            serde_json::from_slice::<StartFrame>(&b[1..])
                .ok()
                .filter(|s| s.op == "start")
        }
        _ => None,
    };
    let Some(start) = start else {
        let _ = socket
            .send(Message::Close(Some(CloseFrame {
                code: 1008,
                reason: "the first frame must be {\"op\":\"start\",\"request\":{...}}".into(),
            })))
            .await;
        return;
    };
    let started = if start.request.id == id {
        start_request(&shared, start.request).map(|_| ())
    } else {
        Err(bad(
            ErrorCode::BadRequest,
            "the start frame's id is not the path's id",
        ))
    };
    let exec = started.and_then(|()| find(&shared, &id));
    match exec {
        Ok(exec) => run_stream(exec, socket, offsets, Some(shared)).await,
        Err(Failure(status, code, message, retryable)) => {
            let event = serde_json::json!({
                "event": "error",
                "status": status.as_u16(),
                "error": {"code": code, "message": message, "retryable": retryable},
            });
            let _ = socket
                .send(frame(CH_EVENT, event.to_string().as_bytes()))
                .await;
            let _ = socket
                .send(Message::Close(Some(CloseFrame {
                    code: 1000,
                    reason: "".into(),
                })))
                .await;
        }
    }
}

fn frame(channel: u8, payload: &[u8]) -> Message {
    let mut bytes = Vec::with_capacity(payload.len() + 1);
    bytes.push(channel);
    bytes.extend_from_slice(payload);
    Message::Binary(bytes.into())
}

/// Everything new since `offsets` (at most one frame per channel), as frames, and the result
/// if the exec has finished. The caller sends the exit event only after a call that returned
/// no frames, which is what guarantees the client has every byte first.
fn collect(exec: &Exec, offsets: &mut Offsets) -> (Vec<Message>, Option<ExecResult>) {
    let inner = exec.lock();
    let mut frames = Vec::new();
    for (channel, ring, offset) in [
        (CH_STDOUT, &inner.stdout, &mut offsets.stdout),
        (CH_STDERR, &inner.stderr, &mut offsets.stderr),
    ] {
        let chunk = ring.read(*offset, FRAME_MAX);
        if let Some((from, to)) = chunk.gap {
            let event =
                serde_json::json!({"event": "gap", "channel": channel, "from": from, "to": to});
            frames.push(frame(CH_EVENT, event.to_string().as_bytes()));
        }
        *offset = chunk.offset + chunk.data.len() as u64;
        if !chunk.data.is_empty() {
            frames.push(frame(channel, &chunk.data));
        }
    }
    (frames, inner.result.clone())
}

#[derive(Deserialize)]
struct Control {
    op: String,
    #[serde(default)]
    sig: Option<String>,
}

/// Stream an exec's output from `offsets`. With `release` (a `start=1` socket), the client acks
/// over the socket: after the exit event the daemon waits up to `ACK_WAIT` for `{"op":"ack"}`,
/// releases the exec if it came, then closes. An ack sent before the exit applies at the exit.
async fn run_stream(
    exec: Arc<Exec>,
    socket: WebSocket,
    mut offsets: Offsets,
    release: Option<Arc<Shared>>,
) {
    let (mut tx, mut rx) = socket.split();
    let input_exec = exec.clone();
    let (ack_tx, mut ack_rx) = oneshot::channel::<()>();
    let mut input = tokio::spawn(async move {
        let mut ack_tx = Some(ack_tx);
        while let Some(Ok(message)) = rx.next().await {
            match message {
                Message::Binary(bytes) if !bytes.is_empty() => match bytes[0] {
                    CH_STDIN => input_exec.write_stdin(&bytes[1..]).await,
                    CH_CONTROL => match serde_json::from_slice::<Control>(&bytes[1..]) {
                        Ok(c) if c.op == "stdin_close" => input_exec.close_stdin().await,
                        Ok(c) if c.op == "signal" => {
                            if let Some(sig) = c.sig.as_deref().and_then(parse_signal) {
                                input_exec.signal(sig);
                            }
                        }
                        Ok(c) if c.op == "ack" => {
                            if let Some(tx) = ack_tx.take() {
                                let _ = tx.send(());
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                },
                Message::Close(_) => break,
                _ => {}
            }
        }
    });

    let mut changes = exec.version.subscribe();
    loop {
        changes.borrow_and_update();
        let (frames, result) = collect(&exec, &mut offsets);
        if !frames.is_empty() {
            for f in frames {
                if tx.send(f).await.is_err() {
                    input.abort();
                    return;
                }
            }
            // More may be buffered: read again before considering the exit.
            continue;
        }
        if let Some(result) = result {
            let event = serde_json::json!({"event": "exit", "result": result});
            let _ = tx.send(frame(CH_EVENT, event.to_string().as_bytes())).await;
            if let Some(shared) = &release {
                // Biased: a client that acks and closes at once ends `input` right after the
                // ack is sent, and the ack must win that race.
                let acked = tokio::select! {
                    biased;
                    got = &mut ack_rx => got.is_ok(),
                    _ = &mut input => false,
                    _ = tokio::time::sleep(ACK_WAIT) => false,
                };
                if acked {
                    let _ = shared.execs.ack(&exec.id);
                }
            }
            let _ = tx
                .send(Message::Close(Some(CloseFrame {
                    code: 1000,
                    reason: "".into(),
                })))
                .await;
            break;
        }
        tokio::select! {
            changed = changes.changed() => if changed.is_err() { break },
            _ = &mut input => break,
        }
    }
    input.abort();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signals_round_trip_by_name() {
        assert_eq!(parse_signal("TERM"), Some(Signal::TERM));
        assert_eq!(parse_signal("SIGKILL"), Some(Signal::KILL));
        assert_eq!(parse_signal("SEGV"), None);
        assert_eq!(signal_name(15), "TERM");
        assert_eq!(signal_name(9), "KILL");
        assert_eq!(signal_name(11), "SEGV");
        assert_eq!(signal_name(77), "77");
    }

    #[test]
    fn rfc3339_formats_known_instants() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(951_782_400)),
            "2000-02-29T00:00:00Z"
        );
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(1_796_880_264)),
            "2026-12-10T05:24:24Z"
        );
    }

    #[test]
    fn ids_are_restricted_to_a_safe_alphabet() {
        assert!(valid_id("01JX-abc_1.2"));
        assert!(!valid_id(""));
        assert!(!valid_id("a/b"));
        assert!(!valid_id(&"x".repeat(129)));
    }

    // ------------------------------------------------ session execs, without a cgroup behind

    use crate::sessions::fake;

    fn request(id: &str, session: Option<&str>, user: Option<&str>) -> ExecStartRequest {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "argv": ["true"],
            "session": session,
            "user": user,
        }))
        .unwrap()
    }

    fn refusal(result: Result<(StatusCode, ExecInfo), Failure>) -> Failure {
        match result {
            Err(f) => f,
            Ok(_) => panic!("the exec started"),
        }
    }

    #[tokio::test]
    async fn the_registry_counts_what_runs() {
        let shared = Shared::new(crate::config::Config::default());
        let registry = Registry::default();
        assert_eq!(registry.running(), 0);
        let long: ExecStartRequest =
            serde_json::from_value(serde_json::json!({"id": "l", "argv": ["sleep", "30"]}))
                .unwrap();
        let (status, _) = registry
            .start(&shared, long)
            .unwrap_or_else(|f| panic!("refused: {}", f.2));
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(registry.running(), 1);
        registry.signal_all(Signal::TERM);
        for _ in 0..100 {
            if registry.running() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(registry.running(), 0);
        assert!(matches!(registry.get("l"), Lookup::Found(_)));
        assert!(matches!(registry.get("x"), Lookup::Missing));
    }

    #[tokio::test]
    async fn a_session_exec_goes_through_the_helper_with_the_brokers_settings() {
        let shared = Shared::new(crate::config::Config::default());
        let uid = rustix::process::getuid().as_raw();
        let mut spec = fake::spec("agent");
        spec.aws = Some(lambox_proto::SessionAws {
            role_arn: "arn:aws:iam::1:role/r".into(),
            policy: None,
            duration_seconds: None,
        });
        spec.git = vec![lambox_proto::SessionGit {
            host: "github.com".into(),
            repositories: vec!["o/a".into()],
            permissions: Default::default(),
            vendor: "v".into(),
        }];
        shared.sessions.insert(fake::with_token_file(
            fake::session("brokered", spec, uid, Some("tok")),
            "/run/lambox/sessions/brokered.token",
        ));
        shared
            .sessions
            .insert(fake::session("plain", fake::spec("agent"), uid, None));
        // The helper is this test binary, which the cgroup path it is given does not suit; the
        // exec still starts, which is what the daemon decides.
        for (id, session) in [("a", "brokered"), ("b", "plain")] {
            let (status, info) = shared
                .execs
                .start(&shared, request(id, Some(session), None))
                .unwrap_or_else(|f| panic!("refused: {}", f.2));
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(info.id, id);
        }
        // Naming another user than the session's is refused.
        let f = refusal(
            shared
                .execs
                .start(&shared, request("c", Some("plain"), Some("root"))),
        );
        assert!(f.2.contains("runs as agent"), "{}", f.2);
        let f = refusal(
            shared
                .execs
                .start(&shared, request("d", Some("plain"), Some("no-such-user-x"))),
        );
        assert_eq!(f.1, ErrorCode::ExecStart);
        let f = refusal(
            shared
                .execs
                .start(&shared, request("e", Some("ghost"), None)),
        );
        assert_eq!(f.1, ErrorCode::SessionNotFound);
        shared.execs.signal_all(Signal::KILL);
    }

    #[tokio::test]
    async fn a_session_user_is_the_one_a_request_may_name() {
        let shared = Shared::new(crate::config::Config::default());
        let uid = rustix::process::getuid().as_raw();
        let Ok(me) = users::lookup_user(&uid.to_string()) else {
            return;
        };
        let mut session = fake::session("mine", fake::spec(&me.name), uid, None);
        session.account = me.clone();
        shared.sessions.insert(session);
        let (status, _) = shared
            .execs
            .start(&shared, request("same", Some("mine"), Some(&me.name)))
            .unwrap_or_else(|f| panic!("refused: {}", f.2));
        assert_eq!(status, StatusCode::CREATED);
        shared.execs.signal_all(Signal::KILL);
    }
}
