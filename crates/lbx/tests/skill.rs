//! `lbx skill install` as a user runs it: the binary, a temporary HOME, no AWS settings.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lbx-skill-it-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `lbx` with an empty environment except HOME, so nothing of the developer's AWS setup is read.
fn lbx(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lbx"))
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .output()
        .unwrap()
}

/// Coverage builds drop a `.profraw` file in the working directory, so look for skill folders.
fn assert_nothing_written(home: &Path) {
    for entry in std::fs::read_dir(home).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(
            !matches!(name.to_str(), Some(".claude" | ".kiro" | ".agents")),
            "{name:?} was written"
        );
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn installs_for_each_agent_under_home_and_reports_paths() {
    let home = scratch("home");
    for (agent, rel) in [
        ("claude-code", ".claude/skills"),
        ("kiro-cli", ".kiro/skills"),
        ("codex", ".agents/skills"),
    ] {
        let out = lbx(&home, &home, &["skill", "install", "--agent", agent]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        let dir = home.join(rel).join("lambox");
        assert!(dir.join("SKILL.md").is_file() && dir.join("references/commands.md").is_file());
        let err = text(&out.stderr);
        assert!(
            err.contains(&dir.join("SKILL.md").display().to_string()),
            "{err}"
        );
        assert!(err.contains(env!("CARGO_PKG_VERSION")), "{err}");
    }
    // No agent named: Claude Code.
    let again = lbx(&home, &home, &["skill", "install"]);
    assert_eq!(again.status.code(), Some(0));
    assert!(text(&again.stderr).contains("already has the skill"));
}

#[test]
fn json_describes_what_was_written_and_exit_codes_follow_the_contract() {
    let home = scratch("json");
    let out = lbx(
        &home,
        &home,
        &["--json", "skill", "install", "--agent", "kiro-cli"],
    );
    assert_eq!(out.status.code(), Some(0));
    let v: Value = serde_json::from_str(text(&out.stdout).trim()).unwrap();
    assert_eq!(v["event"], "installed");
    assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        (v["agent"].as_str(), v["scope"].as_str()),
        (Some("kiro-cli"), Some("global"))
    );
    assert_eq!(v["files"].as_array().unwrap().len(), 6);
    assert_eq!(v["replaced"], false);

    let same = lbx(
        &home,
        &home,
        &["--json", "skill", "install", "--agent", "kiro-cli"],
    );
    let v: Value = serde_json::from_str(text(&same.stdout).trim()).unwrap();
    assert_eq!(v["event"], "unchanged");

    // A different copy: exit 1, one JSON error line, nothing overwritten.
    let skill = home.join(".kiro/skills/lambox/SKILL.md");
    std::fs::write(&skill, "mine").unwrap();
    let refused = lbx(
        &home,
        &home,
        &["--json", "skill", "install", "--agent", "kiro-cli"],
    );
    assert_eq!(refused.status.code(), Some(1));
    let e: Value = serde_json::from_str(text(&refused.stderr).trim()).unwrap();
    assert_eq!(
        (e["code"].as_str(), e["exitCode"].as_i64()),
        (Some("E_INVALID"), Some(1))
    );
    assert_eq!(std::fs::read_to_string(&skill).unwrap(), "mine");

    let forced = lbx(
        &home,
        &home,
        &[
            "--json", "skill", "install", "--agent", "kiro-cli", "--force",
        ],
    );
    let v: Value = serde_json::from_str(text(&forced.stdout).trim()).unwrap();
    assert_eq!(
        (v["event"].as_str(), v["replaced"].as_bool()),
        (Some("installed"), Some(true))
    );
    assert_ne!(std::fs::read_to_string(&skill).unwrap(), "mine");
}

#[test]
fn project_installs_at_the_repository_root_and_dir_in_the_given_folder() {
    let home = scratch("proj-home");
    let repo = scratch("proj-repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("src/deep")).unwrap();
    let out = lbx(
        &home,
        &repo.join("src/deep"),
        &["skill", "install", "--agent", "codex", "--project"],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(repo.join(".agents/skills/lambox/SKILL.md").is_file());
    assert!(!home.join(".agents").exists());

    let out = lbx(
        &home,
        &repo,
        &["skill", "install", "--dir", "custom/skills"],
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(repo.join("custom/skills/lambox/SKILL.md").is_file());
}

#[test]
fn dir_with_parent_components_is_refused_with_the_usage_status() {
    let outer = scratch("trav");
    let home = outer.join("home");
    std::fs::create_dir(&home).unwrap();
    let out = lbx(
        &home,
        &home,
        &["--json", "skill", "install", "--dir", "../escape"],
    );
    assert_eq!(out.status.code(), Some(2));
    let e: Value = serde_json::from_str(text(&out.stderr).trim()).unwrap();
    assert_eq!(e["code"], "E_USAGE");
    assert!(!outer.join("escape").exists());
}

#[test]
fn print_writes_files_to_stdout_and_nothing_to_disk() {
    let home = scratch("print");
    let out = lbx(&home, &home, &["skill", "install", "--print"]);
    assert_eq!(out.status.code(), Some(0));
    let s = text(&out.stdout);
    assert!(
        s.contains("==> lambox/SKILL.md <==") && s.contains("name: lambox"),
        "{s}"
    );
    assert_nothing_written(&home);

    let out = lbx(&home, &home, &["--json", "skill", "install", "--print"]);
    let v: Value = serde_json::from_str(text(&out.stdout).trim()).unwrap();
    assert_eq!(v["event"], "printed");
    assert_eq!(v["files"].as_array().unwrap().len(), 6);
    assert_nothing_written(&home);
}

#[test]
fn contradicting_flags_exit_2() {
    let home = scratch("usage");
    let out = lbx(&home, &home, &["skill", "install", "--print", "--force"]);
    assert_eq!(out.status.code(), Some(2));
}
