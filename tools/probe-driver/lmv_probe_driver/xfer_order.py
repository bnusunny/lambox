"""Is MicroVM transfer speed limited per VM, with an initial burst? A fresh VM makes 8 MiB in
the guest (no upload first), then moves it five times, alternating the exec WebSocket and
HTTP GET, and times each. Prints one JSON report.

    python -m lmv_probe_driver.xfer_order --image lmv-init-fs-arm64 --profile harold
"""

from __future__ import annotations

import argparse
import hashlib
import json
import secrets
import time

from .init_exec import Daemon
from .init_fs import _p, _raw
from .init_smoke import _wait_state
from .target import AwsTarget

MIB8 = 8 * 1024 * 1024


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
    runs = []
    report: dict = {"runs": runs}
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
        d.call("POST", "/v1/exec", {"id": "make", "argv": ["/bin/sh", "-c", f"head -c {MIB8} /dev/urandom > /tmp/m.bin"]})
        d.stream("make")
        for i, way in enumerate(["websocket", "http", "websocket", "http", "websocket"]):
            if way == "websocket":
                exec_id = f"ws{i}"
                d.call("POST", "/v1/exec", {"id": exec_id, "argv": ["cat", "/tmp/m.bin"]})
                time.sleep(1.0)  # finished into the ring: time delivery only
                out, _, _, secs = d.stream(exec_id)
                size = len(out)
            else:
                _, body, _, secs = _raw(d, "GET", f"/v1/fs/file?path={_p('/tmp/m.bin')}")
                size = len(body)
            runs.append({"order": i + 1, "way": way, "bytes": size, "seconds": secs, "mib_s": round(size / 1048576 / secs, 1)})
    finally:
        client.terminate_microvm(microvmIdentifier=vm)
        report["terminate_state"] = _wait_state(client, vm, {"TERMINATED", "FAILED"}, limit=120)
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
