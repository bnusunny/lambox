"""Lifecycle experiments against real MicroVMs (T9, T10, T12 in docs/design/TEST-PLAN.md).

These start MicroVMs, so they cost money and need a test account. Every VM is terminated at
the end, including after an error. Observations are polled from `GetMicrovm`, which is control
plane traffic and does not count as traffic to the VM's endpoint.

Nothing here is checked by an automated test against the service. `tests/test_lifecycle.py`
checks only the helpers that need no AWS.
"""

from __future__ import annotations

import json
import time
from concurrent.futures import ThreadPoolExecutor
from typing import Callable, Dict, List, Optional, Sequence, Tuple

from .checks import Options, _request
from .target import AwsTarget

HOOK_PORT = 9100
Sample = Tuple[float, str, str]  # seconds since the timeline started, state, stateReason


def http_ingress(region: str) -> str:
    return f"arn:aws:lambda:{region}:aws:network-connector:aws-network-connector:HTTP_INGRESS"


def image_arn(client, region: str, name: str) -> str:
    if name.startswith("arn:"):
        return name
    import boto3

    account = boto3.client("sts", region_name=region).get_caller_identity()["Account"]
    return f"arn:aws:lambda:{region}:{account}:microvm-image:{name}"


def run_vm(client, region: str, image: str, idle: Optional[Dict] = None, max_duration: int = 900) -> str:
    kwargs: Dict = {
        "imageIdentifier": image,
        "ingressNetworkConnectors": [http_ingress(region)],
        "maximumDurationInSeconds": max_duration,
    }
    if idle:
        kwargs["idlePolicy"] = idle
    return client.run_microvm(**kwargs)["microvmId"]


def poll(
    client,
    vm: str,
    stop: Callable[[str], bool],
    timeout: float,
    interval: float = 1.0,
    start: Optional[float] = None,
) -> List[Sample]:
    """Sample `GetMicrovm` until `stop(state)` or the timeout. Returns every sample."""
    t0 = start if start is not None else time.monotonic()
    samples: List[Sample] = []
    while True:
        info = client.get_microvm(microvmIdentifier=vm)
        samples.append((round(time.monotonic() - t0, 2), info["state"], info.get("stateReason") or ""))
        if stop(info["state"]) or time.monotonic() - t0 >= timeout:
            return samples
        time.sleep(interval)


def changes(samples: Sequence[Sample]) -> List[Sample]:
    """Only the samples where the state (or its reason) differs from the previous one."""
    out: List[Sample] = []
    for sample in samples:
        if not out or (out[-1][1], out[-1][2]) != (sample[1], sample[2]):
            out.append(sample)
    return out


def first_at(samples: Sequence[Sample], state: str) -> Optional[float]:
    return next((t for t, s, _ in samples if s == state), None)


def post(target, path: str, body: Optional[Dict] = None, method: str = "POST", timeout: float = 60.0) -> Tuple[int, bytes, float]:
    """One request to the probe through the platform. Returns (status, body, seconds)."""
    started = time.monotonic()
    data = json.dumps(body).encode() if body is not None else None
    headers = {"Content-Type": "application/json"} if body is not None else None
    conn, resp = _request(target, method, path, Options(timeout=timeout), headers, data)
    payload = resp.read()
    conn.close()
    return resp.status, payload, round(time.monotonic() - started, 2)


def terminate_quietly(client, vm: str) -> None:
    try:
        client.terminate_microvm(microvmIdentifier=vm)
    except Exception:  # noqa: BLE001 - already gone is fine
        pass


def wait_running(client, vm: str) -> None:
    samples = poll(client, vm, lambda s: s != "PENDING", timeout=120, interval=1.0)
    if samples[-1][1] != "RUNNING":
        raise RuntimeError(f"{vm} did not reach RUNNING: {changes(samples)}")


# ---------------------------------------------------------------------------------------- T9


def t9_exit(client, region: str, image: str, codes: Sequence[int] = (0, 1)) -> List[Dict]:
    """T9: what the platform does when the main process exits after the VM is running."""
    results = []
    for code in codes:
        vm = run_vm(client, region, image, max_duration=600)
        try:
            wait_running(client, vm)
            target = AwsTarget(client, vm, HOOK_PORT)
            status, _, _ = post(target, f"/_probe/exit?code={code}&after_ms=1000")
            t0 = time.monotonic()
            samples = poll(client, vm, lambda s: s in ("TERMINATED",), timeout=120, start=t0)
            results.append({"exit_code": code, "exit_request_status": status, "timeline": changes(samples),
                            "terminated_after_s": first_at(samples, "TERMINATED")})
        finally:
            terminate_quietly(client, vm)
    return results


# --------------------------------------------------------------------------------------- T10


def _t10_scenario(region: str, profile: Optional[str], image: str, name: str, window: float, idle_seconds: int) -> Dict:
    import boto3

    client = boto3.Session(profile_name=profile, region_name=region).client("lambda-microvms")
    vm = run_vm(client, region, image, idle={"maxIdleDurationSeconds": idle_seconds, "suspendedDurationSeconds": 120, "autoResumeEnabled": False}, max_duration=900)
    try:
        wait_running(client, vm)
        target = AwsTarget(client, vm, HOOK_PORT)
        last_outside = time.monotonic()
        post(target, "/healthz", method="GET")  # the last (or only) outside request of scenarios A, C and D

        if name == "busy-only":
            post(target, f"/_probe/busy?secs={int(window) + 60}&threads=1")
        elif name == "selfcall-only":
            post(target, f"/_probe/selfcall?every_ms=5000&count={int(window // 5) + 20}")
        if name in ("busy-only", "selfcall-only"):
            last_outside = time.monotonic()

        samples: List[Sample] = []
        origin = last_outside  # t=0: the last outside request before the quiet period (the start, for outside-polling)
        deadline = origin + window
        next_outside = time.monotonic() + 15
        outside_requests = 1
        while time.monotonic() < deadline:
            if name == "outside-polling" and time.monotonic() >= next_outside:
                post(target, "/healthz", method="GET")
                outside_requests += 1
                next_outside = time.monotonic() + 15
            info = client.get_microvm(microvmIdentifier=vm)
            samples.append((round(time.monotonic() - origin, 2), info["state"], info.get("stateReason") or ""))
            if info["state"] in ("SUSPENDED", "TERMINATED"):
                break
            time.sleep(2)
        return {"scenario": name, "idle_seconds": idle_seconds, "outside_requests": outside_requests,
                "timeline": changes(samples),
                "suspending_after_s": first_at(samples, "SUSPENDING"), "suspended_after_s": first_at(samples, "SUSPENDED"),
                "final_state": samples[-1][1]}
    finally:
        terminate_quietly(client, vm)


def t10_idle(region: str, profile: Optional[str], image: str, window: float = 240.0, idle_seconds: int = 60) -> List[Dict]:
    """T10: does guest-side activity keep a VM awake, and does outside traffic?

    Four VMs at once, each with the same idle policy (auto-resume off, so a suspended VM stays
    suspended): `quiet` (one request, then nothing), `outside-polling` (a request every 15 s),
    `busy-only` (a CPU-bound thread in the guest, no traffic) and `selfcall-only` (requests the
    probe makes to its own port from inside the guest, no outside traffic).
    """
    names = ["quiet", "outside-polling", "busy-only", "selfcall-only"]
    with ThreadPoolExecutor(max_workers=len(names)) as pool:
        futures = [pool.submit(_t10_scenario, region, profile, image, n, window, idle_seconds) for n in names]
        return [f.result() for f in futures]


# --------------------------------------------------------------------------------------- T12


def _hook_events(target, since_seq: int) -> List[Dict]:
    status, body, _ = post(target, f"/_probe/seen?since={since_seq}", method="GET")
    return [e for e in json.loads(body)["events"] if e["kind"] == "hook" and "x-exposure-test" not in e["headers"]]


def t12_resume(client, region: str, image: str, delays_ms: Sequence[int] = (0, 1000, 10000, 50000), over_limit_ms: int = 70000) -> Dict:
    """T12: what a slow /resume hook does to the VM's state and to the first request.

    For each delay: set the probe's resume hook delay, suspend, resume through the API, and sample
    the state. Then an auto-resume case (the first request to a suspended VM) and a case where the
    delay exceeds the image's resume timeout (60 s).
    """
    vm = run_vm(client, region, image, idle={"maxIdleDurationSeconds": 900, "suspendedDurationSeconds": 600, "autoResumeEnabled": True}, max_duration=1500)
    out: Dict = {"cycles": []}
    try:
        wait_running(client, vm)
        target = AwsTarget(client, vm, HOOK_PORT)
        # Start after the hook calls the platform already made (ready, run).
        seq = max((int(e["seq"]) for e in _hook_events(target, 0)), default=0)

        def set_delay(ms: int) -> None:
            post(target, "/_probe/hooks/resume", {"delay_ms": ms}, method="PUT")

        def cycle(delay_ms: int, via_api: bool) -> Dict:
            nonlocal seq
            set_delay(delay_ms)
            t_suspend = time.monotonic()
            client.suspend_microvm(microvmIdentifier=vm)
            suspend_samples = poll(client, vm, lambda s: s in ("SUSPENDED", "TERMINATED"), timeout=90, start=t_suspend)
            row: Dict = {"resume_hook_delay_ms": delay_ms, "suspend_timeline": changes(suspend_samples)}
            if suspend_samples[-1][1] != "SUSPENDED":
                return row
            t_resume = time.monotonic()
            wall_resume = time.time()
            if via_api:
                client.resume_microvm(microvmIdentifier=vm)
                samples = poll(client, vm, lambda s: s in ("RUNNING", "TERMINATED"), timeout=150, start=t_resume, interval=0.5)
                row["resume_timeline"] = changes(samples)
                row["resume_to_running_s"] = first_at(samples, "RUNNING")
                if samples[-1][1] == "RUNNING":
                    status, _, secs = post(target, "/healthz", method="GET")
                    row["first_request_after_running"] = {"status": status, "seconds": secs}
            else:
                try:
                    status, _, secs = post(target, "/healthz", method="GET", timeout=150)
                    row["first_request_to_suspended_vm"] = {"status": status, "seconds": secs}
                except Exception as err:  # noqa: BLE001 - the failure mode is the result
                    row["first_request_to_suspended_vm"] = {"error": f"{type(err).__name__}: {err}", "seconds": round(time.monotonic() - t_resume, 2)}
                info = client.get_microvm(microvmIdentifier=vm)
                row["state_after_request"] = info["state"]
            try:
                events = _hook_events(target, seq)
            except Exception:  # noqa: BLE001 - the VM may be gone; the timeline already says so
                events = []
            if events:
                seq = max(int(e["seq"]) for e in events)
            row["hook_calls_seen"] = [{"hook": e["route"], "seconds_after_resume_call": round(e["unix_ms"] / 1000 - wall_resume, 2)} for e in events]
            return row

        for delay in delays_ms:
            out["cycles"].append(cycle(delay, via_api=True))
        out["auto_resume_with_10s_delay"] = cycle(10000, via_api=False)
        out["over_limit"] = cycle(over_limit_ms, via_api=True)
    finally:
        terminate_quietly(client, vm)
    return out
