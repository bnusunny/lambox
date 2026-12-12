//! Start a VM, run a command in it, and terminate it.
//!
//!     cargo run -p lambda-microvm --example quickstart -- my-image
//!
//! The image must run `lmv-init` as its entrypoint. AWS credentials and the region come from
//! the usual AWS configuration.

use std::time::Duration;

use lambda_microvm::proto::ExecStartRequest;
use lambda_microvm::{ExecEvent, Microvms, RunOptions};

#[tokio::main]
async fn main() -> lambda_microvm::Result<()> {
    let image = std::env::args().nth(1).unwrap_or_else(|| "my-image".into());
    let vms = Microvms::from_env(None, None).await?;

    let vm = vms.run(&RunOptions::new(image)).await?;
    let daemon = vms.daemon(&vm.microvm_id).await?;
    let health = daemon.wait_ready(Duration::from_secs(120)).await?;
    println!(
        "{} is ready: daemon {}, protocol {}",
        vm.microvm_id, health.daemon, health.proto
    );

    // The daemon runs argv directly, never through a shell of its own.
    let request = ExecStartRequest {
        id: "hello".into(),
        argv: vec!["uname".into(), "-a".into()],
        cwd: None,
        env: Default::default(),
        inherit_image_env: false,
        user: None,
        group: None,
        stdin: false,
        timeout_sec: Some(30),
        kill_grace_sec: None,
        session: None,
    };
    // One request starts the exec and carries its output. The follower reconnects when a
    // suspend and resume drops the stream.
    let mut follower = daemon.exec_run(&request).await?;
    while let Some(event) = follower.next().await? {
        match event {
            ExecEvent::Stdout(b) => print!("{}", String::from_utf8_lossy(&b)),
            ExecEvent::Stderr(b) => eprint!("{}", String::from_utf8_lossy(&b)),
            ExecEvent::Gap { .. } => {}
            ExecEvent::Exit(result) => println!("exit: {:?}", result.code),
        }
    }
    // Release the exec's buffers in the daemon.
    follower.ack().await?;

    vms.terminate(&vm.microvm_id).await
}
