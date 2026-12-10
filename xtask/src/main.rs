//! `cargo xtask schema [--check]`: write or verify `schema/<Type>.schema.json`.
//! `cargo xtask types [--check]`: write or verify the SDKs' generated types (`types.rs`).
//!
//! The schemas are generated from the types in `lambda-microvm-proto` and committed.
//! `--check` fails when a committed file differs from what the types produce, so a type
//! change without a regenerated schema cannot merge.

mod types;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use lambda_microvm_proto as proto;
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

/// The Python SDK's generated types, from the same schemas `schema` writes.
fn python_types_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("sdks/python/src/lambda_microvms/_types.py")
}

fn types(check_only: bool) -> ExitCode {
    let schemas = schemas();
    let text = match types::collect(&schemas).and_then(|defs| types::python(&defs)) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("cannot generate the SDK types: {e}");
            return ExitCode::FAILURE;
        }
    };
    let path = python_types_path();
    if check_only {
        return match std::fs::read_to_string(&path) {
            Ok(on_disk) if on_disk == text => {
                println!("SDK types are up to date");
                ExitCode::SUCCESS
            }
            _ => {
                eprintln!(
                    "{} differs from the schemas; run `cargo xtask types` and commit the result",
                    path.display()
                );
                ExitCode::FAILURE
            }
        };
    }
    if let Err(err) = std::fs::write(&path, text) {
        eprintln!("cannot write {}: {err}", path.display());
        return ExitCode::FAILURE;
    }
    println!("wrote {}", path.display());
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
