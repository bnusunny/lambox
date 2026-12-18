//! File routes over a real socket (protocol draft, section 7): stat, download with Range,
//! atomic upload, and tar upload and download, including archives that try to escape.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use lambox_init::config::Config;
use lambox_init::state::Shared;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct Daemon {
    port: u16,
}

struct Reply {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    fn code(&self) -> String {
        self.json()["code"].as_str().unwrap_or_default().to_string()
    }
}

async fn daemon_with(config: Config) -> Daemon {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = Config { port, ..config };
    tokio::spawn(lambox_init::serve(Arc::new(Shared::new(config)), listener));
    let d = Daemon { port };
    let body = json!({"microvmId": "m"}).to_string();
    let r = d
        .request(
            "POST",
            "/aws/lambda-microvms/runtime/v1/run",
            &[],
            body.as_bytes(),
        )
        .await;
    assert_eq!(r.status, 200);
    d
}

async fn daemon() -> Daemon {
    daemon_with(Config::default()).await
}

fn q(path: &Path) -> String {
    path.to_str()
        .unwrap()
        .replace('%', "%25")
        .replace(' ', "%20")
}

impl Daemon {
    async fn request(
        &self,
        method: &str,
        path: &str,
        extra: &[(&str, &str)],
        body: &[u8],
    ) -> Reply {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in extra {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("a response head");
        let headers = String::from_utf8_lossy(&raw[..split]).to_string();
        let status = headers.split(' ').nth(1).unwrap().parse().unwrap();
        let mut body = raw[split + 4..].to_vec();
        if headers
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
        {
            body = dechunk(&body);
        }
        Reply {
            status,
            headers,
            body,
        }
    }

    async fn get(&self, path: &str, extra: &[(&str, &str)]) -> Reply {
        self.request("GET", path, extra, b"").await
    }

    async fn put(&self, path: &str, body: &[u8]) -> Reply {
        self.request("PUT", path, &[], body).await
    }
}

fn dechunk(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let line_end = data.windows(2).position(|w| w == b"\r\n").unwrap();
        let size =
            usize::from_str_radix(std::str::from_utf8(&data[..line_end]).unwrap().trim(), 16)
                .unwrap();
        data = &data[line_end + 2..];
        if size == 0 {
            return out;
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
}

/// A fresh directory for one test, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lambox-init-fs-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// A tar member written header by header, so a test can say things the tar crate refuses to
// write (`..`, absolute names).
fn member(name: &str, kind: u8, link: &str, data: &[u8]) -> Vec<u8> {
    member_mode(
        name,
        kind,
        link,
        data,
        if kind == b'5' { 0o755 } else { 0o644 },
    )
}

fn member_mode(name: &str, kind: u8, link: &str, data: &[u8], mode: u32) -> Vec<u8> {
    let mut header = tar::Header::new_old();
    {
        let bytes = header.as_mut_bytes();
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        bytes[157..157 + link.len()].copy_from_slice(link.as_bytes());
    }
    header.set_size(data.len() as u64);
    header.set_mode(mode);
    header.set_mtime(1_700_000_000);
    header.set_entry_type(tar::EntryType::new(kind));
    header.set_cksum();
    let mut out = header.as_bytes().to_vec();
    out.extend_from_slice(data);
    out.resize(out.len().div_ceil(512) * 512, 0);
    out
}

fn archive(members: &[Vec<u8>]) -> Vec<u8> {
    let mut out: Vec<u8> = members.concat();
    out.extend_from_slice(&[0u8; 1024]);
    out
}

#[tokio::test]
async fn upload_then_stat_and_download_with_ranges() {
    let (d, s) = (daemon().await, Scratch::new());
    let target = s.path("deep/er/file.txt");
    let r = d
        .put(
            &format!("/v1/fs/file?path={}&mode=0640&mkdirs=1", q(&target)),
            b"0123456789",
        )
        .await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.json()["size"], 10);
    assert_eq!(std::fs::read(&target).unwrap(), b"0123456789");
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o640
    );

    let st = d
        .get(&format!("/v1/fs/stat?path={}", q(&target)), &[])
        .await
        .json();
    assert_eq!(
        (
            st["exists"].as_bool(),
            st["type"].as_str(),
            st["size"].as_u64(),
            st["mode"].as_str()
        ),
        (Some(true), Some("file"), Some(10), Some("0640"))
    );
    let missing = d
        .get(&format!("/v1/fs/stat?path={}", q(&s.path("nope"))), &[])
        .await
        .json();
    assert_eq!(missing, json!({"exists": false}));

    let url = format!("/v1/fs/file?path={}", q(&target));
    assert_eq!(d.get(&url, &[]).await.body, b"0123456789");
    let r = d.get(&url, &[("Range", "bytes=2-4")]).await;
    assert_eq!((r.status, r.body.as_slice()), (206, &b"234"[..]));
    assert!(
        r.headers
            .to_ascii_lowercase()
            .contains("content-range: bytes 2-4/10"),
        "{}",
        r.headers
    );
    assert_eq!(d.get(&url, &[("Range", "bytes=-3")]).await.body, b"789");
    assert_eq!(d.get(&url, &[("Range", "bytes=20-")]).await.status, 416);
}

#[tokio::test]
async fn an_upload_replaces_the_target_atomically_and_a_broken_one_leaves_nothing() {
    let (d, s) = (daemon().await, Scratch::new());
    let target = s.path("f");
    std::fs::write(&target, b"old").unwrap();
    assert_eq!(
        d.put(&format!("/v1/fs/file?path={}", q(&target)), b"new contents")
            .await
            .status,
        201
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"new contents");

    // Promise 100 bytes, send 5, then hang up.
    let mut stream = TcpStream::connect(("127.0.0.1", d.port)).await.unwrap();
    let head = format!(
        "PUT /v1/fs/file?path={} HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\nhello",
        q(&target)
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
    drop(stream);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        std::fs::read(&target).unwrap(),
        b"new contents",
        "the old target survives"
    );
    let names: Vec<String> = std::fs::read_dir(&s.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["f"], "no temporary file is left behind");
}

#[tokio::test]
async fn bad_file_requests_are_refused() {
    let (d, s) = (daemon().await, Scratch::new());
    let r = d.put("/v1/fs/file?path=relative/x", b"x").await;
    assert_eq!((r.status, r.code().as_str()), (400, "E_FS_INVALID"));
    let r = d.put(&format!("/v1/fs/file?path={}", q(&s.0)), b"x").await;
    assert_eq!((r.status, r.code().as_str()), (400, "E_FS_INVALID"));
    let r = d
        .put(
            &format!("/v1/fs/file?path={}", q(&s.path("no/such/dir/x"))),
            b"x",
        )
        .await;
    assert_eq!((r.status, r.code().as_str()), (404, "E_FS_NOT_FOUND"));
    let r = d
        .put(
            &format!("/v1/fs/file?path={}&mode=rwx", q(&s.path("x"))),
            b"x",
        )
        .await;
    assert_eq!((r.status, r.code().as_str()), (400, "E_FS_INVALID"));
    let r = d.get(&format!("/v1/fs/file?path={}", q(&s.0)), &[]).await;
    assert_eq!((r.status, r.code().as_str()), (400, "E_FS_INVALID"));
    let r = d
        .get(&format!("/v1/fs/file?path={}", q(&s.path("missing"))), &[])
        .await;
    assert_eq!((r.status, r.code().as_str()), (404, "E_FS_NOT_FOUND"));
}

#[tokio::test]
async fn a_tar_round_trips_files_dirs_and_links() {
    let (d, s) = (daemon().await, Scratch::new());
    let dest = s.path("dest");
    let tar = archive(&[
        member("dir/", b'5', "", b""),
        member("dir/a.txt", b'0', "", b"alpha"),
        member("dir/sub/b.txt", b'0', "", b"beta"),
        member("dir/link", b'2', "sub/b.txt", b""),
        member("dir/hard", b'1', "dir/a.txt", b""),
        member("./top.txt", b'0', "", b"top"),
    ]);
    let r = d
        .put(&format!("/v1/fs/tar?path={}&mkdirs=1", q(&dest)), &tar)
        .await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.json(), json!({"members": 6, "bytes": 12}));
    assert_eq!(std::fs::read(dest.join("dir/sub/b.txt")).unwrap(), b"beta");
    assert_eq!(
        std::fs::read_link(dest.join("dir/link")).unwrap(),
        Path::new("sub/b.txt")
    );
    assert_eq!(std::fs::read(dest.join("dir/hard")).unwrap(), b"alpha");
    assert_eq!(std::fs::read(dest.join("top.txt")).unwrap(), b"top");

    let r = d.get(&format!("/v1/fs/tar?path={}", q(&dest)), &[]).await;
    assert_eq!(r.status, 200);
    let mut names = Vec::new();
    let mut ar = tar::Archive::new(r.body.as_slice());
    for entry in ar.entries().unwrap() {
        let entry = entry.unwrap();
        names.push(entry.path().unwrap().to_string_lossy().into_owned());
    }
    assert_eq!(
        names,
        [
            "dir",
            "dir/a.txt",
            "dir/hard",
            "dir/link",
            "dir/sub",
            "dir/sub/b.txt",
            "top.txt"
        ]
    );

    // A single file is archived under its base name.
    let r = d
        .get(
            &format!("/v1/fs/tar?path={}", q(&dest.join("top.txt"))),
            &[],
        )
        .await;
    let mut ar = tar::Archive::new(r.body.as_slice());
    let first = ar.entries().unwrap().next().unwrap().unwrap();
    assert_eq!(first.path().unwrap(), Path::new("top.txt"));
}

#[tokio::test]
async fn a_read_only_directory_member_still_gets_its_children_and_modes_and_mtimes_apply() {
    let (d, s) = (daemon().await, Scratch::new());
    let tar = archive(&[
        member_mode("ro/", b'5', "", b"", 0o555),
        member_mode("ro/x.sh", b'0', "", b"#!/bin/sh\n", 0o4755),
    ]);
    let r = d.put(&format!("/v1/fs/tar?path={}", q(&s.0)), &tar).await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let dir_mode = std::fs::metadata(s.path("ro"))
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    let file = std::fs::metadata(s.path("ro/x.sh")).unwrap();
    // Let the scratch directory be removed.
    std::fs::set_permissions(s.path("ro"), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(dir_mode, 0o555);
    assert_eq!(
        file.permissions().mode() & 0o7777,
        0o755,
        "the setuid bit is dropped"
    );
    assert_eq!(std::os::unix::fs::MetadataExt::mtime(&file), 1_700_000_000);
}

#[tokio::test]
async fn hostile_archives_are_refused_and_write_nothing_outside() {
    let (d, s) = (daemon().await, Scratch::new());
    let dest = s.path("dest");
    std::fs::create_dir(&dest).unwrap();
    let outside = s.path("outside");
    std::fs::create_dir(&outside).unwrap();
    // Planted before the upload: a symlink in the target pointing out.
    std::os::unix::fs::symlink(&outside, dest.join("planted")).unwrap();

    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("dot-dot", archive(&[member("../escaped", b'0', "", b"x")])),
        (
            "absolute",
            archive(&[member(
                &format!("{}/abs", outside.display()),
                b'0',
                "",
                b"x",
            )]),
        ),
        (
            "symlink out",
            archive(&[member("l", b'2', "../outside", b"")]),
        ),
        (
            "absolute symlink",
            archive(&[member("l", b'2', "/etc", b"")]),
        ),
        (
            "through a planted symlink",
            archive(&[member("planted/x", b'0', "", b"x")]),
        ),
        (
            "through its own symlink",
            archive(&[
                member("sub/", b'5', "", b""),
                member("in", b'2', "sub", b""),
                member("in/x", b'0', "", b"x"),
            ]),
        ),
        (
            "hard link out",
            archive(&[member("h", b'1', "../outside/secret", b"")]),
        ),
        ("fifo", archive(&[member("p", b'6', "", b"")])),
        ("device", archive(&[member("c", b'3', "", b"")])),
    ];
    for (what, tar) in cases {
        let r = d.put(&format!("/v1/fs/tar?path={}", q(&dest)), &tar).await;
        assert_eq!(
            (r.status, r.code().as_str()),
            (400, "E_FS_INVALID"),
            "{what}: {}",
            String::from_utf8_lossy(&r.body)
        );
    }
    assert_eq!(
        std::fs::read_dir(&outside).unwrap().count(),
        0,
        "nothing landed outside"
    );
    assert!(!s.path("escaped").exists());

    // A regular member with the planted symlink's name replaces the symlink, not its target.
    let r = d
        .put(
            &format!("/v1/fs/tar?path={}", q(&dest)),
            &archive(&[member("planted", b'0', "", b"file now")]),
        )
        .await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert!(
        std::fs::symlink_metadata(dest.join("planted"))
            .unwrap()
            .is_file()
    );
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

#[tokio::test]
async fn tar_limits_stop_the_upload() {
    let config = Config {
        fs_max_members: 2,
        ..Config::default()
    };
    let (d, s) = (daemon_with(config).await, Scratch::new());
    let tar = archive(&[
        member("a", b'0', "", b"1"),
        member("b", b'0', "", b"2"),
        member("c", b'0', "", b"3"),
    ]);
    let r = d.put(&format!("/v1/fs/tar?path={}", q(&s.0)), &tar).await;
    assert_eq!((r.status, r.code().as_str()), (413, "E_FS_LIMIT"));
    assert!(
        r.json()["message"]
            .as_str()
            .unwrap()
            .contains("after 2 members")
    );

    let config = Config {
        fs_max_bytes: 4,
        ..Config::default()
    };
    let (d, s) = (daemon_with(config).await, Scratch::new());
    let r = d
        .put(&format!("/v1/fs/file?path={}", q(&s.path("big"))), b"12345")
        .await;
    assert_eq!((r.status, r.code().as_str()), (413, "E_FS_LIMIT"));
    assert!(!s.path("big").exists());
}

#[tokio::test]
async fn health_advertises_fs() {
    let d = daemon().await;
    let r = d.request("GET", "/v1/health", &[], b"").await;
    assert!(
        String::from_utf8_lossy(&r.body)
            .contains(r#""features":["exec","fs","tcp","exec-start-stream","fs-manifest","home"]"#)
    );
}

#[tokio::test]
async fn the_manifest_route_lists_a_tree_with_optional_hashes() {
    let (d, s) = (daemon().await, Scratch::new());
    std::fs::create_dir_all(s.path("t/sub")).unwrap();
    std::fs::write(s.path("t/sub/a"), b"abc").unwrap();
    let url = |extra: &str| format!("/v1/fs/manifest?path={}{extra}", q(&s.path("t")));
    let r = d.get(&url(""), &[]).await;
    assert_eq!(r.status, 200);
    let doc = r.json();
    assert_eq!(doc["exists"], true);
    assert_eq!(doc["entries"][1]["path"], "sub/a");
    assert_eq!(doc["entries"][1]["size"], 3);
    assert!(doc["entries"][1].get("sha256").is_none());
    let doc = d.get(&url("&hash=1"), &[]).await.json();
    assert_eq!(
        doc["entries"][1]["sha256"],
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    let r = d
        .get(&format!("/v1/fs/manifest?path={}", q(&s.path("none"))), &[])
        .await;
    assert_eq!(r.json(), json!({"exists": false, "entries": []}));
    let r = d.get("/v1/fs/manifest?path=relative", &[]).await;
    assert_eq!((r.status, r.code().as_str()), (400, "E_FS_INVALID"));
    let r = d
        .get(
            &format!("/v1/fs/manifest?path={}", q(&s.path("t/sub/a"))),
            &[],
        )
        .await;
    assert_eq!((r.status, r.code().as_str()), (400, "E_FS_INVALID"));

    let config = Config {
        fs_max_members: 1,
        ..Config::default()
    };
    let d = daemon_with(config).await;
    let r = d.get(&url(""), &[]).await;
    assert_eq!((r.status, r.code().as_str()), (413, "E_FS_LIMIT"));
}

#[tokio::test]
async fn the_remove_route_deletes_beneath_the_directory_only() {
    let (d, s) = (daemon().await, Scratch::new());
    std::fs::create_dir_all(s.path("t/d")).unwrap();
    std::fs::write(s.path("t/d/f"), b"1").unwrap();
    std::fs::write(s.path("t/g"), b"2").unwrap();
    std::fs::write(s.path("outside"), b"3").unwrap();
    let remove = |names: Value| {
        let body = json!({"path": s.path("t").to_str().unwrap(), "names": names}).to_string();
        let d = &d;
        async move {
            d.request(
                "POST",
                "/v1/fs/remove",
                &[("Content-Type", "application/json")],
                body.as_bytes(),
            )
            .await
        }
    };
    let r = remove(json!(["d", "g", "missing"])).await;
    assert_eq!((r.status, r.json()), (200, json!({"removed": 2})));
    assert!(!s.path("t/d").exists() && !s.path("t/g").exists());
    let r = remove(json!(["../outside"])).await;
    assert_eq!((r.status, r.code().as_str()), (400, "E_FS_INVALID"));
    assert!(s.path("outside").exists());

    let body = json!({"path": "relative", "names": []}).to_string();
    let r = d
        .request(
            "POST",
            "/v1/fs/remove",
            &[("Content-Type", "application/json")],
            body.as_bytes(),
        )
        .await;
    assert_eq!((r.status, r.code().as_str()), (400, "E_FS_INVALID"));

    let config = Config {
        fs_max_members: 1,
        ..Config::default()
    };
    let d = daemon_with(config).await;
    let body = json!({"path": s.path("t").to_str().unwrap(), "names": ["a", "b"]}).to_string();
    let r = d
        .request(
            "POST",
            "/v1/fs/remove",
            &[("Content-Type", "application/json")],
            body.as_bytes(),
        )
        .await;
    assert_eq!((r.status, r.code().as_str()), (413, "E_FS_LIMIT"));
}
