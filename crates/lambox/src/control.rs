//! The MicroVM control plane, over `aws-sdk-lambdamicrovms`.

use std::time::{Duration, Instant};

use aws_sdk_lambdamicrovms::types::{IdlePolicy, MicrovmState};

use crate::daemon::Daemon;
use crate::error::{Error, Result, aws};

/// Options for [`Microvms::run`].
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Image name or ARN.
    pub image: String,
    /// The app's own run-hook payload, delivered unchanged to its `/run` hook.
    pub app_payload: Option<String>,
    pub max_idle_seconds: i32,
    pub suspended_seconds: i32,
    pub auto_resume: bool,
    pub max_duration_seconds: i32,
    /// Network connector ARNs for the VM's outbound traffic. Empty: the platform's default.
    pub egress_connectors: Vec<String>,
    /// The IAM role the VM runs as. Its credentials reach the guest through the metadata
    /// service; without one the VM has no AWS access.
    pub execution_role: Option<String>,
    /// The image version to start. Default: the image's latest active version.
    pub image_version: Option<String>,
}

impl RunOptions {
    pub fn new(image: impl Into<String>) -> Self {
        Self {
            image: image.into(),
            app_payload: None,
            max_idle_seconds: 900,
            suspended_seconds: 300,
            auto_resume: true,
            max_duration_seconds: 3600,
            egress_connectors: Vec::new(),
            execution_role: None,
            image_version: None,
        }
    }
}

/// A started VM.
#[derive(Debug, Clone)]
pub struct Started {
    pub microvm_id: String,
    pub endpoint: String,
    pub image_arn: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    pub microvm_id: String,
    pub state: String,
    pub endpoint: Option<String>,
    pub image_arn: String,
    pub image_version: String,
    pub started_at: String,
    pub state_reason: Option<String>,
    /// The IAM role the VM runs as. Only `get` reports it; list items do not carry it.
    pub execution_role_arn: Option<String>,
}

#[derive(Clone)]
pub struct Microvms {
    client: aws_sdk_lambdamicrovms::Client,
    config: aws_config::SdkConfig,
    region: String,
}

/// The platform limits `runHookPayload` to 4096 bytes (measured, `PLATFORM-FINDINGS.md` T2).
pub const RUN_HOOK_PAYLOAD_MAX: usize = 4096;

fn ingress_connector(region: &str) -> String {
    format!("arn:aws:lambda:{region}:aws:network-connector:aws-network-connector:HTTP_INGRESS")
}

impl Microvms {
    /// Load AWS configuration the usual way (environment, profile, SSO), with optional
    /// overrides for the profile and the region.
    pub async fn from_env(profile: Option<&str>, region: Option<&str>) -> Result<Self> {
        let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest());
        if let Some(profile) = profile {
            // A named profile's credentials only, as the AWS CLI does. The default chain would
            // move on to the instance's role when the profile cannot be loaded, and run as
            // someone else, in another account.
            let credentials = aws_config::profile::ProfileFileCredentialsProvider::builder()
                .profile_name(profile)
                .build();
            loader = loader
                .profile_name(profile)
                .credentials_provider(credentials);
        }
        if let Some(region) = region {
            loader = loader.region(aws_config::Region::new(region.to_string()));
        }
        Self::from_config(loader.load().await)
    }

    /// Use an AWS configuration that is already loaded (for example one with a custom
    /// endpoint). It must name a region.
    pub fn from_config(config: aws_config::SdkConfig) -> Result<Self> {
        let region = config
            .region()
            .map(|r| r.to_string())
            .ok_or_else(|| Error::Usage("no AWS region: pass --region or set AWS_REGION".into()))?;
        Ok(Self {
            client: aws_sdk_lambdamicrovms::Client::new(&config),
            config,
            region,
        })
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    /// The AWS configuration this client was made with, for the S3 and CloudWatch Logs calls
    /// of image builds.
    pub fn config(&self) -> &aws_config::SdkConfig {
        &self.config
    }

    pub fn client(&self) -> &aws_sdk_lambdamicrovms::Client {
        &self.client
    }

    /// The image's ARN. `RunMicrovm` takes the ARN, not the name (`PLATFORM-FINDINGS.md`).
    pub async fn image_arn(&self, image: &str) -> Result<String> {
        if image.starts_with("arn:") {
            return Ok(image.to_string());
        }
        let mut next: Option<String> = None;
        loop {
            let page = self
                .client
                .list_microvm_images()
                .set_next_token(next.clone())
                .send()
                .await
                .map_err(aws)?;
            // A deleted image stays listed for a while, and its name may already be reused.
            if let Some(found) = page
                .items
                .iter()
                .find(|i| i.name == image && i.state.as_str() != "DELETED")
            {
                return Ok(found.image_arn.clone());
            }
            next = page.next_token;
            if next.is_none() {
                return Err(Error::NotFound(format!(
                    "no MicroVM image named {image:?} in {}",
                    self.region
                )));
            }
        }
    }

    /// Start a VM. `app_payload` is the run-hook payload, delivered to the app unchanged.
    /// Returns as soon as the platform accepts the VM; use
    /// [`Microvms::wait`] and [`Daemon::wait_ready`] to wait for it.
    pub async fn run(&self, options: &RunOptions) -> Result<Started> {
        if let Some(p) = &options.app_payload
            && p.len() > RUN_HOOK_PAYLOAD_MAX
        {
            return Err(Error::Usage(format!(
                "the run hook payload is {} bytes; the platform accepts {RUN_HOOK_PAYLOAD_MAX}",
                p.len()
            )));
        }
        let image_arn = self.image_arn(&options.image).await?;
        let image_version = match &options.image_version {
            Some(v) => {
                let versions = self.list_image_versions(&image_arn).await?;
                Some(crate::image::runnable_version(
                    &options.image,
                    &versions,
                    v,
                )?)
            }
            None => None,
        };
        let idle = IdlePolicy::builder()
            .max_idle_duration_seconds(options.max_idle_seconds)
            .suspended_duration_seconds(options.suspended_seconds)
            .auto_resume_enabled(options.auto_resume)
            .build()
            .map_err(|e| Error::Invalid(e.to_string()))?;
        let out = self
            .client
            .run_microvm()
            .image_identifier(&image_arn)
            .ingress_network_connectors(ingress_connector(&self.region))
            .set_egress_network_connectors(
                Some(options.egress_connectors.clone()).filter(|c| !c.is_empty()),
            )
            .idle_policy(idle)
            .maximum_duration_in_seconds(options.max_duration_seconds)
            .set_run_hook_payload(options.app_payload.clone())
            .set_execution_role_arn(options.execution_role.clone())
            .set_image_version(image_version)
            .send()
            .await
            .map_err(aws)?;
        Ok(Started {
            microvm_id: out.microvm_id,
            endpoint: out.endpoint,
            image_arn,
        })
    }

    pub async fn get(&self, id: &str) -> Result<Info> {
        let out = self
            .client
            .get_microvm()
            .microvm_identifier(id)
            .send()
            .await
            .map_err(aws)?;
        Ok(Info {
            microvm_id: out.microvm_id,
            state: out.state.as_str().to_string(),
            endpoint: Some(out.endpoint).filter(|e| !e.is_empty()),
            image_arn: out.image_arn,
            image_version: out.image_version,
            started_at: out.started_at.to_string(),
            state_reason: out.state_reason,
            execution_role_arn: out.execution_role_arn,
        })
    }

    pub async fn list(&self) -> Result<Vec<Info>> {
        let mut all = Vec::new();
        let mut next: Option<String> = None;
        loop {
            let page = self
                .client
                .list_microvms()
                .set_next_token(next.clone())
                .send()
                .await
                .map_err(aws)?;
            all.extend(page.items.into_iter().map(|i| Info {
                microvm_id: i.microvm_id,
                state: i.state.as_str().to_string(),
                endpoint: None,
                image_arn: i.image_arn,
                image_version: i.image_version,
                started_at: i.started_at.to_string(),
                state_reason: None,
                execution_role_arn: None,
            }));
            next = page.next_token;
            if next.is_none() {
                return Ok(all);
            }
        }
    }

    pub async fn suspend(&self, id: &str) -> Result<()> {
        self.client
            .suspend_microvm()
            .microvm_identifier(id)
            .send()
            .await
            .map_err(aws)
            .map(|_| ())
    }

    pub async fn resume(&self, id: &str) -> Result<()> {
        self.client
            .resume_microvm()
            .microvm_identifier(id)
            .send()
            .await
            .map_err(aws)
            .map(|_| ())
    }

    pub async fn terminate(&self, id: &str) -> Result<()> {
        self.client
            .terminate_microvm()
            .microvm_identifier(id)
            .send()
            .await
            .map_err(aws)
            .map(|_| ())
    }

    /// Poll until the VM is in one of `states` (names such as `RUNNING`), or fail when it
    /// reaches a state it cannot leave or `timeout` passes.
    pub async fn wait(&self, id: &str, states: &[&str], timeout: Duration) -> Result<Info> {
        let deadline = Instant::now() + timeout;
        loop {
            let info = self.get(id).await?;
            if states.contains(&info.state.as_str()) {
                return Ok(info);
            }
            if info.state == MicrovmState::Terminated.as_str() {
                let why = info
                    .state_reason
                    .clone()
                    .unwrap_or_else(|| "no reason given".into());
                return Err(Error::Invalid(format!("{id} terminated: {why}")));
            }
            if Instant::now() >= deadline {
                return Err(Error::Timeout(format!(
                    "{id} is still {} after {}s",
                    info.state,
                    timeout.as_secs()
                )));
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// The daemon of VM `id`, through the platform endpoint.
    pub async fn daemon(&self, id: &str) -> Result<Daemon> {
        let info = self.get(id).await?;
        let endpoint = info.endpoint.ok_or_else(|| {
            Error::Invalid(format!("{id} has no endpoint (state {})", info.state))
        })?;
        Ok(Daemon::platform(self.client.clone(), id, &endpoint))
    }
}
