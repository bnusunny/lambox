# lmv-init wire protocol, draft v0

Status: draft for review, 2026-12-09. Nothing here is implemented or tested against the service. Assumption: no native platform exec or file API soon, so this daemon is the plan.
Context: `research/microvm-cli-sdk-gap/README.md` §8 and §9. Originally framed as a fallback, now the plan (see README §15).

Items marked **UNVERIFIED** need a live test before the design is fixed.

## 1. Goals and non-goals

Goals
- Give `lmv exec|cp|port-forward|tunnel` (and `sam microvm ...` when launched by SAM CLI) a transport on a MicroVM image that has no platform exec or file API.
- Work through the platform's authenticated endpoint (HTTPS and WebSocket on a port-scoped token), with no extra network setup.
- Be debuggable with `curl` and `websocat`.
- Survive a dropped connection, a suspend/resume and a token refresh without losing an exec or its output.

Non-goals
- Not an isolation boundary. The daemon runs as root next to the workload.
- Not a credential rotation channel.
- No multi-VM scheduling, no orchestration, no UDP.
- The interactive shell stays on the platform shell endpoint (decided in §8). This protocol does not carry a PTY in v0.

## 2. Transport

Two layers of authentication, both required:

1. Platform: `X-aws-proxy-auth` (or the `lambda-microvms.authentication.<jwe>` WebSocket subprotocol) and `X-aws-proxy-port`, from `CreateMicrovmAuthToken` scoped to the daemon port only. Lifetime is at most 60 minutes, so clients must refresh it without losing session state.
2. Daemon: `Authorization: Bearer <token>` on every request except `GET /v1/health`.

Plain HTTP/1.1 with JSON bodies for control. WebSocket (binary frames) for streams. Listening port: configurable by image environment variable, default **9100** (not 8080, so it never shares a port with the app). The image declares the port; the CLI reads it from the image or `samconfig`.

Rejected: gRPC over HTTP/2. The platform documents gRPC support, but nobody here has run gRPC trailers and bidirectional streams through the ingress proxy (UNVERIFIED), it adds a protoc/codegen dependency, and `curl`-level debugging is lost. Revisit only if HTTP+WS flow control proves inadequate.

**UNVERIFIED T1:** the ingress proxy forwards `Authorization` on a WebSocket upgrade. If not, the daemon token moves into a second subprotocol, `lmv.token.<t>`.

## 3. Bootstrap and authentication

The platform delivers the `/run` hook as `POST /aws/lambda-microvms/runtime/v1/run` with body `{"runHookPayload": "<string>"}`. Decode both layers. The payload limit is 4096 bytes (measured by a third party, UNVERIFIED by us).

Payload (JSON string, max 1 KiB in v0):

```json
{"v":1,"token_sha256":"<hex>","limits":{"exec_max":16}}
```

- The CLI generates a random 256-bit token and sends only its **SHA-256**. The token itself never goes into `RunMicrovm`, so a leaked or logged payload does not grant control. UNVERIFIED T2: whether `runHookPayload` appears in CloudTrail or `GetMicrovm` output. Hashing makes either harmless.
- The daemon stores the hash in memory only. Requests are authorized by hashing the presented token and comparing in constant time.
- Bootstrap is one-shot. An identical replay returns 200. A different hash returns 409 and changes nothing. Replays must be idempotent because a failed `/run` hook can get the VM terminated.
- Before bootstrap, every route except `/v1/health` and the hook routes returns 503 `E_NOT_READY` (retryable). After it, a missing or bad token returns 401 `E_UNAUTHORIZED`. Unknown routes return 404.
- The `/resume`, `/suspend` and `/terminate` hooks return 200 and do nothing in v0, except that `/resume` sets a flag the next health response reports so clients know to revalidate.

Hook routes are reachable from inside the guest over loopback. Source-address filtering cannot protect them. Only the first valid `/run` counts.

## 4. Versioning

- `GET /v1/health` (unauthenticated) returns `{"proto":1,"daemon":"0.1.0","state":"waiting|ready","resumed":false,"features":["exec","fs","tcp"]}`. It exposes no secrets. When the app has exited and the daemon keeps running (`LMV_INIT_ON_CHILD_EXIT=keep`), it adds `"app_exited": <status>` (the code, or 128 plus the signal).
- `GET /v1/ping` (authenticated) returns `{"ok":true}`. Clients use it to check the token after a start or a resume.
- Every authorized request carries `X-Lmv-Proto: 1`. The daemon returns 426 with the supported range if it does not speak that major version.
- Within a major version, only additive changes: new optional fields, new routes, new feature names. The CLI ignores unknown response fields and the daemon ignores unknown request fields except where a route says otherwise.
- The CLI states the range it accepts and prints an upgrade message naming the image rebuild step when a daemon is too old.

## 5. Errors

Every non-2xx response on `/v1/*` has this JSON body:

```json
{"code":"E_EXEC_NOT_FOUND","message":"no exec with that id","retryable":false}
```

Codes are stable strings. HTTP status classes: 400 invalid request, 401 bad token, 404 not found, 409 conflict, 413 too large, 429 over a limit, 503 not ready. `retryable` tells the client whether the same request may be repeated unchanged.

## 6. Exec

### Start
`POST /v1/exec`

```json
{
  "id": "01JX...ULID",
  "argv": ["/bin/sh","-c","make test"],
  "cwd": "/workspace",
  "env": {"K":"V"},
  "inherit_image_env": false,
  "user": "app",
  "group": null,
  "stdin": false,
  "timeout_sec": 300,
  "kill_grace_sec": 5
}
```

- `id` is client-chosen. Same `id` with an identical request returns the existing exec (200). Same `id` with a different request returns 409. This makes a retry after an uncertain start safe.
- `argv` is explicit. The CLI wraps a shell string itself. The daemon never invokes a shell on its own.
- The child starts in a new process group with an **empty environment** plus `env` (and the image `ENV` snapshot when `inherit_image_env` is true). The daemon token is never in any child environment. For a named user, `HOME`, `USER` and `LOGNAME` come from `/etc/passwd`. A user with no passwd row is refused rather than falling back to root. `user` and `group` take a name or a numeric id that has a row. Switching user drops the supplementary groups. When the resulting environment has no `PATH`, the daemon sets `/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`, and a bare program name in `argv[0]` is resolved with the exec's `PATH`, not the daemon's.
- `cwd` must be an existing directory. Without it the exec starts in the user's home if that exists, else `/`.
- A start that fails (no such program, directory, user or group, or the daemon is not root and is asked to switch user) returns 400 `E_EXEC_START` and records nothing, so the same `id` can be used again. A malformed request or `id` returns 400 `E_BAD_REQUEST`. `id` is 1 to 128 characters of `A-Z a-z 0-9 - _ .`.
- While the VM is suspending, a start returns 503 `E_NOT_READY` (retryable).
- Without `user`, the daemon runs the exec as the image's configured default user (`LMV_INIT_DEFAULT_USER`), and as root only if the image sets none. The default is recorded at image build time in a root-owned file.
- `timeout_sec` is enforced by the daemon, so a client disconnect does not leave an unbounded process.
- Response 201: `{"id":"...","state":"running","started_at":"..."}`.

### Observe
`GET /v1/exec/{id}` returns state and a result when finished:

```json
{"id":"...","state":"running|exited|failed",
 "result":{"kind":"exited|signaled|timeout|killed","code":0,"signal":null,"stdout_bytes":123,"stderr_bytes":0,"truncated":false}}
```

### Stream
`GET /v1/exec/{id}/stream?stdout=<offset>&stderr=<offset>` upgrades to WebSocket. Frames are binary: 1 byte channel, then payload.

| Channel | Direction | Payload |
|---|---|---|
| 0x01 | daemon to client | stdout bytes, in order |
| 0x02 | daemon to client | stderr bytes, in order |
| 0x03 | daemon to client | JSON event: `{"event":"exit","result":{...}}` or `{"event":"gap","channel":1,"from":N,"to":M}` |
| 0x04 | client to daemon | stdin bytes |
| 0x05 | client to daemon | JSON control: `{"op":"stdin_close"}`, `{"op":"signal","sig":"TERM"}` |

- Output is buffered in a per-exec ring (default 8 MiB per channel, a daemon option). A reconnecting client passes the last byte offset it consumed on each channel. If the ring has overwritten that offset, the daemon sends a `gap` event first. Output past the ring is reported as truncated, never silently dropped.
- Offsets count bytes since exec start, per channel.
- The stream ends after the `exit` event, then close 1000.
- The CLI forwards the remote exit code. A signaled exit maps to `128 + signal`. A timeout maps to 124 and a daemon-side kill to 137, documented, not inferred from the signal.

### Ack and retention
`POST /v1/exec/{id}/ack` releases the buffers and returns 204. Acking a running exec returns 409 `E_EXEC_CONFLICT`. Un-acked finished execs are kept for a retention window (default 10 minutes, at most 64 execs), then evicted, oldest first. `GET` on an evicted id returns 404 `E_EXEC_EVICTED`, and on an acked or unknown id 404 `E_EXEC_NOT_FOUND`.

### Control
- `POST /v1/exec/{id}/signal` `{"sig":"TERM"}` signals the process group and returns the exec's info. Accepted names: `HUP INT QUIT KILL USR1 USR2 TERM CONT STOP WINCH`, with or without `SIG`. A finished exec returns 409 `E_EXEC_CONFLICT`, because its process group id may have been reused.
- `POST /v1/exec/{id}/kill` sends TERM, waits `kill_grace_sec` (default 5), then KILL, and returns 202. The result kind is `killed`, and `signal` names the signal that ended it. The timeout does the same with kind `timeout`.
- After the process exits, the daemon waits up to 2 s for its stdout and stderr to close before it records the result. A background child that keeps a pipe open loses output written after that.
- `GET /v1/exec` returns `{"execs":[...]}`: each entry is the exec's info plus its `argv`.
- Admission: at most `exec_max` running execs (default 16). Beyond that, 429 `E_EXEC_LIMIT`, retryable.

## 7. Files

All paths are absolute guest paths. Single-file routes are privileged by design: the caller can already run commands as root, so they do not pretend to confine paths.

| Route | Behaviour |
|---|---|
| `GET /v1/fs/stat?path=` | `{"exists":true,"type":"file|dir|symlink","size":N,"mode":"0644","mtime":"..."}` |
| `GET /v1/fs/file?path=` | streams the file. Supports `Range` |
| `PUT /v1/fs/file?path=&mode=0644&mkdirs=1` | streams the body to a temp file in the target directory, `fsync`, then `rename`. A failed upload never leaves a partial target |
| `PUT /v1/fs/tar?path=` | extracts an uncompressed tar stream under `path` |
| `GET /v1/fs/tar?path=` | streams a tar of `path` |

Tar extraction rules (a tar's member names come from an archive, not from the caller's intent):
- Use `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS` and refuse on kernels that lack it (guest kernel 6.1 measured by a third party, UNVERIFIED by us).
- Refuse absolute paths, `..` components, and device or FIFO members. Hard links and symlinks only if their targets stay beneath `path`.
- Ownership: files are created as the target user (the daemon default user, or `?user=`), not root, unless the request asks for root.
- Limits: member count and total bytes are bounded by daemon options (defaults 1 million members, 8 GiB). Exceeding one aborts and reports `E_FS_LIMIT` with what was written.

No resumable uploads in v0. Large transfers are retried whole, or split with `Range` on download.

## 8. TCP tunnel

`GET /v1/tcp?port=N` upgrades to WebSocket. The daemon connects to `127.0.0.1:N` inside the guest. Binary frames carry raw bytes in both directions. A text frame `{"op":"eof"}` signals half-close from the sender. Close 1000 means both sides finished. Close 1011 with a reason means the guest connect or the stream failed, so the client resets its local connection instead of reporting a clean end.

- Only loopback targets by default, because that is the use case (`psql`, `ssh`, a debugger). A daemon option can allow other destinations. v0 does not.
- Limits: maximum concurrent tunnels (default 64).
- The platform proxy token must be scoped to the daemon port, not to `N`. The daemon makes the onward connection.
- No application-level encryption in v0. TLS to the proxy covers the client leg, and the daemon leg is guest loopback. Revisit if a client needs end-to-end proof of which VM answered.

## 9. Idle and lifecycle

- Guest-side work does not reset the platform idle timer. Traffic from outside does (measured by a third party). The CLI offers `keepalive`: poll `/v1/health` below the idle window while an exec runs.
- After a suspend and resume, execs survive (the process state is in the snapshot). TCP tunnels do not, so clients reconnect.
- If the daemon exits, the platform terminates the VM when the main process exits (from an internal design note, UNVERIFIED by us for non-zero exits). The daemon must never exit on a request error.

## 10. Security requirements

1. Constant-time token comparison. Authorize before reading any request body. Bounded header size, header read time, idle time and connection count.
2. Never log the token, token hash or request environment values. Log argv only at debug level.
3. Child environments are explicit (empty plus request). No inherited daemon variables.
4. No path to read the daemon's own memory is provided, but a root workload can read it. Documented as a non-goal.
5. **[Updated 2026-12-09]** The daemon ships in a published, signed base image (see research README §11), not through `sam build`. Reproducible static binary, image pinned by digest in the generated Dockerfile.
6. Fuzz targets for: frame parsing, tar extraction, JSON request parsing, WebSocket close paths.

## 11. Open points

- Default port 9100 and the `LMV_INIT_*` option names need review.
- Whether v0 includes identity repair at `/run` (machine-id, hostname). Needs `additionalOsCapabilities: ["ALL"]`.
- Whether the ring defaults (8 MiB, 10 minutes, 64 execs) fit real use. Pick after the first end-to-end test.
- Whether the daemon later also carries a PTY so `connect` works without `SHELL_INGRESS`.
- T1 and T2 above, plus whether the proxy passes `Range` and chunked request bodies unchanged.
