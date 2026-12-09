//! The plugin side of SAM CLI's binary plugin contract.
//!
//! SAM CLI runs `<plugin> plugin-manifest`, checks that its context schema number is inside
//! the manifest's `api` range, writes a context file, and launches the plugin with the
//! `SAM_*` environment variables below. This crate holds those names, the manifest, and the
//! schema check. It never calls SAM CLI.

use serde::{Deserialize, Serialize};

/// The SAM CLI plugin context schema this build reads.
pub const CONTEXT_SCHEMA: u32 = 1;

/// Environment variables SAM CLI sets when it launches a plugin.
pub mod env {
    pub const PLUGIN_API: &str = "SAM_PLUGIN_API";
    pub const CONTEXT_FILE: &str = "SAM_CONTEXT_FILE";
    pub const COMMAND_PATH: &str = "SAM_COMMAND_PATH";
    pub const PROJECT_ROOT: &str = "SAM_PROJECT_ROOT";
    pub const OUTPUT_MODE: &str = "SAM_OUTPUT_MODE";
    pub const STOP_SIGNAL: &str = "SAM_STOP_SIGNAL";
}

/// Inclusive range of context schema numbers a plugin reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiRange {
    pub min: u32,
    pub max: u32,
}

/// What `plugin-manifest` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    pub api: ApiRange,
}

impl Manifest {
    /// The manifest of this build.
    pub fn current(name: &str, version: &str) -> Self {
        Self {
            name: name.to_owned(),
            version: version.to_owned(),
            api: ApiRange {
                min: CONTEXT_SCHEMA,
                max: CONTEXT_SCHEMA,
            },
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("a manifest always serializes")
    }
}

/// A context file written for a schema this build does not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaMismatch {
    pub found: u32,
}

impl std::fmt::Display for SchemaMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "lmv reads plugin context schema {CONTEXT_SCHEMA}, and this context is schema {}. Update the older of lmv and SAM CLI",
            self.found
        )
    }
}

impl std::error::Error for SchemaMismatch {}

/// Refuse a context whose schema number is not the one this build reads.
pub fn check_context_schema(found: u32) -> Result<(), SchemaMismatch> {
    if found == CONTEXT_SCHEMA {
        Ok(())
    } else {
        Err(SchemaMismatch { found })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_declares_exactly_the_schema_it_reads() {
        let json = Manifest::current("lmv", "0.0.1").to_json();
        assert_eq!(
            json,
            r#"{"name":"lmv","version":"0.0.1","api":{"min":1,"max":1}}"#
        );
        let back: Manifest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.api, ApiRange { min: 1, max: 1 });
    }

    #[test]
    fn other_schema_numbers_are_refused_with_both_sides_named() {
        assert!(check_context_schema(1).is_ok());
        let err = check_context_schema(2).unwrap_err();
        assert!(err.to_string().contains("schema 1"));
        assert!(err.to_string().contains("schema 2"));
    }
}
