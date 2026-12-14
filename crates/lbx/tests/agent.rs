//! `lbx agent run`: the whole flow against a local control plane and a daemon in this process.
//!
//! The daemon is real, but what it runs is not the agent's tools: the VM wrapper runs a script
//! the test names in place of each command (see `fake_vm`), so no git, no agent and no
//! network is involved. The tests see what the CLI asked for in `Vm::execs`.
#![cfg(target_os = "linux")]

mod support;

use std::sync::Arc;

use serde_json::Value;
use support::*;

const ROLE: &str = "arn:aws:iam::123456789012:role/exec";
const SESSION_ROLE: &str = "arn:aws:iam::123456789012:role/session";

/// What the fake VM does for each command the CLI sends.
#[derive(Clone)]
struct Behavior {
    /// Whether the agent's program is already in the image.
    installed: bool,
    install_fails: bool,
    clone_stderr: Option<&'static str>,
    /// Whether the agent changed the repository.
    changes: bool,
    /// Commits the agent made itself (`git log` output).
    commits: &'static str,
    /// The shell script that is the agent.
    agent: String,
    /// What the pull request call prints.
    pr_output: &'static str,
}

const CLAUDE_OK: &str = r#"printf '%s\n' \
 '{"type":"system","subtype":"init","model":"m1"}' \
 '{"type":"assistant","message":{"content":[{"type":"text","text":"hello"},{"type":"tool_use","name":"Bash","input":{"command":"ls -l\nmore"}}]}}' \
 '{"type":"result","is_error":false,"result":"all done","duration_ms":2000,"num_turns":3,"total_cost_usd":0.5}'"#;

impl Default for Behavior {
    fn default() -> Self {
        Self {
            installed: true,
            install_fails: false,
            clone_stderr: None,
            changes: false,
            commits: "",
            agent: CLAUDE_OK.into(),
            pr_output: "{\"html_url\":\"https://github.com/o/r/pull/7\"}\n201",
        }
    }
}

fn script(b: Behavior) -> fake_vm::Script {
    Arc::new(move |argv: &[String]| {
        let program = argv.first()?.as_str();
        let body = argv.get(2).map(String::as_str).unwrap_or_default();
        let shell = |s: &str| Some(s.to_string());
        match program {
            "/bin/sh" if body.starts_with("command -v ") => {
                shell(if b.installed { "exit 0" } else { "exit 1" })
            }
            "/bin/sh" if body.contains("npm install") || body.contains("dnf install") => {
                shell(if b.install_fails {
                    "echo 'npm ERR! no network' >&2; exit 5"
                } else {
                    "exit 0"
                })
            }
            "/bin/sh" if body.contains("git credential fill") => {
                Some(format!("printf '%s' '{}'", b.pr_output))
            }
            "/bin/sh" if body.contains(".codex") => shell("true"),
            "mkdir" => shell("true"),
            "claude" | "codex" | "kiro-cli" => Some(b.agent.clone()),
            "git" => {
                let sub = argv.iter().skip(1).find(|a| {
                    [
                        "clone",
                        "switch",
                        "rev-parse",
                        "symbolic-ref",
                        "add",
                        "diff",
                        "log",
                        "commit",
                        "push",
                        "format-patch",
                    ]
                    .contains(&a.as_str())
                })?;
                match sub.as_str() {
                    "clone" => match b.clone_stderr {
                        Some(e) => Some(format!("echo '{e}' >&2; exit 128")),
                        None => shell("true"),
                    },
                    "rev-parse" => shell("echo abc123"),
                    "symbolic-ref" => shell("echo origin/main"),
                    "diff" if b.changes => shell("printf 'diff --git a/f b/f\\n'"),
                    "log" => Some(format!("printf '%s' '{}'", b.commits)),
                    "format-patch" => shell("printf 'From abc123\\nthe patch\\n'"),
                    _ => shell("true"),
                }
            }
            _ => None,
        }
    })
}

async fn world(b: Behavior) -> (fake_vm::Vm, Stub) {
    let vm = fake_vm::start(Some(script(b))).await;
    let cp = control_plane_with(vm.endpoint(), true);
    (vm, cp)
}

fn agent_args<'a>(extra: &[&'a str]) -> Vec<&'a str> {
    let mut a = vec![
        "agent",
        "run",
        "demo",
        "--task",
        "fix the bug",
        "--execution-role",
        ROLE,
        "--session-role",
        SESSION_ROLE,
    ];
    a.extend(extra);
    a
}

fn argvs(vm: &fake_vm::Vm) -> Vec<Vec<String>> {
    vm.execs()
        .iter()
        .map(|e| {
            e["argv"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect()
        })
        .collect()
}

fn terminated(cp: &Stub) -> bool {
    cp.requests().iter().any(|r| r.method == "DELETE")
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_runs_in_a_fenced_session_and_its_work_is_rendered() {
    let (vm, cp) = world(Behavior::default()).await;
    let out = lbx(&cp, &agent_args(&[])).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(
        out.stdout.lines().collect::<Vec<_>>(),
        [
            "agent: Claude Code, model m1",
            "hello",
            "  > Bash ls -l",
            "agent: done in 3 turns, 2 s, $0.50 at list price",
        ]
    );
    for want in [
        "started m-1",
        "session ready in",
        "egress allow bedrock-runtime.us-west-2",
        "terminated m-1",
    ] {
        assert!(out.stderr.contains(want), "{want}: {}", out.stderr);
    }
    assert!(terminated(&cp));
    // The run asked for the execution role and a limit of the timeout plus 900 s.
    let run = cp
        .requests()
        .into_iter()
        .find(|r| r.method == "POST" && r.path == format!("{API}/microvms"))
        .unwrap()
        .json();
    assert_eq!(run["executionRoleArn"], ROLE);
    assert_eq!(run["maximumDurationInSeconds"], 1800 + 900);
    // The session: fenced to Bedrock, with the session role and a narrowing policy.
    let sessions = vm.sessions();
    let spec = &sessions[0];
    assert_eq!(spec["egress"], "allow");
    assert_eq!(
        spec["allow"][0],
        "bedrock-runtime.us-west-2.amazonaws.com:443"
    );
    assert_eq!(spec["aws"]["role_arn"], SESSION_ROLE);
    assert!(
        spec["aws"]["policy"]
            .as_str()
            .unwrap()
            .contains("bedrock:InvokeModel")
    );
    assert_eq!(
        sessions.last().unwrap(),
        &Value::Null,
        "the session is deleted"
    );
    // The agent got the task and the model environment.
    let execs = vm.execs();
    let agent = execs.iter().find(|e| e["argv"][0] == "claude").unwrap();
    assert_eq!(agent["argv"][2], "fix the bug");
    assert_eq!(agent["session"], "agent");
    assert_eq!(agent["env"]["CLAUDE_CODE_USE_BEDROCK"], "1");
    assert_eq!(agent["timeout_sec"], 1800);
}

#[tokio::test(flavor = "multi_thread")]
async fn json_mode_passes_the_agents_lines_through_and_ends_with_an_event() {
    let (_vm, cp) = world(Behavior::default()).await;
    let out = lbx(
        &cp,
        &["--json"]
            .iter()
            .copied()
            .chain(agent_args(&[]))
            .collect::<Vec<_>>(),
    )
    .run()
    .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let lines = out.json_lines();
    assert_eq!(lines[0]["type"], "system");
    let last = lines.last().unwrap();
    assert_eq!(last["event"], "agent");
    assert_eq!(
        (last["ok"].as_bool(), last["microvmId"].as_str()),
        (Some(true), Some("m-1"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_reports_an_error_makes_the_command_fail() {
    let (_vm, cp) = world(Behavior {
        agent: r#"echo '{"type":"result","is_error":true,"subtype":"error_max_turns","num_turns":50}'; echo oops >&2"#
            .into(),
        ..Behavior::default()
    })
    .await;
    let out = lbx(&cp, &agent_args(&[])).run().await;
    assert_eq!(out.code, 1);
    assert!(
        out.stdout.contains("agent: failed (error_max_turns)"),
        "{}",
        out.stdout
    );
    assert!(out.stderr.contains("oops"), "{}", out.stderr);
    assert!(terminated(&cp));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_agent_is_installed_first_and_a_failed_install_stops_the_run() {
    let (vm, cp) = world(Behavior {
        installed: false,
        ..Behavior::default()
    })
    .await;
    let out = lbx(&cp, &agent_args(&[])).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("installing claude in the VM"),
        "{}",
        out.stderr
    );
    assert!(argvs(&vm).iter().any(|a| a[2].contains("npm install -g")));

    let (_vm, cp) = world(Behavior {
        installed: false,
        install_fails: true,
        ..Behavior::default()
    })
    .await;
    let out = lbx(&cp, &agent_args(&[])).run().await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr
            .contains("installing claude failed (5): npm ERR! no network"),
        "{}",
        out.stderr
    );
    assert!(terminated(&cp), "the VM is terminated after a failure");
}

#[tokio::test(flavor = "multi_thread")]
async fn keep_leaves_the_vm_running() {
    let (_vm, cp) = world(Behavior::default()).await;
    let out = lbx(&cp, &agent_args(&["--keep"])).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stderr.contains("kept m-1"), "{}", out.stderr);
    assert!(!terminated(&cp));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_runs_out_of_time_is_reported() {
    let (_vm, cp) = world(Behavior {
        agent: "echo started; exec sleep 30".into(),
        ..Behavior::default()
    })
    .await;
    let out = lbx(&cp, &agent_args(&["--timeout", "1"])).run().await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("the agent ran out of time"),
        "{}",
        out.stderr
    );
    assert!(out.stdout.contains("started"), "{}", out.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_stops_the_agent_and_still_ends_the_vm() {
    let (_vm, cp) = world(Behavior {
        agent: "echo started; exec sleep 30".into(),
        ..Behavior::default()
    })
    .await;
    let mut child = lbx(&cp, &agent_args(&[])).spawn();
    let mut out = std::io::BufReader::new(child.take_stdout());
    let mut line = String::new();
    tokio::task::block_in_place(|| {
        std::io::BufRead::read_line(&mut out, &mut line).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
    });
    assert_eq!(line.trim(), "started");
    child.signal("INT");
    assert_eq!(tokio::task::block_in_place(|| child.wait_code()), 1);
    assert!(terminated(&cp));
}

// ------------------------------------------------------------------------ repositories

fn repo_args<'a>(extra: &[&'a str]) -> Vec<&'a str> {
    let mut a = agent_args(&["--repo", "o/r", "--git-vendor", "vendor-fn"]);
    a.extend(extra);
    a
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_are_saved_as_a_patch_by_default() {
    let (vm, cp) = world(Behavior {
        changes: true,
        ..Behavior::default()
    })
    .await;
    let dir = scratch("agent-patch");
    let patch = dir.join("out.patch");
    let out = lbx(&cp, &repo_args(&["--patch", &patch.display().to_string()]))
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(&patch).unwrap(),
        "From abc123\nthe patch\n"
    );
    assert!(
        out.stderr.contains("cloned o/r on branch lbx/agent-m"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("(apply with git am)"), "{}", out.stderr);
    let spec = &vm.sessions()[0];
    assert_eq!(spec["git"][0]["host"], "github.com");
    assert_eq!(spec["git"][0]["repositories"][0], "o/r");
    assert_eq!(spec["git"][0]["permissions"]["contents"], "read");
    assert_eq!(spec["git"][0]["vendor"], "vendor-fn");
    assert!(
        spec["allow"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a == "github.com:443")
    );
    let all = argvs(&vm);
    assert!(all.iter().any(|a| a.contains(&"commit".to_string())
        && a.iter().any(|x| x.starts_with("lbx agent: fix the bug"))));
    assert!(!all.iter().any(|a| a.contains(&"push".to_string())));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_default_patch_name_follows_the_branch() {
    let (_vm, cp) = world(Behavior {
        changes: true,
        ..Behavior::default()
    })
    .await;
    let dir = scratch("agent-patch-default");
    let out = lbx(&cp, &repo_args(&["--branch", "feature/x"]))
        .cwd(&dir)
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(dir.join("feature-x.patch").is_file(), "{}", out.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn push_commits_and_pushes_the_branch() {
    let (vm, cp) = world(Behavior {
        changes: true,
        ..Behavior::default()
    })
    .await;
    let out = lbx(&cp, &repo_args(&["--push", "--branch", "fix/it"]))
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stderr
            .contains("pushed https://github.com/o/r/tree/fix/it"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("compare/fix/it?expand=1"),
        "{}",
        out.stderr
    );
    assert_eq!(
        vm.sessions()[0]["git"][0]["permissions"]["contents"],
        "write"
    );
    let all = argvs(&vm);
    let push = all
        .iter()
        .find(|a| a.contains(&"push".to_string()))
        .unwrap();
    assert_eq!(push.last().unwrap(), "HEAD:refs/heads/fix/it");
    let out = lbx(
        &cp,
        &["--json"]
            .iter()
            .copied()
            .chain(repo_args(&["--push"]))
            .collect::<Vec<_>>(),
    )
    .run()
    .await;
    let last = out.json_lines().pop().unwrap();
    assert_eq!(last["pushed"], true);
    assert_eq!(last["branch"], "lbx/agent-m");
}

#[tokio::test(flavor = "multi_thread")]
async fn pr_opens_a_pull_request_with_the_task_and_summary() {
    let (vm, cp) = world(Behavior {
        changes: true,
        ..Behavior::default()
    })
    .await;
    let out = lbx(&cp, &repo_args(&["--pr"])).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("opened https://github.com/o/r/pull/7"),
        "{}",
        out.stderr
    );
    let spec = &vm.sessions()[0];
    assert_eq!(spec["git"][0]["permissions"]["pull_requests"], "write");
    assert!(
        spec["allow"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a == "api.github.com:443")
    );
    let all = argvs(&vm);
    let call = all
        .iter()
        .find(|a| a[2].contains("git credential fill"))
        .unwrap();
    assert_eq!(call[4], "o/r");
    let request: Value = serde_json::from_str(&call[5]).unwrap();
    assert_eq!(request["base"], "main");
    assert_eq!(request["head"], "lbx/agent-m");
    assert!(request["body"].as_str().unwrap().contains("all done"));
    let out = lbx(
        &cp,
        &["--json"]
            .iter()
            .copied()
            .chain(repo_args(&["--pr"]))
            .collect::<Vec<_>>(),
    )
    .run()
    .await;
    assert_eq!(
        out.json_lines().pop().unwrap()["pullRequest"],
        "https://github.com/o/r/pull/7"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_pull_request_is_an_error_and_the_vm_is_still_ended() {
    let (_vm, cp) = world(Behavior {
        changes: true,
        pr_output: "{\"message\":\"Forbidden\"}\n403",
        ..Behavior::default()
    })
    .await;
    let out = lbx(&cp, &repo_args(&["--pr"])).run().await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr
            .contains("opening the pull request failed (403): Forbidden"),
        "{}",
        out.stderr
    );
    assert!(terminated(&cp));
}

#[tokio::test(flavor = "multi_thread")]
async fn no_changes_means_nothing_is_pushed() {
    let (vm, cp) = world(Behavior::default()).await;
    let out = lbx(&cp, &repo_args(&["--push"])).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains("the agent changed nothing"),
        "{}",
        out.stderr
    );
    assert!(!argvs(&vm).iter().any(|a| a.contains(&"push".to_string())));
}

#[tokio::test(flavor = "multi_thread")]
async fn commits_the_agent_made_itself_are_pushed_without_a_new_commit() {
    let (vm, cp) = world(Behavior {
        commits: "abc fix",
        ..Behavior::default()
    })
    .await;
    let out = lbx(&cp, &repo_args(&["--push"])).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let all = argvs(&vm);
    assert!(all.iter().any(|a| a.contains(&"push".to_string())));
    assert!(!all.iter().any(|a| a.contains(&"commit".to_string())));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_clone_refused_for_permissions_names_the_missing_permission() {
    let (_vm, cp) = world(Behavior {
        clone_stderr: Some("the permissions requested are not granted to this installation"),
        ..Behavior::default()
    })
    .await;
    for (flag, want) in [
        ("--pr", "Contents: read and write, and Pull requests"),
        ("--push", "Contents: read and write (for --push)"),
    ] {
        let out = lbx(&cp, &repo_args(&[flag])).run().await;
        assert_eq!(out.code, 1);
        assert!(out.stderr.contains(want), "{}", out.stderr);
    }
    let out = lbx(&cp, &repo_args(&[])).run().await;
    assert!(out.stderr.contains("Contents: read"), "{}", out.stderr);
    let (_vm, cp) = world(Behavior {
        clone_stderr: Some("fatal: repository not found"),
        ..Behavior::default()
    })
    .await;
    let out = lbx(&cp, &repo_args(&[])).run().await;
    assert!(
        out.stderr
            .contains("git clone failed (128): fatal: repository not found"),
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("installation must grant"),
        "{}",
        out.stderr
    );
}

// ------------------------------------------------------------------- other agents

#[tokio::test(flavor = "multi_thread")]
async fn codex_gets_its_configuration_and_its_output_passes_through() {
    let (vm, cp) = world(Behavior {
        agent: "echo codex says hi; exit 0".into(),
        ..Behavior::default()
    })
    .await;
    let out = lbx(&cp, &agent_args(&["--agent", "codex", "--model", "m-x"]))
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout.trim(), "codex says hi");
    let all = argvs(&vm);
    let config = all.iter().find(|a| a[2].contains(".codex")).unwrap();
    assert!(config[4].contains("model = \"m-x\""), "{config:?}");
    let failing = Behavior {
        agent: "echo bad; exit 2".into(),
        ..Behavior::default()
    };
    let (_vm, cp) = world(failing).await;
    let out = lbx(&cp, &agent_args(&["--agent", "codex"])).run().await;
    assert_eq!(out.code, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn kiro_needs_its_api_key_and_gets_it_only_in_the_agents_environment() {
    let (vm, cp) = world(Behavior {
        agent: "echo kiro done".into(),
        ..Behavior::default()
    })
    .await;
    let args = vec![
        "agent",
        "run",
        "demo",
        "--task",
        "t",
        "--execution-role",
        ROLE,
        "--agent",
        "kiro",
    ];
    let out = lbx(&cp, &args).run().await;
    assert_eq!(out.code, 2, "a usage error");
    assert!(
        out.stderr.contains("--agent kiro needs KIRO_API_KEY"),
        "{}",
        out.stderr
    );
    let out = lbx(&cp, &args).env("KIRO_API_KEY", "key-123").run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let execs = vm.execs();
    let kiro = execs.iter().find(|e| e["argv"][0] == "kiro-cli").unwrap();
    assert_eq!(kiro["env"]["KIRO_API_KEY"], "key-123");
    assert!(
        execs
            .iter()
            .filter(|e| e["argv"][0] != "kiro-cli")
            .all(|e| e["env"].get("KIRO_API_KEY").is_none())
    );
    assert_eq!(vm.sessions()[0]["allow"][0], "*.kiro.dev:443");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_arguments_are_checked_before_a_vm_starts() {
    let cp = control_plane("http://127.0.0.1:1".into());
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (
            vec![
                "agent",
                "run",
                "demo",
                "--task",
                "t",
                "--execution-role",
                ROLE,
            ],
            "uses Bedrock: give --session-role",
        ),
        (agent_args(&["--repo", "bad"]), "is not OWNER/NAME"),
        (agent_args(&["--repo", "o/r"]), "--repo needs --git-vendor"),
        (agent_args(&["--branch", "x"]), "need --repo"),
        (
            repo_args(&["--branch", "bad..name"]),
            "is not a branch name",
        ),
        (agent_args(&["--model", "bad model"]), "is not a model id"),
        (
            agent_args(&["--task-file", "/nonexistent/task"])
                .into_iter()
                .filter(|a| *a != "--task" && *a != "fix the bug")
                .collect(),
            "No such file",
        ),
    ];
    for (args, want) in cases {
        let out = lbx(&cp, &args).run().await;
        // A file that cannot be read is an I/O failure; the rest are usage errors.
        let status = if want == "No such file" { 1 } else { 2 };
        assert_eq!(out.code, status, "{args:?}");
        assert!(out.stderr.contains(want), "{want}: {}", out.stderr);
    }
    assert!(!cp.requests().iter().any(|r| r.method == "POST"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_policy_file_replaces_the_default_narrowing() {
    let (vm, cp) = world(Behavior::default()).await;
    let dir = scratch("agent-policy");
    let policy = dir.join("policy.json");
    std::fs::write(&policy, "{\"Version\":\"2012-10-17\",\"Statement\":[]}").unwrap();
    let out = lbx(
        &cp,
        &agent_args(&[
            "--session-policy",
            &policy.display().to_string(),
            "--egress",
            "open",
            "--allow",
            "pypi.org",
        ]),
    )
    .run()
    .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let spec = &vm.sessions()[0];
    assert_eq!(
        spec["aws"]["policy"],
        "{\"Version\":\"2012-10-17\",\"Statement\":[]}"
    );
    assert_eq!(spec["egress"], "open");
    assert!(out.stderr.contains("egress open"), "{}", out.stderr);
}

// -------------------------------------------------------------------------- batches

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_runs_every_task_and_prints_a_summary() {
    let (vm, cp) = world(Behavior::default()).await;
    let dir = scratch("agent-batch");
    let tasks = dir.join("tasks.json");
    std::fs::write(
        &tasks,
        r#"["first task", {"name": "second", "task": "second task", "agent": "codex"}]"#,
    )
    .unwrap();
    let t = tasks.display().to_string();
    let out = lbx(
        &cp,
        &[
            "agent",
            "run",
            "demo",
            "--tasks",
            &t,
            "--execution-role",
            ROLE,
            "--session-role",
            SESSION_ROLE,
            "--parallel",
            "2",
        ],
    )
    .run()
    .await;
    assert_eq!(out.code, 0, "{}\n{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("2 tasks, 2 at a time"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("[t1] lbx: started m-1"),
        "{}",
        out.stderr
    );
    assert!(out.stdout.contains("[t1] hello"), "{}", out.stdout);
    let table: Vec<&str> = out
        .stdout
        .lines()
        .filter(|l| l.contains("done") && l.contains("no changes"))
        .collect();
    assert_eq!(table.len(), 2, "{}", out.stdout);
    assert!(
        out.stdout.contains("task    agent   result"),
        "{}",
        out.stdout
    );
    assert_eq!(
        vm.execs()
            .iter()
            .filter(|e| e["argv"][0] == "codex")
            .count(),
        1
    );

    let out = lbx(
        &cp,
        &[
            "--json",
            "agent",
            "run",
            "demo",
            "--tasks",
            &t,
            "--execution-role",
            ROLE,
            "--session-role",
            SESSION_ROLE,
        ],
    )
    .run()
    .await;
    let events: Vec<Value> = out
        .json_lines()
        .into_iter()
        .filter(|v| v["event"] == "agent")
        .collect();
    assert_eq!(
        events
            .iter()
            .map(|e| e["task"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["t1", "second"]
    );
    assert!(events.iter().all(|e| e["ok"] == true));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_with_a_failing_task_exits_1_and_checks_everything_first() {
    let (_vm, cp) = world(Behavior {
        agent: "echo bad; exit 2".into(),
        ..Behavior::default()
    })
    .await;
    let dir = scratch("agent-batch-fail");
    let tasks = dir.join("tasks.txt");
    std::fs::write(&tasks, "# a comment\nonly task\n\n").unwrap();
    let t = tasks.display().to_string();
    let base = [
        "agent",
        "run",
        "demo",
        "--tasks",
        t.as_str(),
        "--execution-role",
        ROLE,
        "--session-role",
        SESSION_ROLE,
        "--agent",
        "codex",
    ];
    let out = lbx(&cp, &base).run().await;
    assert_eq!(out.code, 1, "{}", out.stderr);
    assert!(out.stdout.contains("failed"), "{}", out.stdout);

    let out = lbx(
        &cp,
        &[
            "--json",
            "agent",
            "run",
            "demo",
            "--tasks",
            &t,
            "--execution-role",
            ROLE,
            "--session-role",
            SESSION_ROLE,
            "--agent",
            "codex",
        ],
    )
    .run()
    .await;
    assert_eq!(out.json_lines()[0]["ok"], false);

    // Every task is checked before any VM starts.
    std::fs::write(
        &tasks,
        r#"[{"name": "a", "task": "x", "branch": "b"}, {"name": "b", "task": "y", "branch": "b"}]"#,
    )
    .unwrap();
    let before = cp.requests().len();
    let mut args = base.to_vec();
    args.extend(["--repo", "o/r", "--git-vendor", "v"]);
    let out = lbx(&cp, &args).run().await;
    assert!(
        out.stderr
            .contains("task b: branch b is used by another task"),
        "{}",
        out.stderr
    );
    assert_eq!(cp.requests().len(), before);
    for (text, want) in [
        ("[]", "the task file has no tasks"),
        ("[1]", "not a JSON array of tasks"),
        (
            r#"[{"name": "bad name", "task": "x"}]"#,
            "task name \"bad name\"",
        ),
        (
            r#"[{"name": "a", "task": "x"}, {"name": "a", "task": "y"}]"#,
            "is used twice",
        ),
        (
            r#"["x", {"name": "z", "task": "y", "agent": "kiro"}]"#,
            "--agent kiro needs KIRO_API_KEY",
        ),
    ] {
        std::fs::write(&tasks, text).unwrap();
        let out = lbx(&cp, &base).run().await;
        assert_eq!(out.code, 2, "{text}");
        assert!(out.stderr.contains(want), "{want}: {}", out.stderr);
    }
}
