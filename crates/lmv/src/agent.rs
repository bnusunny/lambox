//! `lmv agent run`: a coding agent on a task, in a fresh MicroVM, in one command.
//!
//! It starts a VM, creates a session (`docs/design/CREDENTIAL-BROKER.md`) whose processes get
//! Bedrock through a session role, git through a token vendor and only the network the allow
//! list names, clones the repository, runs the agent (Claude Code or Codex on Bedrock, or Kiro
//! CLI with the caller's `KIRO_API_KEY`) on the task and streams what it does.
//! At the end the agent's changes are pushed to a branch (`--push`) or saved as a patch here,
//! and the VM is terminated (unless `--keep`).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::{Args, ValueEnum};
use lambda_microvm::proto::{
    Egress, ExecResultKind, ExecStartRequest, SessionAws, SessionGit, SessionSpec,
};
use lambda_microvm::{Daemon, Error, ExecEvent, Microvms, Result, RunOptions};

const SESSION: &str = "agent";
const USER: &str = "agent";
const HOME: &str = "/home/agent";
const WORK: &str = "/home/agent/work";
const PATH: &str = "/usr/local/bin:/usr/bin:/bin";
const GIT_IDENTITY: [&str; 4] = [
    "-c",
    "user.name=lmv agent",
    "-c",
    "user.email=lmv-agent@users.noreply.github.com",
];

/// Which coding agent runs the task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AgentKind {
    /// Claude Code on Bedrock, through the session role.
    Claude,
    /// OpenAI Codex CLI on Bedrock (`amazon-bedrock-runtime`), through the session role.
    Codex,
    /// Kiro CLI, on Kiro's own service, with `KIRO_API_KEY` from this machine's environment.
    Kiro,
}

impl AgentKind {
    fn program(self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
            AgentKind::Kiro => "kiro-cli",
        }
    }

    fn default_model(self) -> Option<&'static str> {
        match self {
            AgentKind::Claude => Some("us.anthropic.claude-sonnet-4-6"),
            AgentKind::Codex => Some("us.openai.gpt-6-astra"),
            AgentKind::Kiro => None,
        }
    }

    fn uses_bedrock(self) -> bool {
        self != AgentKind::Kiro
    }

    /// Root commands that install the agent when the image lacks it.
    fn install(self) -> &'static str {
        match self {
            AgentKind::Claude => "npm install -g --prefix /usr/local @anthropic-ai/claude-code",
            AgentKind::Codex => "npm install -g --prefix /usr/local @openai/codex",
            AgentKind::Kiro => {
                "dnf install -y unzip >/dev/null && curl -fsSL https://cli.kiro.dev/install -o /tmp/kiro-install.sh \
                 && bash /tmp/kiro-install.sh --force --no-modify-path </dev/null \
                 && install -m 755 /root/.local/bin/kiro-cli /usr/local/bin/kiro-cli"
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EgressMode {
    /// Only the allow list: Bedrock, github.com with --repo, and each --allow.
    Allow,
    /// Everything except the metadata service.
    Open,
}

#[derive(Debug, Clone, Args)]
pub struct AgentRunArgs {
    /// Image name or ARN: one with lmv-init and git, created with
    /// `additionalOsCapabilities: ["ALL"]` so the daemon can fence a session. An agent the image
    /// lacks is installed first (npm, or Kiro's installer).
    pub image: String,
    /// The coding agent.
    #[arg(long, value_enum, default_value_t = AgentKind::Claude)]
    pub agent: AgentKind,
    /// The task: the prompt the agent gets.
    #[arg(
        long,
        required_unless_present = "task_file",
        conflicts_with = "task_file"
    )]
    pub task: Option<String>,
    /// Read the task from a file.
    #[arg(long, value_name = "FILE")]
    pub task_file: Option<PathBuf>,
    /// A GitHub repository to clone into the agent's workspace: OWNER/NAME.
    #[arg(long, value_name = "OWNER/NAME")]
    pub repo: Option<String>,
    /// The token vendor for github.com: a Lambda function name or ARN. Needed with --repo.
    #[arg(long, env = "LMV_GIT_VENDOR", value_name = "FUNCTION")]
    pub git_vendor: Option<String>,
    /// The branch the agent works on, created from the default branch. Default
    /// `lmv/agent-<VM id prefix>`.
    #[arg(long)]
    pub branch: Option<String>,
    /// Commit the agent's changes and push the branch. The session's token then gets
    /// `contents: write`; otherwise read only, and the changes are saved as a patch.
    #[arg(long)]
    pub push: bool,
    /// Where to save the agent's changes as a patch. Default `./<branch with / as ->.patch`,
    /// for example `./lmv-agent-5bb53452.patch`.
    #[arg(long, value_name = "FILE", conflicts_with = "push")]
    pub patch: Option<PathBuf>,
    /// The VM's execution role. It must be allowed to assume --session-role and to invoke
    /// --git-vendor.
    #[arg(long, env = "LMV_EXECUTION_ROLE", value_name = "ARN")]
    pub execution_role: String,
    /// The role the agent's AWS calls use. Narrowed to Bedrock InvokeModel unless
    /// --session-policy is given. Needed for the Bedrock agents (claude, codex).
    #[arg(long, env = "LMV_SESSION_ROLE", value_name = "ARN")]
    pub session_role: Option<String>,
    /// An IAM policy document (JSON file) that narrows --session-role instead.
    #[arg(long, value_name = "FILE")]
    pub session_policy: Option<PathBuf>,
    #[arg(long, value_enum, default_value_t = EgressMode::Allow)]
    pub egress: EgressMode,
    /// Another host, `*.domain`, address or network the agent may reach, optionally with
    /// `:port`. Repeatable. For example `registry.npmjs.org` or `pypi.org`.
    #[arg(long = "allow", value_name = "ENTRY")]
    pub allow: Vec<String>,
    /// The model. Default: `us.anthropic.claude-sonnet-4-6` for claude,
    /// `us.openai.gpt-6-astra` for codex (Bedrock inference profiles), Kiro's own default for
    /// kiro.
    #[arg(long)]
    pub model: Option<String>,
    /// Claude Code's model for small, fast calls.
    #[arg(long, default_value = "us.anthropic.claude-haiku-4-5-20251001-v1:0")]
    pub small_model: String,
    /// Most turns (claude only).
    #[arg(long, default_value_t = 50)]
    pub max_turns: u32,
    /// Seconds the agent may run before it is stopped.
    #[arg(long, default_value_t = 1800)]
    pub timeout: u32,
    /// Leave the VM running at the end, and print its id, instead of terminating it.
    #[arg(long)]
    pub keep: bool,
}

fn bedrock_only() -> String {
    serde_json::json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Action": ["bedrock:InvokeModel", "bedrock:InvokeModelWithResponseStream"],
            "Resource": "*"
        }]
    })
    .to_string()
}

fn valid_repo(repo: &str) -> bool {
    let ok = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    matches!(repo.split_once('/'), Some((o, n)) if ok(o) && ok(n))
}

fn valid_branch(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with(['-', '/'])
        && !branch.ends_with(['/', '.'])
        && !branch.contains("..")
        && !branch.contains("//")
        && branch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
}

fn valid_model(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 200
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/'))
}

/// Codex's configuration: its built-in Bedrock provider, signing with the session's
/// credentials. No OpenAI login.
pub fn codex_config(model: &str) -> String {
    format!(
        "model_provider = \"amazon-bedrock-runtime\"\nmodel = \"{model}\"\nweb_search = \"disabled\"\n"
    )
}

/// The hosts each agent needs.
fn agent_hosts(kind: AgentKind, region: &str) -> Vec<String> {
    match kind {
        AgentKind::Claude | AgentKind::Codex => {
            vec![format!("bedrock-runtime.{region}.amazonaws.com:443")]
        }
        // kiro.dev/docs/privacy-and-security/firewalls
        AgentKind::Kiro => vec![
            "*.kiro.dev:443".into(),
            "q.us-east-1.amazonaws.com:443".into(),
        ],
    }
}

/// The session the agent runs in. `policy` narrows the session role, when there is one.
pub fn session_spec(a: &AgentRunArgs, region: &str, policy: String) -> SessionSpec {
    let mut allow = agent_hosts(a.agent, region);
    if a.repo.is_some() {
        allow.push("github.com:443".into());
    }
    allow.extend(a.allow.iter().cloned());
    let git = match (&a.repo, &a.git_vendor) {
        (Some(repo), Some(vendor)) => vec![SessionGit {
            host: "github.com".into(),
            repositories: vec![repo.clone()],
            permissions: BTreeMap::from([(
                "contents".into(),
                if a.push { "write" } else { "read" }.into(),
            )]),
            vendor: vendor.clone(),
        }],
        _ => Vec::new(),
    };
    SessionSpec {
        user: USER.into(),
        egress: match a.egress {
            EgressMode::Allow => Egress::Allow,
            EgressMode::Open => Egress::Open,
        },
        allow: if a.egress == EgressMode::Allow {
            allow
        } else {
            Vec::new()
        },
        aws: a.session_role.as_ref().map(|role| SessionAws {
            role_arn: role.clone(),
            policy: Some(policy),
            duration_seconds: None,
        }),
        git,
    }
}

/// The agent's command line and environment. `kiro_key` is the caller's `KIRO_API_KEY`, for
/// kiro only: it goes in this exec's environment and nowhere else.
pub fn agent_request(
    id: String,
    a: &AgentRunArgs,
    task: &str,
    kiro_key: Option<&str>,
) -> ExecStartRequest {
    let model = a.model.as_deref().or(a.agent.default_model());
    let mut env: BTreeMap<String, String> =
        [("HOME", HOME), ("PATH", PATH), ("GIT_TERMINAL_PROMPT", "0")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
    let mut set = |k: &str, v: &str| {
        env.insert(k.to_string(), v.to_string());
    };
    let argv: Vec<String> = match a.agent {
        AgentKind::Claude => {
            set("CLAUDE_CODE_USE_BEDROCK", "1");
            set("ANTHROPIC_MODEL", model.unwrap_or_default());
            set("ANTHROPIC_SMALL_FAST_MODEL", &a.small_model);
            set("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
            set("DISABLE_AUTOUPDATER", "1");
            [
                "claude",
                "-p",
                task,
                "--output-format",
                "stream-json",
                "--verbose",
                "--dangerously-skip-permissions",
                "--max-turns",
                &a.max_turns.to_string(),
            ]
            .map(String::from)
            .to_vec()
        }
        // The session is the sandbox; Codex's own needs kernel features the VM may lack.
        AgentKind::Codex => [
            "codex",
            "exec",
            "--skip-git-repo-check",
            "--sandbox",
            "danger-full-access",
            task,
        ]
        .map(String::from)
        .to_vec(),
        AgentKind::Kiro => {
            if let Some(key) = kiro_key {
                set("KIRO_API_KEY", key);
            }
            let mut argv: Vec<String> =
                ["kiro-cli", "chat", "--no-interactive", "--trust-all-tools"]
                    .map(String::from)
                    .to_vec();
            if let Some(m) = model {
                argv.extend(["--model".to_string(), m.to_string()]);
            }
            argv.push(task.to_string());
            argv
        }
    };
    ExecStartRequest {
        id,
        argv,
        cwd: Some(WORK.into()),
        env,
        inherit_image_env: false,
        user: None,
        group: None,
        stdin: false,
        timeout_sec: Some(a.timeout),
        kill_grace_sec: Some(10),
        session: Some(SESSION.into()),
    }
}

// --------------------------------------------------------------------------- output

/// One line of what the agent did, from a line of Claude Code's `stream-json` output.
pub fn render(line: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
        return if line.trim().is_empty() {
            Vec::new()
        } else {
            vec![line.to_string()]
        };
    };
    let text = |v: &serde_json::Value, k: &str| {
        v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
    };
    match v.get("type").and_then(|t| t.as_str()) {
        Some("system") if text(&v, "subtype") == "init" => {
            vec![format!("agent: Claude Code, model {}", text(&v, "model"))]
        }
        Some("assistant") => {
            let content = v
                .pointer("/message/content")
                .and_then(|c| c.as_array())
                .cloned()
                .unwrap_or_default();
            content
                .iter()
                .filter_map(|c| match c.get("type").and_then(|t| t.as_str()) {
                    Some("text") => {
                        Some(text(c, "text").trim().to_string()).filter(|t| !t.is_empty())
                    }
                    Some("tool_use") => {
                        let input = c.get("input").cloned().unwrap_or_default();
                        let detail = [
                            "command",
                            "file_path",
                            "path",
                            "pattern",
                            "url",
                            "description",
                        ]
                        .iter()
                        .find_map(|k| input.get(*k).and_then(|x| x.as_str()).map(String::from))
                        .unwrap_or_default();
                        let detail: String = detail
                            .lines()
                            .next()
                            .unwrap_or("")
                            .chars()
                            .take(120)
                            .collect();
                        Some(
                            format!("  > {} {detail}", text(c, "name"))
                                .trim_end()
                                .to_string(),
                        )
                    }
                    _ => None,
                })
                .collect()
        }
        Some("result") => {
            let secs = v.get("duration_ms").and_then(|x| x.as_f64()).unwrap_or(0.0) / 1000.0;
            let cost = v
                .get("total_cost_usd")
                .and_then(|x| x.as_f64())
                .unwrap_or(0.0);
            let turns = v.get("num_turns").and_then(|x| x.as_u64()).unwrap_or(0);
            let failed = v.get("is_error").and_then(|x| x.as_bool()).unwrap_or(false);
            vec![format!(
                "agent: {} in {turns} turns, {secs:.0} s, ${cost:.2} at list price",
                if failed {
                    format!("failed ({})", text(&v, "subtype"))
                } else {
                    "done".into()
                }
            )]
        }
        _ => Vec::new(),
    }
}

// ----------------------------------------------------------------------------- execs

/// Run a command, in the session or (`session` None) as root outside it, and collect its
/// output.
async fn capture(
    daemon: &Daemon,
    argv: &[&str],
    timeout: u32,
    session: Option<&str>,
) -> Result<(i32, Vec<u8>, String)> {
    let id = crate::exec::new_id()?;
    let request = ExecStartRequest {
        id: id.clone(),
        argv: argv.iter().map(|s| s.to_string()).collect(),
        cwd: None,
        env: BTreeMap::from([
            ("HOME".into(), HOME.into()),
            ("PATH".into(), PATH.into()),
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ]),
        inherit_image_env: false,
        user: None,
        group: None,
        stdin: false,
        timeout_sec: Some(timeout),
        kill_grace_sec: None,
        session: session.map(String::from),
    };
    daemon.exec_start(&request).await?;
    let mut follower = daemon.exec_follow(&id);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    loop {
        match follower.next().await? {
            Some(ExecEvent::Stdout(b)) => out.extend_from_slice(&b),
            Some(ExecEvent::Stderr(b)) => err.extend_from_slice(&b),
            Some(ExecEvent::Gap { .. }) => {}
            Some(ExecEvent::Exit(result)) => {
                let _ = daemon.exec_ack(&id).await;
                return Ok((
                    crate::exec::exit_status(&result),
                    out,
                    String::from_utf8_lossy(&err).into_owned(),
                ));
            }
            None => {
                return Err(Error::Invalid(
                    "the exec stream ended without a result".into(),
                ));
            }
        }
    }
}

/// Run a step that must succeed.
async fn step(daemon: &Daemon, what: &str, argv: &[&str]) -> Result<Vec<u8>> {
    let (code, out, err) = capture(daemon, argv, 600, Some(SESSION)).await?;
    if code != 0 {
        return Err(Error::Invalid(format!(
            "{what} failed ({code}): {}",
            err.trim()
        )));
    }
    Ok(out)
}

/// Install the agent as root, outside any session, when the image lacks it.
async fn ensure_installed(daemon: &Daemon, kind: AgentKind) -> Result<()> {
    let check = format!("command -v {}", kind.program());
    let (found, _, _) = capture(daemon, &["/bin/sh", "-c", &check], 30, None).await?;
    if found == 0 {
        return Ok(());
    }
    eprintln!("lmv: installing {} in the VM", kind.program());
    let (code, _, err) = capture(daemon, &["/bin/sh", "-c", kind.install()], 900, None).await?;
    if code != 0 {
        return Err(Error::Invalid(format!(
            "installing {} failed ({code}): {}",
            kind.program(),
            err.trim().lines().last().unwrap_or("")
        )));
    }
    Ok(())
}

/// Run the agent, printing what it does. Claude Code's `stream-json` is rendered as steps; the
/// other agents' output passes through. Returns whether the agent succeeded.
async fn run_agent(
    daemon: &Daemon,
    request: ExecStartRequest,
    kind: AgentKind,
    json: bool,
) -> Result<bool> {
    let id = request.id.clone();
    daemon.exec_start(&request).await?;
    let mut follower = daemon.exec_follow(&id);
    let (mut pending, mut ok) = (Vec::<u8>::new(), false);
    let mut stdout = std::io::stdout();
    let mut interrupted = false;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c(), if !interrupted => {
                interrupted = true;
                eprintln!("lmv: stopping the agent");
                let _ = daemon.exec_kill(&id).await;
            }
            event = follower.next() => match event? {
                Some(ExecEvent::Stdout(b)) => {
                    pending.extend_from_slice(&b);
                    while let Some(at) = pending.iter().position(|&c| c == b'\n') {
                        let line: Vec<u8> = pending.drain(..=at).collect();
                        let line = String::from_utf8_lossy(&line);
                        if line.contains("\"type\":\"result\"") {
                            ok = serde_json::from_str::<serde_json::Value>(&line)
                                .ok()
                                .and_then(|v| v.get("is_error").and_then(|e| e.as_bool()))
                                == Some(false);
                        }
                        if json || kind != AgentKind::Claude {
                            write!(stdout, "{line}")?;
                        } else {
                            for l in render(&line) {
                                writeln!(stdout, "{l}")?;
                            }
                        }
                        stdout.flush()?;
                    }
                }
                Some(ExecEvent::Stderr(b)) => {
                    std::io::stderr().write_all(&b)?;
                }
                Some(ExecEvent::Gap { .. }) => {}
                Some(ExecEvent::Exit(result)) => {
                    let _ = daemon.exec_ack(&id).await;
                    if !pending.is_empty() {
                        stdout.write_all(&pending)?;
                        writeln!(stdout)?;
                    }
                    if result.kind == ExecResultKind::Timeout {
                        eprintln!("lmv: the agent ran out of time");
                    }
                    let exited_ok = result.kind == ExecResultKind::Exited && result.code == Some(0);
                    let ok = if kind == AgentKind::Claude { ok } else { exited_ok };
                    return Ok(ok && !interrupted);
                }
                None => return Err(Error::Invalid("the agent's output stream ended without a result".into())),
            },
        }
    }
}

// ------------------------------------------------------------------------------- run

pub struct Outcome {
    pub microvm_id: String,
    pub ok: bool,
    pub branch: Option<String>,
    pub pushed: bool,
    pub patch: Option<PathBuf>,
}

/// Check the arguments before anything is started. Returns the task, and for kiro the
/// caller's `KIRO_API_KEY`.
pub fn check(a: &AgentRunArgs) -> Result<(String, Option<String>)> {
    check_with(a, std::env::var("KIRO_API_KEY").ok())
}

fn check_with(a: &AgentRunArgs, kiro_env: Option<String>) -> Result<(String, Option<String>)> {
    let task = match (&a.task, &a.task_file) {
        (Some(t), _) => t.clone(),
        (None, Some(f)) => std::fs::read_to_string(f)?,
        (None, None) => return Err(Error::Invalid("give --task or --task-file".into())),
    };
    if task.trim().is_empty() {
        return Err(Error::Invalid("the task is empty".into()));
    }
    if let Some(repo) = &a.repo {
        if !valid_repo(repo) {
            return Err(Error::Invalid(format!("--repo {repo:?} is not OWNER/NAME")));
        }
        if a.git_vendor.is_none() {
            return Err(Error::Invalid(
                "--repo needs --git-vendor (or LMV_GIT_VENDOR)".into(),
            ));
        }
    } else if a.push || a.branch.is_some() || a.patch.is_some() {
        return Err(Error::Invalid(
            "--push, --branch and --patch need --repo".into(),
        ));
    }
    if let Some(b) = &a.branch
        && !valid_branch(b)
    {
        return Err(Error::Invalid(format!(
            "--branch {b:?} is not a branch name lmv accepts"
        )));
    }
    if let Some(m) = &a.model
        && !valid_model(m)
    {
        return Err(Error::Invalid(format!("--model {m:?} is not a model id")));
    }
    if a.agent.uses_bedrock() && a.session_role.is_none() {
        return Err(Error::Invalid(format!(
            "--agent {} uses Bedrock: give --session-role (or LMV_SESSION_ROLE)",
            a.agent.program()
        )));
    }
    let kiro_key = match a.agent {
        AgentKind::Kiro => Some(kiro_env.filter(|k| !k.trim().is_empty()).ok_or_else(|| {
            Error::Invalid(
                "--agent kiro needs KIRO_API_KEY in this environment (a Kiro API key, paid plans)"
                    .into(),
            )
        })?),
        _ => None,
    };
    Ok((task, kiro_key))
}

pub async fn run(microvms: &Microvms, a: AgentRunArgs, json: bool) -> Result<Outcome> {
    let (task, kiro_key) = check(&a)?;
    let policy = match &a.session_policy {
        Some(f) => std::fs::read_to_string(f)?,
        None => bedrock_only(),
    };
    let started_at = Instant::now();
    let options = RunOptions {
        execution_role: Some(a.execution_role.clone()),
        max_idle_seconds: 900,
        max_duration_seconds: (a.timeout as i32).saturating_add(900),
        ..RunOptions::new(a.image.clone())
    };
    let started = microvms.run(&options).await?;
    let id = started.microvm_id.clone();
    eprintln!("lmv: started {id}");
    let result = async {
        microvms
            .wait(&id, &["RUNNING"], Duration::from_secs(300))
            .await?;
        let daemon = Daemon::platform(microvms.client().clone(), &id, &started.endpoint);
        daemon.wait_ready(Duration::from_secs(120)).await?;
        ensure_installed(&daemon, a.agent).await?;
        let spec = session_spec(&a, microvms.region(), policy);
        daemon.session_put(SESSION, &spec).await?;
        eprintln!(
            "lmv: session ready in {:.0} s: egress {}{}",
            started_at.elapsed().as_secs_f64(),
            if spec.egress == Egress::Allow {
                "allow "
            } else {
                "open"
            },
            spec.allow.join(", ")
        );
        let short = id
            .trim_start_matches("microvm-")
            .split('-')
            .next()
            .unwrap_or("0")
            .to_string();
        let branch = a.repo.as_ref().map(|_| {
            a.branch
                .clone()
                .unwrap_or_else(|| format!("lmv/agent-{short}"))
        });
        match (&a.repo, &branch) {
            (Some(repo), Some(branch)) => {
                let url = format!("https://github.com/{repo}.git");
                step(
                    &daemon,
                    "git clone",
                    &["git", "clone", "--quiet", &url, WORK],
                )
                .await?;
                step(
                    &daemon,
                    "git switch",
                    &["git", "-C", WORK, "switch", "--quiet", "-c", branch],
                )
                .await?;
                eprintln!("lmv: cloned {repo} on branch {branch}");
            }
            _ => {
                step(&daemon, "mkdir", &["mkdir", "-p", WORK]).await?;
            }
        }
        // Where the branch started, to tell what the agent did, commits included.
        let base = match a.repo {
            Some(_) => {
                let out = step(
                    &daemon,
                    "git rev-parse",
                    &["git", "-C", WORK, "rev-parse", "HEAD"],
                )
                .await?;
                String::from_utf8_lossy(&out).trim().to_string()
            }
            None => String::new(),
        };
        if a.agent == AgentKind::Codex {
            let model = a
                .model
                .as_deref()
                .or(a.agent.default_model())
                .unwrap_or_default();
            step(
                &daemon,
                "writing Codex's configuration",
                &[
                    "/bin/sh",
                    "-c",
                    "mkdir -p \"$HOME/.codex\" && printf %s \"$1\" > \"$HOME/.codex/config.toml\"",
                    "sh",
                    &codex_config(model),
                ],
            )
            .await?;
        }
        let request = agent_request(crate::exec::new_id()?, &a, &task, kiro_key.as_deref());
        let ok = run_agent(&daemon, request, a.agent, json).await?;

        let (mut pushed, mut patch) = (false, None);
        if let (Some(repo), Some(branch)) = (&a.repo, &branch) {
            step(&daemon, "git add", &["git", "-C", WORK, "add", "-A"]).await?;
            let staged = step(
                &daemon,
                "git diff",
                &["git", "-C", WORK, "diff", "--cached", "--binary"],
            )
            .await?;
            let range = format!("{base}..HEAD");
            let ahead = step(
                &daemon,
                "git log",
                &["git", "-C", WORK, "log", "--oneline", &range],
            )
            .await?;
            if !staged.is_empty() {
                let message = format!(
                    "lmv agent: {}",
                    task.lines()
                        .next()
                        .unwrap_or("changes")
                        .chars()
                        .take(72)
                        .collect::<String>()
                );
                let mut argv = vec!["git", "-C", WORK];
                argv.extend(GIT_IDENTITY);
                argv.extend(["commit", "--quiet", "-m", &message]);
                step(&daemon, "git commit", &argv).await?;
            }
            if staged.is_empty() && ahead.is_empty() {
                eprintln!("lmv: the agent changed nothing");
            } else if a.push {
                step(
                    &daemon,
                    "git push",
                    &[
                        "git",
                        "-C",
                        WORK,
                        "push",
                        "--quiet",
                        "origin",
                        &format!("HEAD:refs/heads/{branch}"),
                    ],
                )
                .await?;
                pushed = true;
                eprintln!("lmv: pushed https://github.com/{repo}/tree/{branch}");
                eprintln!(
                    "lmv: open a pull request: https://github.com/{repo}/compare/{branch}?expand=1"
                );
            } else {
                let diff = step(
                    &daemon,
                    "git format-patch",
                    &[
                        "git",
                        "-C",
                        WORK,
                        "format-patch",
                        "--stdout",
                        "--binary",
                        &base,
                    ],
                )
                .await?;
                let path = a.patch.clone().unwrap_or_else(|| {
                    PathBuf::from(format!("{}.patch", branch.replace('/', "-")))
                });
                std::fs::write(&path, &diff)?;
                eprintln!(
                    "lmv: saved the agent's changes to {} (apply with git am)",
                    path.display()
                );
                patch = Some(path);
            }
        }
        let _ = daemon.session_delete(SESSION).await;
        Ok::<_, Error>(Outcome {
            microvm_id: id.clone(),
            ok,
            branch,
            pushed,
            patch,
        })
    }
    .await;
    if a.keep {
        eprintln!("lmv: kept {id}");
    } else if let Err(e) = microvms.terminate(&id).await {
        eprintln!("lmv: could not terminate {id}: {e}");
    } else {
        eprintln!("lmv: terminated {id}");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrap {
        #[command(flatten)]
        a: AgentRunArgs,
    }

    fn args(extra: &[&str]) -> AgentRunArgs {
        let mut argv = vec![
            "x",
            "img",
            "--task",
            "fix the bug",
            "--execution-role",
            "arn:aws:iam::1:role/exec",
            "--session-role",
            "arn:aws:iam::1:role/session",
        ];
        argv.extend(extra);
        Wrap::try_parse_from(argv).unwrap().a
    }

    #[test]
    fn the_session_allows_bedrock_github_and_what_was_asked() {
        let a = args(&[
            "--repo",
            "o/r",
            "--git-vendor",
            "v",
            "--allow",
            "registry.npmjs.org",
        ]);
        let spec = session_spec(&a, "us-west-2", bedrock_only());
        assert_eq!(spec.egress, Egress::Allow);
        assert_eq!(
            spec.allow,
            [
                "bedrock-runtime.us-west-2.amazonaws.com:443",
                "github.com:443",
                "registry.npmjs.org"
            ]
        );
        assert_eq!(spec.git[0].repositories, ["o/r"]);
        assert_eq!(spec.git[0].permissions["contents"], "read");
        assert!(
            spec.aws
                .as_ref()
                .unwrap()
                .policy
                .as_ref()
                .unwrap()
                .contains("bedrock:InvokeModel")
        );
        let push = session_spec(
            &args(&["--repo", "o/r", "--git-vendor", "v", "--push"]),
            "us-west-2",
            bedrock_only(),
        );
        assert_eq!(push.git[0].permissions["contents"], "write");
        let open = session_spec(&args(&["--egress", "open"]), "us-west-2", bedrock_only());
        assert_eq!(
            (open.egress, open.allow.len(), open.git.len()),
            (Egress::Open, 0, 0)
        );
    }

    #[test]
    fn arguments_are_checked_before_anything_starts() {
        assert!(check(&args(&[])).is_ok());
        assert!(check(&args(&["--repo", "o/r"])).is_err(), "no vendor");
        assert!(check(&args(&["--repo", "o", "--git-vendor", "v"])).is_err());
        assert!(check(&args(&["--repo", "../x", "--git-vendor", "v"])).is_err());
        assert!(check(&args(&["--push"])).is_err(), "push needs a repo");
        assert!(!valid_branch("-x"), "an option, to git");
        for bad in ["a..b", "a b", "a/", "/a", "a//b", "a."] {
            assert!(
                check(&args(&[
                    "--repo",
                    "o/r",
                    "--git-vendor",
                    "v",
                    "--branch",
                    bad
                ]))
                .is_err(),
                "{bad}"
            );
        }
        assert!(
            check(&args(&[
                "--repo",
                "o/r",
                "--git-vendor",
                "v",
                "--branch",
                "lmv/fix-1.2"
            ]))
            .is_ok()
        );
        assert!(
            Wrap::try_parse_from(["x", "img", "--execution-role", "a", "--session-role", "b"])
                .is_err(),
            "no task"
        );
    }

    #[test]
    fn claude_runs_in_the_session_without_a_shell() {
        let a = args(&["--max-turns", "9"]);
        let r = agent_request("e1".into(), &a, "it's $HOME; rm -rf /", None);
        assert_eq!(r.argv[..3], ["claude", "-p", "it's $HOME; rm -rf /"]);
        assert!(r.argv.windows(2).any(|w| w == ["--max-turns", "9"]));
        assert_eq!(
            (r.session.as_deref(), r.cwd.as_deref()),
            (Some("agent"), Some(WORK))
        );
        assert_eq!(r.env["CLAUDE_CODE_USE_BEDROCK"], "1");
        assert_eq!(r.env["ANTHROPIC_MODEL"], "us.anthropic.claude-sonnet-4-6");
        assert!(
            !r.env.keys().any(|k| k.starts_with("AWS_")),
            "the daemon sets the endpoint, not the request"
        );
    }

    #[test]
    fn codex_runs_on_bedrock_with_its_own_configuration() {
        let a = args(&["--agent", "codex"]);
        let r = agent_request("e1".into(), &a, "do it", None);
        assert_eq!(
            r.argv,
            [
                "codex",
                "exec",
                "--skip-git-repo-check",
                "--sandbox",
                "danger-full-access",
                "do it"
            ]
        );
        assert!(
            !r.env
                .keys()
                .any(|k| k.contains("OPENAI") || k.starts_with("AWS_"))
        );
        assert_eq!(
            codex_config("us.openai.gpt-6-astra"),
            "model_provider = \"amazon-bedrock-runtime\"\nmodel = \"us.openai.gpt-6-astra\"\nweb_search = \"disabled\"\n"
        );
        let spec = session_spec(&a, "us-west-2", bedrock_only());
        assert_eq!(spec.allow, ["bedrock-runtime.us-west-2.amazonaws.com:443"]);
    }

    #[test]
    fn kiro_needs_the_callers_key_and_reaches_only_kiro() {
        let a = args(&["--agent", "kiro"]);
        assert!(check_with(&a, None).is_err(), "no KIRO_API_KEY");
        assert!(check_with(&a, Some(" ".into())).is_err());
        let (_, key) = check_with(&a, Some("ksk_test".into())).unwrap();
        let r = agent_request("e1".into(), &a, "do it", key.as_deref());
        assert_eq!(
            r.argv,
            [
                "kiro-cli",
                "chat",
                "--no-interactive",
                "--trust-all-tools",
                "do it"
            ]
        );
        assert_eq!(r.env["KIRO_API_KEY"], "ksk_test");
        let with_model = args(&["--agent", "kiro", "--model", "claude-sonnet-4.6"]);
        let r = agent_request("e1".into(), &with_model, "x", Some("k"));
        assert!(
            r.argv
                .windows(2)
                .any(|w| w == ["--model", "claude-sonnet-4.6"])
        );
        let spec = session_spec(&a, "us-west-2", bedrock_only());
        assert_eq!(
            spec.allow,
            ["*.kiro.dev:443", "q.us-east-1.amazonaws.com:443"]
        );
        // The claude and codex requests never carry the key.
        let claude = agent_request("e1".into(), &args(&[]), "x", Some("k"));
        assert!(!claude.env.contains_key("KIRO_API_KEY"));
    }

    #[test]
    fn bedrock_agents_need_a_session_role_and_models_are_checked() {
        let mut a = args(&[]);
        a.session_role = None;
        assert!(check_with(&a, None).is_err());
        a.agent = AgentKind::Kiro;
        assert!(
            check_with(&a, Some("k".into())).is_ok(),
            "kiro does not use one"
        );
        assert!(check_with(&args(&["--model", "a b"]), None).is_err());
        assert!(check_with(&args(&["--model", "us.openai.gpt-6-astra"]), None).is_ok());
    }

    #[test]
    fn stream_json_renders_as_steps() {
        assert_eq!(
            render(
                r#"{"type":"system","subtype":"init","model":"us.anthropic.claude-sonnet-4-6"}"#
            ),
            ["agent: Claude Code, model us.anthropic.claude-sonnet-4-6"]
        );
        let step = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Let me look.\n"},{"type":"tool_use","name":"Bash","input":{"command":"npm test\nmore"}}]}}"#;
        assert_eq!(render(step), ["Let me look.", "  > Bash npm test"]);
        let done = r#"{"type":"result","subtype":"success","is_error":false,"num_turns":31,"duration_ms":103626,"total_cost_usd":0.451}"#;
        assert_eq!(
            render(done),
            ["agent: done in 31 turns, 104 s, $0.45 at list price"]
        );
        assert!(render(r#"{"type":"user","message":{}}"#).is_empty());
        assert_eq!(render("not json"), ["not json"]);
    }
}
