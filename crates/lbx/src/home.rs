//! `lbx home`: a persistent home in an S3 Files file system (`docs/guides/persistent-home.md`).

use clap::{Subcommand, ValueEnum};
use lambox::proto::{HomeFlush, HomeInfo, HomeMode, HomeSpec};
use lambox::{Daemon, Error, Result};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ModeArg {
    Auto,
    Overlay,
    Tar,
}

impl From<ModeArg> for HomeMode {
    fn from(m: ModeArg) -> Self {
        match m {
            ModeArg::Auto => HomeMode::Auto,
            ModeArg::Overlay => HomeMode::Overlay,
            ModeArg::Tar => HomeMode::Tar,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum HomeCommand {
    /// Mount an S3 Files file system and make a directory in the VM persistent.
    ///
    /// The newest verified generation of the home is restored before anything else. A home is
    /// either a plain local directory flushed as one archive (`tar`) or an overlay whose base
    /// lives on the mount and whose changes are flushed (`overlay`). `auto` picks an overlay
    /// from --auto-threshold bytes. A home that already has generations keeps its layout.
    /// The image needs amazon-efs-utils 4.0.0 or later and `additionalOsCapabilities: ["ALL"]`.
    Up {
        id: String,
        /// The S3 Files file system id, `fs-...`.
        #[arg(long)]
        fs: String,
        /// The access point id, `fsap-...`. Its POSIX user owns the files on the mount.
        #[arg(long)]
        ap: Option<String>,
        /// Names the home on the mount: `homes/NAME/`.
        #[arg(long, value_name = "NAME")]
        home_id: String,
        /// The absolute directory in the VM to make persistent.
        #[arg(long)]
        path: String,
        #[arg(long, value_enum, default_value = "auto")]
        mode: ModeArg,
        /// With --mode auto, the size in bytes from which a new home is an overlay.
        #[arg(long, value_name = "BYTES")]
        auto_threshold: Option<u64>,
        /// Where the file system is mounted in the VM.
        #[arg(long, default_value = "/mnt/lambox-home")]
        mount_path: String,
        /// Local directory for the overlay's upper and work directories and archive staging.
        #[arg(long, default_value = "/var/lib/lambox-home")]
        state_dir: String,
        /// A `tar --exclude` pattern for a tar home's flush. Repeatable.
        #[arg(long, value_name = "PATTERN")]
        exclude: Vec<String>,
        /// Seconds between automatic flushes, skipped when nothing changed. 0 turns them off.
        #[arg(long, default_value_t = 300)]
        flush_interval: u64,
        /// Generations kept on the mount after a flush.
        #[arg(long, default_value_t = 3)]
        keep: u32,
    },
    /// Show the home the VM has set up.
    Status { id: String },
    /// Write a new generation of the home now.
    Flush { id: String },
}

fn print<T: serde::Serialize>(json: bool, value: &T, text: impl FnOnce() -> String) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string(value).map_err(|e| Error::Invalid(e.to_string()))?
        );
    } else {
        println!("{}", text());
    }
    Ok(())
}

fn info_text(i: &HomeInfo) -> String {
    let mode = match i.mode {
        HomeMode::Overlay => "overlay",
        _ => "tar",
    };
    let restored = i.restored_generation.as_deref().unwrap_or("none");
    format!(
        "{} {} at {}: {mode}, restored generation {restored}, {} bytes, ready in {} ms{}",
        i.home_id,
        i.fs,
        i.path,
        i.home_bytes,
        i.setup_millis,
        i.note
            .as_deref()
            .map(|n| format!(" ({n})"))
            .unwrap_or_default()
    )
}

fn flush_text(f: &HomeFlush) -> String {
    if f.written {
        format!(
            "generation {}: {} bytes, {} entries, {} ms",
            f.generation, f.archive_bytes, f.files, f.millis
        )
    } else {
        format!("nothing changed since generation {}", f.generation)
    }
}

pub async fn dispatch(daemon: Daemon, cmd: HomeCommand, json: bool) -> Result<i32> {
    match cmd {
        HomeCommand::Up {
            fs,
            ap,
            home_id,
            path,
            mode,
            auto_threshold,
            mount_path,
            state_dir,
            exclude,
            flush_interval,
            keep,
            ..
        } => {
            let spec = HomeSpec {
                fs,
                ap,
                home_id,
                path,
                mode: mode.into(),
                auto_threshold_bytes: auto_threshold,
                mount_path: Some(mount_path),
                state_dir: Some(state_dir),
                exclude,
                flush_interval_seconds: Some(flush_interval),
                keep_generations: Some(keep),
            };
            let info = daemon.home_put(&spec).await?;
            print(json, &info, || info_text(&info))?;
        }
        HomeCommand::Status { .. } => {
            let info = daemon.home_get().await?;
            print(json, &info, || info_text(&info))?;
        }
        HomeCommand::Flush { .. } => {
            let flush = daemon.home_flush().await?;
            print(json, &flush, || flush_text(&flush))?;
        }
    }
    Ok(0)
}

impl HomeCommand {
    pub fn id(&self) -> &str {
        match self {
            HomeCommand::Up { id, .. } | HomeCommand::Status { id } | HomeCommand::Flush { id } => {
                id
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_says_what_was_restored_and_what_was_written() {
        let info = HomeInfo {
            home_id: "crew".into(),
            path: "/home/crew".into(),
            fs: "fs-1".into(),
            ap: None,
            mount_path: "/mnt".into(),
            mode: HomeMode::Overlay,
            cap_dropped: true,
            restored_generation: Some("1797500000000".into()),
            skipped_generations: 0,
            home_bytes: 5,
            setup_millis: 7,
            note: Some("n".into()),
            last_flush: None,
        };
        assert_eq!(
            info_text(&info),
            "crew fs-1 at /home/crew: overlay, restored generation 1797500000000, 5 bytes, ready in 7 ms (n)"
        );
        let fresh = HomeInfo {
            mode: HomeMode::Tar,
            restored_generation: None,
            note: None,
            ..info
        };
        assert!(info_text(&fresh).contains("tar, restored generation none"));
        let mut flush = HomeFlush {
            generation: "1".into(),
            written: true,
            archive_bytes: 2,
            sha256: String::new(),
            files: 3,
            millis: 4,
        };
        assert_eq!(flush_text(&flush), "generation 1: 2 bytes, 3 entries, 4 ms");
        flush.written = false;
        assert_eq!(flush_text(&flush), "nothing changed since generation 1");
    }

    #[test]
    fn modes_map_to_the_protocol() {
        assert_eq!(HomeMode::from(ModeArg::Auto), HomeMode::Auto);
        assert_eq!(HomeMode::from(ModeArg::Overlay), HomeMode::Overlay);
        assert_eq!(HomeMode::from(ModeArg::Tar), HomeMode::Tar);
    }
}
