"""Which held connections reset the platform idle timer (PLATFORM-FINDINGS.md, "What resets the idle
timer"). Costs money: one 512 MiB VM per case. The image must run lambox-init with lambox-probe as
the app on 9101 (image/probe/build-init.sh).

    sdks/python/.venv/bin/python tools/e2e/idle_probe.py <image> CASE [CASE...] [--idle 60] [--window 300]

Cases: quiet, tunnel-ping, tunnel-noping, slow-noping, slow-ping, exec-noping, exec-ping, health.
All cases named run at once, each on its own VM, and every VM is terminated at the end. Prints
the seconds after the VM was ready at which its state first left RUNNING, or "RUNNING" if it never did.
"""

from __future__ import annotations

import argparse
import sys
import threading
import time

from websockets.sync.client import connect

from lambox import Microvms
from lambox import daemon as dm
from lambox import _types as t


def open_ws(d, path: str, ping: bool):
    """A WebSocket like `Daemon._websocket`, with the library's own keepalive pings on or off."""
    url, headers, subprotocols = d._ws_handshake(path, False)
    return connect(url, additional_headers=headers, subprotocols=subprotocols, open_timeout=20,
                   max_size=None, ping_interval=20 if ping else None, **dm._LEGACY)


def hold(case: str, d, stop: threading.Event) -> None:
    ping = case.endswith("-ping")
    if case.startswith("tunnel"):
        ws = open_ws(d, "/v1/tcp?port=9101", ping)
        stop.wait()
        ws.close()
    elif case.startswith("slow"):
        ws = open_ws(d, "/v1/tcp?port=9101", ping)
        # An upload that never finishes: one body byte every 20 s over the open tunnel.
        ws.send(b"PUT /echo/upload HTTP/1.1\r\nHost: x\r\nContent-Length: 100000\r\n\r\n")
        while not stop.wait(20):
            ws.send(b"x")
        ws.close()
    elif case.startswith("exec"):
        req = dm._command_request(["sleep", "3000"], None, None, False, None, False, None)
        d.exec_start(req)
        ws = open_ws(d, f"/v1/exec/{req.id}/stream?stdout=0&stderr=0", ping)
        stop.wait()
        ws.close()
    elif case == "health":
        while not stop.wait(20):
            d.health()


def main() -> int:
    p = argparse.ArgumentParser()
    p.add_argument("image")
    p.add_argument("cases", nargs="+")
    p.add_argument("--idle", type=int, default=60)
    p.add_argument("--window", type=int, default=300)
    p.add_argument("--region", default="us-west-2")
    p.add_argument("--profile")
    a = p.parse_args()
    vms = Microvms(region=a.region, profile=a.profile)
    started = {}
    try:
        for case in a.cases:
            started[case] = vms.run(a.image, app_payload="idle", max_idle_seconds=a.idle, suspended_seconds=3000)
        stop = threading.Event()
        t0 = time.monotonic()
        for case, vm in started.items():
            d = vms.daemon(vm.microvm_id)
            threading.Thread(target=hold, args=(case, d, stop), daemon=True).start()
        left = {}
        while time.monotonic() - t0 < a.window:
            for case, vm in started.items():
                if case in left:
                    continue
                state = vms.get(vm.microvm_id).state
                if state != "RUNNING":
                    left[case] = (time.monotonic() - t0, state)
            time.sleep(5)
        stop.set()
        for case in a.cases:
            when = left.get(case)
            print(f"{case:15} {'RUNNING for ' + str(a.window) + ' s' if when is None else f'{when[1]} at {when[0]:.0f} s'}", flush=True)
    finally:
        for vm in started.values():
            try:
                vms.terminate(vm.microvm_id)
            except Exception as e:  # noqa: BLE001
                print("terminate failed", vm.microvm_id, e, file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
