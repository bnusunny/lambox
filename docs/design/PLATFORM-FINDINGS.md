# Platform findings

Names: entries before 2026-12-12 were written when the project was `lmv`. Their component names now use the current ones (`lbx`, `lambox-init`, `LAMBOX_*`; `NAMING.md` §10), while the image, role, session and branch names they quote are the real ones from those runs and keep the `lmv` prefix.

Measured results from the live rounds of `TEST-PLAN.md`. Each entry says what was observed, how, and what it does not show. A newer measurement replaces the entry it contradicts and the old text stays in git history.

## Round 1: 2026-12-09

Setup: account 048972532408 (profile `harold`), `us-west-2`, MicroVM API 2025-09-09, managed base image `al2023-1` version 4.2, ARM_64, 512 MiB, probe built from commit `cd336d2`. Three images were built (`lmv-probe-arm64`, `lmv-probe-arm64-loopback`, `lmv-probe-arm64-open`) and five MicroVMs were run. All five are terminated. The images remain.

Not run in round 1: T9, T10, T12, T14 to T22. Round 2 (below) ran T9 and T12. Several tests are partial and say so.

### Account facts
- Applied quotas in `us-west-2`: `RunMicrovm` 5 requests per second, total allocated ARM_64 MicroVM memory 2048 MiB, 10 concurrent image builds, 8 hours maximum execution.
- Each image version has two builds, one per Graviton generation (3 and 4), from `ListMicrovmImageBuilds`. A VM presumably restores from the build that matches its host (inferred from the two builds and the clone evidence below).
- An image build took about 107 seconds (CREATING to CREATED, one image). Two builds in parallel finished in about the same time.
- `CreateMicrovmImage` added the `INTERNET_EGRESS` connector to the image although the request named none (seen in the response).

### API behavior
- `GetMicrovmImage` and `RunMicrovm` reject an image name. They need the image ARN: `Invalid ARN format: <name>` and `Malformed ARN - doesn't start with 'arn:'`. The AWS tutorial shows the name. The scripts now build the ARN.
- Hooks are `ENABLED` or `DISABLED` per hook in `hooks`, with a single `port`. They are not paths.

### T1: `Authorization` on a WebSocket upgrade. Pass.
The probe received the exact `Authorization` header sent on an upgrade made through the endpoint with the platform's authentication subprotocols. The protocol draft's fallback subprotocol for the daemon credential is not needed on this evidence. Tested once, `us-west-2`.

### T2: run-hook payload. Partial.
- Limit: 4096 bytes is accepted (the request reached the image lookup), and 4097 and 16384 are rejected by validation (`runHookPayload ... length less than or equal to ...`; the number was cut off in the message I kept). The AWS guide's 16 KB figure is wrong for this API version.
- Shape: with a payload, the run hook's body is `{"microvmId":"<id>","runHookPayload":"<the string>"}`. Without a payload the body is `{"microvmId":"<id>"}`. So the VM learns its own id from the run hook.
- Exposure: a marker payload did not appear in the `RunMicrovm` response or in `GetMicrovm`.
- CloudTrail, checked again 2026-12-10 (about 2 hours after the runs), `us-west-2`, event history (the `LookupEvents` API): the marker is not in any recorded event, but `RunMicrovm` is not recorded there at all. Counts for the window: `CreateMicrovmImage` 3, `GetMicrovmImage` 29, `GetMicrovm` 25, `ListMicrovmImageBuilds` 1, `ListMicrovms` 1, and zero for `RunMicrovm`, `TerminateMicrovm`, `SuspendMicrovm` and `ResumeMicrovm`, although this round made several of each. The account's only trail (`IsengardTrail-DO-NOT-DELETE`) logs management events and has no data-event selectors. So I cannot say whether `RunMicrovm` is classified as a data event (like Lambda `Invoke`) or is not logged. Whether its payload would be visible in a data-event record is therefore unanswered.
- What CloudTrail does show for a related field: the `CreateMicrovmImage` record shows image environment variable names but masks the values (`LAMBOX_PROBE_BIND` appears with the value `HIDDEN_DUE_TO_SECURITY_REASONS`). That suggests the service treats such values as sensitive in its logs. It does not tell us how it treats `runHookPayload`.
- Consequence for the design: the hash-only bootstrap stays. It does not depend on the payload being hidden.
- To answer it: enable MicroVM data events on a trail I own (a change to the account, not done here), or ask the MicroVMs team whether `RunMicrovm` is a data event and whether `runHookPayload` is masked.

### T3: transfer through the endpoint. Pass for the sizes tried.
- Upload of 1 MiB and 10 MiB arrived intact (SHA-256 match) with `Content-Length` and with chunked encoding. The probe saw `Content-Length` for the first and `Transfer-Encoding: chunked` for the second, so the proxy did not rewrite either.
- Download of 1 MiB and 10 MiB intact, with and without `Content-Length`.
- `Range` requests returned 206 with the right bytes and `Content-Range`, and an unsatisfiable range returned 416.
- A slow response is streamed, not buffered: first byte at 0.23 s of 1.84 s.
- Not tested: 100 MiB and larger, a request-size or time limit.
- Unexplained: a 10 MiB chunked upload took 4.6 s against 0.9 s with `Content-Length`. The driver generates the body the same way in both, so this might be per-chunk cost in the proxy or in the client. Do not quote throughput from this run: the download check verifies every byte in Python and is client-bound.

### T4: WebSocket. Partial.
Echo of 1 KiB, 64 KiB and 1 MiB messages worked. A connection held for 30 s with a server message every second and a ping every 5 s. Not tested: long idle periods, and behavior when the proxy token expires during a connection.

### T5: port scoping. Partial.
A token scoped to port 9101, used to ask for port 9100, returned 403. A token for all ports reached the probe. Not tested: the reverse (a 9100 token against another port).

### T6, T7: what the platform calls. Partial.
Recorded by the probe:
- `ready` (build time, kept in the snapshot's log): the request carried the build VM's endpoint host name in `Host` and the user agent `smithy-java/1.8.0`. It reached a listener bound to `127.0.0.1`, and the build then succeeded, so build hooks reach a loopback-only listener. `validate` runs on a different VM and was not seen.
- `run`: `Host: localhost:9100`, `Content-Type: application/json`, no user agent, body as in T2.
- `suspend`, `resume`: `Host: localhost:9100`, empty body, same connection.
- `terminate`: not observed (the VM ends first and its log is gone).
- Every call came from `127.0.0.1`. Builds with `ready` and `validate` enabled succeeded with the listener bound to `127.0.0.1` and to `0.0.0.0`.

### T8: ENTRYPOINT and CMD. Pass.
With `ENTRYPOINT ["/usr/local/bin/lambox-probe","--"]` and `CMD ["cmd-arg-1","cmd-arg-2"]` the process saw `argv = [/usr/local/bin/lambox-probe, --, cmd-arg-1, cmd-arg-2]`. So they are joined as in Docker. The probe was PID 1 of its namespace (`NSpid: 1`, parent 0). The daemon must therefore reap orphans.

### T11: suspend and resume. Partial.
After `suspend-microvm` and `resume-microvm` the probe kept its process id and its start-time nonce. The platform called the `suspend` hook and then the `resume` hook. Not measured: latency (my timing helper was missing), whether a running exec survives, and tunnels.

### T13: who the hook callers look like. Partial.
A request through the endpoint with a covering token arrives from `127.0.0.1` on the same connection the platform used for its own `ready` call (`127.0.0.1:54412` for both). Source address cannot tell an outside caller from the platform.

Added 2026-12-10 (`tools/e2e/peer-sockets.sh`, run with `lbx exec`): in `/proc/net/tcp`, the platform's side of each connection to the daemon port is a socket owned by uid 991 or 994, and no process in the container runs as those uids or holds those sockets, so the platform's proxy runs in the guest kernel but outside the container's PID namespace. A process in the container connects with its own uid (a probe running as `nobody` showed as 65534). Root in the container has `CapEff` `00000000a80425fb`, without `CAP_SYS_PTRACE`, and cannot read another user's `/proc/<pid>/fd` links ("Permission denied"); `/proc/<pid>/status` is readable. The daemon's peer check is built on these facts (protocol draft, section 3).

### T23: hook-port exposure. Pass.
Through the endpoint, against a probe on port 9100:

| Credential | Result | Status |
|---|---|---|
| Token for the hook port | reached, 6 of 6 hooks | 200 |
| Token for all ports | reached, 6 of 6 hooks | 200 |
| Token for another port, asking for the hook port | blocked | 403 |
| Made-up token | blocked | 403 |
| No token | blocked | 403 |

The result was identical with the probe bound to `127.0.0.1` and to `0.0.0.0`. The guest's own addresses were only `127.0.0.1`, `169.254.0.2` and `169.254.53.53`, so without a VPC connector there is no routable address for a host to reach. Not tested: a VM with a VPC connector reached from a peer in that VPC, and what an outside hook call does to the platform. Meaning for the design: whoever holds a token that covers the hook port can invoke every hook route, and the guest cannot tell them from the platform. The daemon must treat hook calls as untrusted input and keep tokens for the hook port away from customers (the AWS guide's own advice).

### Clone safety. Pass (a design-relevant finding, not a planned test).
Three VMs from one image version:

| VM | Process nonce (made at process start) | Start time |
|---|---|---|
| 1 | 44ac38f9abad... | 23:08:26.171 |
| 2 | c79fef030dc7... | 23:08:26.392 |
| 3 | c79fef030dc7... | 23:08:26.392 |

VMs 2 and 3 are separate VMs with the same process state, including a value that was random at process start. VM 1 differs, which is consistent with it restoring from the other build (Graviton generation). I did not confirm which host generation each VM ran on. So a random value created before the snapshot is shared by every VM restored from that snapshot. `lambox-init` must create nothing per-VM before `/run` and must reseed after it, as the supervisor design already says.

The process's monotonic clock did not count the time the snapshot was frozen: 65 s of wall-clock time after the recorded start, the monotonic uptime was 13.9 s. Timers in the daemon must not assume the two clocks agree.

## Round 2: 2026-12-10

Same account and region, probe from `cd336d2` plus the busy, selfcall and exit-after options. Images `lmv-probe-arm64-life`, `lmv-probe-arm64-exit3`, `lmv-probe-arm64-exit0` were built. The `exit` images exit 5 s after start and answer `/ready` with 503 forever. Test VMs ended with the test or by their 15 to 25 minute maximum duration. A check at the end found none running.

### T9: main process exit. Pass.
After the VM is running (one run each, 1 s polling):

| Probe exit status | TERMINATING seen | TERMINATED seen | `stateReason` |
|---|---|---|---|
| 0 | 4.2 s after the request (the probe exits 1 s after it) | 5.3 s | `Container Stopped with Exit Code: 0` |
| 1 | 13.5 s | 14.6 s | `Container Stopped with Exit Code: 1` |

So any exit status ends the VM, and the status is in the reason. The delay between the process exit and the state change was 3 s in one run and 12 s in the other.

During an image build, with the process exiting 5 s after start and `/ready` still answering 503, both statuses 0 and 3 failed the build: image state `CREATE_FAILED`, version state `FAILED`, reason `MicroVM terminated during the ready lifecycle hook. Please check your CloudWatch logs for failure reason.` for both Graviton builds. The image state changed about 10 s after the exit for status 0 and about 20 s after for status 3 (process exit and `updatedAt` compared). The probe's own log lines (start, listening, exiting with status N) are in the build's log stream, so a failed build can be diagnosed from them.

### T12: slow resume hook. Pass, with a result that differs from the AWS guide.
One VM, auto-resume on, `resumeTimeoutInSeconds` 60. The probe's resume hook was delayed by D ms, the VM suspended and resumed through the API:

| D | State during the hook | RUNNING seen after the resume call |
|---|---|---|
| 0 | none seen | 0.6 s |
| 1 s | `PENDING` | 1.7 s |
| 10 s | `PENDING` | 10.9 s |
| 50 s | `PENDING` | 50.9 s |
| 70 s (over the limit) | `PENDING` | never: `TERMINATED` at 61.2 s with `Resume lifecycle hook timed out. Please check your hook endpoint and application logs for more details.` |

- The resume hook call reached the probe about 0.22 s after the API call, so RUNNING came about D plus 0.9 s after it.
- The AWS guide says the VM stays `SUSPENDED` while `/resume` runs. Here the API showed `PENDING`.
- After RUNNING, the first request took 20 to 40 ms.
- **Auto-resume with a 10 s hook delay:** a request to a suspended VM returned 200 in 0.57 s while the state was still `PENDING`. So after an auto-resume the platform forwarded the request before the resume hook finished. One run, and only `/healthz`. Meaning for the design: `lambox-init` may receive requests while its `/resume` handler is still running, so per-VM work that requests depend on (reseeding) must happen first and quickly in that handler.
- Suspend: `SUSPENDED` seen 1.1 s after `suspend-microvm` (1 s polling). That is the first number for T11's latency.

### T18: logs. Partial.
The probe's stdout and stderr lines reach CloudWatch in `/aws/lambda-microvms/<image>`, one stream per build named `<version>/<buildId>`, with timestamps. Not checked: logs of a running VM (as opposed to a build).

### T10: idle timer. Pass.
Four VMs, idle policy `maxIdleDurationSeconds` 60, 240 s window, one VM per scenario.

| Scenario | Outside requests | Result |
|---|---|---|
| quiet | 1 | `SUSPENDED` at 74 s |
| guest busy, nothing outside | 1 | `SUSPENDED` at 65 s |
| requests from the guest to its own port | 1 | `SUSPENDED` at 63 s |
| a request from outside every few seconds | 15 | `RUNNING` for the whole window |

Guest CPU work and loopback calls do not reset the idle timer. Outside requests do. Suspension came 3 to 14 s after the 60 s limit. Consequence: `keepalive` must send requests through the platform endpoint, and a long job in the guest needs an outside request or a longer idle policy.

### T14: `COPY --from` and `COPY --chmod`. Pass.
An image built `FROM public.ecr.aws/lambda/microvms:al2023-minimal` with `COPY --from=public.ecr.aws/docker/library/busybox:latest /bin/busybox ...` and `COPY --chmod=0750 lambox-probe ...` built on both architectures. In the running VM the copied file was an ELF of the right architecture (mode 755) and the probe file had mode 750. So customers can copy `lambox-init` into their own image from our published image.

### T15: architecture. Pass, with one gap.
- A multi-arch tag (`busybox:latest`) resolved to the manifest of the build's CPU configuration: `elf_machine` 183 (aarch64) on `ARM_64` and 62 (x86_64) on `X86_64`, and the probe's `arch` agreed.
- `X86_64` images build and run with the Lambda base image used here.
- A base that is not the Lambda one (`FROM busybox`) builds and runs on both architectures. Not tested: a glibc distribution base (for example `python:3.12-slim`).

### T16: registry pulls. Partly done.
Four builds started together from the public Lambda base image all reached `CREATED`, as did the eight variant builds started in one batch. Not tested: zstd layers and a private ECR repository. Both need ECR permissions on the build role, which is an IAM change for the account owner.

A public GHCR image works as a base (2026-12-12). Image `lmv-ghcr-base-test`, Dockerfile `FROM ghcr.io/bnusunny/lmv-base:0.0.1` alone, built with `--no-lmv-init` and the usual build role (no registry permissions). Both CPU configurations (graviton3, graviton4) built in 102 s. A VM from it was ready with `lambox-init 0.0.1 (protocol 1)` as PID 1 (`/usr/local/bin/lambox-init --`), on aarch64 Amazon Linux 2023, and `exec` worked. The image's manifest list uses Docker media types and gzip layers. Not tested: a private GHCR package, which the build would need registry credentials for.

## lambox-init in a MicroVM: 2026-12-10. Pass.
Image `lmv-init-smoke-arm64` (`image/probe/variants/init/Dockerfile`): `lambox-init` is the entrypoint and owns the hook port 9100, and the probe runs as the app on 9101 with `LAMBOX_INIT_APP_HOOK_PORT=9101`. Driver: `python -m lambox_probe_driver.init_smoke`. Two runs, same result.

- The build passed, so the platform's `/ready` and `/validate` went through the daemon. The build log shows both processes started.
- The VM started with a bootstrap envelope as `runHookPayload` and was `RUNNING` 1.3 to 2.4 s after `RunMicrovm`.
- Through the endpoint on port 9100: `/v1/health` 200 with `state` `ready`. `/v1/ping` returned 200 with the right bearer token and 401 `E_UNAUTHORIZED` with a wrong token or none. So the ingress proxy passes `Authorization` through on plain HTTP and keeps its own `X-aws-proxy-auth` separate.
- A second `/run` sent from outside with another token (a token covering the hook port can do this, T23) got 409, and the original token kept working.
- Suspend, then resume: `SUSPENDED`, then `RUNNING`; health then reported `resumed: true` and the token still worked.
- What the app received, in order: `ready` (during the build, so it is in the snapshot), `run` with body `{"microvmId":"...","runHookPayload":"tenant-42"}` (the customer's part of the envelope, unwrapped), `suspend`, `resume`. The platform's suspend and resume bodies are empty. `validate` did not appear in the app's record. It passed (the build succeeded), so it probably ran against a VM other than the one the snapshot came from. Not confirmed.
- Terminate: `TERMINATED`.
- Latency through the endpoint: 15 to 32 ms per request.

## lambox-init exec in a MicroVM: 2026-12-10. Pass.
Image `lmv-init-exec-arm64` (same Dockerfile as the smoke image, with exec built in). Driver: `python -m lambox_probe_driver.init_exec`. One run, one VM, everything through the platform endpoint on port 9100 with the bearer token. The WebSocket upgrades offered the platform's authentication subprotocols and the `Authorization` header together.

| Check | Result |
|---|---|
| `sh -c` with output on both channels and `exit 7` | stdout `aarch64`, uid `0`, `/proc/1/comm` is `lambox-init`; stderr separate; exit event `exited`, code 7 |
| stdin through channel 4, then `stdin_close` | `cat` echoed the 21 bytes and exited 0 |
| 8 MiB from `/dev/urandom` | all 8,388,608 bytes arrived, not truncated, 0.11 s to read the stream. Corrected later the same day: this was the VM's first bulk transfer and so ran inside an initial burst. The sustained rate is about 2 to 2.5 MiB/s (see "Transfer speed" below) |
| Reconnect with `?stdout=6` after the exec finished | got exactly the bytes from offset 6 and the exit event again |
| `timeout_sec: 2` on `sleep 60` | kind `timeout`, signal `TERM`, stream ended 2.0 s after it opened |
| `user: nobody` | `uid=65534(nobody) gid=65534(nobody) groups=65534(nobody)`: the switch works and root's groups are dropped |
| `sleep 600` across suspend and resume | still `running` after `RUNNING` again; then `kill` ended it with kind `killed` |

Meaning for the design: an exec survives a suspend and resume with its process and buffers intact, so the CLI can reattach after a resume instead of failing the command. The first stream took 1.4 s end to end, most of it the first WebSocket connection through the endpoint; later ones took 0.02 to 0.03 s.

## lambox-init files in a MicroVM: 2026-12-10. Pass.
Image `lmv-init-fs-arm64`. Driver: `python -m lambox_probe_driver.init_fs`. One VM, all through the platform endpoint on port 9100.

| Check | Result |
|---|---|
| `PUT /v1/fs/file` 1 KiB with `mode=0640&mkdirs=1` into `/tmp/a/b/` | 201; stat reports `0640`, uid 0; download is byte-identical |
| `Range: bytes=10-19` | 206 with the right 10 bytes (the `Content-Range` header is checked by the local tests; the live driver read the header with the wrong case) |
| 32 MiB up and back | byte-identical (SHA-256), 11.8 s up, 16.8 s down |
| `?user=nobody` on upload | the file is owned by 65534:65534 |
| tar of a tree with a nested dir and a relative symlink into `/workspace` | 5 members; downloaded back with the same names and the symlink intact |
| tar with `../escaped` | 400 `E_FS_INVALID`; `/escaped` does not exist |
| `GET /v1/fs/tar?path=/etc` | 605 members, 305 of them symlinks, 2.9 MB, parsed by Python's `tarfile` |
| Upload a script with `mode=0755`, run it with exec | ran; its `ls` saw the tar's files. The image has no `python3` |

`openat2` is not used. In this agent's sandbox a seccomp filter returns `ENOSYS` for it (`Seccomp: 2` in `/proc/self/status`; `strace` shows the call returning `ENOSYS` on a 6.12 kernel), and other container runtimes may do the same. Extraction instead opens one plain path component at a time with `openat(O_NOFOLLOW)`, which gives the same confinement for single components and needs no recent syscall. Mutating each guard (no `O_NOFOLLOW`, accept `..`, accept any symlink target, skip the single-component check, never replace a planted symlink, accept devices) makes the hostile-archive test fail.

## lambox-init TCP tunnel in a MicroVM: 2026-12-10. Pass.
Image `lmv-init-tcp-arm64`. Driver: `python -m lambox_probe_driver.init_tcp`. The probe runs as the app on `127.0.0.1:9101`. Every request went to the daemon on 9100 with a platform token scoped to 9100 only, so a tunnel needs no token for its target port.

| Check | Result |
|---|---|
| Open a tunnel to 9101, send `GET /healthz` | opened in 0.04 s; `HTTP/1.1 200 OK`, body `ok` |
| 4 MiB down (`/echo/download`) on the same connection | 4,194,304 bytes, 0.08 s |
| 4 MiB up (`PUT /echo/upload`) on the same connection | the probe received 4,194,304 bytes with the SHA-256 of what was sent, 0.03 s |
| Both sides send eof | close 1000 |
| Tunnel to 9999, where nothing listens | 502 `E_TCP_CONNECT`, `Connection refused`, retryable |
| Three tunnels at once, one request each | all 200, all closed 1000 |
| A tunnel opened before suspend, used after resume | dropped: the client saw the connection end with no close frame. A new tunnel right after the resume worked |

The two 4 MiB transfers were the VM's first bulk data, so they ran inside the burst described under "Transfer speed" and are not a sustained rate.

### T11: what survives suspend and resume. Partly answered.
Survives: a running exec, its process and its output buffer (exec section above). Does not survive: a TCP tunnel's WebSocket (this section), and so, presumably, any WebSocket held across the suspend, exec streams included. Not separated: whether the platform cuts the connection at suspend or at resume. Meaning for the design: the CLI and SDKs reopen streams after a resume, from their last offsets for exec, and `lbx port-forward` reopens the tunnel for the next local connection.

### T17: the daemon's privileged work in the default capability set. Mostly answered.
As PID 1 and root in the VM, `lambox-init` switched an exec to `nobody` (supplementary groups dropped), gave an uploaded file to 65534:65534 with `fchown`, created process groups and signalled them, and extracted tars with `openat(O_NOFOLLOW)`, `mkdirat`, `symlinkat`, `linkat` and `futimens`. Nothing was denied. Not checked: `PR_SET_CHILD_SUBREAPER` (not needed while the daemon is PID 1) and a `capsh --print` listing.

### Transfer speed: a per-VM limit after a burst. Measured, cause not confirmed.
The daemon is not the limit. Release build on loopback: 459 MiB/s upload, 935 MiB/s download for 32 MiB. The guest is not the limit either: `dd` reads the uploaded file at 8.4 GB/s from page cache (1 vCPU, 512 MiB VM, 9.8 GB root disk).

Through the endpoint, a fresh VM made 8 MiB in the guest and moved it five times (`python -m lambox_probe_driver.xfer_order`):

| Order | Transport | Seconds | MiB/s |
|---|---|---|---|
| 1 | exec WebSocket | 0.09 | 88.9 |
| 2 | HTTP `GET /v1/fs/file` | 3.32 | 2.4 |
| 3 | exec WebSocket | 3.17 | 2.5 |
| 4 | HTTP | 4.19 | 1.9 |
| 5 | exec WebSocket | 3.17 | 2.5 |

A second VM that started with a 32 MiB upload ran at 2.7 MiB/s up and 1.9 to 3.7 MiB/s down from the start. So the first few MiB out of a VM move at the path's full speed, and after that transfers run at about 2 to 3 MiB/s (roughly 20 Mbit/s) over WebSocket and HTTP alike. The path from this host is not the cause, since the burst crossed it at 89 MiB/s. Open: whether the sustained rate scales with the VM's memory size (as CPU and network do for Lambda functions), whether upload and download share one budget, and how fast the burst refills. Meaning for the design: `lbx cp` of large trees will be slow at 512 MiB, so the CLI should show progress and a rate, and the docs should say that data the guest can fetch itself (from S3 or a registry) moves faster than through the endpoint.

## The lbx CLI end to end: 2026-12-10. Pass.
`tools/e2e/cli-e2e.sh lmv-init-tcp-arm64` with the release `lbx` binary: 17 of 17 checks passed against one VM (first reported as 18; corrected from the run's log the same day). `lbx run` returned a ready VM in 3 s (RUNNING, then the daemon's health and a token check). Checked: the token file is `0600`; `get` and `health`; `exec` output, exit status (7), separate stderr, `-i` stdin, `-e`, `--timeout` exiting 124; `cp` of a tree with a symlink up and back down, identical by `diff -r`; `port-forward` listening on `127.0.0.1` and reaching the app on 9101; a 30-second `exec` across `suspend --wait` and `resume --wait` exiting 0 with all 30 lines in order, after one automatic reconnect of its output stream; `terminate` deleting the token file.

A first run failed every WebSocket step: the AWS SDK enables rustls with `aws-lc-rs` and `tokio-tungstenite` enables `ring`, so rustls could not pick a process-wide provider and panicked. The SDK now gives its WebSocket connector an explicit `aws-lc-rs` config and installs no global provider (a unit test covers both).

## Daemon without a token: 2026-12-10. Pass, on the second design.
The daemon's per-VM bearer token was dropped. The platform's auth token for port 9100 is now the only credential, and the daemon checks who is on the other end of each connection (protocol draft, section 3). `tools/e2e/cli-e2e.sh lmv-init-peer2-arm64`: 19 of 19 checks pass (first reported as 21 of 21; corrected from the run's log). The two token-file checks are gone, and four are new:

- A probe running as `nobody` inside the guest called `GET /v1/ping` on the daemon and got `403 E_FORBIDDEN_PEER`, "the connection belongs to uid 65534, which a process in this guest runs as (pid 11, lambox-probe)". The root app made the same call and got `200`. (`tools/e2e/peer-check.sh` shows both answers.)
- A VM started with the plain AWS CLI and no run hook payload took `lbx exec` without any setup.

The first design failed open, and only the live run showed it. It refused a peer whose socket a process in the container held, and served one no process held, on the reasoning that the platform's proxy is outside the container. In the VM, root cannot read other users' `/proc/<pid>/fd` (no `CAP_SYS_PTRACE`), so the `nobody` probe's socket looked unheld and was served (`200 OK`, image `lmv-init-peer-arm64`). The local tests passed because there the daemon and its callers ran as one user. The rule now uses process uids from `/proc/<pid>/status`, which every user can read, and unit tests cover a container that runs a process as the proxy's uid.

## lbx as a SAM CLI plugin: 2026-12-10. Pass.
SAM CLI's plugin host code (`samcli/lib/plugins/launch.py` and `context.py` on its `feat/sam-dev-ldk` branch, commit `94d18561d`) launched `lbx` the way `sam dev` launches `ldk`: manifest api check, SAM CLI's own options split out of argv, context built and validated against SAM CLI's schema, `SAM_*` environment, SIGTERM forwarded. Nothing in SAM CLI mounts `sam microvm` yet, so `tools/e2e/sam_plugin_host.py` calls those functions directly, and `microvm_images` (the proposed schema addition, `CONTEXT-SCHEMA-ADDITION.md`) is added to the context SAM CLI built. `tools/e2e/sam-plugin-e2e.sh`: 10 of 10 checks pass against one VM.

- `sam microvm run --region us-west-2 --profile harold` with no image argument picked the template's only image (`Sandbox`) from the context, and with `SAM_OUTPUT_MODE=json` printed one `{"event":"ready",...,"logicalId":"Sandbox"}` line.
- samconfig's `[default.microvm_run.parameters]` (`idle_timeout = 120`, `max_duration = 900`) reached the VM: `GetMicrovm` reported `maxIdleDurationSeconds` 120 and `maximumDurationInSeconds` 900.
- `exec` output and exit status (7) passed through the host.
- A SIGTERM to the host, forwarded by SAM CLI's launcher, ended `lbx exec ... sleep 300` with status 143 within 15 s, and the `sleep` no longer ran in the VM.
- In json mode a failure printed `{"code":"E_AWS","event":"error","message":"ResourceNotFoundException: MicroVM not found: ..."}`.

IAM, found on the way: `RunMicrovm` without egress connectors gets `INTERNET_EGRESS` and needs `lambda:PassNetworkConnector` on `arn:aws:lambda:<region>:aws:network-connector:aws-network-connector:INTERNET_EGRESS`; a session policy without it failed with `AccessDeniedException`. The `HTTP_INGRESS` connector lbx always passes probably needs the same permission; not tested on its own. Document both in lbx's IAM permissions.

## The Python SDK end to end: 2026-12-10. Pass.
`sdks/python/.venv/bin/python tools/e2e/python_sdk_e2e.py lmv-init-peer2-arm64`: 14 of 14 checks pass against one VM (Python 3.12, boto3 1.44.22, websockets 17.4). `Microvms.run` returned a ready VM in 1.4 s. Checked: health; `Daemon.run` output, status 7 with stderr, stdin, a timeout as 124; upload, stat and a byte-identical 1 MiB download; tar up and down; `E_FS_NOT_FOUND` for a missing file; `forward(9101)` reaching the app and listening on loopback only; a 20-second command across `suspend` and `resume`, all 20 lines in order, with at least one automatic reconnect of the follower; terminate.

## The Python SDK's asyncio API end to end: 2026-12-10. Pass.
`sdks/python/.venv/bin/python tools/e2e/python_sdk_aio_e2e.py lmv-init-peer2-arm64`: 16 of 16 checks pass against one VM (Python 3.12, websockets 17.4). `AsyncMicrovms.run` returned a ready VM in 2.4 s. It checks the same things as the sync run above, plus two more. Ten `sleep 2` commands run with `asyncio.gather` all returned their own output. One `forward(9101)` carried five concurrent HTTP requests to the app with no errors. The suspend and resume ran as a task on the same event loop while the follower read the 20-second command. After the asyncio change to `daemon.py`, the sync run passed 14 of 14 again.

SDK finding, not platform: websockets before 14.1 drops frames that are still buffered when the daemon closes an exec stream. With websockets 13.0 and 14.0, a replay read through `asyncio.wait_for` returned the stdout frame and then the close, with no stderr and no exit event; 14.1 and later return all three. The 14.1 changelog lists the fix for both the asyncio and the threading clients, so the sync SDK was exposed too; its test passed on 13.0 by timing. The SDK now requires websockets 14.2, which also stops `close()` from blocking when the network is gone. The floor check also found that `requires-python = ">=3.9"` was wrong: boto3 1.43.35 needs Python 3.10.

## Credential renewal over 52 minutes: 2026-12-10. Pass.
`tools/e2e/renewal_probe.py lmv-broker-claude-arm64 --minutes 52`, one privileged VM with one session whose `aws` has `duration_seconds: 900`. Every 60 s for 52 polls it read the session's credentials from the endpoint, as an SDK does, and the execution role's from the metadata service. No poll failed.

- **Session credentials:** six, each with a new key and an expiry 15 minutes after its mint: 17:14:41, 17:24:43, 17:34:45, 17:44:47, 17:54:49, 18:04:52. Each was replaced on the first request with under 5 minutes left (4 m 58 s), so a client never saw one within 5 minutes of expiry. With the default 3600 s this is one mint every 55 minutes.
- **Execution role, in the metadata service:** the VM started with a key that expired 55 minutes after `LastUpdated` (16:59:39 to 17:54:39). The platform replaced it at 17:29:55, 30 minutes in and 25 minutes before expiry, with a new key expiring 18:24:55. Between replacements it rewrote the document without a new key: `LastUpdated` moved to 17:17:52 and again to 17:48:02, with the same key and expiry.
- **The broker across that rotation:** `AssumeRole` succeeded at every session renewal, before and after the execution role's key changed. The SDK's credential cache reads the metadata service again before the cached key expires, so the broker needs no refresh logic of its own.

## `lbx agent run --pr`: 2026-12-10. Pass.
`lbx agent run lmv-agents-arm64 --repo bnusunny/lambox --branch lmv/agent-pr-demo --pr`, after the test App gained Pull requests: read and write.

- The session's allow list added `api.github.com:443`, and its git token asked for `contents: write` and `pull_requests: write`.
- Claude Code wrote `docs/PR_DEMO.md` in 4 turns (12 s, $0.11). `lbx` pushed the branch, then opened [bnusunny/lambox#1](https://github.com/bnusunny/lambox/pull/1) from inside the session with that token: author `app/lmv-test-vendor-bnusunny`, base `main`, one file, with the task and the agent's summary as its description.
- The first run, minutes after the App's permission changed, failed at the clone: the vendor's token request got GitHub's 422 "The permissions requested are not granted to this installation." A few minutes later the installation showed `pull_requests: write` and the same command passed. `lbx` now adds a hint naming the permission to grant when a clone fails that way.

## `lbx ssh`: 2026-12-11. Pass.
One VM from `lmv-agents-arm64`, which had no `sshd`. The first `lbx ssh` installed `openssh-server` with `dnf` (dnf5 on AL2023 minimal rejects `-q`, so the install logs to a file instead), generated a host key, and started `sshd` on `127.0.0.1:2222`; `ss` showed it listening on loopback only.

- **Sessions:** a remote command as root (0.7 s for a later session), as `agent` (whose `!` password field was changed to `*`), an exit status (7) passed through, 20 MiB from the VM, and an interactive login with a real terminal (`/dev/pts/0`). The host key matched the one pinned through the daemon (`is known and matches the ED25519 host key`). After each session the key file was empty again. A user the VM does not have was refused before `ssh` started.
- **A bug found live:** the first sessions stopped right after key exchange (`Connection reset without closing handshake`). `lbx port-forward` carried the same login fine, which placed the fault in the stdin/stdout pipe: the tunnel relay never flushed its writer, and tokio's `stdout` buffers, so ssh never received the server's encrypted reply. The relay now flushes after each write; a regression test fails without it.
- `sshd` logs "'UsePAM no' is not supported in this build" on AL2023, and logins with keys work regardless.
- **`--config`** (a second VM): the printed entry worked with plain `ssh -F` and `scp`; a second `--config` reused the key (one line in the VM); `--revoke` emptied the VM's key file and deleted `~/.lambox/ssh/<id>/`, after which `ssh` refused to connect. `--revoke` against the terminated VM got a 502 from the endpoint and still deleted the local key.

## `lbx image`: 2026-12-11. Pass.
`tools/e2e/image_probe.py`, driving the `lbx` CLI with the probe build role and a static aarch64 `lambox-init`: 21 of 21 checks on the sixth run. The earlier runs found bugs in `lbx` and facts about the platform, all recorded in `IMAGES.md` §11:

- **Versions** are named `1.0`, `2.0`, ... and listed newest first. `UpdateMicrovmImageVersion` with a version that does not exist (`1`) answered success and changed nothing.
- **Idempotency tokens are remembered past a deletion.** A `CreateMicrovmImage` whose client token matched one used before, for an image since deleted, got `ResourceNotFoundException` naming the deleted image, repeatedly and minutes later. `lbx` now leaves the token to the SDK, which makes one per call.
- **Deleted images** stay in `ListMicrovmImages` as `DELETED` for a while; the name can be created again meanwhile.
- **INACTIVE versions** cannot be started: `RunMicrovm` answered "No active version found for MicroVM image ... and version 1.0". Marking the version `ACTIVE` again made it usable.
- **The last version** of an image cannot be deleted alone: "This is the last version. Please delete the entire image".
- **Builds:** 103 s each from request to `CREATED`/`UPDATED`, both Graviton builds `PENDING` then `IN_PROGRESS` after about 6 s. A build whose app exits without `lambox-init` failed in about 92 s with "MicroVM terminated during the ready lifecycle hook" on both builds, and the app's output was in `/aws/lambda-microvms/<name>`.
- **What passed:** `init`; `build` creating version 1 and then version 2 of the same image; `.dockerignore`; a VM from each version reading the image's own file (`run` and `run --image-version 1`); `versions` and `get`; `retire` and `restore`; the failed build's reasons and log lines; `logs`; `delete` asking first, deleting a version, and refusing the last one; deleting both images.

## Many agents at once (`lbx agent run --tasks`): 2026-12-10. Pass.
`lbx agent run lmv-agents-arm64 --tasks tasks.json --parallel 3 --repo bnusunny/lambox`, patch mode, three tasks: two on Claude Code, one on Codex, each asked to summarize one source file in a new doc.

- Three VMs started together; each session was ready 2 to 3 s after its `RunMicrovm` returned, and each task cloned onto its own branch (`lmv/agent-<name>-<id>`).
- The Claude Code tasks took 3 turns each (9 s, $0.13 and $0.14); the whole task, VM start to terminate, took 57 s. The Codex task took 88 s.
- All three patches apply on `main`, all three VMs were terminated, and the exit status was 0. The summary table listed each task's agent, result, time and patch.

## Egress TTL expiry, and `lbx agent run --agent codex`: 2026-12-10. Pass.
Image `lmv-agents-arm64`: lambox-init with TTL expiry, and Claude Code, Codex CLI and Kiro CLI 3.10.1 baked in (`image/probe/variants/agent`). Kiro's installer needs `unzip` and puts one 208 MB binary in root's `~/.local/bin`; the image moves it to `/usr/local/bin`.

- **TTL expiry** (`tools/e2e/egress_probe.py --ttl`, 25 of 25): github.com's address, learned from DNS, was reachable by address; 210 s later (its 60 s TTL, the 120 s grace and a 15 s sweep) the same connect was refused, and a new lookup allowed it again. The rest of the probe passed unchanged.
- **Codex through `lbx agent run`** (`--agent codex --repo bnusunny/lambox`, patch mode): `lbx` wrote `~/.codex/config.toml` in the session, and Codex (`us.openai.gpt-6-astra` on Bedrock) read `agent.rs` and wrote `docs/CODEX_DEMO.md`, 18,864 tokens. The patch applies on `main`; exit status 0.
- **Kiro through `lbx agent run`:** without `KIRO_API_KEY` in the caller's environment, `lbx` refuses before starting a VM; in the VM, `kiro-cli chat --no-interactive` without a key answers "Not logged in. Set the KIRO_API_KEY environment variable or run `kiro-cli login` first."
  - **With a key** (run by Harold from his terminal, `--agent kiro --repo bnusunny/lambox`, patch mode): the session (`egress: allow` with `*.kiro.dev:443`, `q.us-east-1.amazonaws.com:443` and `github.com:443`, no session role) was ready 8 s after `RunMicrovm` returned. Kiro CLI ran two commands and wrote `docs/KIRO_DEMO.md`; the 1.2 KB patch applies on `main`, and the VM was terminated. Kiro said it read only the first 200 of the file's 760 lines.
  - Kiro CLI also printed "Cannot open directory /local/p4clients/pkgbuild-const/.../ssl/certs to load OpenSSL certificates" (a build path baked into its Node runtime; TLS worked anyway) and "[sandbox] Sandbox is off" (its own sandbox; the session's fence is what limits it here).
- **Scheduled jobs and vault secrets:** a Kiro Crew script job can receive the key from the vault, but the gateway that runs it has no `harold` profile. Before the fix in `82342b1`, `lbx --profile harold` there silently fell back to the dev desktop's instance role in another account. A named profile now fails when it cannot be loaded.

## Codex CLI on Bedrock: 2026-12-10. Pass.
`tools/e2e/codex_probe.py lmv-broker-egress2-arm64`, one privileged VM. Codex was installed from npm as root (`@openai/codex`, codex-cli 0.176.0, 10 to 18 s). Then `codex exec` ran in a session `s-codex` (user `agent`) whose only network was `bedrock-runtime.us-west-2.amazonaws.com:443`, with the Bedrock-only session policy and `~/.codex/config.toml` naming the `amazon-bedrock-runtime` provider and `us.openai.gpt-6-astra`. 4 of 4 checks passed on the second run.

- **Credentials:** the session had no `auth.json`, no OpenAI or Codex key and no AWS key. Codex signed with the broker's container credentials: Bedrock named the caller `assumed-role/lmv-probe-session-role/lmv-s-codex`.
- **First run:** 401 from `/openai/v1/responses`: the role was not allowed `bedrock:InvokeModel` on `arn:aws:bedrock:us-west-2:048972532408:project/default`. Adding that resource to the session role's `lmv-probe-bedrock-openai` policy (`image/probe/iam/session-role-openai-policy.json`) fixed it.
- **Second run:** Codex wrote `fib.js`, ran it and answered `832040` in 5 s, 10,303 tokens.
- **Other traffic:** Codex also tried `chatgpt.com`, `ab.chatgpt.com`, `api.github.com` and `github.com`; the allow list refused them, and the task did not need them.

## `lbx agent run`: 2026-12-10. Pass (patch mode).
`lbx agent run lmv-broker-egress2-arm64 --repo bnusunny/lambox --git-vendor lmv-probe-github-vendor` with `lmv-probe-exec-role` and `lmv-probe-session-role`, and a task to write a three-bullet summary of `egress.rs` to a new file.

- The VM started, and the session (`egress: allow` with `bedrock-runtime.us-west-2.amazonaws.com:443` and `github.com:443`, Bedrock-only session policy, `contents: read` git token) was ready 3 s after `RunMicrovm` returned.
- The repository was cloned onto `lmv/agent-5bb53452`. Claude Code read `egress.rs`, listed `docs/`, and wrote `docs/AGENT_DEMO.md`: 4 turns, 16 s, $0.15 at list price.
- The changes came back as a 1.8 KB patch, which `git apply --check` accepts on `main`. The VM was terminated. Exit status 0.
- `--push`, run later with `--branch lmv/agent-push-demo`: the session got a `contents: write` token, Claude Code wrote `docs/PUSH_DEMO.md` in 5 turns (15 s, $0.12), and `lbx` committed it as "lbx agent" and pushed the branch. GitHub showed the branch at `07d09f2`, one commit ahead of `main`, with that one file; `lbx` printed the branch and compare links and terminated the VM.

## Allow-list egress: 2026-12-10. Pass.
`tools/e2e/egress_probe.py lmv-broker-egress2-arm64`, one privileged VM, one session `s-allow` (user `agent`) with `egress: allow` and `["github.com", "*.amazonaws.com:443", "1.1.1.1:443"]`, plus the Bedrock-only session role. 23 of 23 checks passed on the second run.

The first run failed 3 checks, all DNS through Node's resolver (c-ares) to a named server: `ETIMEOUT`. c-ares drops an answer whose source is not the server it asked, and the answer came from the session's resolver on 127.0.0.1. glibc (`getent`) accepted it. The fix is a `recvmsg4` program that shows the original server as the source (CREDENTIAL-BROKER §16).

- **Names:** `github.com` resolved and answered over HTTPS. `example.com` got `NXDOMAIN` (`getent` exit 2, curl exit 6). `bedrock-runtime.us-west-2.amazonaws.com` was reachable on 443 and refused on 80; `amazonaws.com` itself did not resolve.
- **Addresses:** `1.1.1.1` was reachable on 443 and refused on 80; `1.0.0.1` was refused. An address learned from DNS (github.com's) was reachable by address.
- **DNS bypass:** a query sent straight to 8.8.8.8 was answered by the session's resolver: `example.com` refused, `github.com` resolved. AAAA queries got no records, and an IPv6 connect was refused.
- **Unchanged:** the metadata service is refused, the credentials endpoint on loopback works, and the same user outside the session reaches `example.com`.
- **Claude Code** on Bedrock answered `832040` in 3 turns with only `*.amazonaws.com:443` allowed. Its only traffic was to Bedrock, with nonessential traffic off.
- **Runtime log:** the resolver's start line (`allow list (3 entries), resolver on 127.0.0.1:<port>`) and each refused name (`example.com`, `amazonaws.com`).
- The guest's `/etc/resolv.conf` lists `127.0.0.2` and then `169.254.53.53`.

## Claude Code on Bedrock on a real repository: 2026-12-10. Pass.
`tools/e2e/claude_repo_probe.py lmv-broker-git-arm64`, one privileged 512 MiB VM, one session `s-claude` for the user `agent` with both kinds of brokered credentials: `lmv-probe-session-role` narrowed to Bedrock, and `bnusunny/lambox` with `contents: read` through `lmv-probe-github-vendor`. 7 of 7 checks passed.

- **Task:** clone the private `bnusunny/lambox`, run the Node.js SDK's test suite with nothing skipped, without changing the repository, and report the counts.
- **Result:** Claude Code 2.1.341 (Sonnet 4.6 on Bedrock) cloned the repository at `6d74c9e`, found that the daemon tests skip without an lambox-init binary, set `LAMBOX_INIT_BIN=/usr/local/bin/lambox-init` (the VM's own daemon), and reported `tests=92 pass=92 fail=0 skipped=0`. That is the same count as on the development machine. 31 turns, 104 s, $0.45 at list price. No tracked file changed.
- **Credentials:** the agent's environment had no AWS key; the Bedrock SDK and git each found the broker on their own. The agent did no credential setup.
- **Fit:** `npm install`, `tsc`, 92 tests (which start their own lambox-init daemons on loopback) and Claude Code ran together in 512 MiB.

## Pushing to GitHub from a session: 2026-12-10. Pass.
`tools/e2e/git_push_probe.py lmv-broker-git-arm64`, one privileged VM with `lmv-probe-exec-role`, which may invoke `lmv-probe-github-vendor`. The vendor signs as the test GitHub App `lmv-test-vendor-bnusunny` (contents write, metadata read), installed on the private repository `bnusunny/lambox` only. Three sessions ran for the user `agent`: `s-push` (`bnusunny/lambox`, contents write), `s-read` (the same, contents read) and `s-elsewhere` (`bnusunny/aws-sam-cli`, which the App is not installed on).

12 of 12 checks passed on the third run. The first two failed on probe bugs: `git commit <path>` with an untracked file, a literal `{GIT}` in a plain string, and a read-back through `GET /repos/.../branches/<name>`, which answers 404 for a name with a slash; `GET /repos/.../git/ref/heads/<name>` does not.

- **Clone and push:** `s-push` cloned the private repository and pushed commit `28188f8a` to the new branch `lambox-probe/push-from-microvm`; GitHub had the branch at that commit. The probe deleted the branch afterwards.
- **Another repository:** from `s-push`, `git push https://github.com/bnusunny/aws-sam-cli.git` was refused by the broker ("not one of the session's repositories"), before anything reached GitHub.
- **Permissions reach GitHub:** `s-read` cloned, and its push got GitHub's 403 "Write access to repository not granted". The vendor's log shows GitHub granted `contents: write` to `s-push` and `contents: read` to `s-read`.
- **The App's reach:** for `s-elsewhere` the vendor passed on GitHub's 422 ("not accessible to the parent installation"), and git got no credential.
- Run by Harold from his terminal: Kiro Crew's git-publish policy does not let the agent run a program that pushes.

## The credential broker's git credentials: 2026-12-10. Pass.
`tools/e2e/git_probe.py lmv-broker-git-arm64`, one privileged VM with `lmv-probe-exec-role`, which may now invoke the stub vendor `lmv-probe-git-vendor` (`image/probe/iam/create-git-vendor.sh`). The stub mints random tokens that live 7 minutes and refuses any `*/denied` repository. Four sessions ran for the user `agent`: `s-git` (github.com, `org/app` and `org/tools`), `s-other` (`org/lib`), `s-denied` (`org/denied`) and `s-plain` (no git).

20 of 20 checks passed on the second run. The first run gave `s-git` an `org/denied` repository too, and the vendor, which is asked once per host for all the session's repositories, refused the whole host: the broker behaved as designed and the probe was changed.

- **Configuration:** `git config --show-origin` in `s-git` shows two `command line` entries for `credential.https://github.com.helper`: the empty reset, then `/usr/local/bin/lambox-init git-credential`. `s-plain` has no `GIT_CONFIG_*` or `LAMBOX_CREDS_*`, and `s-git` has no AWS endpoint.
- **git credential fill** returned `username=x-access-token`, the stub's token and `password_expiry_utc` for `org/app.git`. A second fill and one for `org/tools` came from the cache. `org/lib` got nothing ("not one of the session's repositories"), `gitlab.com` had no helper, and `s-denied` saw the vendor's refusal in git's output.
- **Real HTTPS:** `git ls-remote https://github.com/org/app.git` with `GIT_CURL_VERBOSE` got a 401, sent `Authorization: Basic <redacted>` with the stub's token, and failed with "Authentication failed", as a stub token should.
- **Refusals:** `s-git`'s token from `s-other` ("pid 64 is in /lambox/s-other, not the session's cgroup") and from the same user outside any session ("pid 67 is in /").
- **Renewal:** 126 s after the first mint, with 4 m 54 s left, the next fill got a new token. After a suspend and resume, a new one again. After `DELETE`, the helper cannot read the token file.
- **Logs:** the runtime log has each mint and refusal and no token. The vendor's log shows the request `{'host': 'github.com', 'repositories': ['org/app', 'org/tools'], 'permissions': {'contents': 'read'}, 'session': 's-git', 'microvm_id': 'microvm-74413983-...'}`.

## The credential broker's AWS credentials: 2026-12-10. Pass.
`tools/e2e/broker_probe.py lmv-broker-claude-arm64`, one privileged VM with `lmv-probe-exec-role`, which may now assume `lmv-probe-session-role` (`image/probe/iam/create-session-role.sh`). The session role may call two Claude profiles and `s3:ListAllMyBuckets`. Two sessions ran for the same user `agent`:
- **`s-agent`:** the session role with a session policy allowing Bedrock only.
- **`s-wide`:** the same role with no session policy.

19 of 19 checks passed on the second run. The first run failed two checks on a bug in the driver's signing helper, which gave curl the service name as an extra URL. In that run S3 still answered `AccessDenied` for `s-agent`, and CloudTrail showed the denial.

- **Environment:** a session exec sees `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE`, `AWS_CONTAINER_CREDENTIALS_FULL_URI`, `AWS_DEFAULT_REGION` and `AWS_REGION`, and no key. The token file is `400 agent`.
- **Identity:** with credentials from the endpoint, STS reported `assumed-role/lmv-probe-session-role/lmv-s-agent` (and `.../lmv-s-wide`). The metadata service stayed refused to the session.
- **Narrowing:** `ListBuckets` was 403 for `s-agent`, whose session policy took it away, and 200 for `s-wide`.
- **Refusals,** each logged with its reason:
  - `s-agent`'s token used from `s-wide`: "pid 105 is in /lambox/s-wide, not the session's cgroup";
  - the same user outside any session: "pid 120 is in /";
  - root: "the connection belongs to uid 0, not the session's 1000";
  - another user, who could not read the file: "no session has this token".
- **Claude Code** 2.1.341 ran in `s-agent` with only its Bedrock settings in the request's environment. Its AWS SDK found the endpoint on its own, and it returned `832040` in 3 turns (19.8 s, $0.02 at list price).
- **Resume:** after a suspend and resume, the endpoint served new credentials (a different key id, a later expiry): the `/resume` reset works. Renewal near expiry was observed later, in "Credential renewal over 52 minutes".
- **Delete:** after `DELETE`, the token is refused and its file is gone.
- **Runtime log:** it has each mint and each refusal, and no credential value.
- **CloudTrail:**
  - `AssumeRole` by `lmv-probe-exec-role/Lambda-microvmsExecutor-microvm-b33a2f77-...` (this run's VM), with `sourceIdentity` `lmv-s-agent`, tags `lambox:session` and `lambox:microvm`, and the session policy.
  - A `ListBuckets` `AccessDenied` for `assumed-role/lmv-probe-session-role/lmv-s-agent` with `sourceIdentity` `lmv-s-agent`. That event is matched by session name, and both runs' `s-agent` were denied, so it may be the first run's.

## Sessions in lambox-init: 2026-12-10. Pass.
`tools/e2e/session_probe.py lmv-init-sessions2-arm64 lmv-init-sessions-default-arm64`: 30 of 30 checks. The two images are built from one zip, the first with `ALL` and the second without. What was checked:
- **The privileged VM:**
  - Health lists `sessions`.
  - A session exec, and its children, run as the session's user (`nobody`) in `/sys/fs/cgroup/lambox/<id>`, with `LAMBOX_SESSION` set and `NoNewPrivs` 1.
  - `open` refuses the metadata service and keeps other egress (Lambda 403) and DNS. The same user outside any session still reaches the metadata service, so the fence is the session's.
  - `none` refuses a connect to `1.1.1.1` (curl exit 7) and every name lookup, and keeps loopback (the daemon's `/v1/health` answers).
  - A session process cannot leave its cgroup, detach the programs, or call the daemon's `/v1/*` (`E_FORBIDDEN_PEER`).
  - `PUT` again with the same spec returns the same session; a different spec is `E_SESSION_CONFLICT`; a different `user` on a session exec is refused.
  - `DELETE` killed a running `sleep 300` in the session (result `signaled`, `KILL`) within 6 s, and removed the cgroup. After it, an exec in that session is `E_SESSION_NOT_FOUND`.
  - After a suspend and resume, the remaining `none` session was still listed, still refused egress and still allowed loopback.
- **The default VM:** health has no `sessions`, and `PUT` is 501 `E_SESSION_UNFENCED` ("no cgroup v2 hierarchy at /sys/fs/cgroup"). Nothing was created.

Found on the way: the guest's `/etc/resolv.conf` names `127.0.0.2`, a resolver on loopback that forwards out. The first build's `none` allowed loopback, so names still resolved, which is a way out through DNS queries. `none` now also refuses port 53 on loopback (`lambox-bpf`, tested in its interpreter and live). The driver also gained a connect to a literal address, because with DNS refused a URL with a host name fails at resolution (curl exit 6) before any connect.

## Claude Code on Bedrock in a MicroVM: 2026-12-10. Pass.
`tools/e2e/claude_probe.py lmv-agent-claude-arm64`, one privileged VM with `lmv-probe-exec-role` (inline policy `lmv-probe-bedrock`: invoke two Claude inference profiles).
- Claude Code 2.1.341 ran headless as a non-root user. With the metadata service fenced from it, it took its AWS credentials from a root-owned container-credentials endpoint and called Bedrock (`us.anthropic.claude-sonnet-4-6`).
- It wrote and ran a program, and gave the right answer in 3 turns (5.5 s, $0.10 at list price).
- After a suspend and resume it did a second task in 2 turns (2.3 s, $0.03).
- The image build installed Node 22 and Claude Code with `dnf` and `npm` over the build's default egress.
- Details in `CREDENTIAL-BROKER.md` §10.

## The Node.js SDK end to end: 2026-12-10. Pass.
`node tools/e2e/node_sdk_e2e.mjs lmv-init-peer2-arm64`: 17 of 17 checks pass against one VM (Node 24.21, `@aws-sdk/client-lambda-microvms` 3.1188, `ws` 8.23). Two runs; the second was after a code path was removed, see below. `Microvms.run` returned a ready VM in 2.5 to 2.6 s.
- The checks are the asyncio driver's: ten concurrent commands, five concurrent connections through one forward, and a 20-second command across suspend and resume with all 20 lines and at least one reconnect.
- New check: an upload sent as a stream, without a length (`Transfer-Encoding: chunked`), crosses the platform endpoint intact (1 MiB).
- The platform answers a WebSocket upgrade that offers `lambda-microvms.authentication.<token>`, `lambda-microvms` and `lambda-microvms.port.9100` with one of them. The `ws` library requires that; an SDK fallback for a server that picks none was never used and was removed.

## Privileged mode and the metadata service: 2026-12-10. Mostly answered.
Question: with `additionalOsCapabilities: ["ALL"]`, can `lambox-init` stop unprivileged processes from reaching the metadata service, where the platform puts the execution role's credentials (KeplerPlatformDocs `kma/credentials-and-tokens.md`: KMA pushes them through Firecracker MMDS)? That decides whether a dispatcher in `lambox-init` can be a boundary for virtual functions. `tools/e2e/priv_probe.py` against `lmv-init-priv-arm64` (`image/probe/variants/priv`, built with `ALL`), with `lmv-init-peer2-arm64` as the unprivileged comparison. No execution role, so no credentials were present; what was measured is reachability. Two runs, one VM each (plus one comparison VM).

- **Capabilities.** Default image: `lambox-init` (PID 1, root) has `CapEff` `a80425fb`, 14 capabilities, Docker's default set: no `NET_ADMIN`, `SYS_ADMIN` or `SYS_PTRACE` (this explains T17's missing `CAP_SYS_PTRACE`). Privileged image: `000001ffffffffff`, all 41, and a root exec gets the same. A `nobody` exec has `CapEff` 0 in both. `uid_map` is `0 0 4294967295`: no user namespace, so container uids are the VM's uids and root's capabilities are real.
- **`NoNewPrivs: 1`** on `lambox-init` and on every exec, in both images. The platform sets it, it is inherited and cannot be cleared, so a setuid binary cannot raise a process's privilege. The privileged image has no setuid or setgid files and no `sudo` or `su`.
- **The metadata service** is at `169.254.169.254`, behind a static route on `eth0`. It answers IMDSv1 with 401 ("No MMDS token provided") and serves IMDSv2: a `PUT /latest/api/token` gives a 48-byte token, and the listing then shows `placement/` and `tags/`. `iam/security-credentials/` is 404 with no role. `nobody` gets a token and a 200 like root. `lambox-init`'s environment holds no credential variables (only the image ARN, name, version and `AWS_REGION`).
- **Netfilter cannot fence by uid.** No `/lib/modules` and no kernel config in the guest. `nft add table inet` fails with "Operation not supported"; an `ip`-family table can be created, but a `meta skuid` rule in it was not tried. `iptables -m owner` fails ("Extension owner revision 0 not supported").
- **Policy routing can.** As root with `CAP_NET_ADMIN`: `ip route add prohibit 169.254.169.254/32 table 100` and `ip rule add pref 100 uidrange 1-4294967294 lookup 100`. Results:
  - `nobody` can no longer connect to the metadata service (curl exit 7 on the token `PUT`), and root still gets a token and a 200.
  - `nobody` keeps other egress: DNS resolves through `169.254.53.53`, and the public Lambda endpoint answers 403.
  - `nobody` cannot delete the rule or flush the table ("Operation not permitted").
  - The rule and the route survived a suspend and resume, and both results were the same afterwards.
- **A network namespace** (`ip netns add`) also works as root in the privileged image and has no route to the metadata service. It has no route to anything else either: NAT would need netfilter. That fits a code-mode script whose only way out is the functions socket, and nothing else.

What the source says (read 2026-12-10):
- **Privileged mode is a runc flag set by KCOA.** `additionalOsCapabilities` reaches the in-guest container agent's `RunContainer` (KeplerContainerOrchestrationAgent `src/handlers/run_container.rs`). `Capability::All` adds five spec options: `Privileged`, `AllDevices`, the host's device nodes, a cgroup namespace, and a writable cgroupfs at `/sys/fs/cgroup`. Every container gets `HostNetworking`, which is why the routing rule covers the app and the VM alike.
- **What `Privileged` does** (KeplerContainerUtilities-Rust `crates/containerd/src/oci/spec_opts.rs`, `apply_privileged`): it grants all capabilities, clears masked and read-only paths, removes the seccomp profile, empties the AppArmor and SELinux labels, and makes sysfs and cgroup mounts writable. It does not touch `noNewPrivileges`.
- **`NoNewPrivs: 1` comes from the default spec** (`crates/containerd/src/oci/spec.rs`, `default_process`): `no_new_privileges(true)`, with containerd's 14 default capabilities. Those are exactly the 14 measured in the default image. The container keeps its own PID, mount, IPC and UTS namespaces.
- **The guest kernel is Firecracker's CI config.** `microvm-kernel-ci-aarch64-6.1.config` (copies in EC2SidecarFirecracker and EC2CTS-Firecracker) matches everything measured:
  - `NF_TABLES=y` and `NF_TABLES_IPV4=y`, but `NF_TABLES_INET` and `NF_TABLES_IPV6` are not set, and neither is `NFT_REJECT`.
  - `NFT_COMPAT=y` and legacy `IP_NF_IPTABLES`, `IP_NF_FILTER` and `IP_NF_TARGET_REJECT` are built in, but `NETFILTER_XT_MATCH_OWNER` is not set.
  - `MODULES` and `IKCONFIG` are not set, so nothing can be loaded and there is no `/proc/config.gz`.
  - `IP_MULTIPLE_TABLES=y`, which is why the uid routing rule works.
  - `CGROUP_BPF=y` and `BPF_SYSCALL=y`, so a `cgroup/connect4` program is another possible fence.
- **The same kernel family, probed by another team.** LNCEgressControlsPOC (`gateway-poc/evidence/m1a/SUMMARY.md`) probed the fleet guest kernels 6.1.188 and 6.18.51 and found the same base: an `ip`-family nft rule with `meta mark set` passes, and `inet` fails. Since `meta` works in the `ip` family, a `meta skuid` rule in an `ip`-family output chain should work, with `drop` because `reject` is not built. It does: see the fence probe below.
- **Another team's notes on the same kernel** (AWSWaypointIsobarMetaRepo `docs/NOTES.md`, kernel `6.1.189-236.400.amzn2023.aarch64.microvm`): Landlock ABI 2, so no network rules; no `/dev/net/tun`; and "credentials resolved before a MicroVM snapshot survive it. The first MicroVM read S3 as the *build* role". So the metadata service serves the build role's credentials during the image build. Anything that caches credentials before the snapshot keeps the wrong identity.
- Not found: the MicroVMs guest kernel's own config or build package. The match with Firecracker's CI config rests on the measured behaviour and on the LNC team's statement that the fleet kernels come from that base.

Meaning for the design: in a privileged image, `lambox-init` can install the routing rule at boot, before the snapshot, so that only root reaches the execution role's credentials. Agent code then runs as a non-root uid, and the dispatcher becomes a real boundary. Not checked yet, and needing an execution role: that the credentials do appear at `iam/security-credentials/` and refresh; that runtime log delivery to CloudWatch still works with the rule in place (the routing rule applies to the whole VM network namespace, including any non-root platform agent that reads MMDS); and whether MMDS also answers on an IPv6 address.

## Metadata fences: nftables and cgroup BPF: 2026-12-10. Pass.
`tools/e2e/fence_probe.py lmv-init-priv2-arm64`, one VM of the privileged image (`ALL`). The image now also builds `bpf-fence` (`image/probe/variants/priv/bpf-fence.c`), a loader that makes raw `bpf(2)` calls with hand-assembled instructions, because the guest has no BTF and no JIT. `mdcheck` reports the IMDSv2 token `PUT`, the GET, the same through `::ffff:169.254.169.254`, and the public Lambda endpoint. curl exit 7 is a refused connect and 28 a timeout. No execution role.

- **cgroups.** The guest uses cgroup v2 (`cgroup2fs`). The container's cgroup namespace puts it at `/`, with no controllers in `cgroup.subtree_control`. `/sys/fs/cgroup` is writable by root only (`755`, `cgroup.procs` `644`).
- **nftables fence.** `table ip` with an output chain and `ip daddr 169.254.169.254 meta skuid != 0 counter drop` loads; `counter` works.
  - Root still gets 200.
  - `nobody` times out (exit 28) on both the IPv4 address and the IPv4-mapped address, and the Lambda endpoint still answers 403.
  - `nobody` cannot flush the ruleset or delete the table ("Operation not permitted").
- **BPF fence.** `cgroup/connect4` and `cgroup/connect6` programs load and attach to `/sys/fs/cgroup/lamboxfence` (`BPF_F_ALLOW_MULTI`). They stay attached after the loader exits.
  - Root and `nobody` outside the cgroup reach the metadata service (200).
  - Root and `nobody` inside it are refused at connect (exit 7), the IPv4-mapped form included, and keep other egress (Lambda 403).
  - A `nobody` process in the cgroup cannot move itself out (writing `/sys/fs/cgroup/cgroup.procs`: "Permission denied") and cannot query or detach the programs ("Operation not permitted").
- **The uid helper.** `bpf_get_current_uid_gid` is allowed in `cgroup/connect4` programs (the verifier accepted it), so a BPF fence could also decide by uid.
- **Suspend and resume.** With both fences on, both were still present after a suspend and resume (ready 1.2 s after `ResumeMicrovm`). The results were the same: `nobody` outside the cgroup timed out through nft, both users inside the cgroup were refused through BPF, and root outside got 200.

Meaning for the design: three fences work in a privileged VM: uid policy routing, an nft `meta skuid` drop, and a cgroup BPF refusal.
- The routing and nft fences decide by uid.
- The BPF fence decides by cgroup, so it can confine an agent's commands even when they run as root. That root would still have to be denied the capabilities to leave the cgroup or detach the programs; the measured case is a non-root process.
- BPF also refuses at connect time, so a call fails at once rather than timing out.
- Per-session egress policy (allow lists, the functions socket only) fits BPF: one cgroup per session, each with its own program.

## The execution role in the guest: 2026-12-10. Mostly answered.
`tools/e2e/role_probe.py lmv-init-priv2-arm64 --role arn:aws:iam::048972532408:role/lmv-probe-exec-role`, one privileged VM. The role (`image/probe/iam/create-exec-role.sh`) trusts `lambda.amazonaws.com` and may only write runtime logs. `Microvms.run(execution_role=...)` passes `executionRoleArn`, and `GetMicrovm` reported it back. The driver printed field names and timestamps only, never key values.

- **Where the credentials are.** `GET /latest/meta-data/iam/security-credentials/` (IMDSv2) lists one role named `execution_role`. That is a fixed name, not the IAM role's. The document has the EC2 shape: `Code` `Success`, `Type` `AWS-HMAC`, `LastUpdated`, `AccessKeyId`, `SecretAccessKey`, `Token` and `Expiration`. So any AWS SDK's IMDS credential provider finds them. `lambox-init`'s environment still holds no credential variables.
- **Lifetime.** `LastUpdated` 14:04:34Z, `Expiration` 14:59:34Z: 55 minutes. A suspend and resume a few minutes later left both unchanged. When the platform refreshes them was not observed; that needs a VM kept past `Expiration`.
- **Identity.** `GetCallerIdentity`, signed in the guest with `curl --aws-sigv4`, returned `arn:aws:sts::048972532408:assumed-role/lmv-probe-exec-role/Lambda-microvmsExecutor-microvm-e5509ee4-10ed-39ad-b8ff-621530cb`. The role session name is `Lambda-microvmsExecutor-` plus the MicroVM id, cut off at the 64-character session-name limit (the last 4 hex digits of `...621530cbc43c` are gone). The same identity came back after the resume. Meaning: a function behind an `AWS_IAM` function URL, or anything reading CloudTrail, can tell which VM called it from the session name, and the guest cannot forge it. Matching has to use the truncated id, 28 hex digits.
- **Fences with real credentials.**
  - With the nft fence, root read the credentials and `nobody` timed out at the token.
  - Root inside the BPF-fenced cgroup was refused at connect.
  - With the routing fence, `nobody` was refused, and still was after the resume.
- **Runtime logs are unaffected.** Markers written to `lambox-init`'s stdout with no fence, with the nft fence, with the routing fence and after the resume all reached CloudWatch, in group `/aws/lambda-microvms/<image name>` and stream `<date>[<version>]<microvm id>`. Log delivery does not go through the guest network path the fences change. KeplerPlatformDocs describes it as FluxPump over vsock, with its own credentials.
- **No IPv6 metadata address.** A token `PUT` to `fd00:ec2::254` fails (exit 7). The guest has no route for it, so the IPv4 fences cover the service.

## The endpoint's request rate: 2026-12-12. Answered, with a gap.

Lambda MicroVMs limits requests per second per MicroVM, and the limit cannot be raised: 40 at 4 vCPU / 8 GB and 160 at 16 vCPU / 32 GB ([Lambda quotas](https://docs.aws.amazon.com/lambda/latest/dg/limits.html), "Per-MicroVM throughput"). Over it, the platform answers 429 `Rate limit exceeded`, with no daemon error body. Concurrent connections are limited separately, to at least 150 per VM.

Measured on one 512 MiB VM (`lmv-ghcr-base-test`) from a Cloud Desktop, with health requests, a 30 s rest before each test:

| Test | Refused |
|---|---|
| 60 at once | 2 of 60; the first refusal at request 33 |
| 2 per second for 15 s | 12 of 30 |
| 4 per second for 15 s | 2 of 60 |
| 8 per second for 15 s | 0 of 120 |
| 16 per second for 15 s | 75 of 240 (about 11 per second accepted) |
| 60 at once again | 17 of 60, from the first request |

- **Small VMs have little headroom.** A 512 MiB VM sustained about 8 to 11 requests per second with a burst of about 30. The refusals are not a simple rate: 2 per second lost 40%, 8 per second none.
- **Overload lingers:** after the 16 per second test, 30 s of rest was not enough for a burst.
- **What it means for clients:** each `run` costs three requests (start, the output WebSocket, ack). Ten commands at once on one VM refused requests in every 10-way round of a probe, where 5 at once never did.
- **CI saw something else:** in the e2e workflow (512 MiB VMs, several VMs in the account at once), the same ten-command check failed with 60 s timeouts and closed connections rather than 429s. It may be the same limit, holding or dropping a connection instead of refusing it. Not shown.

**WebSocket frames do not count against it.** On one 512 MiB VM, a health "detector" sent 3 requests a second for 30 s while one exec stream carried frames at a set rate, after 60 s of rest each time (`tools/e2e/frame_probe.py`, 2026-12-12):

| Phase | Frames per second on the stream | Detector requests answered |
|---|---|---|
| baseline, no stream | 0 | 90 of 90 |
| output (daemon to client) | 9.8, 45.0, 138.2 | 90 of 90 each |
| stdin (client to daemon) | 10.0, 50.0, 199.8 | 90 of 90 each |
| baseline again | 0 | 90 of 90 |

Every stream ran to its exit. If frames counted, 200 a second would be about 20 times the budget. So the limit counts requests (each HTTP request and each WebSocket upgrade), not the frames on an open socket. Not tested: byte volume (the frames were 2 bytes; transfer speed has its own limit, above), and many streams at once. The output phase reached 138 frames a second, not 200, because the command, a shell loop calling `date` and `sleep`, could not write faster.

The SDKs retry the 429 and a stalled attempt since then (`PROTOCOL-DRAFT.md` §5, "Client retries"). With that, the same probe on a fresh 512 MiB VM had no failed operation in three rounds each of 10 and 20 at once, where before it lost up to 9 of 10 and 20 of 20. The retries cost time: at 20 at once, full runs took a median of 2 to 7 s and at most 11.5 s, and the slowest single start 23.8 s.

## T24: what resets the idle timer. Pass.
2026-12-13, image `lmv-init-sessions2-arm64` (lambox-init, probe as the app on 9101), 512 MiB ARM_64, `us-west-2`, `maxIdleDurationSeconds` 60, `suspendedDurationSeconds` 3000. One VM per case, all started together. The driver is `tools/e2e/idle_probe.py`: it opens the held connection through the platform endpoint as soon as each VM is ready, polls `GetMicrovm` every 5 s for 300 s, and reports when the state first left `RUNNING`. Times count from the moment the connections were opened (a few seconds after `RUNNING`).

| Case | Held connection and traffic | Result |
|---|---|---|
| quiet (control) | nothing | `SUSPENDED` at 62 s |
| (a) tunnel, no traffic | `/v1/tcp?port=9101` WebSocket, library pings off | `SUSPENDED` at 68 s |
| (b) slow stream | the same tunnel carrying one byte every 20 s (the body of a slow upload) | `RUNNING` for the whole 300 s |
| (c) exec stream, no output | `sleep 3000` on its stream WebSocket, library pings off | `SUSPENDED` at 78 s |
| (a) with pings | tunnel, WebSocket ping frames every 20 s (the `websockets` default) | `RUNNING` for 300 s |
| (c) with pings | exec stream, pings every 20 s | `RUNNING` for 300 s |
| (d) health | `GET /v1/health` every 20 s, no held connection | `RUNNING` for 300 s |

What follows:
- An open connection alone does not count as activity. Traffic on it does: data frames (b) and WebSocket ping frames. The platform sees the frames of a proxied WebSocket.
- A plain request every 20 s (d) holds the VM, with no connection to keep open. That is the cheapest mechanism, and the one the SDKs use (`keepalive`).
- Pings are a side effect to know about: the Python SDK's WebSocket library (`websockets` 15 and later) pings every 20 s by default, so a Python exec or tunnel that is held open keeps the VM running by itself. The Node (`ws`) and Rust (`tokio-tungstenite`) SDKs send no pings, so there the same held connection does not.
- Suspension came 2 to 18 s after the 60 s limit, as in T10.
- Two runs: quiet, tunnel, slow stream in the first; the exec cases, tunnel with pings and health in the second. The exec case of the first run was void (the image's daemon had no start-on-stream route, so the driver's connection failed with 404 and the VM idled); the driver then used `POST /v1/exec` followed by the stream, and the second run's result is the one above. Not tested: data from the guest to the client as the only traffic (the slow stream sends from the client), intervals between 20 s and the limit, and idle limits other than 60 s.

## T25: the SDK keepalive, and a forward across a suspend. Pass.
2026-12-13, image `lmv-init-sessions2-arm64`, one 512 MiB VM, idle limit 60 s, auto-resume on. Driver: `tools/e2e/keepalive_probe.py` (Python SDK, `Microvms.daemon(id, keepalive=20)`).

| Check | Result |
|---|---|
| Keepalive 20 s, nothing else in use, 180 s | `RUNNING` at every 10 s poll |
| `close()` the keepalive, same VM | `SUSPENDED` after 67 s |
| First forwarded connection after that idle suspend | answered in 0.6 s (the request resumed the VM) |
| A connection held open, then `SuspendMicrovm` | the next use of it failed with `ConnectionResetError` (RST), not a clean end |
| A new connection through the same forward after that suspend | answered in 0.6 s, VM `RUNNING`, no reopening |

- `lbx port-forward` gave the same on a second VM (a connection held across an explicit suspend: reset; a new connection: `ok` in 5.5 s). That run used the build with the reset change.
- The resume time of the first request varies: 0.6 s here and 5.5 s and 7.1 s in other runs, each after an explicit suspend a few seconds earlier. Not explained.
- A first run of the driver held a forward connection open while waiting for the idle suspend, and the VM never suspended in 240 s: the Python SDK's tunnel sends a WebSocket ping every 20 s (T24), which counts as activity. The driver now waits for the idle suspend with no tunnel open and uses `SuspendMicrovm` for the held-connection check.
- Not tested live: the Node and Rust keepalives and forwards (their tests run against a real `lambox-init` and a connection cut, not a VM), the asyncio client, and an idle limit other than 60 s.

## Tags on MicroVMs, and image version descriptions (2026-12-13)

- `RunMicrovm` has no `tags` member (SDK `aws-sdk-lambdamicrovms` 1.26.0, AWS CLI 2.41.1: `run-microvm --tags` is "Unknown options"). `GetMicrovm` and `ListMicrovms` return no tags. `TagResource` takes only function, layer, code-signing-config, event-source-mapping, capacity-provider, network-connector and runtime ARNs: the pattern in its `ValidationException` has no microvm, and a MicroVM ARN of the form `arn:aws:lambda:us-west-2:ACCOUNT:microvm:ID` was refused. So a VM cannot be tagged, and `lbx run --tag` is not built.
- An image version has its own description: `UpdateMicrovmImage` stores it on the new version and `ListMicrovmImageVersions` returns it per version. A 1,200-character description was accepted. `lbx image ensure` keeps its build fingerprint there.

## Repeat or extend next
1. T2 and CloudTrail: ask whether `RunMicrovm` is a data event and whether `runHookPayload` is masked, or enable MicroVM data events on a trail we own.
2. T4: long idle and token expiry. T5: the reverse scoping case. T3: sizes of 100 MiB and more.
3. T16 zstd and private ECR, after the build role gains ECR permissions.
4. T13 from inside the guest, which needs the shell or an exec route.
5. T23 with a VPC connector and a peer host.
6. Timing of suspend, resume and run, measured in the driver.
7. Transfer speed: rerun `xfer_order` with a 2048 MiB VM, with upload and download interleaved, and after an idle pause, to learn whether the sustained rate scales with memory, whether the directions share a budget, and how the burst refills. Ask the MicroVMs team whether a per-VM network limit is documented.
8. T11: send on a held WebSocket while the VM is `SUSPENDED` (before resuming) to learn whether the cut happens at suspend or at resume, and check an exec stream the same way.

## `lbx sync` against a real VM: 2026-12-14

One 512 MiB arm64 VM from an image built with `lbx image ensure` on this branch's `lambox-init` (feature `fs-manifest`), account 048972532408, us-west-2. A tree of 44 entries (40 small files, a symlink, an executable, a `.gitignore`, an ignored `node_modules` and a `.git`).

- First round: 42 entries, 330 bytes, 2 requests (manifest, tar), 0.08 s. `node_modules` and `.git` stayed out, the symlink and the executable bit arrived intact.
- Same tree again: 1 request (the manifest, 6 ms in the VM), nothing sent. After editing one file: 2 requests, only that file (8 bytes).
- `--watch --delete` through an edit, a delete and a new directory with a file: each change was one round of 2 requests and sent only the changed paths.
- Suspend and resume: after `lbx suspend --wait` (state SUSPENDED), an edit and a delete made the next round resume the VM by itself (auto-resume on). That round took 0.55 s against 0.01 s on a running VM and made 3 requests (manifest, remove, upload); the files were right in the VM.
- Ctrl-C printed the summary and exited 0.
- An older daemon (`lmv-start-stream-test`, `lambox-init` 0.0.1, no `fs-manifest`): the first round sent all 41 files in 1 request with the note on stderr, `--watch` sent only a later edit (12 bytes), and `--delete` exited 2 with the rebuild hint.
- Cleanup: both VMs terminated, the test image deleted. One 5 MB build-context zip per image build remains under `probe/lmv-images/` in the probe bucket; the agent cannot delete S3 objects.
- A first image build with the default key prefix failed with "Access denied when fetching artifact from S3": the build role `lmv-probe-build-role` reads only under `probe/lmv-images/`.
