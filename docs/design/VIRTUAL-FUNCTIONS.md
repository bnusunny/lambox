# Virtual functions: typed calls from a MicroVM to Lambda, with the credentials kept out of reach

Status: design for review, 2026-12-10. Option A of the sketch ("the VM calls Lambda directly"). The platform facts in §2 are measured (`PLATFORM-FINDINGS.md`). Nothing in §4 onward is implemented.

## 1. Problem and idea

An agent's code runs in a MicroVM. It needs to act on outside systems (create a Linear issue, query a database, read a bucket) without holding their credentials, and without one tool call per step.

- **Virtual functions.** The VM holds typed stubs such as `fn.linear.create_issue(...)`. A stub sends its call to `lambox-init`, which invokes a Lambda function outside the VM. The function holds the real credential, makes the call and returns only the result.
- **Code mode.** The agent writes a script against the stubs and runs it in the VM. Intermediate data stays in the VM; only the script's output goes back to the model.
- **No proxy.** Nothing intercepts arbitrary HTTP. Agent code can reach outside systems only through the functions the manifest declares, plus whatever egress its session's policy allows (§7).

Option A means `lambox-init` invokes the functions itself, with the VM's execution role. So it works while no client is connected, and no user credential enters the VM.

## 2. Platform facts this relies on

All measured on 2026-12-10 in account 048972532408, us-west-2. The section names refer to `PLATFORM-FINDINGS.md`.

| Fact | Where |
|---|---|
| `RunMicrovm` takes `executionRoleArn`; without it the VM has no AWS access and no runtime logs | AWS docs; "The execution role in the guest" |
| The role's credentials are in the metadata service: IMDSv2 only, at `169.254.169.254`, path `iam/security-credentials/execution_role`, EC2 document shape, 55-minute lifetime | "The execution role in the guest" |
| Every process in the VM can read them by default, `nobody` included | "Privileged mode and the metadata service" |
| The STS session name is `Lambda-microvmsExecutor-<microvm id>`, cut at 64 characters | "The execution role in the guest" |
| `additionalOsCapabilities: ["ALL"]` gives root in the container all 41 capabilities (runc privileged mode, set by KCOA). There is no user namespace, and `NoNewPrivs` is 1 on every process | "Privileged mode and the metadata service", source notes |
| The container uses the VM's network namespace and gets its own cgroup namespace on cgroup v2 | the same, and "Metadata fences" |
| Three fences keep non-root (or one cgroup) away from the metadata service: uid policy routing, an `ip`-family nft `meta skuid` drop, and cgroup `connect4`/`connect6` BPF. Agent code cannot remove any of them, and each survives suspend and resume | "Privileged mode ...", "Metadata fences" |
| Runtime logs reach CloudWatch with every fence on (FluxPump uses vsock, not the guest network) | "The execution role in the guest" |
| The metadata service has no IPv6 address | the same |
| The default egress connector is `INTERNET_EGRESS`, so the public Lambda endpoint is reachable | round 1; every probe reached `lambda.us-west-2.amazonaws.com` |
| During the image build the metadata service serves the build role. Credentials cached before the snapshot keep that identity after it | AWSWaypointIsobarMetaRepo notes, not measured by us |

## 3. Trust model

| Party | Trusted with | Runs as |
|---|---|---|
| The platform, IAM, Lambda | everything | outside the VM |
| `lambox-init` and other root processes in the image | the execution role's credentials | uid 0, with every capability |
| Agent code (the scripts code mode runs, and their children) | nothing beyond the declared functions and its session's egress | a non-root uid, in a per-session cgroup |
| The functions | their own secrets | Lambda, outside the VM |

What changes: `PROTOCOL-DRAFT.md` §1 says the daemon is "not an isolation boundary". That stays true for the exec, file and TCP routes, which serve callers who could already run anything as root. The functions path is new. On it, `lambox-init` is a boundary between agent code and the execution role, and that boundary holds only if agent code runs as non-root, in its cgroup, in a privileged image with the fences in place. A VM that runs agent code as root has no such boundary, and the docs must say so.

Not defended: a kernel exploit from agent code, the platform itself, a function that trusts its input, and egress the session policy allows.

## 4. Pieces

### 4.1 Function manifest

One entry per function, in the repo's schema-first style: JSON Schema for input and output, one source, generated stubs, shared test vectors.

```json
{
  "name": "linear.create_issue",
  "function_url": "https://<id>.lambda-url.us-west-2.on.aws/",
  "input": { "$ref": "schemas/linear.create_issue.input.json" },
  "output": { "$ref": "schemas/linear.create_issue.output.json" },
  "timeout_ms": 10000,
  "max_request_bytes": 262144,
  "max_response_bytes": 1048576,
  "idempotent": false
}
```

- `cargo xtask fn` generates the stubs (Python first, then TypeScript and Rust) and checks the vectors, as `cargo xtask types` does for the daemon's types.
- The manifest is baked into the image at a root-owned path, `/etc/lambox/functions.json`. A run can narrow it through the run hook payload (a list of function names), never widen it. It is the dispatcher's list, not a permission: the permission is the role's policy (§6).
- Sizes stay under Lambda's 6 MB limit for synchronous payloads. Larger data goes through S3 presigned URLs that the function returns; the VM fetches them over its egress.

### 4.2 Stubs in the VM

A generated package, `lambox_fn` (Python first). Each function is a typed call:

```python
from lambox_fn import linear
issue = linear.create_issue(team="ENG", title="Flaky test", body=log_excerpt)
print(issue.url)
```

A stub validates its input against the schema, sends one request to `lambox-init` over a unix socket and returns the typed result or raises a typed error. It never talks to Lambda, and never sees a credential. It works the same in a VM with no internet egress at all.

### 4.3 The dispatcher in `lambox-init`

- **Socket.** `/run/lambox/fn.sock`, mode `0666`, so any uid can call it. It is the first `lambox-init` API meant for untrusted callers. The `/v1/*` routes keep refusing container uids (the peer check); the functions socket is a separate listener with its own small protocol: one JSON request, one JSON response per call, and a call id.
- **Identifying the caller.** `SO_PEERCRED` gives the caller's pid and uid, and `/proc/<pid>/cgroup` gives its cgroup, which names the session (§7). A call from a cgroup that is not a known session is refused.
- **Checks, before anything leaves the VM:**
  - the function is in the manifest and in the run's list;
  - the request is valid against the input schema and under `max_request_bytes`;
  - the session's rate and concurrency limits allow it.
- **Invoke.** A SigV4-signed `POST` to the function URL with the execution role's credentials, `timeout_ms` as the deadline. The response is checked against `max_response_bytes` and the output schema.
- **Audit.** One line per call on `lambox-init`'s stdout, so it lands in the VM's runtime log stream: time, session, call id, function, request and response sizes, status, duration. The audit log never holds the payloads. It is a convenience: the record that agent code cannot alter is on the AWS side (§6).

### 4.4 Lambda handler contract

The function receives the function-URL event. Its body is:

```json
{ "function": "linear.create_issue", "call_id": "c-7f3a…", "session": "s-12",
  "microvm_id": "microvm-e5509ee4-…", "args": { … } }
```

- **Caller identity comes from IAM, not the body.** `requestContext.authorizer.iam.userArn` is `arn:aws:sts::<account>:assumed-role/<role>/Lambda-microvmsExecutor-<id, cut at 64>`. The function checks that the body's `microvm_id` starts with the id in the session name, and that the role is the one it expects. Root in one VM cannot claim to be another VM.
- **`session` and `call_id` are as trustworthy as root in that VM.** They let the function tell users within one VM apart and deduplicate, nothing more.
- **Secrets** come from Secrets Manager under the function's own role, never from the request.
- **Idempotency.** `call_id` is the idempotency key. The dispatcher retries only on connection failures before a response, and only when the function is marked `idempotent` or the function deduplicates by `call_id`.
- **Response.** `{ "result": … }` or `{ "error": { "code": "…", "message": "…", "retryable": bool } }`. The dispatcher maps errors to typed stub errors.
- A small handler library (Python and TypeScript) does the identity check, the dedup and the envelope, and validates `args` against the same schema. It does that again, inside the function, because the dispatcher's checks are only as strong as the fences (§3).

### 4.5 Why a function URL, not `Invoke`

A plain `lambda:InvokeFunction` call does not tell the function who called it, so the function could not check the VM's identity. A function URL with `AWS_IAM` auth does, through `requestContext.authorizer.iam`. Same payload limits, same SigV4, and one HTTPS endpoint per function. Open: whether the current function-URL permission model needs `lambda:InvokeFunction` as well as `lambda:InvokeFunctionUrl`. Check it in the probe before writing the IAM docs.

## 5. The fences

Two layers, both installed by `lambox-init` at boot, before the snapshot, so every VM from the image starts fenced.

1. **Baseline, by uid:** the routing fence (`ip route add prohibit 169.254.169.254/32 table 100`, `ip rule add pref 100 uidrange 1-4294967294 lookup 100`). It refuses at connect and needs no extra tools. It keeps every non-root process away from the credentials, whatever its cgroup.
2. **Per session, by cgroup:** `cgroup/connect4`, `connect6` and `sendmsg4`/`sendmsg6` BPF programs on each session's cgroup. They refuse the metadata address for every process in the session, root included, and carry the session's egress policy (§7). `lambox-init` loads them with raw `bpf(2)` calls and hand-assembled programs (no BTF, no JIT in the guest), as `image/probe/variants/priv/bpf-fence.c` does; in Rust that needs an exception to `unsafe_code = "forbid"`, kept to one small module.

The nft fence works too. It is not used, because it drops instead of refusing (the kernel has no `reject`), so a blocked call hangs until it times out.

**Credentials.** `lambox-init` reads them from the metadata service in the `/run` hook and again in `/resume`, never before the snapshot (the build role is there then). It keeps them in memory only and refreshes them 5 minutes before `Expiration`. The refresh itself has not been observed; see §11.

**Fail closed.** If the image is not privileged, or a fence fails to install, `lambox-init` refuses every functions call with `E_FN_UNFENCED`. It keeps serving the other routes and reports the reason in `/v1/health`.

## 6. IAM

- **The execution role** may invoke only the manifest's function URLs (`lambda:InvokeFunctionUrl` on those function ARNs, with `lambda:FunctionUrlAuthType = AWS_IAM`), plus runtime logs. Nothing else. This is the real control: if every fence failed, agent code could still only call the declared functions.
- **One role per tenant** is optional. The session name already identifies the VM; a role per tenant also lets the function check the tenant from the role ARN.
- **Each function's own role** holds its secret. The execution role never can read it.
- **CloudTrail** (Lambda data events) records every invocation with the caller's session name: the audit record agent code cannot touch.
- **The launcher** needs `iam:PassRole` on the execution role and `lambda:PassNetworkConnector` on the connectors.

## 7. Sessions and egress policy

A session is one cgroup, `/sys/fs/cgroup/lambox/s-<n>`, made by `lambox-init`. Code mode runs each agent session's commands in it, as a non-root uid.

Protocol change: `ExecStartRequest` gains `session` (an id) and an optional `egress` policy, set by the client, which is trusted. `lambox-init` creates the cgroup if needed, attaches the session's programs, moves the child in before `execve` and drops to the requested uid. A `nobody` process could not leave its cgroup or detach the programs (measured).

| `egress` | Agent code can reach |
|---|---|
| `open` (default) | everything except the metadata service |
| `functions` | only the functions socket: every `connect`/`sendmsg` to a non-loopback address is refused, DNS included |
| `allow: [cidr:port, …]` | the listed destinations, plus the functions socket |

`functions` is the "VM can only do what a declared function allows" mode. `lambox-init` itself, outside the session cgroups, keeps the VM's egress to reach Lambda. A session policy can only narrow the VM's egress connector, never widen it.

## 8. Requirements on the image and the run

- An image built with `additionalOsCapabilities: ["ALL"]` and `lambox-init` as the entrypoint. The base image gains `lambox_fn`, the manifest path, and no setuid binaries (the platform's `NoNewPrivs` already neutralises them).
- `RunMicrovm` with `executionRoleArn`. The SDKs already take it (`Microvms.run(execution_role=...)`); the CLI needs `--execution-role`.
- Egress to the function URLs: `INTERNET_EGRESS`, or a VPC connector with a route to them.
- Agent code run through sessions (§7), never as root.

## 9. Limits

- Every integration needs a function written for it. A handler library and templates keep that small; an MCP server's tool schemas could generate both the manifest entry and the handler skeleton.
- Libraries that call APIs directly do not work in `functions` mode; in `open` mode they work but get no credentials.
- Each call adds a function-URL round trip plus the function's cold starts. Not measured yet; a warm round trip is likely tens of milliseconds.
- Payloads are capped at 6 MB per direction; larger data goes through S3.
- Root in the VM can do anything the execution role can. The functions boundary protects against agent code, not against the image.

## 10. Alternatives considered

- **B, relay through the client.** Stronger on trust (no credentials in the VM), but works only while a client is attached, and needs a reverse channel and queueing across suspend. It is still worth having for VMs that must not hold a role. The stubs and the manifest are the same, and only the dispatcher's transport changes.
- **An HTTP proxy that injects credentials.** Rejected in the sketch: it intercepts traffic, and every library must be pointed at it.
- **A network namespace per session.** Works (measured), but has no egress at all without NAT, which the kernel lacks. `functions` mode gives the same result with less machinery.
- **gVisor for agent code.** Possible (seccomp filters are built in, no KVM needed), not checked, and heavier than a cgroup program.
- **Replacing the kernel.** Not possible: the host boots it, the image cannot change it, and `kexec` would replace the platform's own agents.

## 11. Open points

1. When the platform refreshes the credentials: keep a VM past `Expiration` (55 minutes) and watch `LastUpdated`.
2. A function-URL probe: the `userArn` the function sees, and whether `lambda:InvokeFunction` is needed alongside `lambda:InvokeFunctionUrl`.
3. Whether `bpf_get_current_uid_gid` (allowed) is worth using in the session programs, or the cgroup alone is enough.
4. Manifest versioning, and how a run narrows it.
5. The `unsafe` exception for the BPF loader in `lambox-init`, or a loader as a separate C binary in the base image.
6. Who owns the published base image (pending, `WORKSPACE-AND-RELEASE.md`).

## 12. Plan

1. **Fences in `lambox-init`:** the routing fence at boot, the credential fetch in `/run` and `/resume`, `E_FN_UNFENCED`, and fence state in `/v1/health`. Probe: the existing fence checks against `lambox-init` instead of shell commands.
2. **Sessions:** `session` and `egress` on exec, cgroups, the BPF programs. Probe: `open` and `functions` modes, escape attempts, suspend and resume.
3. **Manifest and dispatcher:** the schema, `cargo xtask fn`, the unix socket, the checks, SigV4 to function URLs, the audit line. A test function in the account (open point 2).
4. **Stubs and handler library:** Python first, then TypeScript.
5. **Docs:** the trust model, IAM templates, and what is not defended.
