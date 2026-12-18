//! The persistent home options of `lbx run`, `get`, `suspend` and `terminate`
//! (`docs/guides/persistent-home.md`).

use clap::{Args, ValueEnum};
use lambox::proto::{ErrorCode, HomeFlush, HomeInfo, HomeMode, HomeSpec};
use lambox::{Daemon, Result};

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

/// The image `lbx run --home` starts when none is named: built from `image/home/Dockerfile`
/// (`docs/book/src/guides/persistent-home.md`).
pub const DEFAULT_IMAGE: &str = "lambox-home";

/// `lbx run --home NAME`: mount an S3 Files file system and make a directory persistent.
///
/// The newest verified generation of the home is restored before anything else. A home is
/// either a plain local directory flushed as one archive (`tar`) or an overlay whose base
/// lives on the mount and whose changes are flushed (`overlay`). `auto` picks an overlay
/// from --home-auto-threshold bytes. A home that already has generations keeps its layout.
/// The image needs amazon-efs-utils 4.0.0 or later and `additionalOsCapabilities: ["ALL"]`.
/// Each of the other options is unset unless typed, so the daemon's defaults apply.
#[derive(Debug, Clone, Args)]
pub struct HomeArgs {
    /// Make a directory persistent in S3 Files after the VM is ready. NAME is the home's
    /// name on the mount: `homes/NAME/`. Needs --home-fs and --home-path; not with --no-wait.
    #[arg(
        long = "home",
        value_name = "NAME",
        requires_all = ["home_fs", "home_path"],
        conflicts_with = "no_wait"
    )]
    home: Option<String>,
    /// The S3 Files file system id, `fs-...`.
    #[arg(long, value_name = "FS", requires = "home")]
    home_fs: Option<String>,
    /// The access point id, `fsap-...`. Its POSIX user owns the files on the mount.
    #[arg(long, value_name = "AP", requires = "home")]
    home_ap: Option<String>,
    /// The absolute directory in the VM to make persistent.
    #[arg(long, value_name = "PATH", requires = "home")]
    home_path: Option<String>,
    /// The home's layout. Default: auto.
    #[arg(long, value_enum, requires = "home")]
    home_mode: Option<ModeArg>,
    /// With --home-mode auto, the size in bytes from which a new home is an overlay.
    #[arg(long, value_name = "BYTES", requires = "home")]
    home_auto_threshold: Option<u64>,
    /// Where the file system is mounted in the VM. Default: /mnt/lambox-home.
    #[arg(long, value_name = "PATH", requires = "home")]
    home_mount_path: Option<String>,
    /// Local directory for the overlay's upper and work directories and archive staging.
    /// Default: /var/lib/lambox-home.
    #[arg(long, value_name = "PATH", requires = "home")]
    home_state_dir: Option<String>,
    /// A `tar --exclude` pattern for a tar home's flush. Repeatable.
    #[arg(long, value_name = "PATTERN", requires = "home")]
    home_exclude: Vec<String>,
    /// Seconds between automatic flushes, skipped when nothing changed. 0 turns them off.
    /// Default: 300.
    #[arg(long, value_name = "SECONDS", requires = "home")]
    home_flush_interval: Option<u64>,
    /// Generations kept on the mount after a flush. Default: 3.
    #[arg(long, value_name = "N", requires = "home")]
    home_keep: Option<u32>,
}

impl HomeArgs {
    pub fn wanted(&self) -> bool {
        self.home.is_some()
    }

    /// The `PUT /v1/home` body, or `None` without `--home`. A setting that was not typed is
    /// left out, so the same home put by `lbx` and by an SDK compares equal.
    pub fn spec(&self) -> Option<HomeSpec> {
        let home_id = self.home.clone()?;
        Some(HomeSpec {
            fs: self.home_fs.clone()?,
            ap: self.home_ap.clone(),
            home_id,
            path: self.home_path.clone()?,
            mode: self.home_mode.map(HomeMode::from).unwrap_or_default(),
            auto_threshold_bytes: self.home_auto_threshold,
            mount_path: self.home_mount_path.clone(),
            state_dir: self.home_state_dir.clone(),
            exclude: self.home_exclude.clone(),
            flush_interval_seconds: self.home_flush_interval,
            keep_generations: self.home_keep,
        })
    }
}

/// The home of a running VM, or `None` when it has none (the daemon answers
/// `E_FS_NOT_FOUND`).
pub async fn status(daemon: &Daemon) -> Result<Option<HomeInfo>> {
    match daemon.home_get().await {
        Ok(info) => Ok(Some(info)),
        Err(e) if e.code() == Some(ErrorCode::FsNotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn info_text(i: &HomeInfo) -> String {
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

pub fn flush_text(f: &HomeFlush) -> String {
    if f.written {
        format!(
            "generation {}: {} bytes, {} entries, {} ms",
            f.generation, f.archive_bytes, f.files, f.millis
        )
    } else {
        format!("nothing changed since generation {}", f.generation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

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

    fn args(extra: &[&str]) -> HomeArgs {
        #[derive(clap::Parser)]
        struct T {
            #[arg(long)]
            no_wait: bool,
            #[command(flatten)]
            home: HomeArgs,
        }
        let base = [
            "t",
            "--home",
            "crew",
            "--home-fs",
            "fs-1",
            "--home-path",
            "/h",
        ];
        T::try_parse_from(base.iter().chain(extra)).unwrap().home
    }

    #[test]
    fn only_typed_settings_are_sent_so_an_sdk_put_of_the_same_home_matches() {
        let sdk = HomeSpec {
            fs: "fs-1".into(),
            ap: None,
            home_id: "crew".into(),
            path: "/h".into(),
            mode: HomeMode::default(),
            auto_threshold_bytes: None,
            mount_path: None,
            state_dir: None,
            exclude: vec![],
            flush_interval_seconds: None,
            keep_generations: None,
        };
        assert_eq!(args(&[]).spec(), Some(sdk));
        let typed = args(&[
            "--home-ap",
            "fsap-2",
            "--home-mode",
            "tar",
            "--home-keep",
            "5",
            "--home-flush-interval",
            "0",
            "--home-exclude",
            "*.tmp",
            "--home-exclude",
            "x",
        ])
        .spec()
        .unwrap();
        assert_eq!(typed.ap.as_deref(), Some("fsap-2"));
        assert_eq!(typed.mode, HomeMode::Tar);
        assert_eq!(typed.keep_generations, Some(5));
        assert_eq!(typed.flush_interval_seconds, Some(0));
        assert_eq!(typed.exclude, ["*.tmp", "x"]);
    }

    #[test]
    fn home_options_need_home_and_a_wait() {
        #[derive(clap::Parser)]
        struct T {
            #[arg(long)]
            no_wait: bool,
            #[command(flatten)]
            home: HomeArgs,
        }
        for bad in [
            &["t", "--home-fs", "fs-1"][..],
            &["t", "--home", "crew"],
            &["t", "--home", "crew", "--home-fs", "fs-1"],
            &[
                "t",
                "--home",
                "c",
                "--home-fs",
                "f",
                "--home-path",
                "/h",
                "--no-wait",
            ],
        ] {
            assert!(T::try_parse_from(bad).is_err(), "{bad:?}");
        }
        assert!(T::try_parse_from(["t"]).unwrap().home.spec().is_none());
    }
}
