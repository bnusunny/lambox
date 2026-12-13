"""Retries against a scripted server: the platform's 429, a stalled attempt, a signal whose
outcome is unknown, and a refused WebSocket upgrade."""

import asyncio
import base64
import hashlib
import socket
import threading
import time

import pytest

from lambox import daemon as daemon_mod
from lambox.aio import AsyncDaemon
from lambox.daemon import Daemon
from lambox.errors import ApiError, HttpError, TransportError

HEALTHY = b'{"proto":1,"daemon":"0.0.1","state":"ready"}'
WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def _read_request(conn: socket.socket) -> bytes:
    data = b""
    while b"\r\n\r\n" not in data:
        chunk = conn.recv(4096)
        if not chunk:
            break
        data += chunk
    return data


def _answer(conn, status, body: bytes):
    _read_request(conn)
    conn.sendall(
        b"HTTP/1.1 %d X\r\ncontent-type: application/json\r\ncontent-length: %d\r\nconnection: close\r\n\r\n%s"
        % (status, len(body), body)
    )
    conn.close()


def _stall(conn):
    _read_request(conn)
    time.sleep(5)
    conn.close()


def _upgrade(conn):
    request = _read_request(conn).decode()
    key = next(line.split(":", 1)[1].strip() for line in request.split("\r\n") if line.lower().startswith("sec-websocket-key"))
    accept = base64.b64encode(hashlib.sha1((key + WS_GUID).encode()).digest()).decode()
    conn.sendall(
        (
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
            f"Sec-WebSocket-Accept: {accept}\r\n\r\n"
        ).encode()
    )
    time.sleep(2)
    conn.close()


class Scripted:
    """A loopback server that handles its n-th connection with steps[n], and counts them."""

    def __init__(self, steps):
        self.sock = socket.socket()
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen()
        self.base = f"http://127.0.0.1:{self.sock.getsockname()[1]}"
        self.seen = 0
        threading.Thread(target=self._serve, args=(list(steps),), daemon=True).start()

    def _serve(self, steps):
        for step in steps:
            conn, _ = self.sock.accept()
            self.seen += 1
            threading.Thread(target=step, args=(conn,), daemon=True).start()


def answer(status, body=b""):
    return lambda conn: _answer(conn, status, body)


def test_the_platforms_429_is_retried_until_the_request_succeeds():
    server = Scripted([answer(429, b"Rate limit exceeded"), answer(429, b"Rate limit exceeded"), answer(200, HEALTHY)])
    assert Daemon.direct(server.base).health().daemon == "0.0.1"
    assert server.seen == 3


def test_a_429_still_refused_after_the_retry_window_is_returned():
    server = Scripted([answer(429, b"Rate limit exceeded")] * 3)
    d = Daemon.direct(server.base)
    d.retry_for = 0.5
    with pytest.raises(HttpError) as e:
        d.health()
    assert e.value.status == 429


def test_a_stalled_control_request_is_tried_again(monkeypatch):
    monkeypatch.setattr(daemon_mod, "_ATTEMPT_TIMEOUT", 0.5)
    server = Scripted([_stall, answer(200, HEALTHY)])
    started = time.monotonic()
    Daemon.direct(server.base).health()
    assert server.seen == 2
    assert time.monotonic() - started < 4


def test_a_signal_whose_outcome_is_unknown_is_not_sent_again(monkeypatch):
    monkeypatch.setattr(daemon_mod, "_ATTEMPT_TIMEOUT", 0.5)
    server = Scripted([_stall, answer(200, b"{}")])
    with pytest.raises(TransportError):
        Daemon.direct(server.base).exec_signal("e1", "TERM")
    time.sleep(0.5)
    assert server.seen == 1


def test_a_websocket_refused_with_429_is_opened_on_the_next_attempt():
    server = Scripted([answer(429, b"Rate limit exceeded"), _upgrade])
    ws = Daemon.direct(server.base)._websocket("/v1/tcp?port=1")
    ws.close()
    assert server.seen == 2


def test_a_port_denied_answer_to_a_websocket_open_is_returned_at_once_and_is_not_retryable():
    body = b'{"code":"E_TCP_PORT_DENIED","message":"port 1 is not allowed","retryable":false}'
    server = Scripted([answer(403, body), _upgrade])
    with pytest.raises(ApiError) as e:
        Daemon.direct(server.base).tcp_open(1)
    assert e.value.code.value == "E_TCP_PORT_DENIED" and not e.value.retryable
    time.sleep(0.3)
    assert server.seen == 1


def test_a_daemon_answer_to_a_websocket_open_is_returned_at_once():
    body = b'{"code":"E_TCP_CONNECT","message":"nothing listens on 1","retryable":true}'
    server = Scripted([answer(502, body), _upgrade])
    with pytest.raises(ApiError) as e:
        Daemon.direct(server.base)._websocket("/v1/tcp?port=1")
    assert e.value.code.value == "E_TCP_CONNECT"
    time.sleep(0.3)
    assert server.seen == 1


def test_the_asyncio_websocket_retries_the_same_way():
    server = Scripted([answer(429, b"Rate limit exceeded"), _upgrade])

    async def go():
        ws = await AsyncDaemon.direct(server.base)._websocket("/v1/tcp?port=1")
        await ws.close()

    asyncio.run(go())
    assert server.seen == 2


def test_backoff_spreads_up_to_one_more_delay():
    waits = [daemon_mod._backoff(1.0) for _ in range(200)]
    assert all(1.0 <= w <= 2.0 for w in waits)
    assert max(waits) - min(waits) > 0.5


def _drop(conn):
    _read_request(conn)
    conn.close()


def _garbage(conn):
    _read_request(conn)
    conn.sendall(b"\x00\x01 not http\r\n\r\n")
    conn.close()


_BAD_OPENS = [("closes", _drop), ("garbage", _garbage), ("stalls", _stall)]


@pytest.mark.parametrize("first", [f for _, f in _BAD_OPENS], ids=[n for n, _ in _BAD_OPENS])
def test_a_websocket_open_that_fails_in_the_handshake_is_tried_again(monkeypatch, first):
    monkeypatch.setattr(daemon_mod, "_WS_OPEN_TIMEOUT", 0.5)
    server = Scripted([first, _upgrade])
    started = time.monotonic()
    Daemon.direct(server.base)._websocket("/v1/tcp?port=1").close()
    assert server.seen == 2
    assert time.monotonic() - started < 4


@pytest.mark.parametrize("first", [f for _, f in _BAD_OPENS], ids=[n for n, _ in _BAD_OPENS])
def test_the_asyncio_websocket_open_that_fails_in_the_handshake_is_tried_again(monkeypatch, first):
    from lambox import aio

    monkeypatch.setattr(aio, "_WS_OPEN_TIMEOUT", 0.5)
    server = Scripted([first, _upgrade])

    async def go():
        ws = await AsyncDaemon.direct(server.base)._websocket("/v1/tcp?port=1")
        await ws.close()

    asyncio.run(go())
    assert server.seen == 2


def test_a_websocket_open_that_keeps_failing_is_a_retryable_transport_error():
    server = Scripted([_drop] * 8)
    d = Daemon.direct(server.base)
    d.retry_for = 0.6
    with pytest.raises(TransportError) as e:
        d._websocket("/v1/tcp?port=1")
    assert e.value.retryable and server.seen >= 2

    server = Scripted([_drop] * 8)
    a = AsyncDaemon.direct(server.base)
    a.retry_for = 0.6

    async def go():
        with pytest.raises(TransportError) as e:
            await a._websocket("/v1/tcp?port=1")
        assert e.value.retryable

    asyncio.run(go())
    assert server.seen >= 2
