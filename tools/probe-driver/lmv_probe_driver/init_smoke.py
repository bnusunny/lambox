"""Live smoke test of lmv-init in a MicroVM (image built from image/probe/variants/init).

Starts a VM with a bootstrap envelope as the run hook payload, then checks health, the token
gate on /v1/ping, the hooks the app (the probe on 9101) received, suspend and resume, and
terminate. Prints one JSON report. Costs money: one 512 MiB VM for a few minutes.

    python -m lmv_probe_driver.init_smoke --image lmv-init-smoke-arm64 --profile harold
"""

from __future__ import annotations

import argparse
import hashlib
import json
import secrets
import time
import urllib.error
import urllib.request

from .target import AwsTarget

DAEMON_PORT = 9100
APP_PORT = 9101


def _call(target, path: str, extra=None):
    headers = dict(target.headers())
    headers.update(extra or {})
    req = urllib.request.Request(target.base_url + path, headers=headers)
    start = time.monotonic()
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:  # noqa: S310 - platform endpoint
            body = resp.read().decode()
            status = resp.status
    except urllib.error.HTTPError as e:
        body, status = e.read().decode(), e.code
    return {"status": status, "body": body[:400], "ms": round((time.monotonic() - start) * 1000)}


def _wait_state(client, vm: str, want: set, limit: float = 180):
    deadline = time.monotonic() + limit
    while True:
        state = client.get_microvm(microvmIdentifier=vm)["state"]
        if state in want or time.monotonic() > deadline:
            return state
        time.sleep(1)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--image", required=True)
    parser.add_argument("--region", default="us-west-2")
    parser.add_argument("--profile")
    args = parser.parse_args()

    import boto3

    from .lifecycle import image_arn

    client = boto3.Session(profile_name=args.profile, region_name=args.region).client("lambda-microvms")
    token = secrets.token_urlsafe(32)
    envelope = {"v": 1, "token_sha256": hashlib.sha256(token.encode()).hexdigest(), "app": "tenant-42"}
    ingress = f"arn:aws:lambda:{args.region}:aws:network-connector:aws-network-connector:HTTP_INGRESS"
    report: dict = {"steps": {}}
    steps = report["steps"]

    started = time.monotonic()
    vm = client.run_microvm(
        imageIdentifier=image_arn(client, args.region, args.image),
        ingressNetworkConnectors=[ingress],
        idlePolicy={"autoResumeEnabled": True, "maxIdleDurationSeconds": 900, "suspendedDurationSeconds": 300},
        maximumDurationInSeconds=900,
        runHookPayload=json.dumps(envelope),
    )["microvmId"]
    report["microvm"] = vm
    try:
        steps["run_state"] = _wait_state(client, vm, {"RUNNING", "TERMINATED", "FAILED"})
        steps["run_seconds"] = round(time.monotonic() - started, 1)
        daemon = AwsTarget(client, vm, DAEMON_PORT)
        app = AwsTarget(client, vm, APP_PORT)

        steps["health"] = _call(daemon, "/v1/health")
        steps["ping_token"] = _call(daemon, "/v1/ping", {"Authorization": f"Bearer {token}"})
        steps["ping_wrong"] = _call(daemon, "/v1/ping", {"Authorization": "Bearer wrong"})
        steps["ping_none"] = _call(daemon, "/v1/ping")
        # A hook call from outside, with a token that covers the hook port (T23): the daemon
        # must refuse a second bootstrap with another token.
        other = {"v": 1, "token_sha256": hashlib.sha256(b"attacker").hexdigest()}
        body = json.dumps({"microvmId": vm, "runHookPayload": json.dumps(other)}).encode()
        req = urllib.request.Request(
            daemon.base_url + "/aws/lambda-microvms/runtime/v1/run", data=body, headers=daemon.headers(), method="POST"
        )
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:  # noqa: S310
                steps["outside_rerun"] = resp.status
        except urllib.error.HTTPError as e:
            steps["outside_rerun"] = e.code

        client.suspend_microvm(microvmIdentifier=vm)
        steps["suspend_state"] = _wait_state(client, vm, {"SUSPENDED", "TERMINATED", "FAILED"})
        client.resume_microvm(microvmIdentifier=vm)
        steps["resume_state"] = _wait_state(client, vm, {"RUNNING", "TERMINATED", "FAILED"})
        steps["health_after_resume"] = _call(daemon, "/v1/health")
        steps["ping_after_resume"] = _call(daemon, "/v1/ping", {"Authorization": f"Bearer {token}"})

        req = urllib.request.Request(app.base_url + "/_probe/seen?since=0", headers=app.headers())
        with urllib.request.urlopen(req, timeout=30) as resp:  # noqa: S310
            seen = json.load(resp)
        steps["app_hooks"] = [
            {k: e.get(k) for k in ("route", "t_ms", "body")} for e in seen.get("events", []) if e.get("kind") == "hook"
        ]
    finally:
        client.terminate_microvm(microvmIdentifier=vm)
        steps["terminate_state"] = _wait_state(client, vm, {"TERMINATED", "FAILED"}, limit=120)
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
