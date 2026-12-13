"""Run the driver's checks, and the probe's own behavior, against a probe on this machine."""

import json
import urllib.error
import urllib.request

import pytest

from lambox_probe_driver.checks import CHECKS, Options, run_checks
from lambox_probe_driver.target import StaticTarget

HOOK_PATH = "/aws/lambda-microvms/runtime/v1/"


def call(url, method="GET", body=None, headers=None):
    req = urllib.request.Request(url, data=body, method=method, headers=headers or {})
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return resp.status, resp.read()
    except urllib.error.HTTPError as err:
        return err.code, err.read()


def post_hook(probe, name, body=b"{}"):
    return call(probe.url + HOOK_PATH + name, "POST", body)


@pytest.mark.parametrize("check_id", list(CHECKS))
def test_each_check_passes_against_a_local_probe(probe, check_id):
    opts = Options(sizes=[1 << 20, 3_000_001], idle_seconds=3.0)
    (result,) = run_checks(StaticTarget(probe.url), opts, [check_id])
    assert result.ok, result.detail


def test_a_check_fails_when_the_probe_is_not_there():
    results = run_checks(StaticTarget("http://127.0.0.1:1"), Options(timeout=2), ["upload"])
    assert results[0].ok is False


def test_all_six_hooks_are_recorded_with_their_bodies(probe):
    for name in ("ready", "validate", "run", "resume", "suspend", "terminate"):
        status, _ = post_hook(probe, name, json.dumps({"runHookPayload": name}).encode())
        assert status == 200
    status, body = call(probe.url + "/_probe/seen")
    events = [e for e in json.loads(body)["events"] if e["kind"] == "hook"]
    assert [e["route"] for e in events] == ["ready", "validate", "run", "resume", "suspend", "terminate"]
    assert json.loads(events[2]["body"]) == {"runHookPayload": "run"}
    assert json.loads(body)["counters"]["hook"] == 6


def test_an_unknown_hook_is_a_404(probe):
    assert post_hook(probe, "bogus")[0] == 404


def test_ready_answers_503_immediately_the_configured_number_of_times(start_probe):
    probe = start_probe("--ready-fail-first", "2")
    assert [post_hook(probe, "ready")[0] for _ in range(4)] == [503, 503, 200, 200]


def test_a_hook_can_be_delayed(start_probe):
    import time

    probe = start_probe("--hook", "resume=200:700")
    started = time.monotonic()
    assert post_hook(probe, "resume")[0] == 200
    assert time.monotonic() - started >= 0.6


def test_hook_behavior_can_be_changed_at_runtime(probe):
    spec = json.dumps({"status": 500, "body": "boom"}).encode()
    assert call(probe.url + "/_probe/hooks/run", "PUT", spec, {"Content-Type": "application/json"})[0] == 204
    assert post_hook(probe, "run") == (500, b"boom")


def test_seen_can_be_read_incrementally_and_cleared(probe):
    post_hook(probe, "ready")
    first = json.loads(call(probe.url + "/_probe/seen")[1])["events"]
    post_hook(probe, "run")
    later = json.loads(call(probe.url + f"/_probe/seen?since={first[-1]['seq']}")[1])["events"]
    assert [e["route"] for e in later] == ["run"]
    assert call(probe.url + "/_probe/seen", "DELETE")[0] == 204
    assert json.loads(call(probe.url + "/_probe/seen")[1])["events"] == []


def test_state_reports_process_facts_and_a_nonce(start_probe):
    one, two = start_probe(), start_probe()
    a = json.loads(call(one.url + "/_probe/state")[1])
    b = json.loads(call(two.url + "/_probe/state")[1])
    assert a["pid"] != b["pid"] and a["nonce"] != b["nonce"]
    assert a["argv"][0].endswith("lambox-probe")
    assert isinstance(a["ports"], list) and a["uptime_ms"] >= 0


def test_the_probe_serves_the_same_app_on_several_ports(start_probe):
    probe = start_probe("--port", "0")
    state = json.loads(call(probe.url + "/_probe/state")[1])
    assert len(state["ports"]) == 2


def test_exit_endpoint_ends_the_process_with_the_requested_status(probe):
    assert call(probe.url + "/_probe/exit?code=7&after_ms=50", "POST")[0] == 202
    assert probe.proc.wait(timeout=10) == 7


def test_echo_headers_shows_what_arrived(probe):
    status, body = call(probe.url + "/echo/headers", headers={"X-Test": "1", "Authorization": "Bearer abc"})
    seen = json.loads(body)["headers"]
    assert status == 200 and seen["x-test"] == "1" and seen["authorization"] == "Bearer abc"


def test_unsatisfiable_range_is_416(probe):
    status, _ = call(probe.url + "/echo/download?bytes=10", headers={"Range": "bytes=10-"})
    assert status == 416


def test_hook_exposure_reports_every_variant_as_reaching_a_local_probe(probe):
    (result,) = run_checks(StaticTarget(probe.url), Options(), ["hook-exposure"])
    assert result.ok, result.detail
    assert set(result.data["reached"]) == {"hook", "all", "none"}
    assert all(len(routes) == 6 for routes in result.data["reached"].values())
    assert result.data["bind"] == "127.0.0.1"


def test_hook_exposure_fails_when_a_request_reaches_the_probe_that_should_not(probe):
    class StrictLocal(StaticTarget):
        def expected_exposure(self):
            return {"hook": True, "none": False}  # but a local probe has no authentication layer

    (result,) = run_checks(StrictLocal(probe.url), Options(), ["hook-exposure"])
    assert not result.ok
    assert "none: reached the probe, expected not to reach" in result.detail


def test_the_probe_reports_how_it_is_bound(start_probe):
    wide = start_probe("--bind", "0.0.0.0")
    state = json.loads(call(wide.url + "/_probe/state")[1])
    assert state["bind"] == "0.0.0.0" and isinstance(state["addrs"], list)


def test_selfcall_makes_requests_from_inside_the_probe(probe):
    import time

    assert call(probe.url + "/_probe/selfcall?every_ms=50&count=3", "POST")[0] == 202
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        counters = json.loads(call(probe.url + "/_probe/seen")[1])["counters"]
        if counters.get("selfcall", 0) >= 3:
            break
        time.sleep(0.1)
    assert counters.get("selfcall") == 3
    # The requests the probe makes to itself are not recorded as outside requests.
    assert counters.get("hook", 0) == 0


def test_busy_is_accepted_and_the_probe_keeps_answering(probe):
    assert call(probe.url + "/_probe/busy?secs=1&threads=1", "POST")[0] == 202
    assert call(probe.url + "/healthz")[0] == 200


def test_the_probe_can_exit_on_its_own_from_the_environment(tmp_path):
    import os
    import subprocess

    from conftest import probe_binary

    env = {**os.environ, "LAMBOX_PROBE_EXIT_AFTER_MS": "300", "LAMBOX_PROBE_EXIT_CODE": "3"}
    proc = subprocess.Popen([probe_binary(), "--port", "0"], env=env, stdout=subprocess.PIPE, text=True)
    assert proc.wait(timeout=10) == 3


def test_stat_reports_a_file_and_its_elf_architecture(probe):
    import os

    state = json.loads(call(probe.url + "/_probe/state")[1])
    binary = state["argv"][0] if os.path.isabs(state["argv"][0]) else os.path.abspath(state["argv"][0])
    info = json.loads(call(probe.url + "/_probe/stat?path=" + binary)[1])
    assert info["exists"] and info["is_file"] and info["size"] > 0
    assert info["elf_machine"] in (0x3E, 0xB7)  # x86_64 or aarch64, matching this host
    assert state["arch"] in ("x86_64", "aarch64")


def test_stat_reports_a_missing_path(probe):
    info = json.loads(call(probe.url + "/_probe/stat?path=/definitely/not/here")[1])
    assert info == {"path": "/definitely/not/here", "exists": False}
