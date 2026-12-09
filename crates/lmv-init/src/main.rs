//! `lmv-init`: the in-guest daemon (see `docs/design/SUPERVISOR-AND-HOOKS.md`).
//!
//! Skeleton only. It prints its version and the protocol it speaks, and refuses to run.

use std::process::ExitCode;

fn version_line() -> String {
    format!(
        "lmv-init {} (protocol {})",
        env!("CARGO_PKG_VERSION"),
        lambda_microvm_proto::PROTO_VERSION
    )
}

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("{}", version_line());
        return ExitCode::SUCCESS;
    }
    eprintln!("lmv-init: not implemented yet");
    ExitCode::from(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_line_names_the_protocol() {
        assert!(version_line().contains("(protocol 1)"));
    }
}
