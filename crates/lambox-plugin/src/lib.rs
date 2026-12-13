//! The plugin side of SAM CLI's binary plugin contract.
//!
//! SAM CLI runs `<plugin> plugin-manifest`, checks that its context schema number is inside
//! the manifest's `api` range, writes a context file, and launches the plugin with the
//! `SAM_*` environment variables below. This crate holds those names, the manifest, the
//! context file's types and the choice of a MicroVM image from it. It never calls SAM CLI.
//!
//! The contract is SAM CLI's, on its `feat/sam-dev-ldk` branch: `samcli/lib/plugins/launch.py`
//! and `context_schema_v1.json` (vendored in `testdata/`). `microvm_images` is this project's
//! proposed addition to schema 1 (`docs/design/CONTEXT-SCHEMA-ADDITION.md`); SAM CLI does not
//! write it yet, so its absence means "not provided", never "no images".

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The SAM CLI plugin context schema this build reads.
pub const CONTEXT_SCHEMA: u32 = 1;

/// Environment variables SAM CLI sets when it launches a plugin, and this tool's own.
pub mod env {
    pub const PLUGIN_API: &str = "SAM_PLUGIN_API";
    pub const CONTEXT_FILE: &str = "SAM_CONTEXT_FILE";
    pub const COMMAND_PATH: &str = "SAM_COMMAND_PATH";
    pub const PROJECT_ROOT: &str = "SAM_PROJECT_ROOT";
    pub const OUTPUT_MODE: &str = "SAM_OUTPUT_MODE";
    pub const STOP_SIGNAL: &str = "SAM_STOP_SIGNAL";
    /// A context file from any other caller (`docs/design/NAMING.md`). Wins over SAM's.
    pub const LAMBOX_CONTEXT_FILE: &str = "LAMBOX_CONTEXT_FILE";
    /// `text` or `json`. Wins over `SAM_OUTPUT_MODE`.
    pub const LAMBOX_OUTPUT_MODE: &str = "LAMBOX_OUTPUT_MODE";
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginError(pub String);

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PluginError {}

fn err<T>(message: impl Into<String>) -> Result<T, PluginError> {
    Err(PluginError(message.into()))
}

// ---------------------------------------------------------------------------- manifest

/// Inclusive range of context schema numbers a plugin reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiRange {
    pub min: u32,
    pub max: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subcommand {
    pub name: String,
    pub short_help: String,
}

/// A place SAM CLI mounts this plugin (plugin-system design v4, section 0.3). A `passthrough`
/// group forwards `sam <path> <any child> ...` as `<plugin> <child> ...`; `subcommands` are
/// only what help advertises.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mount {
    pub path: Vec<String>,
    pub kind: Vec<String>,
    pub passthrough: bool,
    pub short_help: String,
    pub subcommands: Vec<Subcommand>,
}

/// What `plugin-manifest` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    pub name: String,
    pub version: String,
    pub api: ApiRange,
    pub commands: Vec<Mount>,
}

impl Manifest {
    /// The manifest of this build, mounting `commands`.
    pub fn current(name: &str, version: &str, commands: Vec<Mount>) -> Self {
        Self {
            schema: 1,
            name: name.to_owned(),
            version: version.to_owned(),
            api: ApiRange {
                min: CONTEXT_SCHEMA,
                max: CONTEXT_SCHEMA,
            },
            commands,
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("a manifest always serializes")
    }
}

// ----------------------------------------------------------------------------- context

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CommandInfo {
    #[serde(default)]
    pub path: Vec<String>,
}

/// SAM CLI's plugin context, schema 1. Only the fields lbx reads; others are ignored, as the
/// schema requires of every plugin.
#[derive(Debug, Clone, Deserialize)]
pub struct Context {
    pub schema: u32,
    #[serde(default)]
    pub command: CommandInfo,
    #[serde(default)]
    pub project_root: Option<PathBuf>,
    #[serde(default)]
    pub template: Option<PathBuf>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub stack_name: Option<String>,
    /// This command's samconfig parameters (`[default.microvm_run.parameters]`), lbx's keys.
    #[serde(default)]
    pub samconfig: serde_json::Map<String, serde_json::Value>,
    /// `None` when the writer does not provide the field at all.
    #[serde(default)]
    pub microvm_images: Option<Vec<MicrovmImage>>,
}

/// One `MicrovmImage` resource of the template (proposed addition to schema 1).
#[derive(Debug, Clone, Deserialize)]
pub struct MicrovmImage {
    pub logical_id: String,
    #[serde(default)]
    pub resource_type: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub physical_id: Option<String>,
    #[serde(default)]
    pub image_arn: Option<String>,
    #[serde(default)]
    pub dockerfile: Option<PathBuf>,
    #[serde(default)]
    pub base_container_image: Option<String>,
    #[serde(default)]
    pub egress_network_connectors: Vec<String>,
    #[serde(default)]
    pub hook_port: Option<u16>,
}

/// True when SAM CLI launched this process as a plugin.
pub fn launched_by_sam() -> bool {
    std::env::var_os(env::PLUGIN_API).is_some_and(|v| !v.is_empty())
}

/// Refuse a context or plugin API whose schema number is not the one this build reads.
pub fn check_context_schema(found: u32) -> Result<(), PluginError> {
    if found == CONTEXT_SCHEMA {
        Ok(())
    } else {
        err(format!(
            "lbx reads plugin context schema {CONTEXT_SCHEMA}, and this context is schema {found}. Update the older of lbx and SAM CLI"
        ))
    }
}

pub fn parse(text: &str) -> Result<Context, PluginError> {
    let ctx: Context = serde_json::from_str(text)
        .map_err(|e| PluginError(format!("the context file is not valid: {e}")))?;
    check_context_schema(ctx.schema)?;
    Ok(ctx)
}

/// The context file to read: `explicit` (`--context`), else `LAMBOX_CONTEXT_FILE`, else the one
/// SAM CLI wrote when it launched this process, else none (a standalone run).
pub fn context_path(
    explicit: Option<&Path>,
    get: impl Fn(&str) -> Option<String>,
) -> Result<Option<PathBuf>, PluginError> {
    if let Some(p) = explicit {
        return Ok(Some(p.to_path_buf()));
    }
    if let Some(p) = get(env::LAMBOX_CONTEXT_FILE).filter(|p| !p.is_empty()) {
        return Ok(Some(PathBuf::from(p)));
    }
    let Some(api) = get(env::PLUGIN_API).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let api: u32 = api.trim().parse().map_err(|_| {
        PluginError(format!(
            "{}={api:?} is not a schema number",
            env::PLUGIN_API
        ))
    })?;
    check_context_schema(api)?;
    match get(env::CONTEXT_FILE).filter(|p| !p.is_empty()) {
        Some(p) => Ok(Some(PathBuf::from(p))),
        None => err(format!(
            "{} is set but {} is not: SAM CLI wrote no context file",
            env::PLUGIN_API,
            env::CONTEXT_FILE
        )),
    }
}

/// Load the context to apply, if any (see [`context_path`]).
pub fn load(explicit: Option<&Path>) -> Result<Option<Context>, PluginError> {
    let Some(path) = context_path(explicit, |k| std::env::var(k).ok())? else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(&path)
        .map_err(|e| PluginError(format!("reading the context file {}: {e}", path.display())))?;
    parse(&text)
        .map(Some)
        .map_err(|e| PluginError(format!("{}: {e}", path.display())))
}

/// `text` or `json`, from `LAMBOX_OUTPUT_MODE`, else `SAM_OUTPUT_MODE`, else `text`.
pub fn output_is_json(get: impl Fn(&str) -> Option<String>) -> bool {
    let pick = |k| {
        get(k)
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| v == "json" || v == "text")
    };
    pick(env::LAMBOX_OUTPUT_MODE)
        .or_else(|| pick(env::OUTPUT_MODE))
        .as_deref()
        == Some("json")
}

// --------------------------------------------------------------------- image selection

/// The image `lbx run` starts: what to pass to `RunMicrovm`, and the template resource it
/// came from, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageChoice {
    /// An image name or ARN.
    pub identifier: String,
    pub logical_id: Option<String>,
    pub egress_network_connectors: Vec<String>,
    /// Problems worth telling the user before the VM starts.
    pub warnings: Vec<String>,
}

fn ids(images: &[MicrovmImage]) -> String {
    let all: Vec<&str> = images.iter().map(|i| i.logical_id.as_str()).collect();
    if all.is_empty() {
        "none".into()
    } else {
        all.join(", ")
    }
}

/// The port lbx's daemon, and so the image's hook port, listens on.
pub const DAEMON_PORT: u16 = 9100;

fn from_resource(
    image: &MicrovmImage,
    read: &dyn Fn(&Path) -> Option<String>,
) -> Result<ImageChoice, PluginError> {
    let Some(identifier) = image
        .image_arn
        .clone()
        .or_else(|| image.physical_id.clone())
    else {
        return err(format!(
            "{} is not deployed: deploy it first (or pass --stack-name to the stack that has it)",
            image.logical_id
        ));
    };
    let mut warnings = Vec::new();
    if let Some(port) = image.hook_port.filter(|p| *p != DAEMON_PORT) {
        warnings.push(format!(
            "{} declares hook port {port}, but lambox-init listens on {DAEMON_PORT}; exec, cp and port-forward will not reach it",
            image.logical_id
        ));
    }
    if let Some(text) = image.dockerfile.as_deref().and_then(read)
        && !text.contains("lambox-init")
        && !text.contains("lambox-base")
    {
        warnings.push(format!(
            "{}'s Dockerfile neither starts from lambox-base nor installs lambox-init; exec, cp and port-forward need lambox-init in the image",
            image.logical_id
        ));
    }
    Ok(ImageChoice {
        identifier,
        logical_id: Some(image.logical_id.clone()),
        egress_network_connectors: image.egress_network_connectors.clone(),
        warnings,
    })
}

/// Choose the image for `lbx run [IMAGE]`. `named` is a template logical ID, or else an image
/// name or ARN used as given. Without a name, the template's only image. Never a guess among
/// several. `read` reads a Dockerfile (for the daemon check); tests pass their own.
pub fn select_image(
    ctx: Option<&Context>,
    named: Option<&str>,
    read: &dyn Fn(&Path) -> Option<String>,
) -> Result<ImageChoice, PluginError> {
    let images = ctx.and_then(|c| c.microvm_images.as_deref());
    if let Some(n) = named {
        if let Some(image) = images.and_then(|all| all.iter().find(|i| i.logical_id == n)) {
            return from_resource(image, read);
        }
        return Ok(ImageChoice {
            identifier: n.to_string(),
            logical_id: None,
            egress_network_connectors: Vec::new(),
            warnings: Vec::new(),
        });
    }
    match images {
        None if ctx.is_some() => err(
            "name the image: this SAM CLI does not list the template's MicroVM images in its context",
        ),
        None => err("name the image to run"),
        Some([]) => err("the template has no MicrovmImage resources; name an image to run"),
        Some([one]) => from_resource(one, read),
        Some(many) => err(format!(
            "the template has {} MicroVM images ({}); name one",
            many.len(),
            ids(many)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAM_WROTE: &str = include_str!("../testdata/sam-context-v1.json");
    const WITH_IMAGES: &str = include_str!("../testdata/context-with-microvm-images.json");
    const SAM_SCHEMA: &str = include_str!("../testdata/sam-context-schema-v1.json");
    const IMAGES_PROPERTY: &str = include_str!("../testdata/microvm-images-property.json");

    fn no_files(_: &Path) -> Option<String> {
        None
    }

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    /// SAM CLI's schema 1 with the proposed `microvm_images` property added.
    fn schema_with_images() -> serde_json::Value {
        let mut schema: serde_json::Value = serde_json::from_str(SAM_SCHEMA).unwrap();
        let property: serde_json::Value = serde_json::from_str(IMAGES_PROPERTY).unwrap();
        schema["properties"]["microvm_images"] = property;
        schema
    }

    #[test]
    fn the_fixtures_are_valid_against_sam_clis_schema() {
        let sam: serde_json::Value = serde_json::from_str(SAM_SCHEMA).unwrap();
        let validator = jsonschema::validator_for(&sam).unwrap();
        assert!(
            validator.is_valid(&serde_json::from_str(SAM_WROTE).unwrap()),
            "SAM CLI's own context"
        );
        // A schema-1 reader that predates microvm_images accepts a context that has it.
        assert!(validator.is_valid(&serde_json::from_str(WITH_IMAGES).unwrap()));
        let extended = jsonschema::validator_for(&schema_with_images()).unwrap();
        let with_images = serde_json::from_str(WITH_IMAGES).unwrap();
        let errors: Vec<String> = extended
            .iter_errors(&with_images)
            .map(|e| e.to_string())
            .collect();
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn a_context_sam_cli_wrote_parses_and_has_no_images_field() {
        let ctx = parse(SAM_WROTE).unwrap();
        assert_eq!(ctx.command.path, ["microvm", "run"]);
        assert_eq!(ctx.region.as_deref(), Some("us-west-2"));
        assert_eq!(
            ctx.samconfig.get("idle_timeout"),
            Some(&serde_json::json!(120))
        );
        assert!(ctx.microvm_images.is_none(), "absent means not provided");
        let e = select_image(Some(&ctx), None, &no_files).unwrap_err();
        assert!(e.0.contains("does not list"), "{e}");
        assert_eq!(
            select_image(Some(&ctx), Some("my-image"), &no_files)
                .unwrap()
                .identifier,
            "my-image"
        );
    }

    #[test]
    fn images_are_selected_by_logical_id_and_never_guessed() {
        let ctx = parse(WITH_IMAGES).unwrap();
        let sandbox = select_image(Some(&ctx), Some("Sandbox"), &no_files).unwrap();
        assert_eq!(
            sandbox.identifier,
            "arn:aws:lambda:us-west-2:123456789012:microvm-image:my-sandbox"
        );
        assert_eq!(
            sandbox.egress_network_connectors,
            ["arn:aws:lambda:us-west-2:123456789012:network-connector:nc-1"]
        );
        let e = select_image(Some(&ctx), None, &no_files).unwrap_err();
        assert!(
            e.0.contains("2 MicroVM images (Sandbox, Undeployed)"),
            "{e}"
        );
        let e = select_image(Some(&ctx), Some("Undeployed"), &no_files).unwrap_err();
        assert!(e.0.contains("not deployed"), "{e}");
        // A name that is not a logical ID is an image name or ARN.
        assert_eq!(
            select_image(Some(&ctx), Some("other-image"), &no_files)
                .unwrap()
                .logical_id,
            None
        );
    }

    #[test]
    fn a_single_image_is_chosen_and_checked_for_the_daemon() {
        let mut ctx = parse(WITH_IMAGES).unwrap();
        ctx.microvm_images.as_mut().unwrap().truncate(1);
        let ok =
            |_: &Path| Some("FROM public.ecr.aws/x/lambox-base:1\nCMD [\"app\"]\n".to_string());
        let choice = select_image(Some(&ctx), None, &ok).unwrap();
        assert_eq!(choice.logical_id.as_deref(), Some("Sandbox"));
        assert!(choice.warnings.is_empty(), "{:?}", choice.warnings);
        let plain = |_: &Path| Some("FROM python:3.12-slim\n".to_string());
        let choice = select_image(Some(&ctx), None, &plain).unwrap();
        assert!(
            choice.warnings[0].contains("lambox-init"),
            "{:?}",
            choice.warnings
        );
        ctx.microvm_images.as_mut().unwrap()[0].hook_port = Some(8080);
        let choice = select_image(Some(&ctx), None, &ok).unwrap();
        assert!(
            choice.warnings[0].contains("hook port 8080"),
            "{:?}",
            choice.warnings
        );
        ctx.microvm_images = Some(Vec::new());
        assert!(
            select_image(Some(&ctx), None, &ok)
                .unwrap_err()
                .0
                .contains("no MicrovmImage")
        );
        assert!(
            select_image(None, None, &ok)
                .unwrap_err()
                .0
                .contains("name the image")
        );
    }

    #[test]
    fn the_context_file_comes_from_the_flag_then_lambox_then_sam() {
        let p =
            |o: Result<Option<PathBuf>, PluginError>| o.unwrap().map(|p| p.display().to_string());
        let all = vars(&[
            ("LAMBOX_CONTEXT_FILE", "/l.json"),
            ("SAM_PLUGIN_API", "1"),
            ("SAM_CONTEXT_FILE", "/s.json"),
        ]);
        assert_eq!(
            p(context_path(Some(Path::new("/f.json")), &all)).as_deref(),
            Some("/f.json")
        );
        assert_eq!(p(context_path(None, &all)).as_deref(), Some("/l.json"));
        let sam = vars(&[("SAM_PLUGIN_API", "1"), ("SAM_CONTEXT_FILE", "/s.json")]);
        assert_eq!(p(context_path(None, &sam)).as_deref(), Some("/s.json"));
        // SAM's file is read only when SAM CLI says it launched this process.
        assert_eq!(
            p(context_path(None, vars(&[("SAM_CONTEXT_FILE", "/s.json")]))),
            None
        );
        assert!(context_path(None, vars(&[("SAM_PLUGIN_API", "1")])).is_err());
        assert!(
            context_path(
                None,
                vars(&[("SAM_PLUGIN_API", "2"), ("SAM_CONTEXT_FILE", "/s.json")])
            )
            .unwrap_err()
            .0
            .contains("schema 2")
        );
    }

    #[test]
    fn output_mode_prefers_lamboxs_variable_and_ignores_junk() {
        assert!(output_is_json(vars(&[("SAM_OUTPUT_MODE", "json")])));
        assert!(!output_is_json(vars(&[
            ("SAM_OUTPUT_MODE", "json"),
            ("LAMBOX_OUTPUT_MODE", "text")
        ])));
        assert!(output_is_json(vars(&[("SAM_OUTPUT_MODE", "JSON ")])));
        assert!(!output_is_json(vars(&[("SAM_OUTPUT_MODE", "yaml")])));
        assert!(!output_is_json(vars(&[])));
    }

    #[test]
    fn manifest_declares_the_schema_and_the_mount() {
        let mount = Mount {
            path: vec!["microvm".into()],
            kind: vec!["group".into()],
            passthrough: true,
            short_help: "h".into(),
            subcommands: vec![Subcommand {
                name: "run".into(),
                short_help: "r".into(),
            }],
        };
        let json = Manifest::current("lbx", "0.0.1", vec![mount]).to_json();
        assert!(json.starts_with(r#"{"schema":1,"name":"lbx","version":"0.0.1","api":{"min":1,"max":1},"commands":[{"path":["microvm"]"#), "{json}");
        let back: Manifest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.api, ApiRange { min: 1, max: 1 });
    }

    #[test]
    fn other_schema_numbers_are_refused_with_both_sides_named() {
        assert!(check_context_schema(1).is_ok());
        let e = check_context_schema(2).unwrap_err();
        assert!(e.0.contains("schema 1") && e.0.contains("schema 2"));
        assert!(
            parse(r#"{"schema":2,"command":{"path":["x"]},"project_root":"/","functions":[]}"#)
                .is_err()
        );
    }
}
