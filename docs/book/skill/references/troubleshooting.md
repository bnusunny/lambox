# Troubleshooting

Branch on the exit status, then on `code` in the error object. The full tables are in [exit-codes.md](exit-codes.md).

## `lbx` fails before it reaches the VM

- **Exit 3** (`E_NO_CREDENTIALS`, `E_BAD_CREDENTIALS`): AWS credentials are missing, expired or invalid. Do not guess a profile and do not read credential files. Tell the user, who signs in or names `--profile` and `--region`.
- **Exit 4** (`E_ACCESS_DENIED`): the credentials lack a permission. The message names the action. Ask the user.
- **Exit 2** (`E_USAGE`): a flag or setting is wrong. Run `lbx COMMAND --help`.
- **Exit 5** (`E_THROTTLED`): wait a few seconds and run it again.
- **Exit 6** (`E_NOT_FOUND`) from `lbx run`: the image does not exist in this account and Region. `lbx image list` shows what does. From `lbx cp`: a local or VM path is missing.

## `lbx run`

- A failure after the service accepted the request can leave a VM running. `lbx list --json` before running again.
- `--home` without an image name starts the image `lambox-home`. If it does not exist, the error prints the `lbx image ensure` command that builds it.
- `--home` fails after the VM started: the VM keeps running. Its id was printed first (the `started` line). Terminate it or fix the cause and set the home up again with a new `lbx run`.
- An image built from an older `lambox-base` has a `lambox-init` without newer routes. Symptoms: a persistent home setup fails with a 404 from the daemon, `lbx sync --delete` says the daemon is older. Rebuild the image on a current `lambox-base`.

## Inside a VM

- `lbx exec` exit statuses are the command's own: 124 after `--timeout`, 128 plus the signal number after a signal, 137 when the daemon killed it. Use the `exit` event with `--json` to tell a command's 6 from `lbx`'s 6.
- Output arrives as events. A `gap` event means the daemon dropped output the client was too slow to read.
- `lbx port-forward` ends with exit 6 under `--reconnect` when the VM was terminated.

## Things never to do

- Do not print or log AWS credentials, the SSH key under `~/.lambox/ssh/`, or an execution role's session credentials.
- Do not leave VMs running. They bill until they end.
- Do not pass `--yes` to `lbx image delete` or `--delete` to `lbx sync` without the user's go-ahead.
- Do not run `lbx agent run --egress open` unless the user asked for it.
