//! `lbx skill install`: writes the lambox agent skill, which is embedded in this binary, into
//! an agent's skills folder. It needs no AWS region or credentials and no network.
//!
//! The skill is the generated `skills/lambox/` directory. `FILES` embeds it; the test
//! `embedded_files_are_the_files_on_disk` fails when the list and the directory differ, and
//! `agent_files.py --check` (part of `make check`) fails when the directory is stale.

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use lambox::{Error, Result};

/// The skill's folder name, which is also its `name` in `SKILL.md`.
const NAME: &str = "lambox";

/// Every file of the skill, relative to its folder.
const FILES: [(&str, &str); 6] = [
    ("SKILL.md", include_str!("../../../skills/lambox/SKILL.md")),
    (
        "references/commands.md",
        include_str!("../../../skills/lambox/references/commands.md"),
    ),
    (
        "references/exit-codes.md",
        include_str!("../../../skills/lambox/references/exit-codes.md"),
    ),
    (
        "references/sdks.md",
        include_str!("../../../skills/lambox/references/sdks.md"),
    ),
    (
        "references/troubleshooting.md",
        include_str!("../../../skills/lambox/references/troubleshooting.md"),
    ),
    (
        "references/workflows.md",
        include_str!("../../../skills/lambox/references/workflows.md"),
    ),
];

#[derive(Debug, Subcommand)]
pub enum SkillCommand {
    /// Write the lambox agent skill, embedded in this binary, into an agent's skills folder.
    ///
    /// The skill goes to `<skills folder>/lambox`: `~/.claude/skills`, `~/.kiro/skills` or
    /// `~/.agents/skills` (Codex) with --global, and the same folders under the current
    /// repository's root with --project. An existing copy that differs is left alone unless
    /// you pass --force, which replaces the whole `lambox` folder. Needs no AWS credentials.
    Install(InstallArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Agent {
    ClaudeCode,
    KiroCli,
    Codex,
}

impl Agent {
    /// The skills folder, relative to the home directory or the repository root. Kiro and
    /// Codex read `.agents/skills` too; Codex reads only it.
    fn folder(self) -> [&'static str; 2] {
        match self {
            Agent::ClaudeCode => [".claude", "skills"],
            Agent::KiroCli => [".kiro", "skills"],
            Agent::Codex => [".agents", "skills"],
        }
    }

    fn name(self) -> &'static str {
        match self {
            Agent::ClaudeCode => "claude-code",
            Agent::KiroCli => "kiro-cli",
            Agent::Codex => "codex",
        }
    }
}

#[derive(Debug, Clone, Args)]
#[allow(clippy::struct_excessive_bools)] // independent flags
pub struct InstallArgs {
    /// Whose skills folder to write to.
    #[arg(long, value_enum, default_value = "claude-code")]
    agent: Agent,
    /// Write to this skills folder instead (the skill lands in PATH/lambox). The path is used
    /// as given: absolute paths and symlinks are followed. Only a path with `..` is refused,
    /// to catch typos.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["agent", "global", "project"])]
    dir: Option<PathBuf>,
    /// Install under your home directory, for every project. The default.
    #[arg(long, conflicts_with = "project")]
    global: bool,
    /// Install under the current repository's root (the nearest parent with a `.git`, else
    /// the current directory).
    #[arg(long)]
    project: bool,
    /// Replace an existing copy that differs.
    #[arg(long)]
    force: bool,
    /// Print the skill's files to stdout and write nothing.
    #[arg(long, conflicts_with_all = ["agent", "dir", "global", "project", "force"])]
    print: bool,
}

/// Where the skill goes: the skills folder, and the agent when it was chosen by name.
#[derive(Debug, PartialEq, Eq)]
struct Target {
    skills: PathBuf,
    agent: Option<Agent>,
    scope: &'static str,
}

/// Nothing here reads the environment, so tests pass their own `home` and `cwd`.
fn target(args: &InstallArgs, home: Option<&Path>, cwd: &Path) -> Result<Target> {
    if let Some(dir) = &args.dir {
        if dir.components().any(|c| c == Component::ParentDir) {
            return Err(Error::Usage(format!(
                "--dir {} contains `..`; give the skills folder without it",
                dir.display()
            )));
        }
        return Ok(Target {
            skills: cwd.join(dir),
            agent: None,
            scope: "dir",
        });
    }
    let (root, scope) = if args.project {
        (repo_root(cwd), "project")
    } else {
        let home = home.ok_or_else(|| {
            Error::Usage("no home directory: HOME is not set; use --dir or --project".into())
        })?;
        (home.to_path_buf(), "global")
    };
    Ok(Target {
        skills: args.agent.folder().iter().fold(root, |p, c| p.join(c)),
        agent: Some(args.agent),
        scope,
    })
}

fn repo_root(cwd: &Path) -> PathBuf {
    cwd.ancestors()
        .find(|p| p.join(".git").exists())
        .unwrap_or(cwd)
        .to_path_buf()
}

fn home_dir() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// An I/O error that names the path it happened at; a bare `Permission denied` does not.
fn io_at(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
    move |e| {
        Error::Io(std::io::Error::new(
            e.kind(),
            format!("{}: {e}", path.display()),
        ))
    }
}

/// How an installed copy compares with the embedded one.
#[derive(Debug, PartialEq, Eq)]
enum State {
    Missing,
    Same,
    /// Files that are absent, changed or not part of the skill.
    Differs(Vec<String>),
}

fn compare(dir: &Path) -> Result<State> {
    if std::fs::symlink_metadata(dir).is_err() {
        return Ok(State::Missing);
    }
    if !dir.is_dir() {
        return Ok(State::Differs(vec!["not a folder".into()]));
    }
    let mut diffs = Vec::new();
    for (rel, text) in FILES {
        match std::fs::read(dir.join(rel)) {
            Ok(bytes) if bytes == text.as_bytes() => {}
            Ok(_) => diffs.push(format!("changed: {rel}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                diffs.push(format!("missing: {rel}"));
            }
            Err(e) => return Err(io_at(&dir.join(rel))(e)),
        }
    }
    let mut extra = Vec::new();
    list_files(dir, dir, &mut extra)?;
    diffs.extend(
        extra
            .into_iter()
            .filter(|r| !FILES.iter().any(|(f, _)| f == r))
            .map(|r| format!("extra: {r}")),
    );
    Ok(if diffs.is_empty() {
        State::Same
    } else {
        State::Differs(diffs)
    })
}

/// Files under `dir` as `/`-separated paths relative to `root`. A path that is not a
/// directory yields nothing, and symlinks are not followed.
fn list_files(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry.map_err(io_at(dir))?;
        let path = entry.path();
        if entry.file_type().map_err(io_at(&path))?.is_dir() {
            list_files(root, &path, out)?;
        } else if let Ok(rel) = path.strip_prefix(root) {
            let parts: Vec<_> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect();
            out.push(parts.join("/"));
        }
    }
    out.sort();
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) -> std::io::Result<()> {
    Ok(())
}

/// Write the whole skill into a fresh sibling folder, then move it into place, so a reader
/// sees the old copy or the new one and never half of either. Directories get 0755, files 0644.
fn write_skill(skills: &Path, dest: &Path, replace: bool) -> Result<()> {
    std::fs::create_dir_all(skills).map_err(io_at(skills))?;
    let stage = skills.join(format!(".{NAME}.new-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stage);
    let result = stage_and_swap(&stage, dest, replace);
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&stage);
    }
    result
}

fn stage_and_swap(stage: &Path, dest: &Path, replace: bool) -> Result<()> {
    std::fs::create_dir(stage).map_err(io_at(stage))?;
    for (rel, text) in FILES {
        let path = stage.join(rel);
        let parent = path.parent().unwrap_or(stage);
        std::fs::create_dir_all(parent).map_err(io_at(parent))?;
        set_mode(parent, 0o755).map_err(io_at(parent))?;
        std::fs::write(&path, text).map_err(io_at(&path))?;
        set_mode(&path, 0o644).map_err(io_at(&path))?;
    }
    if !replace {
        // Fails when something appeared at `dest` since the comparison; a rename onto an
        // empty directory would succeed on Unix, so check first.
        if std::fs::symlink_metadata(dest).is_ok() {
            return Err(Error::Invalid(format!(
                "{} appeared while installing; not overwriting it",
                dest.display()
            )));
        }
        std::fs::rename(stage, dest).map_err(io_at(dest))?;
        return Ok(());
    }
    let old = dest.with_file_name(format!(".{NAME}.old-{}", std::process::id()));
    std::fs::rename(dest, &old).map_err(io_at(dest))?;
    if let Err(e) = std::fs::rename(stage, dest) {
        let _ = std::fs::rename(&old, dest);
        return Err(io_at(dest)(e));
    }
    // A symlink (as `npx skills` leaves) is removed itself; its target is not touched.
    if std::fs::symlink_metadata(&old).is_ok_and(|m| m.is_dir()) {
        let _ = std::fs::remove_dir_all(&old);
    } else {
        let _ = std::fs::remove_file(&old);
    }
    Ok(())
}

/// What `install` did.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Installed { replaced: bool },
    Unchanged,
}

fn install(args: &InstallArgs, t: &Target) -> Result<(PathBuf, Outcome)> {
    let dest = t.skills.join(NAME);
    let outcome = match compare(&dest)? {
        State::Same => Outcome::Unchanged,
        State::Missing => {
            write_skill(&t.skills, &dest, false)?;
            Outcome::Installed { replaced: false }
        }
        State::Differs(diffs) if !args.force => {
            return Err(Error::Invalid(format!(
                "{} differs from the skill in lbx {} ({}); not overwriting it. Pass --force to replace it. After upgrading lbx, an older copy of the skill differs too, so updating it needs --force.",
                dest.display(),
                env!("CARGO_PKG_VERSION"),
                diffs.join(", ")
            )));
        }
        State::Differs(_) => {
            write_skill(&t.skills, &dest, true)?;
            Outcome::Installed { replaced: true }
        }
    };
    Ok((dest, outcome))
}

pub fn dispatch(cmd: &SkillCommand, json: bool) -> Result<()> {
    let SkillCommand::Install(args) = cmd;
    if args.print {
        return print(json);
    }
    let cwd = std::env::current_dir()?;
    let t = target(args, home_dir().as_deref(), &cwd)?;
    let (dest, outcome) = install(args, &t)?;
    let version = env!("CARGO_PKG_VERSION");
    let (event, replaced) = match outcome {
        Outcome::Installed { replaced } => ("installed", replaced),
        Outcome::Unchanged => ("unchanged", false),
    };
    let files: Vec<String> = FILES
        .iter()
        .map(|(rel, _)| dest.join(rel).display().to_string())
        .collect();
    if event == "unchanged" {
        eprintln!(
            "lbx: {} already has the skill from lbx {version}",
            dest.display()
        );
    } else {
        let mut text = format!(
            "lbx: installed the lambox skill {version} in {}",
            dest.display()
        );
        if replaced {
            text.push_str(" (replaced a copy that differed)");
        }
        for f in &files {
            let _ = write!(text, "\nlbx: wrote {f}");
        }
        eprintln!("{text}");
    }
    if json {
        println!(
            "{}",
            serde_json::json!({
                "event": event,
                "version": version,
                "agent": t.agent.map(Agent::name),
                "scope": t.scope,
                "path": dest.display().to_string(),
                "replaced": replaced,
                "files": if event == "unchanged" { Vec::new() } else { files },
            })
        );
    }
    Ok(())
}

fn print(json: bool) -> Result<()> {
    if json {
        let files: Vec<_> = FILES
            .iter()
            .map(|(path, content)| serde_json::json!({"path": path, "content": content}))
            .collect();
        println!(
            "{}",
            serde_json::json!({"event": "printed", "version": env!("CARGO_PKG_VERSION"), "files": files})
        );
    } else {
        for (path, content) in FILES {
            println!("==> {NAME}/{path} <==\n{content}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrap {
        #[command(flatten)]
        args: InstallArgs,
    }

    fn args(argv: &[&str]) -> InstallArgs {
        let mut full = vec!["x"];
        full.extend(argv);
        Wrap::try_parse_from(full).unwrap().args
    }

    fn refused(argv: &[&str]) -> bool {
        let mut full = vec!["x"];
        full.extend(argv);
        Wrap::try_parse_from(full).is_err()
    }

    /// A fresh scratch directory under the system temp dir.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lbx-skill-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn at(skills: &Path) -> Target {
        Target {
            skills: skills.to_path_buf(),
            agent: None,
            scope: "dir",
        }
    }

    #[test]
    fn embedded_files_are_the_files_on_disk() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../skills")
            .join(NAME);
        let mut disk = Vec::new();
        list_files(&root, &root, &mut disk).unwrap();
        let mut embedded: Vec<_> = FILES.iter().map(|(p, _)| (*p).to_string()).collect();
        embedded.sort();
        assert_eq!(
            disk, embedded,
            "FILES must list every file of skills/lambox"
        );
        for (rel, text) in FILES {
            assert_eq!(
                std::fs::read_to_string(root.join(rel)).unwrap(),
                text,
                "{rel}"
            );
        }
    }

    #[test]
    fn each_agent_gets_its_folder_globally_and_in_the_project() {
        let home = Path::new("/h");
        let repo = scratch("repo");
        std::fs::create_dir(repo.join(".git")).unwrap();
        let deep = repo.join("a/b");
        std::fs::create_dir_all(&deep).unwrap();
        for (agent, rel) in [
            ("claude-code", ".claude/skills"),
            ("kiro-cli", ".kiro/skills"),
            ("codex", ".agents/skills"),
        ] {
            let g = target(&args(&["--agent", agent]), Some(home), &deep).unwrap();
            assert_eq!((g.skills, g.scope), (home.join(rel), "global"));
            let p = target(&args(&["--agent", agent, "--project"]), Some(home), &deep).unwrap();
            assert_eq!((p.skills, p.scope), (repo.join(rel), "project"));
        }
        let default = target(&args(&[]), Some(home), &deep).unwrap();
        assert_eq!(default.skills, home.join(".claude/skills"));
    }

    #[test]
    fn project_outside_a_repository_uses_the_current_directory() {
        let cwd = scratch("norepo");
        let t = target(&args(&["--project"]), None, &cwd).unwrap();
        assert_eq!(t.skills, cwd.join(".claude/skills"));
    }

    #[test]
    fn global_without_a_home_is_a_usage_error() {
        let e = target(&args(&[]), None, Path::new("/")).unwrap_err();
        assert!(matches!(e, Error::Usage(_)), "{e}");
    }

    #[test]
    fn dir_refuses_parent_components() {
        for bad in ["../x", "a/../../x", "/tmp/a/..", ".."] {
            let e = target(&args(&["--dir", bad]), None, Path::new("/cwd")).unwrap_err();
            assert!(matches!(e, Error::Usage(_)), "{bad}: {e}");
        }
        let ok = target(&args(&["--dir", "a/b"]), None, Path::new("/cwd")).unwrap();
        assert_eq!(ok.skills, Path::new("/cwd/a/b"));
        let abs = target(&args(&["--dir", "/x/skills"]), None, Path::new("/cwd")).unwrap();
        assert_eq!(abs.skills, Path::new("/x/skills"));
    }

    #[test]
    fn dir_help_does_not_promise_containment() {
        use clap::CommandFactory;
        let cmd = Wrap::command();
        let help = cmd
            .get_arguments()
            .find(|a| a.get_id() == "dir")
            .and_then(|a| a.get_long_help().or(a.get_help()))
            .unwrap()
            .to_string();
        assert!(
            help.contains("as given") && help.contains("symlinks"),
            "{help}"
        );
    }

    #[test]
    fn io_errors_name_the_path() {
        let skills = scratch("ioerr");
        // A folder where SKILL.md should be makes the read fail with something other than NotFound.
        let dest = skills.join(NAME);
        std::fs::create_dir_all(dest.join("SKILL.md")).unwrap();
        let e = compare(&dest).unwrap_err();
        assert!(matches!(e, Error::Io(_)), "{e}");
        assert!(
            e.to_string()
                .contains(&dest.join("SKILL.md").display().to_string()),
            "{e}"
        );
        // A file where the skills folder should be.
        let blocked = skills.join("blocked");
        std::fs::write(&blocked, "x").unwrap();
        let e = write_skill(&blocked, &blocked.join(NAME), false).unwrap_err();
        assert!(matches!(e, Error::Io(_)), "{e}");
        assert!(
            e.to_string().contains(&blocked.display().to_string()),
            "{e}"
        );
    }

    #[test]
    fn flags_that_contradict_each_other_are_refused() {
        assert!(refused(&["--dir", "d", "--agent", "codex"]));
        assert!(refused(&["--dir", "d", "--project"]));
        assert!(refused(&["--global", "--project"]));
        assert!(refused(&["--print", "--force"]));
        assert!(refused(&["--print", "--dir", "d"]));
        assert!(refused(&["--agent", "gemini"]));
    }

    #[test]
    fn installs_every_file_then_reports_unchanged() {
        let skills = scratch("fresh").join("skills");
        let a = args(&[]);
        let (dest, out) = install(&a, &at(&skills)).unwrap();
        assert_eq!(out, Outcome::Installed { replaced: false });
        assert_eq!(dest, skills.join(NAME));
        for (rel, text) in FILES {
            assert_eq!(std::fs::read_to_string(dest.join(rel)).unwrap(), text);
        }
        assert_eq!(compare(&dest).unwrap(), State::Same);
        let (_, again) = install(&a, &at(&skills)).unwrap();
        assert_eq!(again, Outcome::Unchanged);
        let leftovers: Vec<_> = std::fs::read_dir(&skills).unwrap().collect();
        assert_eq!(leftovers.len(), 1, "no staging folder is left behind");
    }

    #[cfg(unix)]
    #[test]
    fn modes_are_0755_for_folders_and_0644_for_files() {
        use std::os::unix::fs::PermissionsExt;
        let skills = scratch("modes").join("skills");
        let (dest, _) = install(&args(&[]), &at(&skills)).unwrap();
        let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(dest.clone()), 0o755);
        assert_eq!(mode(dest.join("references")), 0o755);
        assert_eq!(mode(dest.join("SKILL.md")), 0o644);
    }

    #[test]
    fn a_different_copy_is_not_overwritten_without_force() {
        let skills = scratch("noforce");
        let dest = skills.join(NAME);
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("SKILL.md"), "mine").unwrap();
        std::fs::write(dest.join("notes.txt"), "keep").unwrap();
        let e = install(&args(&[]), &at(&skills)).unwrap_err();
        let msg = e.to_string();
        assert!(matches!(e, Error::Invalid(_)), "{msg}");
        assert!(
            msg.contains("changed: SKILL.md") && msg.contains("missing: references/commands.md")
        );
        assert!(
            msg.contains("extra: notes.txt") && msg.contains("--force"),
            "{msg}"
        );
        assert!(msg.contains("After upgrading lbx"), "{msg}");
        assert_eq!(
            std::fs::read_to_string(dest.join("SKILL.md")).unwrap(),
            "mine"
        );
        assert!(dest.join("notes.txt").exists());
    }

    #[test]
    fn force_replaces_the_folder_and_drops_stale_files() {
        let skills = scratch("force");
        let dest = skills.join(NAME);
        std::fs::create_dir_all(dest.join("references")).unwrap();
        std::fs::write(dest.join("SKILL.md"), "old").unwrap();
        std::fs::write(dest.join("references/gone.md"), "stale").unwrap();
        let (_, out) = install(&args(&["--force"]), &at(&skills)).unwrap();
        assert_eq!(out, Outcome::Installed { replaced: true });
        assert_eq!(compare(&dest).unwrap(), State::Same);
        assert!(!dest.join("references/gone.md").exists());
        assert_eq!(std::fs::read_dir(&skills).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn force_replaces_a_symlink_and_leaves_its_target_alone() {
        let skills = scratch("symlink");
        let elsewhere = skills.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("SKILL.md"), "theirs").unwrap();
        std::os::unix::fs::symlink(&elsewhere, skills.join(NAME)).unwrap();
        assert!(install(&args(&[]), &at(&skills)).is_err());
        install(&args(&["--force"]), &at(&skills)).unwrap();
        assert!(
            !std::fs::symlink_metadata(skills.join(NAME))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(elsewhere.join("SKILL.md")).unwrap(),
            "theirs"
        );
    }

    #[test]
    fn a_file_where_the_folder_goes_is_not_overwritten() {
        let skills = scratch("file");
        std::fs::write(skills.join(NAME), "a file").unwrap();
        assert!(install(&args(&[]), &at(&skills)).is_err());
        assert_eq!(
            std::fs::read_to_string(skills.join(NAME)).unwrap(),
            "a file"
        );
    }

    #[test]
    fn something_that_appeared_at_the_destination_is_not_overwritten() {
        let skills = scratch("race");
        let dest = skills.join(NAME);
        std::fs::create_dir_all(&dest).unwrap();
        let e = write_skill(&skills, &dest, false).unwrap_err();
        assert!(matches!(e, Error::Invalid(_)), "{e}");
        // The failed attempt removed its staging folder.
        assert_eq!(std::fs::read_dir(&skills).unwrap().count(), 1);
        assert!(std::fs::read_dir(&dest).unwrap().next().is_none());
    }

    #[test]
    fn force_replaces_a_plain_file_without_leaving_the_old_one() {
        let skills = scratch("forcefile");
        std::fs::write(skills.join(NAME), "a file").unwrap();
        install(&args(&["--force"]), &at(&skills)).unwrap();
        assert_eq!(compare(&skills.join(NAME)).unwrap(), State::Same);
        assert_eq!(std::fs::read_dir(&skills).unwrap().count(), 1);
    }
}
