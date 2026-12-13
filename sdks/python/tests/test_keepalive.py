"""The keepalive (health requests that keep the platform's idle timer from running out) and a port
forward across the cut a suspend makes in every tunnel."""

import asyncio
import gc
import socket
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from conftest import start_vm
from lambox import Microvms
from lambox.aio import AsyncDaemon, AsyncMicrovms
from lambox.daemon import Daemon
from lambox.errors import InvalidError

from test_errors_control import Scripted_


class _Counting:
    """A stand-in daemon that counts health requests; the first `refuse` get a 404."""

    def __init__(self, refuse: int = 0):
        self.count = 0
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):  # noqa: N802
                outer.count += 1
                ok = outer.count > refuse
                body = b'{"proto":1,"daemon":"0","state":"ready"}' if ok else b"{}"
                self.send_response(200 if ok else 404)
                self.send_header("content-type", "application/json")
                self.send_header("content-length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def stop(self):
        self.server.shutdown()
        self.server.server_close()


@pytest.fixture
def counting():
    servers = []

    def make(refuse=0):
        servers.append(_Counting(refuse))
        return servers[-1]

    yield make
    for s in servers:
        s.stop()


def _until(predicate, seconds=5.0):
    deadline = time.monotonic() + seconds
    while not predicate() and time.monotonic() < deadline:
        time.sleep(0.01)
    return predicate()


def test_keepalive_asks_for_health_every_interval_and_survives_failures(counting):
    server = counting(refuse=2)
    d = Daemon.direct(server.base, keepalive=0.1)
    time.sleep(0.05)
    assert server.count == 0, "no request before the first interval"
    # Two refused requests, then healthy ones: the thread goes on after a failure.
    assert _until(lambda: server.count >= 5)
    d.close()


def test_close_stops_the_keepalive_and_leaves_the_daemon_usable(counting):
    server = counting()
    d = Daemon.direct(server.base, keepalive=0.05)
    assert _until(lambda: server.count >= 2)
    d.close()
    time.sleep(0.15)
    stopped = server.count
    time.sleep(0.3)
    assert server.count == stopped
    assert d.health().state == "ready"
    with Daemon.direct(server.base, keepalive=0.05) as scoped:
        assert scoped is not None
    after_with = server.count
    time.sleep(0.3)
    assert server.count <= after_with + 2, "a with block ends the keepalive"


def test_a_collected_daemon_ends_its_keepalive(counting):
    server = counting()
    d = Daemon.direct(server.base, keepalive=0.05)
    assert _until(lambda: server.count >= 2)
    del d
    gc.collect()
    time.sleep(0.15)
    stopped = server.count
    time.sleep(0.3)
    assert server.count == stopped


@pytest.mark.parametrize("interval", [0, -1, float("nan")])
def test_keepalive_refuses_an_interval_that_is_not_positive(interval):
    with pytest.raises(InvalidError, match="above 0"):
        Daemon.direct("http://127.0.0.1:1", keepalive=interval)


def test_microvms_daemon_passes_the_option_on():
    d = Microvms(Scripted_(["RUNNING"])).daemon("a", keepalive=3600)
    assert d.keepalive == 3600 and not d._keepalive_stop.is_set()
    d.close()
    assert d._keepalive_stop.is_set()
    assert Microvms(Scripted_(["RUNNING"])).daemon("a").keepalive is None


def test_the_asyncio_daemon_keeps_alive_too(counting):
    server = counting()

    async def go():
        d = AsyncDaemon.direct(server.base, keepalive=0.05)
        await asyncio.sleep(0.4)
        d.close()
        return d

    asyncio.run(go())
    assert server.count >= 3
    stopped = server.count
    time.sleep(0.3)
    assert server.count <= stopped + 1
    vms = AsyncMicrovms(Scripted_(["RUNNING"]))

    async def via_microvms():
        d = await vms.daemon("a", keepalive=3600)
        assert d.sync.keepalive == 3600 and not d.sync._keepalive_stop.is_set()
        d.close()
        assert d.sync._keepalive_stop.is_set()

    asyncio.run(via_microvms())


# ------------------------------------------------------------------------- forward across a cut


class CutProxy:
    """A TCP relay in front of a daemon that can cut every connection through it without a close
    frame, as a suspend does to a tunnel."""

    def __init__(self, target_port: int):
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.port = self.listener.getsockname()[1]
        self.target = target_port
        self.conns: list = []
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self):
        while True:
            try:
                front, _ = self.listener.accept()
            except OSError:
                return
            back = socket.create_connection(("127.0.0.1", self.target))
            self.conns += [front, back]
            for a, b in ((front, back), (back, front)):
                threading.Thread(target=self._pipe, args=(a, b), daemon=True).start()

    @staticmethod
    def _pipe(src, dst):
        try:
            while data := src.recv(65536):
                dst.sendall(data)
        except OSError:
            pass
        finally:
            try:
                dst.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    def cut(self):
        for c in self.conns:
            try:
                c.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            c.close()
        self.conns.clear()


def _upper_service() -> int:
    srv = socket.create_server(("127.0.0.1", 0))

    def handle(conn):
        while data := conn.recv(256):
            conn.sendall(data.upper())
        conn.close()

    def accept():
        while True:
            conn, _ = srv.accept()
            threading.Thread(target=handle, args=(conn,), daemon=True).start()

    threading.Thread(target=accept, daemon=True).start()
    return srv.getsockname()[1]


def _round_trip(sock: socket.socket, text: bytes) -> bytes:
    sock.settimeout(10)
    sock.sendall(text)
    got = b""
    while len(got) < len(text):
        chunk = sock.recv(256)
        if not chunk:
            raise EOFError("clean end")
        got += chunk
    return got


def test_a_forward_resets_connections_cut_by_a_suspend_and_serves_the_next_one(daemon_process):
    start_vm(daemon_process)
    proxy = CutProxy(int(daemon_process.rsplit(":", 1)[1]))
    daemon = Daemon.direct(f"http://127.0.0.1:{proxy.port}")
    service = _upper_service()
    with daemon.forward(service) as fwd:
        before = socket.create_connection(("127.0.0.1", fwd.port))
        assert _round_trip(before, b"one") == b"ONE"
        proxy.cut()
        # The connection in flight fails with a reset, not a clean end.
        with pytest.raises(ConnectionResetError):
            _round_trip(before, b"two")
        before.close()
        # The same listener serves the next connection.
        with socket.create_connection(("127.0.0.1", fwd.port)) as after:
            assert _round_trip(after, b"three") == b"THREE"
        assert _until(lambda: len(fwd.errors) == 1), fwd.errors


def test_the_asyncio_forward_resets_connections_cut_by_a_suspend_and_serves_the_next_one(daemon_process):
    start_vm(daemon_process)
    proxy = CutProxy(int(daemon_process.rsplit(":", 1)[1]))
    service = _upper_service()

    async def go():
        daemon = AsyncDaemon.direct(f"http://127.0.0.1:{proxy.port}")
        async with daemon.forward(service) as fwd:
            r, w = await asyncio.open_connection("127.0.0.1", fwd.port)
            w.write(b"one")
            assert await asyncio.wait_for(r.readexactly(3), 10) == b"ONE"
            proxy.cut()
            w.write(b"two")
            with pytest.raises(ConnectionResetError):
                await asyncio.wait_for(r.readexactly(3), 10)
            w.close()
            r2, w2 = await asyncio.open_connection("127.0.0.1", fwd.port)
            w2.write(b"three")
            assert await asyncio.wait_for(r2.readexactly(5), 10) == b"THREE"
            w2.close()
            assert len(fwd.errors) == 1, fwd.errors

    asyncio.run(go())
