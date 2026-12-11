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
        required_unless_present_any = ["task_file", "tasks"],
        conflicts_with = "task_file"
    )]
    pub task: Option<String>,
    /// Read the task from a file.
    #[arg(long, value_name = "FILE")]
    pub task_file: Option<PathBuf>,
    /// Run many tasks, each in its own VM: a JSON array of tasks (a string, or an object with
    /// `task` and optional `name`, `branch`, `agent`, `model`), or a text file with one task per
    /// line (`#` lines skipped). The other options apply to every task.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["task", "task_file", "branch", "patch"])]
    pub tasks: Option<PathBuf>,
    /// With --tasks, how many run at once (1 to 16).
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(1..=16))]
    pub parallel: u8,
    /// The task's name in a batch, for labels and the default branch.
    #[arg(skip)]
    pub label: Option<String>,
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
    /// Push the branch and open a pull request against the repository's default branch, with
    /// the task and the agent's summary as its description. The session's token gets
    /// `pull_requests: write` too, so the GitHub App behind --git-vendor needs that permission;
    /// the pull request is opened by the App.
    #[arg(long, conflicts_with = "patch")]
    pub pr: bool,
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

/// Where a run prints: what the agent did on stdout, what `lmv` did on stderr, each line with
/// the task's label when several tasks run at once.
#[derive(Debug, Clone, Default)]
pub struct Out {
    prefix: String,
}

impl Out {
    pub fn labelled(name: &str) -> Self {
        Self {
            prefix: format!("[{name}] "),
        }
    }

    pub fn note(&self, message: String) {
        eprintln!("{}lmv: {message}", self.prefix);
    }

    fn line(&self, text: &str) {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(
            stdout,
            "{}{}",
            self.prefix,
            text.trim_end_matches(['\n', '\r'])
        );
        let _ = stdout.flush();
    }

    fn err_line(&self, text: &str) {
        eprintln!("{}{}", self.prefix, text.trim_end_matches(['\n', '\r']));
    }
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
    if a.pr {
        allow.push("api.github.com:443".into());
    }
    allow.extend(a.allow.iter().cloned());
    let mut permissions = BTreeMap::from([(
        "contents".to_string(),
        if a.push || a.pr { "write" } else { "read" }.to_string(),
    )]);
    if a.pr {
        permissions.insert("pull_requests".into(), "write".into());
    }
    let git = match (&a.repo, &a.git_vendor) {
        (Some(repo), Some(vendor)) => vec![SessionGit {
            host: "github.com".into(),
            repositories: vec![repo.clone()],
            permissions,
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
async fn ensure_installed(daemon: &Daemon, kind: AgentKind, out: &Out) -> Result<()> {
    let check = format!("command -v {}", kind.program());
    let (found, _, _) = capture(daemon, &["/bin/sh", "-c", &check], 30, None).await?;
    if found == 0 {
        return Ok(());
    }
    out.note(format!("installing {} in the VM", kind.program()));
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
    out: &Out,
) -> Result<(bool, Option<String>)> {
    let id = request.id.clone();
    daemon.exec_start(&request).await?;
    let mut follower = daemon.exec_follow(&id);
    let (mut pending, mut ok) = (Vec::<u8>::new(), false);
    let mut summary = None;
    let mut errors = Vec::<u8>::new();
    let mut interrupted = false;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c(), if !interrupted => {
                interrupted = true;
                out.note("stopping the agent".into());
                let _ = daemon.exec_kill(&id).await;
            }
            event = follower.next() => match event? {
                Some(ExecEvent::Stdout(b)) => {
                    pending.extend_from_slice(&b);
                    while let Some(at) = pending.iter().position(|&c| c == b'\n') {
                        let line: Vec<u8> = pending.drain(..=at).collect();
                        let line = String::from_utf8_lossy(&line);
                        if line.contains("\"type\":\"result\"")
                            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&line)
                        {
                            ok = v.get("is_error").and_then(|e| e.as_bool()) == Some(false);
                            summary = v.get("result").and_then(|r| r.as_str()).map(String::from);
                        }
                        if json || kind != AgentKind::Claude {
                            out.line(&line);
                        } else {
                            for l in render(&line) {
                                out.line(&l);
                            }
                        }
                    }
                }
                Some(ExecEvent::Stderr(b)) => {
                    errors.extend_from_slice(&b);
                    while let Some(at) = errors.iter().position(|&c| c == b'\n') {
                        let line: Vec<u8> = errors.drain(..=at).collect();
                        out.err_line(&String::from_utf8_lossy(&line));
                    }
                }
                Some(ExecEvent::Gap { .. }) => {}
                Some(ExecEvent::Exit(result)) => {
                    let _ = daemon.exec_ack(&id).await;
                    if !pending.is_empty() {
                        out.line(&String::from_utf8_lossy(&pending));
                    }
                    if !errors.is_empty() {
                        out.err_line(&String::from_utf8_lossy(&errors));
                    }
                    if result.kind == ExecResultKind::Timeout {
                        out.note("the agent ran out of time".into());
                    }
                    let exited_ok = result.kind == ExecResultKind::Exited && result.code == Some(0);
                    let ok = if kind == AgentKind::Claude { ok } else { exited_ok };
                    return Ok((ok && !interrupted, summary));
                }
                None => return Err(Error::Invalid("the agent's output stream ended without a result".into())),
            },
        }
    }
}

// ----------------------------------------------------------------------- pull requests

/// A clone that failed because the GitHub App's installation lacks a permission the session
/// asked for gets a hint naming it.
fn clone_hint(e: Error, a: &AgentRunArgs) -> Error {
    let text = e.to_string();
    if !text.contains("permissions requested are not granted") {
        return e;
    }
    let wanted = if a.pr {
        "Contents: read and write, and Pull requests: read and write (for --pr)"
    } else if a.push {
        "Contents: read and write (for --push)"
    } else {
        "Contents: read"
    };
    Error::Invalid(format!(
        "{text}\nlmv: the GitHub App's installation must grant {wanted}; after changing the App's \
         permissions, accept them on the installation's page"
    ))
}

fn first_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("changes");
    let mut cut: String = line.chars().take(max).collect();
    if line.chars().count() > max {
        cut.push_str("...");
    }
    cut
}

/// A pull request's description: the task, the agent's own summary when it gave one, and where
/// it ran.
pub fn pr_body(task: &str, summary: Option<&str>, agent: AgentKind, microvm_id: &str) -> String {
    let mut body = format!("## Task\n\n{}\n", task.trim());
    if let Some(s) = summary.map(str::trim).filter(|s| !s.is_empty()) {
        body.push_str(&format!("\n## What the agent says it did\n\n{s}\n"));
    }
    body.push_str(&format!(
        "\n---\nOpened by `lmv agent run` ({}) in Lambda MicroVM `{microvm_id}`.\n",
        agent.program()
    ));
    body
}

/// The pull request's URL, from the API's answer and status.
pub fn pr_result(output: &str) -> Result<String> {
    let (body, status) = output
        .trim_end()
        .rsplit_once('\n')
        .unwrap_or(("", output.trim()));
    let doc: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    match status.trim() {
        "201" => doc
            .get("html_url")
            .and_then(|u| u.as_str())
            .map(String::from)
            .ok_or_else(|| {
                Error::Invalid("GitHub created the pull request but sent no URL".into())
            }),
        code => {
            let message = doc
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or(body.trim());
            let errors = doc
                .get("errors")
                .and_then(|e| e.as_array())
                .map(|e| {
                    e.iter()
                        .filter_map(|x| x.get("message").and_then(|m| m.as_str()))
                        .collect::<Vec<_>>()
                        .join("; ")
                })
                .unwrap_or_default();
            let hint = if code == "403" {
                " (the GitHub App behind --git-vendor needs the Pull requests: read and write permission)"
            } else {
                ""
            };
            Err(Error::Invalid(format!(
                "opening the pull request failed ({code}): {message}{}{hint}",
                if errors.is_empty() {
                    String::new()
                } else {
                    format!(": {errors}")
                }
            )))
        }
    }
}

/// Open the pull request from inside the session, with the session's own git token: the one the
/// vendor minted for this repository, which git's credential helper hands out.
async fn open_pr(
    daemon: &Daemon,
    repo: &str,
    branch: &str,
    base: &str,
    title: &str,
    body: &str,
) -> Result<String> {
    let request = serde_json::json!({ "title": title, "head": branch, "base": base, "body": body })
        .to_string();
    const SCRIPT: &str = r#"tok=$(printf 'protocol=https\nhost=github.com\npath=%s.git\n\n' "$1" | git credential fill | sed -n 's/^password=//p')
[ -n "$tok" ] || { echo "no git credential for $1" >&2; exit 3; }
curl -sS -m 30 -X POST -H "Authorization: Bearer $tok" -H "Accept: application/vnd.github+json" \
  -H "X-GitHub-Api-Version: 2022-11-28" --data-binary "$2" -w '\n%{http_code}' "https://api.github.com/repos/$1/pulls""#;
    let (code, out, err) = capture(
        daemon,
        &["/bin/sh", "-c", SCRIPT, "sh", repo, &request],
        120,
        Some(SESSION),
    )
    .await?;
    if code != 0 {
        return Err(Error::Invalid(format!(
            "opening the pull request failed ({code}): {}",
            err.trim()
        )));
    }
    pr_result(&String::from_utf8_lossy(&out))
}

// ------------------------------------------------------------------------------- run

pub struct Outcome {
    pub microvm_id: String,
    pub ok: bool,
    pub branch: Option<String>,
    /// Whether the agent changed the repository.
    pub changed: bool,
    pub pushed: bool,
    /// The pull request `--pr` opened.
    pub pr_url: Option<String>,
    pub patch: Option<PathBuf>,
    /// From `RunMicrovm` to the end.
    pub seconds: f64,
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
    } else if a.push || a.pr || a.branch.is_some() || a.patch.is_some() {
        return Err(Error::Invalid(
            "--push, --pr, --branch and --patch need --repo".into(),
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

pub async fn run(microvms: &Microvms, a: AgentRunArgs, json: bool, out: &Out) -> Result<Outcome> {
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
    out.note(format!("started {id}"));
    let result = async {
        microvms
            .wait(&id, &["RUNNING"], Duration::from_secs(300))
            .await?;
        let daemon = Daemon::platform(microvms.client().clone(), &id, &started.endpoint);
        daemon.wait_ready(Duration::from_secs(120)).await?;
        ensure_installed(&daemon, a.agent, out).await?;
        let spec = session_spec(&a, microvms.region(), policy);
        daemon.session_put(SESSION, &spec).await?;
        out.note(format!(
            "session ready in {:.0} s: egress {}{}",
            started_at.elapsed().as_secs_f64(),
            if spec.egress == Egress::Allow {
                "allow "
            } else {
                "open"
            },
            spec.allow.join(", ")
        ));
        let short = id
            .trim_start_matches("microvm-")
            .split('-')
            .next()
            .unwrap_or("0")
            .to_string();
        let branch = a.repo.as_ref().map(|_| {
            a.branch.clone().unwrap_or_else(|| match &a.label {
                Some(label) => format!("lmv/agent-{label}-{short}"),
                None => format!("lmv/agent-{short}"),
            })
        });
        match (&a.repo, &branch) {
            (Some(repo), Some(branch)) => {
                let url = format!("https://github.com/{repo}.git");
                step(
                    &daemon,
                    "git clone",
                    &["git", "clone", "--quiet", &url, WORK],
                )
                .await
                .map_err(|e| clone_hint(e, &a))?;
                step(
                    &daemon,
                    "git switch",
                    &["git", "-C", WORK, "switch", "--quiet", "-c", branch],
                )
                .await?;
                out.note(format!("cloned {repo} on branch {branch}"));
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
        // The branch a pull request goes into: the repository's default.
        let base_branch = if a.pr {
            let head = step(
                &daemon,
                "git symbolic-ref",
                &[
                    "git",
                    "-C",
                    WORK,
                    "symbolic-ref",
                    "--short",
                    "refs/remotes/origin/HEAD",
                ],
            )
            .await?;
            let head = String::from_utf8_lossy(&head).trim().to_string();
            head.strip_prefix("origin/").unwrap_or(&head).to_string()
        } else {
            String::new()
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
        let (ok, summary) = run_agent(&daemon, request, a.agent, json, out).await?;

        let (mut pushed, mut patch, mut changed, mut pr_url) = (false, None, false, None);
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
                let message = format!("lmv agent: {}", first_line(&task, 72));
                let mut argv = vec!["git", "-C", WORK];
                argv.extend(GIT_IDENTITY);
                argv.extend(["commit", "--quiet", "-m", &message]);
                step(&daemon, "git commit", &argv).await?;
            }
            if staged.is_empty() && ahead.is_empty() {
                out.note("the agent changed nothing".into());
            } else if a.push || a.pr {
                changed = true;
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
                out.note(format!("pushed https://github.com/{repo}/tree/{branch}"));
                if a.pr {
                    let title = format!("lmv agent: {}", first_line(&task, 72));
                    let body = pr_body(&task, summary.as_deref(), a.agent, &id);
                    let url = open_pr(&daemon, repo, branch, &base_branch, &title, &body).await?;
                    out.note(format!("opened {url}"));
                    pr_url = Some(url);
                } else {
                    out.note(format!(
                        "open a pull request: https://github.com/{repo}/compare/{branch}?expand=1"
                    ));
                }
            } else {
                changed = true;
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
                out.note(format!(
                    "saved the agent's changes to {} (apply with git am)",
                    path.display()
                ));
                patch = Some(path);
            }
        }
        let _ = daemon.session_delete(SESSION).await;
        Ok::<_, Error>(Outcome {
            microvm_id: id.clone(),
            ok,
            branch,
            changed,
            pushed,
            pr_url,
            patch,
            seconds: started_at.elapsed().as_secs_f64(),
        })
    }
    .await;
    if a.keep {
        out.note(format!("kept {id}"));
    } else if let Err(e) = microvms.terminate(&id).await {
        out.note(format!("could not terminate {id}: {e}"));
    } else {
        out.note(format!("terminated {id}"));
    }
    result
}

// ----------------------------------------------------------------------------- batch

/// One task of a batch (`--tasks`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskSpec {
    #[serde(default)]
    pub name: String,
    pub task: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub agent: Option<AgentKind>,
    #[serde(default)]
    pub model: Option<String>,
}

impl<'de> serde::Deserialize<'de> for AgentKind {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        AgentKind::from_str(&text, true).map_err(serde::de::Error::custom)
    }
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum TaskEntry {
    Text(String),
    Spec(TaskSpec),
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Parse a task file: a JSON array of strings or task objects, or one task per line.
/// Tasks without a name are named `t1`, `t2`, ... by position.
pub fn parse_tasks(text: &str) -> Result<Vec<TaskSpec>> {
    let mut tasks: Vec<TaskSpec> = if text.trim_start().starts_with('[') {
        serde_json::from_str::<Vec<TaskEntry>>(text)
            .map_err(|e| {
                Error::Invalid(format!("the task file is not a JSON array of tasks: {e}"))
            })?
            .into_iter()
            .map(|e| match e {
                TaskEntry::Text(task) => TaskSpec {
                    name: String::new(),
                    task,
                    branch: None,
                    agent: None,
                    model: None,
                },
                TaskEntry::Spec(spec) => spec,
            })
            .collect()
    } else {
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| TaskSpec {
                name: String::new(),
                task: l.to_string(),
                branch: None,
                agent: None,
                model: None,
            })
            .collect()
    };
    if tasks.is_empty() {
        return Err(Error::Invalid("the task file has no tasks".into()));
    }
    let mut seen = std::collections::BTreeSet::new();
    for (i, t) in tasks.iter_mut().enumerate() {
        if t.name.is_empty() {
            t.name = format!("t{}", i + 1);
        }
        if !valid_name(&t.name) {
            return Err(Error::Invalid(format!(
                "task name {:?}: 1 to 32 of A-Z, a-z, 0-9, '-' or '_'",
                t.name
            )));
        }
        if !seen.insert(t.name.clone()) {
            return Err(Error::Invalid(format!(
                "task name {:?} is used twice",
                t.name
            )));
        }
    }
    Ok(tasks)
}

/// The arguments of one task: the shared ones, with the task's own.
pub fn task_args(shared: &AgentRunArgs, t: &TaskSpec) -> AgentRunArgs {
    let mut a = shared.clone();
    a.tasks = None;
    a.task = Some(t.task.clone());
    a.task_file = None;
    a.branch = t.branch.clone();
    a.label = Some(t.name.clone());
    if let Some(agent) = t.agent {
        a.agent = agent;
    }
    if t.model.is_some() {
        a.model = t.model.clone();
    }
    a
}

pub struct TaskResult {
    pub name: String,
    pub agent: AgentKind,
    pub outcome: Result<Outcome>,
}

/// Run every task of `--tasks`, `--parallel` at a time, each in its own VM. Every task is
/// checked before any VM starts.
pub async fn run_batch(
    microvms: &Microvms,
    shared: AgentRunArgs,
    json: bool,
) -> Result<Vec<TaskResult>> {
    use futures_util::StreamExt;
    let path = shared
        .tasks
        .clone()
        .ok_or_else(|| Error::Invalid("no --tasks".into()))?;
    let tasks = parse_tasks(&std::fs::read_to_string(&path)?)?;
    let runs: Vec<(String, AgentRunArgs)> = tasks
        .iter()
        .map(|t| (t.name.clone(), task_args(&shared, t)))
        .collect();
    for (name, a) in &runs {
        check(a).map_err(|e| Error::Invalid(format!("task {name}: {e}")))?;
    }
    let mut branches = std::collections::BTreeSet::new();
    for (name, a) in &runs {
        if let Some(b) = &a.branch
            && !branches.insert(b.clone())
        {
            return Err(Error::Invalid(format!(
                "task {name}: branch {b} is used by another task"
            )));
        }
    }
    eprintln!(
        "lmv: {} tasks, {} at a time",
        runs.len(),
        usize::from(shared.parallel).min(runs.len())
    );
    let results = futures_util::stream::iter(runs)
        .map(|(name, a)| async move {
            let out = Out::labelled(&name);
            let agent = a.agent;
            let outcome = run(microvms, a, json, &out).await;
            if let Err(e) = &outcome {
                out.note(format!("failed: {e}"));
            }
            TaskResult {
                name,
                agent,
                outcome,
            }
        })
        .buffer_unordered(usize::from(shared.parallel))
        .collect::<Vec<_>>()
        .await;
    let order: Vec<String> = tasks.into_iter().map(|t| t.name).collect();
    let mut results = results;
    results.sort_by_key(|r| order.iter().position(|n| *n == r.name));
    Ok(results)
}

/// The batch's summary, one row per task.
pub fn summary(results: &[TaskResult]) -> String {
    let rows: Vec<[String; 5]> = results
        .iter()
        .map(|r| {
            let (status, secs, what) = match &r.outcome {
                Ok(o) => (
                    if o.ok { "done" } else { "failed" }.to_string(),
                    format!("{:.0} s", o.seconds),
                    if let Some(url) = &o.pr_url {
                        format!("pull request {url}")
                    } else if o.pushed {
                        format!("pushed {}", o.branch.as_deref().unwrap_or(""))
                    } else if let Some(p) = &o.patch {
                        format!("patch {}", p.display())
                    } else if o.changed {
                        "changed".into()
                    } else {
                        "no changes".into()
                    },
                ),
                Err(e) => (
                    "error".into(),
                    "-".into(),
                    e.to_string().chars().take(80).collect(),
                ),
            };
            [
                r.name.clone(),
                r.agent.program().to_string(),
                status,
                secs,
                what,
            ]
        })
        .collect();
    let head = ["task", "agent", "result", "time", "output"].map(String::from);
    let widths: Vec<usize> = (0..5)
        .map(|i| {
            rows.iter()
                .chain([&head])
                .map(|r| r[i].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let fmt = |r: &[String; 5]| {
        r.iter()
            .enumerate()
            .map(|(i, c)| {
                if i == 4 {
                    c.clone()
                } else {
                    format!("{c:<w$}", w = widths[i])
                }
            })
            .collect::<Vec<_>>()
            .join("  ")
    };
    let mut out = fmt(&head);
    for r in &rows {
        out.push('\n');
        out.push_str(&fmt(r));
    }
    out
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
    fn a_pull_request_needs_write_access_and_the_api() {
        let a = args(&["--repo", "o/r", "--git-vendor", "v", "--pr"]);
        assert!(check_with(&a, None).is_ok());
        let spec = session_spec(&a, "us-west-2", bedrock_only());
        assert_eq!(spec.git[0].permissions["contents"], "write");
        assert_eq!(spec.git[0].permissions["pull_requests"], "write");
        assert!(spec.allow.contains(&"api.github.com:443".to_string()));
        let plain = session_spec(
            &args(&["--repo", "o/r", "--git-vendor", "v"]),
            "us-west-2",
            bedrock_only(),
        );
        assert!(!plain.git[0].permissions.contains_key("pull_requests"));
        assert!(!plain.allow.iter().any(|h| h.starts_with("api.github.com")));
        assert!(check_with(&args(&["--pr"]), None).is_err(), "needs --repo");
        assert!(
            Wrap::try_parse_from([
                "x",
                "img",
                "--task",
                "t",
                "--pr",
                "--patch",
                "p",
                "--execution-role",
                "a"
            ])
            .is_err()
        );
    }

    #[test]
    fn a_missing_app_permission_gets_a_hint() {
        let refused = || {
            Error::Invalid("git clone failed (128): the vendor refused: GitHub 422 on POST /app/installations/1/access_tokens: The permissions requested are not granted to this installation.".into())
        };
        let pr = clone_hint(
            refused(),
            &args(&["--repo", "o/r", "--git-vendor", "v", "--pr"]),
        )
        .to_string();
        assert!(
            pr.contains("Pull requests: read and write (for --pr)") && pr.contains("accept them"),
            "{pr}"
        );
        let push = clone_hint(
            refused(),
            &args(&["--repo", "o/r", "--git-vendor", "v", "--push"]),
        )
        .to_string();
        assert!(
            push.contains("Contents: read and write (for --push)")
                && !push.contains("Pull requests")
        );
        let other = clone_hint(
            Error::Invalid("git clone failed (128): no route".into()),
            &args(&[]),
        )
        .to_string();
        assert!(!other.contains("lmv: the GitHub App"));
    }

    #[test]
    fn pull_requests_describe_the_task_and_what_the_agent_did() {
        let body = pr_body(
            "Fix the flaky test\nin sdks/node",
            Some("Fixed a race in the helper."),
            AgentKind::Claude,
            "microvm-1",
        );
        assert!(body.starts_with("## Task\n\nFix the flaky test\nin sdks/node\n"));
        assert!(body.contains("## What the agent says it did\n\nFixed a race in the helper."));
        assert!(body.contains("`lmv agent run` (claude) in Lambda MicroVM `microvm-1`"));
        assert!(!pr_body("t", None, AgentKind::Codex, "m").contains("What the agent"));
        assert_eq!(first_line("\n  Fix it  \nmore", 72), "Fix it");
        assert_eq!(
            first_line(&"x".repeat(80), 72),
            format!("{}...", "x".repeat(72))
        );
    }

    #[test]
    fn the_api_answer_gives_the_url_or_the_reason() {
        let created = "{\"html_url\": \"https://github.com/o/r/pull/7\", \"number\": 7}\n201";
        assert_eq!(pr_result(created).unwrap(), "https://github.com/o/r/pull/7");
        let denied = pr_result("{\"message\": \"Resource not accessible by integration\"}\n403")
            .unwrap_err()
            .to_string();
        assert!(
            denied.contains("403")
                && denied.contains("not accessible")
                && denied.contains("Pull requests"),
            "{denied}"
        );
        let exists = pr_result(r#"{"message": "Validation Failed", "errors": [{"message": "A pull request already exists for o:b."}]}
422"#)
            .unwrap_err()
            .to_string();
        assert!(
            exists.contains("Validation Failed: A pull request already exists"),
            "{exists}"
        );
        assert!(pr_result("").is_err());
    }

    #[test]
    fn task_files_are_json_or_one_task_per_line() {
        let json = r#"["fix the test", {"name": "docs", "task": "write docs", "agent": "codex",
                       "branch": "lmv/docs", "model": "us.openai.gpt-6-astra"}]"#;
        let tasks = parse_tasks(json).unwrap();
        assert_eq!(
            (tasks[0].name.as_str(), tasks[0].task.as_str()),
            ("t1", "fix the test")
        );
        assert_eq!(tasks[1].name, "docs");
        assert_eq!(tasks[1].agent, Some(AgentKind::Codex));
        assert_eq!(tasks[1].branch.as_deref(), Some("lmv/docs"));
        let lines = parse_tasks("# comment\nfirst task\n\n  second task  \n").unwrap();
        assert_eq!(
            lines
                .iter()
                .map(|t| (t.name.as_str(), t.task.as_str()))
                .collect::<Vec<_>>(),
            [("t1", "first task"), ("t2", "second task")]
        );
        assert!(parse_tasks("# nothing\n").is_err());
        assert!(
            parse_tasks(r#"[{"name": "a", "task": "x"}, {"name": "a", "task": "y"}]"#).is_err(),
            "a name twice"
        );
        assert!(parse_tasks(r#"[{"name": "a b", "task": "x"}]"#).is_err());
        assert!(parse_tasks(r#"[{"task": "x", "agent": "gemini"}]"#).is_err());
        assert!(
            parse_tasks(r#"[{"task": "x", "pirority": 1}]"#).is_err(),
            "unknown field"
        );
    }

    #[test]
    fn each_task_gets_the_shared_options_and_its_own() {
        let mut shared = args(&[
            "--repo",
            "o/r",
            "--git-vendor",
            "v",
            "--push",
            "--allow",
            "pypi.org",
        ]);
        shared.task = None;
        shared.tasks = Some(PathBuf::from("tasks.json"));
        let t = TaskSpec {
            name: "docs".into(),
            task: "write docs".into(),
            branch: None,
            agent: Some(AgentKind::Codex),
            model: None,
        };
        let a = task_args(&shared, &t);
        assert_eq!(a.task.as_deref(), Some("write docs"));
        assert!(a.tasks.is_none() && a.push && a.allow == ["pypi.org"]);
        assert_eq!(
            (a.agent, a.label.as_deref()),
            (AgentKind::Codex, Some("docs"))
        );
        assert!(check_with(&a, None).is_ok());
        // --tasks replaces --task and the per-run options.
        assert!(
            Wrap::try_parse_from([
                "x",
                "img",
                "--tasks",
                "f",
                "--execution-role",
                "a",
                "--session-role",
                "b"
            ])
            .is_ok()
        );
        assert!(
            Wrap::try_parse_from([
                "x",
                "img",
                "--tasks",
                "f",
                "--task",
                "t",
                "--execution-role",
                "a"
            ])
            .is_err()
        );
        assert!(
            Wrap::try_parse_from([
                "x",
                "img",
                "--tasks",
                "f",
                "--parallel",
                "17",
                "--execution-role",
                "a"
            ])
            .is_err()
        );
    }

    #[test]
    fn the_summary_has_a_row_per_task() {
        let ok = Outcome {
            microvm_id: "m1".into(),
            ok: true,
            branch: Some("lmv/agent-docs-1".into()),
            changed: true,
            pushed: true,
            pr_url: None,
            patch: None,
            seconds: 61.4,
        };
        let results = [
            TaskResult {
                name: "docs".into(),
                agent: AgentKind::Claude,
                outcome: Ok(ok),
            },
            TaskResult {
                name: "t2".into(),
                agent: AgentKind::Codex,
                outcome: Err(Error::Invalid("boom".into())),
            },
        ];
        let table = summary(&results);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(
            lines[0].starts_with("task  agent   result  time  output"),
            "{table}"
        );
        assert!(
            lines[1].contains("docs")
                && lines[1].contains("done")
                && lines[1].contains("61 s")
                && lines[1].ends_with("pushed lmv/agent-docs-1")
        );
        assert!(
            lines[2].contains("codex") && lines[2].contains("error") && lines[2].contains("boom")
        );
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
