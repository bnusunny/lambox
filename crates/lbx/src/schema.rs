//! `lbx schema`: the whole command line as JSON, for coding agents and tools.
//!
//! Commands, arguments, flags, defaults and environment variables come from the clap
//! definitions, so a flag added to `main.rs` shows up here. Exit statuses come from
//! `contract.rs`. The `--json` output shapes are described in [`outputs`], and the tests
//! fail when a command has no entry there or an entry stops matching the code that prints it.
//! The checked-in copy, `docs/book/src/lbx-schema.json`, is verified by
//! `docs/book/agent_files.py --check`.

use clap::{Arg, ArgAction, Command};
use serde_json::{Map, Value, json};

use crate::contract::EXIT_TABLE;

/// Bump when the layout of this document changes, not when a command does.
const SCHEMA_VERSION: u32 = 1;

fn text(s: Option<impl ToString>) -> Value {
    s.map_or(Value::Null, |s| Value::String(s.to_string()))
}

fn arg_json(a: &Arg) -> Value {
    let positional = a.get_long().is_none() && a.get_short().is_none();
    let takes_value = a.get_action().takes_values();
    let defaults: Vec<String> = a
        .get_default_values()
        .iter()
        .map(|v| v.to_string_lossy().into_owned())
        .collect();
    let choices: Vec<String> = a
        .get_possible_values()
        .iter()
        .map(|v| v.get_name().to_string())
        .collect();
    json!({
        "name": a.get_id().as_str(),
        "kind": if positional { "positional" } else { "flag" },
        "long": text(a.get_long().map(|l| format!("--{l}"))),
        "short": text(a.get_short().map(|c| format!("-{c}"))),
        "takesValue": takes_value,
        "valueName": if takes_value {
            text(a.get_value_names().and_then(|n| n.first()).map(|n| n.to_string()))
        } else {
            Value::Null
        },
        "required": a.is_required_set(),
        "repeatable": matches!(a.get_action(), ArgAction::Append) || (positional && a.is_last_set()),
        "default": defaults.first().map_or(Value::Null, |d| Value::String(d.clone())),
        "env": text(a.get_env().map(|e| e.to_string_lossy())),
        "choices": choices,
        "help": text(a.get_help()),
    })
}

fn visible_args(cmd: &Command, global: bool) -> Vec<Value> {
    cmd.get_arguments()
        .filter(|a| {
            !a.is_hide_set()
                && !matches!(
                    a.get_action(),
                    ArgAction::Help
                        | ArgAction::HelpShort
                        | ArgAction::HelpLong
                        | ArgAction::Version
                )
                && a.is_global_set() == global
        })
        .map(arg_json)
        .collect()
}

fn command_json(cmd: &Command, path: &[String]) -> Value {
    let subs: Vec<Value> = cmd
        .get_subcommands()
        .filter(|c| !c.is_hide_set() && c.get_name() != "help")
        .map(|c| {
            let mut p = path.to_vec();
            p.push(c.get_name().to_string());
            command_json(c, &p)
        })
        .collect();
    let full = path.join(" ");
    let mut v = json!({
        "name": cmd.get_name(),
        "path": full,
        "summary": text(cmd.get_about()),
        "arguments": visible_args(cmd, false),
        "commands": subs,
    });
    if subs_is_empty(&v) {
        v["output"] = outputs().get(full.as_str()).cloned().unwrap_or(Value::Null);
    }
    v
}

fn subs_is_empty(v: &Value) -> bool {
    v["commands"].as_array().is_none_or(Vec::is_empty)
}

/// The document `lbx schema` prints.
pub fn document(cli: &Command) -> Value {
    let mut root = cli.clone();
    root.build();
    let exit_codes: Vec<Value> = EXIT_TABLE
        .iter()
        .map(|(code, name, meaning)| json!({"code": code, "name": name, "meaning": meaning}))
        .collect();
    let commands: Vec<Value> = root
        .get_subcommands()
        .filter(|c| !c.is_hide_set() && c.get_name() != "help")
        .map(|c| command_json(c, &[c.get_name().to_string()]))
        .collect();
    json!({
        "schemaVersion": SCHEMA_VERSION,
        "name": root.get_name(),
        "summary": text(root.get_about()),
        "globalFlags": visible_args(&root, true),
        "jsonOutput": {
            "enable": "--json, or LAMBOX_OUTPUT_MODE=json, or SAM_OUTPUT_MODE=json",
            "stdout": "One JSON object per line. Results only.",
            "stderr": "Progress and logs as text. With --json a failure of lbx is one JSON object on the last line.",
        },
        "errorObject": error_object(),
        "exitCodes": exit_codes,
        "exitCodeNote": "`exec` and `agent run` exit with the remote command's own status when it ran (124 for --timeout, 128+N for signal N, 137 when killed), which can equal a code above. With --json, `exec` ends with an `exit` event that says what the command did.",
        "commands": commands,
    })
}

fn fields(list: &[(&str, &str)]) -> Value {
    Value::Object(
        list.iter()
            .map(|(k, t)| ((*k).to_string(), Value::String((*t).to_string())))
            .collect(),
    )
}

/// One stdout line: `event` is the value of its `event` field, or null for a line without one.
fn line(event: Option<&str>, list: &[(&str, &str)]) -> Value {
    json!({"event": event, "fields": fields(list)})
}

/// The error object on stderr. Its keys are checked against `Failure::json`.
pub fn error_object() -> Value {
    json!({
        "where": "stderr, last line, with --json",
        "fields": fields(&ERROR_FIELDS),
    })
}

pub const ERROR_FIELDS: [(&str, &str); 6] = [
    ("event", "string, always \"error\""),
    ("code", "string, stable, for example E_THROTTLED"),
    ("message", "string, for people; do not parse"),
    ("retryable", "boolean"),
    ("hint", "string|null"),
    ("exitCode", "number, the exit status"),
];

/// The daemon's health body; `schema/Health.schema.json` is the full schema.
const HEALTH: [(&str, &str); 6] = [
    ("proto", "number"),
    ("daemon", "string"),
    ("state", "string: waiting|ready"),
    ("resumed", "boolean"),
    ("features", "string[]"),
    (
        "app_exited",
        "number, only when the app has ended and the daemon keeps running",
    ),
];

const VM_INFO: [(&str, &str); 8] = [
    ("microvmId", "string"),
    ("state", "string"),
    ("endpoint", "string"),
    ("imageArn", "string"),
    ("imageVersion", "string"),
    ("startedAt", "string"),
    ("stateReason", "string|null"),
    ("executionRoleArn", "string|null"),
];

const HOME_FIELD: &str = "object, the daemon's HomeInfo (schema/HomeInfo.schema.json), only when the VM is running and has a home";
const FLUSH_FIELD: &str =
    "object, the daemon's HomeFlush (schema/HomeFlush.schema.json), only with --flush";
const RUN_HOME_FIELD: &str =
    "object, the daemon's HomeInfo (schema/HomeInfo.schema.json), only with --home";

const LIFECYCLE: [(&str, &str); 3] = [
    ("microvmId", "string"),
    ("waited", "boolean"),
    ("state", "string|null, the state --wait ended in"),
];

pub const EXEC_EXIT: [(&str, &str); 8] = [
    ("event", "string, \"exit\""),
    ("kind", "string: exited|signaled|timeout|killed"),
    ("code", "number|null, the command's exit status"),
    ("signal", "string|null"),
    ("stdoutBytes", "number"),
    ("stderrBytes", "number"),
    ("truncated", "boolean"),
    ("exitCode", "number, the status lbx exits with"),
];

fn image_event(event: &str) -> Value {
    line(Some(event), &[("image", "string"), ("version", "string")])
}

fn image_build_lines(ensure: bool) -> Vec<Value> {
    let mut lines = vec![
        line(
            Some("packaged"),
            &[
                ("files", "number"),
                ("bytes", "number"),
                ("zipBytes", "number"),
                ("sha256", "string"),
            ],
        ),
        line(Some("uploaded"), &[("uri", "string"), ("new", "boolean")]),
        line(
            Some("requested"),
            &[
                ("image", "string"),
                ("created", "boolean"),
                ("state", "string"),
            ],
        ),
        line(
            Some("state"),
            &[
                ("state", "string"),
                ("builds", "{version,chipset,state,reason}[]"),
            ],
        ),
        line(
            Some("built"),
            &[
                ("image", "string"),
                ("state", "string"),
                ("version", "string|null"),
                ("seconds", "number"),
                ("fingerprint", "string|null, set by image ensure"),
            ],
        ),
        line(
            Some("failed"),
            &[
                ("image", "string"),
                ("state", "string"),
                ("version", "string|null"),
            ],
        ),
    ];
    if ensure {
        lines.insert(
            1,
            line(Some("waiting"), &[("image", "string"), ("state", "string")]),
        );
        lines.push(line(
            Some("reused"),
            &[
                ("image", "string"),
                ("state", "string"),
                ("version", "string"),
                ("fingerprint", "string"),
            ],
        ));
    }
    lines
}

/// What each command prints on stdout with `--json`, by command path. The text mode of a
/// command is not described: it is for people.
#[allow(clippy::too_many_lines)] // one table, read top to bottom
pub fn outputs() -> Map<String, Value> {
    let none = || json!({"lines": []});
    let one = |l: Value| json!({"lines": [l]});
    let many = |l: Vec<Value>| json!({"lines": l});
    let lifecycle = |event: &str| one(line(Some(event), &LIFECYCLE));
    let flushing = |event: &str| {
        let mut f = LIFECYCLE.to_vec();
        f.push(("flush", FLUSH_FIELD));
        one(line(Some(event), &f))
    };
    let mut get = VM_INFO.to_vec();
    get.push(("home", HOME_FIELD));
    let mut m = Map::new();
    let mut put = |k: &str, v: Value| {
        m.insert(k.to_string(), v);
    };
    put(
        "run",
        many(vec![
            line(
                Some("ready"),
                &[
                    ("microvmId", "string"),
                    ("endpoint", "string"),
                    ("image", "string"),
                    ("logicalId", "string|null"),
                    ("home", RUN_HOME_FIELD),
                ],
            ),
            line(
                Some("started"),
                &[
                    ("microvmId", "string"),
                    ("endpoint", "string, absent when stopped while waiting"),
                    ("image", "string, absent when stopped while waiting"),
                    (
                        "logicalId",
                        "string|null, absent when stopped while waiting",
                    ),
                ],
            ),
        ]),
    );
    put("list", one(line(None, &VM_INFO)));
    put("get", one(line(None, &get)));
    put("health", one(line(None, &HEALTH)));
    put("suspend", flushing("suspend"));
    put("resume", lifecycle("resume"));
    put("terminate", flushing("terminate"));
    put(
        "exec",
        many(vec![
            line(
                Some("stdout"),
                &[
                    ("data", "string"),
                    ("lossy", "boolean, only when bytes were not UTF-8"),
                ],
            ),
            line(
                Some("stderr"),
                &[
                    ("data", "string"),
                    ("lossy", "boolean, only when bytes were not UTF-8"),
                ],
            ),
            line(
                Some("gap"),
                &[
                    ("stream", "string"),
                    ("bytes", "number"),
                    ("from", "number"),
                    ("to", "number"),
                ],
            ),
            line(Some("exit"), &EXEC_EXIT),
        ]),
    );
    put(
        "cp",
        one(line(
            Some("copied"),
            &[
                ("direction", "string: upload|download"),
                ("source", "string"),
                ("target", "string"),
                ("bytes", "number"),
                ("seconds", "number"),
                (
                    "members",
                    "number|null, archive members of a directory upload",
                ),
            ],
        )),
    );
    put(
        "sync",
        many(vec![
            line(
                Some("watching"),
                &[
                    ("source", "string"),
                    ("target", "string"),
                    ("debounce_ms", "number, with --watch only, first"),
                ],
            ),
            line(
                Some("synced"),
                &[
                    ("source", "string"),
                    ("target", "string"),
                    ("round", "number"),
                    ("trigger", "string: once|initial|change|retry"),
                    ("dry_run", "boolean"),
                    ("uploaded", "number, files sent"),
                    ("bytes", "number, file content sent"),
                    ("removed", "number, entries removed in the VM"),
                    ("unchanged", "number"),
                    (
                        "skipped",
                        "array of {path, reason}: left out as unsafe to sync",
                    ),
                    ("requests", "number, requests this round made to the VM"),
                    ("seconds", "number"),
                    (
                        "upload_paths",
                        "array of string, first 200: files, directories and links sent",
                    ),
                    ("remove_paths", "array of string, first 200"),
                    ("paths_truncated", "boolean"),
                ],
            ),
            line(
                Some("error"),
                &[
                    ("message", "string"),
                    ("retryable", "boolean, always true here"),
                    (
                        "retry_in_seconds",
                        "number, a failed --watch round tried again after this",
                    ),
                ],
            ),
            line(
                Some("stopped"),
                &[
                    ("rounds", "number"),
                    ("uploaded", "number"),
                    ("bytes", "number"),
                    ("removed", "number"),
                    ("errors", "number"),
                    ("seconds", "number"),
                ],
            ),
        ]),
    );
    put(
        "port-forward",
        many(vec![
            line(
                Some("listening"),
                &[
                    ("microvmId", "string"),
                    ("local", "string, host:port"),
                    ("port", "number, the local port chosen"),
                    ("remote", "number"),
                ],
            ),
            line(
                Some("reconnecting"),
                &[
                    ("microvmId", "string"),
                    (
                        "state",
                        "string|null, the VM's state when the connection failed",
                    ),
                    (
                        "attempt",
                        "number, failed connections since one last worked",
                    ),
                    ("message", "string"),
                ],
            ),
            line(
                Some("reconnected"),
                &[
                    ("microvmId", "string"),
                    (
                        "after",
                        "number, the failed connections before this one worked",
                    ),
                ],
            ),
            line(
                Some("stopped"),
                &[
                    ("microvmId", "string"),
                    ("reason", "string, signal or gone (the VM is terminated)"),
                ],
            ),
        ]),
    );
    put(
        "ssh",
        many(vec![
            line(
                Some("ssh-config"),
                &[
                    ("microvmId", "string"),
                    ("host", "string"),
                    ("keyDir", "string"),
                    ("config", "string, the Host block"),
                ],
            ),
            line(
                Some("revoked"),
                &[("microvmId", "string"), ("hadKey", "boolean")],
            ),
        ]),
    );
    put("plugin-manifest", none());
    put(
        "schema",
        json!({"lines": [], "note": "prints this document, pretty-printed, as one JSON value"}),
    );
    put(
        "agent run",
        many(vec![line(
            Some("agent"),
            &[
                ("microvmId", "string"),
                ("ok", "boolean"),
                ("branch", "string|null"),
                ("pushed", "boolean"),
                ("pullRequest", "string|null"),
                ("patch", "string|null"),
                ("task", "string, with --tasks"),
                ("changed", "boolean, with --tasks"),
                ("seconds", "number, with --tasks"),
                ("error", "string, with --tasks when the task could not run"),
            ],
        )]),
    );
    put("image build", many(image_build_lines(false)));
    put("image ensure", many(image_build_lines(true)));
    put(
        "image list",
        one(line(
            None,
            &[
                ("name", "string"),
                ("imageArn", "string"),
                ("state", "string"),
                ("latestActiveVersion", "string|null"),
                ("latestFailedVersion", "string|null"),
                ("createdAt", "string"),
                ("updatedAt", "string|null"),
            ],
        )),
    );
    put(
        "image get",
        many(vec![
            line(
                None,
                &[
                    ("name", "string"),
                    ("imageArn", "string"),
                    ("state", "string"),
                    ("latestActiveVersion", "string|null"),
                    ("latestFailedVersion", "string|null"),
                    ("createdAt", "string"),
                    ("updatedAt", "string|null"),
                ],
            ),
            line(
                None,
                &[
                    ("version", "string"),
                    ("buildId", "string"),
                    ("chipset", "string"),
                    ("state", "string"),
                    ("reason", "string|null"),
                    ("createdAt", "string"),
                ],
            ),
        ]),
    );
    put(
        "image versions",
        one(line(
            None,
            &[
                ("version", "string"),
                ("state", "string"),
                ("status", "string"),
                ("createdAt", "string"),
                ("reason", "string|null"),
            ],
        )),
    );
    put("image logs", one(line(Some("log"), &[("line", "string")])));
    put(
        "image init",
        one(line(Some("initialized"), &[("dockerfile", "string")])),
    );
    put(
        "skill install",
        many(vec![
            line(
                Some("installed"),
                &[
                    ("version", "string, the lbx version the skill came from"),
                    (
                        "agent",
                        "string|null: claude-code, kiro-cli or codex; null with --dir",
                    ),
                    ("scope", "string: global, project or dir"),
                    ("path", "string, the skill's folder"),
                    (
                        "replaced",
                        "boolean, true when --force replaced a copy that differed",
                    ),
                    ("files", "array of strings, every file written"),
                ],
            ),
            line(
                Some("unchanged"),
                &[
                    ("version", "string"),
                    ("agent", "string|null"),
                    ("scope", "string"),
                    ("path", "string"),
                    ("replaced", "boolean, always false"),
                    ("files", "array, always empty: the copy already matched"),
                ],
            ),
            line(
                Some("printed"),
                &[
                    ("version", "string"),
                    (
                        "files",
                        "array of {path, content} objects; with --print, nothing is written",
                    ),
                ],
            ),
        ]),
    );
    put("image retire", one(image_event("retired")));
    put("image restore", one(image_event("restored")));
    put("image delete", one(image_event("deleting")));
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn leaves(v: &Value, out: &mut Vec<String>) {
        let subs = v["commands"].as_array().unwrap();
        if subs.is_empty() {
            out.push(v["path"].as_str().unwrap().to_string());
        }
        for s in subs {
            leaves(s, out);
        }
    }

    fn doc() -> Value {
        document(&crate::Cli::command())
    }

    #[test]
    fn every_command_has_a_described_output() {
        let doc = doc();
        let mut paths = vec![];
        for c in doc["commands"].as_array().unwrap() {
            leaves(c, &mut paths);
        }
        let table = outputs();
        let missing: Vec<_> = paths.iter().filter(|p| !table.contains_key(*p)).collect();
        assert!(
            missing.is_empty(),
            "add the --json output of {missing:?} to schema::outputs()"
        );
        let unknown: Vec<_> = table.keys().filter(|k| !paths.contains(k)).collect();
        assert!(
            unknown.is_empty(),
            "schema::outputs() describes commands that do not exist: {unknown:?}"
        );
    }

    #[test]
    fn describes_flags_defaults_and_environment_from_clap() {
        let doc = doc();
        let run = doc["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "run")
            .unwrap();
        let arg = |n: &str| {
            run["arguments"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["name"] == n)
                .unwrap_or_else(|| panic!("no argument {n}"))
        };
        assert_eq!(arg("idle_timeout")["default"], "900");
        assert_eq!(arg("idle_timeout")["long"], "--idle-timeout");
        assert_eq!(arg("execution_role")["env"], "LAMBOX_EXECUTION_ROLE");
        assert_eq!(arg("egress_connector")["repeatable"], true);
        assert_eq!(arg("no_wait")["takesValue"], false);
        assert_eq!(arg("image")["kind"], "positional");
        let globals: Vec<_> = doc["globalFlags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["long"].as_str().unwrap().to_string())
            .collect();
        for g in ["--region", "--profile", "--json", "--context"] {
            assert!(globals.contains(&g.to_string()), "{globals:?}");
        }
        // Global flags are listed once, at the top.
        assert!(
            run["arguments"]
                .as_array()
                .unwrap()
                .iter()
                .all(|a| a["name"] != "json")
        );
    }

    #[test]
    fn an_argument_named_version_is_not_mistaken_for_the_version_flag() {
        let doc = doc();
        let image = doc["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "image")
            .unwrap();
        let retire = image["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "retire")
            .unwrap();
        let names: Vec<_> = retire["arguments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["name", "version"]);
    }

    #[test]
    fn hides_hidden_commands_and_help() {
        let text = doc().to_string();
        assert!(!text.contains("tcp-pipe"));
        assert!(!text.contains("\"name\":\"help\""));
    }

    #[test]
    fn exit_codes_are_the_contract_table() {
        let doc = doc();
        let codes: Vec<u64> = doc["exitCodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["code"].as_u64().unwrap())
            .collect();
        assert_eq!(codes, (0..=8).collect::<Vec<u64>>());
    }

    fn keys(v: &Value) -> Vec<String> {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    }

    fn declared(list: &[(&str, &str)]) -> Vec<String> {
        let mut k: Vec<String> = list.iter().map(|(k, _)| (*k).to_string()).collect();
        k.sort();
        k
    }

    #[test]
    fn the_error_object_matches_the_code_that_prints_it() {
        let failure = crate::contract::usage();
        assert_eq!(keys(&failure.json("m")), declared(&ERROR_FIELDS));
    }

    #[test]
    fn the_health_shape_matches_the_daemons_body() {
        let health = lambox::proto::Health {
            proto: 1,
            daemon: "d".into(),
            state: lambox::proto::DaemonState::Ready,
            resumed: false,
            features: vec![],
            app_exited: Some(0),
        };
        let printed = keys(&serde_json::to_value(health).unwrap());
        assert_eq!(printed, declared(&HEALTH));
    }

    #[test]
    fn the_exec_exit_event_matches_the_code_that_prints_it() {
        let result = lambox::proto::ExecResult {
            kind: lambox::proto::ExecResultKind::Exited,
            code: Some(0),
            signal: None,
            stdout_bytes: 0,
            stderr_bytes: 0,
            truncated: false,
        };
        let printed = keys(&crate::exec::exit_event(&result, 0));
        assert_eq!(printed, declared(&EXEC_EXIT));
    }
}
