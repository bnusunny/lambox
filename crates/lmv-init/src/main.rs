//! `lmv-init` binary. The logic is in the library.

use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--version") {
        println!("{}", lmv_init::version_line());
        return ExitCode::SUCCESS;
    }
    let status = lmv_init::run(args).await;
    ExitCode::from(u8::try_from(status.clamp(0, 255)).unwrap_or(1))
}
