//! Sessions (`docs/design/CREDENTIAL-BROKER.md` §5): the unit a coding agent runs in.
//!
//! A session is a cgroup v2 directory, `/sys/fs/cgroup/lambox/<id>`, with a BPF fence attached
//! (`lambox-bpf`), and a non-root user. Execs that name the session start inside the cgroup and
//! as that user, so every process they start is fenced: the metadata service, where the VM's
//! execution-role credentials are, is refused, and with `egress: none` so is everything but
//! loopback. A process in the session cannot leave its cgroup or detach the programs: both need
//! privileges a non-root process does not have (measured, `PLATFORM-FINDINGS.md`).
//!
//! Fail closed: the daemon creates no session it cannot fence. Sessions need a root daemon, a
//! writable cgroup v2 hierarchy and the right to load BPF programs, which an image built with
//! `additionalOsCapabilities: ["ALL"]` has and the default image does not.
//!
//! An exec must be in its cgroup before its program runs, or it could open a connection in the
//! gap. So a session exec starts as `lambox-init __session-exec ...` (see [`session_exec`]): the
//! helper, still root and single-threaded, joins the cgroup, drops to the session's user and
//! `exec`s the program.

use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use lambox_proto::{Egress, ErrorCode, SessionInfo, SessionList, SessionSpec};

use crate::exec::{Failure, rfc3339, valid_id};
use crate::state::Shared;
use crate::users::{self, Account};

/// The first argument that turns `lambox-init` into the session-exec helper.
pub const HELPER_ARG: &str = "__session-exec";
/// Sessions at most.
pub const SESSIONS_MAX: usize = 64;
/// How long `DELETE` waits for a session's processes to end after `cgroup.kill`.
const KILL_WAIT: Duration = Duration::from_secs(5);

pub struct Session {
    pub id: String,
    pub spec: SessionSpec,
    pub account: Account,
    pub cgroup: PathBuf,
    created_at: String,
    /// The token for the credentials endpoint, when the session has `aws` or `git`.
    token: Option<String>,
    /// Where the token is, readable by the session's user only.
    pub token_file: Option<PathBuf>,
    /// With `egress: allow`, the session's resolver and allow-list map.
    egress: Option<crate::egress::Guard>,
}

impl Session {
    pub fn info(&self) -> SessionInfo {
        SessionInfo {
            id: self.id.clone(),
            user: self.account.name.clone(),
            uid: self.account.uid,
            egress: self.spec.egress,
            allow: self.spec.allow.clone(),
            cgroup: self.cgroup.display().to_string(),
            created_at: self.created_at.clone(),
            aws_role_arn: self.spec.aws.as_ref().map(|a| a.role_arn.clone()),
            git_hosts: self.spec.git.iter().map(|g| g.host.clone()).collect(),
        }
    }
}

pub struct Sessions {
    /// The cgroup v2 mount, `/sys/fs/cgroup`.
    root: PathBuf,
    table: Mutex<BTreeMap<String, Arc<Session>>>,
    support: OnceLock<Result<(), String>>,
    pub broker: crate::broker::Broker,
}

impl Default for Sessions {
    fn default() -> Self {
        Self::new(PathBuf::from("/sys/fs/cgroup"))
    }
}

fn fail(status: StatusCode, code: ErrorCode, message: impl Into<String>) -> Failure {
    Failure(status, code, message.into(), false)
}

fn unfenced(why: impl std::fmt::Display) -> Failure {
    fail(
        StatusCode::NOT_IMPLEMENTED,
        ErrorCode::SessionUnfenced,
        format!("this VM cannot fence a session: {why}"),
    )
}

pub fn not_found() -> Failure {
    fail(
        StatusCode::NOT_FOUND,
        ErrorCode::SessionNotFound,
        "no session with that id",
    )
}

impl Sessions {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            table: Mutex::new(BTreeMap::new()),
            support: OnceLock::new(),
            broker: crate::broker::Broker::default(),
        }
    }

    /// The session whose credentials token this is.
    pub fn by_token(&self, token: &str) -> Option<Arc<Session>> {
        self.table()
            .values()
            .find(|s| {
                s.token
                    .as_deref()
                    .is_some_and(|t| crate::broker::same_token(t, token))
            })
            .cloned()
    }

    fn table(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Arc<Session>>> {
        self.table.lock().expect("session table lock")
    }

    fn parent(&self) -> PathBuf {
        self.root.join("lambox")
    }

    /// Whether this VM can fence sessions. Checked once, on first use.
    pub fn support(&self) -> Result<(), String> {
        self.support
            .get_or_init(|| {
                if rustix::process::geteuid().as_raw() != 0 {
                    return Err("the daemon is not root".into());
                }
                if !self.root.join("cgroup.controllers").is_file() {
                    return Err(format!(
                        "no cgroup v2 hierarchy at {}",
                        self.root.display()
                    ));
                }
                match std::fs::create_dir(self.parent()) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        return Err(format!(
                            "cannot create {}: {e} (the image needs additionalOsCapabilities [\"ALL\"])",
                            self.parent().display()
                        ));
                    }
                }
                lambox_bpf::probe().map_err(|e| {
                    format!("cannot load BPF programs: {e} (the image needs additionalOsCapabilities [\"ALL\"])")
                })
            })
            .clone()
    }

    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        self.table().get(id).cloned()
    }

    pub fn list(&self) -> Vec<SessionInfo> {
        self.table().values().map(|s| s.info()).collect()
    }

    /// Create a session, or return the existing one for a repeated identical spec.
    /// `open_endpoint` opens the credentials endpoint; it runs only for a session with `aws`
    /// or `git`, after every check and before anything is created.
    pub fn put(
        &self,
        id: &str,
        spec: SessionSpec,
        open_endpoint: impl FnOnce() -> Result<(), String>,
    ) -> Result<(StatusCode, SessionInfo), Failure> {
        if !valid_id(id) {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
                "a session id is 1 to 128 characters of A-Z, a-z, 0-9, '-', '_' or '.'",
            ));
        }
        let account = users::lookup_user(&spec.user)
            .map_err(|e| fail(StatusCode::BAD_REQUEST, ErrorCode::BadRequest, e))?;
        if account.uid == 0 {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
                "a session cannot run as root: root could leave its cgroup and detach its fence",
            ));
        }
        if let Some(aws) = &spec.aws {
            crate::broker::validate(aws)
                .map_err(|e| fail(StatusCode::BAD_REQUEST, ErrorCode::BadRequest, e))?;
        }
        crate::broker::validate_git(&spec.git)
            .map_err(|e| fail(StatusCode::BAD_REQUEST, ErrorCode::BadRequest, e))?;
        let rules = crate::egress::rules_of(&spec)
            .map_err(|e| fail(StatusCode::BAD_REQUEST, ErrorCode::BadRequest, e))?;
        self.support().map_err(unfenced)?;
        let brokered = spec.aws.is_some() || !spec.git.is_empty();

        let mut table = self.table();
        if let Some(existing) = table.get(id) {
            return if existing.spec == spec {
                Ok((StatusCode::OK, existing.info()))
            } else {
                Err(fail(
                    StatusCode::CONFLICT,
                    ErrorCode::SessionConflict,
                    "a session with this id exists with a different spec",
                ))
            };
        }
        if table.len() >= SESSIONS_MAX {
            return Err(fail(
                StatusCode::CONFLICT,
                ErrorCode::SessionConflict,
                format!("{SESSIONS_MAX} sessions exist; delete one first"),
            ));
        }
        if brokered {
            open_endpoint().map_err(|e| {
                Failure(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ErrorCode::Internal,
                    format!("cannot open the credentials endpoint: {e}"),
                    false,
                )
            })?;
        }
        let cgroup = self.parent().join(id);
        // A directory left by an interrupted delete is reused only when it is empty.
        if cgroup.exists() && std::fs::remove_dir(&cgroup).is_err() {
            return Err(fail(
                StatusCode::CONFLICT,
                ErrorCode::SessionConflict,
                format!("{} exists and is not empty", cgroup.display()),
            ));
        }
        std::fs::create_dir(&cgroup)
            .map_err(|e| unfenced(format!("cannot create {}: {e}", cgroup.display())))?;
        let fenced = match spec.egress {
            Egress::Open => {
                lambox_bpf::attach(&cgroup, lambox_bpf::Fence::DenyMetadata).map(|()| None)
            }
            Egress::None => {
                lambox_bpf::attach(&cgroup, lambox_bpf::Fence::LoopbackOnly).map(|()| None)
            }
            Egress::Allow => match crate::egress::start(id, &rules) {
                Ok(guard) => {
                    lambox_bpf::attach_allow(&cgroup, guard.map(), guard.port).map(|()| Some(guard))
                }
                Err(e) => Err(std::io::Error::other(e)),
            },
        };
        let egress = match fenced {
            Ok(guard) => guard,
            Err(e) => {
                let _ = std::fs::remove_dir(&cgroup);
                return Err(unfenced(format!("cannot attach the fence: {e}")));
            }
        };
        let (token, token_file) = if brokered {
            let made = crate::broker::new_token().and_then(|token| {
                crate::broker::write_token(id, &token, account.uid, account.gid)
                    .map(|path| (token, path))
            });
            match made {
                Ok((token, path)) => (Some(token), Some(path)),
                Err(e) => {
                    let _ = std::fs::remove_dir(&cgroup);
                    return Err(Failure(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        ErrorCode::Internal,
                        format!("cannot write the session's credentials token: {e}"),
                        false,
                    ));
                }
            }
        } else {
            (None, None)
        };
        let session = Arc::new(Session {
            id: id.to_string(),
            spec,
            account,
            cgroup,
            created_at: rfc3339(SystemTime::now()),
            token,
            token_file,
            egress,
        });
        let info = session.info();
        table.insert(id.to_string(), session);
        eprintln!(
            "lambox-init: session {id} for {} ({:?} egress)",
            info.user, info.egress
        );
        Ok((StatusCode::CREATED, info))
    }

    /// End a session: kill every process in it, then remove its cgroup. Blocks for up to
    /// [`KILL_WAIT`].
    pub fn delete(&self, id: &str) -> Result<(), Failure> {
        let session = self.table().remove(id).ok_or_else(not_found)?;
        // The token stops working at once (it is no longer in the table); the file goes too.
        self.broker.forget(id);
        if let Some(guard) = &session.egress {
            guard.stop();
        }
        if let Some(path) = &session.token_file {
            let _ = std::fs::remove_file(path);
        }
        if let Err(e) = std::fs::write(session.cgroup.join("cgroup.kill"), "1") {
            return Err(Failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::Internal,
                format!("cannot kill the session's processes: {e}"),
                false,
            ));
        }
        let deadline = Instant::now() + KILL_WAIT;
        loop {
            let populated = std::fs::read_to_string(session.cgroup.join("cgroup.events"))
                .map(|events| events.lines().any(|l| l == "populated 1"))
                .unwrap_or(false);
            if !populated || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::remove_dir(&session.cgroup).map_err(|e| {
            Failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::Internal,
                format!(
                    "the session ended but {} remains: {e}",
                    session.cgroup.display()
                ),
                true,
            )
        })?;
        eprintln!("lambox-init: session {id} ended");
        Ok(())
    }
}

// -------------------------------------------------------------------------------- routes

pub async fn put(
    State(shared): State<Arc<Shared>>,
    UrlPath(id): UrlPath<String>,
    body: Bytes,
) -> Response {
    let spec: SessionSpec = match serde_json::from_slice(&body) {
        Ok(s) => s,
        Err(e) => {
            return fail(
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
                format!("not a session spec: {e}"),
            )
            .into_response();
        }
    };
    let endpoint = || shared.sessions.broker.ensure_listener(&shared);
    match shared.sessions.put(&id, spec, endpoint) {
        Ok((status, info)) => (status, Json(info)).into_response(),
        Err(f) => f.into_response(),
    }
}

pub async fn get(State(shared): State<Arc<Shared>>, UrlPath(id): UrlPath<String>) -> Response {
    match shared.sessions.get(&id) {
        Some(s) => Json(s.info()).into_response(),
        None => not_found().into_response(),
    }
}

pub async fn list(State(shared): State<Arc<Shared>>) -> Response {
    Json(SessionList {
        sessions: shared.sessions.list(),
    })
    .into_response()
}

pub async fn delete(State(shared): State<Arc<Shared>>, UrlPath(id): UrlPath<String>) -> Response {
    let result = tokio::task::spawn_blocking(move || shared.sessions.delete(&id)).await;
    match result {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(f)) => f.into_response(),
        Err(e) => Failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Internal,
            format!("delete failed: {e}"),
            true,
        )
        .into_response(),
    }
}

// ----------------------------------------------------------------------------- helper

/// The arguments the daemon passes to the helper, after [`HELPER_ARG`].
pub fn helper_args(
    cgroup: &Path,
    uid: u32,
    gid: u32,
    program: &Path,
    argv: &[String],
) -> Vec<String> {
    let mut args = vec![
        HELPER_ARG.to_string(),
        cgroup.display().to_string(),
        uid.to_string(),
        gid.to_string(),
        program.display().to_string(),
    ];
    args.extend(argv.iter().cloned());
    args
}

struct HelperArgs<'a> {
    cgroup: &'a str,
    uid: u32,
    gid: u32,
    program: &'a str,
    argv: &'a [String],
}

fn parse_helper(args: &[String]) -> Result<HelperArgs<'_>, String> {
    let [cgroup, uid, gid, program, argv @ ..] = args else {
        return Err(
            "usage: lambox-init __session-exec CGROUP UID GID PROGRAM ARGV0 [ARG...]".into(),
        );
    };
    if argv.is_empty() {
        return Err("no argv0".into());
    }
    let uid: u32 = uid.parse().map_err(|_| format!("bad uid {uid:?}"))?;
    let gid: u32 = gid.parse().map_err(|_| format!("bad gid {gid:?}"))?;
    if uid == 0 {
        return Err("a session never runs as root".into());
    }
    Ok(HelperArgs {
        cgroup,
        uid,
        gid,
        program,
        argv,
    })
}

/// The helper: join the cgroup, drop to the session's user, run the program. Runs before any
/// thread is started (`main` checks for it before building the runtime), because the id calls
/// change only the calling thread. Returns only on failure, with the exit status to use.
pub fn session_exec(args: &[String]) -> i32 {
    let a = match parse_helper(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("lambox-init: {e}");
            return 2;
        }
    };
    // "0" moves the writing process: this one, before it runs anything else.
    if let Err(e) = std::fs::write(Path::new(a.cgroup).join("cgroup.procs"), "0") {
        eprintln!("lambox-init: cannot join {}: {e}", a.cgroup);
        return 126;
    }
    let gid = rustix::process::Gid::from_raw_unchecked(a.gid);
    let uid = rustix::process::Uid::from_raw_unchecked(a.uid);
    let dropped = rustix::thread::set_thread_groups(&[])
        .and_then(|()| rustix::thread::set_thread_res_gid(gid, gid, gid))
        .and_then(|()| rustix::thread::set_thread_res_uid(uid, uid, uid));
    if let Err(e) = dropped {
        eprintln!("lambox-init: cannot switch to uid {}: {e}", a.uid);
        return 126;
    }
    if rustix::process::geteuid().as_raw() != a.uid || rustix::process::getuid().as_raw() != a.uid {
        eprintln!("lambox-init: still not uid {} after switching", a.uid);
        return 126;
    }
    let err = Command::new(a.program)
        .arg0(&a.argv[0])
        .args(&a.argv[1..])
        .exec();
    eprintln!("lambox-init: cannot start {:?}: {err}", a.argv[0]);
    127
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_arguments_round_trip_and_refuse_root() {
        let args = helper_args(
            Path::new("/sys/fs/cgroup/lambox/s-1"),
            1000,
            1000,
            Path::new("/bin/sh"),
            &["sh".into(), "-c".into(), "id".into()],
        );
        assert_eq!(args[0], HELPER_ARG);
        let parsed = parse_helper(&args[1..]).unwrap();
        assert_eq!(
            (parsed.cgroup, parsed.uid, parsed.gid, parsed.program),
            ("/sys/fs/cgroup/lambox/s-1", 1000, 1000, "/bin/sh")
        );
        assert_eq!(parsed.argv, ["sh", "-c", "id"]);
        let root: Vec<String> = ["/c", "0", "0", "/bin/sh", "sh"].map(String::from).into();
        assert!(parse_helper(&root).is_err());
        assert!(parse_helper(&["/c".into(), "1".into()]).is_err());
    }

    #[test]
    fn support_is_refused_when_not_root_or_without_cgroup_v2() {
        let dir = std::env::temp_dir().join(format!("lambox-sessions-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sessions = Sessions::new(dir.clone());
        let why = sessions.support().unwrap_err();
        if rustix::process::geteuid().as_raw() == 0 {
            assert!(why.contains("cgroup v2"), "{why}");
        } else {
            assert_eq!(why, "the daemon is not root");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
