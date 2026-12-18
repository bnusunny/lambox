//! `cargo xtask schema [--check]`: write or verify `schema/<Type>.schema.json`.
//! `cargo xtask types [--check]`: write or verify the SDKs' generated types (`types.rs`), for
//! Python and TypeScript.
//!
//! The schemas are generated from the types in `lambox-proto` and committed.
//! `--check` fails when a committed file differs from what the types produce, so a type
//! change without a regenerated schema cannot merge.

mod types;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use lambox_proto as proto;
use schemars::schema_for;

/// Every protocol type that has a schema, in a fixed order.
fn schemas() -> Vec<(&'static str, String)> {
    fn render<T: schemars::JsonSchema>() -> String {
        let mut text = serde_json::to_string_pretty(&schema_for!(T)).expect("a schema serializes");
        text.push('\n');
        text
    }
    vec![
        ("Health", render::<proto::Health>()),
        ("ApiError", render::<proto::ApiError>()),
        ("ExecStartRequest", render::<proto::ExecStartRequest>()),
        ("ExecInfo", render::<proto::ExecInfo>()),
        ("ExecList", render::<proto::ExecList>()),
        ("ExecSignalRequest", render::<proto::ExecSignalRequest>()),
        ("FsStat", render::<proto::FsStat>()),
        ("FsWriteResult", render::<proto::FsWriteResult>()),
        ("FsTarResult", render::<proto::FsTarResult>()),
        ("FsManifest", render::<proto::FsManifest>()),
        ("FsRemoveRequest", render::<proto::FsRemoveRequest>()),
        ("FsRemoveResult", render::<proto::FsRemoveResult>()),
        ("SessionSpec", render::<proto::SessionSpec>()),
        ("SessionInfo", render::<proto::SessionInfo>()),
        ("SessionList", render::<proto::SessionList>()),
        ("HomeSpec", render::<proto::HomeSpec>()),
        ("HomeInfo", render::<proto::HomeInfo>()),
        ("HomeFlush", render::<proto::HomeFlush>()),
    ]
}

fn schema_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("schema")
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["schema"] => write(),
        ["schema", "--check"] => check(),
        ["types"] => types(false),
        ["types", "--check"] => types(true),
        _ => {
            eprintln!("usage: cargo xtask schema [--check] | cargo xtask types [--check]");
            ExitCode::from(2)
        }
    }
}

fn write() -> ExitCode {
    let dir = schema_dir();
    if let Err(err) = std::fs::create_dir_all(&dir) {
        eprintln!("cannot create {}: {err}", dir.display());
        return ExitCode::FAILURE;
    }
    for (name, text) in schemas() {
        let path = dir.join(format!("{name}.schema.json"));
        if let Err(err) = std::fs::write(&path, text) {
            eprintln!("cannot write {}: {err}", path.display());
            return ExitCode::FAILURE;
        }
        println!("wrote {}", path.display());
    }
    ExitCode::SUCCESS
}

/// The SDKs' generated type files, from the same schemas `schema` writes, relative to the repo.
const TYPE_FILES: [(&str, Generator); 2] = [
    ("sdks/python/src/lambox/_types.py", types::python),
    ("sdks/node/src/types.ts", types::typescript),
];

type Generator = fn(&std::collections::BTreeMap<String, types::Def>) -> Result<String, String>;

fn types(check_only: bool) -> ExitCode {
    let schemas = schemas();
    let defs = match types::collect(&schemas) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("cannot read the schemas: {e}");
            return ExitCode::FAILURE;
        }
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut failed = false;
    for (relative, generate) in TYPE_FILES {
        let path = root.join(relative);
        let text = match generate(&defs) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("cannot generate {relative}: {e}");
                failed = true;
                continue;
            }
        };
        if check_only {
            match std::fs::read_to_string(&path) {
                Ok(on_disk) if on_disk == text => {}
                _ => {
                    eprintln!(
                        "{relative} differs from the schemas; run `cargo xtask types` and commit the result"
                    );
                    failed = true;
                }
            }
        } else if let Err(err) = std::fs::write(&path, text) {
            eprintln!("cannot write {}: {err}", path.display());
            failed = true;
        } else {
            println!("wrote {relative}");
        }
    }
    if failed {
        return ExitCode::FAILURE;
    }
    if check_only {
        println!("SDK types are up to date");
    }
    ExitCode::SUCCESS
}

fn check() -> ExitCode {
    let dir = schema_dir();
    let mut stale = Vec::new();
    for (name, text) in schemas() {
        let file = format!("{name}.schema.json");
        match std::fs::read_to_string(dir.join(&file)) {
            Ok(on_disk) if on_disk == text => {}
            Ok(_) => stale.push(format!("{file} differs from the types")),
            Err(err) => stale.push(format!("{file} cannot be read: {err}")),
        }
    }
    if stale.is_empty() {
        println!("schemas are up to date");
        ExitCode::SUCCESS
    } else {
        for line in &stale {
            eprintln!("{line}");
        }
        eprintln!("run `cargo xtask schema` and commit the result");
        ExitCode::FAILURE
    }
}
