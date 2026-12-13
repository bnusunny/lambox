# lambox-probe driver

Runs the platform checks from `docs/design/TEST-PLAN.md` against an `lambox-probe`, wherever it is.

## Locally (no AWS)

```sh
cargo build -p lambox-probe
cd tools/probe-driver
python3 -m venv .venv && .venv/bin/pip install -e '.[test]'
.venv/bin/python -m lambox_probe_driver local          # start a probe and run every check
.venv/bin/python -m pytest                          # the probe's own behavior and the AWS target logic
```

The local run proves the probe and the driver work. It says nothing about the platform.

## Against a probe in a MicroVM

Run once on 2026-12-09 (results in `docs/design/PLATFORM-FINDINGS.md`). It needs a test account, an image built from `image/probe`, and a running MicroVM (see `TEST-PLAN.md`, sections 1 and 5). Then:

```sh
pip install -e '.[aws]'
python -m lambox_probe_driver check --microvm-id <id> --region <region> --port 9100 --idle-seconds 60 --sizes 1048576,104857600
python -m lambox_probe_driver seen  --microvm-id <id> --region <region> --hooks-only    # what the platform called
python -m lambox_probe_driver state --microvm-id <id> --region <region>                 # argv, pid, namespace pid, nonce
```

`AwsTarget` calls `get_microvm` for the endpoint and `create_microvm_auth_token` with `allowedPorts=[{"port": N}]`, and reads the token from `authToken["X-aws-proxy-auth"]`. Confirmed against the live service on 2026-12-09.

## What each check answers

| Check | Plan item |
|---|---|
| `ws-auth-header` | T1: is `Authorization` forwarded on a WebSocket upgrade |
| `upload`, `download`, `download-range`, `download-ttfb` | T3: streaming, chunking, `Range`, buffering, size limits (raise `--sizes`) |
| `ws-echo`, `ws-idle` | T3, T4: message size limits, idle behavior (raise `--idle-seconds`) |
| `seen --hooks-only` | T6, T7, T9, T12, T13: what the platform called, when, with what body and from where |
| `hook-exposure` | T23: which credentials reach the hook port from outside the guest (the probe log is the evidence) |

Token expiry mid-connection (T4), port scoping (T5) and the capability checks (T17) need extra steps that are not in the driver yet.

## Safety

The probe records request headers and bodies on purpose. Do not send real credentials through it. The proxy token it may record is short lived and scoped to one MicroVM, but treat the recorded events as sensitive.
