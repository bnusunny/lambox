//! Rust SDK for Lambda MicroVMs.
//!
//! - [`Microvms`]: the control plane (run, get, list, suspend, resume, terminate), over
//!   `aws-sdk-lambdamicrovms`.
//! - [`Daemon`]: the client for the `lambox-init` daemon in a VM: exec with output that follows
//!   reconnects, files and tar, and TCP tunnels.
//! - [`image`] and [`package`]: MicroVM images, from a build-context directory to a built
//!   version.
//!
//! Access to a VM's daemon is access to its platform endpoint: an auth token from
//! `CreateMicrovmAuthToken`, which IAM controls. Any VM whose image runs `lambox-init` can be
//! used, whoever started it.

pub mod control;
pub mod daemon;
pub mod error;
pub mod forward;
pub mod image;
pub mod package;

use std::fmt;
use std::ops::RangeInclusive;

pub use control::{Info, Microvms, RunOptions, Started};
pub use daemon::{
    Daemon, ExecEvent, ExecFollower, ExecStream, FEATURE_FS_MANIFEST, Offsets, Tunnel,
    UploadOptions,
};
pub use error::{Error, Result};
pub use forward::PortForward;
pub use lambox_proto as proto;

/// The daemon protocol major versions this SDK can speak.
pub const SUPPORTED_PROTO: RangeInclusive<u32> = proto::PROTO_VERSION..=proto::PROTO_VERSION;

/// The daemon reports a protocol version this SDK does not speak.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoMismatch {
    pub daemon: u32,
    pub supported: RangeInclusive<u32>,
}

impl ProtoMismatch {
    /// Which side is older, so the message can say what to update.
    pub fn older_side(&self) -> &'static str {
        if self.daemon < *self.supported.start() {
            "the lambox-init image"
        } else {
            "this client"
        }
    }
}

impl fmt::Display for ProtoMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the daemon speaks protocol {}, and this client speaks {}-{}. Update {}",
            self.daemon,
            self.supported.start(),
            self.supported.end(),
            self.older_side()
        )
    }
}

impl std::error::Error for ProtoMismatch {}

/// Check the protocol version a daemon reported in `GET /v1/health`.
pub fn check_daemon_proto(reported: u32) -> Result<(), ProtoMismatch> {
    if SUPPORTED_PROTO.contains(&reported) {
        Ok(())
    } else {
        Err(ProtoMismatch {
            daemon: reported,
            supported: SUPPORTED_PROTO,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_current_version_is_accepted() {
        assert!(check_daemon_proto(proto::PROTO_VERSION).is_ok());
    }

    #[test]
    fn a_newer_daemon_asks_for_a_client_update() {
        let err = check_daemon_proto(proto::PROTO_VERSION + 1).unwrap_err();
        assert_eq!(err.older_side(), "this client");
        assert!(err.to_string().ends_with("Update this client"));
    }

    #[test]
    fn an_older_daemon_asks_for_an_image_update() {
        let err = check_daemon_proto(0).unwrap_err();
        assert_eq!(err.older_side(), "the lambox-init image");
    }
}
