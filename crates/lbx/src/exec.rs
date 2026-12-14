//! `lbx exec`: run a command in a VM, stream its output here, and exit with its status.

use std::io::Write;

use lambox::proto::{ExecResult, ExecResultKind, ExecStartRequest};
use lambox::{Daemon, Error, ExecEvent, Result};
use tokio::io::AsyncReadExt;

pub struct ExecArgs {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub inherit_env: bool,
    pub user: Option<String>,
    pub timeout: Option<u32>,
    pub stdin: bool,
    /// Write NDJSON events to stdout instead of the raw output.
    pub json: bool,
}

/// A fresh exec id: `lbx-` and 12 random hex characters.
pub fn new_id() -> Result<String> {
    let mut bytes = [0u8; 6];
    getrandom::fill(&mut bytes).map_err(|e| Error::Invalid(e.to_string()))?;
    Ok(format!(
        "lbx-{}",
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

/// The status `lbx exec` exits with (protocol draft, section 6): the remote code, 128 plus
/// the signal, 124 for a timeout and 137 for a kill by the daemon.
pub fn exit_status(result: &ExecResult) -> i32 {
    match result.kind {
        ExecResultKind::Timeout => 124,
        ExecResultKind::Killed => 137,
        ExecResultKind::Signaled => 128 + result.signal.as_deref().map_or(1, signal_number),
        ExecResultKind::Exited => result.code.unwrap_or(1),
    }
}

/// Where the command's output goes: raw to this process's stdout and stderr, or with
/// `--json` as NDJSON events on stdout (`stdout`, `stderr`, `gap`, then one `exit`).
struct Sink<W: Write> {
    json: bool,
    /// This process's stdout, or a buffer in tests.
    stdout: W,
    pending: [Vec<u8>; 2],
}

/// Append `chunk` to `pending` and take the text that is complete. An incomplete UTF-8
/// sequence at the end stays in `pending` until the next chunk (or `flush`); invalid bytes
/// become U+FFFD and set the returned flag.
fn take_text(pending: &mut Vec<u8>, chunk: &[u8], flush: bool) -> (String, bool) {
    pending.extend_from_slice(chunk);
    let (mut text, mut lossy, mut at) = (String::new(), false, 0);
    while at < pending.len() {
        match std::str::from_utf8(&pending[at..]) {
            Ok(s) => {
                text.push_str(s);
                at = pending.len();
            }
            Err(e) => {
                let good = e.valid_up_to();
                text.push_str(&String::from_utf8_lossy(&pending[at..at + good]));
                match e.error_len() {
                    Some(n) => {
                        text.push('\u{FFFD}');
                        lossy = true;
                        at += good + n;
                    }
                    None if flush => {
                        text.push('\u{FFFD}');
                        lossy = true;
                        at = pending.len();
                    }
                    None => {
                        at += good;
                        break;
                    }
                }
            }
        }
    }
    pending.drain(..at);
    (text, lossy)
}

impl<W: Write> Sink<W> {
    fn new(json: bool, stdout: W) -> Self {
        Self {
            json,
            stdout,
            pending: [Vec::new(), Vec::new()],
        }
    }

    /// `channel` 0 is stdout, 1 is stderr.
    fn output(&mut self, channel: usize, data: &[u8]) -> std::io::Result<()> {
        if !self.json {
            return if channel == 0 {
                self.stdout
                    .write_all(data)
                    .and_then(|()| self.stdout.flush())
            } else {
                let mut err = std::io::stderr();
                err.write_all(data).and_then(|()| err.flush())
            };
        }
        let (text, lossy) = take_text(&mut self.pending[channel], data, false);
        self.event_text(channel, text, lossy)
    }

    fn event_text(&mut self, channel: usize, text: String, lossy: bool) -> std::io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let name = if channel == 0 { "stdout" } else { "stderr" };
        let mut line = serde_json::json!({"event": name, "data": text});
        if lossy {
            line["lossy"] = true.into();
        }
        writeln!(self.stdout, "{line}").and_then(|()| self.stdout.flush())
    }

    fn gap(&mut self, channel: u8, from: u64, to: u64) -> std::io::Result<()> {
        let which = if channel == 1 { "stdout" } else { "stderr" };
        if self.json {
            let line = serde_json::json!({"event": "gap", "stream": which, "bytes": to - from, "from": from, "to": to});
            writeln!(self.stdout, "{line}")
        } else {
            eprintln!(
                "lbx: {} bytes of {which} were lost (offsets {from} to {to})",
                to - from
            );
            Ok(())
        }
    }

    /// Flush what is held back, then write the `exit` event.
    fn exit(&mut self, result: &ExecResult, status: i32) -> std::io::Result<()> {
        if !self.json {
            return Ok(());
        }
        for channel in 0..2 {
            let (text, lossy) = take_text(&mut self.pending[channel], &[], true);
            self.event_text(channel, text, lossy)?;
        }
        writeln!(self.stdout, "{}", exit_event(result, status))?;
        self.stdout.flush()
    }
}

/// The last `--json` event: what the remote command did, and the status `lbx` exits with.
pub fn exit_event(result: &ExecResult, status: i32) -> serde_json::Value {
    serde_json::json!({
        "event": "exit",
        "kind": result.kind,
        "code": result.code,
        "signal": result.signal,
        "stdoutBytes": result.stdout_bytes,
        "stderrBytes": result.stderr_bytes,
        "truncated": result.truncated,
        "exitCode": status,
    })
}

pub async fn run(daemon: &Daemon, args: ExecArgs) -> Result<i32> {
    run_to(daemon, args, std::io::stdout()).await
}

async fn run_to<W: Write>(daemon: &Daemon, args: ExecArgs, stdout: W) -> Result<i32> {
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
    let mut sink = Sink::new(args.json, stdout);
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
                Some(ExecEvent::Stdout(b)) => sink.output(0, &b)?,
                Some(ExecEvent::Stderr(b)) => sink.output(1, &b)?,
                Some(ExecEvent::Gap { channel, from, to }) => sink.gap(channel, from, to)?,
                Some(ExecEvent::Exit(result)) => {
                    let _ = follower.ack().await;
                    if follower.reconnects() > 0 {
                        eprintln!("lbx: the output stream reconnected {} time(s)", follower.reconnects());
                    }
                    let status = if terminated { crate::signals::TERMINATED } else { exit_status(&result) };
                    sink.exit(&result, status)?;
                    return Ok(status);
                }
                None => return Err(Error::Invalid("the exec stream ended without a result".into())),
            },
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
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
            json: false,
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

    /// The `--json` lines `run_to` writes for `argv`, and the status.
    async fn json_run(argv: &[&str]) -> (Vec<serde_json::Value>, i32) {
        let d = crate::cp::testing::local_daemon().await;
        let mut a = args(argv);
        a.json = true;
        run_json(&d, a).await
    }

    async fn run_json(d: &Daemon, a: ExecArgs) -> (Vec<serde_json::Value>, i32) {
        let mut out = Vec::new();
        let status = run_to(d, a, &mut out).await.unwrap();
        let lines = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).expect("every stdout line is JSON"))
            .collect();
        (lines, status)
    }

    fn joined(lines: &[serde_json::Value], stream: &str) -> String {
        lines
            .iter()
            .filter(|l| l["event"] == stream)
            .map(|l| l["data"].as_str().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn json_mode_streams_events_and_ends_with_the_exit() {
        let (lines, status) =
            json_run(&["/bin/sh", "-c", "printf out; printf err >&2; exit 7"]).await;
        assert_eq!(status, 7);
        assert_eq!(
            (
                joined(&lines, "stdout").as_str(),
                joined(&lines, "stderr").as_str()
            ),
            ("out", "err")
        );
        assert_eq!(
            lines.last().unwrap(),
            &serde_json::json!({"event": "exit", "kind": "exited", "code": 7, "signal": null,
                "stdoutBytes": 3, "stderrBytes": 3, "truncated": false, "exitCode": 7})
        );
        assert_eq!(lines.iter().filter(|l| l["event"] == "exit").count(), 1);
    }

    #[tokio::test]
    async fn json_mode_reports_a_signal_and_a_timeout() {
        let (lines, status) = json_run(&["/bin/sh", "-c", "kill -TERM $$"]).await;
        let exit = lines.last().unwrap();
        assert_eq!(
            (
                status,
                exit["kind"].as_str(),
                exit["signal"].as_str(),
                exit["exitCode"].as_i64()
            ),
            (143, Some("signaled"), Some("TERM"), Some(143))
        );
        let d = crate::cp::testing::local_daemon().await;
        let mut slow = args(&["sleep", "30"]);
        slow.json = true;
        slow.timeout = Some(1);
        let (lines, status) = run_json(&d, slow).await;
        let exit = lines.last().unwrap();
        assert_eq!(
            (status, exit["kind"].as_str(), exit["exitCode"].as_i64()),
            (124, Some("timeout"), Some(124))
        );
    }

    #[tokio::test]
    async fn json_mode_keeps_non_utf8_output_as_json() {
        let (lines, _) = json_run(&["/bin/sh", "-c", r"printf 'a\377b'"]).await;
        assert_eq!(joined(&lines, "stdout"), "a\u{FFFD}b");
        assert!(lines.iter().any(|l| l["lossy"] == true));
    }

    #[tokio::test]
    async fn without_json_the_output_is_raw() {
        let d = crate::cp::testing::local_daemon().await;
        let mut out = Vec::new();
        let status = run_to(&d, args(&["/bin/sh", "-c", "printf raw; exit 2"]), &mut out)
            .await
            .unwrap();
        assert_eq!((out.as_slice(), status), (b"raw".as_slice(), 2));
    }

    #[test]
    fn each_stream_holds_back_its_own_partial_character() {
        let mut out = Vec::new();
        let mut sink = Sink::new(true, &mut out);
        sink.output(0, b"\xC3").unwrap();
        sink.output(1, b"e").unwrap();
        sink.output(0, b"\xA9").unwrap();
        drop(sink);
        let events: Vec<serde_json::Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            events,
            [
                serde_json::json!({"event": "stderr", "data": "e"}),
                serde_json::json!({"event": "stdout", "data": "\u{e9}"}),
            ]
        );
    }

    #[test]
    fn the_exit_event_carries_the_daemons_result() {
        let mut r = result(ExecResultKind::Killed, None, Some("KILL"));
        r.truncated = true;
        r.stdout_bytes = 9;
        r.stderr_bytes = 2;
        assert_eq!(
            exit_event(&r, 137),
            serde_json::json!({"event": "exit", "kind": "killed", "code": null, "signal": "KILL",
                "stdoutBytes": 9, "stderrBytes": 2, "truncated": true, "exitCode": 137})
        );
    }

    #[test]
    fn a_gap_is_an_event_with_its_offsets() {
        let mut out = Vec::new();
        let mut sink = Sink::new(true, &mut out);
        sink.gap(1, 100, 150).unwrap();
        sink.gap(2, 0, 5).unwrap();
        drop(sink);
        let lines: Vec<serde_json::Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            lines,
            [
                serde_json::json!({"event": "gap", "stream": "stdout", "bytes": 50, "from": 100, "to": 150}),
                serde_json::json!({"event": "gap", "stream": "stderr", "bytes": 5, "from": 0, "to": 5}),
            ]
        );
    }

    #[test]
    fn text_is_split_only_at_character_boundaries() {
        let mut pending = Vec::new();
        // "é" is C3 A9: the first byte waits for the second.
        assert_eq!(
            take_text(&mut pending, b"a\xC3", false),
            ("a".into(), false)
        );
        assert_eq!(
            take_text(&mut pending, b"\xA9b", false),
            ("\u{e9}b".into(), false)
        );
        assert!(pending.is_empty());
        // An invalid byte becomes U+FFFD and is flagged.
        assert_eq!(
            take_text(&mut pending, b"x\xFFy", false),
            ("x\u{FFFD}y".into(), true)
        );
        // A sequence still incomplete when the stream ends is flushed as U+FFFD.
        assert_eq!(
            take_text(&mut pending, b"\xE2\x82", false),
            (String::new(), false)
        );
        assert_eq!(
            take_text(&mut pending, b"", true),
            ("\u{FFFD}".into(), true)
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn ids_are_unique_and_valid_exec_ids() {
        let (a, b) = (new_id().unwrap(), new_id().unwrap());
        assert_ne!(a, b);
        assert!(a.starts_with("lbx-") && a.len() == 16);
    }
}
