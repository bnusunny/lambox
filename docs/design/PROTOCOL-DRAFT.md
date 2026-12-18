# lambox-init wire protocol, draft v0

Status: draft for review, 2026-12-09. Nothing here is implemented or tested against the service. Assumption: no native platform exec or file API soon, so this daemon is the plan.
Context: `research/microvm-cli-sdk-gap/README.md` §8 and §9. Originally framed as a fallback, now the plan (see README §15).

Items marked **UNVERIFIED** need a live test before the design is fixed.

## 1. Goals and non-goals

Goals
- Give `lbx exec|cp|port-forward|tunnel` (and `sam microvm ...` when launched by SAM CLI) a transport on a MicroVM image that has no platform exec or file API.
- Work through the platform's authenticated endpoint (HTTPS and WebSocket on a port-scoped token), with no extra network setup.
- Be debuggable with `curl` and `websocat`.
- Survive a dropped connection, a suspend/resume and a token refresh without losing an exec or its output.

Non-goals
- Not an isolation boundary. The daemon runs as root next to the workload.
- Not a credential rotation channel.
- No multi-VM scheduling, no orchestration, no UDP.
- The interactive shell stays on the platform shell endpoint (decided in §8). This protocol does not carry a PTY in v0.

## 2. Transport

One layer of authentication, the platform's: `X-aws-proxy-auth` (or the `lambda-microvms.authentication.<jwe>` WebSocket subprotocol) and `X-aws-proxy-port`, from `CreateMicrovmAuthToken` scoped to the daemon port only. IAM decides who may mint that token, so access to a VM's daemon is the IAM permission `CreateMicrovmAuthToken` on that VM. Lifetime is at most 60 minutes, so clients refresh it without losing session state.

The daemon has no token of its own (decided 2026-12-10; an earlier draft had a per-VM bearer token whose hash travelled in the run hook payload). Instead it checks who is on the other end of each connection, because processes inside the guest can also reach its port (section 3).

Plain HTTP/1.1 with JSON bodies for control. WebSocket (binary frames) for streams. Listening port: configurable by image environment variable, default **9100** (not 8080, so it never shares a port with the app). The image declares the port; the CLI reads it from the image or `samconfig`.

Rejected: gRPC over HTTP/2. The platform documents gRPC support, but nobody here has run gRPC trailers and bidirectional streams through the ingress proxy (UNVERIFIED), it adds a protoc/codegen dependency, and `curl`-level debugging is lost. Revisit only if HTTP+WS flow control proves inadequate.

## 3. Start and who is served

The platform delivers the `/run` hook as `POST /aws/lambda-microvms/runtime/v1/run` with body `{"microvmId":"<id>","runHookPayload":"<string>"}` (the payload is absent when `RunMicrovm` had none). The payload limit is 4096 bytes (measured, `PLATFORM-FINDINGS.md` T2).

- The payload belongs to the app. The daemon does not read it, and the app's own `/run` hook gets the platform's body unchanged. So any launcher works: `lbx`, an SDK, the AWS CLI or the console, with or without a payload.
- `/run` is one-shot. The first call starts the VM's daemon (state `ready`) and is forwarded to the app. Any later call, from a platform retry or from anyone holding a token that covers the hook port (T23), gets the first call's result back and is not forwarded again.
- Before the first `/run`, every route except `/v1/health` and the hook routes returns 503 `E_NOT_READY` (retryable). Unknown routes return 404.
- The `/resume`, `/suspend` and `/terminate` hooks forward to the app; `/resume` also sets a flag the next health response reports so clients know to revalidate.

**Who is served.** Every `/v1/*` route except health passes a peer check, because processes inside the guest can reach the daemon's port and the daemon runs as root. Source addresses cannot tell them apart: platform traffic also arrives from `127.0.0.1` (T13). The kernel can. For a loopback connection, `/proc/net/tcp` lists the peer's socket with the uid that created it. Measured in a VM, the platform's side of each connection is a socket owned by a system uid (991, 994) that no process in the container runs as: the platform's proxy runs outside the container's PID namespace. A process in the container creates sockets with its own uid. Which process holds a socket cannot be used, because in the MicroVM container even root lacks `CAP_SYS_PTRACE` and cannot read other users' `/proc/<pid>/fd` (measured). Every process's uids are in the world-readable `/proc/<pid>/status`. The rule:

- Serve a loopback peer whose socket belongs to root or to the daemon's own uid.
- Refuse, with 403 `E_FORBIDDEN_PEER`, a peer whose socket uid any process in this container runs as (real, effective, saved or file-system uid).
- Serve any other loopback peer: its socket belongs to a uid foreign to the container, the platform's proxy.
- Refuse a peer that is not loopback, and any connection `/proc/net/tcp` does not show.

So the daemon never does for a caller what that caller could not do itself: an unprivileged app cannot use it to act as root. Root in the guest can, and already could. Two limits: an image that runs a process as the proxy's uid makes the daemon refuse the platform's own traffic (it fails closed, with a 403 naming the process); and a socket made by one unprivileged uid that then has no process left, handed to a process of a second unprivileged uid, would be served, which needs two cooperating unprivileged users. Asking the MicroVMs team for a stable property of the proxy's connections (a fixed uid, or a distinct source address) would remove both. The check reads `/proc/net/tcp` and, for peers that are not root, the `status` file of each process, on each request; in a VM with a handful of processes that is cheap.

Hook routes are reachable from inside the guest and by anyone with a token for the hook port. They are not peer-checked, because the platform is their caller. The daemon treats them as untrusted: out-of-order calls are refused and `/run` runs once.

## 4. Versioning

- `GET /v1/health` (unauthenticated) returns `{"proto":1,"daemon":"0.1.0","state":"waiting|ready","resumed":false,"features":["exec","fs","tcp","exec-start-stream","fs-manifest"]}`. It exposes no secrets. A feature name tells clients a route or option is served: `exec-start-stream` is the one-request exec (§6, "Start and stream on one socket"), `fs-manifest` is `GET /v1/fs/manifest` and `POST /v1/fs/remove` (§7), `home` is the persistent home routes (§7.1), and `sessions` is listed when the daemon can fence sessions. When the app has exited and the daemon keeps running (`LAMBOX_INIT_ON_CHILD_EXIT=keep`), it adds `"app_exited": <status>` (the code, or 128 plus the signal).
- `GET /v1/ping` (authenticated) returns `{"ok":true}`. Clients use it to check the token after a start or a resume.
- Every authorized request carries `X-Lambox-Proto: 1`. The daemon returns 426 with the supported range if it does not speak that major version.
- Within a major version, only additive changes: new optional fields, new routes, new feature names. The CLI ignores unknown response fields and the daemon ignores unknown request fields except where a route says otherwise.
- The CLI states the range it accepts and prints an upgrade message naming the image rebuild step when a daemon is too old.

## 5. Errors

Every non-2xx response on `/v1/*` has this JSON body:

```json
{"code":"E_EXEC_NOT_FOUND","message":"no exec with that id","retryable":false}
```

Codes are stable strings. HTTP status classes: 400 invalid request, 401 bad token, 404 not found, 409 conflict, 413 too large, 429 over a limit, 503 not ready. `retryable` tells the client whether the same request may be repeated unchanged.

Answers without this body come from the platform in front of the daemon: 502 to 504 while a VM resumes, and 429 `Rate limit exceeded` when the VM's endpoint is over its request rate (`PLATFORM-FINDINGS.md`, "The endpoint's request rate").

### Client retries

All three SDKs apply the same rules, within 60 seconds from the first attempt, waiting 250 ms doubling to 4 s, plus up to the same again at random:

- **Retried:** a daemon error with `retryable: true`; the platform's 429 and 502 to 504.
- **After a timeout or a dropped connection,** the outcome is unknown, so the request is retried only when sending it twice is harmless. Every request is, except `POST /v1/exec/{id}/signal`, which would deliver the signal twice. Starting an exec is safe because its `id` makes a repeat the same exec.
- **One attempt** of a control request (health, exec start, get, ack, kill, sessions, stat) may take 20 s. Downloads and uploads are not limited per attempt, as they take as long as their data.
- **Opening a WebSocket** (an exec stream, a tunnel) retries the platform's answers and network failures, 10 s per attempt inside the same 60 s window. A handshake the server drops or garbles counts as a network failure. The daemon's own answer, such as `E_EXEC_NOT_FOUND` or `E_TCP_CONNECT`, goes back to the caller at once, retryable or not, so a tunnel to a port nothing listens on fails at once.
- **A 403 from the platform** is retried once with a fresh auth token.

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
- The child starts in a new process group with an **empty environment** plus `env` (and the image `ENV` snapshot when `inherit_image_env` is true). The daemon's own `LAMBOX_INIT_*` settings are never in it. For a named user, `HOME`, `USER` and `LOGNAME` come from `/etc/passwd`. A user with no passwd row is refused rather than falling back to root. `user` and `group` take a name or a numeric id that has a row. Switching user drops the supplementary groups. When the resulting environment has no `PATH`, the daemon sets `/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`, and a bare program name in `argv[0]` is resolved with the exec's `PATH`, not the daemon's.
- `cwd` must be an existing directory. Without it the exec starts in the user's home if that exists, else `/`.
- A start that fails (no such program, directory, user or group, or the daemon is not root and is asked to switch user) returns 400 `E_EXEC_START` and records nothing, so the same `id` can be used again. A malformed request or `id` returns 400 `E_BAD_REQUEST`. `id` is 1 to 128 characters of `A-Z a-z 0-9 - _ .`.
- While the VM is suspending, a start returns 503 `E_NOT_READY` (retryable).
- Without `user`, the daemon runs the exec as the image's configured default user (`LAMBOX_INIT_DEFAULT_USER`), and as root only if the image sets none. The default is recorded at image build time in a root-owned file.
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
| 0x05 | client to daemon | JSON control: `{"op":"stdin_close"}`, `{"op":"signal","sig":"TERM"}`, and on a `start=1` socket `{"op":"start",...}` and `{"op":"ack"}` |

- Output is buffered in a per-exec ring (default 8 MiB per channel, a daemon option). A reconnecting client passes the last byte offset it consumed on each channel. If the ring has overwritten that offset, the daemon sends a `gap` event first. Output past the ring is reported as truncated, never silently dropped.
- Offsets count bytes since exec start, per channel.
- The stream ends after the `exit` event, then close 1000.
- The CLI forwards the remote exit code. A signaled exit maps to `128 + signal`. A timeout maps to 124 and a daemon-side kill to 137, documented, not inferred from the signal.

### Start and stream on one socket
`GET /v1/exec/{id}/stream?start=1&stdout=0&stderr=0` starts an exec and streams it over one WebSocket, so a command costs one request against the endpoint's rate instead of three (`EXEC-ONE-REQUEST.md`). Daemons that serve it list `exec-start-stream` in `features`. Clients use the three-request path otherwise.

- With `start=1` the daemon upgrades even when no exec has this `id`. The client's first frame must be a control frame `{"op":"start","request":{...}}`, where `request` is the `POST /v1/exec` body. A first frame of any other kind, or none within 10 s, closes the socket with 1008.
- The start follows the `POST /v1/exec` rules, through the same code: an identical request for an existing `id` attaches to it, a different one is `E_EXEC_CONFLICT`, a suspending VM is `E_NOT_READY`, and admission and start failures are as for the POST. `request.id` must equal the path's `id`, else `E_BAD_REQUEST`.
- A start that fails sends one event on 0x03 and closes with 1000: `{"event":"error","status":409,"error":{"code":"E_EXEC_CONFLICT","message":"...","retryable":false}}`. `status` and `error` are the status and body the POST would have returned, so clients raise the same error on both paths.
- After a successful start the socket is a stream as above, from the query's offsets.
- After the `exit` event, the daemon waits up to 10 s for `{"op":"ack"}`. An ack releases the exec as `POST /v1/exec/{id}/ack` does, and the daemon then closes with 1000. An ack sent before the exit applies at the exit, as long as the socket stays open until then. A socket that closes without an ack leaves the exec in the retention window.
- A client that loses the socket reconnects with the same URL, its consumed offsets and the same start frame: the `id` rule makes that an attach, so it never needs to know whether its first start frame arrived.

### Ack and retention
`POST /v1/exec/{id}/ack` releases the buffers and returns 204. Acking a running exec returns 409 `E_EXEC_CONFLICT`. Un-acked finished execs are kept for a retention window (default 10 minutes, at most 64 execs), then evicted, oldest first. `GET` on an evicted id returns 404 `E_EXEC_EVICTED`, and on an acked or unknown id 404 `E_EXEC_NOT_FOUND`.

### Control
- `POST /v1/exec/{id}/signal` `{"sig":"TERM"}` signals the process group and returns the exec's info. Accepted names: `HUP INT QUIT KILL USR1 USR2 TERM CONT STOP WINCH`, with or without `SIG`. A finished exec returns 409 `E_EXEC_CONFLICT`, because its process group id may have been reused.
- `POST /v1/exec/{id}/kill` sends TERM, waits `kill_grace_sec` (default 5), then KILL, and returns 202. The result kind is `killed`, and `signal` names the signal that ended it. The timeout does the same with kind `timeout`.
- After the process exits, the daemon waits up to 2 s for its stdout and stderr to close before it records the result. A background child that keeps a pipe open loses output written after that.
- `GET /v1/exec` returns `{"execs":[...]}`: each entry is the exec's info plus its `argv`.
- Admission: at most `LAMBOX_INIT_EXEC_MAX` running execs (an image setting, default 16). Beyond that, 429 `E_EXEC_LIMIT`, retryable.

## 7. Files

All paths are absolute guest paths. Single-file routes are privileged by design: the caller can already run commands as root, so they do not pretend to confine paths.

| Route | Behaviour |
|---|---|
| `GET /v1/fs/stat?path=` | `{"exists":true,"type":"file|dir|symlink|other","size":N,"mode":"0644","mtime":"...","uid":0,"gid":0}`, plus `target` for a symlink. The path itself is not followed. A missing path is `{"exists":false}` with 200 |
| `GET /v1/fs/file?path=` | streams the file (following symlinks). Supports one `Range: bytes=` range: 206 with `Content-Range`, or 416 with `Content-Range: bytes */N` |
| `PUT /v1/fs/file?path=&mode=0644&mkdirs=1&user=` | streams the body to a temp file in the target directory, `fsync`, then `rename`, then `fsync` of the directory. A failed upload never leaves a partial target or a temp file. Returns 201 `{"path":"...","size":N}`. `mode` is octal (default `0644`). `mkdirs=1` creates missing parents |
| `PUT /v1/fs/tar?path=&mkdirs=1&user=` | extracts an uncompressed tar stream under `path`, which must be a directory. Returns 200 `{"members":N,"bytes":N}` |
| `GET /v1/fs/manifest?path=&hash=1` | what is under the directory `path`, for `lbx sync` (`LBX-SYNC.md`). `{"exists":true,"entries":[{"path":"src/a.rs","type":"file|dir|symlink","size":N,"mode":"0644","mtime":1765700000,"sha256":"...","target":"..."}]}`, sorted by path, relative to `path`. `mtime` is whole seconds. `sha256` is present for files only when `hash=1`. A missing `path` is `{"exists":false,"entries":[]}`; a file is 400 `E_FS_INVALID`. Symlinks are listed, never followed. Sockets, devices, FIFOs and names that are not UTF-8 are left out. More than `LAMBOX_INIT_FS_MAX_MEMBERS` entries is 413 `E_FS_LIMIT` |
| `POST /v1/fs/remove` | body `{"path":"/dir","names":["a","b/c"]}`. Removes each name beneath `path`, a directory with its contents, and returns `{"removed":N}` (names that existed). A name that is absolute, has `..`, or names nothing beneath `path` is 400 `E_FS_INVALID`. A missing name, or one that goes through a symlink, is skipped. Repeating it is harmless |
| `GET /v1/fs/tar?path=` | streams a tar of `path`. A directory's contents are named relative to it, without `./`, sorted. A single file is named by its base name. Symlinks are stored as symlinks. Sockets, devices and FIFOs are skipped |

Errors: 400 `E_FS_INVALID` (not absolute, wrong type, refused member), 403 `E_FS_DENIED`, 404 `E_FS_NOT_FOUND`, 413 `E_FS_LIMIT`, 500 `E_FS_IO`. A `GET /v1/fs/tar` that fails after the response has started (an unreadable file, a limit) aborts the body, so the client sees a broken transfer rather than a short archive that looks complete.

Ownership for both uploads: created files and directories belong to `?user=`, else the daemon's default user (`LAMBOX_INIT_DEFAULT_USER`), else the daemon itself. `user=root` asks for root explicitly. A daemon that is not root refuses to give files to another user (403).

Remove uses the same confinement as extraction: each name is walked one plain component at a time with `O_NOFOLLOW`, so a symlink is removed as a link and never followed. A tree deeper than 256 directories is refused. At most `LAMBOX_INIT_FS_MAX_MEMBERS` names per request.

Tar extraction rules (a tar's member names come from an archive, not from the caller's intent):
- Absolute names, `..` components, and device or FIFO members are refused. Hard links and symlinks are created only if their targets stay beneath `path`. An absolute symlink target is refused.
- Every path is opened one plain component at a time, relative to the directory before it, with `O_NOFOLLOW`. No symlink on the way is followed, including ones in the target before the upload. A member whose name is an existing symlink replaces the symlink. It never writes through it. This replaces the earlier plan to require `openat2` (`RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`): seccomp filters can hide `openat2` (measured in an agent sandbox), and component-wise `O_NOFOLLOW` gives the same confinement.
- Set-user-id and set-group-id bits are dropped. Directory modes are applied after every member is written, as GNU tar does, so a read-only directory member does not block its own children. File modification times come from the archive.
- Limits: member count and total bytes are bounded by daemon options (`LAMBOX_INIT_FS_MAX_MEMBERS`, default 1 million; `LAMBOX_INIT_FS_MAX_BYTES`, default 8 GiB, also applied to single-file uploads). Exceeding one aborts and reports `E_FS_LIMIT` with what was written. Members written before an error stay.

No resumable uploads in v0. Large transfers are retried whole, or split with `Range` on download.

### 7.1 Persistent home

Served when `home` is in the health features. The body types are `HomeSpec`, `HomeInfo` and `HomeFlush` in `schema/`. The design is in `S3-FILES.md`.

| Route | Does |
|---|---|
| `PUT /v1/home` | mounts the S3 Files file system, restores the newest verified generation and makes `path` persistent. Returns `HomeInfo`. The same spec again returns the same home; another spec is 409 `E_HOME_CONFLICT`. A setup that fails is 500 `E_HOME_FAILED`, also when generations exist and none verifies. |
| `GET /v1/home` | the home this VM has set up, as `HomeInfo`. 404 `E_FS_NOT_FOUND` when there is none. |
| `POST /v1/home/flush` | writes a generation now, whether or not anything changed. Returns `HomeFlush`. A flush already running is 409 `E_HOME_CONFLICT`. |

These requests can take minutes. The `/suspend` and `/terminate` hooks also flush when something changed.

## 8. TCP tunnel

`GET /v1/tcp?port=N` upgrades to WebSocket. The daemon connects to `127.0.0.1:N` inside the guest **before** it upgrades, so a port with nothing listening is an ordinary HTTP error, 502 `E_TCP_CONNECT` (retryable: the service may still be starting; the connect times out after 5 s). Binary frames carry raw bytes in both directions. A text frame `{"op":"eof"}` signals half-close from the sender; after the guest's eof the client may keep sending, and after the client's eof the daemon shuts down the guest connection's write side. Close 1000 means both sides sent eof. Close 1011 with a reason means the guest connection failed (for example a reset), so the client resets its local connection instead of reporting a clean end. A client that closes or vanishes makes the daemon drop the guest connection.

- Only loopback targets, because that is the use case (`psql`, `ssh`, a debugger). v0 has no option for other destinations.
- `port` must be 1 to 65535 and not the daemon's own port (400 `E_BAD_REQUEST`).
- Port policy: `LAMBOX_INIT_TCP_ALLOWED_PORTS` (ports and inclusive ranges, such as `8081,9000-9010`) limits the guest ports a tunnel may reach; unset allows all. A port outside it gets 403 `E_TCP_PORT_DENIED`, not retryable, and the daemon does not try to connect. The daemon's own port and the credentials port always get 400 `E_BAD_REQUEST`. A malformed list stops the daemon at start (status 2). Health does not report the list: `features` names what the daemon can do, not how an image configured it, and a client learns of the policy from the refusal.
- Limits: maximum concurrent tunnels (`LAMBOX_INIT_TCP_MAX_TUNNELS`, default 64). Beyond that, 429 `E_TCP_LIMIT`, retryable. While the VM is suspending, 503 `E_NOT_READY`.
- A tunnel does not survive a suspend and resume: the connection is dropped with no close frame (measured, `PLATFORM-FINDINGS.md`). A client with a local listener (`lbx port-forward`, `forward` in the SDKs) opens one tunnel per local connection, so the listener survives: connections in flight at the suspend are reset (RST, never a clean close, so a cut reply is not taken for a whole one) and the next connection dials a new tunnel. The first request after a suspend resumes the VM (auto-resume) and takes a few seconds.
- The platform proxy token must be scoped to the daemon port, not to `N`. The daemon makes the onward connection.
- No application-level encryption in v0. TLS to the proxy covers the client leg, and the daemon leg is guest loopback. Revisit if a client needs end-to-end proof of which VM answered.

## 9. Idle and lifecycle

- Guest-side work does not reset the platform idle timer. A request from outside does, and so does traffic on a held WebSocket (data frames or ping frames); an open tunnel or exec stream with no traffic does not (`PLATFORM-FINDINGS.md`, T10 and T24).
- **Keepalive.** The SDKs offer an opt-in `keepalive` option on the daemon handle: a number of seconds, off when unset, an error when not above 0. While the handle lives, `GET /v1/health` goes out every `keepalive` seconds, the first one a full interval after the handle is made. The interval must be below the VM's idle limit; half of it is safe. A failed request is skipped and the next tick tries again, so a VM that is resuming or a network gap does not stop it. `close()` stops it (Python and Node; the Rust handle stops when its last clone is dropped, and the Python handle also when it is collected). A request to a suspended VM resumes it when auto-resume is on, so stop the keepalive before suspending a VM on purpose. Spelled `keepalive=` (Python, sync and asyncio: `Microvms.daemon(id, keepalive=30)`), `{ keepalive: 30 }` (Node: `vms.daemon(id, { keepalive: 30 })`) and `.keepalive(Duration)` (Rust: `Daemon::keepalive`, which returns the handle). The CLI has no keepalive yet.
- After a suspend and resume, execs survive (the process state is in the snapshot). TCP tunnels do not, so clients reconnect; a port forward does it for each new local connection (§8).
- If the daemon exits, the platform terminates the VM when the main process exits (from an internal design note, UNVERIFIED by us for non-zero exits). The daemon must never exit on a request error.

## 10. Security requirements

1. Constant-time token comparison. Authorize before reading any request body. Bounded header size, header read time, idle time and connection count.
2. Never log the token, token hash or request environment values. Log argv only at debug level.
3. Child environments are explicit (empty plus request). No inherited daemon variables.
4. No path to read the daemon's own memory is provided, but a root workload can read it. Documented as a non-goal.
5. **[Updated 2026-12-09]** The daemon ships in a published, signed base image (see research README §11), not through `sam build`. Reproducible static binary, image pinned by digest in the generated Dockerfile.
6. Fuzz targets for: frame parsing, tar extraction, JSON request parsing, WebSocket close paths.

## 11. Open points

- Default port 9100 and the `LAMBOX_INIT_*` option names need review.
- Whether v0 includes identity repair at `/run` (machine-id, hostname). Needs `additionalOsCapabilities: ["ALL"]`.
- Whether the ring defaults (8 MiB, 10 minutes, 64 execs) fit real use. Pick after the first end-to-end test.
- Whether the daemon later also carries a PTY so `connect` works without `SHELL_INGRESS`.
- T1 and T2 above, plus whether the proxy passes `Range` and chunked request bodies unchanged.
- One request per command instead of three, under the endpoint's request rate: `EXEC-ONE-REQUEST.md` (a design, not built).
