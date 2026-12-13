//! Starting and stopping the app, in process.

use std::time::{Duration, Instant};

use lambox_init::config::Config;
use lambox_init::state::Shared;
use lambox_init::supervisor::{start_app, stop_app, terminate_app_group};

fn shared(argv: &[&str]) -> Shared {
    Shared::new(Config {
        app_argv: argv.iter().map(|s| s.to_string()).collect(),
        ..Config::default()
    })
}

#[tokio::test]
async fn no_cmd_means_no_app() {
    let shared = shared(&[]);
    assert!(start_app(&shared).unwrap().is_none());
    assert!(!shared.app.lock().unwrap().started);
    // With no app there is nothing to stop.
    terminate_app_group(&shared);
    stop_app(&shared, Duration::from_millis(10)).await;
}

#[tokio::test]
async fn a_missing_program_is_an_error_naming_it() {
    let shared = shared(&["/no/such/program"]);
    let Err(message) = start_app(&shared) else {
        panic!("started a program that does not exist");
    };
    assert!(message.contains("/no/such/program"), "{message}");
}

#[tokio::test]
async fn the_app_leads_its_own_process_group() {
    let shared = shared(&["sh", "-c", "exit 4"]);
    let app = start_app(&shared).unwrap().unwrap();
    {
        let status = shared.app.lock().unwrap();
        assert!(status.started);
        assert_eq!(status.pgid, Some(app.pid));
    }
    assert_eq!(app.exit.await.unwrap().shell_status(), 4);
}

#[tokio::test]
async fn terminate_sends_term_to_the_group() {
    let shared = shared(&["sleep", "30"]);
    let app = start_app(&shared).unwrap().unwrap();
    terminate_app_group(&shared);
    let info = tokio::time::timeout(Duration::from_secs(5), app.exit)
        .await
        .expect("the app outlived TERM")
        .unwrap();
    assert_eq!(info.shell_status(), 128 + 15);
}

#[tokio::test]
async fn stop_returns_at_once_when_the_app_already_exited() {
    let shared = shared(&["sleep", "30"]);
    let _app = start_app(&shared).unwrap().unwrap();
    shared.app.lock().unwrap().exited = Some(0);
    let began = Instant::now();
    stop_app(&shared, Duration::from_secs(10)).await;
    assert!(began.elapsed() < Duration::from_secs(2));
    // Clean up: the exit mark above stopped stop_app from signalling.
    shared.app.lock().unwrap().exited = None;
    terminate_app_group(&shared);
}

#[tokio::test]
async fn stop_ends_a_cooperative_app_with_term() {
    let shared = shared(&["sleep", "30"]);
    let app = start_app(&shared).unwrap().unwrap();
    let exit = tokio::spawn(async move { app.exit.await.unwrap().shell_status() });
    // The reaper reports through the receiver, which the test's `exited` mark mirrors.
    let stopper = stop_app(&shared, Duration::from_secs(5));
    let marker = async {
        let status = exit.await.unwrap();
        shared.app.lock().unwrap().exited = Some(status);
        status
    };
    let (_, status) = tokio::join!(stopper, marker);
    assert_eq!(status, 128 + 15);
}

#[tokio::test]
async fn stop_kills_an_app_that_ignores_term_after_the_grace() {
    let shared = shared(&["sh", "-c", "trap '' TERM; while true; do sleep 1; done"]);
    let app = start_app(&shared).unwrap().unwrap();
    // Let the shell install its trap before the signal arrives.
    tokio::time::sleep(Duration::from_millis(300)).await;
    stop_app(&shared, Duration::from_millis(300)).await;
    let info = tokio::time::timeout(Duration::from_secs(5), app.exit)
        .await
        .expect("the app outlived KILL")
        .unwrap();
    assert_eq!(info.shell_status(), 128 + 9);
}
