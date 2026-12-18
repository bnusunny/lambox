<!-- From https://lambox.awsguru.dev/docs/agent/lbx-agent-instructions.txt. Edit it to fit your project. -->
## Using lbx (Lambda MicroVMs CLI)

`lbx` starts AWS Lambda MicroVMs and works inside them: run commands, copy files, forward ports. Run `lbx schema` for every command, flag, exit code and output shape as JSON, and `lbx COMMAND --help` for one command. Full docs: https://lambox.awsguru.dev/docs/

### Rules

- **Always pass `--json`.** stdout is then one JSON object per line, results only. A failure of `lbx` is one JSON object on the last line of stderr: `code`, `message`, `retryable`, `hint`, `exitCode`.
- **Branch on the exit status, then on `code`.** Never parse `message`. Retry only when `retryable` is true. Do not retry a `run` blindly: `lbx list --json` first, because a failure after the service accepted the request can leave a VM running.
- **A VM bills until it ends.** Terminate every VM you start with `lbx terminate ID`, also when your task failed. `lbx list --json` shows what is left over. VMs also end at `--max-duration` (default 3600 s).
- **`lbx exec` exits with the command's own status**, so exit 6 can be the command's. With `--json`, the last line is an `exit` event: `kind` (`exited`, `signaled`, `timeout`, `killed`), `code`, and `exitCode`. Put the command after `--`. Add `-i` to send stdin.
- **Never rely on a prompt.** `lbx image delete` asks unless you pass `--yes`.
- **`lbx port-forward` runs until killed.** Start it in the background with local port 0 (`lbx port-forward ID 0:8080`) and read `port` from its first line, `{"event":"listening",...}`. Add `--reconnect` to have it exit with status 6 when the VM is terminated, and to get `reconnecting` events while a connection fails.
- **`lbx sync LOCAL ID:/dir` pushes only what changed**, one manifest request and one upload per round. Use it instead of `lbx cp` when you edit and re-run. `--watch` runs until killed: start it in the background and read its `synced` events. `--delete` removes extra files in the VM's directory only; try `--dry-run` first.
- **`lbx run --home` prints two lines with `--json`**: `{"event":"started",...}` before the home is set up, then the usual line with a `home` object. Read the last line. If the setup fails the VM keeps running: terminate it. `lbx suspend --flush` and `lbx terminate --flush` write the home first and stop when that fails.
- **Credentials come from the usual AWS configuration** (`AWS_PROFILE`, `AWS_REGION`, `--profile`, `--region`). Exit status 3 means they are missing or expired: stop and tell the user, do not guess.

### A typical session

```sh
id=$(lbx run IMAGE --json | jq -r .microvmId)
lbx cp ./src "$id:/workspace" --json
lbx exec "$id" --json -- sh -c 'cd /workspace && make test'
lbx terminate "$id" --json
```

### Exit statuses

<!-- exit-codes -->

### Commands

Flags marked with `*` are required. The `--json` output of each command is in `lbx schema`.

<!-- commands -->
