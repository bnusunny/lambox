"""The asyncio API against a real lambox-init (see conftest.py), and AsyncMicrovms against a stub
boto3 client."""

import asyncio
import io
import os
import tarfile
import threading
import time
from types import SimpleNamespace

import pytest

from conftest import start_vm
from lambox import ApiError, Exit, InvalidError, Offsets, Stdout, types
from lambox.aio import AsyncDaemon, AsyncMicrovms
from lambox.daemon import _reset


def run(coro):
    return asyncio.run(coro)


@pytest.fixture
def adaemon(daemon_process) -> AsyncDaemon:
    start_vm(daemon_process)
    return AsyncDaemon.direct(daemon_process)


@pytest.fixture
def adaemon_both(daemon_both) -> AsyncDaemon:
    """`daemon_both` (conftest.py) through the asyncio API."""
    return AsyncDaemon(daemon_both)


def test_wait_ready_waits_for_the_run_hook(daemon_process):
    d = AsyncDaemon.direct(daemon_process)

    async def go():
        assert (await d.health()).state == types.DaemonState.WAITING
        threading.Timer(0.6, start_vm, args=(daemon_process,)).start()
        started = time.monotonic()
        health = await d.wait_ready(timeout=10)
        assert time.monotonic() - started >= 0.5
        return health

    assert run(go()).features == ["exec", "fs", "tcp", "exec-start-stream", "fs-manifest", "home"]


def test_run_returns_status_output_and_feeds_async_callbacks(adaemon_both):
    adaemon = adaemon_both
    seen = []

    async def on_stdout(data):
        await asyncio.sleep(0)
        seen.append(data)

    async def go():
        r = await adaemon.run(["/bin/sh", "-c", "printf out; printf err >&2; exit 3"], on_stdout=on_stdout)
        assert (r.exit_code, r.stdout, r.stderr) == (3, b"out", b"err")
        assert await adaemon.exec_list() == [], "run acknowledges its exec"
        assert (await adaemon.run(["cat"], stdin=b"x" * 200_000)).stdout == b"x" * 200_000
        assert (await adaemon.run(["sleep", "30"], timeout=1)).exit_code == 124

    run(go())
    assert b"".join(seen) == b"out"


def test_commands_run_concurrently_on_one_loop(adaemon_both):
    adaemon = adaemon_both
    async def go():
        started = time.monotonic()
        results = await asyncio.gather(*(adaemon.run(["/bin/sh", "-c", f"sleep 1; echo {i}"]) for i in range(8)))
        return time.monotonic() - started, results

    elapsed, results = run(go())
    assert [r.stdout for r in results] == [f"{i}\n".encode() for i in range(8)]
    assert elapsed < 4, f"8 one-second commands took {elapsed:.1f}s: they ran one after another"


def test_a_stream_resumes_from_offsets_and_times_out(adaemon):
    async def go():
        await adaemon.exec_start(types.ExecStartRequest(id="o", argv=["/bin/sh", "-c", "printf abcdef; printf XYZ >&2"]))
        async for _ in adaemon.exec_follow("o"):
            pass
        stream = await adaemon.exec_stream("o", Offsets(stdout=3, stderr=1))
        got = {1: b"", 2: b""}
        while True:
            event = await stream.next(timeout=10)
            if isinstance(event, Exit) or event is None:
                break
            got[1 if isinstance(event, Stdout) else 2] += event.data
        await stream.close()
        assert got == {1: b"def", 2: b"YZ"}

        await adaemon.exec_start(types.ExecStartRequest(id="quiet", argv=["sleep", "30"]))
        stream = await adaemon.exec_stream("quiet")
        with pytest.raises(TimeoutError):
            await stream.next(timeout=0.2)
        await stream.signal("TERM")
        while not isinstance(event := await stream.next(timeout=10), Exit):
            pass
        assert event.result.kind == types.ExecResultKind.SIGNALED
        await stream.close()

    run(go())


def test_the_follower_reconnects_when_its_stream_drops(adaemon):
    async def go():
        await adaemon.exec_start(types.ExecStartRequest(id="r", argv=["/bin/sh", "-c", "for i in 1 2 3 4 5; do echo $i; sleep 0.2; done"]))
        follower = adaemon.exec_follow("r")
        out, first = b"", True
        async for event in follower:
            if isinstance(event, Stdout):
                out += event.data
                if first:
                    # Drop the connection under the follower, as a suspend and resume does.
                    await follower._stream._ws.close()
                    first = False
        return out, follower.reconnects

    out, reconnects = run(go())
    assert out == b"1\n2\n3\n4\n5\n"
    assert reconnects >= 1


def test_errors_are_typed(adaemon):
    async def go():
        with pytest.raises(ApiError) as e:
            await adaemon.exec_start(types.ExecStartRequest(id="x", argv=["/no/such/program"]))
        assert e.value.code == types.ErrorCode.E_EXEC_START
        with pytest.raises(ApiError) as e:
            await adaemon.exec_stream("nope")
        assert e.value.code == types.ErrorCode.E_EXEC_NOT_FOUND
        with pytest.raises(ApiError) as e:
            await adaemon.tcp_open(1)
        assert e.value.code == types.ErrorCode.E_TCP_CONNECT and e.value.retryable

    run(go())


def test_files_and_tar_round_trip(adaemon, scratch):
    data = os.urandom(700_000)
    target = str(scratch / "sub" / "file.bin")
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tf:
        info = tarfile.TarInfo("proj/a.txt")
        info.size = 5
        tf.addfile(info, io.BytesIO(b"alpha"))

    async def go():
        assert (await adaemon.upload(target, data, mode=0o640, mkdirs=True)).size == len(data)
        assert (await adaemon.stat(target)).mode == "0640"
        length, chunks = await adaemon.download(target)
        got = b"".join([c async for c in chunks])
        assert length == len(data) and got == data
        assert await adaemon.read_file(target) == data
        result = await adaemon.tar_upload(str(scratch / "dest"), buf.getvalue(), mkdirs=True)
        assert (result.members, result.bytes) == (1, 5)
        listing = await adaemon.fs_manifest(str(scratch / "dest"), hashes=True)
        assert [e.path for e in listing.entries] == ["proj", "proj/a.txt"]
        assert (await adaemon.fs_remove(str(scratch / "dest"), ["proj/a.txt"])).removed == 1
        await adaemon.tar_upload(str(scratch / "dest"), buf.getvalue(), mkdirs=True)
        return b"".join([c async for c in adaemon.tar_download(str(scratch / "dest"))])

    back = run(go())
    with tarfile.open(fileobj=io.BytesIO(back)) as tf:
        assert sorted(m.name for m in tf.getmembers()) == ["proj", "proj/a.txt"]


def test_a_port_forward_carries_connections_both_ways(adaemon):
    async def go():
        async def upper(reader, writer):
            writer.write((await reader.read()).upper())
            await writer.drain()
            writer.close()

        server = await asyncio.start_server(upper, "127.0.0.1", 0)
        remote = server.sockets[0].getsockname()[1]

        async def one(fwd, i):
            reader, writer = await asyncio.open_connection("127.0.0.1", fwd.port)
            writer.write(f"tunnel {i} ".encode() * 1000)
            writer.write_eof()
            got = await reader.read()
            writer.close()
            return got

        async with adaemon.forward(remote) as fwd:
            assert fwd._server.sockets[0].getsockname()[0] == "127.0.0.1", "loopback only"
            got = await asyncio.gather(*(one(fwd, i) for i in range(4)))
            assert fwd.errors == []
        server.close()
        await server.wait_closed()
        return got

    assert run(go()) == [f"TUNNEL {i} ".encode() * 1000 for i in range(4)]


def test_a_port_forward_resets_the_local_connection_when_the_guest_side_fails(adaemon):
    async def go():
        async def partial_then_reset(reader, writer):
            writer.write(b"HTTP/1.0 200 OK\r\n")  # a reply cut short
            await writer.drain()
            await asyncio.sleep(0.2)
            _reset(writer.get_extra_info("socket"))
            writer.transport.abort()

        server = await asyncio.start_server(partial_then_reset, "127.0.0.1", 0)
        remote = server.sockets[0].getsockname()[1]
        async with adaemon.forward(remote) as fwd:
            reader, writer = await asyncio.open_connection("127.0.0.1", fwd.port)
            writer.write(b"GET / HTTP/1.0\r\n\r\n")
            # A clean end here would pass the cut reply off as the whole of it.
            with pytest.raises(ConnectionResetError):
                while await reader.read(65536):
                    pass
            writer.close()
            assert [e for e in fwd.errors if "guest connection failed" in e], fwd.errors
        server.close()
        await server.wait_closed()

    run(go())


class StubClient:
    """The boto3 calls AsyncMicrovms makes, with a VM that runs after two polls."""

    meta = SimpleNamespace(region_name="us-west-2")

    def __init__(self):
        self.polls = 0
        self.calls = []

    def list_microvm_images(self, **_):
        return {"items": [{"name": "img", "imageArn": "arn:aws:lambda:us-west-2:1:microvm-image:img"}]}

    def run_microvm(self, **kwargs):
        self.calls.append(("run", kwargs))
        return {"microvmId": "microvm-1", "endpoint": "vm.example"}

    def get_microvm(self, microvmIdentifier):
        self.polls += 1
        state = "RUNNING" if self.polls > 2 else "PENDING"
        if microvmIdentifier == "gone":
            state = "TERMINATED"
        return {"microvmId": microvmIdentifier, "state": state, "endpoint": "vm.example"}

    def terminate_microvm(self, microvmIdentifier):
        self.calls.append(("terminate", microvmIdentifier))


def test_async_microvms_runs_waits_and_terminates():
    client = StubClient()
    vms = AsyncMicrovms(client)

    async def go():
        await vms.run("img", wait=False)
        assert "executionRoleArn" not in client.calls[-1][1], "no role unless one is given"
        started = await vms.run("img", app_payload="hi", wait=False, execution_role="arn:aws:iam::1:role/r")
        assert started.image_arn.endswith(":img")
        assert client.calls[-1][1]["executionRoleArn"] == "arn:aws:iam::1:role/r"
        info = await vms.wait(started.microvm_id, ["RUNNING"], timeout=30)
        with pytest.raises(InvalidError, match="terminated"):
            await vms.wait("gone", ["RUNNING"], timeout=30)
        d = await vms.daemon(started.microvm_id)
        await vms.terminate(started.microvm_id)
        return info, d

    info, d = run(go())
    assert info.state == "RUNNING" and client.polls >= 3
    assert d.sync.base_url == "https://vm.example"
    assert client.calls[1][1]["runHookPayload"] == "hi"
    assert client.calls[-1] == ("terminate", "microvm-1")


def test_exec_run_raises_the_same_start_errors_and_acks_on_both_paths(adaemon_both):
    d = adaemon_both

    async def go():
        with pytest.raises(ApiError) as e:
            await d.run(["/no/such/program"], stdin=b"input")
        assert (e.value.status, e.value.code) == (400, types.ErrorCode.E_EXEC_START)
        await d.exec_start(types.ExecStartRequest(id="busy", argv=["sleep", "5"]))
        with pytest.raises(ApiError) as e:
            async for _ in await d.exec_run(types.ExecStartRequest(id="busy", argv=["sleep", "6"])):
                pass
        assert e.value.code == types.ErrorCode.E_EXEC_CONFLICT
        await d.exec_kill("busy")

        follower = await d.exec_run(types.ExecStartRequest(id="acked", argv=["true"]))
        events = [e async for e in follower]
        assert isinstance(events[-1], Exit)
        assert (await d.exec_get("acked")).state == types.ExecState.EXITED
        await follower.ack()
        with pytest.raises(ApiError) as e:
            await d.exec_get("acked")
        assert e.value.code == types.ErrorCode.E_EXEC_NOT_FOUND

        follower = await d.exec_run(types.ExecStartRequest(id="dropped", argv=["/bin/sh", "-c", "sleep 0.3; echo out"]))
        await (await follower.stream())._ws.close()
        out = b"".join([e.data async for e in follower if isinstance(e, Stdout)])
        assert out == b"out\n"
        await follower.ack()

    run(go())
