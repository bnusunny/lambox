# Test plan for the untested platform assumptions

Status: draft, 2026-12-09. Nothing has been run. Every result below is a question, not a finding.
Purpose: answer, with live MicroVMs, the assumptions that `PROTOCOL-DRAFT.md`, `SUPERVISOR-AND-HOOKS.md`, the base image plan and the CLI design rest on, before the protocol is frozen.

## 1. Rules for the live tests

- Use a dedicated test account (not production, not a shared team account), one region first, small VM sizes (the smallest class), short `--max-duration` on every run, and terminate everything at the end of each test. The test driver records every VM and image it creates and reports leaks.
- Least privilege. Read-only calls first. The driver needs: the MicroVM APIs on this account, an S3 bucket for build artifacts, `iam:PassRole` for a build role and an execution role, and ECR read for the private-image test. Creating the roles is a one-time setup done by the account owner, not by the driver (role creation is blocked in the agent sandbox). Credentials come through the credential-vending tool with the exact action list at the time of the run.
- Measure, do not infer. Each test states the observable and the pass condition up front. A result that cannot be traced to a logged observation is reported as inconclusive. A 200 is not evidence that our code ran: check the positive marker (for example the daemon's own counter).
- Record the date, region, API version, base image version and the exact request and response for each result, as `PLATFORM.md` in microvms-agentd does. Results go into a dated `PLATFORM-FINDINGS.md` in this directory.
- Nothing in this plan changes shared infrastructure. Builds create images, which have a minimum retention charge (third-party figure, UNVERIFIED), so reuse images across tests.

## 2. The probe

Built 2026-12-09 (`crates/lambox-probe`, driver in `tools/probe-driver`). First live round the same day: results in `PLATFORM-FINDINGS.md`. A small throwaway binary, `lambox-probe`, built from the workspace and never shipped. It is the stand-in for the daemon and serves:
- the six hook routes, recording each call (time, headers, body, source address) and answering with a configurable status and delay,
- an echo HTTP endpoint with body size and chunking controls (upload and download of N bytes, optional `Range`),
- a WebSocket echo endpoint with configurable ping interval, message sizes and a long-lived idle mode,
- a counter endpoint that reports what the probe saw, so the client side can prove the request reached it,
- a `/state` endpoint reporting the probe's start time, process id, monotonic clock and a nonce generated at start.

A client driver (Python, using `boto3` and a WebSocket library) mints tokens, calls the probe through the real endpoint, and compares what the probe saw with what was sent. Building the probe first lets most tests run before the real daemon exists.

## 3. Assumptions and tests

Priority: A = blocks the protocol freeze, B = blocks the base image or CLI, C = refines defaults.

| ID | Assumption | What depends on it | Experiment | Pass condition | If it fails | Pri |
|---|---|---|---|---|---|---|
| T1 | The ingress proxy forwards the `Authorization` header on a WebSocket upgrade | Daemon bearer token transport (protocol draft section 2) | Connect to the probe's WebSocket through the endpoint with an `Authorization` header and the platform subprotocols. Compare the header the probe received | The probe sees the exact header | Move the daemon token into a second WebSocket subprotocol, `lambox.token.<t>`. Retest | A |
| T2 | `runHookPayload` is not exposed in CloudTrail, `GetMicrovm` output or logs, and the size limit is 4096 bytes | Token bootstrap (hash only), envelope size | Run with a marker payload. Inspect `GetMicrovm`, CloudTrail events for `RunMicrovm` (needs trail access) and the platform logs. Boundary test at 4096 and 4097 bytes, and at 16384 | Marker absent from all three, or present but harmless because only a hash is sent. The 4097-byte request is rejected or the documentation figure of 16 KB is shown to be right | If visible, keep the hash-only design and add a note that the payload is not a secret. If the limit is not 4096, update the envelope budget | A |
| T3 | The proxy streams without buffering and passes `Range`, chunked request bodies, large bodies and long responses | File transfer, exec output streaming (draft sections 6 and 7) | Upload and download 1 MiB, 100 MiB, 1 GiB through the echo endpoint, chunked and with `Content-Length`. `Range` request. Measure time to first byte for a slow producer. Record any size limit or timeout the proxy applies | Bytes match, memory in the probe stays flat, first byte of a slow response arrives before the response ends, no limit below the plan | Define the real limits in the protocol and add resumable upload (not in v0) | A |
| T4 | WebSocket connections last as long as needed and survive token expiry | Exec streams, tunnels, `port-forward` | Hold a WebSocket idle (with and without ping) for 1, 10, 60 min. Keep one open across the proxy token's expiry (mint a token with the shortest lifetime allowed). Send large messages | Connection stays open or fails in a documented, predictable way. A connection opened with a valid token is not cut when the token later expires, or it is cut and the cut is detectable | If cut at expiry, clients must reconnect with offsets and the protocol's resume rules become mandatory in the SDK. If idle drops occur, define the keepalive ping interval | A |
| T5 | A token scoped to the daemon port cannot reach another port, and one scoped to another port cannot reach the daemon | Port scoping assumption in section 3 of the protocol and the `call` command | Run the probe on two ports. Mint tokens for each port and for all ports. Try every combination, with the header and the subprotocol forms | Only the matching combinations succeed | Rely on the daemon token alone and say so in the threat model | A |
| T6 | The image `hooks` setting can point at a port the daemon owns, and all six hooks arrive there with the documented paths, bodies and ordering | Supervisor design sections 5 and 6 | Build the probe image with hooks configured on the probe port. Record every hook call during build, run, suspend, resume and terminate. Return 503 from `/ready` for several polls, then 200. Measure timeouts by delaying a runtime hook until the platform gives up | All six hooks seen with the expected paths and body shapes. `/ready` retried while 503. The observed timeouts are recorded | Adjust the forwarding and timeout defaults to the measured values. If hooks cannot be configured per port, redesign section 6 | A |
| T7 | `/ready` and `/validate` are called before any token exists and must succeed without bootstrap | Daemon states | Check in T6 that those calls carry no `/run` payload and that the probe, returning 200 without any state, passes the build | Build succeeds with no bootstrap | Daemon must hold a build-time bootstrap. Redesign | A |
| T8 | `ENTRYPOINT ["agent", "--"]` plus the customer's `CMD` start as one argv, the same as Docker | Image conventions (supervisor section 3) | Image with `ENTRYPOINT ["/probe", "--"]` and `CMD ["sleep", "1000"]`. Have the probe log its argv and its process id, parent id and namespace pid | Argv is `["/probe", "--", "sleep", "1000"]`. Record whether the probe is pid 1 of its namespace | Use an environment variable or a config file for the child command instead of `CMD` | A |
| T9 | The platform terminates the VM when the main process exits, with any exit status | `ON_CHILD_EXIT` default and the build-failure behavior | Probe exits with 0 and with 1 after N seconds, during build and after run. Observe `GetMicrovm` state and `stateReason`. Also test the probe staying alive while the child exits | State becomes `TERMINATED` with a recognizable reason in each case | Reconsider the `exit` default. Add explicit liveness handling | B |
| T10 | Guest-side activity does not reset the idle timer, and outside traffic does | `keepalive`, the exec-on-idle-VM guidance | Set a short idle policy. Variants: guest CPU busy and nothing outside; periodic outside `GET /v1/health`-like requests; requests from inside the guest to the daemon's own port | Suspends in the first case, stays up in the second. Record the third | Rework `keepalive` and the documentation | B |
| T11 | Exec processes and daemon state survive suspend and resume | Resume rules in the protocol draft | Start a long process via the probe, suspend, resume, check the process id, memory contents and clock. Open a tunnel, suspend, resume, observe the connection. Time resume and the first request after auto-resume (502 behavior) | Process survives. Tunnel behavior recorded. First request after auto-resume succeeds within the retry rule | Adjust the `call` retry rule and the post-resume reconnect rules | B |
| T12 | `/resume` runs while the VM is still `SUSPENDED` and its duration is bounded | `/resume` budget in supervisor section 6 | Delay `/resume` in the probe by 1, 10, 50 s. Observe state and the time until traffic is accepted | Record the visible state and the cap | Shorten the forwarding budget | B |
| T13 | Hook routes and the daemon port are reachable from other guest processes over loopback, unauthenticated, with a 127.0.0.1 source | Threat model section 10 of the supervisor design | From an exec'd process inside the VM, call every hook and a protected route on the probe. Record the source address the probe sees for platform calls | Reachable. Source is loopback for platform calls | No change needed if confirmed. If not reachable, the model gets simpler | C |
| T14 | `COPY --from=<our image>` works in a MicroVM image build | Customers with their own base image (research README §11) | Build an image from `python:3.12-slim` that copies the probe from a public image in a multi-stage Dockerfile | Build succeeds and the probe runs | Customers must use our base image or build the daemon in themselves. Document | B |
| T15 | The build selects the matching manifest from a multi-arch tag, and x86_64 images work from base image version 3 | Image architecture plan, SAM provider arm64-only code | Push a multi-arch probe image. Build a MicroVM image for each CPU configuration and check the architecture the probe reports. Try `x86_64` with base image version 3 | Each build gets its own architecture. `x86_64` builds when the guide says it does | Publish per-architecture tags. Correct the provider's arm64-only assumption or the guide | B |
| T16 | Our image's layers are accepted (gzip) and pulls from a public registry work from the build infrastructure, including under repeated builds | Publishing plan | Push probe image with gzip layers and with zstd layers. Build from each. Build 20 times in a short window. Repeat from a private ECR repository in the same account with the documented build-role actions | gzip builds, zstd is rejected as documented, repeated builds are not throttled or failures are understood. Private ECR builds with only the documented actions | Add mirror guidance. Adjust publishing | B |
| T17 | The default capability set allows the daemon's work: changing user for execs, `openat` with `O_NOFOLLOW` (the daemon no longer uses `openat2`), ownership changes, process groups, `PR_SET_CHILD_SUBREAPER` | Daemon implementation | From a probe-launched process, attempt each operation as root in the default capability set. Record kernel version and `capsh --print` equivalent | All succeed. Record anything denied | Redesign the daemon's file and exec paths around what is allowed | B |
| T18 | Child stdout and stderr and daemon logs reach the platform's logs, with usable ordering | Supervision and debugging story | Probe prints lines from the daemon and a child. Read them in the configured log destination | Both visible, separated by the prefix | Add an explicit log file or API for logs | C |
| T19 | Control-plane throttling and quota errors have a recognizable shape | SDK retry design | Launch more VMs than the applied launch rate or memory quota allows (small and bounded, `max-duration` short). Record exception names, HTTP status and any retry hint | A stable exception name or status that the SDK can classify as retryable | Classify by status code and message, and document it as fragile | B |
| T20 | The shell endpoint requires `HTTP_INGRESS` plus `SHELL_INGRESS`, behaves as the third-party notes describe, and the session does or does not survive a dropped socket | Shell decision (research README §9) | Run with each connector combination (including `ALL_INGRESS` plus `SHELL_INGRESS`). Connect a WebSocket client, run commands, resize, disconnect and reconnect to the same session id if possible | Matches the notes. Record reattach behavior | Shell choice option B (daemon PTY) becomes more attractive | B |
| T21 | The overhead of the daemon is acceptable | Baseline size and run latency | Compare, on the smallest size class, an image with the probe only and one with the real daemon (when it exists): memory in the snapshot, time to `RUNNING`, time to first request | Daemon adds under 20 MiB resident and under 100 ms to `run` to first request (proposed budget) | Trim the dependencies. Reconsider features | C |
| T22 | Identity repair behavior: machine-id and hostname are shared across clones and repair is possible | Clone safety, whether v1 includes repair | Run two VMs from one image and compare `machine-id`, hostname and `boot_id`. Repeat on an image with `additionalOsCapabilities: ["ALL"]` and attempt each repair step at `/run` | Matches the third-party notes, or differences recorded | Decide v1 scope on repair | C |
| T23 | The hook port is not reachable from outside the guest except through the platform's authenticated endpoint with a token that covers that port. A listener that binds `0.0.0.0` is no more exposed than one that binds `127.0.0.1` | Whether `lambox-init` can own the hook port safely (supervisor design, section 10), what a customer app gets by binding its hook listener to `0.0.0.0` (for example a KiroCrew-style `hooks.py` that binds `0.0.0.0` on `SMC_HOOK_PORT`, default 8080, as reported by the owner and not read by us), and whether the guidance to keep hook ports out of customer tokens is enough | See "T23 in detail" below | Only `hook` and `all` reach the probe. `mismatch`, `badtoken` and `none` do not. The probe's log, not the proxy's status code, is the evidence. The result is the same whether the probe binds `127.0.0.1` or `0.0.0.0` through the endpoint | If a request without a covering token reaches the probe, the hook port is an unauthenticated control surface for anyone who can reach the endpoint: the daemon must authenticate hook calls itself. If a wildcard bind changes what the endpoint reaches, document it and make `lambox-init` bind loopback only | A |

### T23 in detail: hook-port exposure

Reuses `lambox-probe` and the driver check `hook-exposure` (`python -m lambox_probe_driver check --only hook-exposure`). New driver and probe pieces: the probe reports its `bind` address and local addresses in `/_probe/state`, `LAMBOX_PROBE_BIND` sets the bind address from an image environment variable, and the AWS target can produce five kinds of credential.

What the check does, for each credential kind, against the hook port (9100):
- POST each of the six lifecycle hook routes, with a unique `X-Exposure-Test` header and body.
- Read `/_probe/seen` with the legitimate credential and keep only the events carrying this run's header. Those events, with their source address, say which requests reached the guest.

| Credential kind | How it is made | Expected |
|---|---|---|
| `hook` | Token scoped to the hook port, request for the hook port | reaches (the legitimate path) |
| `all` | Token for all ports | reaches. This is the case the AWS guide warns about: hook routes are not filtered by path, so any holder of an all-ports token can call them |
| `mismatch` | Token scoped to the next port, request for the hook port | blocked |
| `badtoken` | A made-up token | blocked |
| `none` | No token | blocked |

Run it twice, once per bind address:
1. `lmv-probe-arm64`: binds `127.0.0.1` (the default). Also tells us whether the platform reaches a loopback-only listener. Evidence already in hand: the image build with `ready` enabled succeeded against this listener, which implies the platform's build hooks reach a loopback-only listener. This is inferred from the build succeeding, since the probe's events from the build VM cannot be read.
2. `lmv-probe-arm64-open`: the same zip, with `LAMBOX_PROBE_BIND=0.0.0.0` set as an image environment variable (`LAMBOX_PROBE_IMAGE_ENV='{"LAMBOX_PROBE_BIND":"0.0.0.0"}' image/probe/create-image.sh arm64 lmv-probe-arm64-open`). Binds the wildcard address, like the KiroCrew hook server described to us.

Also record for each run: the source address the probe sees for the platform's own hook calls and for outside calls (`peers`), and the guest's local addresses (`addrs`), to know what an outside host would have to reach.

Not covered, and why:
- Reaching the guest's own address from another host. A MicroVM has no public address, and a host in a customer VPC could reach it only if the VM has a VPC egress connector (an ENI in that VPC). That needs a connector created through the separate `lambda-core` service and a peer host in the same subnet. Phase two, once the connector API is confirmed (open item L).
- What an outside hook call does to the platform. The probe only records and answers, so the check shows reachability, not impact. Do not point this check at a daemon or app whose hook handlers have side effects.
- Reaching a VM from another MicroVM in the account without a token. Same boundary as `none`, so covered by it.

Result handling: the `hook-exposure` result lists, per credential kind, how many of six hooks arrived and from which address. Any unexpected `reached` is a finding for the security model, not just a test failure.

## 4. Order of work

1. Build `lambox-probe` and the client driver (no daemon needed).
2. Round one, on one image with hooks pointed at the probe: T6, T7, T8, T9, T10, T12, T13, T23.
3. Round two, data plane: T1, T2, T3, T4, T5, T11, T20.
4. Round three, image and registry: T14, T15, T16 (needs a published test image).
5. Round four, with the real daemon: T17, T18, T19, T21, T22.

Gate: T1 to T8 and T23 must be understood before the protocol is frozen for v1. Any result that changes the protocol draft updates it with the measurement and the date, and the old text is marked superseded in place.

## 5. What will be set up before running

- A test account and region, with the build and execution roles and an S3 bucket created by the account owner.
- A private repository for the probe's source and driver (the new repository `bnusunny/lambox`, if you want it there).
- A cost estimate and a leak report format. Expected cost is small (short runs on the smallest class, a handful of image builds), but the account's applied quotas (launch rate, total memory) set the pace and are read first.

## 6. Open points

- Which account and region, and who creates the roles.
- Whether CloudTrail access is available in the test account for T2.
- Whether to keep results in this repository or the new one.
