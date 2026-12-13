# Credential broker: short-lived, scoped credentials for coding agents in a MicroVM

Status: design for review, 2026-12-10. Option 2 of the coding-agent options: the agent runs inside the VM, unmodified, and `lambox-init` hands it credentials that are short-lived, narrow, and tied to one session. A prototype (Claude Code on Bedrock, §10) is measured. The broker itself is not implemented.

Related: `VIRTUAL-FUNCTIONS.md` (code mode, where the agent gets no credential at all) and `REMOTE-EXECUTOR.md` (the agent runs outside and the VM only executes its tools).

## 1. Problem

A coding agent (Claude Code, Codex CLI, Kiro CLI) is a process that makes its own network calls: to a model API, to a git host, to package registries, to documentation. It needs credentials in its own process, and its tools (shell, git, npm) call the network directly. Virtual functions cannot serve it, and a credential-injecting proxy (option 3) costs a TLS man-in-the-middle and per-service auth logic.

So the agent holds credentials. The design question is which ones, for how long, and how far they reach:
- never the execution role, and never a long-lived secret;
- per session, so two agents in one VM, or two runs, get different credentials;
- refreshed by the broker, so the agent never needs a long-lived one;
- recorded, by the broker and on the AWS side.

## 2. Platform facts this relies on

The same facts as `VIRTUAL-FUNCTIONS.md` §2, all measured on 2026-12-10:
- the execution role's credentials in IMDSv2;
- the STS session name naming the VM;
- privileged images, and the uid routing fence and cgroup BPF fence that keep the metadata service from non-root processes or from a cgroup;
- runtime logs unaffected by the fences;
- no IPv6 metadata address.

New here: AWS SDKs read credentials from a container-credentials endpoint (`AWS_CONTAINER_CREDENTIALS_FULL_URI`, a loopback HTTP URL, with `AWS_CONTAINER_AUTHORIZATION_TOKEN` or `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE`). The prototype measured this with Claude Code on Bedrock (§10).

## 3. Trust model

| Party | Holds | Runs as |
|---|---|---|
| `lambox-init` (the broker) | the execution role's credentials; the right to mint session credentials | root |
| The client that starts a session (CLI, SDK, orchestrator) | the decision of what a session may have | outside the VM |
| The agent and its tools | its session's credentials only | a non-root uid, in the session's cgroup |
| Token vendors (Lambda functions) | long-lived secrets: a GitHub App's private key, API keys | outside the VM |

The agent is trusted to use what it is given and nothing more. Not defended: an agent that misuses or leaks its own credentials. The design bounds that by scope, lifetime and egress (§7), and records it (§8). A credential the agent can use, it can also copy; to an allowed host such as github.com, nothing in the VM can stop that.

## 4. Credential kinds

### 4.1 AWS, including the model: a per-session role

- At session start, `lambox-init` calls `sts:AssumeRole` with the execution role's credentials. It assumes the session role the client named, adds a session policy that narrows it further, and sets the duration.
  - Session tags: `lambox:session`, `lambox:microvm`.
  - `SourceIdentity`: the session id. It stays on every later chained session, so CloudTrail ties each call to the session.
- This is role chaining, so a session credential lasts at most one hour. The broker refreshes it before expiry from the platform's current execution-role credentials.
- The agent reads it from a container-credentials endpoint served by `lambox-init` on loopback:
  - `AWS_CONTAINER_CREDENTIALS_FULL_URI=http://127.0.0.1:9180/v1/creds/aws`;
  - `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE` names a file owned by the session's uid, mode `0400`, holding a token unique to the session.
  - The broker checks the token, and also the caller: its socket's uid and cgroup, read as the existing peer check reads them. A token copied into another session fails.
- No key is ever in the agent's environment. AWS SDKs and the AWS CLI refresh from the endpoint on their own.
- Models: Claude Code calls Bedrock with these credentials (`CLAUDE_CODE_USE_BEDROCK=1`; measured, §10). The session policy names the inference profiles the session may use. Other agents that can use Bedrock work the same way.

The session role's trust policy allows the execution role to assume it. One execution role per deployment, and one session role per kind of task (read-only, deploy to a dev account, and so on). The session policy narrows the role per session.

### 4.2 Git: a credential helper

- git runs `lambox-init git-credential` as its credential helper for every operation that needs a credential. The helper asks the daemon's loopback credentials endpoint for the session's credential for that host (§15).
- For GitHub: `lambox-init` asks a token vendor, a Lambda function invoked with the execution role (the virtual-function path). The vendor holds the GitHub App's private key and returns an installation token. The token is limited to the session's repositories and permissions (for example `contents: write` on one repository), and GitHub expires it after one hour.
- GitLab and others: project or group access tokens, minted the same way with the shortest lifetime the host allows.
- The App's private key never enters the VM. `lambox-init` caches the token per session until shortly before expiry.

### 4.3 Package registries

- Public registries need no credential.
- Private ones: CodeArtifact tokens come from the session's AWS credentials (`codeartifact:GetAuthorizationToken`, with a short `durationSeconds`). Others use a token vendor, as git does.

### 4.4 Third-party API keys

Some agents need a key that has no short-lived form, for example an OpenAI or Anthropic API key for an agent that cannot use Bedrock. The options, in order of preference:
1. Use a provider the session's AWS credentials can reach (Bedrock).
2. Keep the key out of the VM: run the agent in the vendor's hosted or remote mode (`REMOTE-EXECUTOR.md`), or send that host through a credential-injecting proxy (option 3).
3. Hand the key to the session, scoped by the vendor's project and spend limits, and say plainly that it is long-lived.

## 5. Sessions

A session is the unit of policy. The client, which is trusted, declares it when it starts the agent's first exec.

```json
{
  "session": "s-7",
  "uid": 1000,
  "aws": { "role_arn": "arn:aws:iam::123456789012:role/agent-dev", "policy": { … }, "duration_seconds": 3600 },
  "git": [{ "host": "github.com", "repositories": ["org/app"], "permissions": { "contents": "write" } }],
  "egress": { "allow": ["bedrock-runtime.us-west-2.amazonaws.com", "github.com", "registry.npmjs.org"] }
}
```

Then `lambox-init`:
- creates the cgroup `/sys/fs/cgroup/lambox/s-7` and attaches the session's BPF programs, which refuse the metadata service and carry the egress policy;
- writes the token file, creates the session's home if needed, and sets the agent's environment (the credentials URI, the token file, the git helper);
- starts the exec in the cgroup as `uid`.

Protocol change: `ExecStartRequest` gains `session`. A new `PUT /v1/sessions/{id}` carries the declaration above. Both are on the root-only `/v1/*` API, where the client is the caller. `DELETE /v1/sessions/{id}` ends a session: it revokes its tokens, kills its processes and detaches its programs. Revoking an STS credential early is not possible; ending a session stops the broker from refreshing it, so it lapses within the hour.

## 6. Lifecycle

- **Start:** mint lazily, on the first request for each kind, so a session that never pushes never gets a git token.
- **Refresh:** AWS SDKs ask the endpoint again before expiry; the git helper runs per operation; the broker re-mints when a cached credential has under 5 minutes left.
- **Suspend and resume:** a suspended VM can sleep past expiry. In the `/resume` hook the broker drops every cached session credential, and mints new ones on the next request, from the platform's refreshed execution-role credentials. The prototype ran a second agent call after a resume (§10).
- **Snapshot:** nothing is minted before the snapshot. During the image build the metadata service serves the build role.

## 7. Egress

Egress limits where a leaked credential can go, and what an agent can reach at all.
- **By address:** the session's `connect4`/`connect6`/`sendmsg` BPF programs allow listed CIDRs and ports and refuse the rest. This is measured (fence probe) and simple, but most hosts are behind CDNs with changing addresses.
- **By name:** the session's DNS traffic (port 53, to any address) is redirected to a resolver in `lambox-init`. It answers only allowed names and adds each answer's addresses to a per-session BPF map of allowed addresses. This is the pattern FQDN network policies use. **Built** (§16), without TTL expiry.
- `open` mode (everything except the metadata service) stays available for trusted work.

## 8. Audit

- `lambox-init` writes one line per issuance to its stdout, which goes to the VM's runtime log stream: session, kind, scope, expiry, and the requesting pid. Credential values are never logged.
- CloudTrail records every `AssumeRole` with the session tags and `SourceIdentity`, and every later AWS call, Bedrock included, with the role session name and `SourceIdentity`.
- GitHub's audit log shows the App's installation tokens and what they did.

## 9. Limits

- An agent holds working credentials for its session. Scope, lifetime and egress bound the damage; they do not prevent misuse within that bound.
- The agent must run as a non-root uid. An image that runs it as root defeats the fences.
- Role chaining caps AWS sessions at one hour; refresh hides that.
- GitHub App installation tokens cannot be narrowed below one hour, or below repository and permission level.
- Address-based egress is coarse until the DNS-based allow list exists.

## 10. Prototype: Claude Code on Bedrock

`tools/e2e/claude_probe.py`, image `lmv-agent-claude-arm64` (`image/probe/variants/agent`, built with `additionalOsCapabilities: ["ALL"]`), execution role `lmv-probe-exec-role` with an inline policy for two Claude inference profiles (`image/probe/iam/exec-role-bedrock-policy.json`). A stand-in for the broker, `broker-shim.mjs`, runs as root. It serves the execution role's own credentials through the container-credentials format to callers holding the token in a root:agent `0640` file. It has no per-session role, no session policy and no egress allow list. Results: see §10.1.

### 10.1 Results (2026-12-10, one VM)

- The image has Node 22.23.5 (AL2023's `nodejs22`) and Claude Code 2.1.341 from npm.
- **Fence.** With the routing fence on, `agent` could not connect to the metadata service (curl exit 7).
- **The endpoint.**
  - With the token, `agent` got a container-credentials document (`AccessKeyId`, `SecretAccessKey`, `Token`, `Expiration`); without it, 403.
  - The agent's environment had no AWS key variables: only the endpoint URL and the token file's path.
- **The agent.** As `agent`, `claude -p` ran with `CLAUDE_CODE_USE_BEDROCK=1`, model `us.anthropic.claude-sonnet-4-6`, and `--dangerously-skip-permissions` (refused for root, so a non-root user is needed anyway).
  - The task: write `fib.js` printing the 30th Fibonacci number, run it, reply with the number. Result `832040` in 3 turns.
  - 5.5 s inside Claude Code, 8.8 s for the whole exec. The JSON reported `provider: bedrock` and a list-price cost of $0.10.
  - The file was correct, owned by `agent`, and printed `832040` when root ran it.
- **After a suspend and resume**, a second `claude -p` ran `fib.js` again and returned `832040`: 2 turns, 2.3 s, $0.03.
- **What the run shows.** An unmodified coding agent runs as non-root in a MicroVM and reaches Bedrock using only credentials served by a root-owned endpoint, with the role fenced away from it.
- **What it does not show:**
  - a per-session role or session policy (the shim serves the execution role's own credentials);
  - an egress allow list;
  - which provider in Claude Code's AWS SDK read the endpoint. The shim's request count was not captured: the driver's `pkill -f broker-shim.mjs` matched its own shell, now fixed. The agent had neither the metadata service nor keys, so the endpoint was its only source.

## 11. Open points

1. The token vendor for GitHub: which repositories and permissions a session may request. The test deployment lets any session ask for any repository the App is installed on, with any permission the App has; a production vendor needs a policy of its own (per tenant, per execution role). The App's private key lives in Secrets Manager, readable by the vendor's role only (§15).
2. The DNS-based egress allow list (§16): learned addresses now expire with their TTL plus a grace. Whether 120 s of grace suits clients that cache answers longer (the JVM with a security manager caches forever) is not measured.
3. How Codex CLI and Kiro CLI authenticate in a VM. Answered (§17): Codex on Bedrock with only the broker's credentials (measured); Kiro CLI only with a per-user `KIRO_API_KEY` or a person-approved login (documentation).
4. Whether `SourceIdentity` and session tags are enough for per-session cost attribution of Bedrock usage, or a role per tenant is needed.
5. Whether to serve the AWS endpoint over the unix socket as well, for agents whose SDK supports it.

## 12. Plan

1. Sessions in `lambox-init`: `PUT /v1/sessions`, cgroups, uids, the BPF fence, and the session's environment. **Built** (§13).
2. The AWS endpoint with role chaining, refresh, and the `/resume` reset. Probe: Claude Code on Bedrock with a session role and a session policy, with a denied call shown in CloudTrail. **Built** (§14).
3. The git helper and a GitHub token vendor. **Built** (§15): a session cloned, committed and pushed to a private repository with a GitHub App token, and a push to another repository was refused.
4. Address-based egress for sessions, then the DNS-based allow list. **Built** together as `egress: allow` (§16).
5. `lbx agent run`: a CLI command that starts a session and an agent in one step. **Built** (`crates/lbx/src/agent.rs`, README): Claude Code on Bedrock, egress `allow` by default, the repository cloned on a new branch, the result as a patch or (`--push`) a pushed branch. Both measured live.

## 13. Sessions as built (step 1)

What exists now, narrower than §5's full declaration: a session has a user and an egress policy, and no credentials yet.

- **API** (root-only `/v1/*`, behind the peer check):
  - `PUT /v1/sessions/{id}` with `SessionSpec { user, egress: open | none }`. It returns `SessionInfo`: 201 when created, 200 for the same spec again, 409 `E_SESSION_CONFLICT` for a different spec.
  - `GET /v1/sessions/{id}`, `GET /v1/sessions`, and `DELETE /v1/sessions/{id}` (204).
  - `ExecStartRequest.session` runs an exec in a session. An unknown session is 404 `E_SESSION_NOT_FOUND`.
- **Checks, in order:**
  - the id format;
  - the user exists and is not root, else 400;
  - the VM can fence, else 501 `E_SESSION_UNFENCED`. The daemon is root, `/sys/fs/cgroup` is cgroup v2 and writable, and a BPF program loads. This is checked once and cached; `/v1/health` lists `sessions` only when it holds.
- **Cgroup and fence:** each session is `/sys/fs/cgroup/lambox/<id>`, with `lambox-bpf` programs attached (`BPF_F_ALLOW_MULTI`).
  - `open`: `connect4` and `connect6` refuse `169.254.169.254` and its IPv4-mapped form.
  - `none`: `connect4`, `connect6`, `sendmsg4` and `sendmsg6` allow only `127.0.0.0/8`, `::1` and `::ffff:127.0.0.0/104`.
  - If a program fails to load or attach, the cgroup is removed and the request fails. No session exists without its fence.
- **Starting an exec:**
  - The daemon starts `lambox-init __session-exec <cgroup> <uid> <gid> <program> <argv...>` instead of the program.
  - The helper runs before any runtime thread exists. It writes `0` to the cgroup's `cgroup.procs`, clears the supplementary groups, sets the real, effective and saved gid and uid, checks them, and `exec`s the program. So the program's first instruction already runs fenced, as the session's user.
  - The exec's environment gets `LAMBOX_SESSION=<id>`. A `user` other than the session's is refused (`E_EXEC_START`).
- **`DELETE`:** removes the session from the table, writes `1` to `cgroup.kill`, waits up to 5 s for `populated 0`, and removes the directory.
- **Where the code is:**
  - `crates/lambox-bpf` is the workspace's only `unsafe` code, in its own crate so `lambox-init` keeps `unsafe_code = "forbid"`. Its tests run each program in a small interpreter.
  - `crates/lambox-init/src/sessions.rs` holds the registry, the routes and the helper.
- **SDKs:** Python and Node have `session_put/get/list/delete` (`sessionPut` and so on), and `run(..., session=...)`.

## 14. Per-session AWS credentials as built (step 2)

- **Spec:** `SessionSpec.aws { role_arn, policy?, duration_seconds? }`, where `policy` is the JSON text of an IAM policy document. `SessionInfo.aws_role_arn` reports the role.
  - Checked before anything is created: a role ARN, a duration of 900 to 3600, and a policy that parses as a JSON object. Each failure is 400.
  - The session role's trust policy must let the execution role call `sts:AssumeRole`, `sts:TagSession` and `sts:SetSourceIdentity`.
- **Endpoint:** `GET http://127.0.0.1:9180/v1/creds/aws` (`LAMBOX_INIT_CREDS_PORT`), a separate loopback listener opened with the first session that has `aws` (or, since step 3, `git`). It answers in the container-credentials format: `AccessKeyId`, `SecretAccessKey`, `Token`, `Expiration`.
  - A session exec gets `AWS_CONTAINER_CREDENTIALS_FULL_URI`, `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE`, and `AWS_REGION`/`AWS_DEFAULT_REGION` from the daemon's own region.
  - The token is 32 random bytes as hex, in `/run/lambox/sessions/<id>.token` (mode 0400, owned by the session's user).
- **Who is served,** in order:
  - the `Authorization` header is a session's token (compared without early exit);
  - the connection's socket belongs to the session's uid (`/proc/net/tcp`);
  - the process holding the socket is in the session's cgroup (`/proc/*/fd`, then `/proc/<pid>/cgroup`).

  Anything else is 403, with the reason logged. A copied token fails: another session of the same user, the same user outside any session, and root were all refused (measured).
- **Minting:** `aws-sdk-sts` `AssumeRole`, with the execution role from the IMDS credentials provider and nothing else.
  - `RoleSessionName` and `SourceIdentity` are `lambox-<id>`; tags are `lambox:session` and `lambox:microvm`; the session policy is added when there is one; the duration defaults to 3600.
  - The result is cached per session behind an async lock, so concurrent requests mint once, and renewed when under 5 minutes are left. A failed `AssumeRole` is 502 with STS's error.
  - The `/resume` hook drops every cached credential. `DELETE` drops the session's and removes its token file.
- **Audit:** lines on stderr in the runtime log, for example `session s-agent aws credentials for <role> as lmv-s-agent, until <time>` and `session s-agent aws credentials refused: pid 105 is in /lambox/s-wide, not the session's cgroup`. No values.
- **Build:** `lambox-init` now links the AWS SDK and rustls with aws-lc-rs, which compiles C. `image/probe/build-init.sh` therefore builds with `cargo zigbuild` (zig as the musl C cross compiler). The static aarch64 binary grew from 2.1 MB to 9.6 MB.

Live (`tools/e2e/broker_probe.py`, 19 of 19): see `PLATFORM-FINDINGS.md`, "The credential broker's AWS credentials". Renewal (`tools/e2e/renewal_probe.py`): a 900-second session was renewed every 10 minutes for 52 minutes, across a rotation of the execution role's own key, with no failed request; see "Credential renewal over 52 minutes".

## 15. Per-session git credentials as built (step 3)

- **Spec:** `SessionSpec.git`, a list of `{ host, repositories, permissions?, vendor }`. `repositories` are `owner/name`; `permissions` is passed to the vendor as is (for GitHub, for example `{"contents": "write"}`); `vendor` is a Lambda function name or ARN. `SessionInfo.git_hosts` reports the hosts.
  - Checked before anything is created: a host name with a dot, each host once, at least one repository, each `owner/name` of `A-Z a-z 0-9 - _ .` and neither part `.` or `..`, and a vendor. Each failure is 400.
- **git configuration:** a session exec with `git` gets, after any `GIT_CONFIG_*` entries of the request's own, three per host: `credential.https://<host>.helper` empty (which drops helpers configured elsewhere for that host), then `/usr/local/bin/lambox-init git-credential` (the daemon's own path), then `credential.https://<host>.useHttpPath true`, so git sends the repository's path. It also gets `LAMBOX_CREDS_URL` and `LAMBOX_CREDS_TOKEN_FILE`; the token and its file are shared with `aws` (one per session).
- **Helper:** `lambox-init git-credential get` runs before the runtime starts, reads git's `protocol`, `host` and `path`, and makes one blocking request to `GET /v1/creds/git?host=&path=` with the token. It prints `username`, `password` and `password_expiry_utc` (git 2.41 and later use the last). It answers nothing for a protocol other than `https`, and it refuses a broker URL that is not `http://127.0.0.1:<port>`. `store` and `erase` do nothing.
- **Who is served:** the same three checks as AWS (§14), then the host must be one of the session's and, when git sends a path, the repository one of the host's. Otherwise 403, logged.
- **Minting:** the daemon invokes the vendor with the execution role (`aws-sdk-lambda`), with `{host, repositories, permissions, session, microvm_id}`. The vendor answers `{username, password, expires_at}` (RFC 3339) or `{error}`. One token per (session, host) covers all the host's listed repositories, so a vendor that refuses one refuses the session's access to the host. The token is cached behind an async lock and renewed when under 5 minutes are left; `/resume` and `DELETE` drop it like AWS credentials. A vendor error, a function error or a malformed answer is 502, logged.
- **Audit:** `session s-git git credentials for github.com (org/app, org/tools) from <vendor>, until <time>`, and `... refused: <why>`. No values. CloudTrail records the `Invoke` only as a data event.
- **The vendor** needs `lambda:InvokeFunction` for the execution role on that function. Two exist:
  - `image/probe/git-vendor/handler.py`, a test stub that mints random strings (`lmv-probe-git-vendor`).
  - `image/probe/github-vendor/index.mjs`, the GitHub vendor (`lmv-probe-github-vendor`, Node.js 22, no dependencies beyond the runtime's AWS SDK). It reads `{app_id, private_key}` from the secret named by `LAMBOX_GITHUB_APP_SECRET`, signs a 9-minute RS256 JWT as the App, finds the App's installation on the repositories' owner (`GET /repos/<owner>/<repo>/installation`, cached), and calls `POST /app/installations/<id>/access_tokens` with the repository names and `permissions` (default `contents: read`). It answers `x-access-token` and the token, which GitHub expires after one hour. It refuses a host other than `github.com` and repositories of more than one owner, and passes GitHub's refusal on (422 for a repository the installation cannot reach). It logs each mint with the permissions GitHub granted, never the token.
  - Its role, `lmv-probe-github-vendor-role`, may read only that secret. The execution role never sees the key. `image/probe/iam/create-github-vendor.sh` creates both; the test App is `lmv-test-vendor-bnusunny`, registered with `image/probe/github-app/create-app.html` (GitHub's manifest flow) and installed on `bnusunny/lambox` only.

Live (`tools/e2e/git_probe.py`, 20 of 20, stub vendor; `tools/e2e/git_push_probe.py`, 12 of 12, GitHub): see `PLATFORM-FINDINGS.md`, "The credential broker's git credentials" and "Pushing to GitHub from a session".

## 16. Allow-list egress as built (step 4)

- **Spec:** `egress: "allow"` with `allow`, a list of up to 256 entries: a host name (`github.com`), a wildcard for its subdomains (`*.amazonaws.com`, which does not cover `amazonaws.com` itself), or an IPv4 address or network (`10.0.0.0/16`). Names and single addresses take an optional `:port`. Checked before anything is created: anything that covers 169.254.169.254 is refused, as are IPv6 entries, a port on a network, and `allow` without `egress: allow`. Each failure is 400. `SessionInfo.allow` reports the list.
- **Fence** (`lambox_bpf::attach_allow`), per session:
  - `connect4` and `sendmsg4`: loopback is allowed. Port 53, to any address, is rewritten to the session's resolver on `127.0.0.1:<port>`. Anything else is allowed only when the session's LPM-trie map matches `{address, port}`. Entries are networks with any port, or one address with one port.
  - `recvmsg4`: a datagram from the resolver shows as coming from the address the socket sent its query to. Resolvers such as c-ares drop answers from any other source. The DNS path records each socket's original destination in an LRU hash keyed by socket cookie.
  - IPv6: loopback only (`LOOPBACK_ONLY_6`), and the resolver answers no AAAA records, so clients use IPv4.
- **Resolver** (`crates/lambox-init/src/egress.rs`): UDP and TCP on the same loopback port, one per session, outside the session's cgroup.
  - An allowed name with type `A` is forwarded to the guest's resolver (the first IPv4 `nameserver` in `/etc/resolv.conf`, 127.0.0.2 in the VM). Before the answer is returned, each address in it goes into the map, with the rule's port when it has one.
  - Other types for an allowed name get an empty answer. Other names get `NXDOMAIN`, logged as `session <id> egress refused: <name> is not allowed`.
  - Link-local and `0.0.0.0/8` answers are never added to the map, so an allowed name that resolves to the metadata service does not open it.
- **Lifetime:** an address learned from DNS stays in the map for its record's TTL (at least 60 s) plus 120 s of grace, renewed by every answer that has it. A sweep every 15 s removes the expired ones. New connections to an expired address are refused until a lookup allows it again; connections already open are not cut, because the fence checks only `connect` and `sendmsg`. Single addresses on the allow list itself never expire. `DELETE` stops the resolver; the cgroup and its programs go with the session.

Live (`tools/e2e/egress_probe.py`, 23 of 23): see `PLATFORM-FINDINGS.md`, "Allow-list egress".

## 17. Other agents: Codex CLI and Kiro CLI (open point 3)

- **Codex CLI works with only the broker's credentials.** Its built-in `amazon-bedrock-runtime` provider calls Bedrock's OpenAI-compatible Responses API (`https://bedrock-runtime.<region>.amazonaws.com/openai/v1`), and signs with the AWS SDK credential chain, which finds the session's container-credentials endpoint. Configuration is one file, `~/.codex/config.toml`: `model_provider = "amazon-bedrock-runtime"`, `model = "us.openai.gpt-6-astra"` (any `us.`/`global.openai.*` profile), `web_search = "disabled"`. No OpenAI login, no API key. `AWS_BEARER_TOKEN_BEDROCK` must stay unset, because it takes precedence over the chain. Run headless with `codex exec --skip-git-repo-check --sandbox danger-full-access "<task>"` (the session is the sandbox).
  - IAM: `bedrock:InvokeModel*` on the OpenAI inference profiles and foundation models, and on `arn:aws:bedrock:<region>:<account>:project/default`, which the Responses endpoint also checks (measured: a 401 without it).
  - Measured live: see `PLATFORM-FINDINGS.md`, "Codex CLI on Bedrock".
- **Kiro CLI cannot use the broker's AWS credentials.** Its models run in Kiro's own account and are billed in Kiro credits; there is no Bedrock or custom-provider setting (kiro.dev/docs/models). Headless use needs either a device-code login that a person approves, or `KIRO_API_KEY` from a paid plan (kiro.dev/docs/getting-started/authentication, kiro.dev/docs/cli/headless). Brokering it means vending that key per session as a secret, with no per-session identity: one user's key and credits. Not tested live.
- Sources and details: the research notes behind this section were taken 2026-12-10 from the Codex and Kiro documentation; the Codex half is confirmed by the probe, the Kiro half is documentation only.
