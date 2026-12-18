//! `lambox-init` binary. The logic is in the library.

use std::process::ExitCode;

fn exit_code(status: i32) -> ExitCode {
    ExitCode::from(u8::try_from(status.clamp(0, 255)).unwrap_or(1))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => {
            println!("{}", lambox_init::version_line());
            return ExitCode::SUCCESS;
        }
        // The session-exec helper switches ids for its only thread, so it must run before
        // the runtime starts any (see `sessions::session_exec`).
        Some(lambox_init::sessions::HELPER_ARG) => {
            return exit_code(lambox_init::sessions::session_exec(&args[1..]));
        }
        // git's credential helper: a short blocking request, no runtime needed.
        Some(lambox_init::gitcred::HELPER_ARG) => {
            return exit_code(lambox_init::gitcred::main(&args[1..]));
        }
        // Runs `mount` for an overlay with CAP_DAC_READ_SEARCH out of its bounding set.
        Some(lambox_init::home::CAP_EXEC_ARG) => {
            return exit_code(lambox_init::home::cap_exec_main(&args[1..]));
        }
        _ => {}
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("lambox-init: cannot start the runtime: {e}");
            return ExitCode::from(2);
        }
    };
    exit_code(runtime.block_on(lambox_init::run(args)))
}
