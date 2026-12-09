# lmv-init as ENTRYPOINT: app supervision and lifecycle hook forwarding

Status: draft for review, 2026-12-09. Nothing is built or tested. Items marked UNVERIFIED are covered by `TEST-PLAN.md`.
Related: `PROTOCOL-DRAFT.md`, research README §11 (base image) and §15.

## 1. Problem

The platform starts a MicroVM image's `ENTRYPOINT`/`CMD` as the container's main process, calls lifecycle hooks on one port per image, and takes the snapshot after `/ready` returns 200. Our daemon must be that main process (so it exists in every VM and survives snapshot/restore) and must also own the hook port (the platform's `/run` is where its token arrives). A customer's app still needs to run, and may implement its own hooks. So the daemon has to:

1. start and supervise the customer's command,
2. answer the platform's hooks,
3. forward them to the app when the app implements hooks,
4. never break the guarantees of a normal MicroVM image for apps that know nothing about the daemon.

## 2. Platform facts this relies on

| Fact | Source |
|---|---|
| Build: platform starts the app via `ENTRYPOINT`/`CMD`, polls `/ready`, snapshots on 200 (503 = not ready, retried until timeout). `/validate` runs on a VM started from the built image | AWS MicroVMs guide (observed) |
| `/ready` and `/validate` timeouts are configurable per image, 1 to 3600 s. A 503 must be returned immediately, not held open | AWS guide (observed) |
| Hook paths are `POST /aws/lambda-microvms/runtime/v1/{ready,validate,run,resume,suspend,terminate}` | AWS guide (observed) |
| `/run` hook receives `{"runHookPayload": "<string>"}`. External traffic starts only after `/run` returns 200. A failed `/run` can get the VM terminated | AWS guide and microvms-agentd notes (third party) |
| `ready` and `validate` run before token delivery, so they must succeed with no bootstrap | microvms-agentd notes (third party, measured) |
| Runtime hooks time out at 60 s, build hooks up to 3600 s | microvms-agentd notes (model reading, third party) |
| While `/resume` runs the VM is still `SUSPENDED` | AWS guide (observed) |
| `/terminate` runs only on final termination, not on suspend | AWS guide (observed) |
| If the app container's main process exits, the MicroVM terminates | Internal design note, UNVERIFIED by us |
| Hooks are reachable over loopback from inside the guest, unauthenticated | microvms-agentd notes (third party, measured) |
| The image must name the port the app listens on for hooks if any hook is configured | AWS guide (observed) |

## 3. Image conventions

The base image sets `ENTRYPOINT ["/usr/local/bin/lmv-init", "--"]`. The customer writes:

```dockerfile
FROM <registry>/lmv-base:1@sha256:<digest>
COPY . /app
ENV LMV_INIT_APP_HOOK_PORT=8081 LMV_INIT_READY_TCP_PORT=8080
CMD ["python", "/app/server.py"]
```

Rules a customer must follow (checked by `sam build` and `lmv` where they can be, see section 9):
- Do not set `ENTRYPOINT`. A `CMD` is the app's command. An empty `CMD` means "sandbox only": the daemon runs with no child.
- Do not set `USER` before the end of the Dockerfile. The daemon needs root to switch users for exec and to own file operations. Use `LMV_INIT_APP_USER` for the app and `LMV_INIT_DEFAULT_USER` for execs. If the daemon starts non-root it says so at startup, serves only requests it can honor as that user, and reports `degraded` in `/v1/health`.
- The image's hook port (the `hooks` setting of the image) is the daemon's port (default 9100), `LMV_INIT_PORT`. The app's own hook port is `LMV_INIT_APP_HOOK_PORT`. If the app implements no hooks, leave it unset.

Daemon settings (all `LMV_INIT_*`, read once at start, never forwarded to children):

| Variable | Default | Meaning |
|---|---|---|
| `PORT` | 9100 | Daemon listen port. Also the platform hook port |
| `APP_HOOK_PORT` | unset | The app's hook port on loopback. Unset: the app implements no hooks |
| `READY_MODE` | `auto` | `hook`, `tcp`, `none`, or `auto` (see section 5) |
| `READY_TCP_PORT` | unset | Loopback port the app must accept connections on |
| `ON_CHILD_EXIT` | `exit` | `exit` or `keep` (section 7) |
| `APP_USER` | image default | User for the app child |
| `DEFAULT_USER` | unset | User for execs that name none |
| `HOOK_TIMEOUT_SEC` | 50 | Budget for forwarding a runtime hook. Must be below the platform's 60 s. Build hooks use the image's timeout minus 10 s |

## 4. Daemon states

```
 start
   |
   v
 STARTING --(child spawned or none)--> BUILD_READY? -- /ready 200 --> [snapshot taken]
                                          |
                                      (VM restored from snapshot)
                                          |
                                          v
                                       WAITING_RUN --/run valid--> CLAIMED --forward ok--> READY
                                                            |            |
                                                            |            +--forward failed--> FAILED
                                                            +--/run, different hash--> 409
 READY --/suspend--> QUIESCED --/resume--> READY
 READY|QUIESCED --/terminate--> STOPPING
```

During the image build the daemon is in `STARTING` until the app is ready, then `BUILD_READY`, and the platform snapshots it. After restore it is `WAITING_RUN` with no token. This is what `/v1/health` reports as `state: waiting`, `ready` after `/run` succeeds.

State in the snapshot is shared by every VM restored from the image. So at `WAITING_RUN` the daemon holds no per-VM data: no token, no session or exec IDs, empty ring buffers, no open client connections. Anything it generates later (ids, nonces) must draw entropy after `/run`, not at start, so that clones never collide (section 8).

## 5. Readiness

`/ready` is called by the platform repeatedly during the build. The daemon answers it as follows.

`READY_MODE=auto` picks, in order: `hook` if `APP_HOOK_PORT` is set, else `tcp` if `READY_TCP_PORT` is set, else `none`.

| Mode | Daemon returns 200 when |
|---|---|
| `hook` | The child is alive and the app answers its own `/ready` with 200. The daemon forwards each platform poll to the app and returns the app's answer (503 stays 503, immediately) |
| `tcp` | The child is alive and a connection to `127.0.0.1:READY_TCP_PORT` succeeds |
| `none` | The child has been spawned (or there is no child) |

If both a hook and a TCP port are set, `READY_MODE=all` requires both.

Rules:
- The daemon never holds a `/ready` request open. It answers within its own short deadline (about 1 s) with 200 or 503. The platform retries until its timeout.
- If the child exits before ready, the daemon answers `/ready` with 500 and a body naming the exit status, and keeps serving for a short grace period (default 5 s) so the platform sees the answer, then exits with the child's status. This gives the build a diagnosable failure instead of a silent crash.
- `/ready` needs no token, as the platform requires.
- `/validate`: forward to the app when it has a hook port and return its status. Without an app hook, return 200 if the child is alive and the daemon's own self check passes (listener up, filesystem writable where it must be, state `BUILD_READY` or later). The same rules about 503 apply.

## 6. Hook forwarding

The daemon owns the hook port. For every platform hook it runs the daemon's own step and the forwarding step in a fixed order.

| Hook | Order | Notes |
|---|---|---|
| `ready` | daemon check, then forward | Described in section 5 |
| `validate` | forward, then daemon check | Described in section 5 |
| `run` | claim token, forward to app, mark READY | Details below |
| `suspend` | forward to app, then quiesce daemon | The app flushes first. The daemon then stops accepting new execs and WebSocket streams, and closes idle ones |
| `resume` | daemon marks resumed and reseeds, then forward to app | Fast. The VM is still `SUSPENDED` while this runs, so do the cheap daemon work first and keep the forward within budget |
| `terminate` | forward to app, then stop children | Daemon sends TERM to exec process groups and the app group, waits the grace period, returns 200. It does not exit itself, because the platform ends the VM |

Forwarding mechanics:
- Target: `http://127.0.0.1:APP_HOOK_PORT` with the same method and path (`/aws/lambda-microvms/runtime/v1/<hook>`). Same status code and body come back to the platform, except where this section says otherwise.
- Timeouts: `HOOK_TIMEOUT_SEC` for runtime hooks. A forward that times out returns 504 to the platform and is logged. For `ready` and `validate` the budget is the image's configured timeout minus 10 s.
- If `APP_HOOK_PORT` is unset the forward step is skipped and counts as success.
- An app that refuses the connection on a runtime hook counts as a failure (502 to the platform) because the image declared a hook port. A missing route (404) from the app counts as "not implemented" and is treated as success for `suspend`, `resume`, `terminate` and `run`. For `ready` and `validate` 404 is treated as failure, since a build hook that does nothing is a mistake the build should surface.

### `/run` in detail

The platform sends `{"runHookPayload": "<string>"}`. Our envelope is the string:

```json
{"v":1,"token_sha256":"<hex>","app":"<customer string or null>"}
```

- `app` carries the customer's own payload, so `lmv run --run-hook-payload` and SDK `run_payload` still work. The envelope costs about 100 bytes of the 4096-byte limit (UNVERIFIED limit). The CLI and SDKs wrap and unwrap it. A payload that is not our envelope (a customer calling the raw API) is rejected with 400, because the token cannot be bootstrapped from it.
- The daemon forwards to the app a body of the same shape the platform uses, `{"runHookPayload": "<app string>"}`, with the inner string as the customer supplied it. An app written for raw MicroVMs works unchanged.
- Order and states, with a lock so concurrent requests are serialized:
  1. Decode both layers. Bad JSON or a bad hash: 400.
  2. State `WAITING_RUN`: store the hash, state becomes `CLAIMED`.
  3. State `CLAIMED` or later with the same hash: wait for the first request to finish and return its result (200 after success, the same failure after failure).
  4. Any state with a different hash: 409, no change.
  5. Forward to the app. On 2xx (or no app hook): state `READY`, return 200. Otherwise: state `FAILED`, return the failure.
- `FAILED` is terminal for that VM: later identical replays return the stored failure without forwarding again. This avoids running the app's `/run` twice. The platform may terminate the VM on the failure anyway.
- Reseed any generator the daemon uses (ids, ring cookies) from fresh OS entropy before step 5.
- The daemon token (the hash) is never passed to the app, and the app's payload is never logged.

## 7. Child supervision

The daemon is the main process of the container, so it behaves like an init for the app:

- **Spawn.** Start `CMD` as `APP_USER` (or the image default) in its own process group and session, with the container environment as the image defines it. Unlike execs, the app inherits the image's `ENV`. `LMV_INIT_*` variables and the token are removed from its environment.
- **Standard streams.** The child's stdout and stderr go to the daemon's, which the platform captures as container logs. The daemon logs its own lines with a distinct prefix.
- **Reaping.** Become a subreaper (`PR_SET_CHILD_SUBREAPER`) so orphaned processes from execs and from the app are reaped. This is required because the daemon may or may not be PID 1 of its namespace (UNVERIFIED).
- **Signals.** On `SIGTERM`/`SIGINT` the daemon signals the app's process group with `SIGTERM`, waits a grace (default 10 s), then `SIGKILL`. It then exits with the child's status. Exec process groups follow the same rule.
- **Child exit.**
  - `ON_CHILD_EXIT=exit` (default): the daemon exits with the child's status, so the platform terminates the VM, the same as a normal image whose app crashes. Before exiting it flushes health and logs, and during a build it follows the rule in section 5.
  - `ON_CHILD_EXIT=keep`: the daemon keeps running and reports `app_exited` with the status in `/v1/health`. Useful for sandboxes where a user wants to `exec` into a VM whose app has crashed. The VM then lives until its idle or maximum duration policy ends it, which costs money, so it is not the default.
  - With no `CMD` there is no child, and the daemon behaves as `keep` with no `app_exited`.
- **Daemon crash.** The daemon never exits on a request error. A panic in a request task is caught and logged. If the daemon itself must exit, it exits with a nonzero status after logging.

The app's lifetime is not tied to exec requests. Execs run beside the app under the daemon, in their own process groups, and a `lmv exec` kill never touches the app group.

## 8. Snapshot and clone safety

- Nothing per VM is created before `/run`. Specifically no tokens, no exec ids, no random cookies, no ring contents.
- After `/run` (and on `/resume`) reseed the daemon's random generators and restart any timers that used wall-clock time, because the clock may have jumped across the snapshot. Retention windows (ring buffer age, finished-exec retention) use a monotonic clock that is re-based on resume.
- Open sockets in the snapshot (the daemon's listener) are restored by the platform. The daemon must tolerate that clients connected before the snapshot are gone.
- The base image carries no `/etc/machine-id` that is unique to a build. Identity repair, if included, runs at `/run` and requires `additionalOsCapabilities: ["ALL"]` (decision pending, see research README §9 and `WORKSPACE-AND-RELEASE.md`).

## 9. Validation by tools

| Check | Where | Source of facts |
|---|---|---|
| Final stage `FROM` is a daemon image, and no `ENTRYPOINT` set | `lmv` (warn) and `sam build` (warn) | `base_container_image` in the plugin context, plus Dockerfile parse |
| Image `hook_port` equals the daemon's port (default 9100) | `lmv run` (error) | `hook_port` in the plugin context, or `GetMicrovmImage` standalone |
| `USER` set in the Dockerfile | `sam build` (warn) | Dockerfile parse |
| `APP_HOOK_PORT` equals the daemon port | daemon start (error) | A loop would forward hooks to itself |

## 10. Security notes specific to this design

- Hook routes are unauthenticated and reachable from any guest process (and, per T23, possibly from outside the guest through an all-ports token). A process can call `/suspend`, `/resume` or `/terminate` and make the daemon forward them to the app, quiesce, or send TERM to children. This needs no new capability beyond what such a process already has, but state checks apply: `/terminate` is honored only in `READY`, `/resume` only after `/suspend`, and `/suspend` only in `READY`. Out-of-order calls return 409 and change nothing. Documented as a limit, not a defense.
- The `/run` claim races any process that gets there before the platform. The image must not start workloads before the daemon (the unenforced invariant from the protocol draft). The base image's `ENTRYPOINT` makes that the default.
- Forwarding makes the daemon an HTTP client to loopback only. It must refuse non-loopback targets and must not follow redirects.
- Forwarded request and response sizes are bounded (default 64 KiB for bodies).

## 11. Open points

- The exact shape of the image `hooks` setting and whether one image can declare different ports per hook. The design assumes one port.
- Whether the platform launches `ENTRYPOINT` and `CMD` as one argv, as Docker does. Needed for the `ENTRYPOINT ["lmv-init", "--"]` plus `CMD` convention.
- Whether the daemon is PID 1 of its namespace and whether the platform runs the app under its own supervisor. This changes the reaping rule only.
- Default for `ON_CHILD_EXIT`. `exit` keeps normal MicroVM semantics. `keep` is friendlier for sandboxes. Could become `keep` in the sandbox-only image variant.
- Whether `/validate` should also run a standard in-daemon smoke exec.
- Whether to ship a second, "sandbox only" base image with no app hook handling, to keep the common case small.
