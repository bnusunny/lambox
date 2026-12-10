"""Where does file-transfer time go? One VM, the same 8 MiB of one file, moved three ways:
read inside the guest (dd), streamed over the exec WebSocket (head -c), and downloaded over
HTTP (GET /v1/fs/file with a Range). Also times a 32 MiB HTTP upload and a second HTTP
download. Prints one JSON report.

    python -m lmv_probe_driver.xfer_compare --image lmv-init-fs-arm64 --profile harold
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import secrets
import time

from .init_exec import Daemon, _exit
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
        d.call("GET", "/v1/health")  # warm the connection path

        data = os.urandom(32 * 1024 * 1024)
        status, _, _, secs = _raw(d, "PUT", f"/v1/fs/file?path={_p('/tmp/big.bin')}", data)
        report["http_upload_32mib"] = {"status": status, "seconds": secs, "mib_s": round(32 / secs, 1)}

        d.call("POST", "/v1/exec", {"id": "dd", "argv": ["/bin/sh", "-c", "dd if=/tmp/big.bin of=/dev/null bs=1M 2>&1 | tail -1; df -h /tmp | tail -1; nproc"]})
        out, _, _, _ = d.stream("dd")
        report["guest_read_and_info"] = out.decode().strip().splitlines()

        d.call("POST", "/v1/exec", {"id": "ws8", "argv": ["head", "-c", str(MIB8), "/tmp/big.bin"]})
        time.sleep(1.0)  # let it finish into the ring, so this times delivery only
        out, _, events, secs = d.stream("ws8")
        report["websocket_8mib"] = {"bytes": len(out), "equal": out == data[:MIB8], "seconds": secs, "mib_s": round(8 / secs, 1), "exit": (_exit(events) or {}).get("code")}

        for attempt in (1, 2):
            status, body, _, secs = _raw(d, "GET", f"/v1/fs/file?path={_p('/tmp/big.bin')}", headers={"Range": f"bytes=0-{MIB8 - 1}"})
            report[f"http_get_8mib_{attempt}"] = {"status": status, "equal": body == data[:MIB8], "seconds": secs, "mib_s": round(8 / secs, 1)}
    finally:
        client.terminate_microvm(microvmIdentifier=vm)
        report["terminate_state"] = _wait_state(client, vm, {"TERMINATED", "FAILED"}, limit=120)
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
