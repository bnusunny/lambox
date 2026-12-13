"""The asyncio API's remaining paths: control-plane wrappers, waits, retries and sessions."""

import asyncio
import os

import pytest

from lambox import ApiError, types
from lambox.aio import AsyncDaemon, AsyncMicrovms
from lambox.daemon import Daemon, _PlatformAuth
from lambox.errors import HttpError, InvalidError, TransportError
from test_errors_control import Scripted_, TokenClient
from test_retry import HEALTHY, Scripted, answer, _upgrade


def run(coro):
    return asyncio.run(coro)


@pytest.fixture(autouse=True)
def fast_sleep(monkeypatch):
    real = asyncio.sleep

    async def sleep(delay, *a):
        await real(0)

    monkeypatch.setattr("lambox.aio.asyncio.sleep", sleep)


def test_microvms_wrappers_pass_through():
    client = Scripted_()
    vms = AsyncMicrovms(client)

    async def go():
        assert vms.region == "us-west-2" and vms.client is client
        assert (await vms.image_arn("img")).endswith("new")
        assert (await vms.image_versions("img"))[0] == "2.0"
        assert await vms.resolve_image_version("img", "9") == "9.0"
        assert (await vms.get("a")).state == "RUNNING"
        assert [i.microvm_id for i in await vms.list()] == ["a", "b"]
        await vms.suspend("a")
        await vms.resume("a")
        await vms.terminate("a")
        assert (await vms.daemon("a")).sync.base_url == "https://vm.example"

    run(go())
    assert [c[0] for c in client.calls][-3:] == ["suspend", "resume", "terminate"]


def test_microvms_wait_states(monkeypatch):
    async def go():
        assert (await AsyncMicrovms(Scripted_(["PENDING", "RUNNING"])).wait("a", ["RUNNING"], 5)).state == "RUNNING"
        with pytest.raises(InvalidError, match="terminated: because"):
            await AsyncMicrovms(Scripted_(["TERMINATED"])).wait("a", ["RUNNING"], 5)
        with pytest.raises(InvalidError, match="still PENDING"):
            await AsyncMicrovms(Scripted_(["PENDING"])).wait("a", ["RUNNING"], 0)

    run(go())


def test_microvms_run_waits_for_a_ready_daemon(monkeypatch):
    seen = []

    async def wait_ready(self, timeout=120.0):
        seen.append(self.sync.base_url)

    monkeypatch.setattr(AsyncDaemon, "wait_ready", wait_ready)
    started = run(AsyncMicrovms(Scripted_()).run("img", timeout=5))
    assert started.microvm_id == "microvm-1" and seen == ["https://vm.example"]


def test_async_wait_ready_fails_fast_and_times_out():
    async def go():
        with pytest.raises(HttpError):
            await AsyncDaemon.direct(Scripted([answer(404, b"gone")]).base).wait_ready(5)
        body = b'{"proto":1,"daemon":"0.0.1","state":"waiting"}'
        with pytest.raises(InvalidError, match="did not report ready"):
            await AsyncDaemon.direct(Scripted([answer(200, body)] * 3).base).wait_ready(0)

    run(go())


def test_retry_for_and_the_feature_are_shared_with_the_sync_client(daemon_process):
    d = AsyncDaemon.direct(daemon_process)
    d.retry_for = 3
    assert d.retry_for == 3 and d.sync.retry_for == 3

    async def go():
        assert d.sync.start_stream_feature is None
        await d.serves_exec_start_stream()

    from conftest import start_vm

    start_vm(daemon_process)
    run(go())
    assert d.sync.start_stream_feature is True


def test_sessions_and_signals_go_through_the_thread_pool(daemon):
    if os.geteuid() == 0:
        pytest.skip("as root the daemon may be able to fence")
    d = AsyncDaemon(daemon)

    async def go():
        assert await d.session_list() == []
        with pytest.raises(ApiError):
            await d.session_get("nope")
        with pytest.raises(ApiError):
            await d.session_delete("nope")
        with pytest.raises(ApiError):
            await d.session_put("s", "nobody")
        with pytest.raises(ApiError):
            await d.exec_signal("missing", "TERM")

    run(go())


def test_the_async_websocket_mints_one_fresh_token_on_a_403():
    server = Scripted([answer(403, b"x"), _upgrade])
    client = TokenClient()
    d = AsyncDaemon(Daemon(server.base, _PlatformAuth(client, "vm", 9100)))

    async def go():
        ws = await d._websocket("/v1/tcp?port=1")
        await ws.close()

    run(go())
    assert len(client.calls) == 2


# A server that drops the connection mid-handshake makes websockets raise InvalidMessage, which
# `_websocket` neither retries nor wraps in TransportError (a bug, listed in the PR); not tested.
def test_the_async_websocket_fails_with_a_transport_error_when_nothing_listens():
    import socket

    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    d = AsyncDaemon.direct(f"http://127.0.0.1:{port}")
    d.retry_for = 0.3

    async def go():
        with pytest.raises(TransportError):
            await d._websocket("/v1/tcp?port=1")

    run(go())
