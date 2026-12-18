---
name: lambox
description: Runs code in AWS Lambda MicroVMs from a laptop or an agent with the lbx CLI or the lambox SDKs. Start a VM from an image, run commands, copy or sync files, forward ports, open SSH, suspend, resume and terminate, and keep a persistent home. Use when the user wants to run, test or isolate work in a Lambda MicroVM, or mentions lbx, lambox or lambox-init.
license: Apache-2.0
compatibility: Needs the lbx CLI on PATH and AWS credentials for an account and Region where Lambda MicroVMs is available. Starting a VM costs money until it ends.
---
# lambox: drive Lambda MicroVMs with `lbx`

`lbx` starts AWS Lambda MicroVMs and works inside them. Docs: https://lambox.awsguru.dev/docs/. This skill is generated from `lbx schema` and the docs; for the exact flags of your version run `lbx COMMAND --help` or `lbx schema`.

## When to use it

- Run, test or isolate code in a fresh Linux VM in AWS, from a laptop or an agent session.
- Hand a task to a coding agent in a fenced VM (`lbx agent run`).
- Not for plain Lambda functions: lambox is for Lambda MicroVMs only.

## Rules

1. **Always pass `--json`.** stdout is one JSON object per line. A failure of `lbx` is one JSON object on the last line of stderr: `code`, `message`, `retryable`, `hint`, `exitCode`.
2. **Branch on the exit status, then on `code`.** Never parse `message`. Retry only when `retryable` is true.
3. **A VM bills until it ends.** Terminate every VM you start, also when the task failed. `lbx list --json` shows what is left. VMs end at `--max-duration` (default 3600 s).
4. **Do not retry `lbx run` blindly.** A failure after the service accepted the request can leave a VM running: `lbx list --json` first.
5. **Never print, log or copy AWS credentials.** They come from the usual AWS configuration (`AWS_PROFILE`, `AWS_REGION`, `--profile`, `--region`). Exit status 3 means they are missing or expired: stop and tell the user.
6. **Never rely on a prompt.** `lbx image delete` asks unless you pass `--yes`; do not pass it without the user's go-ahead.
7. **Ask before spending or deleting.** Starting VMs, building images and deleting images are the user's decisions unless they asked for them.

## Core workflow

```sh
lbx image ensure DIR --name NAME --build-role ARN --bucket BUCKET   # once; reuses an identical ACTIVE version
id=$(lbx run NAME --json | tail -n1 | jq -r .microvmId)             # the last line is the result
lbx cp ./src "$id:/workspace" --json                                # or lbx sync, below
lbx exec "$id" --json --inherit-env -- sh -c 'cd /workspace && make test'
lbx terminate "$id" --json                                          # always, also on failure
```

| Task | Command |
|---|---|
| Copy either way | `lbx cp ./src ID:/workspace`, `lbx cp ID:/out ./out`. `-p` creates missing parents of a file's destination. |
| Push only what changed | `lbx sync ./src ID:/workspace`. Honours `.gitignore`, but sends every other file, so run it with `--dry-run` first on a directory that may hold secrets (an untracked `.env`). `--watch` runs until killed, so start it in the background. `--delete` removes extra files in that directory only; try `--dry-run` first. |
| Run a command | `lbx exec ID -- CMD...`. Add `-i` for stdin, `--cwd`, `-e KEY=VALUE`, `--timeout SECONDS`. It starts with an empty environment: add `--inherit-env` to get the image's `PATH` and variables. |
| Forward a port | `lbx port-forward ID 0:8080` (local port 0 picks a free one; read `port` from the first line). Runs until killed. `--reconnect` rides out suspend and resume and exits 6 when the VM is gone. |
| Shell or editor | An agent has no terminal, so do not run plain `lbx ssh ID`. Run `lbx ssh ID --config`, add the `Host` block it prints to `~/.ssh/config`, then run `ssh` and `scp` yourself. Run `lbx ssh ID --revoke` before you terminate: it removes the key. |
| Pause and continue | `lbx suspend ID --wait`, `lbx resume ID --wait`. Idle VMs suspend after `--idle-timeout` (900 s) and resume on traffic. |
| Inspect | `lbx list`, `lbx get ID`, `lbx health ID`. |

`lbx exec` exits with the command's own status, so 6 can be the command's. With `--json` the last line is an `exit` event (`kind`: `exited`, `signaled`, `timeout`, `killed`; `code`; `exitCode`). Put the command after `--`.

## Exit statuses

| Status | Meaning |
|---|---|
| 0 | Success |
| 1 | Failure with no more specific code |
| 2 | The command line or a setting is wrong |
| 3 | AWS credentials missing, expired or invalid |
| 4 | Access denied |
| 5 | Throttled: wait and run it again |
| 6 | The VM, image, version or path does not exist |
| 7 | Timed out waiting for a state |
| 8 | The platform or the VM's daemon failed or could not be reached |

`exec` and `agent run` exit with the remote command's own status when it ran (124 for --timeout, 128+N for signal N, 137 when killed), which can equal a code above. With --json, `exec` ends with an `exit` event that says what the command did.

All error codes, and the `--json` shape of every command: [references/exit-codes.md](references/exit-codes.md).

## Persistent home

`lbx run --home NAME --home-fs fs-... --home-path /home/me` keeps one directory in an S3 Files file system, so it survives suspend, termination and a new VM. Add `--home-ap fsap-...` for the access point. With `--json` it prints two lines: `{"event":"started",...}` first, then the usual line with a `home` object. Read the last. If the setup fails the VM keeps running: terminate it. `lbx suspend --flush` and `lbx terminate --flush` write the home first and stop when that fails. Without an image name it uses the image `lambox-home`. Setup, layouts and limits: https://lambox.awsguru.dev/docs/guides/persistent-home.html.

## Common errors

| Symptom | Fix |
|---|---|
| Exit 3, `E_NO_CREDENTIALS` or `E_BAD_CREDENTIALS` | Stop. Ask the user to sign in or choose `--profile` and `--region`. |
| Exit 6, `E_NOT_FOUND` on `lbx run` | The image name does not exist in this Region. List with `lbx image list`. For `lambox-home`, the error prints the `lbx image ensure` command to build it. |
| `--home` setup fails, the daemon answering 404 | The image's `lambox-init` is older than the home routes. Rebuild the image on a current `lambox-base` and run again. |
| Exit 5, `E_THROTTLED` | Wait a few seconds, run it again. |
| Exit 8 | The platform or the VM's daemon failed or could not be reached. `lbx get ID` shows the state; if it is suspended, `lbx resume ID --wait`. Retry only when `retryable` is true. |
| `lbx sync --delete` fails with exit 2 | The image's `lambox-init` is older: rebuild on a newer `lambox-base`, or sync without `--delete`. |

More: [references/troubleshooting.md](references/troubleshooting.md).

## References

- [references/workflows.md](references/workflows.md): images, running tests, ports, suspend, home, ssh, a coding agent, several agent tasks, clean up.
- [references/commands.md](references/commands.md): every command with its flags (generated from `lbx schema`).
- [references/exit-codes.md](references/exit-codes.md): exit statuses, error codes and `--json` output.
- [references/sdks.md](references/sdks.md): the Rust, Python and Node.js SDKs.
- Book: https://lambox.awsguru.dev/docs/. Index for agents: https://lambox.awsguru.dev/docs/llms.txt.
