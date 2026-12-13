# Coding agents

`lbx agent run` starts a VM, runs a coding agent on a task in a fenced session, streams what the agent does, saves or pushes its changes, and terminates the VM.

```sh
lbx agent run my-agent-image \
  --repo OWNER/NAME --git-vendor my-github-vendor \
  --execution-role arn:aws:iam::123456789012:role/my-exec-role \
  --session-role arn:aws:iam::123456789012:role/my-agent-role \
  --allow registry.npmjs.org \
  --task "Fix the failing test in sdks/node and explain the cause"
```

## Agents

| `--agent` | Runs on | Credentials |
|---|---|---|
| `claude` (default) | Bedrock | `--session-role`. Default model `us.anthropic.claude-sonnet-4-6`. |
| `codex` | Bedrock, through Codex's built-in `amazon-bedrock-runtime` provider | `--session-role`. Default model `us.openai.gpt-6-astra`. No OpenAI login. |
| `kiro` | Kiro's own service | `KIRO_API_KEY` from your environment (a paid Kiro plan). lbx passes the key to that one command and nowhere else. |

`--model` picks another model. An agent the image lacks is installed first, which costs time on every run; bake it into the image instead.

## The image

The image needs `lambox-init`, git, and `additionalOsCapabilities: ["ALL"]` so that `lambox-init`'s root can fence sessions. Build it with `lbx image build --privileged`. [`image/probe/variants/agent`](https://github.com/bnusunny/lambox/tree/main/image/probe/variants/agent) is a Dockerfile with all three agents baked in.

## What the agent can reach

The agent runs as an unprivileged user in a session that lambox-init fences with a cgroup BPF program:

- **AWS:** `--session-role`, narrowed to Bedrock `InvokeModel` unless you give `--session-policy FILE`. The VM's execution role (`--execution-role`) must be allowed to assume it.
- **git:** a GitHub token for `--repo` only, from the `--git-vendor` Lambda function, which holds a GitHub App's key and hands out short-lived installation tokens. The execution role must be allowed to invoke it. The token is read-only unless you ask for `--push` or `--pr`. A reference vendor is in [`image/probe/github-vendor`](https://github.com/bnusunny/lambox/tree/main/image/probe/github-vendor).
- **Network:** Bedrock in the Region, github.com with `--repo`, and each `--allow` entry (a host, `*.domain`, an address or a network, optionally with `:port`). `--egress open` lifts the list. The instance metadata service is always refused.

## The result

The agent works on a new branch (`--branch`, default `lbx/agent-<id>`). At the end:

| Option | What happens to the changes |
|---|---|
| none | Saved here as a patch (`--patch FILE`); apply it with `git am`. |
| `--push` | Committed and pushed to the branch. |
| `--pr` | Pushed and opened as a pull request against the default branch, with the task and the agent's summary as its description. The GitHub App then needs the Pull requests: read and write permission. |

`--keep` leaves the VM running and prints its id. `--timeout` (default 1800 s) stops the agent, and `--max-turns` limits Claude Code's turns.

## Many tasks at once

```sh
lbx agent run my-agent-image --repo OWNER/NAME --tasks tasks.json --parallel 3
```

Each task runs in its own VM and session. Every output line is labelled `[name]`, and the run ends with a table of task, agent, result, time, and patch or branch. Every task is checked before any VM starts, and the exit status is 0 only when all of them succeed.

`tasks.json` is a JSON array. Each entry is a string, or an object with `task` and optional `name`, `branch`, `agent` and `model`:

```json
[
  "Add a test for the empty-input case in src/parse.rs",
  {"name": "docs", "task": "Document the --json flag in README.md", "agent": "codex"}
]
```

A text file with one task per line works too. The other options apply to every task, and each task gets its own branch, `lbx/agent-<name>-<id>` by default.

## Defaults from the environment

`LAMBOX_EXECUTION_ROLE`, `LAMBOX_SESSION_ROLE` and `LAMBOX_GIT_VENDOR` stand in for their flags. With `--json`, lbx prints Claude Code's own `stream-json` lines and a final `{"event":"agent", ...}`.
