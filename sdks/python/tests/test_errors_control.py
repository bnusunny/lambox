"""Error mapping, the control plane's remaining paths, and platform token handling."""

import json
import time

import pytest

from conftest import start_vm
from lambox import Daemon, Microvms
from lambox import control as control_mod
from lambox.daemon import _PlatformAuth
from lambox.errors import (
    ApiError,
    AwsError,
    HttpError,
    InvalidError,
    ProtocolMismatch,
    TransportError,
    from_botocore,
    from_http,
)
from test_control import ARN, StubClient
from test_retry import HEALTHY, Scripted, answer


class FakeClientError(Exception):
    def __init__(self, response):
        super().__init__("boom")
        self.response = response


def test_botocore_errors_map_to_aws_errors():
    e = from_botocore(FakeClientError({"Error": {"Code": "AccessDenied", "Message": "no"}}))
    assert isinstance(e, AwsError) and e.code == "AccessDenied" and "no" in str(e)
    e = from_botocore(FakeClientError({"Error": {}}))
    assert e.code == "FakeClientError"
    e = from_botocore(ValueError("bad"))
    assert (e.code, str(e)) == ("ValueError", "ValueError: bad")
    e = from_botocore(FakeClientError("not a dict"))
    assert e.code == "FakeClientError"


def test_http_errors_know_what_is_retryable():
    assert HttpError(429, "x").retryable and HttpError(503, "x").retryable
    assert not HttpError(500, "x").retryable and not HttpError(404, "x").retryable
    assert TransportError("x").retryable
    assert isinstance(from_http(502, "<html>"), HttpError)
    body = json.dumps({"code": "E_NOT_READY", "message": "m", "retryable": True})
    e = from_http(503, body)
    assert isinstance(e, ApiError) and e.retryable and e.status == 503


def test_a_protocol_mismatch_names_the_older_side():
    e = ProtocolMismatch(0, range(1, 2))
    assert e.older_side == "the lambox-init image" and "Update the lambox-init image" in str(e)
    e = ProtocolMismatch(5, range(1, 3))
    assert e.older_side == "this SDK" and e.daemon == 5 and "1-2" in str(e)


# ------------------------------------------------------------------------- control plane


class Scripted_(StubClient):
    """The stub, with scripted VM states and paging."""

    def __init__(self, states=("RUNNING",), error=None):
        super().__init__()
        self.states = list(states)
        self.error = error

    def get_microvm(self, **kw):
        if self.error:
            raise self.error
        state = self.states.pop(0) if len(self.states) > 1 else self.states[0]
        return {
            "microvmId": kw["microvmIdentifier"], "state": state, "stateReason": "because",
            "endpoint": "vm.example" if state == "RUNNING" else "",
        }

    def list_microvms(self, **kw):
        if "nextToken" not in kw:
            return {"items": [{"microvmId": "a", "state": "RUNNING", "endpoint": "e"}], "nextToken": "n"}
        return {"items": [{"microvmId": "b", "state": "SUSPENDED"}]}

    def suspend_microvm(self, **kw):
        self.calls.append(("suspend", kw))

    def resume_microvm(self, **kw):
        self.calls.append(("resume", kw))

    def terminate_microvm(self, **kw):
        self.calls.append(("terminate", kw))


def test_lifecycle_calls_and_list_paging():
    client = Scripted_()
    vms = Microvms(client)
    assert [i.microvm_id for i in vms.list()] == ["a", "b"]
    assert vms.list()[0].endpoint == "e" and vms.list()[1].endpoint is None
    vms.suspend("a")
    vms.resume("a")
    vms.terminate("a")
    assert [c[0] for c in client.calls] == ["suspend", "resume", "terminate"]
    assert vms.region == "us-west-2"


def test_aws_failures_are_wrapped():
    err = FakeClientError({"Error": {"Code": "ThrottlingException", "Message": "slow"}})
    with pytest.raises(AwsError) as e:
        Microvms(Scripted_(error=err)).get("a")
    assert e.value.code == "ThrottlingException"


def test_the_client_comes_from_a_session():
    client = StubClient()

    class Session:
        def client(self, name):
            assert name == "lambda-microvms"
            return client

    assert Microvms(session=Session()).client is client


def test_the_client_is_built_from_boto3_when_none_is_given(monkeypatch):
    boto3 = pytest.importorskip("boto3")
    seen = {}

    class Session:
        def __init__(self, profile_name=None, region_name=None):
            seen.update(profile=profile_name, region=region_name)

        def client(self, name):
            return StubClient()

    monkeypatch.setattr(boto3, "Session", Session)
    Microvms(region="us-west-2", profile="p")
    assert seen == {"profile": "p", "region": "us-west-2"}


def test_run_refuses_an_oversized_payload_and_sends_options():
    client = StubClient()
    vms = Microvms(client)
    with pytest.raises(InvalidError, match="4097 bytes"):
        vms.run("img", app_payload="x" * 4097, wait=False)
    vms.run("img", app_payload="hi", egress_connectors=["arn:c"], wait=False)
    kw = client.calls[-1][1]
    assert kw["runHookPayload"] == "hi" and kw["egressNetworkConnectors"] == ["arn:c"]


def test_an_image_arn_is_used_as_given():
    assert Microvms(StubClient()).image_arn(ARN + "x") == ARN + "x"


def test_wait_returns_when_the_state_matches(monkeypatch):
    monkeypatch.setattr(control_mod.time, "sleep", lambda s: None)
    vms = Microvms(Scripted_(["PENDING", "RUNNING"]))
    assert vms.wait("a", ["RUNNING"], 5).state == "RUNNING"


def test_wait_fails_on_termination_and_on_timeout(monkeypatch):
    monkeypatch.setattr(control_mod.time, "sleep", lambda s: None)
    with pytest.raises(InvalidError, match="terminated: because"):
        Microvms(Scripted_(["TERMINATED"])).wait("a", ["RUNNING"], 5)
    with pytest.raises(InvalidError, match="still PENDING"):
        Microvms(Scripted_(["PENDING"])).wait("a", ["RUNNING"], 0)


def test_daemon_needs_an_endpoint():
    with pytest.raises(InvalidError, match="no endpoint"):
        Microvms(Scripted_(["PENDING"])).daemon("a")
    d = Microvms(Scripted_(["RUNNING"])).daemon("a")
    assert d.base_url == "https://vm.example"


def test_run_waits_for_running_and_a_ready_daemon(monkeypatch):
    seen = {}

    def wait_ready(self, timeout):
        seen["base"] = self.base_url

    monkeypatch.setattr(Daemon, "wait_ready", wait_ready)
    started = Microvms(Scripted_(["RUNNING"])).run("img", timeout=5)
    assert started.microvm_id == "microvm-1" and seen["base"] == "https://vm.example"


# ------------------------------------------------------------------------- platform auth


class TokenClient:
    def __init__(self, response=None, error=None):
        self.response = response if response is not None else {"authToken": {"X-aws-proxy-auth": "tok"}}
        self.error = error
        self.calls = []

    def create_microvm_auth_token(self, **kw):
        self.calls.append(kw)
        if self.error:
            raise self.error
        return self.response


def test_the_token_is_cached_and_refreshed_near_expiry():
    client = TokenClient()
    auth = _PlatformAuth(client, "vm", 9100)
    assert auth.token() == "tok" and auth.token() == "tok"
    assert len(client.calls) == 1 and client.calls[0]["allowedPorts"] == [{"port": 9100}]
    auth._expires = time.monotonic()
    auth.token()
    assert len(client.calls) == 2
    auth.token(fresh=True)
    assert len(client.calls) == 3


def test_token_failures_are_typed():
    with pytest.raises(InvalidError, match="no X-aws-proxy-auth"):
        _PlatformAuth(TokenClient({"authToken": None}), "vm", 9100).token()
    err = FakeClientError({"Error": {"Code": "AccessDenied", "Message": "no"}})
    with pytest.raises(AwsError):
        _PlatformAuth(TokenClient(error=err), "vm", 9100).token()


def test_platform_headers_and_websocket_subprotocols(daemon_process):
    client = TokenClient()
    d = Daemon(daemon_process, _PlatformAuth(client, "vm", 9100))
    start_vm(daemon_process)
    headers = d._headers()
    assert headers["X-aws-proxy-auth"] == "tok" and headers["X-aws-proxy-port"] == "9100"
    url, _, subprotocols = d._ws_handshake("/v1/tcp?port=1", False)
    assert url.startswith("ws://") and subprotocols[0] == "lambda-microvms.authentication.tok"
    assert subprotocols[2] == "lambda-microvms.port.9100"
    assert d.health().proto == 1


def test_a_403_gets_one_fresh_token():
    server = Scripted([answer(403, b"expired"), answer(200, HEALTHY)])
    client = TokenClient()
    d = Daemon(server.base, _PlatformAuth(client, "vm", 9100))
    assert d.health().daemon == "0.0.1"
    assert len(client.calls) == 2


def test_a_websocket_403_gets_one_fresh_token_then_fails():
    server = Scripted([answer(403, b"no"), answer(403, b"no")])
    client = TokenClient()
    d = Daemon(server.base, _PlatformAuth(client, "vm", 9100))
    with pytest.raises(HttpError) as e:
        d._websocket("/v1/tcp?port=1")
    assert e.value.status == 403 and len(client.calls) == 2


def test_wait_ready_stops_on_a_fatal_answer():
    server = Scripted([answer(404, b"gone")])
    with pytest.raises(HttpError):
        Daemon.direct(server.base).wait_ready(5)


def test_wait_ready_times_out():
    body = b'{"proto":1,"daemon":"0.0.1","state":"waiting"}'
    server = Scripted([answer(200, body)] * 3)
    with pytest.raises(InvalidError, match="did not report ready"):
        Daemon.direct(server.base).wait_ready(0)


def test_health_rejects_an_unknown_protocol():
    server = Scripted([answer(200, b'{"proto":99,"daemon":"0.0.1","state":"ready"}')])
    with pytest.raises(ProtocolMismatch):
        Daemon.direct(server.base).health()
