//! `lbx sync` end to end, in this process, on any operating system: a loopback stub of the
//! daemon's file routes stands in for the VM, and the real file watcher runs on a temporary
//! directory. These are the tests CI runs on Linux, macOS and Windows; the tests that use
//! the real `lambox-init` (`tests/sync.rs`) are Linux only.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post, put};
use lambox::Daemon;
use lambox::proto::{FsManifest, FsManifestEntry, FsRemoveRequest, FsRemoveResult, FsType};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::sync::{Host, Options, Syncer};
use crate::watch;

#[derive(Clone, Default)]
struct Stub {
    requests: Arc<Mutex<Vec<String>>>,
}

#[derive(Deserialize)]
struct PathQuery {
    path: String,
    #[serde(default)]
    hash: Option<String>,
}

fn walk(root: &Path, dir: &Path, hashes: bool, out: &mut Vec<FsManifestEntry>) {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    for name in names {
        let path = dir.join(name);
        let meta = std::fs::symlink_metadata(&path).unwrap();
        let rel = path
            .strip_prefix(root)
            .unwrap()
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let kind = if meta.is_dir() {
            FsType::Dir
        } else {
            FsType::File
        };
        let mtime = meta
            .modified()
            .unwrap()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        out.push(FsManifestEntry {
            path: rel,
            kind,
            size: if meta.is_file() { meta.len() } else { 0 },
            // Modes do not travel through this stub's file system; the planner on a host
            // without Unix modes compares the 0644 and 0755 it derived, so report the same.
            mode: if meta.is_dir() { "0755" } else { "0644" }.into(),
            mtime,
            sha256: (hashes && meta.is_file()).then(|| {
                Sha256::digest(std::fs::read(&path).unwrap())
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect()
            }),
            target: None,
        });
        if meta.is_dir() {
            walk(root, &path, hashes, out);
        }
    }
}

async fn health() -> impl IntoResponse {
    Json(serde_json::json!({
        "proto": 1, "daemon": "stub", "state": "ready",
        "features": ["exec", "fs", "tcp", "fs-manifest"],
    }))
}

async fn manifest(State(s): State<Stub>, Query(q): Query<PathQuery>) -> impl IntoResponse {
    s.requests.lock().unwrap().push("manifest".into());
    let root = PathBuf::from(&q.path);
    let mut entries = Vec::new();
    let exists = root.is_dir();
    if exists {
        walk(&root, &root, q.hash.as_deref() == Some("1"), &mut entries);
    }
    Json(FsManifest { exists, entries })
}

async fn remove(State(s): State<Stub>, body: Bytes) -> impl IntoResponse {
    s.requests.lock().unwrap().push("remove".into());
    let r: FsRemoveRequest = serde_json::from_slice(&body).unwrap();
    let mut removed = 0;
    for name in &r.names {
        assert!(!name.starts_with('/') && !name.contains(".."), "{name}");
        let path = Path::new(&r.path).join(name);
        if path.is_dir() {
            std::fs::remove_dir_all(&path).unwrap();
            removed += 1;
        } else if path.exists() {
            std::fs::remove_file(&path).unwrap();
            removed += 1;
        }
    }
    Json(FsRemoveResult { removed })
}

async fn tar_upload(
    State(s): State<Stub>,
    Query(q): Query<PathQuery>,
    body: Bytes,
) -> impl IntoResponse {
    s.requests.lock().unwrap().push("tar".into());
    std::fs::create_dir_all(&q.path).unwrap();
    let mut archive = tar::Archive::new(&body[..]);
    archive.set_preserve_mtime(true);
    let mut members = 0;
    for entry in archive.entries().unwrap() {
        entry.unwrap().unpack_in(&q.path).unwrap();
        members += 1;
    }
    Json(serde_json::json!({"members": members, "bytes": body.len()}))
}

async fn start() -> (Daemon, Stub) {
    let stub = Stub::default();
    let app = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/fs/manifest", get(manifest))
        .route("/v1/fs/remove", post(remove))
        .route("/v1/fs/tar", put(tar_upload))
        .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (Daemon::direct(&format!("http://127.0.0.1:{port}")), stub)
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lbx-portable-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // The path the watcher reports is the real one (`/private/var` on macOS, a verbatim path
    // on Windows), so the tests use it too.
    dir.canonicalize().unwrap()
}

fn old(path: &Path, secs: u64) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(secs))
        .unwrap();
}

fn put_file(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    old(path, 120);
}

fn options(local: &Path, remote: &Path) -> Options {
    Options {
        local: local.to_path_buf(),
        remote: remote.to_string_lossy().into_owned(),
        delete: true,
        dry_run: false,
        checksum: false,
        gitignore: true,
        excludes: vec![],
        includes: vec![],
        executables: vec![],
        // Modes would depend on the umask; the stub reports the derived ones.
        host: Host {
            unix_modes: false,
            ..Host::current()
        },
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn rounds_send_only_what_changed_and_delete_stays_inside_the_target() {
    let (daemon, stub) = start().await;
    let (local, remote) = (scratch("rounds-l"), scratch("rounds-r").join("target"));
    put_file(&local.join("a.txt"), "alpha");
    put_file(&local.join("lib/b.txt"), "beta");
    put_file(&local.join("ignored/c.txt"), "no");
    put_file(&local.join(".gitignore"), "ignored/\n");
    let sibling = remote.parent().unwrap().join("sibling.txt");
    std::fs::write(&sibling, "not ours").unwrap();

    let mut syncer = Syncer::connect(daemon, options(&local, &remote))
        .await
        .unwrap();
    let first = syncer.round("t", HashSet::new(), true).await.unwrap();
    assert_eq!((first.uploaded, first.requests), (3, 2), "{first:?}");
    assert_eq!(read(&remote.join("lib/b.txt")), "beta");
    assert!(!remote.join("ignored").exists());

    let second = syncer.round("t", HashSet::new(), true).await.unwrap();
    assert_eq!((second.uploaded, second.requests), (0, 1), "{second:?}");

    put_file(&local.join("a.txt"), "alpha, edited");
    let third = syncer.round("t", HashSet::new(), true).await.unwrap();
    assert_eq!(third.upload_paths, ["a.txt"], "{third:?}");
    assert_eq!(read(&remote.join("a.txt")), "alpha, edited");

    std::fs::write(remote.join("extra.txt"), "x").unwrap();
    std::fs::create_dir_all(remote.join("ignored")).unwrap();
    std::fs::write(remote.join("ignored/db"), "keep").unwrap();
    std::fs::remove_file(local.join("lib/b.txt")).unwrap();
    let fourth = syncer.round("t", HashSet::new(), true).await.unwrap();
    assert_eq!(fourth.removed, 2, "{fourth:?}");
    assert!(!remote.join("extra.txt").exists() && !remote.join("lib/b.txt").exists());
    assert_eq!(
        read(&remote.join("ignored/db")),
        "keep",
        "an ignored path stays"
    );
    assert_eq!(read(&sibling), "not ours", "a sibling of the target stays");
    let seen: Vec<String> = stub.requests.lock().unwrap().clone();
    assert_eq!(
        seen,
        [
            "manifest", "tar", "manifest", "manifest", "tar", "manifest", "remove"
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn crlf_files_compare_by_their_bytes() {
    let (daemon, _) = start().await;
    let (local, remote) = (scratch("crlf-l"), scratch("crlf-r").join("target"));
    put_file(&local.join("w.txt"), "one\r\ntwo\r\n");
    let mut o = options(&local, &remote);
    o.checksum = true;
    let mut syncer = Syncer::connect(daemon, o).await.unwrap();
    syncer.round("t", HashSet::new(), true).await.unwrap();
    assert_eq!(
        std::fs::read(remote.join("w.txt")).unwrap(),
        b"one\r\ntwo\r\n"
    );
    // The same bytes, a new mtime: nothing to send. The same size with LF endings: sent.
    old(&local.join("w.txt"), 30);
    assert_eq!(
        syncer
            .round("t", HashSet::new(), true)
            .await
            .unwrap()
            .uploaded,
        0
    );
    put_file(&local.join("w.txt"), "one\ntwo\n\n\n");
    assert_eq!(
        syncer
            .round("t", HashSet::new(), true)
            .await
            .unwrap()
            .uploaded,
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn watch_follows_an_edit_an_atomic_save_a_new_directory_and_a_delete() {
    let (daemon, _) = start().await;
    let (local, remote) = (scratch("watch-l"), scratch("watch-r").join("target"));
    put_file(&local.join("a.txt"), "alpha");
    put_file(&local.join("sub/b.txt"), "beta");
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(watch::watch_until(
        daemon,
        options(&local, &remote),
        Duration::from_millis(100),
        true,
        async {
            let _ = stop_rx.await;
        },
    ));
    let until = |what: &'static str, done: Box<dyn Fn() -> bool + Send>| async move {
        for _ in 0..300 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("timed out: {what}");
    };
    let r = remote.clone();
    until(
        "the first round",
        Box::new(move || r.join("sub/b.txt").exists()),
    )
    .await;
    // Let the watches on the subdirectories settle.
    tokio::time::sleep(Duration::from_millis(1500)).await;

    std::fs::write(local.join("a.txt"), "alpha, edited").unwrap();
    let r = remote.clone();
    until(
        "an edit",
        Box::new(move || read(&r.join("a.txt")) == "alpha, edited"),
    )
    .await;

    // An atomic save: write a temporary file, then rename it over the target.
    std::fs::write(local.join("a.txt.tmp"), "saved atomically").unwrap();
    std::fs::rename(local.join("a.txt.tmp"), local.join("a.txt")).unwrap();
    let r = remote.clone();
    until(
        "an atomic save",
        Box::new(move || read(&r.join("a.txt")) == "saved atomically"),
    )
    .await;
    assert!(
        !remote.join("a.txt.tmp").exists(),
        "the temporary name is not left behind"
    );

    std::fs::create_dir_all(local.join("new/deep")).unwrap();
    std::fs::write(local.join("new/deep/c.txt"), "gamma").unwrap();
    let r = remote.clone();
    until(
        "a new directory",
        Box::new(move || read(&r.join("new/deep/c.txt")) == "gamma"),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    std::fs::write(local.join("new/deep/d.txt"), "delta").unwrap();
    let r = remote.clone();
    until(
        "a file in the new directory",
        Box::new(move || read(&r.join("new/deep/d.txt")) == "delta"),
    )
    .await;

    // A flood: many files at once are one burst.
    for n in 0..200 {
        std::fs::write(local.join(format!("sub/f{n}.txt")), format!("{n}")).unwrap();
    }
    let r = remote.clone();
    until(
        "a flood",
        Box::new(move || read(&r.join("sub/f199.txt")) == "199"),
    )
    .await;

    std::fs::remove_file(local.join("sub/b.txt")).unwrap();
    let r = remote.clone();
    until("a delete", Box::new(move || !r.join("sub/b.txt").exists())).await;

    stop_tx.send(()).unwrap();
    assert_eq!(task.await.unwrap().unwrap(), 0);
}

#[test]
fn a_flood_of_written_paths_becomes_a_full_compare() {
    let root = PathBuf::from("root");
    let filter = Options {
        local: root.clone(),
        remote: "/r".into(),
        delete: false,
        dry_run: false,
        checksum: false,
        gitignore: false,
        excludes: vec![],
        includes: vec![],
        executables: vec![],
        host: Host::current(),
    }
    .filter()
    .unwrap();
    let paths: Vec<PathBuf> = (0..10_001).map(|n| root.join(format!("f{n}"))).collect();
    let (mut touched, mut everything) = (HashSet::new(), false);
    assert!(watch::absorb(
        &root,
        &filter,
        false,
        &paths,
        &mut touched,
        &mut everything
    ));
    assert!(everything && touched.is_empty());
    let (mut touched, mut everything) = (HashSet::new(), false);
    assert!(watch::absorb(
        &root,
        &filter,
        false,
        &paths[..3],
        &mut touched,
        &mut everything
    ));
    assert!(!everything && touched.len() == 3);
    // An event with no path means the watcher lost some.
    assert!(watch::absorb(
        &root,
        &filter,
        false,
        &[],
        &mut touched,
        &mut everything
    ));
    assert!(everything);
}
