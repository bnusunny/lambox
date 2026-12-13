//! `lambox-probe` command line. See the library docs for what it serves.

use std::io::Write;
use std::net::SocketAddr;
use std::process::ExitCode;

use clap::Parser;
use lambox_probe::{HookSpec, Probe, parse_hook_arg, router};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

#[derive(Debug, Parser)]
#[command(
    name = "lambox-probe",
    version,
    about = "Throwaway test server for the live platform tests"
)]
struct Args {
    /// Address to bind. Loopback by default. Use 0.0.0.0 to test what a wildcard listener
    /// exposes (the hook-port exposure check, T23). An image can set it with the
    /// `LAMBOX_PROBE_BIND` environment variable.
    #[arg(long, env = "LAMBOX_PROBE_BIND", default_value = "127.0.0.1")]
    bind: String,
    /// Port to serve on. Repeat to serve the same app on several ports. 0 picks a free port.
    #[arg(long = "port", default_values_t = [9100u16])]
    ports: Vec<u16>,
    /// Hook behavior as name=status[:delay_ms], for example resume=200:10000. Repeatable.
    #[arg(long = "hook", value_parser = parse_hook_arg)]
    hooks: Vec<(String, HookSpec)>,
    /// Answer the first N calls to /ready with 503. Set by `LAMBOX_PROBE_READY_FAIL_FIRST` in an image.
    #[arg(long, env = "LAMBOX_PROBE_READY_FAIL_FIRST", default_value_t = 0)]
    ready_fail_first: u32,
    /// Exit this many milliseconds after start, without being asked. For T9: what the platform
    /// does when the main process exits during an image build. An image sets it with
    /// `LAMBOX_PROBE_EXIT_AFTER_MS`.
    #[arg(long, env = "LAMBOX_PROBE_EXIT_AFTER_MS")]
    exit_after_ms: Option<u64>,
    /// Exit status for `--exit-after-ms`.
    #[arg(long, env = "LAMBOX_PROBE_EXIT_CODE", default_value_t = 0)]
    exit_code: i32,
    /// Anything after `--`. Ignored and logged, so an image can use this binary as
    /// `ENTRYPOINT [probe, "--"]` with a `CMD`, and the test can see how the platform
    /// assembled the arguments.
    #[arg(last = true)]
    app_args: Vec<String>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    if !args.app_args.is_empty() {
        eprintln!("lambox-probe: ignoring app arguments {:?}", args.app_args);
    }

    let mut listeners = Vec::new();
    for port in &args.ports {
        match TcpListener::bind((args.bind.as_str(), *port)).await {
            Ok(listener) => listeners.push(listener),
            Err(err) => {
                eprintln!("lambox-probe: cannot bind {}:{port}: {err}", args.bind);
                return ExitCode::FAILURE;
            }
        }
    }
    let addrs: Vec<SocketAddr> = listeners
        .iter()
        .filter_map(|l| l.local_addr().ok())
        .collect();

    let mut specs = args.hooks;
    if args.ready_fail_first > 0 {
        match specs.iter_mut().find(|(name, _)| name == "ready") {
            Some((_, spec)) => spec.fail_first = args.ready_fail_first,
            None => specs.push((
                "ready".into(),
                HookSpec {
                    fail_first: args.ready_fail_first,
                    ..HookSpec::default()
                },
            )),
        }
    }

    let probe = Probe::new(
        &args.bind,
        addrs.iter().map(SocketAddr::port).collect(),
        specs,
    );
    let app = router(probe);

    if let Some(after_ms) = args.exit_after_ms {
        let code = args.exit_code;
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(after_ms)).await;
            eprintln!("lambox-probe: exiting with status {code} as configured");
            std::process::exit(code);
        });
    }

    let mut servers = JoinSet::new();
    for listener in listeners {
        let service = app
            .clone()
            .into_make_service_with_connect_info::<SocketAddr>();
        servers.spawn(async move { axum::serve(listener, service).await });
    }
    for addr in &addrs {
        println!("lambox-probe listening {addr}");
    }
    let _ = std::io::stdout().flush();

    // Serve until a listener fails.
    match servers.join_next().await {
        Some(Ok(Ok(()))) | None => ExitCode::SUCCESS,
        Some(Ok(Err(err))) => {
            eprintln!("lambox-probe: server error: {err}");
            ExitCode::FAILURE
        }
        Some(Err(err)) => {
            eprintln!("lambox-probe: server task failed: {err}");
            ExitCode::FAILURE
        }
    }
}
