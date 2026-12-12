"""Do WebSocket frames count against a MicroVM endpoint's request rate?

One VM. Each phase runs 30 s: a health "detector" sends 3 requests a second throughout (well
under a 512 MiB VM's ~8-11 per second), while one exec stream carries frames at a set rate.
If frames count, the detector's requests are refused once frames push the total over the
limit, and the stream may be cut. A 60 s rest before each phase lets the limiter recover.

  baseline           no stream
  out-N              the command writes N lines a second (daemon to client frames)
  in-N               the client sends N stdin frames a second to `cat > /dev/null`
  baseline           again at the end

    sdks/python/.venv/bin/python tools/e2e/frame_probe.py IMAGE

Costs one VM for about nine minutes. It reaches past the SDK's retries (Daemon._send) on
purpose: the platform's raw answer is the measurement.
"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import time

import boto3

from lambda_microvms import types as t
from lambda_microvms.aio import AsyncMicrovms
from lambda_microvms.daemon import Exit, Stdout
from lambda_microvms.errors import HttpError, LmvError

PHASE = 30.0
REST = 60.0
DETECTOR_RPS = 3


class Detector:
    def __init__(self, d):
        self.d = d
        self.results: dict = {}

    async def one(self):
        # Bypass the SDK's retries: the raw answer is the measurement.
        d = self.d.sync
        try:
            await asyncio.to_thread(d._send, "GET", "/v1/health", None, False, None, 10.0)
            key = "ok"
        except HttpError as e:
            key = str(e.status)
        except LmvError as e:
            key = type(e).__name__
        self.results[key] = self.results.get(key, 0) + 1

    async def run(self, seconds):
        tasks, t0 = [], time.monotonic()
        k = 0
        while time.monotonic() - t0 < seconds:
            tasks.append(asyncio.create_task(self.one()))
            k += 1
            await asyncio.sleep(max(0.0, t0 + k / DETECTOR_RPS - time.monotonic()))
        await asyncio.gather(*tasks)


async def output_phase(d, rate):
    """The command prints `rate` lines a second for PHASE seconds; count frames received."""
    exec_id = f"out-{rate}-{os.urandom(3).hex()}"
    interval = 1.0 / rate
    script = (f"end=$(( $(date +%s) + {int(PHASE)} )); "
              f"while [ $(date +%s) -lt $end ]; do echo x; sleep {interval:.4f}; done")
    await d.exec_start(t.ExecStartRequest(id=exec_id, argv=["/bin/sh", "-c", script]))
    stream = await d.exec_stream(exec_id)
    frames, outcome, t0 = 0, "exit", time.monotonic()
    try:
        while True:
            event = await stream.next(timeout=PHASE + 30)
            if event is None:
                outcome = "stream ended without exit"
                break
            if isinstance(event, Stdout):
                frames += 1
            elif isinstance(event, Exit):
                break
    except Exception as e:  # noqa: BLE001 - the cut itself is a result
        outcome = f"cut: {type(e).__name__}: {str(e)[:80]}"
    await stream.close()
    try:
        await d.exec_ack(exec_id)
    except LmvError:
        pass
    return {"frames": frames, "frames_per_s": round(frames / max(time.monotonic() - t0, 0.001), 1), "stream": outcome}


async def input_phase(d, rate):
    """Send `rate` stdin frames a second for PHASE seconds to `cat > /dev/null`."""
    exec_id = f"in-{rate}-{os.urandom(3).hex()}"
    await d.exec_start(t.ExecStartRequest(id=exec_id, argv=["/bin/sh", "-c", "cat > /dev/null"], stdin=True))
    stream = await d.exec_stream(exec_id)
    sent, outcome, t0 = 0, "exit", time.monotonic()
    try:
        while time.monotonic() - t0 < PHASE:
            await stream.send_stdin(b"x\n")
            sent += 1
            await asyncio.sleep(max(0.0, t0 + sent / rate - time.monotonic()))
        await stream.close_stdin()
        while True:
            event = await stream.next(timeout=30)
            if event is None or isinstance(event, Exit):
                break
    except Exception as e:  # noqa: BLE001
        outcome = f"cut: {type(e).__name__}: {str(e)[:80]}"
    await stream.close()
    try:
        await d.exec_ack(exec_id)
    except LmvError:
        pass
    return {"frames": sent, "frames_per_s": round(sent / max(time.monotonic() - t0, 0.001), 1), "stream": outcome}


async def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("image")
    a = ap.parse_args()
    vms = AsyncMicrovms(session=boto3.Session(profile_name=os.environ.get("AWS_PROFILE"), region_name="us-west-2"))
    vm = await vms.run(a.image, max_idle_seconds=1800, max_duration_seconds=3600)
    print(json.dumps({"vm": vm.microvm_id}), flush=True)
    try:
        d = await vms.daemon(vm.microvm_id)
        await d.run(["true"])
        phases = [("baseline", None, 0), ("out", output_phase, 10), ("out", output_phase, 50), ("out", output_phase, 200),
                  ("in", input_phase, 10), ("in", input_phase, 50), ("in", input_phase, 200), ("baseline", None, 0)]
        for name, fn, rate in phases:
            await asyncio.sleep(REST)
            det = Detector(d)
            if fn is None:
                await det.run(PHASE)
                stream = {}
            else:
                stream, _ = await asyncio.gather(fn(d, rate), det.run(PHASE))
            print(json.dumps({"phase": f"{name}-{rate}" if rate else name, "detector": det.results, **stream}), flush=True)
    finally:
        await vms.terminate(vm.microvm_id)
        print(json.dumps({"terminated": vm.microvm_id}), flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(asyncio.run(main()))
