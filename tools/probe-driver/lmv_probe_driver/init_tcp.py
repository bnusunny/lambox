"""Live test of lmv-init's TCP tunnel in a MicroVM (image built from image/probe/variants/init).

The probe runs as the app on 127.0.0.1:9101. Every request here goes to the daemon on 9100
with a platform token scoped to 9100 only, and the daemon makes the onward connection, so this
also checks that a tunnel needs no token for the target port. Checks: an HTTP request through
the tunnel, 4 MiB down and up through it, a closed port, three tunnels at once, and a tunnel
held open across suspend and resume. Prints one JSON report. Costs money: one 512 MiB VM for a
few minutes.

    python -m lmv_probe_driver.init_tcp --image lmv-init-tcp-arm64 --profile harold
"""

from __future__ import annotations

import argparse
import hashlib
import json
import secrets
import time
from concurrent.futures import ThreadPoolExecutor

from websockets.exceptions import ConnectionClosed, InvalidStatus
from websockets.sync.client import connect

from .init_exec import Daemon
from .init_smoke import _wait_state
from .target import AwsTarget

APP_PORT = 9101
EOF = json.dumps({"op": "eof"})


class Tunnel:
    def __init__(self, d: Daemon, port: int):
        self.ws = connect(
            d.target.ws_url(f"/v1/tcp?port={port}"),
            additional_headers=d.headers(),
            subprotocols=d.target.ws_subprotocols() or None,
            open_timeout=30,
            close_timeout=5,
            max_size=None,
        )

    def send(self, data: bytes) -> None:
        self.ws.send(data)

    def read_until(self, predicate, timeout: float = 120) -> tuple[bytes, bool]:
        """Read binary frames until `predicate(buffer)` or the guest's eof. Returns bytes and eof."""
        buf = bytearray()
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline and not predicate(bytes(buf)):
            try:
                message = self.ws.recv(timeout=max(1.0, deadline - time.monotonic()))
            except (TimeoutError, ConnectionClosed):
                break
            if isinstance(message, str):
                return bytes(buf), True
            buf += message
        return bytes(buf), False

    def finish(self) -> int | None:
        """Send our eof, read to the end, return the close code."""
        try:
            self.ws.send(EOF)
            while True:
                self.ws.recv(timeout=30)
        except ConnectionClosed as closed:
            return closed.rcvd.code if closed.rcvd else None
        except TimeoutError:
            return None
        finally:
            self.ws.close()


def _http(path: str, method: str = "GET", body: bytes = b"") -> bytes:
    head = f"{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {len(body)}\r\nConnection: keep-alive\r\n\r\n"
    return head.encode() + body


def _complete(expect_body: int):
    """A predicate: a full HTTP response with `expect_body` bytes of body (Content-Length)."""

    def done(buf: bytes) -> bool:
        head_end = buf.find(b"\r\n\r\n")
        return head_end >= 0 and len(buf) - head_end - 4 >= expect_body

    return done


def _content_length(buf: bytes) -> int:
    for line in buf.split(b"\r\n\r\n", 1)[0].split(b"\r\n"):
        if line.lower().startswith(b"content-length:"):
            return int(line.split(b":", 1)[1])
    return -1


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
        _wait_state(client, vm, {"RUNNING", "TERMINATED", "FAILED"})
        d = Daemon(AwsTarget(client, vm, 9100), token)
        report["features"] = d.call("GET", "/v1/health")[1].get("features")

        # 1. One HTTP request through the tunnel, then a clean double half-close.
        started = time.monotonic()
        t = Tunnel(d, APP_PORT)
        opened = round(time.monotonic() - started, 2)
        t.send(_http("/healthz"))
        response, _ = t.read_until(_complete(2), timeout=30)
        report["healthz"] = {"open_s": opened, "status_line": response.split(b"\r\n", 1)[0].decode(), "body": response.split(b"\r\n\r\n", 1)[-1].decode()}

        # 2. 4 MiB down and 4 MiB up on the same connection.
        size = 4 * 1024 * 1024
        started = time.monotonic()
        t.send(_http(f"/echo/download?bytes={size}"))
        response, _ = t.read_until(_complete(size), timeout=180)
        down = round(time.monotonic() - started, 2)
        body = response.split(b"\r\n\r\n", 1)[-1]
        report["download_4mib"] = {"content_length": _content_length(response), "body_bytes": len(body), "seconds": down, "mib_s": round(4 / down, 1)}
        payload = bytes(i % 251 for i in range(size))
        started = time.monotonic()
        t.send(_http("/echo/upload", "PUT", payload))
        response, _ = t.read_until(lambda b: b"\r\n\r\n" in b and b.rstrip().endswith(b"}"), timeout=180)
        up = round(time.monotonic() - started, 2)
        report["upload_4mib"] = {"response": response.split(b"\r\n\r\n", 1)[-1].decode()[:200], "seconds": up, "mib_s": round(4 / up, 1)}
        report["close_code"] = t.finish()

        # 3. A port with nothing listening.
        try:
            Tunnel(d, 9999)
            report["closed_port"] = "opened (unexpected)"
        except InvalidStatus as e:
            report["closed_port"] = {"status": e.response.status_code, "body": e.response.body.decode()[:200]}

        # 4. Three tunnels at once.
        def one(i: int):
            tunnel = Tunnel(d, APP_PORT)
            tunnel.send(_http("/_probe/state"))
            got, _ = tunnel.read_until(lambda b: b.rstrip().endswith(b"}"), timeout=30)
            code = tunnel.finish()
            return {"ok": got.startswith(b"HTTP/1.1 200"), "close": code}

        with ThreadPoolExecutor(3) as pool:
            report["concurrent"] = list(pool.map(one, range(3)))

        # 5. A tunnel held open across suspend and resume.
        t = Tunnel(d, APP_PORT)
        t.send(_http("/healthz"))
        before, _ = t.read_until(_complete(2), timeout=30)
        client.suspend_microvm(microvmIdentifier=vm)
        report["suspend_state"] = _wait_state(client, vm, {"SUSPENDED", "TERMINATED", "FAILED"})
        client.resume_microvm(microvmIdentifier=vm)
        report["resume_state"] = _wait_state(client, vm, {"RUNNING", "TERMINATED", "FAILED"})
        try:
            t.send(_http("/healthz"))
            after, eof = t.read_until(_complete(2), timeout=30)
            report["across_suspend"] = {"before_ok": before.startswith(b"HTTP/1.1 200"), "after": after[:60].decode(errors="replace"), "eof": eof}
        except ConnectionClosed as closed:
            report["across_suspend"] = {"before_ok": before.startswith(b"HTTP/1.1 200"), "closed": [closed.rcvd.code if closed.rcvd else None, closed.rcvd.reason if closed.rcvd else None]}
        try:
            t.ws.close()
        except Exception:
            pass
        # A new tunnel after resume.
        t = Tunnel(d, APP_PORT)
        t.send(_http("/healthz"))
        after, _ = t.read_until(_complete(2), timeout=30)
        report["new_tunnel_after_resume"] = after.split(b"\r\n", 1)[0].decode()
        t.finish()
    finally:
        client.terminate_microvm(microvmIdentifier=vm)
        report["terminate_state"] = _wait_state(client, vm, {"TERMINATED", "FAILED"}, limit=120)
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
