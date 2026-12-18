# Commands

Generated from `lbx schema`. Flags marked with `*` are required. The `--json` output of each command is in `lbx schema`.

- `lbx run [IMAGE] [--payload PAYLOAD, --idle-timeout IDLE_TIMEOUT, --suspended-for SUSPENDED_FOR, --no-auto-resume, --max-duration MAX_DURATION, --egress-connector ARN, --execution-role ARN, --no-wait, --image-version VERSION, --home NAME, --home-fs FS, --home-ap AP, --home-path PATH, --home-mode HOME_MODE, --home-auto-threshold BYTES, --home-mount-path PATH, --home-state-dir PATH, --home-exclude PATTERN, --home-flush-interval SECONDS, --home-keep N]`: Start a MicroVM from an image and wait until its daemon is ready.
- `lbx list`: List MicroVMs in the region
- `lbx get ID`: Show one MicroVM, and its persistent home when a running VM has one
- `lbx health ID`: Report the daemon's health and protocol version
- `lbx suspend ID [--wait, --flush]`: Suspend a MicroVM
- `lbx resume ID [--wait]`: Resume a suspended MicroVM
- `lbx terminate ID [--flush]`: Terminate a MicroVM
- `lbx exec ID COMMAND... [--interactive, --cwd CWD, --env KEY=VALUE, --inherit-env, --user USER, --timeout TIMEOUT]`: Run a command in a MicroVM.
- `lbx cp SOURCE DESTINATION [--parents]`: Copy files or directories: `lbx cp ./src ID:/workspace` or `lbx cp ID:/out ./out`
- `lbx sync LOCAL DESTINATION [--watch, --debounce MS, --delete, --dry-run, --checksum, --exclude PATTERN, --include PATTERN, --no-gitignore, --executable PATTERN]`: Push a local directory into a VM, sending only what changed: `lbx sync ./src ID:/workspace`
- `lbx port-forward ID PORTS [--reconnect]`: Forward a port on this machine's loopback to a port inside the MicroVM
- `lbx agent run IMAGE [--agent AGENT, --task TASK, --task-file FILE, --tasks FILE, --parallel PARALLEL, --repo OWNER/NAME, --git-vendor FUNCTION, --branch BRANCH, --push, --pr, --patch FILE, --execution-role ARN*, --session-role ARN, --session-policy FILE, --egress EGRESS, --allow ENTRY, --model MODEL, --small-model SMALL_MODEL, --max-turns MAX_TURNS, --timeout TIMEOUT, --keep]`: Start a VM, run a coding agent (Claude Code, Codex or Kiro) on the task in a fenced session (with the repository cloned when --repo is given), stream what it does, then push its branch or save its changes as a patch, and terminate the VM
- `lbx image init DIR`: Write a starter Dockerfile for an lbx image into DIR
- `lbx image build DIR [--name NAME*, --build-role ARN*, --bucket BUCKET*, --prefix PREFIX, --arch ARCH, --lambox-init PATH, --no-lambox-init, --memory MEMORY, --privileged, --env KEY=VALUE, --egress-connector ARN, --base-image ARN, --base-image-version VERSION, --description DESCRIPTION, --tag KEY=VALUE, --kms-key ARN, --no-wait]`: Build DIR (a Dockerfile and its build context) into an image, or a new version of it
- `lbx image ensure DIR [--name NAME*, --build-role ARN*, --bucket BUCKET*, --prefix PREFIX, --arch ARCH, --lambox-init PATH, --no-lambox-init, --memory MEMORY, --privileged, --env KEY=VALUE, --egress-connector ARN, --base-image ARN, --base-image-version VERSION, --description DESCRIPTION, --tag KEY=VALUE, --kms-key ARN, --no-wait]`: Like build, but reuse an ACTIVE version of NAME built from the same inputs instead of building a new one
- `lbx image list [--managed]`: List the account's images, or with --managed the platform's base images
- `lbx image get NAME`: Show one image and the builds of its latest version
- `lbx image versions NAME`: List an image's versions
- `lbx image logs NAME [--since SINCE, --lines LINES, --follow]`: Print an image's build log from CloudWatch
- `lbx image retire NAME VERSION`: Mark a version INACTIVE
- `lbx image restore NAME VERSION`: Mark a version ACTIVE again
- `lbx image delete NAME [--version VERSION, --yes]`: Delete an image, or one of its versions
- `lbx skill install [--agent AGENT, --dir PATH, --global, --project, --force, --print]`: Write the lambox agent skill, embedded in this binary, into an agent's skills folder
- `lbx ssh ID [SSH_ARGS...] [--user USER, --port PORT, --config, --revoke]`: Open an SSH session in a MicroVM: a loopback-only sshd in the VM, reached through the daemon's tunnel, with a throwaway key.
- `lbx plugin-manifest`: Print the plugin manifest SAM CLI reads before it launches this binary
- `lbx schema`: Print every command, flag, exit code and `--json` output shape as one JSON document

Every command also takes --region, --profile, --json, --context.
