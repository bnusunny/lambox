# Environment variables

## lbx

| Variable | Stands in for | Meaning |
|---|---|---|
| `AWS_PROFILE`, `AWS_REGION` and the rest of the AWS configuration | `--profile`, `--region` | Credentials and Region, read the usual way. |
| `LAMBOX_OUTPUT_MODE=json` | `--json` | Machine-readable output. |
| `LAMBOX_CONTEXT_FILE` | `--context` | A SAM CLI plugin context file. |
| `LAMBOX_BUILD_ROLE` | `image build --build-role` | The role the platform builds images with. |
| `LAMBOX_IMAGE_BUCKET` | `image build --bucket` | The bucket for build contexts. |
| `LAMBOX_INIT_BIN` | `image build --lambox-init` | The `lambox-init` binary to add to a build context. |
| `LAMBOX_EXECUTION_ROLE` | `run --execution-role`, `agent run --execution-role` | The VM's execution role. |
| `LAMBOX_SESSION_ROLE` | `agent run --session-role` | The role the agent's AWS calls use. |
| `LAMBOX_GIT_VENDOR` | `agent run --git-vendor` | The GitHub token vendor function. |
| `KIRO_API_KEY` | | The key for `agent run --agent kiro`. |

When SAM CLI launches lbx as a plugin it sets `SAM_CONTEXT_FILE`, `SAM_OUTPUT_MODE`, `SAM_PLUGIN_API` and related variables; see [SAM CLI plugin](../guides/sam-plugin.md).

## The installer

| Variable | Default | Meaning |
|---|---|---|
| `LAMBOX_VERSION` | the latest release | The release to install, for example `v0.1.0`. |
| `LAMBOX_INSTALL_DIR` | `~/.local/bin` | Where to install `lbx`. |
| `LAMBOX_BASE_URL` | the GitHub release | Where to download from, for a mirror or a local test. |

## lambox-init

Set these in the image (`ENV` in the Dockerfile, or `image build --env`). lambox-init removes every `LAMBOX_INIT_*` variable from the app's environment.

| Variable | Default | Meaning |
|---|---|---|
| `LAMBOX_INIT_PORT` | `9100` | The port lambox-init serves hooks and clients on. |
| `LAMBOX_INIT_BIND` | `127.0.0.1` | The address it listens on. The platform's proxy reaches it on loopback. |
| `LAMBOX_INIT_APP_HOOK_PORT` | unset | The port your app serves its own lifecycle hooks on. Set it to have hooks forwarded. |
| `LAMBOX_INIT_READY_TCP_PORT` | unset | A port the app accepts connections on once it is ready. |
| `LAMBOX_INIT_READY_MODE` | `auto` | How readiness is decided: `hook` (the app's own `/ready`), `tcp` (the ready port accepts), `all` (both), `none` (once the app has started), or `auto` (`hook` with an app hook port, else `tcp` with a ready port, else `none`). |
| `LAMBOX_INIT_ON_CHILD_EXIT` | `exit` | `exit` ends lambox-init, and so the VM, with the app's status; `keep` keeps serving and reports the app's exit in health. |
| `LAMBOX_INIT_HOOK_TIMEOUT_SEC` | `50` | Time allowed for the app to answer a forwarded hook. Keep it under the platform's 60 s. |
| `LAMBOX_INIT_DEFAULT_USER` | lambox-init's user (root) | The user commands run as when they name none. |
| `LAMBOX_INIT_EXEC_MAX` | `16` | Commands running at once. |
| `LAMBOX_INIT_EXEC_RING_BYTES` | `8388608` | Output kept per command and stream, for reconnects. |
| `LAMBOX_INIT_TCP_MAX_TUNNELS` | `64` | TCP tunnels open at once. |
| `LAMBOX_INIT_TCP_ALLOWED_PORTS` | unset (every port) | The guest ports TCP tunnels (`port-forward`, `ssh`, the SDKs' `forward`) may reach: ports and inclusive ranges separated by commas, such as `8081,9000-9010`. Any other port is refused with 403 `E_TCP_PORT_DENIED`. A malformed value stops lambox-init at start with status 2. The daemon's own ports (`LAMBOX_INIT_PORT`, `LAMBOX_INIT_CREDS_PORT`) are always refused. `lbx ssh` needs `2222` in the list. |
| `LAMBOX_INIT_FS_MAX_MEMBERS` | `1000000` | Most entries in one tar transfer. |
| `LAMBOX_INIT_FS_MAX_BYTES` | `8589934592` | Most file bytes in one transfer. |
| `LAMBOX_INIT_CREDS_PORT` | `9180` | The loopback port of sessions' AWS credentials endpoint. |
