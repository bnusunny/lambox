//! Rust SDK for Lambda MicroVMs.
//!
//! Skeleton only. The control plane (over `aws-sdk-lambdamicrovms`) and the daemon client are
//! not written yet. What exists is the protocol version check every client performs first.

use std::fmt;
use std::ops::RangeInclusive;

pub use lambda_microvm_proto as proto;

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
            "the lmv-init image"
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
        assert_eq!(err.older_side(), "the lmv-init image");
    }
}
