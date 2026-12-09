//! `lmv`: the standalone CLI, and the binary SAM CLI launches for `sam microvm`.
//!
//! Skeleton only. `plugin-manifest` works because SAM CLI calls it before every launch.
//! The sandbox commands are not written yet.

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "lmv", version, about = "CLI for AWS Lambda MicroVMs")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print the plugin manifest SAM CLI reads before it launches this binary.
    PluginManifest,
}

fn manifest_json() -> String {
    lmv_plugin::Manifest::current("lmv", env!("CARGO_PKG_VERSION")).to_json()
}

fn main() {
    match Cli::parse().command {
        Command::PluginManifest => println!("{}", manifest_json()),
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
    fn this_client_accepts_the_protocol_the_workspace_defines() {
        assert!(lambda_microvm::check_daemon_proto(lambda_microvm::proto::PROTO_VERSION).is_ok());
    }
}
