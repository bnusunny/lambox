//! MicroVM images (`docs/design/IMAGES.md`): create, update, versions, builds, logs, delete.

use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime};

use aws_sdk_lambdamicrovms::types::{
    Architecture, Capability, CodeArtifact, CpuConfiguration, HookState, Hooks, MicrovmHooks,
    MicrovmImageHooks, MicrovmImageVersionStatus, Resources,
};

use crate::control::Microvms;
use crate::error::{Error, Result, aws};
use crate::package::Arch;

/// The hook port `lambox-init` serves.
pub const HOOK_PORT: i32 = 9100;

/// What a MicroVM image is built from and with. [`ImageSpec::lambox`] fills in `lambox-init`'s
/// hooks, so every lambox image asks for the same ones.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageSpec {
    pub name: String,
    /// `s3://bucket/key` of the build context zip.
    pub code_uri: String,
    pub build_role_arn: String,
    pub base_image_arn: String,
    pub base_image_version: Option<String>,
    pub memory_mib: i32,
    /// `additionalOsCapabilities: ["ALL"]`, which sessions need.
    pub privileged: bool,
    pub environment: BTreeMap<String, String>,
    pub egress_connectors: Vec<String>,
    pub description: Option<String>,
    pub tags: BTreeMap<String, String>,
    pub kms_key: Option<String>,
    /// The CPU architecture to build for. The platform builds one image per architecture.
    pub arch: Arch,
}

impl ImageSpec {
    /// An image whose entrypoint is `lambox-init`, built from the platform's Amazon Linux 2023
    /// base in `region` unless `base_image_arn` is changed.
    pub fn lambox(name: &str, code_uri: &str, build_role_arn: &str, region: &str) -> Self {
        Self {
            name: name.into(),
            code_uri: code_uri.into(),
            build_role_arn: build_role_arn.into(),
            base_image_arn: default_base_image(region),
            base_image_version: None,
            memory_mib: 512,
            privileged: false,
            environment: BTreeMap::new(),
            egress_connectors: Vec::new(),
            description: None,
            tags: BTreeMap::new(),
            kms_key: None,
            arch: Arch::Arm64,
        }
    }
}

/// The platform's name for `arch` in a CPU configuration.
fn architecture(arch: Arch) -> Architecture {
    match arch {
        Arch::Arm64 => Architecture::Arm64,
        Arch::X86_64 => Architecture::X8664,
    }
}

/// The platform's Amazon Linux 2023 base image in `region`.
pub fn default_base_image(region: &str) -> String {
    format!("arn:aws:lambda:{region}:aws:microvm-image:al2023-1")
}

/// `lambox-init`'s hooks: every VM and image hook, on its port (the values the probe images were
/// built and measured with).
pub fn lambox_hooks() -> Hooks {
    let vm = MicrovmHooks::builder()
        .run(HookState::Enabled)
        .run_timeout_in_seconds(60)
        .resume(HookState::Enabled)
        .resume_timeout_in_seconds(60)
        .suspend(HookState::Enabled)
        .suspend_timeout_in_seconds(60)
        .terminate(HookState::Enabled)
        .terminate_timeout_in_seconds(60)
        .build();
    let image = MicrovmImageHooks::builder()
        .ready(HookState::Enabled)
        .ready_timeout_in_seconds(300)
        .validate(HookState::Enabled)
        .validate_timeout_in_seconds(300)
        .build();
    Hooks::builder()
        .port(HOOK_PORT)
        .microvm_hooks(vm)
        .microvm_image_hooks(image)
        .build()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInfo {
    pub arn: String,
    pub name: String,
    pub state: String,
    pub latest_active_version: Option<String>,
    pub latest_failed_version: Option<String>,
    pub created_at: String,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionInfo {
    pub version: String,
    pub state: String,
    /// `ACTIVE` or `INACTIVE`.
    pub status: String,
    pub created_at: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildInfo {
    pub version: String,
    pub build_id: String,
    pub state: String,
    pub architecture: String,
    /// For example `graviton3`.
    pub chipset: String,
    pub reason: Option<String>,
    pub created_at: String,
}

/// What [`Microvms::build_image`] started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub image: ImageInfo,
    /// Whether the image is new (`CreateMicrovmImage`) or this is a new version of one
    /// (`UpdateMicrovmImage`).
    pub created: bool,
}

fn time(t: &aws_sdk_lambdamicrovms::primitives::DateTime) -> String {
    t.fmt(aws_sdk_lambdamicrovms::primitives::DateTimeFormat::DateTime)
        .unwrap_or_else(|_| t.to_string())
}

/// A version's sort key: its dot-separated numbers (`2.0` -> [2, 0]), so `10.0` sorts after
/// `9.0`. Versions are named `1.0`, `2.0`, ... (measured).
pub fn version_key(v: &str) -> Vec<u64> {
    v.split('.')
        .map(|p| p.parse().unwrap_or(u64::MAX))
        .collect()
}

/// The version of `versions` that `asked` names: itself, or `N` for `N.0`. `None` when there
/// is none.
pub fn match_version<'a>(versions: &'a [VersionInfo], asked: &str) -> Option<&'a str> {
    versions
        .iter()
        .find(|v| v.version == asked)
        .or_else(|| versions.iter().find(|v| v.version == format!("{asked}.0")))
        .map(|v| v.version.as_str())
}

/// The version of `versions` that `asked` names, if a VM can start from it: the platform
/// starts only `ACTIVE` versions, and for any other answers "No version found".
pub fn runnable_version(image: &str, versions: &[VersionInfo], asked: &str) -> Result<String> {
    let Some(name) = match_version(versions, asked) else {
        return Err(Error::Invalid(format!(
            "{image} has no version {asked:?}; it has {}",
            versions
                .iter()
                .map(|v| v.version.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    };
    let v = versions
        .iter()
        .find(|v| v.version == name)
        .expect("match_version returns a listed version");
    if v.status == "ACTIVE" {
        return Ok(v.version.clone());
    }
    let why = if v.state == "SUCCESSFUL" {
        "it was retired; set it ACTIVE again to start it".to_string()
    } else {
        let reason = v
            .reason
            .as_deref()
            .map(|r| format!(": {r}"))
            .unwrap_or_default();
        format!("its build is {}{reason}", v.state)
    };
    Err(Error::Invalid(format!(
        "{image} version {} is {} and cannot be started: {why}",
        v.version, v.status
    )))
}

/// Whether an image state is one a build ends in.
pub fn settled(state: &str) -> bool {
    !matches!(state, "CREATING" | "UPDATING" | "DELETING")
}

/// Whether a settled state is a failure.
pub fn failed(state: &str) -> bool {
    state.ends_with("_FAILED")
}

macro_rules! image_request {
    ($builder:expr, $spec:expr) => {{
        let s = $spec;
        let mut b = $builder
            .base_image_arn(&s.base_image_arn)
            .set_base_image_version(s.base_image_version.clone())
            .build_role_arn(&s.build_role_arn)
            .code_artifact(CodeArtifact::Uri(s.code_uri.clone()))
            .cpu_configurations(
                CpuConfiguration::builder()
                    .architecture(architecture(s.arch))
                    .build()
                    .map_err(|e| Error::Invalid(e.to_string()))?,
            )
            .resources(
                Resources::builder()
                    .minimum_memory_in_mib(s.memory_mib)
                    .build()
                    .map_err(|e| Error::Invalid(e.to_string()))?,
            )
            .hooks(lambox_hooks())
            .set_description(s.description.clone())
            .set_kms_key_identifier(s.kms_key.clone())
            .set_egress_network_connectors(
                Some(s.egress_connectors.clone()).filter(|c| !c.is_empty()),
            )
            .set_environment_variables(
                Some(s.environment.clone().into_iter().collect())
                    .filter(|e: &std::collections::HashMap<_, _>| !e.is_empty()),
            );
        if s.privileged {
            b = b.additional_os_capabilities(Capability::All);
        }
        b
    }};
}

impl Microvms {
    fn s3(&self) -> aws_sdk_s3::Client {
        aws_sdk_s3::Client::new(self.config())
    }

    fn logs(&self) -> aws_sdk_cloudwatchlogs::Client {
        aws_sdk_cloudwatchlogs::Client::new(self.config())
    }

    /// Upload a build context zip to `s3://bucket/key`, unless that object is already there.
    /// Returns whether it uploaded. Keys are named after the zip's digest, so an existing key
    /// holds the same bytes.
    pub async fn upload_context(&self, bucket: &str, key: &str, zip: Vec<u8>) -> Result<bool> {
        let s3 = self.s3();
        match s3.head_object().bucket(bucket).key(key).send().await {
            Ok(_) => return Ok(false),
            Err(e) if e.as_service_error().is_some_and(|s| s.is_not_found()) => {}
            Err(e) => return Err(aws(e)),
        }
        s3.put_object()
            .bucket(bucket)
            .key(key)
            .content_type("application/zip")
            .body(aws_sdk_s3::primitives::ByteStream::from(zip))
            .send()
            .await
            .map_err(aws)?;
        Ok(true)
    }

    /// The image named `name`, if there is one. A `DELETED` image is none: the list still
    /// shows one for a while after it is deleted (measured), and the name can be used again.
    pub async fn find_image(&self, name: &str) -> Result<Option<ImageInfo>> {
        Ok(self
            .list_images()
            .await?
            .into_iter()
            .find(|i| i.name == name && i.state != "DELETED"))
    }

    pub async fn get_image(&self, image: &str) -> Result<ImageInfo> {
        let arn = self.image_arn(image).await?;
        let o = self
            .client()
            .get_microvm_image()
            .image_identifier(&arn)
            .send()
            .await
            .map_err(aws)?;
        Ok(ImageInfo {
            arn: o.image_arn,
            name: o.name,
            state: o.state.as_str().into(),
            latest_active_version: o.latest_active_image_version,
            latest_failed_version: o.latest_failed_image_version,
            created_at: time(&o.created_at),
            updated_at: o.updated_at.as_ref().map(time),
        })
    }

    pub async fn list_images(&self) -> Result<Vec<ImageInfo>> {
        let mut all = Vec::new();
        let mut next = None;
        loop {
            let page = self
                .client()
                .list_microvm_images()
                .set_next_token(next)
                .send()
                .await
                .map_err(aws)?;
            all.extend(page.items.into_iter().map(|i| ImageInfo {
                arn: i.image_arn,
                name: i.name,
                state: i.state.as_str().into(),
                latest_active_version: i.latest_active_image_version,
                latest_failed_version: i.latest_failed_image_version,
                created_at: time(&i.created_at),
                updated_at: None,
            }));
            next = page.next_token;
            if next.is_none() {
                return Ok(all);
            }
        }
    }

    /// The platform's base images: their ARNs.
    pub async fn list_managed_images(&self) -> Result<Vec<String>> {
        let mut all = Vec::new();
        let mut next = None;
        loop {
            let page = self
                .client()
                .list_managed_microvm_images()
                .set_next_token(next)
                .send()
                .await
                .map_err(aws)?;
            all.extend(page.items.into_iter().map(|i| i.image_arn));
            next = page.next_token;
            if next.is_none() {
                return Ok(all);
            }
        }
    }

    /// Create the image, or, when one of that name exists, build a new version of it with the
    /// whole spec (`UpdateMicrovmImage` replaces every field). The SDK gives each call its own
    /// client token, kept across its retries. A token derived from the request would be wrong:
    /// the platform answers a repeated token with the earlier request's image, even one since
    /// deleted (measured: `ResourceNotFoundException` on rebuilding a deleted image's context).
    pub async fn build_image(&self, spec: &ImageSpec) -> Result<Started> {
        let existing = self.find_image(&spec.name).await?;
        let tags: std::collections::HashMap<String, String> =
            spec.tags.clone().into_iter().collect();
        let (created, arn) = match existing {
            None => {
                let out =
                    image_request!(self.client().create_microvm_image().name(&spec.name), spec)
                        .set_tags(Some(tags).filter(|t| !t.is_empty()))
                        .send()
                        .await
                        .map_err(aws)?;
                (true, out.image_arn)
            }
            Some(image) => {
                if image.state == "DELETING" {
                    return Err(Error::Invalid(format!(
                        "{} is being deleted; build again once it is gone",
                        spec.name
                    )));
                }
                if !settled(&image.state) {
                    return Err(Error::Invalid(format!(
                        "{} is {}; wait for it to finish first",
                        spec.name, image.state
                    )));
                }
                let out = image_request!(
                    self.client()
                        .update_microvm_image()
                        .image_identifier(&image.arn),
                    spec
                )
                .send()
                .await
                .map_err(aws)?;
                (false, out.image_arn)
            }
        };
        Ok(Started {
            image: self.get_image(&arn).await?,
            created,
        })
    }

    pub async fn list_image_versions(&self, image: &str) -> Result<Vec<VersionInfo>> {
        let arn = self.image_arn(image).await?;
        let mut all = Vec::new();
        let mut next = None;
        loop {
            let page = self
                .client()
                .list_microvm_image_versions()
                .image_identifier(&arn)
                .set_next_token(next)
                .send()
                .await
                .map_err(aws)?;
            all.extend(page.items.into_iter().map(|v| VersionInfo {
                version: v.image_version,
                state: v.state.as_str().into(),
                status: v.status.as_str().into(),
                created_at: time(&v.created_at),
                reason: v.state_reason,
            }));
            next = page.next_token;
            if next.is_none() {
                all.sort_by_key(|v| version_key(&v.version));
                return Ok(all);
            }
        }
    }

    /// The builds of `version` (one per Graviton generation), or of every version.
    pub async fn list_image_builds(
        &self,
        image: &str,
        version: Option<&str>,
    ) -> Result<Vec<BuildInfo>> {
        let arn = self.image_arn(image).await?;
        let mut all = Vec::new();
        let mut next = None;
        loop {
            let page = self
                .client()
                .list_microvm_image_builds()
                .image_identifier(&arn)
                .set_image_version(version.map(String::from))
                .set_next_token(next)
                .send()
                .await
                .map_err(aws)?;
            all.extend(page.items.into_iter().map(|b| BuildInfo {
                version: b.image_version,
                build_id: b.build_id,
                state: b.build_state.as_str().into(),
                architecture: b.architecture.as_str().into(),
                chipset: format!(
                    "{}{}",
                    b.chipset.as_str().to_ascii_lowercase(),
                    b.chipset_generation
                ),
                reason: b.state_reason,
                created_at: time(&b.created_at),
            }));
            next = page.next_token;
            if next.is_none() {
                return Ok(all);
            }
        }
    }

    /// The image's version that `asked` names (`1` finds `1.0`), or an error that lists the
    /// versions there are. Version calls are given the resolved name: the platform answers
    /// success to `UpdateMicrovmImageVersion` for a version that does not exist (measured).
    pub async fn resolve_image_version(&self, image: &str, asked: &str) -> Result<String> {
        let versions = self.list_image_versions(image).await?;
        match match_version(&versions, asked) {
            Some(v) => Ok(v.to_string()),
            None => Err(Error::Invalid(format!(
                "{image} has no version {asked:?}; it has {}",
                versions
                    .iter()
                    .map(|v| v.version.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    /// Mark a version `ACTIVE` or `INACTIVE`.
    pub async fn set_image_version_active(
        &self,
        image: &str,
        version: &str,
        active: bool,
    ) -> Result<()> {
        let arn = self.image_arn(image).await?;
        let version = &self.resolve_image_version(&arn, version).await?;
        let status = if active {
            MicrovmImageVersionStatus::Active
        } else {
            MicrovmImageVersionStatus::Inactive
        };
        self.client()
            .update_microvm_image_version()
            .image_identifier(&arn)
            .image_version(version)
            .status(status)
            .send()
            .await
            .map_err(aws)
            .map(|_| ())
    }

    pub async fn delete_image(&self, image: &str) -> Result<()> {
        let arn = self.image_arn(image).await?;
        self.client()
            .delete_microvm_image()
            .image_identifier(&arn)
            .send()
            .await
            .map_err(aws)
            .map(|_| ())
    }

    pub async fn delete_image_version(&self, image: &str, version: &str) -> Result<()> {
        let arn = self.image_arn(image).await?;
        let version = &self.resolve_image_version(&arn, version).await?;
        self.client()
            .delete_microvm_image_version()
            .image_identifier(&arn)
            .image_version(version)
            .send()
            .await
            .map_err(aws)
            .map(|_| ())
    }

    /// Poll the image every `every` until its state settles, calling `seen` on each change of
    /// the image's or its builds' states. Fails after `timeout`.
    pub async fn wait_image(
        &self,
        image: &str,
        every: Duration,
        timeout: Duration,
        mut seen: impl FnMut(&ImageInfo, &[BuildInfo]),
    ) -> Result<ImageInfo> {
        let deadline = Instant::now() + timeout;
        // The platform marks the image failed before it has written each build's reason, so a
        // failed image is read again for a few polls until every failed build says why.
        let mut reasons_until: Option<Instant> = None;
        let mut last: Option<String> = None;
        loop {
            let info = self.get_image(image).await?;
            // The version being built: the newest that is not done, else the newest.
            let builds = match self.list_image_versions(&info.arn).await?.last() {
                Some(v) => self
                    .list_image_builds(&info.arn, Some(&v.version))
                    .await
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            let now = format!(
                "{} {:?}",
                info.state,
                builds
                    .iter()
                    .map(|b| (&b.chipset, &b.state, &b.reason))
                    .collect::<Vec<_>>()
            );
            if last.as_ref() != Some(&now) {
                seen(&info, &builds);
                last = Some(now);
            }
            if settled(&info.state) {
                let missing = failed(&info.state)
                    && (!builds.iter().any(|b| b.state == "FAILED")
                        || builds
                            .iter()
                            .any(|b| b.state == "FAILED" && b.reason.is_none()));
                let until = *reasons_until.get_or_insert(Instant::now() + every * 6);
                if !missing || Instant::now() >= until {
                    return Ok(info);
                }
            } else if Instant::now() >= deadline {
                return Err(Error::Invalid(format!(
                    "{} is still {} after {} s",
                    info.name,
                    info.state,
                    timeout.as_secs()
                )));
            }
            tokio::time::sleep(every).await;
        }
    }

    /// The image's build log lines since `since`, oldest first, from its CloudWatch log group
    /// `/aws/lambda-microvms/<name>`.
    pub async fn image_logs(
        &self,
        name: &str,
        since: SystemTime,
        limit: usize,
    ) -> Result<Vec<String>> {
        let start = since
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let logs = self.logs();
        let mut lines = Vec::new();
        let mut next = None;
        loop {
            let page = match logs
                .filter_log_events()
                .log_group_name(format!("/aws/lambda-microvms/{name}"))
                .start_time(start)
                .set_next_token(next)
                .send()
                .await
            {
                Ok(p) => p,
                Err(e)
                    if e.as_service_error()
                        .is_some_and(|s| s.is_resource_not_found_exception()) =>
                {
                    return Ok(lines);
                }
                Err(e) => return Err(aws(e)),
            };
            lines.extend(
                page.events()
                    .iter()
                    .filter_map(|e| e.message().map(|m| m.trim_end().to_string())),
            );
            next = page.next_token().map(String::from);
            if next.is_none() || lines.len() >= limit * 4 {
                break;
            }
        }
        let skip = lines.len().saturating_sub(limit);
        Ok(lines.split_off(skip))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lambox_images_ask_for_lambox_inits_hooks() {
        let hooks = lambox_hooks();
        assert_eq!(hooks.port, Some(9100));
        let vm = hooks.microvm_hooks.unwrap();
        for (state, timeout) in [
            (vm.run, vm.run_timeout_in_seconds),
            (vm.resume, vm.resume_timeout_in_seconds),
            (vm.suspend, vm.suspend_timeout_in_seconds),
            (vm.terminate, vm.terminate_timeout_in_seconds),
        ] {
            assert_eq!((state, timeout), (HookState::Enabled, 60));
        }
        let image = hooks.microvm_image_hooks.unwrap();
        assert_eq!(
            (image.ready, image.ready_timeout_in_seconds),
            (HookState::Enabled, 300)
        );
        assert_eq!(
            (image.validate, image.validate_timeout_in_seconds),
            (HookState::Enabled, 300)
        );
    }

    #[test]
    fn the_default_spec_matches_the_probe_images() {
        let s = ImageSpec::lambox(
            "demo",
            "s3://b/k.zip",
            "arn:aws:iam::1:role/build",
            "us-west-2",
        );
        assert_eq!(
            s.base_image_arn,
            "arn:aws:lambda:us-west-2:aws:microvm-image:al2023-1"
        );
        assert_eq!((s.memory_mib, s.privileged), (512, false));
        assert_eq!(s.arch, Arch::Arm64);
    }

    #[test]
    fn architectures_map_to_the_platforms() {
        assert_eq!(architecture(Arch::Arm64), Architecture::Arm64);
        assert_eq!(architecture(Arch::X86_64), Architecture::X8664);
    }

    fn version(v: &str) -> VersionInfo {
        VersionInfo {
            version: v.into(),
            state: "SUCCESSFUL".into(),
            status: "ACTIVE".into(),
            created_at: "t".into(),
            reason: None,
        }
    }

    #[test]
    fn versions_sort_by_number_and_match_without_the_minor() {
        let mut vs = vec![
            version("2.0"),
            version("10.0"),
            version("1.0"),
            version("9.0"),
        ];
        vs.sort_by_key(|v| version_key(&v.version));
        assert_eq!(
            vs.iter().map(|v| v.version.as_str()).collect::<Vec<_>>(),
            ["1.0", "2.0", "9.0", "10.0"]
        );
        assert_eq!(match_version(&vs, "1"), Some("1.0"));
        assert_eq!(match_version(&vs, "10.0"), Some("10.0"));
        assert_eq!(match_version(&vs, "3"), None);
        assert_eq!(match_version(&vs, "1.1"), None);
    }

    #[test]
    fn only_an_active_version_is_runnable_and_the_error_says_why() {
        let failed = VersionInfo {
            state: "FAILED".into(),
            status: "INACTIVE".into(),
            reason: Some("Access denied when fetching artifact from S3.".into()),
            ..version("1.0")
        };
        let retired = VersionInfo {
            status: "INACTIVE".into(),
            ..version("2.0")
        };
        let vs = [failed, retired, version("3.0")];
        assert_eq!(runnable_version("img", &vs, "3").unwrap(), "3.0");
        let e = runnable_version("img", &vs, "1").unwrap_err().to_string();
        assert!(
            e.contains("img version 1.0 is INACTIVE")
                && e.contains("its build is FAILED: Access denied"),
            "{e}"
        );
        let e = runnable_version("img", &vs, "2").unwrap_err().to_string();
        assert!(
            e.contains("img version 2.0 is INACTIVE") && e.contains("retired"),
            "{e}"
        );
        let e = runnable_version("img", &vs, "4").unwrap_err().to_string();
        assert!(
            e.contains("has no version \"4\"; it has 1.0, 2.0, 3.0"),
            "{e}"
        );
    }

    #[test]
    fn build_states_settle_or_fail() {
        for s in ["CREATING", "UPDATING", "DELETING"] {
            assert!(!settled(s), "{s}");
        }
        for s in ["CREATED", "UPDATED", "DELETED"] {
            assert!(settled(s) && !failed(s), "{s}");
        }
        for s in ["CREATE_FAILED", "UPDATE_FAILED", "DELETE_FAILED"] {
            assert!(settled(s) && failed(s), "{s}");
        }
    }
}
