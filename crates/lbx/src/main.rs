//! `lbx`: the standalone CLI for Lambda MicroVMs, and the binary SAM CLI launches for
//! `sam microvm`.
//!
//! The VM commands work on any MicroVM whose image runs `lambox-init`, whoever started it.
//! Reaching a VM takes the same AWS permissions as `CreateMicrovmAuthToken` for that VM.

//! Plugin mode: when SAM CLI launches `lbx` for `sam microvm <cmd>` it sets `SAM_PLUGIN_API`
//! and `SAM_CONTEXT_FILE` (any other caller can pass `--context`). `lbx` then takes the
//! region, profile, output mode and `run` defaults from the context, and `run` can pick the
//! image from the template's `microvm_images`. A flag typed on the command line always wins.

mod agent;
mod contract;
mod cp;
mod exec;
mod forward;
mod home;
mod image;
#[cfg(test)]
mod portable_tests;
mod progress;
mod schema;
mod signals;
mod skill;
mod ssh;
mod sync;
mod watch;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::parser::ValueSource;
use clap::{ArgMatches, Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use lambox::proto::{HomeFlush, HomeInfo};
use lambox::{Daemon, Error, Info, Microvms, Result, RunOptions};
use lambox_plugin::Context;

/// The footer of `lbx --help`; `docs/book/src/reference/exit-codes.md` has the full table.
const EXIT_CODES: &str = "\
Exit codes:
  0  success
  1  failure with no more specific code
  2  usage: the command line or a setting is wrong
  3  AWS credentials missing, expired or invalid
  4  access denied
  5  throttled: wait and run it again
  6  not found: the VM, image, version or path does not exist
  7  timed out waiting for a state
  8  the platform or the VM's daemon failed or could not be reached

`exec` and `agent run` exit with the remote command's own status when it ran
(124 for --timeout), so a status above can also be the command's. With --json an
`lbx` failure is one JSON object on stderr: code, message, retryable, hint.";

#[derive(Debug, Parser)]
#[command(
    name = "lbx",
    version,
    about = "CLI for AWS Lambda MicroVMs",
    after_help = EXIT_CODES
)]
struct Cli {
    #[command(flatten)]
    global: Global,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Args)]
struct Global {
    /// AWS region. Defaults to the AWS configuration.
    #[arg(long, global = true)]
    region: Option<String>,
    /// AWS profile.
    #[arg(long, global = true)]
    profile: Option<String>,
    /// Print JSON instead of text: results as one JSON object per line on stdout, a failure
    /// as one JSON object on stderr. Also set by `SAM_OUTPUT_MODE=json` or `LAMBOX_OUTPUT_MODE=json`.
    #[arg(long, global = true)]
    json: bool,
    /// A SAM CLI plugin context file (schema 1) to take the project's settings from. SAM CLI
    /// passes its own as `SAM_CONTEXT_FILE`; `LAMBOX_CONTEXT_FILE` also works.
    #[arg(long, global = true, value_name = "FILE")]
    context: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
struct RunArgs {
    /// Image name or ARN, or in plugin mode the template's logical ID. Optional when the
    /// template has exactly one MicroVM image.
    image: Option<String>,
    /// The app's own run-hook payload, delivered to its /run hook.
    #[arg(long)]
    payload: Option<String>,
    /// Seconds without outside traffic before the VM suspends.
    #[arg(long, default_value_t = 900)]
    idle_timeout: i32,
    /// Seconds a suspended VM is kept before it ends.
    #[arg(long, default_value_t = 300)]
    suspended_for: i32,
    /// Do not resume a suspended VM when a request arrives.
    #[arg(long)]
    no_auto_resume: bool,
    /// Most seconds the VM may live.
    #[arg(long, default_value_t = 3600)]
    max_duration: i32,
    /// A network connector ARN for outbound traffic. Repeatable. In plugin mode, defaults to
    /// the connectors the template's image declares.
    #[arg(long = "egress-connector", value_name = "ARN")]
    egress_connector: Vec<String>,
    /// The IAM role the VM runs as. Its credentials reach the guest through the metadata
    /// service; without one the VM has no AWS access and no runtime logs. You need
    /// iam:PassRole on it.
    #[arg(long, env = "LAMBOX_EXECUTION_ROLE", value_name = "ARN")]
    execution_role: Option<String>,
    /// Return once the platform accepts the VM, without waiting for the daemon.
    #[arg(long)]
    no_wait: bool,
    /// The image version to start. Default: the image's latest active version.
    #[arg(long, value_name = "VERSION")]
    image_version: Option<String>,
    #[command(flatten)]
    home: home::HomeArgs,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start a MicroVM from an image and wait until its daemon is ready. Prints the id.
    Run(Box<RunArgs>),
    /// List MicroVMs in the region.
    List,
    /// Show one MicroVM, and its persistent home when a running VM has one.
    Get { id: String },
    /// Report the daemon's health and protocol version.
    Health { id: String },
    /// Suspend a MicroVM.
    Suspend {
        id: String,
        #[arg(long)]
        wait: bool,
        /// Write a generation of the VM's persistent home first, even if nothing changed. The
        /// VM is not suspended when the flush fails.
        #[arg(long)]
        flush: bool,
    },
    /// Resume a suspended MicroVM.
    Resume {
        id: String,
        #[arg(long)]
        wait: bool,
    },
    /// Terminate a MicroVM.
    Terminate {
        id: String,
        /// Write a generation of the VM's persistent home first, even if nothing changed. The
        /// VM is not terminated when the flush fails.
        #[arg(long)]
        flush: bool,
    },
    /// Run a command in a MicroVM. Exits with the command's status.
    Exec {
        id: String,
        /// Forward this terminal's stdin to the command.
        #[arg(short, long)]
        interactive: bool,
        #[arg(long)]
        cwd: Option<String>,
        /// KEY=VALUE, added to an otherwise empty environment. Repeatable.
        #[arg(short, long = "env", value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// Start from the image's environment instead of an empty one.
        #[arg(long)]
        inherit_env: bool,
        #[arg(short, long)]
        user: Option<String>,
        /// Seconds before the daemon stops the command.
        #[arg(long)]
        timeout: Option<u32>,
        /// The program and its arguments.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Copy files or directories: `lbx cp ./src ID:/workspace` or `lbx cp ID:/out ./out`.
    Cp {
        source: String,
        destination: String,
        /// Create missing parent directories of a file's destination in the VM.
        #[arg(short, long)]
        parents: bool,
    },
    /// Push a local directory into a VM, sending only what changed: `lbx sync ./src ID:/workspace`.
    ///
    /// The contents of LOCAL go into the VM's directory (like `rsync -a LOCAL/ DEST`), which
    /// is created when missing. Files matched by `.gitignore` files in the tree, and `.git`,
    /// are left out. A symlink is sent as a symlink; one that points outside LOCAL is skipped.
    Sync {
        /// The local directory.
        local: PathBuf,
        /// `ID:/absolute/dir` in the VM.
        destination: String,
        /// Keep running: sync again after each change, until Ctrl-C.
        #[arg(short, long)]
        watch: bool,
        /// Wait this long after the last change before syncing, in milliseconds.
        #[arg(long, default_value_t = 200, value_name = "MS", requires = "watch")]
        debounce: u64,
        /// Remove files in the VM's directory that LOCAL does not have (never anything outside it).
        #[arg(long)]
        delete: bool,
        /// Show what would be sent and removed, and change nothing.
        #[arg(short = 'n', long, conflicts_with = "watch")]
        dry_run: bool,
        /// Compare file contents (SHA-256) instead of size and modification time.
        #[arg(short, long)]
        checksum: bool,
        /// Leave out paths matching this .gitignore-style pattern. Repeatable.
        #[arg(long, value_name = "PATTERN")]
        exclude: Vec<String>,
        /// Send paths matching this pattern even when .gitignore or --exclude leaves them out.
        /// To bring back a path inside an ignored directory, include the directory too.
        #[arg(long, value_name = "PATTERN")]
        include: Vec<String>,
        /// Do not read .gitignore files (`.git` and --exclude still apply).
        #[arg(long)]
        no_gitignore: bool,
        /// Send paths matching this pattern with mode 0755. Only where files have no
        /// permission bits (Windows), which sends `.exe`, `.com`, `.bat`, `.cmd`, `.ps1` and
        /// `.sh` files as 0755 and the rest as 0644. On Linux and macOS it has no effect.
        #[arg(long, value_name = "PATTERN")]
        executable: Vec<String>,
    },
    /// Forward a port on this machine's loopback to a port inside the MicroVM.
    PortForward {
        id: String,
        /// `[LOCAL:]REMOTE`, for example `5432` or `15432:5432`. LOCAL 0 picks a free port.
        ports: String,
        /// Stay up across a suspend and resume of the VM, report each failed connection as a
        /// `reconnecting` event, and exit (status 6) when the VM is terminated.
        #[arg(long)]
        reconnect: bool,
    },
    /// Run a coding agent on a task in a fresh MicroVM.
    #[command(subcommand)]
    Agent(AgentCommand),
    /// Build and manage MicroVM images.
    #[command(subcommand)]
    Image(image::ImageCommand),
    /// Install the lambox agent skill into a coding agent's skills folder.
    #[command(subcommand)]
    Skill(skill::SkillCommand),
    /// Open an SSH session in a MicroVM: a loopback-only sshd in the VM, reached through the
    /// daemon's tunnel, with a throwaway key. Arguments after `--` go to ssh (options or a
    /// remote command).
    Ssh {
        id: String,
        /// The user to log in as.
        #[arg(short, long, default_value = "root")]
        user: String,
        /// The guest port sshd listens on, on 127.0.0.1.
        #[arg(long, default_value_t = ssh::DEFAULT_PORT)]
        port: u16,
        /// Print a `Host` entry for ~/.ssh/config (for ssh, scp and VS Code Remote-SSH)
        /// instead of connecting. Its key, in ~/.lambox/ssh/ID/, stays authorized until --revoke.
        #[arg(long, conflicts_with_all = ["revoke", "ssh_args"])]
        config: bool,
        /// Remove the --config key from the VM and delete it here.
        #[arg(long, conflicts_with = "ssh_args")]
        revoke: bool,
        #[arg(last = true)]
        ssh_args: Vec<String>,
    },
    /// Carry stdin and stdout to a port in the VM (ssh's ProxyCommand for `lbx ssh`).
    #[command(hide = true)]
    TcpPipe { id: String, port: u16 },
    /// Print the plugin manifest SAM CLI reads before it launches this binary.
    PluginManifest,
    /// Print every command, flag, exit code and `--json` output shape as one JSON document.
    Schema,
}

#[derive(Debug, Subcommand)]
enum AgentCommand {
    /// Start a VM, run a coding agent (Claude Code, Codex or Kiro) on the task in a fenced session (with the
    /// repository cloned when --repo is given), stream what it does, then push its branch or
    /// save its changes as a patch, and terminate the VM.
    Run(Box<agent::AgentRunArgs>),
}

/// The manifest, with the `microvm` mount's help taken from this command line, so the two
/// cannot drift.
fn manifest_json() -> String {
    let cli = Cli::command();
    let subcommands = cli
        .get_subcommands()
        .filter(|c| c.get_name() != "plugin-manifest")
        .map(|c| lambox_plugin::Subcommand {
            name: c.get_name().to_string(),
            short_help: c.get_about().map(|a| a.to_string()).unwrap_or_default(),
        })
        .collect();
    let mount = lambox_plugin::Mount {
        path: vec!["microvm".into()],
        kind: vec!["group".into(), "microvm".into()],
        passthrough: true,
        short_help: "Run commands, copy files and forward ports in Lambda MicroVMs".into(),
        subcommands,
    };
    lambox_plugin::Manifest::current("lbx", env!("CARGO_PKG_VERSION"), vec![mount]).to_json()
}

// --------------------------------------------------------------------------- samconfig

fn int(key: &str, v: &serde_json::Value) -> Result<i32> {
    v.as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(|| Error::Usage(format!("samconfig {key} = {v} is not a whole number")))
}

fn boolean(key: &str, v: &serde_json::Value) -> Result<bool> {
    v.as_bool()
        .ok_or_else(|| Error::Usage(format!("samconfig {key} = {v} is not true or false")))
}

fn text(key: &str, v: &serde_json::Value) -> Result<String> {
    v.as_str()
        .map(String::from)
        .ok_or_else(|| Error::Usage(format!("samconfig {key} = {v} is not a string")))
}

/// Fill `run` settings the user did not type from samconfig's `[*.microvm_run.parameters]`.
/// Keys are the option names with `-` as `_`, as in every SAM CLI command's samconfig.
/// Unknown keys are left alone: SAM CLI merges its global parameters into this section.
fn apply_samconfig(
    samconfig: &serde_json::Map<String, serde_json::Value>,
    typed: impl Fn(&str) -> bool,
    run: &mut RunArgs,
) -> Result<()> {
    for (key, v) in samconfig {
        // Ask clap only about its own argument ids: it panics on others.
        if !SAMCONFIG_KEYS.contains(&key.as_str()) || typed(key) {
            continue;
        }
        apply_one(key, v, run)?;
    }
    Ok(())
}

/// The `run` settings samconfig may hold: each is an argument id of `lbx run`.
const SAMCONFIG_KEYS: &[&str] = &[
    "image",
    "payload",
    "idle_timeout",
    "suspended_for",
    "max_duration",
    "no_auto_resume",
    "no_wait",
    "egress_connector",
];

fn apply_one(key: &str, v: &serde_json::Value, run: &mut RunArgs) -> Result<()> {
    match key {
        "image" => run.image = Some(text(key, v)?),
        "payload" => run.payload = Some(text(key, v)?),
        "idle_timeout" => run.idle_timeout = int(key, v)?,
        "suspended_for" => run.suspended_for = int(key, v)?,
        "max_duration" => run.max_duration = int(key, v)?,
        "no_auto_resume" => run.no_auto_resume = boolean(key, v)?,
        "no_wait" => run.no_wait = boolean(key, v)?,
        "egress_connector" => {
            run.egress_connector = match v {
                serde_json::Value::Array(items) => {
                    items.iter().map(|i| text(key, i)).collect::<Result<_>>()?
                }
                other => vec![text(key, other)?],
            }
        }
        _ => {}
    }
    Ok(())
}

/// Whether argument `id` was typed on the command line (rather than defaulted).
fn typed_in(matches: Option<&ArgMatches>, id: &str) -> bool {
    matches.is_some_and(|m| m.value_source(id) == Some(ValueSource::CommandLine))
}

fn read_file(path: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// What `lbx run` will start, with the context and samconfig applied.
fn resolve_run(
    mut run: RunArgs,
    ctx: Option<&Context>,
    typed: impl Fn(&str) -> bool,
) -> Result<(RunArgs, lambox_plugin::ImageChoice)> {
    if let Some(ctx) = ctx {
        apply_samconfig(&ctx.samconfig, &typed, &mut run)?;
    }
    // A template's own images win; without any, --home starts the home image.
    let has_template_images = ctx
        .and_then(|c| c.microvm_images.as_deref())
        .is_some_and(|i| !i.is_empty());
    let default_home_image = run.home.wanted() && run.image.is_none() && !has_template_images;
    if default_home_image {
        run.image = Some(home::DEFAULT_IMAGE.to_string());
    }
    let named_image = run.image.is_some();
    let mut choice = lambox_plugin::select_image(ctx, run.image.as_deref(), &read_file)
        .map_err(|e| Error::Usage(e.0))?;
    if run.home.wanted() && !named_image && has_template_images {
        choice.warnings.push(format!(
            "--home starts the template's image {}, which must have amazon-efs-utils, setpriv, tar and zstd (see image/home/Dockerfile)",
            choice.identifier
        ));
    }
    if default_home_image {
        eprintln!(
            "lbx: --home without an image starts {}",
            home::DEFAULT_IMAGE
        );
    }
    if !typed("egress_connector") && run.egress_connector.is_empty() {
        run.egress_connector = choice.egress_network_connectors.clone();
    }
    Ok((run, choice))
}

/// The SDK's options for `lbx run`'s flags.
fn run_options(run: RunArgs, image: String) -> RunOptions {
    RunOptions {
        app_payload: run.payload,
        max_idle_seconds: run.idle_timeout,
        suspended_seconds: run.suspended_for,
        auto_resume: !run.no_auto_resume,
        max_duration_seconds: run.max_duration,
        egress_connectors: run.egress_connector,
        execution_role: run.execution_role,
        image_version: run.image_version,
        ..RunOptions::new(image)
    }
}

fn print_info(info: &Info, json: bool, home: Option<&HomeInfo>) {
    if json {
        let mut value = serde_json::json!({
            "microvmId": info.microvm_id,
            "state": info.state,
            "endpoint": info.endpoint,
            "imageArn": info.image_arn,
            "imageVersion": info.image_version,
            "startedAt": info.started_at,
            "stateReason": info.state_reason,
            "executionRoleArn": info.execution_role_arn,
        });
        if let Some(h) = home {
            value["home"] = serde_json::json!(h);
        }
        println!("{value}");
    } else {
        let image = info.image_arn.rsplit(':').next().unwrap_or(&info.image_arn);
        let reason = info
            .state_reason
            .as_deref()
            .map(|r| format!("  ({r})"))
            .unwrap_or_default();
        let role = info
            .execution_role_arn
            .as_deref()
            .map(|r| format!("  role {}", r.rsplit('/').next().unwrap_or(r)))
            .unwrap_or_default();
        println!(
            "{}  {:<11}  {image}:{}  {}{role}{reason}",
            info.microvm_id, info.state, info.image_version, info.started_at
        );
        if let Some(h) = home {
            println!("  home {}", home::info_text(h));
        }
    }
}

/// The `--json` line of `suspend`, `resume` and `terminate`. `state` is the state the wait
/// ended in, or `null` when the call did not wait. Text mode prints nothing here; with
/// `--flush`, `flush_first` has already printed the flush line.
fn print_lifecycle(
    json: bool,
    event: &str,
    id: &str,
    state: Option<String>,
    flushed: Option<&HomeFlush>,
) {
    if json {
        let mut line = serde_json::json!({
            "event": event,
            "microvmId": id,
            "waited": state.is_some(),
            "state": state,
        });
        if let Some(f) = flushed {
            line["flush"] = serde_json::json!(f);
        }
        println!("{line}");
    }
}

fn print_copied(json: bool, done: &cp::Copied) {
    if json {
        println!("{}", done.json());
    }
}

const HOME_LOOKUP: Duration = Duration::from_secs(5);

/// The home of a running VM. Failing to reach the daemon is a warning: `get` still shows
/// the VM.
async fn home_of(microvms: &Microvms, info: &Info) -> Option<HomeInfo> {
    if info.state != "RUNNING" {
        return None;
    }
    // One short look: a daemon that does not answer must not hold `get` for a minute.
    let look = async { home::status(&microvms.daemon(&info.microvm_id).await?).await };
    let found = tokio::time::timeout(HOME_LOOKUP, look)
        .await
        .unwrap_or_else(|_| Err(Error::Timeout(format!("no answer within {HOME_LOOKUP:?}"))));
    found.unwrap_or_else(|e| {
        eprintln!(
            "lbx: warning: could not read the home of {}: {e}",
            info.microvm_id
        );
        None
    })
}

/// `--flush` of `suspend` and `terminate`: write a generation before the VM goes. Any
/// failure, including a VM with no home, stops the command.
async fn flush_first(
    microvms: &Microvms,
    id: &str,
    flush: bool,
    json: bool,
) -> Result<Option<HomeFlush>> {
    if !flush {
        return Ok(None);
    }
    let flushed = microvms.daemon(id).await?.home_flush().await?;
    if !json {
        println!("{}", home::flush_text(&flushed));
    }
    Ok(Some(flushed))
}

/// Settings every command shares, after the context is applied.
struct Settings {
    region: Option<String>,
    profile: Option<String>,
    json: bool,
    context: Option<Context>,
}

impl Settings {
    fn new(g: &Global, context: Option<Context>, json_env: bool) -> Self {
        let pick = |typed: &Option<String>, from_ctx: Option<&String>| {
            typed
                .clone()
                .or_else(|| from_ctx.filter(|s| !s.is_empty()).cloned())
        };
        Self {
            region: pick(&g.region, context.as_ref().and_then(|c| c.region.as_ref())),
            profile: pick(
                &g.profile,
                context.as_ref().and_then(|c| c.profile.as_ref()),
            ),
            json: g.json || json_env,
            context,
        }
    }
}

async fn control(s: &Settings) -> Result<Microvms> {
    Microvms::from_env(s.profile.as_deref(), s.region.as_deref()).await
}

/// The daemon of VM `id`, through its platform endpoint.
async fn daemon_for(s: &Settings, id: &str) -> Result<Daemon> {
    control(s).await?.daemon(id).await
}

fn parse_env(pairs: &[String]) -> Result<Vec<(String, String)>> {
    pairs
        .iter()
        .map(|p| {
            p.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .filter(|(k, _)| !k.is_empty())
                .ok_or_else(|| Error::Usage(format!("{p:?} is not KEY=VALUE")))
        })
        .collect()
}

/// Wait for a started VM's daemon. `Ok(None)` when SIGTERM arrived first.
async fn wait_ready(microvms: &Microvms, id: &str, endpoint: &str) -> Result<Option<String>> {
    let waiting = async {
        microvms
            .wait(id, &["RUNNING"], Duration::from_secs(300))
            .await?;
        let daemon = Daemon::platform(microvms.client().clone(), id, endpoint);
        let health = daemon.wait_ready(Duration::from_secs(120)).await?;
        Ok::<_, Error>(format!(
            "lambox-init {} (protocol {}), features {}",
            health.daemon,
            health.proto,
            health.features.join(", ")
        ))
    };
    tokio::select! {
        ready = waiting => ready.map(Some),
        () = signals::terminate() => Ok(None),
    }
}

async fn dispatch(cli: Cli, matches: &ArgMatches) -> Result<i32> {
    if matches!(cli.command, Command::PluginManifest) {
        println!("{}", manifest_json());
        return Ok(0);
    }
    if matches!(cli.command, Command::Schema) {
        let text = serde_json::to_string_pretty(&schema::document(&Cli::command()));
        println!("{}", text.map_err(|e| Error::Invalid(e.to_string()))?);
        return Ok(0);
    }
    if let Command::Skill(cmd) = &cli.command {
        let json = cli.global.json || lambox_plugin::output_is_json(|k| std::env::var(k).ok());
        return skill::dispatch(cmd, json).map(|()| 0);
    }
    let context =
        lambox_plugin::load(cli.global.context.as_deref()).map_err(|e| Error::Usage(e.0))?;
    let s = &Settings::new(
        &cli.global,
        context,
        lambox_plugin::output_is_json(|k| std::env::var(k).ok()),
    );
    match cli.command {
        Command::PluginManifest | Command::Schema | Command::Skill(_) => {
            unreachable!("handled above")
        }
        Command::Run(args) => {
            let run_matches = matches.subcommand_matches("run");
            let typed = |id: &str| typed_in(run_matches, id);
            let (run, choice) = resolve_run(*args, s.context.as_ref(), typed)?;
            for warning in &choice.warnings {
                eprintln!("lbx: warning: {warning}");
            }
            if let Some(id) = &choice.logical_id {
                eprintln!("Image: {id} ({})", choice.identifier);
            }
            let microvms = control(s).await?;
            let no_wait = run.no_wait;
            let home_spec = run.home.spec();
            let defaulted_home_image =
                run.home.wanted() && run.image.as_deref() == Some(home::DEFAULT_IMAGE);
            let options = run_options(run, choice.identifier.clone());
            let started = microvms.run(&options).await.map_err(|e| match e {
                Error::NotFound(m) if defaulted_home_image => Error::NotFound(format!(
                    "{m}; build it from image/home in the lambox repository with `lbx image ensure image/home --name {} --privileged --build-role <BUILD_ROLE_ARN> --bucket <BUCKET>`",
                    home::DEFAULT_IMAGE
                )),
                e => e,
            })?;
            let mut event = "started";
            if !no_wait {
                eprintln!("Waiting for {} ...", started.microvm_id);
                match wait_ready(&microvms, &started.microvm_id, &started.endpoint).await? {
                    Some(ready) => {
                        eprintln!("Ready: {ready}");
                        event = "ready";
                    }
                    None => {
                        // Stopped while waiting. The VM exists; say which, so it is not lost.
                        eprintln!(
                            "lbx: stopped while waiting; {} is still starting",
                            started.microvm_id
                        );
                        if s.json {
                            println!(
                                "{}",
                                serde_json::json!({"event": "started", "microvmId": started.microvm_id})
                            );
                        } else {
                            println!("{}", started.microvm_id);
                        }
                        return Ok(signals::TERMINATED);
                    }
                }
            }
            let home_info = match &home_spec {
                Some(spec) => {
                    // The id goes to stdout before the setup, which can take minutes and
                    // can fail: the caller must be able to find the running VM.
                    if s.json {
                        println!(
                            "{}",
                            serde_json::json!({"event": "started", "microvmId": started.microvm_id})
                        );
                    } else {
                        println!("{}", started.microvm_id);
                    }
                    let daemon = Daemon::platform(
                        microvms.client().clone(),
                        &started.microvm_id,
                        &started.endpoint,
                    );
                    let put = tokio::select! {
                        put = daemon.home_put(spec) => put,
                        () = signals::terminate() => {
                            eprintln!(
                                "lbx: stopped while the home was being set up; {} is running",
                                started.microvm_id
                            );
                            return Ok(signals::TERMINATED);
                        }
                    };
                    Some(put.inspect_err(|_| {
                        eprintln!(
                            "lbx: the home was not set up; {} is running",
                            started.microvm_id
                        );
                    })?)
                }
                None => None,
            };
            if s.json {
                let mut line = serde_json::json!({
                    "event": event,
                    "microvmId": started.microvm_id,
                    "endpoint": started.endpoint,
                    "image": choice.identifier,
                    "logicalId": choice.logical_id,
                });
                if let Some(h) = &home_info {
                    line["home"] = serde_json::json!(h);
                }
                println!("{line}");
            } else if let Some(h) = &home_info {
                // The id was printed before the setup.
                eprintln!("Home: {}", home::info_text(h));
            } else {
                println!("{}", started.microvm_id);
            }
        }
        Command::List => {
            for info in control(s).await?.list().await? {
                print_info(&info, s.json, None);
            }
        }
        Command::Get { id } => {
            let microvms = control(s).await?;
            let info = microvms.get(&id).await?;
            let home = home_of(&microvms, &info).await;
            print_info(&info, s.json, home.as_ref());
        }
        Command::Health { id } => {
            let health = daemon_for(s, &id).await?.health().await?;
            if s.json {
                println!(
                    "{}",
                    serde_json::to_string(&health).map_err(|e| Error::Invalid(e.to_string()))?
                );
            } else {
                println!(
                    "lambox-init {} protocol {} {:?} features {}",
                    health.daemon,
                    health.proto,
                    health.state,
                    health.features.join(",")
                );
            }
        }
        Command::Suspend { id, wait, flush } => {
            let microvms = control(s).await?;
            let flushed = flush_first(&microvms, &id, flush, s.json).await?;
            microvms.suspend(&id).await?;
            let state = if wait {
                let info = microvms
                    .wait(&id, &["SUSPENDED"], Duration::from_secs(300))
                    .await?;
                Some(info.state)
            } else {
                None
            };
            print_lifecycle(s.json, "suspend", &id, state, flushed.as_ref());
        }
        Command::Resume { id, wait } => {
            let microvms = control(s).await?;
            microvms.resume(&id).await?;
            let state = if wait {
                let info = microvms
                    .wait(&id, &["RUNNING"], Duration::from_secs(300))
                    .await?;
                Some(info.state)
            } else {
                None
            };
            print_lifecycle(s.json, "resume", &id, state, None);
        }
        Command::Terminate { id, flush } => {
            let microvms = control(s).await?;
            let flushed = flush_first(&microvms, &id, flush, s.json).await?;
            microvms.terminate(&id).await?;
            print_lifecycle(s.json, "terminate", &id, None, flushed.as_ref());
        }
        Command::Exec {
            id,
            interactive,
            cwd,
            env,
            inherit_env,
            user,
            timeout,
            command,
        } => {
            let daemon = daemon_for(s, &id).await?;
            let args = exec::ExecArgs {
                argv: command,
                cwd,
                env: parse_env(&env)?,
                inherit_env,
                user,
                timeout,
                stdin: interactive,
                json: s.json,
            };
            return exec::run(&daemon, args).await;
        }
        Command::Cp {
            source,
            destination,
            parents,
        } => match (cp::parse(&source), cp::parse(&destination)) {
            (cp::Location::Local(local), cp::Location::Remote { id, path }) => {
                let done = cp::upload(&daemon_for(s, &id).await?, &local, &path, parents).await?;
                print_copied(s.json, &done);
            }
            (cp::Location::Remote { id, path }, cp::Location::Local(local)) => {
                let done = cp::download(&daemon_for(s, &id).await?, &path, &local).await?;
                print_copied(s.json, &done);
            }
            _ => {
                return Err(Error::Usage(
                    "one side of cp must be ID:/path and the other a local path".into(),
                ));
            }
        },
        Command::Sync {
            local,
            destination,
            watch,
            debounce,
            delete,
            dry_run,
            checksum,
            exclude,
            include,
            no_gitignore,
            executable,
        } => {
            let cp::Location::Remote { id, path } = cp::parse(&destination) else {
                return Err(Error::Usage(
                    "the destination must be ID:/absolute/dir".into(),
                ));
            };
            let options = sync::Options {
                local: local.canonicalize().map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        Error::NotFound(format!("{}: {e}", local.display()))
                    } else {
                        Error::Usage(format!("{}: {e}", local.display()))
                    }
                })?,
                remote: sync::clean_remote(&path),
                delete,
                dry_run,
                checksum,
                gitignore: !no_gitignore,
                excludes: exclude,
                includes: include,
                executables: executable,
                host: sync::Host::current(),
            };
            options.check()?;
            let daemon = daemon_for(s, &id).await?;
            return if watch {
                watch::watch(daemon, options, Duration::from_millis(debounce), s.json).await
            } else {
                watch::once(daemon, options, s.json).await
            };
        }
        Command::Agent(AgentCommand::Run(args)) if args.tasks.is_some() => {
            let results = agent::run_batch(&control(s).await?, *args, s.json).await?;
            if s.json {
                for r in &results {
                    let line = match &r.outcome {
                        Ok(o) => serde_json::json!({
                            "event": "agent", "task": r.name, "microvmId": o.microvm_id,
                            "ok": o.ok, "branch": o.branch, "changed": o.changed,
                            "pushed": o.pushed, "pullRequest": o.pr_url, "patch": o.patch,
                            "seconds": o.seconds,
                        }),
                        Err(e) => serde_json::json!({
                            "event": "agent", "task": r.name, "ok": false, "error": e.to_string(),
                        }),
                    };
                    println!("{line}");
                }
            } else {
                println!("{}", agent::summary(&results));
            }
            let all_ok = results
                .iter()
                .all(|r| r.outcome.as_ref().is_ok_and(|o| o.ok));
            return Ok(if all_ok { 0 } else { 1 });
        }
        Command::Agent(AgentCommand::Run(args)) => {
            let outcome =
                agent::run(&control(s).await?, *args, s.json, &agent::Out::default()).await?;
            if s.json {
                let line = serde_json::json!({
                    "event": "agent",
                    "microvmId": outcome.microvm_id,
                    "ok": outcome.ok,
                    "branch": outcome.branch,
                    "pushed": outcome.pushed,
                    "pullRequest": outcome.pr_url,
                    "patch": outcome.patch,
                });
                println!("{line}");
            }
            return Ok(if outcome.ok { 0 } else { 1 });
        }
        Command::Image(image::ImageCommand::Init { dir }) => image::write_starter(&dir, s.json)?,
        Command::Image(cmd) => return image::dispatch(&control(s).await?, cmd, s.json).await,
        Command::Ssh {
            id,
            user,
            port,
            config,
            revoke,
            ssh_args,
        } => {
            let mut global = Vec::new();
            if let Some(r) = &s.region {
                global.extend(["--region".to_string(), r.clone()]);
            }
            if let Some(p) = &s.profile {
                global.extend(["--profile".to_string(), p.clone()]);
            }
            let args = ssh::SshArgs {
                id: id.clone(),
                user,
                port,
                extra: ssh_args,
                global,
            };
            if revoke {
                // A VM that has ended has no key to remove; the local one still goes.
                let daemon = daemon_for(s, &id).await.ok();
                return ssh::revoke(daemon.as_ref(), args, s.json).await;
            }
            let daemon = daemon_for(s, &id).await?;
            if config {
                return ssh::config(&daemon, args, s.json).await;
            }
            return ssh::run(&daemon, args).await;
        }
        Command::TcpPipe { id, port } => {
            return ssh::pipe(&daemon_for(s, &id).await?, port).await;
        }
        Command::PortForward {
            id,
            ports,
            reconnect,
        } => {
            let (local, remote) = forward::parse(&ports)?;
            let control = control(s).await?;
            let daemon = control.daemon(&id).await?;
            let reconnect = reconnect.then(|| forward::Reconnect::new(control));
            forward::run(daemon, &id, local, remote, s.json, reconnect).await?;
        }
    }
    Ok(0)
}

/// Whether `--json` (or the output-mode variables) was given, read from the raw command
/// line, for a command line clap could not parse. Words after `--` belong to the command.
fn json_requested(args: &[String], env: impl Fn(&str) -> Option<String>) -> bool {
    args.iter()
        .skip(1)
        .take_while(|a| *a != "--")
        .any(|a| a == "--json")
        || lambox_plugin::output_is_json(env)
}

/// Report a failure: with `--json` one object on stderr, else the message and its hint.
fn report(json: bool, failure: &contract::Failure, message: &str) {
    if json {
        eprintln!("{}", failure.json(message));
    } else {
        eprintln!("{}", failure.text(message));
    }
}

/// A command line clap refused. Help and version go to stdout as before; every other
/// refusal exits 2, as a JSON error with `--json`.
fn usage_error(e: clap::Error) -> ExitCode {
    if !e.use_stderr() {
        e.exit();
    }
    let args: Vec<String> = std::env::args().collect();
    if json_requested(&args, |k| std::env::var(k).ok()) {
        report(true, &contract::usage(), e.to_string().trim_end());
        ExitCode::from(contract::exit::USAGE)
    } else {
        e.exit()
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let matches = match Cli::command().try_get_matches() {
        Ok(m) => m,
        Err(e) => return usage_error(e),
    };
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(e) => return usage_error(e),
    };
    let json = cli.global.json || lambox_plugin::output_is_json(|k| std::env::var(k).ok());
    match dispatch(cli, &matches).await {
        Ok(status) => ExitCode::from(u8::try_from(status.clamp(0, 255)).unwrap_or(1)),
        Err(e) => {
            let failure = contract::classify(&e);
            report(json, &failure, &e.to_string());
            ExitCode::from(failure.exit)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn the_command_line_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn manifest_names_this_binary_its_schema_and_the_microvm_mount() {
        let manifest: lambox_plugin::Manifest = serde_json::from_str(&manifest_json()).unwrap();
        assert_eq!(
            (manifest.name.as_str(), manifest.api.min, manifest.api.max),
            ("lbx", 1, 1)
        );
        let mount = &manifest.commands[0];
        assert_eq!(mount.path, ["microvm"]);
        assert!(mount.passthrough);
        let names: Vec<&str> = mount.subcommands.iter().map(|s| s.name.as_str()).collect();
        assert!(
            names.contains(&"run") && names.contains(&"port-forward"),
            "{names:?}"
        );
        assert!(!names.contains(&"plugin-manifest"));
        assert!(mount.subcommands.iter().all(|s| !s.short_help.is_empty()));
    }

    const SAM_WROTE: &str = include_str!("../../lambox-plugin/testdata/sam-context-v1.json");
    const WITH_IMAGES: &str =
        include_str!("../../lambox-plugin/testdata/context-with-microvm-images.json");

    fn run_from(
        argv: &[&str],
        ctx: Option<&Context>,
    ) -> Result<(RunArgs, lambox_plugin::ImageChoice)> {
        let matches = Cli::command().try_get_matches_from(argv).unwrap();
        let Command::Run(args) = Cli::from_arg_matches(&matches).unwrap().command else {
            panic!("not run")
        };
        let run_matches = matches.subcommand_matches("run");
        resolve_run(*args, ctx, |id| typed_in(run_matches, id))
    }

    #[test]
    fn samconfig_fills_what_was_not_typed() {
        let ctx = lambox_plugin::parse(SAM_WROTE).unwrap();
        // samconfig in the fixture: idle_timeout = 120, max_duration = 900.
        let (run, choice) = run_from(&["lbx", "run", "my-image"], Some(&ctx)).unwrap();
        assert_eq!(
            (
                run.idle_timeout,
                run.max_duration,
                choice.identifier.as_str()
            ),
            (120, 900, "my-image")
        );
        let (run, _) = run_from(
            &["lbx", "run", "my-image", "--idle-timeout", "60"],
            Some(&ctx),
        )
        .unwrap();
        assert_eq!(
            (run.idle_timeout, run.max_duration),
            (60, 900),
            "a typed flag wins"
        );
        // Standalone: the defaults.
        let (run, _) = run_from(&["lbx", "run", "my-image"], None).unwrap();
        assert_eq!((run.idle_timeout, run.max_duration), (900, 3600));
    }

    #[test]
    fn every_samconfig_key_is_an_argument_of_run() {
        let cli = Cli::command();
        let run = cli.find_subcommand("run").unwrap();
        let ids: Vec<&str> = run.get_arguments().map(|a| a.get_id().as_str()).collect();
        for key in SAMCONFIG_KEYS {
            assert!(
                ids.contains(key),
                "{key} is not an argument of lbx run ({ids:?})"
            );
        }
    }

    #[test]
    fn samconfig_values_of_the_wrong_type_are_refused_by_key() {
        let mut ctx = lambox_plugin::parse(SAM_WROTE).unwrap();
        ctx.samconfig
            .insert("idle_timeout".into(), serde_json::json!("soon"));
        let e = run_from(&["lbx", "run", "x"], Some(&ctx)).unwrap_err();
        assert!(e.to_string().contains("idle_timeout"), "{e}");
        // Keys lbx does not know (SAM CLI merges global parameters in) are left alone.
        let mut ctx = lambox_plugin::parse(SAM_WROTE).unwrap();
        ctx.samconfig
            .insert("beta_features".into(), serde_json::json!(true));
        assert!(run_from(&["lbx", "run", "x"], Some(&ctx)).is_ok());
    }

    #[test]
    fn home_with_a_template_image_warns_that_it_needs_the_home_tools() {
        let mut ctx = lambox_plugin::parse(WITH_IMAGES).unwrap();
        ctx.microvm_images.as_mut().unwrap().truncate(1);
        let home = ["--home", "h", "--home-fs", "fs-1", "--home-path", "/h"];
        let argv = |image: Option<&'static str>| {
            let mut v = vec!["lbx", "run"];
            v.extend(image);
            v.extend(home);
            v
        };
        let (_, choice) = run_from(&argv(None), Some(&ctx)).unwrap();
        assert!(
            choice
                .warnings
                .iter()
                .any(|w| w.contains("amazon-efs-utils")),
            "{:?}",
            choice.warnings
        );
        let (_, named) = run_from(&argv(Some("Sandbox")), Some(&ctx)).unwrap();
        assert!(
            named.warnings.is_empty(),
            "a named image is the user's choice"
        );
    }

    #[test]
    fn the_image_and_its_connectors_come_from_the_template() {
        let mut ctx = lambox_plugin::parse(WITH_IMAGES).unwrap();
        let (run, choice) = run_from(&["lbx", "run", "Sandbox"], Some(&ctx)).unwrap();
        assert!(choice.identifier.ends_with(":microvm-image:my-sandbox"));
        assert_eq!(
            run.egress_connector,
            ["arn:aws:lambda:us-west-2:123456789012:network-connector:nc-1"]
        );
        let (run, _) = run_from(
            &["lbx", "run", "Sandbox", "--egress-connector", "arn:typed"],
            Some(&ctx),
        )
        .unwrap();
        assert_eq!(
            run.egress_connector,
            ["arn:typed"],
            "a typed connector replaces the template's"
        );
        assert!(
            run_from(&["lbx", "run"], Some(&ctx)).is_err(),
            "two images, no name: refused"
        );
        ctx.microvm_images.as_mut().unwrap().truncate(1);
        let (_, choice) = run_from(&["lbx", "run"], Some(&ctx)).unwrap();
        assert_eq!(choice.logical_id.as_deref(), Some("Sandbox"));
        // samconfig can name the image too, and a typed one wins.
        let mut ctx = lambox_plugin::parse(SAM_WROTE).unwrap();
        ctx.samconfig
            .insert("image".into(), serde_json::json!("from-samconfig"));
        assert_eq!(
            run_from(&["lbx", "run"], Some(&ctx)).unwrap().1.identifier,
            "from-samconfig"
        );
        assert_eq!(
            run_from(&["lbx", "run", "typed"], Some(&ctx))
                .unwrap()
                .1
                .identifier,
            "typed"
        );
        assert!(run_from(&["lbx", "run"], None).is_err());
    }

    #[test]
    fn settings_take_region_and_profile_from_the_context_unless_typed() {
        let ctx = lambox_plugin::parse(SAM_WROTE).unwrap();
        let g = Global {
            region: None,
            profile: None,
            json: false,
            context: None,
        };
        let s = Settings::new(&g, Some(ctx.clone()), false);
        assert_eq!(
            (s.region.as_deref(), s.profile.as_deref(), s.json),
            (Some("us-west-2"), None, false)
        );
        let g = Global {
            region: Some("eu-west-1".into()),
            profile: Some("p".into()),
            json: false,
            context: None,
        };
        let s = Settings::new(&g, Some(ctx), true);
        assert_eq!(
            (s.region.as_deref(), s.profile.as_deref(), s.json),
            (Some("eu-west-1"), Some("p"), true)
        );
    }

    #[test]
    fn exec_takes_the_command_after_a_double_dash() {
        let cli = Cli::try_parse_from(["lbx", "exec", "microvm-1", "-e", "A=1", "--", "ls", "-la"])
            .unwrap();
        match cli.command {
            Command::Exec {
                id, env, command, ..
            } => {
                assert_eq!(id, "microvm-1");
                assert_eq!(env, ["A=1"]);
                assert_eq!(command, ["ls", "-la"]);
            }
            other => panic!("parsed as {other:?}"),
        }
    }

    #[test]
    fn run_passes_every_flag_to_the_sdk() {
        let (run, choice) = run_from(
            &[
                "lbx",
                "run",
                "my-image",
                "--execution-role",
                "arn:aws:iam::1:role/r",
                "--image-version",
                "2",
                "--egress-connector",
                "arn:c",
                "--payload",
                "p",
                "--no-auto-resume",
            ],
            None,
        )
        .unwrap();
        let o = run_options(run, choice.identifier);
        assert_eq!(o.image, "my-image");
        assert_eq!(o.execution_role.as_deref(), Some("arn:aws:iam::1:role/r"));
        assert_eq!(o.image_version.as_deref(), Some("2"));
        assert_eq!(o.egress_connectors, ["arn:c"]);
        assert_eq!(o.app_payload.as_deref(), Some("p"));
        assert!(!o.auto_resume);
    }

    #[test]
    fn json_is_read_from_a_command_line_clap_refused() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let none = |_: &str| None;
        assert!(json_requested(&args(&["lbx", "--json", "exec"]), none));
        assert!(json_requested(&args(&["lbx", "exec", "--json"]), none));
        assert!(!json_requested(&args(&["lbx", "exec"]), none));
        // After `--` the words belong to the remote command.
        assert!(!json_requested(
            &args(&["lbx", "exec", "m-1", "--", "--json"]),
            none
        ));
        // The program name is not a flag.
        assert!(!json_requested(&args(&["--json"]), none));
        let env = |k: &str| (k == "LAMBOX_OUTPUT_MODE").then(|| "json".to_string());
        assert!(json_requested(&args(&["lbx", "exec"]), env));
    }

    #[test]
    fn env_pairs_need_a_key() {
        assert_eq!(
            parse_env(&["A=b=c".into()]).unwrap(),
            [("A".to_string(), "b=c".to_string())]
        );
        assert!(parse_env(&["=x".into()]).is_err());
        assert!(parse_env(&["novalue".into()]).is_err());
    }
}
