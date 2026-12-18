//! Conformance runner for the `lambox-init` protocol.
//!
//! The vectors in `schema/vectors/*.json` are language neutral. Each file names one protocol
//! type and lists cases, each marked valid or invalid. A valid case must satisfy the type's
//! JSON Schema and parse into the Rust type, and the Rust type must serialize back to
//! something that is still valid and parses to the same value. An invalid case must be
//! rejected by both the schema and the Rust type. The Python and Node.js SDKs will run the
//! same files against their own generated types.
//!
//! Wire-level vectors (frame sequences, reconnects, retries) come later, with the daemon.

use std::fmt::Debug;
use std::path::{Path, PathBuf};

use lambox_proto as proto;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// The protocol version the vectors target.
pub const VECTORS_PROTO: u32 = proto::PROTO_VERSION;

/// One vector file.
#[derive(Debug, Deserialize)]
pub struct VectorFile {
    /// The protocol type name. Also the name of `schema/<type>.schema.json`.
    #[serde(rename = "type")]
    pub type_name: String,
    pub cases: Vec<Case>,
}

/// One case in a vector file.
#[derive(Debug, Deserialize)]
pub struct Case {
    pub name: String,
    pub valid: bool,
    pub value: Value,
}

/// `schema/` at the workspace root.
pub fn schema_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("schema")
}

/// Load every `*.json` file in `dir`, sorted by file name.
pub fn load_vector_files(dir: &Path) -> Result<Vec<(PathBuf, VectorFile)>, String> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            let file = serde_json::from_str(&text)
                .map_err(|e| format!("cannot parse {}: {e}", path.display()))?;
            Ok((path, file))
        })
        .collect()
}

/// Check one vector file against its schema and its Rust type. Returns one line per failure.
pub fn check_vector_file(schema_dir: &Path, file: &VectorFile) -> Vec<String> {
    match file.type_name.as_str() {
        "Health" => check::<proto::Health>(schema_dir, file),
        "ApiError" => check::<proto::ApiError>(schema_dir, file),
        "ExecStartRequest" => check::<proto::ExecStartRequest>(schema_dir, file),
        "ExecInfo" => check::<proto::ExecInfo>(schema_dir, file),
        "ExecList" => check::<proto::ExecList>(schema_dir, file),
        "ExecSignalRequest" => check::<proto::ExecSignalRequest>(schema_dir, file),
        "FsStat" => check::<proto::FsStat>(schema_dir, file),
        "FsWriteResult" => check::<proto::FsWriteResult>(schema_dir, file),
        "FsTarResult" => check::<proto::FsTarResult>(schema_dir, file),
        "FsManifest" => check::<proto::FsManifest>(schema_dir, file),
        "FsRemoveRequest" => check::<proto::FsRemoveRequest>(schema_dir, file),
        "FsRemoveResult" => check::<proto::FsRemoveResult>(schema_dir, file),
        "SessionSpec" => check::<proto::SessionSpec>(schema_dir, file),
        "SessionInfo" => check::<proto::SessionInfo>(schema_dir, file),
        "SessionList" => check::<proto::SessionList>(schema_dir, file),
        "HomeSpec" => check::<proto::HomeSpec>(schema_dir, file),
        "HomeInfo" => check::<proto::HomeInfo>(schema_dir, file),
        "HomeFlush" => check::<proto::HomeFlush>(schema_dir, file),
        other => vec![format!(
            "{other}: no Rust type is registered for this vector file"
        )],
    }
}

fn check<T>(schema_dir: &Path, file: &VectorFile) -> Vec<String>
where
    T: DeserializeOwned + Serialize + PartialEq + Debug,
{
    let ty = &file.type_name;
    let schema_path = schema_dir.join(format!("{ty}.schema.json"));
    let schema: Value = match std::fs::read_to_string(&schema_path)
        .map_err(|e| e.to_string())
        .and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()))
    {
        Ok(schema) => schema,
        Err(e) => return vec![format!("{ty}: cannot load {}: {e}", schema_path.display())],
    };
    let validator = match jsonschema::validator_for(&schema) {
        Ok(v) => v,
        Err(e) => return vec![format!("{ty}: the schema does not compile: {e}")],
    };

    let mut failures = Vec::new();
    for case in &file.cases {
        let label = format!("{ty}/{}", case.name);
        let schema_ok = validator.is_valid(&case.value);
        let typed = serde_json::from_value::<T>(case.value.clone());
        if case.valid {
            if !schema_ok {
                failures.push(format!(
                    "{label}: expected valid, but the schema rejects it"
                ));
            }
            match typed {
                Err(e) => failures.push(format!(
                    "{label}: expected valid, but the Rust type rejects it: {e}"
                )),
                Ok(value) => {
                    let out = serde_json::to_value(&value).expect("a protocol type serializes");
                    if !validator.is_valid(&out) {
                        failures.push(format!(
                            "{label}: the Rust type serializes to something the schema rejects"
                        ));
                    }
                    match serde_json::from_value::<T>(out) {
                        Ok(again) if again == value => {}
                        Ok(_) => failures.push(format!("{label}: a round trip changes the value")),
                        Err(e) => failures
                            .push(format!("{label}: the serialized form does not parse: {e}")),
                    }
                }
            }
        } else {
            if schema_ok {
                failures.push(format!(
                    "{label}: expected invalid, but the schema accepts it"
                ));
            }
            if typed.is_ok() {
                failures.push(format!(
                    "{label}: expected invalid, but the Rust type accepts it"
                ));
            }
        }
    }
    failures
}
