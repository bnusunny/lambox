//! `lbx image`: build and manage MicroVM images (`docs/design/IMAGES.md`).

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use clap::{Args, Subcommand, ValueEnum};
use lambox::image::{self, BuildInfo, ImageInfo, ImageSpec};
use lambox::package;
use lambox::{Error, Microvms, Result};

#[derive(Debug, Subcommand)]
pub enum ImageCommand {
    /// Write a starter Dockerfile for an lbx image into DIR.
    Init { dir: PathBuf },
    /// Build DIR (a Dockerfile and its build context) into an image, or a new version of it.
    Build(Box<BuildArgs>),
    /// Like build, but reuse an ACTIVE version of NAME built from the same inputs instead of building a new one.
    Ensure(Box<BuildArgs>),
    /// List the account's images, or with --managed the platform's base images.
    List {
        #[arg(long)]
        managed: bool,
    },
    /// Show one image and the builds of its latest version.
    Get { name: String },
    /// List an image's versions.
    Versions { name: String },
    /// Print an image's build log from CloudWatch.
    Logs {
        name: String,
        /// Minutes of log to print, back from now.
        #[arg(long, default_value_t = 60)]
        since: u64,
        /// Lines at most.
        #[arg(long, default_value_t = 200)]
        lines: usize,
        /// Keep printing new lines until interrupted.
        #[arg(long)]
        follow: bool,
    },
    /// Mark a version INACTIVE.
    Retire { name: String, version: String },
    /// Mark a version ACTIVE again.
    Restore { name: String, version: String },
    /// Delete an image, or one of its versions.
    Delete {
        name: String,
        #[arg(long)]
        version: Option<String>,
        /// Do not ask first.
        #[arg(long)]
        yes: bool,
    },
}

/// The CPU architecture of an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ArchArg {
    #[value(name = "arm64")]
    Arm64,
    #[value(name = "x86_64")]
    X86_64,
}

impl From<ArchArg> for package::Arch {
    fn from(a: ArchArg) -> Self {
        match a {
            ArchArg::Arm64 => package::Arch::Arm64,
            ArchArg::X86_64 => package::Arch::X86_64,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct BuildArgs {
    /// The directory with the Dockerfile; its contents are the build context.
    pub dir: PathBuf,
    /// The image's name. An existing image of this name gets a new version.
    #[arg(long)]
    pub name: String,
    /// The IAM role the platform builds the image with: trusted by lambda.amazonaws.com, may
    /// read the bucket and write the build log.
    #[arg(long, env = "LAMBOX_BUILD_ROLE", value_name = "ARN")]
    pub build_role: String,
    /// The S3 bucket the build context goes to.
    #[arg(long, env = "LAMBOX_IMAGE_BUCKET")]
    pub bucket: String,
    /// The key prefix in the bucket.
    #[arg(long, default_value = "lambox-images")]
    pub prefix: String,
    /// The CPU architecture to build the image for. --lambox-init must be a static build for it.
    #[arg(long, value_enum, default_value = "arm64")]
    pub arch: ArchArg,
    /// The lambox-init binary to add to the build context, as ./lambox-init: a static build for --arch.
    #[arg(long, env = "LAMBOX_INIT_BIN", value_name = "PATH")]
    pub lambox_init: Option<PathBuf>,
    /// Add no lambox-init: the Dockerfile gets it itself. Wins over --lambox-init and LAMBOX_INIT_BIN.
    #[arg(long)]
    pub no_lambox_init: bool,
    /// Minimum memory, in MiB.
    #[arg(long, default_value_t = 512)]
    pub memory: i32,
    /// additionalOsCapabilities ["ALL"]: lambox-init's root may then fence sessions (`lbx agent
    /// run` needs it).
    #[arg(long)]
    pub privileged: bool,
    /// KEY=VALUE baked into the image. Repeatable.
    #[arg(long = "env", value_name = "KEY=VALUE")]
    pub env: Vec<String>,
    /// A network connector ARN for the image's egress. Repeatable.
    #[arg(long = "egress-connector", value_name = "ARN")]
    pub egress_connector: Vec<String>,
    /// The base image. Default: the platform's Amazon Linux 2023 base.
    #[arg(long, value_name = "ARN")]
    pub base_image: Option<String>,
    #[arg(long, value_name = "VERSION")]
    pub base_image_version: Option<String>,
    #[arg(long)]
    pub description: Option<String>,
    /// KEY=VALUE tag, on a new image. Repeatable.
    #[arg(long = "tag", value_name = "KEY=VALUE")]
    pub tag: Vec<String>,
    #[arg(long, value_name = "ARN")]
    pub kms_key: Option<String>,
    /// Return once the platform has the request, without waiting for the build.
    #[arg(long)]
    pub no_wait: bool,
}

pub const STARTER: &str = r#"# A MicroVM image for lbx: `lbx image build` adds the lambox-init binary to this directory, and
# lambox-init answers the platform's hooks on port 9100 and runs `lbx exec`, `lbx cp` and sessions.
FROM public.ecr.aws/lambda/microvms:al2023-minimal

# Your tools, for example:
# RUN dnf install -y git nodejs22 && dnf clean all

COPY lambox-init /usr/local/bin/lambox-init
ENTRYPOINT ["/usr/local/bin/lambox-init", "--"]

# Your app, if the image has one; lambox-init starts it and passes on its hooks (set
# LAMBOX_INIT_APP_HOOK_PORT to the port it serves them on). Without a CMD the VM is a sandbox.
# CMD ["/app/server"]
"#;

fn pairs(items: &[String], what: &str) -> Result<BTreeMap<String, String>> {
    items
        .iter()
        .map(|p| match p.split_once('=') {
            Some((k, v)) if !k.is_empty() => Ok((k.to_string(), v.to_string())),
            _ => Err(Error::Invalid(format!("{what} {p:?} is not KEY=VALUE"))),
        })
        .collect()
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && name.as_bytes()[0].is_ascii_alphanumeric()
}

/// Emit one step: a line on stderr, or a JSON event on stdout.
fn step(json: bool, event: serde_json::Value, text: String) {
    if json {
        println!("{event}");
    } else {
        eprintln!("lbx: {text}");
    }
}

/// The S3 key a context zip goes to.
pub fn context_key(prefix: &str, name: &str, sha256: &str) -> String {
    let prefix = prefix.trim_matches('/');
    if prefix.is_empty() {
        format!("{name}/{sha256}.zip")
    } else {
        format!("{prefix}/{name}/{sha256}.zip")
    }
}

/// What a build's line says about one Graviton build.
fn build_line(b: &BuildInfo) -> String {
    match &b.reason {
        Some(r) if b.state == "FAILED" => format!(
            "version {}: build {} {}: {r}",
            b.version, b.chipset, b.state
        ),
        _ => format!("version {}: build {} {}", b.version, b.chipset, b.state),
    }
}

/// The builds whose state or reason differs from what `printed` holds, which then holds them.
/// A version's builds settle one at a time (graviton3 can fail seconds before graviton4, and
/// the image fails after both; measured), so a poll can land between them. Printing every build
/// on each change would repeat a failed build's reason; this prints each change once.
fn changed_builds<'a>(
    printed: &mut BTreeMap<(String, String), (String, Option<String>)>,
    builds: &'a [BuildInfo],
) -> Vec<&'a BuildInfo> {
    builds
        .iter()
        .filter(|b| {
            let now = (b.state.clone(), b.reason.clone());
            printed.insert((b.version.clone(), b.chipset.clone()), now.clone()) != Some(now)
        })
        .collect()
}

/// The newest ACTIVE version of `name` built with `fingerprint`, and its image. An image that
/// is still building is waited for first: its version may be the one asked for.
async fn find_reusable(
    microvms: &Microvms,
    name: &str,
    fingerprint: &str,
    json: bool,
) -> Result<Option<(ImageInfo, image::VersionInfo)>> {
    let Some(mut image) = microvms.find_image(name).await? else {
        return Ok(None);
    };
    // An image being deleted has nothing to reuse; the build then says it is being deleted.
    if image.state == "DELETING" {
        return Ok(None);
    }
    if !image::settled(&image.state) {
        step(
            json,
            serde_json::json!({"event": "waiting", "image": image.arn, "state": image.state}),
            format!("{name} is {}; waiting for it to settle", image.state),
        );
        image = microvms
            .wait_image(
                &image.arn,
                Duration::from_secs(5),
                Duration::from_secs(45 * 60),
                |_, _| {},
            )
            .await?;
    }
    let versions = microvms.list_image_versions(&image.arn).await?;
    let found = image::reusable_version(&versions, fingerprint).cloned();
    Ok(found.map(|v| (image, v)))
}

pub async fn build(microvms: &Microvms, a: BuildArgs, json: bool) -> Result<i32> {
    run_build(microvms, a, json, false).await
}

/// `build`, or with `ensure` `lbx image ensure`: the version is stamped with the build's
/// fingerprint, and an ACTIVE version with the same fingerprint is used instead of building.
pub async fn run_build(microvms: &Microvms, a: BuildArgs, json: bool, ensure: bool) -> Result<i32> {
    if ensure && a.no_wait {
        return Err(Error::Usage(
            "--no-wait does not apply to `image ensure`: it prints the version it ends with".into(),
        ));
    }
    if !valid_name(&a.name) {
        return Err(Error::Invalid(format!(
            "image name {:?}: 1 to 64 of A-Z, a-z, 0-9, '-' or '_', starting with a letter or digit",
            a.name
        )));
    }
    if !(128..=32768).contains(&a.memory) {
        return Err(Error::Invalid(format!(
            "--memory {} is not 128 to 32768 MiB",
            a.memory
        )));
    }
    let env = pairs(&a.env, "--env")?;
    let tags = pairs(&a.tag, "--tag")?;

    // 1, 2, 3: the context, lambox-init, the zip.
    let ctx = package::read_context(&a.dir)?;
    if !package::mentions_lambox_init(&ctx.dockerfile) {
        eprintln!(
            "lbx: warning: {}/Dockerfile does not mention lambox-init. The build fails at the /ready hook \
             unless something answers on port {} (see `lbx image init`)",
            a.dir.display(),
            image::HOOK_PORT
        );
    }
    let arch = package::Arch::from(a.arch);
    let lambox_init = match (&a.lambox_init, a.no_lambox_init) {
        (_, true) => None,
        // lambox-base has lambox-init already.
        (None, false) if package::from_lambox_base(&ctx.dockerfile) => None,
        (Some(path), false) => Some(
            std::fs::read(path)
                .map_err(|e| Error::Invalid(format!("cannot read {}: {e}", path.display())))?,
        ),
        (None, false) => {
            return Err(Error::Invalid(format!(
                "give --lambox-init PATH (or LAMBOX_INIT_BIN): a static {} lambox-init, for example from \
                 `cargo zigbuild --release -p lambox-init --target {}`; or --no-lambox-init \
                 when the Dockerfile gets lambox-init itself",
                arch.machine_name(),
                arch.musl_target()
            )));
        }
    };
    let pkg = package::package(ctx, lambox_init, arch)?;
    step(
        json,
        serde_json::json!({"event": "packaged", "files": pkg.files, "bytes": pkg.bytes, "zipBytes": pkg.zip.len(), "sha256": pkg.sha256}),
        format!(
            "packaged {} file{}, {:.1} MiB ({:.1} MiB zipped), sha256 {}",
            pkg.files,
            if pkg.files == 1 { "" } else { "s" },
            pkg.bytes as f64 / 1048576.0,
            pkg.zip.len() as f64 / 1048576.0,
            &pkg.sha256[..12]
        ),
    );

    let key = context_key(&a.prefix, &a.name, &pkg.sha256);
    let uri = format!("s3://{}/{key}", a.bucket);
    let mut spec = ImageSpec::lambox(&a.name, &uri, &a.build_role, microvms.region());
    if let Some(base) = &a.base_image {
        spec.base_image_arn = base.clone();
    }
    spec.base_image_version = a.base_image_version.clone();
    spec.memory_mib = a.memory;
    spec.arch = arch;
    spec.privileged = a.privileged;
    spec.environment = env;
    spec.egress_connectors = a.egress_connector.clone();
    spec.description = a.description.clone();
    spec.tags = tags;
    spec.kms_key = a.kms_key.clone();

    let fingerprint = ensure.then(|| spec.fingerprint(&pkg.sha256));
    if let Some(fp) = &fingerprint {
        spec.description = Some(spec.description_with(fp));
        if let Some((found, v)) = find_reusable(microvms, &a.name, fp, json).await? {
            step(
                json,
                serde_json::json!({"event": "reused", "image": found.arn, "state": found.state, "version": v.version, "fingerprint": fp}),
                format!(
                    "reusing {} version {}: built from the same inputs; start it with `lbx run {} --image-version {}`",
                    a.name, v.version, a.name, v.version
                ),
            );
            if !json {
                println!("{} {}", found.arn, v.version);
            }
            return Ok(0);
        }
    }

    // 3b: upload the context.
    let uploaded = microvms.upload_context(&a.bucket, &key, pkg.zip).await?;
    step(
        json,
        serde_json::json!({"event": "uploaded", "uri": uri, "new": uploaded}),
        format!("{} {uri}", if uploaded { "uploaded" } else { "already in" }),
    );

    // 4: create, or a new version.
    let started_at = SystemTime::now();
    let t0 = Instant::now();
    let started = microvms.build_image(&spec).await?;
    step(
        json,
        serde_json::json!({"event": "requested", "image": started.image.arn, "created": started.created, "state": started.image.state}),
        format!(
            "{} {} ({})",
            if started.created {
                "creating image"
            } else {
                "building a new version of"
            },
            a.name,
            started.image.state
        ),
    );
    if a.no_wait {
        return Ok(0);
    }

    // 5: wait.
    let mut printed = BTreeMap::new();
    let done = microvms
        .wait_image(&started.image.arn, Duration::from_secs(5), Duration::from_secs(45 * 60), |info, builds| {
            if json {
                let b: Vec<_> = builds
                    .iter()
                    .map(|b| serde_json::json!({"version": b.version, "chipset": b.chipset, "state": b.state, "reason": b.reason}))
                    .collect();
                println!("{}", serde_json::json!({"event": "state", "state": info.state, "builds": b}));
            } else {
                eprintln!("lbx: {} {} ({:.0} s)", info.name, info.state, t0.elapsed().as_secs_f64());
                for b in changed_builds(&mut printed, builds) {
                    eprintln!("lbx:   {}", build_line(b));
                }
            }
        })
        .await?;

    // 6: report.
    let version = done
        .latest_active_version
        .clone()
        .filter(|_| !image::failed(&done.state));
    if image::failed(&done.state) {
        // The builds' reasons were printed by the wait, with the state they ended in.
        let failed_version = done.latest_failed_version.clone().unwrap_or_default();
        let lines = microvms
            .image_logs(&a.name, started_at, 40)
            .await
            .unwrap_or_default();
        if !lines.is_empty() {
            eprintln!("lbx: the last {} lines of the build log:", lines.len());
            for l in &lines {
                eprintln!("  | {l}");
            }
        }
        step(
            json,
            serde_json::json!({"event": "failed", "image": done.arn, "state": done.state, "version": failed_version}),
            format!(
                "{} version {failed_version} failed ({})",
                a.name, done.state
            ),
        );
        return Ok(1);
    }
    let secs = t0.elapsed().as_secs_f64();
    step(
        json,
        serde_json::json!({"event": "built", "image": done.arn, "state": done.state, "version": version, "seconds": secs, "fingerprint": fingerprint}),
        format!(
            "built {} version {} in {secs:.0} s; start it with `lbx run {}`",
            a.name,
            version.as_deref().unwrap_or("?"),
            a.name
        ),
    );
    if !json {
        match (ensure, &version) {
            (true, Some(v)) => println!("{} {v}", done.arn),
            _ => println!("{}", done.arn),
        }
    }
    Ok(0)
}

fn print_image(i: &ImageInfo, json: bool) {
    if json {
        println!(
            "{}",
            serde_json::json!({"name": i.name, "imageArn": i.arn, "state": i.state,
                "latestActiveVersion": i.latest_active_version, "latestFailedVersion": i.latest_failed_version,
                "createdAt": i.created_at, "updatedAt": i.updated_at})
        );
    } else {
        println!(
            "{:<28}  {:<13}  active {:<4}  failed {:<4}  {}",
            i.name,
            i.state,
            i.latest_active_version.as_deref().unwrap_or("-"),
            i.latest_failed_version.as_deref().unwrap_or("-"),
            i.updated_at.as_deref().unwrap_or(&i.created_at)
        );
    }
}

fn confirm(question: &str) -> bool {
    eprint!("{question} [y/N] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer).is_ok()
        && matches!(answer.trim(), "y" | "Y" | "yes")
}

pub async fn dispatch(microvms: &Microvms, cmd: ImageCommand, json: bool) -> Result<i32> {
    match cmd {
        ImageCommand::Init { dir } => write_starter(&dir, json)?,
        ImageCommand::Build(a) => return build(microvms, *a, json).await,
        ImageCommand::Ensure(a) => return run_build(microvms, *a, json, true).await,
        ImageCommand::List { managed: true } => {
            for arn in microvms.list_managed_images().await? {
                if json {
                    println!("{}", serde_json::json!({"imageArn": arn}));
                } else {
                    println!("{arn}");
                }
            }
        }
        ImageCommand::List { managed: false } => {
            for i in microvms.list_images().await? {
                print_image(&i, json);
            }
        }
        ImageCommand::Get { name } => {
            let i = microvms.get_image(&name).await?;
            print_image(&i, json);
            let latest = microvms
                .list_image_versions(&i.arn)
                .await?
                .last()
                .map(|v| v.version.clone());
            if let Some(v) = latest {
                for b in microvms.list_image_builds(&i.arn, Some(&v)).await? {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({"version": b.version, "buildId": b.build_id, "chipset": b.chipset,
                                "state": b.state, "reason": b.reason, "createdAt": b.created_at})
                        );
                    } else {
                        println!("  {}", build_line(&b));
                    }
                }
            }
        }
        ImageCommand::Versions { name } => {
            for v in microvms.list_image_versions(&name).await? {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"version": v.version, "state": v.state, "status": v.status,
                            "createdAt": v.created_at, "reason": v.reason})
                    );
                } else {
                    let reason = v.reason.map(|r| format!("  {r}")).unwrap_or_default();
                    println!(
                        "{:<4}  {:<13}  {:<8}  {}{reason}",
                        v.version, v.state, v.status, v.created_at
                    );
                }
            }
        }
        ImageCommand::Logs {
            name,
            since,
            lines,
            follow,
        } => {
            let mut from = SystemTime::now() - Duration::from_secs(since * 60);
            let mut seen = std::collections::HashSet::new();
            loop {
                let now = SystemTime::now();
                for l in microvms.image_logs(&name, from, lines).await? {
                    if seen.insert(l.clone()) {
                        if json {
                            println!("{}", serde_json::json!({"event": "log", "line": l}));
                        } else {
                            println!("{l}");
                        }
                    }
                }
                if !follow {
                    break;
                }
                from = now - Duration::from_secs(30);
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(5)) => {}
                    _ = tokio::signal::ctrl_c() => break,
                }
            }
        }
        ImageCommand::Retire { name, version } => {
            microvms
                .set_image_version_active(&name, &version, false)
                .await?;
            eprintln!("lbx: {name} version {version} is INACTIVE");
            print_version_event(json, "retired", &name, &version);
        }
        ImageCommand::Restore { name, version } => {
            microvms
                .set_image_version_active(&name, &version, true)
                .await?;
            eprintln!("lbx: {name} version {version} is ACTIVE");
            print_version_event(json, "restored", &name, &version);
        }
        ImageCommand::Delete { name, version, yes } => {
            let arn = microvms.image_arn(&name).await?;
            let version = match version {
                Some(v) => Some(microvms.resolve_image_version(&arn, &v).await?),
                None => None,
            };
            let running: Vec<String> = microvms
                .list()
                .await?
                .into_iter()
                .filter(|vm| {
                    vm.image_arn == arn && version.as_ref().is_none_or(|v| *v == vm.image_version)
                })
                .filter(|vm| vm.state != "TERMINATED")
                .map(|vm| format!("{} ({})", vm.microvm_id, vm.state))
                .collect();
            let what = match &version {
                Some(v) => format!("{name} version {v}"),
                None => format!("the image {name} and all its versions"),
            };
            if !running.is_empty() {
                eprintln!("lbx: VMs from {what}: {}", running.join(", "));
            }
            if !yes && !confirm(&format!("Delete {what}?")) {
                if json {
                    // The prompt left the line open; the error object gets its own line.
                    eprintln!();
                }
                return Err(Error::Invalid("not deleted".into()));
            }
            match &version {
                Some(v) => microvms.delete_image_version(&name, v).await?,
                None => microvms.delete_image(&name).await?,
            }
            eprintln!("lbx: deleting {what}");
            if json {
                println!(
                    "{}",
                    serde_json::json!({"event": "deleting", "image": name, "version": version})
                );
            }
        }
    }
    Ok(0)
}

fn print_version_event(json: bool, event: &str, name: &str, version: &str) {
    if json {
        println!(
            "{}",
            serde_json::json!({"event": event, "image": name, "version": version})
        );
    }
}

/// `lbx image init`: writes a file, so it needs no AWS region or credentials; `main` runs it
/// before it builds the API client.
pub fn write_starter(dir: &Path, json: bool) -> Result<()> {
    init(dir)?;
    let path = dir.join("Dockerfile");
    eprintln!("lbx: wrote {}", path.display());
    if json {
        println!(
            "{}",
            serde_json::json!({"event": "initialized", "dockerfile": path.display().to_string()})
        );
    }
    Ok(())
}

/// Write the starter Dockerfile into `dir`, which may not exist yet. Never overwrites one.
pub fn init(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("Dockerfile");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => {
                Error::Invalid(format!("{} exists; not overwriting it", path.display()))
            }
            _ => e.into(),
        })?;
    file.write_all(STARTER.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrap {
        #[command(subcommand)]
        cmd: ImageCommand,
    }

    fn parse(argv: &[&str]) -> std::result::Result<ImageCommand, clap::Error> {
        let mut full = vec!["x"];
        full.extend(argv);
        Wrap::try_parse_from(full).map(|w| w.cmd)
    }

    #[test]
    fn build_takes_an_arch() {
        let argv = |arch: &'static [&'static str]| {
            let mut v = vec![
                "build",
                "d",
                "--name",
                "n",
                "--build-role",
                "r",
                "--bucket",
                "b",
            ];
            v.extend(arch);
            parse(&v)
        };
        let ImageCommand::Build(a) = argv(&["--arch", "x86_64"]).unwrap() else {
            panic!("not build")
        };
        assert_eq!(package::Arch::from(a.arch), package::Arch::X86_64);
        let ImageCommand::Build(a) = argv(&["--arch", "arm64"]).unwrap() else {
            panic!("not build")
        };
        assert_eq!(package::Arch::from(a.arch), package::Arch::Arm64);
        assert!(argv(&["--arch", "riscv"]).is_err());
    }

    #[test]
    fn build_takes_its_settings() {
        let cmd = parse(&[
            "build",
            "dir",
            "--name",
            "agents",
            "--build-role",
            "arn:r",
            "--bucket",
            "b",
            "--lambox-init",
            "/x",
            "--privileged",
            "--memory",
            "2048",
            "--env",
            "A=1",
            "--tag",
            "team=lbx",
        ])
        .unwrap();
        let ImageCommand::Build(a) = cmd else {
            panic!("not build")
        };
        assert_eq!(
            (a.name.as_str(), a.memory, a.privileged),
            ("agents", 2048, true)
        );
        assert_eq!(a.prefix, "lambox-images");
        assert_eq!(a.arch, ArchArg::Arm64, "arm64 unless asked");
        assert_eq!(pairs(&a.env, "--env").unwrap()["A"], "1");
        assert!(
            parse(&[
                "build",
                "dir",
                "--name",
                "n",
                "--build-role",
                "r",
                "--bucket",
                "b",
                "--lambox-init",
                "/x",
                "--no-lambox-init"
            ])
            .is_ok(),
            "--no-lambox-init wins, so LAMBOX_INIT_BIN in the environment does not get in its way"
        );
        assert!(pairs(&["=x".into()], "--env").is_err());
        assert!(pairs(&["novalue".into()], "--tag").is_err());
    }

    #[test]
    fn names_keys_and_tokens() {
        assert!(
            valid_name("lambox-agents_2")
                && !valid_name("-x")
                && !valid_name("a b")
                && !valid_name("")
        );
        assert_eq!(
            context_key("lambox-images", "n", "ab"),
            "lambox-images/n/ab.zip"
        );
        assert_eq!(context_key("/p/", "n", "ab"), "p/n/ab.zip");
        assert_eq!(context_key("", "n", "ab"), "n/ab.zip");
    }

    #[test]
    fn init_writes_a_dockerfile_build_accepts_and_never_overwrites() {
        let d = std::env::temp_dir().join(format!("lambox-image-init-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        init(&d).unwrap();
        let text = std::fs::read_to_string(d.join("Dockerfile")).unwrap();
        assert!(package::mentions_lambox_init(&text));
        assert!(text.contains("ENTRYPOINT [\"/usr/local/bin/lambox-init\", \"--\"]"));
        assert!(text.contains("COPY lambox-init /usr/local/bin/lambox-init"));
        assert!(
            init(&d)
                .unwrap_err()
                .to_string()
                .contains("not overwriting")
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn failed_builds_say_why() {
        let b = BuildInfo {
            version: "2".into(),
            build_id: "b".into(),
            state: "FAILED".into(),
            architecture: "ARM_64".into(),
            chipset: "graviton3".into(),
            reason: Some("MicroVM terminated during the ready lifecycle hook".into()),
            created_at: "t".into(),
        };
        assert_eq!(
            build_line(&b),
            "version 2: build graviton3 FAILED: MicroVM terminated during the ready lifecycle hook"
        );
        let ok = BuildInfo {
            state: "SUCCESSFUL".into(),
            reason: None,
            ..b
        };
        assert_eq!(build_line(&ok), "version 2: build graviton3 SUCCESSFUL");
    }

    #[test]
    fn each_build_change_is_printed_once_as_the_builds_fail_one_by_one() {
        // ListMicrovmImageBuilds polled through a failed build (measured, lmv-e2e-badtest44):
        // graviton3 failed with its reason while graviton4 ran, then both, then the image.
        const WHY: &str = "MicroVM terminated during the ready lifecycle hook. Please check your CloudWatch logs for failure reason.";
        let b = |g: &str, state: &str| BuildInfo {
            version: "1.0".into(),
            build_id: format!("id-{g}"),
            state: state.into(),
            architecture: "ARM_64".into(),
            chipset: format!("graviton{g}"),
            reason: (state == "FAILED").then(|| WHY.into()),
            created_at: "t".into(),
        };
        let polls = [
            vec![b("4", "IN_PROGRESS"), b("3", "IN_PROGRESS")],
            vec![b("4", "IN_PROGRESS"), b("3", "FAILED")],
            vec![b("4", "FAILED"), b("3", "FAILED")],
            vec![b("4", "FAILED"), b("3", "FAILED")],
        ];
        let mut printed = BTreeMap::new();
        let lines: Vec<String> = polls
            .iter()
            .flat_map(|p| changed_builds(&mut printed, p))
            .map(build_line)
            .collect();
        assert_eq!(
            lines,
            [
                "version 1.0: build graviton4 IN_PROGRESS".to_string(),
                "version 1.0: build graviton3 IN_PROGRESS".into(),
                format!("version 1.0: build graviton3 FAILED: {WHY}"),
                format!("version 1.0: build graviton4 FAILED: {WHY}"),
            ]
        );
    }
}
