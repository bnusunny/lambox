"""Live test of lmv-init's file routes in a MicroVM (image built from image/probe/variants/init).

Starts one VM, then through the platform endpoint: uploads and downloads files (with Range
and a 32 MiB round trip), gives a file to another user, uploads a tar tree and reads it
back, checks that a hostile tar is refused, archives a real guest directory, and runs an
uploaded script with exec. Prints one JSON report. Costs money: one 512 MiB VM for a few
minutes.

    python -m lmv_probe_driver.init_fs --image lmv-init-fs-arm64 --profile harold
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
import secrets
import tarfile
import time
import urllib.error
import urllib.parse
import urllib.request

from .init_exec import Daemon, _exit
from .init_smoke import _wait_state
from .target import AwsTarget

DAEMON_PORT = 9100


def _raw(d: Daemon, method: str, path: str, body: bytes | None = None, headers: dict | None = None):
    h = d.headers()
    h.update(headers or {})
    req = urllib.request.Request(d.target.base_url + path, data=body, headers=h, method=method)
    started = time.monotonic()
    try:
        with urllib.request.urlopen(req, timeout=300) as resp:  # noqa: S310 - platform endpoint
            data, status, rh = resp.read(), resp.status, dict(resp.headers)
    except urllib.error.HTTPError as e:
        data, status, rh = e.read(), e.code, dict(e.headers)
    return status, data, rh, round(time.monotonic() - started, 2)


def _p(path: str) -> str:
    return urllib.parse.quote(path, safe="/")


def _tar(members) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.USTAR_FORMAT) as tf:
        for name, kind, payload in members:
            info = tarfile.TarInfo(name)
            info.mtime = 1_700_000_000
            if kind == "dir":
                info.type, info.mode = tarfile.DIRTYPE, 0o755
                tf.addfile(info)
            elif kind == "symlink":
                info.type, info.linkname = tarfile.SYMTYPE, payload
                tf.addfile(info)
            else:
                info.size, info.mode = len(payload), 0o644
                tf.addfile(info, io.BytesIO(payload))
    return buf.getvalue()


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
        report["features"] = d.call("GET", "/v1/health")[1].get("features")

        # 1. A small file: mkdirs, mode, stat, download, Range.
        small = bytes(range(256)) * 4
        status, body, _, _ = _raw(d, "PUT", f"/v1/fs/file?path={_p('/tmp/a/b/c.bin')}&mode=0640&mkdirs=1", small)
        report["small_put"] = [status, json.loads(body or b"null")]
        report["small_stat"] = d.call("GET", f"/v1/fs/stat?path={_p('/tmp/a/b/c.bin')}")[1]
        status, body, _, _ = _raw(d, "GET", f"/v1/fs/file?path={_p('/tmp/a/b/c.bin')}")
        report["small_get_equal"] = status == 200 and body == small
        status, body, headers, _ = _raw(d, "GET", f"/v1/fs/file?path={_p('/tmp/a/b/c.bin')}", headers={"Range": "bytes=10-19"})
        lowered = {k.lower(): v for k, v in headers.items()}
        report["range"] = {"status": status, "equal": body == small[10:20], "content_range": lowered.get("content-range")}

        # 2. 32 MiB both ways.
        big = os.urandom(32 * 1024 * 1024)
        status, body, _, up = _raw(d, "PUT", f"/v1/fs/file?path={_p('/tmp/big.bin')}", big)
        status_get, data, _, down = _raw(d, "GET", f"/v1/fs/file?path={_p('/tmp/big.bin')}")
        report["big"] = {
            "put_status": status,
            "get_status": status_get,
            "equal": hashlib.sha256(data).digest() == hashlib.sha256(big).digest(),
            "upload_s": up,
            "download_s": down,
            "upload_mib_s": round(32 / up, 1) if up else None,
            "download_mib_s": round(32 / down, 1) if down else None,
        }

        # 3. A file given to another user.
        status, body, _, _ = _raw(d, "PUT", f"/v1/fs/file?path={_p('/tmp/owned.txt')}&user=nobody", b"mine")
        stat = d.call("GET", f"/v1/fs/stat?path={_p('/tmp/owned.txt')}")[1]
        report["owned_by_nobody"] = {"status": status, "uid": stat.get("uid"), "gid": stat.get("gid")}

        # 4. A tar tree in, and back out.
        tree = _tar(
            [
                ("proj", "dir", None),
                ("proj/src", "dir", None),
                ("proj/src/main.py", "file", b"print('hi from the guest')\n"),
                ("proj/README", "file", b"readme\n"),
                ("proj/latest", "symlink", "src/main.py"),
            ]
        )
        status, body, _, _ = _raw(d, "PUT", f"/v1/fs/tar?path={_p('/workspace')}&mkdirs=1", tree)
        report["tar_put"] = [status, json.loads(body or b"null")]
        status, body, _, _ = _raw(d, "GET", f"/v1/fs/tar?path={_p('/workspace')}")
        with tarfile.open(fileobj=io.BytesIO(body)) as tf:
            report["tar_get_names"] = sorted(m.name for m in tf.getmembers())
            link = tf.getmember("proj/latest")
            report["tar_get_symlink"] = [link.issym(), link.linkname]

        # 5. A hostile tar is refused and writes nothing.
        evil = _tar([("../escaped", "file", b"x")])
        status, body, _, _ = _raw(d, "PUT", f"/v1/fs/tar?path={_p('/workspace')}", evil)
        report["hostile"] = {
            "status": status,
            "code": json.loads(body or b"{}").get("code"),
            "escaped_exists": d.call("GET", f"/v1/fs/stat?path={_p('/escaped')}")[1].get("exists"),
        }

        # 6. A real guest tree: /etc, with whatever symlinks and modes the image has.
        status, body, _, secs = _raw(d, "GET", f"/v1/fs/tar?path={_p('/etc')}")
        with tarfile.open(fileobj=io.BytesIO(body)) as tf:
            members = tf.getmembers()
        report["etc_tar"] = {
            "status": status,
            "bytes": len(body),
            "members": len(members),
            "symlinks": sum(m.issym() for m in members),
            "seconds": secs,
        }

        # 7. Files and exec together: upload a script, run it.
        _raw(d, "PUT", f"/v1/fs/file?path={_p('/workspace/run.sh')}&mode=0755", b"#!/bin/sh\npython3 --version 2>&1 || true\nls /workspace/proj/src\n")
        d.call("POST", "/v1/exec", {"id": "script", "argv": ["/workspace/run.sh"]})
        out, err, events, _ = d.stream("script")
        report["uploaded_script"] = {"stdout": out.decode(), "stderr": err.decode(), "exit": _exit(events)}
    finally:
        client.terminate_microvm(microvmIdentifier=vm)
        report["terminate_state"] = _wait_state(client, vm, {"TERMINATED", "FAILED"}, limit=120)
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
