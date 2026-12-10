//! `lmv`: the standalone CLI for Lambda MicroVMs, and the binary SAM CLI launches for
//! `sam microvm`.
//!
//! `lmv run` starts a VM from an image built on the lmv base image (with `lmv-init`), creates
//! a token for the VM's daemon and keeps it in a private file on this machine (see
//! `lambda_microvm::store`). Later commands for that VM read the token from there.

mod cp;
mod exec;
mod forward;
mod progress;

use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use lambda_microvm::store::{Entry, Store};
use lambda_microvm::{Daemon, Error, Info, Microvms, Result, RunOptions};

#[derive(Debug, Parser)]
#[command(name = "lmv", version, about = "CLI for AWS Lambda MicroVMs")]
struct Cli {
    #[command(flatten)]
    global: Global,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Args)]
struct Global {
    /// AWS region. Defaults to the AWS configuration, or the region the VM was started in.
    #[arg(long, global = true)]
    region: Option<String>,
    /// AWS profile.
    #[arg(long, global = true)]
    profile: Option<String>,
    /// Print JSON instead of text.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start a MicroVM from an image and wait until its daemon is ready. Prints the id.
    Run {
        /// Image name or ARN.
        image: String,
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
        /// Return once the platform accepts the VM, without waiting for the daemon.
        #[arg(long)]
        no_wait: bool,
    },
    /// List MicroVMs in the region.
    List,
    /// Show one MicroVM.
    Get { id: String },
    /// Report the daemon's health and protocol version.
    Health { id: String },
    /// Suspend a MicroVM.
    Suspend {
        id: String,
        #[arg(long)]
        wait: bool,
    },
    /// Resume a suspended MicroVM.
    Resume {
        id: String,
        #[arg(long)]
        wait: bool,
    },
    /// Terminate a MicroVM and forget its token.
    Terminate { id: String },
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
    /// Copy files or directories: `lmv cp ./src ID:/workspace` or `lmv cp ID:/out ./out`.
    Cp {
        source: String,
        destination: String,
        /// Create missing parent directories of a file's destination in the VM.
        #[arg(short, long)]
        parents: bool,
    },
    /// Forward a port on this machine's loopback to a port inside the MicroVM.
    PortForward {
        id: String,
        /// `[LOCAL:]REMOTE`, for example `5432` or `15432:5432`. LOCAL 0 picks a free port.
        ports: String,
    },
    /// Print the plugin manifest SAM CLI reads before it launches this binary.
    PluginManifest,
}

fn manifest_json() -> String {
    lmv_plugin::Manifest::current("lmv", env!("CARGO_PKG_VERSION")).to_json()
}

fn print_info(info: &Info, json: bool) {
    if json {
        let value = serde_json::json!({
            "microvmId": info.microvm_id,
            "state": info.state,
            "endpoint": info.endpoint,
            "imageArn": info.image_arn,
            "imageVersion": info.image_version,
            "startedAt": info.started_at,
            "stateReason": info.state_reason,
        });
        println!("{value}");
    } else {
        let image = info.image_arn.rsplit(':').next().unwrap_or(&info.image_arn);
        let reason = info
            .state_reason
            .as_deref()
            .map(|r| format!("  ({r})"))
            .unwrap_or_default();
        println!(
            "{}  {:<11}  {image}:{}  {}{reason}",
            info.microvm_id, info.state, info.image_version, info.started_at
        );
    }
}

/// The control plane, in the region the VM was started in unless `--region` says otherwise.
async fn control(global: &Global, region: Option<&str>) -> Result<Microvms> {
    Microvms::from_env(
        global.profile.as_deref(),
        global.region.as_deref().or(region),
    )
    .await
}

/// The daemon of a VM this machine started, with its stored token.
async fn daemon_for(global: &Global, id: &str) -> Result<Daemon> {
    let entry = Store::default_location()?.load(id)?;
    let microvms = control(global, Some(&entry.region)).await?;
    microvms.daemon(id, &entry.token).await
}

fn parse_env(pairs: &[String]) -> Result<Vec<(String, String)>> {
    pairs
        .iter()
        .map(|p| {
            p.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .filter(|(k, _)| !k.is_empty())
                .ok_or_else(|| Error::Invalid(format!("{p:?} is not KEY=VALUE")))
        })
        .collect()
}

async fn dispatch(cli: Cli) -> Result<i32> {
    let g = &cli.global;
    match cli.command {
        Command::PluginManifest => {
            println!("{}", manifest_json());
        }
        Command::Run {
            image,
            payload,
            idle_timeout,
            suspended_for,
            no_auto_resume,
            max_duration,
            no_wait,
        } => {
            let microvms = control(g, None).await?;
            let options = RunOptions {
                app_payload: payload,
                max_idle_seconds: idle_timeout,
                suspended_seconds: suspended_for,
                auto_resume: !no_auto_resume,
                max_duration_seconds: max_duration,
                ..RunOptions::new(image.clone())
            };
            let started = microvms.run(&options).await?;
            // Store the token first: without it nobody can reach the daemon again.
            Store::default_location()?.save(&Entry {
                microvm_id: started.microvm_id.clone(),
                region: microvms.region().to_string(),
                token: started.token.clone(),
                image: Some(image),
            })?;
            if !no_wait {
                eprintln!("Waiting for {} ...", started.microvm_id);
                microvms
                    .wait(&started.microvm_id, &["RUNNING"], Duration::from_secs(300))
                    .await?;
                let daemon = Daemon::platform(
                    microvms.client().clone(),
                    &started.microvm_id,
                    &started.endpoint,
                    &started.token,
                );
                let health = daemon.wait_ready(Duration::from_secs(120)).await?;
                eprintln!(
                    "Ready: lmv-init {} (protocol {}), features {}",
                    health.daemon,
                    health.proto,
                    health.features.join(", ")
                );
            }
            if g.json {
                println!(
                    "{}",
                    serde_json::json!({"microvmId": started.microvm_id, "endpoint": started.endpoint})
                );
            } else {
                println!("{}", started.microvm_id);
            }
        }
        Command::List => {
            for info in control(g, None).await?.list().await? {
                print_info(&info, g.json);
            }
        }
        Command::Get { id } => print_info(&control(g, None).await?.get(&id).await?, g.json),
        Command::Health { id } => {
            let health = daemon_for(g, &id).await?.health().await?;
            if g.json {
                println!(
                    "{}",
                    serde_json::to_string(&health).map_err(|e| Error::Invalid(e.to_string()))?
                );
            } else {
                println!(
                    "lmv-init {} protocol {} {:?} features {}",
                    health.daemon,
                    health.proto,
                    health.state,
                    health.features.join(",")
                );
            }
        }
        Command::Suspend { id, wait } => {
            let microvms = control(g, None).await?;
            microvms.suspend(&id).await?;
            if wait {
                microvms
                    .wait(&id, &["SUSPENDED"], Duration::from_secs(300))
                    .await?;
            }
        }
        Command::Resume { id, wait } => {
            let microvms = control(g, None).await?;
            microvms.resume(&id).await?;
            if wait {
                microvms
                    .wait(&id, &["RUNNING"], Duration::from_secs(300))
                    .await?;
            }
        }
        Command::Terminate { id } => {
            control(g, None).await?.terminate(&id).await?;
            Store::default_location()?.remove(&id)?;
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
            let daemon = daemon_for(g, &id).await?;
            let args = exec::ExecArgs {
                argv: command,
                cwd,
                env: parse_env(&env)?,
                inherit_env,
                user,
                timeout,
                stdin: interactive,
            };
            return exec::run(&daemon, args).await;
        }
        Command::Cp {
            source,
            destination,
            parents,
        } => match (cp::parse(&source), cp::parse(&destination)) {
            (cp::Location::Local(local), cp::Location::Remote { id, path }) => {
                cp::upload(&daemon_for(g, &id).await?, &local, &path, parents).await?;
            }
            (cp::Location::Remote { id, path }, cp::Location::Local(local)) => {
                cp::download(&daemon_for(g, &id).await?, &path, &local).await?;
            }
            _ => {
                return Err(Error::Invalid(
                    "one side of cp must be ID:/path and the other a local path".into(),
                ));
            }
        },
        Command::PortForward { id, ports } => {
            let (local, remote) = forward::parse(&ports)?;
            forward::run(daemon_for(g, &id).await?, local, remote).await?;
        }
    }
    Ok(0)
}

#[tokio::main]
async fn main() -> ExitCode {
    match dispatch(Cli::parse()).await {
        Ok(status) => ExitCode::from(u8::try_from(status.clamp(0, 255)).unwrap_or(1)),
        Err(e) => {
            eprintln!("lmv: {e}");
            ExitCode::from(1)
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
    fn manifest_names_this_binary_and_its_schema() {
        let json = manifest_json();
        assert!(json.contains(r#""name":"lmv""#));
        assert!(json.contains(r#""api":{"min":1,"max":1}"#));
    }

    #[test]
    fn exec_takes_the_command_after_a_double_dash() {
        let cli = Cli::try_parse_from(["lmv", "exec", "microvm-1", "-e", "A=1", "--", "ls", "-la"])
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
    fn env_pairs_need_a_key() {
        assert_eq!(
            parse_env(&["A=b=c".into()]).unwrap(),
            [("A".to_string(), "b=c".to_string())]
        );
        assert!(parse_env(&["=x".into()]).is_err());
        assert!(parse_env(&["novalue".into()]).is_err());
    }
}
