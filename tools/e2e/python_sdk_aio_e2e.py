"""The Python SDK's asyncio API (lambox.aio) end to end against a real MicroVM. Costs
money: one 512 MiB VM for a few minutes. The image must run lambox-init with lambox-probe as the app on
9101, like the images from image/probe/build-init.sh.

    sdks/python/.venv/bin/python tools/e2e/python_sdk_aio_e2e.py <image> [--region R] [--profile P]

Prints one line per check and exits with the number of failures. The VM is terminated at the end.
"""

from __future__ import annotations

import argparse
import asyncio
import io
import os
import tarfile
import time

from lambox import ApiError, Stdout, types
from lambox.aio import AsyncMicrovms

failures = 0


def check(name: str, ok: bool, detail: str = "") -> None:
    global failures
    print(f"{'PASS' if ok else 'FAIL'}  {name}{('  ' + detail) if detail and not ok else ''}", flush=True)
    failures += 0 if ok else 1


async def http_get(port: int, path: str) -> bytes:
    """A minimal HTTP/1.0 GET on 127.0.0.1:port; the body. A reply without a whole header, or
    a reset (the forward's tunnel failed), comes back as what was received, for the check."""
    reader, writer = await asyncio.open_connection("127.0.0.1", port)
    writer.write(f"GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n".encode())
    await writer.drain()
    response = b""
    try:
        while chunk := await asyncio.wait_for(reader.read(65536), 30):
            response += chunk
    except OSError as e:
        return f"<{type(e).__name__} after {response!r}>".encode()
    finally:
        writer.close()
    _, sep, body = response.partition(b"\r\n\r\n")
    return body if sep else f"<no header end in {response!r}>".encode()


async def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("image")
    parser.add_argument("--region")
    parser.add_argument("--profile")
    a = parser.parse_args()
    vms = AsyncMicrovms(region=a.region, profile=a.profile)

    started = time.monotonic()
    vm = await vms.run(a.image, app_payload="tenant-aio", max_idle_seconds=600)
    print(f"run: {vm.microvm_id} ready in {time.monotonic() - started:.1f} s", flush=True)
    try:
        d = await vms.daemon(vm.microvm_id)
        health = await d.health()
        check("health reports ready with exec, fs, tcp", health.state == types.DaemonState.READY and {"exec", "fs", "tcp"} <= set(health.features))

        r = await d.run(["uname", "-m"])
        check("run prints the guest architecture", r.stdout.strip() == b"aarch64", repr(r.stdout))
        r = await d.run(["/bin/sh", "-c", "echo to-stderr >&2; exit 7"])
        check("run returns the remote status and stderr", (r.exit_code, r.stderr) == (7, b"to-stderr\n"), repr(r))
        check("stdin reaches the command", (await d.run(["cat"], stdin=b"piped from asyncio")).stdout == b"piped from asyncio")
        check("a timeout is status 124", (await d.run(["sleep", "30"], timeout=1)).exit_code == 124)

        t0 = time.monotonic()
        done = [0.0] * 10

        async def timed_run(i):
            # Each run's finish time, so a slow round shows whether one run stalled or all were slow.
            r = await d.run(["/bin/sh", "-c", f"sleep 2; echo {i}"])
            done[i] = time.monotonic() - t0
            return r

        results = await asyncio.gather(*(timed_run(i) for i in range(10)))
        elapsed = time.monotonic() - t0
        # All ten complete with the right output, and at least six within 8 s (run one after another,
        # only four would). A slower one is the platform's request limit plus the SDK's retries (10 s per
        # WebSocket open attempt, 60 s in all), so the bound is that window; the times are always printed.
        each = " ".join(f"{s:.1f}" for s in done)
        print(f"      ten commands: max {elapsed:.1f} s, each: {each}", flush=True)
        check("10 two-second commands run at once", [x.stdout for x in results] == [f"{i}\n".encode() for i in range(10)] and sorted(done)[5] < 8 and elapsed < 60,
              f"{elapsed:.1f} s, each: {each}")

        data = os.urandom(1024 * 1024)
        await d.upload("/workspace/blob.bin", data, mode=0o600, mkdirs=True)
        st = await d.stat("/workspace/blob.bin")
        check("upload then stat", (st.size, st.mode) == (len(data), "0600"), repr(st))
        length, chunks = await d.download("/workspace/blob.bin")
        got = b"".join([c async for c in chunks])
        check("download is identical", length == len(data) and got == data)
        buf = io.BytesIO()
        with tarfile.open(fileobj=buf, mode="w") as tf:
            info = tarfile.TarInfo("src/main.py")
            body = b"print('hi')\n"
            info.size = len(body)
            tf.addfile(info, io.BytesIO(body))
        await d.tar_upload("/workspace/proj", buf.getvalue(), mkdirs=True)
        back = b"".join([c async for c in d.tar_download("/workspace/proj")])
        with tarfile.open(fileobj=io.BytesIO(back)) as tf:
            names = sorted(m.name for m in tf.getmembers())
        check("tar up and back down", names == ["src", "src/main.py"], repr(names))
        try:
            await d.read_file("/workspace/missing")
            check("a missing file is E_FS_NOT_FOUND", False)
        except ApiError as e:
            check("a missing file is E_FS_NOT_FOUND", e.code == types.ErrorCode.E_FS_NOT_FOUND)

        async with d.forward(9101) as fwd:
            bodies = await asyncio.gather(*(http_get(fwd.port, "/healthz") for _ in range(5)))
            check("forward carries 5 connections at once to the app", bodies == [b"ok"] * 5,
                  f"{bodies!r} errors={fwd.errors!r}")
            check("forward listens on loopback only", fwd._server.sockets[0].getsockname()[0] == "127.0.0.1")
            check("forward recorded no errors", fwd.errors == [], repr(fwd.errors))

        # A command that runs across suspend and resume: its output arrives complete.
        exec_id = "aio-long"
        await d.exec_start(types.ExecStartRequest(id=exec_id, argv=["/bin/sh", "-c", "i=1; while [ $i -le 20 ]; do echo $i; i=$((i+1)); sleep 1; done"]))

        async def suspend_and_resume() -> None:
            await asyncio.sleep(5)
            await vms.suspend(vm.microvm_id)
            await vms.wait(vm.microvm_id, ["SUSPENDED"])
            await vms.resume(vm.microvm_id)
            await vms.wait(vm.microvm_id, ["RUNNING"])

        cycler = asyncio.ensure_future(suspend_and_resume())
        follower = d.exec_follow(exec_id)
        out = b"".join([e.data async for e in follower if isinstance(e, Stdout)])
        await cycler
        expected = "".join(f"{i}\n" for i in range(1, 21)).encode()
        check("a command's output survives suspend and resume", out == expected, f"got {out!r}")
        check("and the follower reconnected", follower.reconnects >= 1, f"reconnects={follower.reconnects}")
    finally:
        await vms.terminate(vm.microvm_id)
    info = await vms.wait(vm.microvm_id, ["TERMINATED", "TERMINATING"], 120)
    check("terminate", info.state in ("TERMINATED", "TERMINATING"))
    print(f"failures: {failures}")
    return failures


if __name__ == "__main__":
    raise SystemExit(asyncio.run(main()))
