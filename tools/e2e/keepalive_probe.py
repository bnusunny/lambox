"""The Python SDK's keepalive and a port forward across an idle suspend, on one real MicroVM. Costs
money: one 512 MiB VM for about 6 minutes. The image must run lambox-init with lambox-probe as the
app on 9101 (image/probe/build-init.sh).

    sdks/python/.venv/bin/python tools/e2e/keepalive_probe.py <image> [--region R] [--profile P]

Steps (idle limit 60 s, auto-resume on):
  1. A daemon with `keepalive=20` and nothing else in use: the VM must stay RUNNING for 180 s.
  2. `close()` the keepalive: the VM must suspend by itself.
  3. A forward: its first connection must work (the request resumes the VM).
  4. Suspend the VM with the API while a connection is held: that connection must fail with a
     reset; a new connection through the same forward must work, with no reopening.
Prints one line per check and exits with the number of failures. The VM is terminated at the end.
"""

from __future__ import annotations

import argparse
import socket
import time
import urllib.request

from lambox import Microvms

failures = 0


def check(name: str, ok: bool, detail: str = "") -> None:
    global failures
    print(f"{'PASS' if ok else 'FAIL'}  {name}  {detail}", flush=True)
    failures += 0 if ok else 1


def main() -> int:
    p = argparse.ArgumentParser()
    p.add_argument("image")
    p.add_argument("--region", default="us-west-2")
    p.add_argument("--profile")
    a = p.parse_args()
    vms = Microvms(region=a.region, profile=a.profile)
    vm = vms.run(a.image, app_payload="keepalive", max_idle_seconds=60, suspended_seconds=600)
    print("vm", vm.microvm_id, flush=True)
    try:
        d = vms.daemon(vm.microvm_id, keepalive=20)
        t0 = time.monotonic()
        states = set()
        while time.monotonic() - t0 < 180:
            states.add(vms.get(vm.microvm_id).state)
            time.sleep(10)
        check("keepalive holds the VM past the 60 s idle limit for 180 s", states == {"RUNNING"}, f"states seen: {sorted(states)}")

        d.close()
        t1 = time.monotonic()
        info = vms.wait(vm.microvm_id, ["SUSPENDED"], timeout=240)
        check("without the keepalive the VM suspends on its own", info.state == "SUSPENDED", f"after {time.monotonic() - t1:.0f} s")

        with d.forward(9101) as fwd:
            url = f"http://127.0.0.1:{fwd.port}/healthz"
            t2 = time.monotonic()
            check("the first connection after an idle suspend works, no reopening", urllib.request.urlopen(url, timeout=120).read() == b"ok", f"{time.monotonic() - t2:.1f} s, state {vms.get(vm.microvm_id).state}")
            held = socket.create_connection(("127.0.0.1", fwd.port))
            held.sendall(b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n")
            check("held connection answered", b"ok" in held.recv(4096))
            # An explicit suspend, because a held tunnel's own ping frames would keep the VM running.
            vms.suspend(vm.microvm_id)
            vms.wait(vm.microvm_id, ["SUSPENDED"], timeout=60)
            time.sleep(2)
            held.settimeout(30)
            try:
                held.sendall(b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n")
                data = held.recv(4096)
                check("the connection held across the suspend is reset, not ended cleanly", False, repr(data))
            except ConnectionResetError:
                check("the connection held across the suspend is reset, not ended cleanly", True)
            held.close()
            t3 = time.monotonic()
            body = urllib.request.urlopen(url, timeout=120).read()
            check("a new connection through the same forward works after the explicit suspend", body == b"ok", f"{time.monotonic() - t3:.1f} s, state {vms.get(vm.microvm_id).state}")
    finally:
        vms.terminate(vm.microvm_id)
    return failures


if __name__ == "__main__":
    raise SystemExit(main())
