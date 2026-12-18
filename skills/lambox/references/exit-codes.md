# Exit codes and errors

`lbx` reports a failure the same way on every command, so a script or a coding agent can tell what went wrong and whether to try again.

## Exit codes

| Code | Meaning | Error `code` values |
|---|---|---|
| 0 | Success | |
| 1 | Failure with no more specific code | `E_AWS`, `E_INVALID`, `E_IO`, `E_PROTOCOL`, and the daemon's `E_BAD_REQUEST`, `E_EXEC_CONFLICT`, `E_EXEC_START`, `E_EXEC_EVICTED`, `E_FS_LIMIT`, `E_FS_INVALID`, `E_SESSION_CONFLICT`, `E_SESSION_UNFENCED`, `E_HOME_CONFLICT` |
| 2 | Usage: the command line or a setting is wrong | `E_USAGE` |
| 3 | AWS credentials missing, expired or invalid | `E_NO_CREDENTIALS`, `E_BAD_CREDENTIALS` |
| 4 | Access denied | `E_ACCESS_DENIED`, `E_FORBIDDEN_PEER`, `E_FS_DENIED`, `E_TCP_PORT_DENIED`, and an `E_HTTP` of 401 or 403 |
| 5 | Throttled: wait, then run it again | `E_THROTTLED`, `E_EXEC_LIMIT`, `E_TCP_LIMIT`, and an `E_HTTP` of 429 |
| 6 | Not found: the VM, image, version or path does not exist | `E_NOT_FOUND`, `E_FS_NOT_FOUND`, `E_EXEC_NOT_FOUND`, `E_SESSION_NOT_FOUND`, and an `E_HTTP` of 404 |
| 7 | Timed out waiting for a state | `E_TIMEOUT` |
| 8 | The platform or the VM's daemon failed, or could not be reached | `E_PLATFORM`, `E_TRANSPORT`, `E_NOT_READY`, `E_TCP_CONNECT`, `E_FS_IO`, `E_HOME_FAILED`, `E_INTERNAL`, and an `E_HTTP` of 500 to 599 |

`E_NOT_FOUND` is also what `lbx run` reports for an image name that does not exist, and `lbx cp` for a missing local or VM path.

### The remote command's status

`lbx exec` and `lbx agent run` exit with the status of what they ran, as before:

- the command's own exit status;
- 128 plus the signal number when a signal ended it;
- 124 when `--timeout` stopped it;
- 137 when the daemon killed it.

These share numbers with the table. A command that exits 6 makes `lbx exec` exit 6. To tell the two apart, use `--json`: when `lbx` itself fails, stderr holds an error object (below), and when the command ran, stdout ends with an `exit` event that has `kind` and `code` ([`exec`](#json-output)).

## The error object

With `--json` (or `LAMBOX_OUTPUT_MODE=json` or `SAM_OUTPUT_MODE=json`), a failure is one JSON object on **stderr**. stdout stays for results, so a script can read stdout as JSON lines and branch on the exit status. The error object is the last line of stderr. Progress messages may come before it.

```json
{"event":"error","code":"E_THROTTLED","message":"ThrottlingException: Rate exceeded","retryable":true,"hint":"The service is limiting requests. Wait a few seconds and run the command again.","exitCode":5}
```

| Field | Type | Meaning |
|---|---|---|
| `event` | string | Always `"error"`. |
| `code` | string | A stable name for the failure, from the table above. |
| `message` | string | What the service or `lbx` said. Do not parse it. |
| `retryable` | boolean | Whether running the same command again may succeed. It is the Rust SDK's `Error::retryable()`: for a daemon error, the daemon's own flag; for HTTP, 429 and 502 to 504; for a connection failure, true; for an AWS error, true for throttling and service failures only. |
| `hint` | string or null | What to do next, when `lbx` knows. |
| `exitCode` | number | The exit status of this process. |

A command line that clap rejects (an unknown flag, a missing argument) gets the same object with `E_USAGE` and exit status 2, when `--json` appears before any `--` or the environment asks for JSON. Without `--json`, errors are text on stderr: `lbx: <message>`, then `lbx: hint: <hint>` when there is one.

Retrying `retryable` errors is safe for reads. For `lbx run`, a failure after the service accepted the request may leave a VM running; list VMs before running it again.

## JSON output

`--json` works on every command. Each line on stdout is one JSON object. Shapes that existed before 0.2.0 did not change.

| Command | stdout with `--json` |
|---|---|
| `run` | `{"event":"ready"\|"started","microvmId","endpoint","image","logicalId"}`. With `--home` there are two lines: first `{"event":"started","microvmId"}`, printed before the home is set up, then the line above with a `home` object (the daemon's home info). |
| `list`, `get` | one object per VM: `microvmId`, `state`, `endpoint`, `imageArn`, `imageVersion`, `startedAt`, `stateReason`, `executionRoleArn`. `get` adds `home` when the running VM has a persistent home. |
| `health` | the daemon's health object |
| `suspend`, `resume` | `{"event":"suspend"\|"resume","microvmId","waited","state"}`. `state` is the state `--wait` ended in, and `null` without `--wait`. With `suspend --flush`, a `flush` object (the generation written) is added. |
| `terminate` | `{"event":"terminate","microvmId","waited":false,"state":null}`, plus a `flush` object with `--flush` |
| `exec` | events, see below |
| `cp` | `{"event":"copied","direction":"upload"\|"download","source","target","bytes","seconds","members"}`. `members` is the number of archive members for a directory upload, else `null`. `target` is the path the data landed at. |
| `port-forward` | first line `{"event":"listening","microvmId","local":"127.0.0.1:PORT","port","remote"}`. `port` is the one chosen when you asked for 0. Nothing follows, unless `--reconnect` is given: then `{"event":"reconnecting","microvmId","state","attempt","message"}` after a failed connection, `{"event":"reconnected","microvmId","after"}` after the next one that works, and `{"event":"stopped","microvmId","reason":"signal"\|"gone"}` last. `gone` means the VM is terminated; the exit status is then 6. |
| `agent run` | as before: `{"event":"agent", ...}` |
| `image build` | as before: `{"event":...}` lines |
| `image list`, `get`, `versions` | as before |
| `image init` | `{"event":"initialized","dockerfile"}` |
| `skill install` | `{"event":"installed"\|"unchanged"\|"printed","version",...}`: for `installed` and `unchanged`, `agent`, `scope`, `path`, `replaced` and `files`; for `printed`, `files` as `{path, content}` objects. A copy that differs without `--force` is an error (exit 1, `E_INVALID`); a `--dir` with `..` is exit 2. |
| `image retire`, `restore` | `{"event":"retired"\|"restored","image","version"}` |
| `image delete` | `{"event":"deleting","image","version"}`. Declining the question is an error (exit 1, `E_INVALID`, message `not deleted`). |
| `image logs` | `{"event":"log","line"}` per line |
| `ssh --config` | `{"event":"ssh-config","microvmId","host","keyDir","config"}`. `config` is the `Host` block as text. |
| `ssh --revoke` | `{"event":"revoked","microvmId","hadKey"}` |
| `ssh` (a session), `tcp-pipe` | not JSON: they carry a terminal or raw bytes. `--json` only changes how their failures are reported. |

### `exec`

With `--json`, the command's output does not go to stdout and stderr as raw bytes. It arrives as events, so the stream stays valid JSON:

```json
{"event":"stdout","data":"hello\n"}
{"event":"stderr","data":"warning\n"}
{"event":"gap","stream":"stdout","bytes":4096,"from":1048576,"to":1052672}
{"event":"exit","kind":"exited","code":3,"signal":null,"stdoutBytes":6,"stderrBytes":8,"truncated":false,"exitCode":3}
```

- `stdout` and `stderr` carry text in `data`. Bytes that are not valid UTF-8 become U+FFFD and the event also has `"lossy":true`. For exact bytes, use `lbx cp` or redirect inside the VM.
- `gap` says the daemon dropped output that the client was too slow to read.
- `exit` is always last. `kind` is `exited`, `signaled`, `timeout` or `killed`; `code` and `signal` are the daemon's; `exitCode` is the status `lbx` exits with.
