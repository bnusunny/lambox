"""Live test of lmv-init's exec routes in a MicroVM (image built from image/probe/variants/init).

Starts one VM, then through the platform endpoint: runs a command and streams its output,
round-trips stdin, measures 8 MiB of output, checks the daemon-enforced timeout, reconnects
from an offset, runs as another user, and checks that a running exec survives suspend and
resume. Prints one JSON report. Costs money: one 512 MiB VM for a few minutes.

    python -m lmv_probe_driver.init_exec --image lmv-init-exec-arm64 --profile harold
"""

from __future__ import annotations

import argparse
import hashlib
import json
import secrets
import time
import urllib.error
import urllib.request

from websockets.sync.client import connect

from .init_smoke import _wait_state
from .target import AwsTarget

DAEMON_PORT = 9100


class Daemon:
    def __init__(self, target: AwsTarget, token: str):
        self.target = target
        self.token = token

    def headers(self) -> dict:
        h = dict(self.target.headers())
        h["Authorization"] = f"Bearer {self.token}"
        return h

    def call(self, method: str, path: str, body=None):
        data = None if body is None else json.dumps(body).encode()
        headers = self.headers()
        if data is not None:
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(self.target.base_url + path, data=data, headers=headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=60) as resp:  # noqa: S310 - platform endpoint
                text = resp.read().decode()
                status = resp.status
        except urllib.error.HTTPError as e:
            text, status = e.read().decode(), e.code
        try:
            return status, json.loads(text) if text else None
        except ValueError:
            return status, text

    def stream(self, exec_id: str, query: str = "", stdin: bytes | None = None, timeout: float = 120):
        """Read the exec's stream to the end. Returns stdout, stderr, events and seconds taken."""
        url = self.target.ws_url(f"/v1/exec/{exec_id}/stream{query}")
        out, err, events = bytearray(), bytearray(), []
        started = time.monotonic()
        with connect(
            url,
            additional_headers=self.headers(),
            subprotocols=self.target.ws_subprotocols() or None,
            open_timeout=30,
            close_timeout=5,
            max_size=None,
        ) as ws:
            if stdin is not None:
                ws.send(b"\x04" + stdin)
                ws.send(b"\x05" + json.dumps({"op": "stdin_close"}).encode())
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                try:
                    message = ws.recv(timeout=max(1.0, deadline - time.monotonic()))
                except Exception:  # the daemon closed after the exit event
                    break
                if isinstance(message, str):
                    continue
                channel, payload = message[0], message[1:]
                if channel == 1:
                    out += payload
                elif channel == 2:
                    err += payload
                elif channel == 3:
                    events.append(json.loads(payload))
                    if events[-1].get("event") == "exit":
                        break
        return bytes(out), bytes(err), events, round(time.monotonic() - started, 2)


def _exit(events):
    return next((e["result"] for e in events if e.get("event") == "exit"), None)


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
    envelope = {"v": 1, "token_sha256": hashlib.sha256(token.encode()).hexdigest()}
    ingress = f"arn:aws:lambda:{args.region}:aws:network-connector:aws-network-connector:HTTP_INGRESS"
    report: dict = {}

    vm = client.run_microvm(
        imageIdentifier=image_arn(client, args.region, args.image),
        ingressNetworkConnectors=[ingress],
        idlePolicy={"autoResumeEnabled": True, "maxIdleDurationSeconds": 900, "suspendedDurationSeconds": 300},
        maximumDurationInSeconds=900,
        runHookPayload=json.dumps(envelope),
    )["microvmId"]
    report["microvm"] = vm
    try:
        report["run_state"] = _wait_state(client, vm, {"RUNNING", "TERMINATED", "FAILED"})
        d = Daemon(AwsTarget(client, vm, DAEMON_PORT), token)
        report["health"] = d.call("GET", "/v1/health")

        # 1. A command with output on both channels and an exit code.
        script = "uname -m; id -u; cat /proc/1/comm; printf 'to stderr' >&2; exit 7"
        report["basic_start"] = d.call("POST", "/v1/exec", {"id": "basic", "argv": ["/bin/sh", "-c", script]})[0]
        out, err, events, secs = d.stream("basic")
        report["basic"] = {"stdout": out.decode(), "stderr": err.decode(), "exit": _exit(events), "seconds": secs}

        # 2. stdin round trip.
        d.call("POST", "/v1/exec", {"id": "cat", "argv": ["cat"], "stdin": True})
        out, _, events, secs = d.stream("cat", stdin=b"hello from the laptop")
        report["stdin"] = {"stdout": out.decode(), "exit": _exit(events), "seconds": secs}

        # 3. 8 MiB of output, streamed while it is produced.
        d.call("POST", "/v1/exec", {"id": "big", "argv": ["/bin/sh", "-c", "head -c 8388608 /dev/urandom"]})
        out, _, events, secs = d.stream("big")
        result = _exit(events) or {}
        report["throughput"] = {
            "bytes": len(out),
            "stdout_bytes": result.get("stdout_bytes"),
            "truncated": result.get("truncated"),
            "seconds": secs,
            "mib_per_s": round(len(out) / 1048576 / secs, 2) if secs else None,
        }

        # 4. Reconnect from an offset, after the fact.
        out, _, events, _ = d.stream("basic", query="?stdout=6")
        report["resume_offset"] = {"stdout": out.decode(), "exit_code": (_exit(events) or {}).get("code")}

        # 5. The daemon enforces the timeout.
        d.call("POST", "/v1/exec", {"id": "slow", "argv": ["sleep", "60"], "timeout_sec": 2, "kill_grace_sec": 1})
        _, _, events, secs = d.stream("slow")
        report["timeout"] = {"exit": _exit(events), "seconds": secs}

        # 6. Another user, as root inside the guest.
        status, body = d.call("POST", "/v1/exec", {"id": "nobody", "argv": ["id"], "user": "nobody"})
        if status == 201:
            out, err, events, _ = d.stream("nobody")
            report["user_nobody"] = {"stdout": out.decode().strip(), "stderr": err.decode(), "exit": _exit(events)}
        else:
            report["user_nobody"] = {"status": status, "body": body}

        # 7. A running exec across suspend and resume.
        d.call("POST", "/v1/exec", {"id": "long", "argv": ["/bin/sh", "-c", "sleep 600"]})
        client.suspend_microvm(microvmIdentifier=vm)
        report["suspend_state"] = _wait_state(client, vm, {"SUSPENDED", "TERMINATED", "FAILED"})
        client.resume_microvm(microvmIdentifier=vm)
        report["resume_state"] = _wait_state(client, vm, {"RUNNING", "TERMINATED", "FAILED"})
        report["long_after_resume"] = d.call("GET", "/v1/exec/long")
        report["kill_long"] = d.call("POST", "/v1/exec/long/kill")[0]
        _, _, events, secs = d.stream("long")
        report["long_killed"] = {"exit": _exit(events), "seconds": secs}

        report["list"] = [
            (e["id"], e["state"], (e.get("result") or {}).get("kind")) for e in d.call("GET", "/v1/exec")[1]["execs"]
        ]
    finally:
        client.terminate_microvm(microvmIdentifier=vm)
        report["terminate_state"] = _wait_state(client, vm, {"TERMINATED", "FAILED"}, limit=120)
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
