//! `lmv exec`: run a command in a VM, stream its output here, and exit with its status.

use std::io::Write;

use lambda_microvm::proto::{ExecResult, ExecResultKind, ExecStartRequest};
use lambda_microvm::{Daemon, Error, ExecEvent, Result};
use tokio::io::AsyncReadExt;

pub struct ExecArgs {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub inherit_env: bool,
    pub user: Option<String>,
    pub timeout: Option<u32>,
    pub stdin: bool,
}

/// A fresh exec id: `lmv-` and 12 random hex characters.
pub fn new_id() -> Result<String> {
    let mut bytes = [0u8; 6];
    getrandom::fill(&mut bytes).map_err(|e| Error::Invalid(e.to_string()))?;
    Ok(format!(
        "lmv-{}",
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))
}

fn signal_number(name: &str) -> i32 {
    match name {
        "HUP" => 1,
        "INT" => 2,
        "QUIT" => 3,
        "ILL" => 4,
        "TRAP" => 5,
        "ABRT" => 6,
        "BUS" => 7,
        "FPE" => 8,
        "KILL" => 9,
        "USR1" => 10,
        "SEGV" => 11,
        "USR2" => 12,
        "PIPE" => 13,
        "ALRM" => 14,
        "TERM" => 15,
        other => other.parse().unwrap_or(1),
    }
}

/// The status `lmv exec` exits with (protocol draft, section 6): the remote code, 128 plus
/// the signal, 124 for a timeout and 137 for a kill by the daemon.
pub fn exit_status(result: &ExecResult) -> i32 {
    match result.kind {
        ExecResultKind::Timeout => 124,
        ExecResultKind::Killed => 137,
        ExecResultKind::Signaled => 128 + result.signal.as_deref().map_or(1, signal_number),
        ExecResultKind::Exited => result.code.unwrap_or(1),
    }
}

pub async fn run(daemon: &Daemon, args: ExecArgs) -> Result<i32> {
    let id = new_id()?;
    let request = ExecStartRequest {
        id: id.clone(),
        argv: args.argv,
        cwd: args.cwd,
        env: args.env.into_iter().collect(),
        inherit_image_env: args.inherit_env,
        user: args.user,
        group: None,
        stdin: args.stdin,
        timeout_sec: args.timeout,
        kill_grace_sec: None,
        session: None,
    };
    let mut follower = daemon.exec_run(&request).await?;

    // stdin is read on its own task and handed over through a channel, so reading it never
    // holds the stream.
    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::channel::<Option<Vec<u8>>>(4);
    if args.stdin {
        tokio::spawn(async move {
            let mut input = tokio::io::stdin();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match input.read(&mut buf).await {
                    Ok(0) | Err(_) => {
                        let _ = stdin_tx.send(None).await;
                        return;
                    }
                    Ok(n) => {
                        if stdin_tx.send(Some(buf[..n].to_vec())).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
    } else {
        drop(stdin_tx);
    }
    let mut stdin_open = args.stdin;
    let mut interrupts = 0u32;
    let mut terminated = false;
    let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
    loop {
        tokio::select! {
            chunk = stdin_rx.recv(), if stdin_open => {
                let stream = follower.stream().await?;
                let sent = match chunk.flatten() {
                    Some(data) => stream.send_stdin(&data).await,
                    None => {
                        stdin_open = false;
                        stream.close_stdin().await
                    }
                };
                if let Err(e) = sent {
                    // A start that failed on the start socket closes it after its error
                    // event, so that event, not the failed send, is the cause to report.
                    return Err(match follower.next().await {
                        Err(start) => start,
                        _ => e,
                    });
                }
            }
            _ = tokio::signal::ctrl_c() => {
                interrupts += 1;
                if interrupts == 1 {
                    // First Ctrl-C goes to the remote process; a second one kills it.
                    let _ = daemon.exec_signal(&id, "INT").await;
                } else {
                    let _ = daemon.exec_kill(&id).await;
                }
            }
            // Asked to stop (SAM CLI's stop signal): stop the remote command too, rather than
            // leave it running in the VM, then exit once it has ended.
            () = crate::signals::terminate(), if !terminated => {
                terminated = true;
                let _ = daemon.exec_kill(&id).await;
            }
            event = follower.next() => match event? {
                Some(ExecEvent::Stdout(b)) => {
                    out.write_all(&b)?;
                    out.flush()?;
                }
                Some(ExecEvent::Stderr(b)) => {
                    err.write_all(&b)?;
                    err.flush()?;
                }
                Some(ExecEvent::Gap { channel, from, to }) => {
                    let which = if channel == 1 { "stdout" } else { "stderr" };
                    eprintln!("lmv: {} bytes of {which} were lost (offsets {from} to {to})", to - from);
                }
                Some(ExecEvent::Exit(result)) => {
                    let _ = follower.ack().await;
                    if follower.reconnects() > 0 {
                        eprintln!("lmv: the output stream reconnected {} time(s)", follower.reconnects());
                    }
                    return Ok(if terminated { crate::signals::TERMINATED } else { exit_status(&result) });
                }
                None => return Err(Error::Invalid("the exec stream ended without a result".into())),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(kind: ExecResultKind, code: Option<i32>, signal: Option<&str>) -> ExecResult {
        ExecResult {
            kind,
            code,
            signal: signal.map(String::from),
            stdout_bytes: 0,
            stderr_bytes: 0,
            truncated: false,
        }
    }

    #[test]
    fn exit_statuses_follow_the_protocol() {
        assert_eq!(
            exit_status(&result(ExecResultKind::Exited, Some(3), None)),
            3
        );
        assert_eq!(
            exit_status(&result(ExecResultKind::Signaled, None, Some("TERM"))),
            143
        );
        assert_eq!(
            exit_status(&result(ExecResultKind::Signaled, None, Some("KILL"))),
            137
        );
        assert_eq!(
            exit_status(&result(ExecResultKind::Timeout, None, Some("TERM"))),
            124
        );
        assert_eq!(
            exit_status(&result(ExecResultKind::Killed, None, Some("KILL"))),
            137
        );
    }

    fn args(argv: &[&str]) -> ExecArgs {
        ExecArgs {
            argv: argv.iter().map(|s| s.to_string()).collect(),
            cwd: None,
            env: vec![("GREETING".into(), "hi".into())],
            inherit_env: false,
            user: None,
            timeout: None,
            stdin: false,
        }
    }

    #[tokio::test]
    async fn run_returns_the_remote_status() {
        let d = crate::cp::testing::local_daemon().await;
        assert_eq!(
            run(
                &d,
                args(&["/bin/sh", "-c", "test \"$GREETING\" = hi && exit 5"])
            )
            .await
            .unwrap(),
            5
        );
        assert_eq!(
            run(&d, args(&["/bin/sh", "-c", "kill -TERM $$"]))
                .await
                .unwrap(),
            143
        );
        let mut slow = args(&["sleep", "30"]);
        slow.timeout = Some(1);
        assert_eq!(run(&d, slow).await.unwrap(), 124);
        // Finished execs are acknowledged, so they do not pile up in the daemon.
        assert!(d.exec_list().await.unwrap().is_empty());
        assert!(run(&d, args(&["/no/such/program"])).await.is_err());
    }

    #[test]
    fn ids_are_unique_and_valid_exec_ids() {
        let (a, b) = (new_id().unwrap(), new_id().unwrap());
        assert_ne!(a, b);
        assert!(a.starts_with("lmv-") && a.len() == 16);
    }
}
