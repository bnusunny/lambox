# For coding agents: schema, instructions and llms.txt

Four things help a coding agent use `lbx` without guessing: a machine-readable description of the command line, a snippet for your repository's agent instructions, an [agent skill](agent-skill.md), and an `llms.txt` index of these docs.

## `lbx schema`

`lbx schema` prints one JSON document that describes the whole command line:

```sh
lbx schema | jq -r '.commands[].path'
lbx schema | jq '.commands[] | select(.path == "exec")'
lbx schema | jq '.exitCodes'
```

| Key | Content |
|---|---|
| `schemaVersion` | The layout of this document. It changes only when the layout does. |
| `globalFlags` | Flags every command takes (`--region`, `--profile`, `--json`, `--context`). |
| `commands` | A tree. Each command has `path`, `summary`, `arguments` and `commands`. A command without subcommands also has `output`. |
| `commands[].arguments[]` | `name`, `kind` (`positional` or `flag`), `long`, `short`, `takesValue`, `valueName`, `required`, `repeatable`, `default`, `env` (the environment variable that sets it), `choices`, `help`. |
| `commands[].output` | What the command prints on stdout with `--json`: `lines`, each with the `event` name (or null) and its `fields` with their types. |
| `errorObject` | The object printed on stderr when `lbx` fails with `--json`. |
| `exitCodes` | Every exit status of `lbx`, with its meaning. See [Exit codes and errors](../reference/exit-codes.md). |

The arguments, defaults and environment variables are read from the same definitions that parse the command line, and the exit statuses from `EXIT_TABLE` in `crates/lbx/src/contract.rs`, next to the constants that choose them. A flag or default cannot differ from what `lbx` parses. The `--json` output shapes are written by hand next to them. A test fails when a command has no entry, and for the error object, the `exec` exit event and `health` it compares the keys with the code that prints them. For the other shapes, [Exit codes and errors](../reference/exit-codes.md) and the code are the authority.

The checked-in copy is [`lbx-schema.json`](../lbx-schema.json). CI fails when it differs from `lbx schema`.

## Instructions for your agent

[`agent/lbx-agent-instructions.txt`](../agent/lbx-agent-instructions.txt) is a section to paste into the `AGENTS.md` (or `CLAUDE.md`, or your agent's equivalent) of a repository where an agent should use `lbx`. It tells the agent to pass `--json`, branch on exit statuses, retry only what is `retryable`, and always terminate the VMs it starts, and it lists the commands and exit statuses. It is generated from `lbx schema`, so the lists match your version of this documentation.

```sh
curl -sSfL https://lambox.awsguru.dev/docs/agent/lbx-agent-instructions.txt >> AGENTS.md
```

It is Markdown with a `.txt` extension, because mdBook only publishes non-Markdown files as they are. The file is about 60 lines. Edit your copy to fit your project, for example to name the image your agent should use. This is what it contains:

````markdown
{{#include ../agent/lbx-agent-instructions.txt}}
````

The `AGENTS.md` at the root of the lambox repository is for people working on lambox itself, not for users of `lbx`.

## The agent skill

[`skills/lambox`](https://github.com/bnusunny/lambox/tree/main/skills/lambox) is the same guidance as an Agent Skills directory that Claude Code, Kiro and Codex load on demand. Install it with one line, given in [An agent skill for lbx](agent-skill.md#install).

## `llms.txt`

This site publishes [`llms.txt`](../llms.txt), an index of the pages with a one-line description each, and [`llms-full.txt`](../llms-full.txt), all the pages in one file. An agent that is given the site address can read these instead of crawling.

## Keeping them current

`lbx-schema.json`, the instructions, the skill in `skills/lambox`, `llms.txt` and `llms-full.txt` are generated; do not edit them by hand.

```sh
python3 docs/book/agent_files.py          # regenerate
python3 docs/book/agent_files.py --check  # what CI runs, as part of `make check`
```

Run `python3 docs/book/cli_reference.py` first when you changed a flag: `llms-full.txt` includes the CLI reference page. The prose of the instructions is in `docs/book/agent-instructions.template.md`. When you add a command that prints `--json`, add its output to `outputs()` in `crates/lbx/src/schema.rs`.
