//! `lbx sync` against a real `lambox-init` in this process: what a round sends, how it
//! compares, what it leaves alone, and `--watch`.
#![cfg(target_os = "linux")]

mod support;

use std::io::BufRead;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

use serde_json::Value;
use support::*;

/// Write a file and make it look old, so the racy-mtime rule does not resend it.
fn put(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    age(path, 100);
}

fn age(path: &Path, secs: u64) {
    let when = SystemTime::now() - Duration::from_secs(secs);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(when)
        .unwrap();
}

fn events(out: &Output) -> Vec<Value> {
    out.stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{l:?}: {e}")))
        .collect()
}

struct Setup {
    vm: fake_vm::Vm,
    cp: Stub,
    local: PathBuf,
    remote: PathBuf,
}

async fn setup(name: &str) -> Setup {
    setup_with(name, fake_vm::start(None).await).await
}

async fn setup_with(name: &str, vm: fake_vm::Vm) -> Setup {
    let cp = control_plane(vm.endpoint());
    Setup {
        vm,
        cp,
        local: scratch(&format!("{name}-local")),
        remote: scratch(&format!("{name}-remote")).join("target"),
    }
}

impl Setup {
    fn dest(&self) -> String {
        format!("m-1:{}", self.remote.display())
    }

    async fn sync(&self, extra: &[&str]) -> Output {
        let local = self.local.display().to_string();
        let dest = self.dest();
        let mut args = vec!["--json", "sync"];
        args.extend_from_slice(extra);
        args.push(&local);
        args.push(&dest);
        lbx(&self.cp, &args).run().await
    }

    fn fs_requests(&self) -> Vec<String> {
        self.vm.requests("/v1/fs")
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.remote.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_round_sends_everything_and_the_second_sends_nothing() {
    let s = setup("first").await;
    put(&s.local.join("a.txt"), "alpha");
    put(&s.local.join("src/b.rs"), "fn main() {}");
    put(&s.local.join("run.sh"), "#!/bin/sh\n");
    std::fs::set_permissions(s.local.join("run.sh"), PermissionsExt::from_mode(0o755)).unwrap();
    symlink("a.txt", s.local.join("link")).unwrap();

    let out = s.sync(&[]).await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let ev = &events(&out)[0];
    assert_eq!(ev["event"], "synced");
    assert_eq!(
        (ev["uploaded"].as_u64(), ev["removed"].as_u64()),
        (Some(3), Some(0))
    );
    assert_eq!(ev["requests"], 2, "one manifest and one upload: {ev}");
    assert_eq!(
        s.fs_requests(),
        ["GET /v1/fs/manifest", "PUT /v1/fs/tar"],
        "a round costs two requests whatever the file count"
    );
    assert_eq!(s.read("a.txt"), "alpha");
    assert_eq!(s.read("src/b.rs"), "fn main() {}");
    let mode = std::fs::metadata(s.remote.join("run.sh"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755);
    assert_eq!(
        std::fs::read_link(s.remote.join("link")).unwrap(),
        Path::new("a.txt")
    );

    let out = s.sync(&[]).await;
    let ev = &events(&out)[0];
    assert_eq!(
        (ev["uploaded"].as_u64(), ev["unchanged"].as_u64()),
        (Some(0), Some(5))
    );
    assert_eq!(
        ev["requests"], 1,
        "nothing to upload, so no upload request: {ev}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn one_changed_file_is_the_only_one_sent() {
    let s = setup("one").await;
    put(&s.local.join("a.txt"), "alpha");
    put(&s.local.join("b.txt"), "beta");
    s.sync(&[]).await;
    put(&s.local.join("b.txt"), "beta two");
    let out = s.sync(&[]).await;
    let ev = &events(&out)[0];
    assert_eq!(ev["upload_paths"], serde_json::json!(["b.txt"]));
    assert_eq!(ev["bytes"], 8);
    assert_eq!(s.read("b.txt"), "beta two");
    // Same size, new content, new mtime: still seen.
    put(&s.local.join("b.txt"), "BETA TWO");
    age(&s.local.join("b.txt"), 50);
    let ev = &events(&s.sync(&[]).await)[0].clone();
    assert_eq!(ev["upload_paths"], serde_json::json!(["b.txt"]));
    assert_eq!(s.read("b.txt"), "BETA TWO");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_modified_in_the_last_seconds_is_sent_again() {
    let s = setup("racy").await;
    std::fs::write(s.local.join("fresh.txt"), "one").unwrap();
    s.sync(&[]).await;
    std::fs::write(s.local.join("fresh.txt"), "two").unwrap();
    let ev = &events(&s.sync(&[]).await)[0].clone();
    assert_eq!(ev["upload_paths"], serde_json::json!(["fresh.txt"]));
    assert_eq!(s.read("fresh.txt"), "two");
}

#[tokio::test(flavor = "multi_thread")]
async fn checksum_finds_a_change_that_size_and_mtime_miss() {
    let s = setup("sum").await;
    put(&s.local.join("f.txt"), "aaaa");
    s.sync(&[]).await;
    // Same size and same mtime, different bytes.
    let when = std::fs::metadata(s.local.join("f.txt"))
        .unwrap()
        .modified()
        .unwrap();
    std::fs::write(s.local.join("f.txt"), "bbbb").unwrap();
    std::fs::File::options()
        .write(true)
        .open(s.local.join("f.txt"))
        .unwrap()
        .set_modified(when)
        .unwrap();
    let ev = &events(&s.sync(&[]).await)[0].clone();
    assert_eq!(ev["uploaded"], 0);
    assert_eq!(s.read("f.txt"), "aaaa");
    let ev = &events(&s.sync(&["--checksum"]).await)[0].clone();
    assert_eq!(ev["upload_paths"], serde_json::json!(["f.txt"]));
    assert_eq!(s.read("f.txt"), "bbbb");
    // Equal contents with --checksum: nothing to send, even when the mtime differs.
    age(&s.local.join("f.txt"), 10);
    let ev = &events(&s.sync(&["--checksum"]).await)[0].clone();
    assert_eq!(ev["uploaded"], 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn gitignore_exclude_and_include_decide_what_is_sent() {
    let s = setup("ignore").await;
    put(&s.local.join(".gitignore"), "*.log\nbuild/\n!keep.log\n");
    put(&s.local.join("a.rs"), "a");
    put(&s.local.join("app.log"), "log");
    put(&s.local.join("keep.log"), "kept by !");
    put(&s.local.join("build/out.o"), "o");
    put(&s.local.join("sub/.gitignore"), "local.txt\n");
    put(&s.local.join("sub/local.txt"), "x");
    put(&s.local.join("sub/b.rs"), "b");
    put(&s.local.join(".git/config"), "git");
    put(&s.local.join("docs/a.md"), "doc");
    put(&s.local.join("notes.tmp"), "tmp");
    let out = s
        .sync(&[
            "--exclude",
            "docs",
            "--exclude",
            "*.tmp",
            "--include",
            "build/",
        ])
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let ev = &events(&out)[0].clone();
    let mut sent: Vec<&str> = ev["upload_paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    sent.sort_unstable();
    assert_eq!(
        sent,
        [
            ".gitignore",
            "a.rs",
            "build",
            "build/out.o",
            "keep.log",
            "sub",
            "sub/.gitignore",
            "sub/b.rs"
        ]
    );
    // --no-gitignore brings back what .gitignore hid, but not .git or --exclude.
    let ev = &events(&s.sync(&["--no-gitignore", "--exclude", "docs"]).await)[0].clone();
    let sent = ev["upload_paths"].as_array().unwrap();
    for name in ["app.log", "sub/local.txt", "notes.tmp"] {
        assert!(sent.iter().any(|v| v == name), "{name} in {sent:?}");
    }
    assert!(
        !sent
            .iter()
            .any(|v| v.as_str().unwrap().starts_with(".git/"))
    );
    assert!(!s.remote.join(".git").exists() && !s.remote.join("docs").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn symlinks_are_sent_as_links_and_one_that_escapes_is_skipped() {
    let s = setup("links").await;
    put(&s.local.join("d/real.txt"), "real");
    symlink("real.txt", s.local.join("d/ok")).unwrap();
    symlink("d", s.local.join("dirlink")).unwrap();
    symlink("../../outside", s.local.join("d/up")).unwrap();
    symlink("/etc/passwd", s.local.join("abs")).unwrap();
    symlink("../x", s.local.join("top")).unwrap();
    let out = s.sync(&[]).await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let ev = &events(&out)[0].clone();
    let mut skipped: Vec<&str> = ev["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["path"].as_str().unwrap())
        .collect();
    skipped.sort_unstable();
    assert_eq!(skipped, ["abs", "d/up", "top"]);
    assert!(out.stderr.contains("skipped abs"), "{}", out.stderr);
    assert_eq!(
        std::fs::read_link(s.remote.join("d/ok")).unwrap(),
        Path::new("real.txt")
    );
    // A link to a directory is a link, not a copy of the directory.
    assert_eq!(
        std::fs::read_link(s.remote.join("dirlink")).unwrap(),
        Path::new("d")
    );
    assert!(std::fs::symlink_metadata(s.remote.join("abs")).is_err());
    // A changed link target is resent.
    std::fs::remove_file(s.local.join("d/ok")).unwrap();
    symlink("../d/real.txt", s.local.join("d/ok")).unwrap();
    let ev = &events(&s.sync(&[]).await)[0].clone();
    assert_eq!(ev["upload_paths"], serde_json::json!(["d/ok"]));
    assert_eq!(
        std::fs::read_link(s.remote.join("d/ok")).unwrap(),
        Path::new("../d/real.txt")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_symlink_in_the_vm_is_replaced_not_followed() {
    let s = setup("swap").await;
    let outside = scratch("swap-outside");
    std::fs::create_dir_all(&s.remote).unwrap();
    symlink(&outside, s.remote.join("d")).unwrap();
    put(&s.local.join("d/f.txt"), "inside");
    let out = s.sync(&[]).await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(!outside.join("f.txt").exists(), "wrote through a symlink");
    assert_eq!(s.read("d/f.txt"), "inside");
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_removes_extras_inside_the_target_and_nothing_else() {
    let s = setup("delete").await;
    put(&s.local.join(".gitignore"), "cache/\n");
    put(&s.local.join("keep.txt"), "keep");
    put(&s.local.join("dir/inner.txt"), "inner");
    s.sync(&[]).await;
    // Extras in the VM: a file, a directory tree, an ignored directory the app wrote, and a
    // sibling of the target that is not ours.
    std::fs::write(s.remote.join("extra.txt"), "x").unwrap();
    std::fs::create_dir_all(s.remote.join("gone/deep")).unwrap();
    std::fs::write(s.remote.join("gone/deep/f"), "x").unwrap();
    std::fs::write(s.remote.join("dir/extra2"), "x").unwrap();
    std::fs::create_dir_all(s.remote.join("cache")).unwrap();
    std::fs::write(s.remote.join("cache/app.db"), "x").unwrap();
    std::fs::create_dir_all(s.remote.join("mixed")).unwrap();
    std::fs::write(s.remote.join("mixed/stray"), "x").unwrap();
    std::fs::write(s.remote.parent().unwrap().join("sibling.txt"), "not ours").unwrap();

    // Without --delete they stay.
    let out = s.sync(&[]).await;
    assert_eq!(events(&out)[0]["removed"], 0);
    assert!(s.remote.join("extra.txt").exists());

    let out = s.sync(&["--delete", "--dry-run"]).await;
    let ev = &events(&out)[0].clone();
    assert_eq!(ev["dry_run"], true);
    let mut would: Vec<&str> = ev["remove_paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    would.sort_unstable();
    assert_eq!(would, ["dir/extra2", "extra.txt", "gone", "mixed"]);
    assert!(
        s.remote.join("extra.txt").exists(),
        "a dry run changes nothing"
    );

    let out = s.sync(&["--delete"]).await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let ev = &events(&out)[0].clone();
    assert_eq!(ev["removed"], 4);
    assert_eq!(ev["requests"], 2, "manifest and remove, no upload: {ev}");
    for gone in ["extra.txt", "gone", "dir/extra2", "mixed"] {
        assert!(!s.remote.join(gone).exists(), "{gone} should be gone");
    }
    assert!(s.remote.join("keep.txt").exists() && s.remote.join("dir/inner.txt").exists());
    assert!(
        s.remote.join("cache/app.db").exists(),
        "an ignored path is not deleted"
    );
    assert!(s.remote.parent().unwrap().join("sibling.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_type_is_replaced_without_delete() {
    let s = setup("types").await;
    put(&s.local.join("was_dir"), "now a file");
    put(&s.local.join("was_file/inside.txt"), "now a dir");
    std::fs::create_dir_all(s.remote.join("was_dir/sub")).unwrap();
    std::fs::write(s.remote.join("was_dir/sub/x"), "x").unwrap();
    std::fs::write(s.remote.join("was_file"), "x").unwrap();
    let out = s.sync(&[]).await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(events(&out)[0]["requests"], 3, "manifest, remove, upload");
    assert_eq!(s.read("was_dir"), "now a file");
    assert_eq!(s.read("was_file/inside.txt"), "now a dir");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_without_a_manifest_gets_what_changed_since_the_last_round() {
    let s = setup_with("legacy", fake_vm::start_legacy().await).await;
    put(&s.local.join("a.txt"), "alpha");
    put(&s.local.join("b.txt"), "beta");
    let out = s.sync(&[]).await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stderr.contains("no fs-manifest"), "{}", out.stderr);
    assert_eq!(events(&out)[0]["uploaded"], 2);
    assert_eq!(s.read("b.txt"), "beta");
    assert_eq!(
        s.fs_requests(),
        ["PUT /v1/fs/tar"],
        "no manifest was asked for"
    );

    let out = s.sync(&["--delete"]).await;
    assert_eq!(out.code, 2, "{}", out.stderr);
    assert!(out.stderr.contains("fs-manifest"), "{}", out.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_arguments_are_usage_errors_before_anything_is_sent() {
    let s = setup("usage").await;
    let local = s.local.display().to_string();
    for (args, code) in [
        (vec!["sync", &local, "elsewhere"], 2),
        (vec!["sync", &local, "m-1:relative"], 2),
        (vec!["sync", "--delete", &local, "m-1:/"], 2),
        (vec!["sync", "--dry-run", "--watch", &local, "m-1:/x"], 2),
        (vec!["sync", "--debounce", "5", &local, "m-1:/x"], 2),
        (vec!["sync", "--exclude", "[z-a]", &local, "m-1:/x"], 2),
        (vec!["sync", "/nonexistent-lbx-dir", "m-1:/x"], 6),
    ] {
        let out = lbx(&s.cp, &args).run().await;
        assert_eq!(out.code, code, "{args:?}: {}", out.stderr);
    }
    put(&s.local.join("f"), "x");
    let file = s.local.join("f").display().to_string();
    let out = lbx(&s.cp, &["sync", &file, "m-1:/x"]).run().await;
    assert_eq!(out.code, 2, "{}", out.stderr);
    assert!(s.vm.requests("/v1/fs").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_remote_directory_is_created() {
    let s = setup("mkdir").await;
    let deep = s.remote.join("a/b/c");
    put(&s.local.join("f"), "x");
    let local = s.local.display().to_string();
    let dest = format!("m-1:{}", deep.display());
    let out = lbx(&s.cp, &["sync", &local, &dest]).run().await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(std::fs::read_to_string(deep.join("f")).unwrap(), "x");
    assert!(out.stdout.is_empty(), "without --json, stdout stays empty");
    assert!(out.stderr.contains("sent 1 files"), "{}", out.stderr);
}

// ---------------------------------------------------------------------------- watch

/// `lbx sync --watch` running, with its stdout lines arriving on a channel.
struct Watching {
    child: Spawned,
    lines: mpsc::Receiver<Value>,
}

impl Watching {
    fn start(s: &Setup, extra: &[&str]) -> Watching {
        let local = s.local.display().to_string();
        let dest = s.dest();
        let mut args = vec!["--json", "sync", "--watch"];
        args.extend_from_slice(extra);
        args.push(&local);
        args.push(&dest);
        let mut child = lbx(&s.cp, &args).spawn();
        let stdout = child.take_stdout();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
            {
                let _ = tx.send(serde_json::from_str::<Value>(&line).unwrap());
            }
        });
        Watching { child, lines: rx }
    }

    /// The next event named `name`, within 20 s.
    fn next(&self, name: &str) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let v = self
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no {name} event within 20 s"));
            if v["event"] == name {
                return v;
            }
        }
    }

    /// Wait until `path` exists (or not) in the VM's directory.
    fn until(&self, what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn watch_syncs_each_change_and_stops_cleanly() {
    let s = setup("watch").await;
    put(&s.local.join("a.txt"), "alpha");
    put(&s.local.join(".gitignore"), "ignored/\n");
    let mut w =
        tokio::task::block_in_place(|| Watching::start(&s, &["--delete", "--debounce", "100"]));
    let (first, watching) = tokio::task::block_in_place(|| {
        let watching = w.next("watching");
        (w.next("synced"), watching)
    });
    assert_eq!(watching["debounce_ms"], 100);
    assert_eq!(
        (first["trigger"].as_str(), first["uploaded"].as_u64()),
        (Some("initial"), Some(2))
    );

    tokio::task::block_in_place(|| {
        // An edit.
        std::fs::write(s.local.join("a.txt"), "alpha two").unwrap();
        let ev = w.next("synced");
        assert_eq!(ev["upload_paths"], serde_json::json!(["a.txt"]), "{ev}");
        assert_eq!(ev["trigger"], "change");
        assert_eq!(s.read("a.txt"), "alpha two");

        // A burst of writes is one round.
        let before = s.vm.requests("/v1/fs/tar").len();
        for n in 0..6 {
            std::fs::write(s.local.join(format!("burst{n}.txt")), "x").unwrap();
        }
        let ev = w.next("synced");
        assert_eq!(ev["uploaded"], 6, "{ev}");
        assert_eq!(s.vm.requests("/v1/fs/tar").len(), before + 1);

        // A new directory with a file in it, and writes to an ignored one.
        std::fs::create_dir_all(s.local.join("new/deeper")).unwrap();
        std::fs::create_dir_all(s.local.join("ignored")).unwrap();
        std::fs::write(s.local.join("ignored/junk"), "junk").unwrap();
        std::fs::write(s.local.join("new/deeper/f.txt"), "deep").unwrap();
        w.until("new/deeper/f.txt reaches the VM", || {
            s.remote.join("new/deeper/f.txt").exists()
        });
        assert!(!s.remote.join("ignored").exists());

        // A file written inside the new directory is seen (the directory is watched now).
        std::thread::sleep(Duration::from_millis(500));
        std::fs::write(s.local.join("new/deeper/g.txt"), "more").unwrap();
        w.until("new/deeper/g.txt reaches the VM", || {
            s.remote.join("new/deeper/g.txt").exists()
        });

        // A delete.
        std::fs::remove_file(s.local.join("a.txt")).unwrap();
        // Wait for the round's own report: stopping in the middle of a round leaves it out of
        // the summary.
        let ev = loop {
            let ev = w.next("synced");
            if ev["removed"] == 1 {
                break ev;
            }
        };
        assert_eq!(ev["remove_paths"], serde_json::json!(["a.txt"]), "{ev}");
        assert!(!s.remote.join("a.txt").exists());

        w.child.signal("TERM");
        let stopped = w.next("stopped");
        assert!(stopped["rounds"].as_u64().unwrap() >= 5, "{stopped}");
        assert!(stopped["uploaded"].as_u64().unwrap() >= 9, "{stopped}");
        assert!(stopped["removed"].as_u64().unwrap() >= 1, "{stopped}");
        assert_eq!(w.child.wait_code(), 0);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_stops_a_watch_with_a_summary() {
    let s = setup("watch-int").await;
    put(&s.local.join("a.txt"), "alpha");
    let mut w = tokio::task::block_in_place(|| Watching::start(&s, &[]));
    tokio::task::block_in_place(|| {
        w.next("synced");
        w.child.signal("INT");
        let stopped = w.next("stopped");
        assert_eq!(stopped["rounds"], 1);
        assert_eq!(w.child.wait_code(), 0);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_watch_against_an_older_daemon_still_sends_each_change() {
    let s = setup_with("watch-legacy", fake_vm::start_legacy().await).await;
    put(&s.local.join("a.txt"), "alpha");
    put(&s.local.join("b.txt"), "beta");
    let mut w = tokio::task::block_in_place(|| Watching::start(&s, &["--debounce", "100"]));
    tokio::task::block_in_place(|| {
        assert_eq!(w.next("synced")["uploaded"], 2);
        std::fs::write(s.local.join("b.txt"), "beta two").unwrap();
        let ev = w.next("synced");
        assert_eq!(ev["upload_paths"], serde_json::json!(["b.txt"]), "{ev}");
        assert_eq!(s.read("b.txt"), "beta two");
        w.child.signal("TERM");
        assert_eq!(w.child.wait_code(), 0);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_watch_stops_with_an_error_when_a_round_cannot_succeed() {
    let s = setup("watch-fail").await;
    put(&s.local.join("a.txt"), "alpha");
    let local = s.local.display().to_string();
    // The target's parent is a file, so the daemon refuses the upload: not retryable.
    std::fs::create_dir_all(s.remote.parent().unwrap()).unwrap();
    std::fs::write(s.remote.parent().unwrap().join("blocker"), "x").unwrap();
    let dest = format!("m-1:{}/blocker/sub", s.remote.parent().unwrap().display());
    let out = lbx(&s.cp, &["--json", "sync", "--watch", &local, &dest])
        .run()
        .await;
    assert_ne!(out.code, 0);
    assert!(out.stderr.contains("\"event\":\"error\""), "{}", out.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_lists_what_it_would_do_and_changes_nothing() {
    let s = setup("dry").await;
    put(&s.local.join("new.txt"), "n");
    std::fs::create_dir_all(&s.remote).unwrap();
    std::fs::write(s.remote.join("stale.txt"), "s").unwrap();
    let local = s.local.display().to_string();
    let dest = s.dest();
    let out = lbx(&s.cp, &["sync", "--dry-run", "--delete", &local, &dest])
        .run()
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout, "remove stale.txt\nsend new.txt\n");
    assert!(
        out.stderr.contains("would send 1 files") && out.stderr.contains("1 to remove"),
        "{}",
        out.stderr
    );
    assert!(s.remote.join("stale.txt").exists() && !s.remote.join("new.txt").exists());
    assert_eq!(s.vm.requests("/v1/fs"), ["GET /v1/fs/manifest"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_skipped_symlink_is_reported_once_not_after_every_round() {
    let s = setup("watch-skip").await;
    put(&s.local.join("a.txt"), "alpha");
    // A subdirectory makes the watcher run one more round after the first, which finds nothing.
    put(&s.local.join("sub/b.txt"), "beta");
    symlink("../../outside", s.local.join("escape")).unwrap();
    let mut w = tokio::task::block_in_place(|| Watching::start(&s, &["--debounce", "100"]));
    tokio::task::block_in_place(|| {
        let first = w.next("synced");
        assert_eq!(first["skipped"][0]["path"], "escape");
        // Let the idle round after the first one run before the edit.
        std::thread::sleep(Duration::from_millis(1000));
        std::fs::write(s.local.join("a.txt"), "alpha two").unwrap();
        // The next event is the edit's, with nothing skipped repeated for the idle rounds
        // between: it names the edit and still lists the skip it is made of.
        let ev = w.next("synced");
        assert_eq!(ev["upload_paths"], serde_json::json!(["a.txt"]), "{ev}");
        w.child.signal("TERM");
        assert_eq!(w.child.wait_code(), 0);
    });
}

/// The way tools/e2e/cli-e2e.sh runs and stops a watch: a background job of a script, under
/// its `timeout` wrapper, stopped with `stop_bounded`. On a host whose `timeout` is uutils
/// (Ubuntu 26.04, the CI runners) signalling the wrapper itself made the job exit 124.
#[tokio::test(flavor = "multi_thread")]
async fn a_watch_under_the_e2e_wrapper_exits_0_when_stopped() {
    let s = setup("watch-e2e").await;
    put(&s.local.join("a.txt"), "alpha");
    let dir = scratch("watch-e2e-run");
    let helpers = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/e2e/bounded.sh");
    let script = r#"
        . "$HELPERS"
        bounded_wrapper "$LBX" "$DIR/lbx"
        "$DIR/lbx" --json sync --watch "$SRC" "$DEST" >"$DIR/w.out" 2>"$DIR/w.err" &
        pid=$!
        for _ in $(seq 1 200); do grep -q '"event":"synced"' "$DIR/w.out" && break; sleep 0.1; done
        stop_bounded "$pid" TERM
        wait "$pid"
        echo $? >"$DIR/code"
    "#;
    let mut c = lbx(&s.cp, &[]).command();
    c.env("HELPERS", &helpers)
        .env("LBX", env!("CARGO_BIN_EXE_lbx"))
        .env("DIR", &dir)
        .env("SRC", &s.local)
        .env("DEST", s.dest());
    let mut bash = std::process::Command::new("bash");
    bash.args(["-c", script]);
    for (k, v) in c.get_envs() {
        if let Some(v) = v {
            bash.env(k, v);
        }
    }
    // The VM's daemon in this process reaps children, so the status is read from a file.
    tokio::task::block_in_place(|| {
        let _ = bash.status();
    });
    let code = std::fs::read_to_string(dir.join("code")).unwrap_or_default();
    let err = std::fs::read_to_string(dir.join("w.err")).unwrap_or_default();
    assert_eq!(code.trim(), "0", "{err}");
    let out = std::fs::read_to_string(dir.join("w.out")).unwrap();
    assert!(out.contains("\"event\":\"stopped\""), "{out}");
}
