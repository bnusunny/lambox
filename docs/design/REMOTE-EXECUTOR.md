# Remote executor: the agent runs outside, the MicroVM runs its tools

Status: sketch, 2026-12-10. Option 1 of the coding-agent options. Nothing here is built or measured.

Related: `CREDENTIAL-BROKER.md` (the agent runs inside the VM) and `VIRTUAL-FUNCTIONS.md` (code mode).

## 1. Idea

The agent's loop, the model and the model's credentials stay where they are now: on a laptop, in CI, or with the vendor. The VM is the agent's hands. Its shell commands, file reads and writes, and test runs happen in the VM, and only their results go back.

That gives the strongest separation of the three options:
- nothing secret has to be in the VM: no model key, no execution role (or a minimal one), and no git token unless the agent pushes from the VM;
- the VM is disposable: a bad command damages only the VM;
- the VM's egress can be narrow (a VPC connector, or the session BPF policy), because the model calls do not come from it.

lbx already provides the execution layer:
- exec with output that survives reconnects and suspends;
- atomic file writes, stat, tar up and down;
- port forwarding to a dev server in the VM;
- run, suspend, resume and terminate.

What is missing is the piece that connects an agent's tools to it.

## 2. Three shapes

### 2.1 The vendor's own remote mode

Some harnesses already split the loop from the execution:
- Claude Managed Agents, with self-hosted sandboxes;
- the OpenAI Agents API, with the VM running `codex exec-server`;
- Cursor, with self-hosted machines.

AWS's MicroVMs integration guides cover all three. Each puts the vendor's agent in the image and starts it from the `/run` hook with a secret ARN in the payload.

lambox's part here is the launcher: run a VM from the right image, pass the payload, suspend between turns, resume on the next one, move files in and out, terminate at the end. The SDKs do all of that today. What remains is a small helper per vendor that turns the vendor's webhook or session events into those calls. AWS's guides describe the sequence for each vendor.

### 2.2 An MCP server backed by a VM: `lbx mcp`

For agents that run locally and speak MCP (Claude Code, Codex CLI and Kiro CLI all do): `lbx mcp`, a mode of the CLI, serves MCP over stdio. Its tools act in one VM:

| Tool | Does, in the VM | lbx call |
|---|---|---|
| `run_command` | run a command in the workspace, stream its output, return status and output | exec start and follow |
| `read_file` | read a file, or a line range | `GET /v1/fs/file` |
| `write_file` | write a whole file atomically | `PUT /v1/fs/file` |
| `edit_file` | replace one exact string; refuse if it is not found exactly once, or if the file changed since it was read | read, check, write |
| `list_files`, `search` | `ls`, `find`, `rg` in the VM | exec |
| `forward_port` | make a dev server in the VM reachable on 127.0.0.1 here | port forward |

- The agent is told to use these tools and not its built-in ones. For Claude Code that means allowing only `mcp__lambox__*` and disallowing its built-in Bash, Read, Write and Edit tools. The equivalent switch must be found for Codex and Kiro (open point 2). Without it, the agent's built-in tools would act on the host.
- `lbx mcp --microvm ID` attaches to a running VM. `lbx mcp --image IMAGE` starts one on the first tool call, and terminates it when the agent exits. Idle suspend is the platform's idle policy, and the next tool call resumes the VM.
- The server holds only what lbx already needs: the user's AWS credentials, to mint the daemon's port-scoped token. Tool calls run in the VM as root, or as a session uid once sessions exist (`CREDENTIAL-BROKER.md` §5). The VM holds no secret either way.
- Output: long command output is cut to a budget, with the full output kept in the VM at a path the tool returns, so the agent can read it with `read_file`.

### 2.3 Remote shell under a local agent

Make the agent's own shell remote: point its Bash tool at a wrapper that runs `lbx exec`, and sync the workspace both ways.

This is rejected for now. File sync both ways is hard to get right, every agent spawns its shell differently, and the agent's file tools would still read local copies.

## 3. Comparison

| | Vendor remote mode (2.1) | `lbx mcp` (2.2) | Agent inside, broker (`CREDENTIAL-BROKER.md`) |
|---|---|---|---|
| Model credentials | with the vendor | on the host | in the VM, short-lived (Bedrock) |
| Secrets in the VM | the vendor's executor key | none | session credentials |
| Works unattended | yes | while the host agent runs | yes |
| Agents | the vendor's own | any MCP-capable agent whose built-in tools can be turned off | any, unchanged |
| Latency per tool call | the vendor's | one daemon round trip per call (not measured) | none (local) |
| Work for lbx | a launcher per vendor | an MCP server | the broker, sessions, egress |

## 4. Git and results

- The repository lives in the VM: cloned at start by a `run_command`, or uploaded with tar.
- Results come back as a patch (`git diff` through `run_command`), a git bundle downloaded with `read_file`, or a push from the VM. A push needs a git credential in the VM; that is the broker's git helper (`CREDENTIAL-BROKER.md` §4.2), the one secret this option would add.

## 5. Open points

1. The latency of one tool call through the platform endpoint, warm and after a resume. Measure it with `lbx exec` in a loop before building.
2. How to turn off built-in tools in Codex CLI and Kiro CLI so that only the MCP tools act.
3. Interactive programs (editors, prompts) through `run_command`: refuse them, or give the tool a PTY (the protocol has none in v0).
4. Whether `edit_file` should be the daemon's job (a new route with a compare-and-swap on the file's hash), so an edit is one round trip.
5. How many VMs one MCP server should manage: one per agent session is the simple answer.

## 6. Plan

1. Measure tool-call latency (open point 1).
2. `lbx mcp` with `run_command`, `read_file`, `write_file`, `edit_file` and `search`, attached to a running VM.
3. A live test with Claude Code: allow only the `lbx` tools, give it a task in a repository in the VM, and check that nothing ran on the host.
4. `--image` mode with start, idle suspend and terminate.
5. The vendor launchers (2.1), starting with whichever vendor a user needs first.
