//! Conformance runner for the `lmv-init` protocol.
//!
//! Placeholder. It will load language-neutral vectors from `schema/vectors`, start a local
//! `lmv-init` (no platform proxy), and drive each SDK through it
//! (see `docs/design/WORKSPACE-AND-RELEASE.md`, section 3).

/// The protocol version the vectors target.
pub const VECTORS_PROTO: u32 = lambda_microvm_proto::PROTO_VERSION;
