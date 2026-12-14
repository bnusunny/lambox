//! `lbx cp`: copy files and directories between this machine and a VM. A remote path is
//! written `<microvm-id>:/absolute/path`. Directories travel as tar streams (the daemon
//! confines extraction to the target); files go through the atomic single-file routes.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use bytes::Bytes;
use futures_util::StreamExt;
use lambox::proto::FsType;
use lambox::{Daemon, Error, Result, UploadOptions};
use tokio::sync::mpsc;

use crate::progress::Progress;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    Local(PathBuf),
    Remote { id: String, path: String },
}

/// `id:/path` is remote when `id` has no `/` and the path is absolute; anything else is local.
pub fn parse(arg: &str) -> Location {
    if let Some((id, path)) = arg.split_once(':')
        && !id.is_empty()
        && !id.contains('/')
        && path.starts_with('/')
    {
        return Location::Remote {
            id: id.to_string(),
            path: path.to_string(),
        };
    }
    Location::Local(PathBuf::from(arg))
}

fn base_name(path: &str) -> Result<String> {
    Path::new(path.trim_end_matches('/'))
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| Error::Invalid(format!("{path:?} has no file name")))
}

fn join_remote(dir: &str, name: &str) -> String {
    format!("{}/{name}", dir.trim_end_matches('/'))
}

// ------------------------------------------------------------------- sync/async bridges

/// A `Write` that hands its bytes to an async consumer in chunks.
pub(crate) struct ChannelWriter {
    tx: mpsc::Sender<io::Result<Bytes>>,
    buf: Vec<u8>,
}

const CHUNK: usize = 256 * 1024;

impl ChannelWriter {
    pub(crate) fn new(tx: mpsc::Sender<io::Result<Bytes>>) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(CHUNK),
        }
    }

    fn send(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = Bytes::from(std::mem::replace(&mut self.buf, Vec::with_capacity(CHUNK)));
        self.tx
            .blocking_send(Ok(chunk))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the upload stopped"))
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= CHUNK {
            self.send()?;
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.send()
    }
}

/// A `Read` over chunks an async producer sends.
struct ChannelReader {
    rx: mpsc::Receiver<io::Result<Bytes>>,
    current: Bytes,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.current.is_empty() {
            match self.rx.blocking_recv() {
                Some(Ok(chunk)) => self.current = chunk,
                Some(Err(e)) => return Err(e),
                None => return Ok(0),
            }
        }
        let n = out.len().min(self.current.len());
        out[..n].copy_from_slice(&self.current[..n]);
        self.current = self.current.slice(n..);
        Ok(n)
    }
}

/// A request body fed from a channel, counted into `progress`.
fn counted_body(rx: mpsc::Receiver<io::Result<Bytes>>, progress: Progress) -> reqwest::Body {
    let stream = futures_util::stream::unfold((rx, progress), |(mut rx, progress)| async move {
        let item = rx.recv().await?;
        if let Ok(chunk) = &item {
            progress.add(chunk.len() as u64);
        }
        Some((item, (rx, progress)))
    });
    reqwest::Body::wrap_stream(stream)
}

// ------------------------------------------------------------------------- upload

/// What a finished copy moved, for `--json`.
#[derive(Debug, PartialEq)]
pub struct Copied {
    pub direction: &'static str,
    pub source: String,
    /// The path the data landed at, on the receiving side.
    pub target: String,
    pub bytes: u64,
    pub seconds: f64,
    /// Archive members written, for a directory upload.
    pub members: Option<u64>,
}

impl Copied {
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "event": "copied",
            "direction": self.direction,
            "source": self.source,
            "target": self.target,
            "bytes": self.bytes,
            "seconds": self.seconds,
            "members": self.members,
        })
    }
}

pub async fn upload(daemon: &Daemon, local: &Path, remote: &str, parents: bool) -> Result<Copied> {
    let meta = std::fs::metadata(local).map_err(|e| {
        let message = format!("{}: {e}", local.display());
        if e.kind() == io::ErrorKind::NotFound {
            Error::NotFound(message)
        } else {
            Error::Invalid(message)
        }
    })?;
    let local_name = local
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| Error::Invalid(format!("{} has no file name", local.display())))?;
    let existing = daemon.stat(remote).await?;
    let into_dir = remote.ends_with('/') || (existing.exists && existing.kind == Some(FsType::Dir));
    let target = if into_dir {
        join_remote(remote, &local_name)
    } else {
        remote.to_string()
    };

    let progress = Progress::start(format!("{} -> {target}", local.display()));
    let mut members = None;
    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(8);
    let body = counted_body(rx, progress.clone());
    if meta.is_dir() {
        let source = local.to_path_buf();
        let producer = tokio::task::spawn_blocking(move || -> io::Result<()> {
            let mut writer = ChannelWriter {
                tx: tx.clone(),
                buf: Vec::with_capacity(CHUNK),
            };
            let result = (|| {
                let mut builder = tar::Builder::new(&mut writer);
                builder.follow_symlinks(false);
                builder.append_dir_all(".", &source)?;
                builder.finish()
            })();
            if let Err(e) = &result {
                let _ = tx.blocking_send(Err(io::Error::new(e.kind(), e.to_string())));
            }
            result.and_then(|()| writer.flush())
        });
        let outcome = daemon.tar_upload(&target, body, true, None).await;
        let produced = producer.await.map_err(|e| Error::Invalid(e.to_string()))?;
        produced.map_err(|e| Error::Invalid(format!("reading {}: {e}", local.display())))?;
        let result = outcome?;
        members = Some(result.members as u64);
        eprintln!("{} members into {target}", result.members);
    } else {
        let source = local.to_path_buf();
        let producer = tokio::task::spawn_blocking(move || -> io::Result<()> {
            let mut writer = ChannelWriter {
                tx: tx.clone(),
                buf: Vec::with_capacity(CHUNK),
            };
            let result = std::fs::File::open(&source)
                .and_then(|mut file| io::copy(&mut file, &mut writer))
                .and_then(|_| writer.flush());
            // A read error must fail the request body, or the upload would look complete.
            if let Err(e) = &result {
                let _ = tx.blocking_send(Err(io::Error::new(e.kind(), e.to_string())));
            }
            result
        });
        let options = UploadOptions {
            mode: unix_mode(&meta),
            mkdirs: parents,
            user: None,
        };
        let outcome = daemon.upload(&target, body, &options).await;
        producer
            .await
            .map_err(|e| Error::Invalid(e.to_string()))?
            .map_err(|e| Error::Invalid(format!("reading {}: {e}", local.display())))?;
        outcome?;
    }
    let (bytes, seconds) = progress.finish();
    Ok(Copied {
        direction: "upload",
        source: local.display().to_string(),
        target,
        bytes,
        seconds,
        members,
    })
}

// ----------------------------------------------------------------------- download

pub async fn download(daemon: &Daemon, remote: &str, local: &Path) -> Result<Copied> {
    let stat = daemon.stat(remote).await?;
    if !stat.exists {
        return Err(Error::NotFound(format!(
            "{remote}: no such file or directory in the VM"
        )));
    }
    let name = base_name(remote)?;
    let into_dir = local.is_dir();
    let target = if into_dir {
        local.join(&name)
    } else {
        local.to_path_buf()
    };
    let progress = Progress::start(format!("{remote} -> {}", target.display()));

    if stat.kind == Some(FsType::Dir) {
        std::fs::create_dir_all(&target)?;
        let mut stream = daemon.tar_download(remote).await?;
        let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(8);
        let dest = target.clone();
        // `unpack` refuses members that would land outside `dest`.
        let consumer = tokio::task::spawn_blocking(move || {
            let mut archive = tar::Archive::new(ChannelReader {
                rx,
                current: Bytes::new(),
            });
            archive.set_preserve_permissions(true);
            archive.unpack(&dest)
        });
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) => {
                    progress.add(chunk.len() as u64);
                    if tx.send(Ok(chunk)).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(io::Error::other(e.to_string()))).await;
                    break;
                }
            }
        }
        drop(tx);
        consumer
            .await
            .map_err(|e| Error::Invalid(e.to_string()))?
            .map_err(|e| Error::Invalid(format!("unpacking into {}: {e}", target.display())))?;
    } else {
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let temp = parent.join(format!(".{name}.lambox-{}.tmp", std::process::id()));
        let result = async {
            let mut file = tokio::fs::File::create(&temp).await?;
            let (_, mut body) = daemon.download(remote).await?;
            while let Some(chunk) = body.next().await {
                let chunk = chunk?;
                progress.add(chunk.len() as u64);
                tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await?;
            }
            tokio::io::AsyncWriteExt::flush(&mut file).await?;
            file.sync_all().await?;
            if let Some(mode) = stat
                .mode
                .as_deref()
                .and_then(|m| u32::from_str_radix(m, 8).ok())
            {
                set_unix_mode(&temp, mode)?;
            }
            std::fs::rename(&temp, &target)?;
            Ok::<(), Error>(())
        }
        .await;
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result?;
    }
    let (bytes, seconds) = progress.finish();
    Ok(Copied {
        direction: "download",
        source: remote.to_string(),
        target: target.display().to_string(),
        bytes,
        seconds,
        members: None,
    })
}

/// The file's permission bits, sent so the VM copy keeps them. Windows has none to send, so
/// the daemon picks its default.
#[cfg(unix)]
fn unix_mode(meta: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(meta.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn unix_mode(_meta: &std::fs::Metadata) -> Option<u32> {
    None
}

/// Applies a VM file's permission bits to its local copy. Windows cannot express them, so
/// there the copy keeps the default permissions.
#[cfg(unix)]
fn set_unix_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o777))
}

#[cfg(not(unix))]
fn set_unix_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) mod testing {
    use std::sync::Arc;

    use lambox::Daemon;

    /// A started lambox-init in this process, and a direct client for it.
    pub async fn local_daemon() -> Daemon {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = lambox_init::config::Config {
            port,
            ..Default::default()
        };
        tokio::spawn(lambox_init::serve(
            Arc::new(lambox_init::state::Shared::new(config)),
            listener,
        ));
        let body = serde_json::json!({"microvmId": "m"});
        reqwest::Client::new()
            .post(format!(
                "http://127.0.0.1:{port}/aws/lambda-microvms/runtime/v1/run"
            ))
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        Daemon::direct(&format!("http://127.0.0.1:{port}"))
    }

    pub fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lambox-cli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::testing::{local_daemon, scratch};
    use super::*;

    #[tokio::test]
    async fn a_tree_goes_up_and_comes_back_identical() {
        let d = local_daemon().await;
        let root = scratch("tree");
        let src = root.join("project");
        std::fs::create_dir_all(src.join("src/nested")).unwrap();
        std::fs::write(src.join("README"), b"readme").unwrap();
        let big: Vec<u8> = (0..700_000u32).map(|i| (i % 249) as u8).collect();
        std::fs::write(src.join("src/nested/data.bin"), &big).unwrap();
        std::fs::set_permissions(src.join("README"), std::fs::Permissions::from_mode(0o640))
            .unwrap();
        std::os::unix::fs::symlink("src/nested/data.bin", src.join("link")).unwrap();

        // Into an existing directory: lands under its own name, like cp -r.
        let vm_side = root.join("vm");
        std::fs::create_dir(&vm_side).unwrap();
        upload(&d, &src, vm_side.to_str().unwrap(), false)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(vm_side.join("project/src/nested/data.bin")).unwrap(),
            big
        );
        assert_eq!(
            std::fs::read_link(vm_side.join("project/link")).unwrap(),
            Path::new("src/nested/data.bin")
        );

        // And back down into a new directory.
        let back = root.join("back");
        download(&d, vm_side.join("project").to_str().unwrap(), &back)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(back.join("src/nested/data.bin")).unwrap(),
            big
        );
        assert_eq!(std::fs::read(back.join("README")).unwrap(), b"readme");
        assert_eq!(
            std::fs::metadata(back.join("README"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        assert_eq!(
            std::fs::read_link(back.join("link")).unwrap(),
            Path::new("src/nested/data.bin")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn single_files_keep_their_mode_and_land_in_directories_by_name() {
        let d = local_daemon().await;
        let root = scratch("file");
        let script = root.join("run.sh");
        std::fs::write(&script, b"#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let vm_dir = root.join("vm");
        std::fs::create_dir(&vm_dir).unwrap();
        upload(&d, &script, &format!("{}/", vm_dir.display()), false)
            .await
            .unwrap();
        let landed = vm_dir.join("run.sh");
        assert_eq!(
            std::fs::metadata(&landed).unwrap().permissions().mode() & 0o777,
            0o755
        );

        // Missing parents need --parents.
        let deep = root.join("vm/a/b/run.sh");
        assert!(
            upload(&d, &script, deep.to_str().unwrap(), false)
                .await
                .is_err()
        );
        upload(&d, &script, deep.to_str().unwrap(), true)
            .await
            .unwrap();
        assert!(deep.exists());

        let local_dir = root.join("local");
        std::fs::create_dir(&local_dir).unwrap();
        download(&d, landed.to_str().unwrap(), &local_dir)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(local_dir.join("run.sh")).unwrap(),
            b"#!/bin/sh\necho hi\n"
        );
        assert!(
            download(&d, root.join("nope").to_str().unwrap(), &local_dir)
                .await
                .is_err()
        );
        let names: Vec<_> = std::fs::read_dir(&local_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "no temporary files are left: {names:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn remote_paths_need_an_id_and_an_absolute_path() {
        assert_eq!(
            parse("microvm-1:/tmp/x"),
            Location::Remote {
                id: "microvm-1".into(),
                path: "/tmp/x".into()
            }
        );
        assert_eq!(parse("./a:/b"), Location::Local("./a:/b".into()));
        assert_eq!(parse("file.txt"), Location::Local("file.txt".into()));
        assert_eq!(parse("c:relative"), Location::Local("c:relative".into()));
        assert_eq!(parse(":/x"), Location::Local(":/x".into()));
    }
}
