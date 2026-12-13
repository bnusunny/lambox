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

/// What attaches a fence to a cgroup: `lambox_bpf`'s functions, which tests replace.
#[derive(Clone, Copy)]
struct FenceOps {
    attach: fn(&Path, lambox_bpf::Fence) -> std::io::Result<()>,
    attach_allow: fn(&Path, &lambox_bpf::AllowMap, u16) -> std::io::Result<()>,
}

const REAL_FENCE: FenceOps = FenceOps {
    attach: lambox_bpf::attach,
    attach_allow: lambox_bpf::attach_allow,
};

pub struct Sessions {
    /// The cgroup v2 mount, `/sys/fs/cgroup`.
    root: PathBuf,
    fence: FenceOps,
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
            fence: REAL_FENCE,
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
                self.check_support(rustix::process::geteuid().as_raw(), lambox_bpf::probe)
            })
            .clone()
    }

    /// The checks behind [`Sessions::support`], for a daemon running as `euid` whose BPF
    /// probe is `probe`.
    fn check_support(
        &self,
        euid: u32,
        probe: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<(), String> {
        if euid != 0 {
            return Err("the daemon is not root".into());
        }
        if !self.root.join("cgroup.controllers").is_file() {
            return Err(format!("no cgroup v2 hierarchy at {}", self.root.display()));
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
        probe().map_err(|e| {
            format!(
                "cannot load BPF programs: {e} (the image needs additionalOsCapabilities [\"ALL\"])"
            )
        })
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
                (self.fence.attach)(&cgroup, lambox_bpf::Fence::DenyMetadata).map(|()| None)
            }
            Egress::None => {
                (self.fence.attach)(&cgroup, lambox_bpf::Fence::LoopbackOnly).map(|()| None)
            }
            Egress::Allow => match crate::egress::start(id, &rules) {
                Ok(guard) => (self.fence.attach_allow)(&cgroup, guard.map(), guard.port)
                    .map(|()| Some(guard)),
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

/// Unit-test support: sessions that never touched a cgroup or a BPF program.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;

    pub(crate) fn account(uid: u32) -> Account {
        Account {
            name: "agent".into(),
            uid,
            gid: uid,
            home: "/home/agent".into(),
        }
    }

    pub(crate) fn spec(user: &str) -> SessionSpec {
        SessionSpec {
            user: user.into(),
            egress: Egress::Open,
            allow: Vec::new(),
            aws: None,
            git: Vec::new(),
        }
    }

    pub(crate) fn session(id: &str, spec: SessionSpec, uid: u32, token: Option<&str>) -> Session {
        Session {
            id: id.into(),
            spec,
            account: account(uid),
            cgroup: PathBuf::from("/nonexistent/lambox").join(id),
            created_at: "2026-12-10T17:00:00Z".into(),
            token: token.map(String::from),
            token_file: None,
            egress: None,
        }
    }

    /// The session with a credentials token file, as a brokered session has.
    pub(crate) fn with_token_file(mut session: Session, path: &str) -> Session {
        session.token_file = Some(PathBuf::from(path));
        session
    }

    impl Sessions {
        pub(crate) fn insert(&self, session: Session) {
            self.table().insert(session.id.clone(), Arc::new(session));
        }

        /// Attach fences with `attach` instead of BPF.
        pub(crate) fn with_attach(
            mut self,
            attach: fn(&Path, lambox_bpf::Fence) -> std::io::Result<()>,
        ) -> Self {
            self.fence.attach = attach;
            self
        }

        pub(crate) fn check(
            &self,
            euid: u32,
            probe: impl FnOnce() -> std::io::Result<()>,
        ) -> Result<(), String> {
            self.check_support(euid, probe)
        }

        /// Skip the root, cgroup and BPF probe, as a VM that passed it would.
        pub(crate) fn pretend_supported(&self) {
            let _ = self.support.set(Ok(()));
        }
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

    // ----------------------------------------------- the table, with no cgroup or BPF behind it

    fn scratch_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lambox-sess-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("lambox")).unwrap();
        dir
    }

    fn nobody() -> SessionSpec {
        fake::spec("nobody")
    }

    fn failure_of(result: Result<(StatusCode, SessionInfo), Failure>) -> Failure {
        match result {
            Err(f) => f,
            Ok(_) => panic!("the session was created"),
        }
    }

    #[test]
    fn a_session_describes_itself() {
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
        let sessions = Sessions::new(PathBuf::from("/nonexistent"));
        sessions.insert(fake::session("b", spec, 1000, Some("tok-b")));
        sessions.insert(fake::session("a", fake::spec("agent"), 1001, None));
        let listed = sessions.list();
        assert_eq!(
            listed.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        let b = sessions.get("b").unwrap().info();
        assert_eq!(b.uid, 1000);
        assert_eq!(b.aws_role_arn.as_deref(), Some("arn:aws:iam::1:role/r"));
        assert_eq!(b.git_hosts, ["github.com"]);
        assert_eq!(b.cgroup, "/nonexistent/lambox/b");
        assert!(sessions.get("c").is_none());
        assert_eq!(sessions.by_token("tok-b").unwrap().id, "b");
        assert!(sessions.by_token("tok-a").is_none());
        assert!(sessions.by_token("").is_none());
    }

    #[test]
    fn a_session_is_checked_before_the_fence_is_probed() {
        let sessions = Sessions::new(PathBuf::from("/nonexistent"));
        let bad_id = failure_of(sessions.put("a b", nobody(), || Ok(())));
        assert_eq!(bad_id.0, StatusCode::BAD_REQUEST);
        let no_user = failure_of(sessions.put("s", fake::spec("no-such-user-x"), || Ok(())));
        assert_eq!(no_user.0, StatusCode::BAD_REQUEST);
        let root = failure_of(sessions.put("s", fake::spec("root"), || Ok(())));
        assert!(root.2.contains("cannot run as root"), "{}", root.2);
        let mut spec = nobody();
        spec.allow = vec!["github.com".into()];
        let allow = failure_of(sessions.put("s", spec, || Ok(())));
        assert!(allow.2.contains("egress: allow"), "{}", allow.2);
        let mut spec = nobody();
        spec.git = vec![lambox_proto::SessionGit {
            host: "nodots".into(),
            repositories: vec!["o/a".into()],
            permissions: Default::default(),
            vendor: "v".into(),
        }];
        assert_eq!(
            failure_of(sessions.put("s", spec, || Ok(()))).0,
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn a_repeated_spec_returns_the_session_and_a_different_one_conflicts() {
        let root = scratch_root("conflict");
        let sessions = Sessions::new(root.clone());
        sessions.pretend_supported();
        sessions.insert(fake::session("s-1", nobody(), 65534, None));
        let (status, info) = sessions
            .put("s-1", nobody(), || Ok(()))
            .unwrap_or_else(|f| panic!("refused: {}", f.2));
        assert_eq!((status, info.id.as_str()), (StatusCode::OK, "s-1"));
        let mut other = nobody();
        other.egress = Egress::None;
        let f = failure_of(sessions.put("s-1", other, || Ok(())));
        assert_eq!(f.0, StatusCode::CONFLICT);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_table_is_full_at_64_sessions() {
        let root = scratch_root("full");
        let sessions = Sessions::new(root.clone());
        sessions.pretend_supported();
        for n in 0..SESSIONS_MAX {
            sessions.insert(fake::session(&format!("s-{n}"), nobody(), 65534, None));
        }
        let f = failure_of(sessions.put("one-more", nobody(), || Ok(())));
        assert_eq!(f.0, StatusCode::CONFLICT);
        assert!(f.2.contains("64 sessions"), "{}", f.2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_credentials_endpoint_that_will_not_open_stops_a_brokered_session() {
        let root = scratch_root("endpoint");
        let sessions = Sessions::new(root.clone());
        sessions.pretend_supported();
        let mut spec = nobody();
        spec.aws = Some(lambox_proto::SessionAws {
            role_arn: "arn:aws:iam::1:role/r".into(),
            policy: None,
            duration_seconds: None,
        });
        let f = failure_of(sessions.put("s", spec, || Err("port taken".into())));
        assert_eq!(f.0, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(f.2.contains("port taken"), "{}", f.2);
        assert!(!root.join("lambox/s").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_leftover_cgroup_directory_is_reused_only_when_empty() {
        let root = scratch_root("leftover");
        let sessions = Sessions::new(root.clone());
        sessions.pretend_supported();
        std::fs::create_dir_all(root.join("lambox/s")).unwrap();
        std::fs::write(root.join("lambox/s/cgroup.procs"), "").unwrap();
        let f = failure_of(sessions.put("s", nobody(), || Ok(())));
        assert_eq!(f.0, StatusCode::CONFLICT);
        assert!(f.2.contains("not empty"), "{}", f.2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_fence_that_will_not_attach_leaves_no_session_behind() {
        let root = scratch_root("attach");
        let sessions = Sessions::new(root.clone());
        sessions.pretend_supported();
        for (n, egress, allow) in [
            (0, Egress::Open, vec![]),
            (1, Egress::None, vec![]),
            (2, Egress::Allow, vec!["10.0.0.0/8".to_string()]),
        ] {
            let mut spec = nobody();
            spec.egress = egress;
            spec.allow = allow;
            let id = format!("s-{n}");
            let f = failure_of(sessions.put(&id, spec, || Ok(())));
            assert_eq!(f.0, StatusCode::NOT_IMPLEMENTED, "{}", f.2);
            assert!(f.2.contains("cannot"), "{}", f.2);
            assert!(!root.join("lambox").join(&id).exists(), "{id}");
            assert!(sessions.get(&id).is_none());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deleting_a_session_that_is_not_there_is_not_found() {
        let sessions = Sessions::new(PathBuf::from("/nonexistent"));
        let f = sessions.delete("nope").unwrap_err();
        assert_eq!(
            (f.0, f.1),
            (StatusCode::NOT_FOUND, ErrorCode::SessionNotFound)
        );
    }

    #[test]
    fn a_session_whose_cgroup_cannot_be_killed_is_reported_and_forgotten() {
        let sessions = Sessions::new(PathBuf::from("/nonexistent"));
        let token = std::env::temp_dir().join(format!("lambox-token-{}", std::process::id()));
        std::fs::write(&token, "secret").unwrap();
        let mut session = fake::session("s", nobody(), 65534, Some("tok"));
        session.token_file = Some(token.clone());
        sessions.insert(session);
        let f = sessions.delete("s").unwrap_err();
        assert_eq!(f.0, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(f.2.contains("cannot kill"), "{}", f.2);
        assert!(!token.exists(), "the token file goes first");
        assert!(sessions.by_token("tok").is_none());
        assert!(sessions.get("s").is_none());
    }

    #[test]
    fn a_cgroup_that_will_not_go_is_reported_as_retryable() {
        let root = scratch_root("remains");
        let mut session = fake::session("s", nobody(), 65534, None);
        session.cgroup = root.join("lambox/s");
        std::fs::create_dir_all(&session.cgroup).unwrap();
        let sessions = Sessions::new(root.clone());
        sessions.insert(session);
        // A plain directory takes the `cgroup.kill` write as a file, which then keeps it from
        // being removed, as a cgroup with live processes would.
        let f = sessions.delete("s").unwrap_err();
        assert_eq!(f.0, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(f.2.contains("remains"), "{}", f.2);
        assert!(f.3, "the caller may retry");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_helper_refuses_bad_arguments_and_unjoinable_cgroups() {
        assert_eq!(session_exec(&[]), 2);
        let args = |cgroup: &str, uid: &str| -> Vec<String> {
            [cgroup, uid, "1000", "/bin/true", "true"]
                .map(String::from)
                .into()
        };
        assert_eq!(session_exec(&args("/c", "x")), 2, "bad uid");
        let mut bad_gid = args("/c", "1000");
        bad_gid[2] = "x".into();
        assert_eq!(session_exec(&bad_gid), 2, "bad gid");
        assert_eq!(session_exec(&args("/c", "0")), 2, "root");
        let no_argv0: Vec<String> = ["/c", "1000", "1000", "/bin/true"].map(String::from).into();
        assert_eq!(session_exec(&no_argv0), 2, "no argv0");
        assert_eq!(session_exec(&args("/nonexistent/cgroup", "1000")), 126);

        // A directory the helper can write `cgroup.procs` in. Switching ids needs root, so
        // as root this would change the test thread's identity: skip it there.
        if rustix::process::geteuid().as_raw() != 0 {
            let dir = scratch_root("helper");
            let cgroup = dir.to_string_lossy().into_owned();
            assert_eq!(session_exec(&args(&cgroup, "1000")), 126);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    // ------------------------------------------------------------------------- the routes

    async fn shared_with_fake_fence(name: &str) -> (Arc<Shared>, PathBuf) {
        let root = scratch_root(name);
        let mut shared = Shared::new(crate::config::Config::default());
        shared.sessions = Sessions::new(root.clone());
        shared.sessions.pretend_supported();
        (Arc::new(shared), root)
    }

    async fn body_of(response: Response) -> (StatusCode, String) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn the_routes_report_what_the_table_holds() {
        let (shared, root) = shared_with_fake_fence("routes").await;
        let (status, body) = body_of(list(State(shared.clone())).await).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::OK, r#"{"sessions":[]}"#)
        );

        let (status, body) = body_of(
            put(
                State(shared.clone()),
                UrlPath("s-1".into()),
                Bytes::from_static(b"not json"),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("not a session spec"), "{body}");

        // The fence cannot attach where there is no cgroup, so nothing is created.
        let (status, _) = body_of(
            put(
                State(shared.clone()),
                UrlPath("s-1".into()),
                Bytes::from_static(br#"{"user":"nobody"}"#),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);

        shared
            .sessions
            .insert(fake::session("s-2", nobody(), 65534, None));
        // The same spec again is answered from the table.
        let (status, body) = body_of(
            put(
                State(shared.clone()),
                UrlPath("s-2".into()),
                Bytes::from(serde_json::to_vec(&nobody()).unwrap()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = body_of(get(State(shared.clone()), UrlPath("s-2".into())).await).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(r#""id":"s-2""#), "{body}");
        let (status, _) = body_of(get(State(shared.clone()), UrlPath("s-9".into())).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (_, body) = body_of(list(State(shared.clone())).await).await;
        assert!(body.contains("s-2"), "{body}");

        let (status, _) = body_of(delete(State(shared.clone()), UrlPath("s-9".into())).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // The cgroup is not one, so ending the session reports that its processes remain.
        let (status, _) = body_of(delete(State(shared.clone()), UrlPath("s-2".into())).await).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(shared.sessions.get("s-2").is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    // -------------------------------------------------- a fence that attaches, a root that is

    fn attaches(_: &Path, _: lambox_bpf::Fence) -> std::io::Result<()> {
        Ok(())
    }

    fn refuses(_: &Path, _: lambox_bpf::Fence) -> std::io::Result<()> {
        Err(std::io::Error::other("verifier said no"))
    }

    #[test]
    fn a_session_is_created_when_its_fence_attaches() {
        let root = scratch_root("created");
        let sessions = Sessions::new(root.clone()).with_attach(attaches);
        sessions.pretend_supported();
        let mut spec = nobody();
        spec.egress = Egress::None;
        let (status, info) = sessions
            .put("s-1", spec.clone(), || Ok(()))
            .unwrap_or_else(|f| panic!("refused: {}", f.2));
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(info.user, "nobody");
        assert_eq!(info.egress, Egress::None);
        assert!(root.join("lambox/s-1").is_dir());
        assert!(sessions.get("s-1").is_some());
        // The same spec again finds it; a different one does not replace it.
        let (status, _) = sessions
            .put("s-1", spec, || Ok(()))
            .unwrap_or_else(|f| panic!("refused: {}", f.2));
        assert_eq!(status, StatusCode::OK);
        let (status, _) = sessions
            .put("s-2", nobody(), || Ok(()))
            .unwrap_or_else(|f| panic!("refused: {}", f.2));
        assert_eq!(status, StatusCode::CREATED);
        // An empty leftover directory is reused.
        std::fs::create_dir(root.join("lambox/s-3")).unwrap();
        assert!(sessions.put("s-3", nobody(), || Ok(())).is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_fence_that_the_kernel_refuses_leaves_the_cgroup_removed() {
        let root = scratch_root("refused");
        let sessions = Sessions::new(root.clone()).with_attach(refuses);
        sessions.pretend_supported();
        let f = failure_of(sessions.put("s-1", nobody(), || Ok(())));
        assert_eq!(f.0, StatusCode::NOT_IMPLEMENTED);
        assert!(f.2.contains("verifier said no"), "{}", f.2);
        assert!(!root.join("lambox/s-1").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_brokered_session_needs_its_token_file_or_it_is_not_created() {
        if rustix::process::geteuid().as_raw() == 0 {
            return; // as root the token directory is writable, and a real file would be made
        }
        let root = scratch_root("token");
        let sessions = Sessions::new(root.clone()).with_attach(attaches);
        sessions.pretend_supported();
        let mut spec = nobody();
        spec.aws = Some(lambox_proto::SessionAws {
            role_arn: "arn:aws:iam::1:role/r".into(),
            policy: None,
            duration_seconds: None,
        });
        let mut opened = false;
        let f = failure_of(sessions.put("s-1", spec, || {
            opened = true;
            Ok(())
        }));
        assert!(opened, "the endpoint opens before anything is created");
        assert_eq!(f.0, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(f.2.contains("credentials token"), "{}", f.2);
        assert!(!root.join("lambox/s-1").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_vm_that_can_fence_is_told_so() {
        let root = scratch_root("support");
        let sessions = Sessions::new(root.clone());
        assert_eq!(
            sessions.check(1000, || Ok(())),
            Err("the daemon is not root".to_string())
        );
        let why = sessions.check(0, || Ok(())).unwrap_err();
        assert!(why.contains("no cgroup v2 hierarchy"), "{why}");
        std::fs::write(root.join("cgroup.controllers"), "cpu memory\n").unwrap();
        // The directory for sessions is made, and an existing one is fine.
        assert_eq!(sessions.check(0, || Ok(())), Ok(()));
        assert!(root.join("lambox").is_dir());
        assert_eq!(sessions.check(0, || Ok(())), Ok(()));
        let why = sessions
            .check(0, || Err(std::io::Error::other("seccomp")))
            .unwrap_err();
        assert!(why.contains("cannot load BPF programs: seccomp"), "{why}");
        // A parent that cannot be made (root ignores the mode, so it cannot be tested there).
        if rustix::process::geteuid().as_raw() != 0 {
            use std::os::unix::fs::PermissionsExt;
            std::fs::remove_dir(root.join("lambox")).unwrap();
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o500)).unwrap();
            let why = sessions.check(0, || Ok(())).unwrap_err();
            assert!(why.contains("cannot create"), "{why}");
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
