"""The Python SDK (sdks/python) end to end against a real MicroVM. Costs money: one 512 MiB VM for
a few minutes. The image must run lmv-init with lmv-probe as the app on 9101, like the images
from image/probe/build-init.sh.

    sdks/python/.venv/bin/python tools/e2e/python_sdk_e2e.py <image> [--region R] [--profile P]

Prints one line per check and exits with the number of failures. The VM is terminated at the end.
"""

from __future__ import annotations

import argparse
import io
import os
import socket
import tarfile
import threading
import time
import urllib.request

from lambda_microvms import ApiError, Microvms, Stdout, types

failures = 0


def check(name: str, ok: bool, detail: str = "") -> None:
    global failures
    print(f"{'PASS' if ok else 'FAIL'}  {name}{('  ' + detail) if detail and not ok else ''}", flush=True)
    failures += 0 if ok else 1


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("image")
    parser.add_argument("--region")
    parser.add_argument("--profile")
    a = parser.parse_args()
    vms = Microvms(region=a.region, profile=a.profile)

    started = time.monotonic()
    vm = vms.run(a.image, app_payload="tenant-py", max_idle_seconds=600)
    print(f"run: {vm.microvm_id} ready in {time.monotonic() - started:.1f} s", flush=True)
    try:
        d = vms.daemon(vm.microvm_id)
        health = d.health()
        check("health reports ready with exec, fs, tcp", health.state == types.DaemonState.READY and {"exec", "fs", "tcp"} <= set(health.features))

        r = d.run(["uname", "-m"])
        check("run prints the guest architecture", r.stdout.strip() == b"aarch64", repr(r.stdout))
        r = d.run(["/bin/sh", "-c", "echo to-stderr >&2; exit 7"])
        check("run returns the remote status and stderr", (r.exit_code, r.stderr) == (7, b"to-stderr\n"), repr(r))
        check("stdin reaches the command", d.run(["cat"], stdin=b"piped from python").stdout == b"piped from python")
        check("a timeout is status 124", d.run(["sleep", "30"], timeout=1).exit_code == 124)

        data = os.urandom(1024 * 1024)
        d.upload("/workspace/blob.bin", data, mode=0o600, mkdirs=True)
        st = d.stat("/workspace/blob.bin")
        check("upload then stat", (st.size, st.mode) == (len(data), "0600"), repr(st))
        check("download is identical", d.read_file("/workspace/blob.bin") == data)
        buf = io.BytesIO()
        with tarfile.open(fileobj=buf, mode="w") as tf:
            info = tarfile.TarInfo("src/main.py")
            body = b"print('hi')\n"
            info.size = len(body)
            tf.addfile(info, io.BytesIO(body))
        d.tar_upload("/workspace/proj", buf.getvalue(), mkdirs=True)
        back = b"".join(d.tar_download("/workspace/proj"))
        with tarfile.open(fileobj=io.BytesIO(back)) as tf:
            names = sorted(m.name for m in tf.getmembers())
        check("tar up and back down", names == ["src", "src/main.py"], repr(names))
        try:
            d.read_file("/workspace/missing")
            check("a missing file is E_FS_NOT_FOUND", False)
        except ApiError as e:
            check("a missing file is E_FS_NOT_FOUND", e.code == types.ErrorCode.E_FS_NOT_FOUND)

        with d.forward(9101) as fwd:
            body = urllib.request.urlopen(f"http://127.0.0.1:{fwd.port}/healthz", timeout=30).read()
            check("forward reaches the app in the VM", body == b"ok", repr(body))
            check("forward listens on loopback only", fwd._listener.getsockname()[0] == "127.0.0.1")

        # A command that runs across suspend and resume: its output arrives complete.
        exec_id = "py-long"
        d.exec_start(types.ExecStartRequest(id=exec_id, argv=["/bin/sh", "-c", "i=1; while [ $i -le 20 ]; do echo $i; i=$((i+1)); sleep 1; done"]))

        def suspend_and_resume() -> None:
            time.sleep(5)
            vms.suspend(vm.microvm_id)
            vms.wait(vm.microvm_id, ["SUSPENDED"])
            vms.resume(vm.microvm_id)
            vms.wait(vm.microvm_id, ["RUNNING"])

        cycler = threading.Thread(target=suspend_and_resume)
        cycler.start()
        follower = d.exec_follow(exec_id)
        out = b"".join(e.data for e in follower if isinstance(e, Stdout))
        cycler.join()
        expected = "".join(f"{i}\n" for i in range(1, 21)).encode()
        check("a command's output survives suspend and resume", out == expected, f"got {out!r}")
        check("and the follower reconnected", follower.reconnects >= 1, f"reconnects={follower.reconnects}")
    finally:
        vms.terminate(vm.microvm_id)
    info = vms.wait(vm.microvm_id, ["TERMINATED", "TERMINATING"], 120)
    check("terminate", info.state in ("TERMINATED", "TERMINATING"))
    print(f"failures: {failures}")
    return failures


if __name__ == "__main__":
    raise SystemExit(main())
