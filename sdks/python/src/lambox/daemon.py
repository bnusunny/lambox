"""Client for the `lambox-init` daemon API in a MicroVM (docs/design/PROTOCOL-DRAFT.md).

A `Daemon` reaches one VM's daemon, either through the platform endpoint (minting and
refreshing an auth token scoped to the daemon port with `CreateMicrovmAuthToken`) or directly
at a base URL (a local daemon in tests). The daemon has no token of its own: the platform
token, which IAM controls, is the only credential.
"""

from __future__ import annotations

import http.client
import inspect
import io
import json
import os
import random
import socket
import struct
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import weakref
from dataclasses import dataclass
from typing import IO, Callable, Dict, Iterator, List, Optional, Tuple, Union

from websockets.exceptions import ConnectionClosed, InvalidHandshake, InvalidStatus
from websockets.sync.client import ClientConnection, connect

from . import _types as t
from .errors import (
    ApiError,
    InvalidError,
    LamboxError,
    ProtocolMismatch,
    TransportError,
    from_http,
)

DAEMON_PORT = 9100
PROTO_HEADER = "X-Lambox-Proto"
PROTO_VERSION = 1
SUPPORTED_PROTO = range(PROTO_VERSION, PROTO_VERSION + 1)

_TOKEN_MINUTES = 30
_TOKEN_MARGIN = 300
_CHUNK = 256 * 1024
#: Seconds one attempt of a control request (health, exec start, ack...) may take. The daemon
#: answers these at once, so a longer attempt is stalled and is retried.
_ATTEMPT_TIMEOUT = 20.0
#: Seconds one attempt to open a WebSocket may take. The daemon answers an upgrade at once and
#: the platform in about 2 s even with ten opening together, so a longer wait is a lost
#: attempt, which a new one (inside `retry_for`) recovers sooner.
_WS_OPEN_TIMEOUT = 10


def _retry_open(error: LamboxError) -> bool:
    """Retry a failed WebSocket open? The platform's answers (429, 502 to 504) and network
    failures, yes. The daemon's own answer about the stream or tunnel (no such exec, nothing
    listening on the port) goes back to the caller at once, retryable or not."""
    return error.retryable and not isinstance(error, ApiError)


def _backoff(delay: float) -> float:
    """The wait before the next attempt: `delay` plus up to `delay` again at random, so
    clients refused together do not retry together."""
    return delay + random.uniform(0, delay)

Body = Union[bytes, bytearray, IO[bytes], None]

# The SDK keeps connections open beyond one `with` block. websockets 17 asks for `legacy=True`
# for that and warns otherwise; 14 to 16 have no such argument.
_LEGACY = {"legacy": True} if "legacy" in inspect.signature(connect).parameters else {}


class _PlatformAuth:
    """An auth token for the daemon port, minted when needed and replaced before it expires."""

    def __init__(self, client, microvm_id: str, port: int):
        self.client = client
        self.microvm_id = microvm_id
        self.port = port
        self._lock = threading.Lock()
        self._token: Optional[str] = None
        self._expires = 0.0

    def token(self, fresh: bool = False) -> str:
        with self._lock:
            if fresh or self._token is None or time.monotonic() > self._expires - _TOKEN_MARGIN:
                from .errors import from_botocore

                try:
                    response = self.client.create_microvm_auth_token(
                        microvmIdentifier=self.microvm_id,
                        expirationInMinutes=_TOKEN_MINUTES,
                        allowedPorts=[{"port": self.port}],
                    )
                except Exception as e:  # botocore's ClientError and friends
                    raise from_botocore(e) from e
                token = (response.get("authToken") or {}).get("X-aws-proxy-auth")
                if not token:
                    raise InvalidError("CreateMicrovmAuthToken returned no X-aws-proxy-auth")
                self._token = token
                self._expires = time.monotonic() + _TOKEN_MINUTES * 60
            return self._token


def _quote(value: str) -> str:
    return urllib.parse.quote(value, safe="/-_.~")


def _length(body: Body) -> Optional[int]:
    if body is None:
        return 0
    if isinstance(body, (bytes, bytearray)):
        return len(body)
    try:
        return os.fstat(body.fileno()).st_size - body.tell()
    except (AttributeError, OSError, io.UnsupportedOperation):
        return None


def _chunks(stream: IO[bytes]) -> Iterator[bytes]:
    while True:
        chunk = stream.read(_CHUNK)
        if not chunk:
            return
        yield chunk


# ------------------------------------------------------------------------------- events


@dataclass
class Offsets:
    """Bytes consumed so far on each output channel."""

    stdout: int = 0
    stderr: int = 0


@dataclass
class Stdout:
    data: bytes


@dataclass
class Stderr:
    data: bytes


@dataclass
class Gap:
    """Bytes [start, end) of `channel` (1 stdout, 2 stderr) were dropped by the daemon's ring."""

    channel: int
    start: int
    end: int


@dataclass
class Exit:
    result: t.ExecResult


ExecEvent = Union[Stdout, Stderr, Gap, Exit]


@dataclass
class CommandResult:
    """What `Daemon.run` returns."""

    exit_code: int
    stdout: bytes
    stderr: bytes
    result: t.ExecResult


def exit_status(result: t.ExecResult) -> int:
    """The status a shell reports: the code, 128 plus the signal, 124 for a timeout and 137 for a
    kill by the daemon (protocol draft, section 6)."""
    numbers = {"HUP": 1, "INT": 2, "QUIT": 3, "ILL": 4, "TRAP": 5, "ABRT": 6, "BUS": 7, "FPE": 8,
               "KILL": 9, "USR1": 10, "SEGV": 11, "USR2": 12, "PIPE": 13, "ALRM": 14, "TERM": 15}
    if result.kind == t.ExecResultKind.TIMEOUT:
        return 124
    if result.kind == t.ExecResultKind.KILLED:
        return 137
    if result.kind == t.ExecResultKind.SIGNALED:
        sig = result.signal or ""
        return 128 + numbers.get(sig, int(sig) if sig.isdigit() else 1)
    return result.code if result.code is not None else 1


def _decode(message: Union[str, bytes], offsets: Offsets) -> Optional[ExecEvent]:
    """One exec stream frame as an event, advancing `offsets`; None for a frame to skip."""
    if isinstance(message, str) or not message:
        return None
    channel, payload = message[0], bytes(message[1:])
    if channel == 1:
        offsets.stdout += len(payload)
        return Stdout(payload)
    if channel == 2:
        offsets.stderr += len(payload)
        return Stderr(payload)
    if channel == 3:
        event = json.loads(payload)
        if event.get("event") == "exit":
            return Exit(t.ExecResult.from_dict(event["result"]))
        if event.get("event") == "gap":
            gap = Gap(int(event["channel"]), int(event["from"]), int(event["to"]))
            if gap.channel == 1:
                offsets.stdout = gap.end
            elif gap.channel == 2:
                offsets.stderr = gap.end
            return gap
        if event.get("event") == "error":
            # A start socket whose start failed: the error `POST /v1/exec` would have raised.
            raise from_http(int(event.get("status", 400)), json.dumps(event.get("error")))
    return None


#: The health feature of a daemon that starts and streams an exec on one socket.
FEATURE_EXEC_START_STREAM = "exec-start-stream"
FEATURE_FS_MANIFEST = "fs-manifest"


def _start_stream_path(request: t.ExecStartRequest, offsets: Offsets) -> str:
    return f"/v1/exec/{_quote(request.id)}/stream?start=1&stdout={offsets.stdout}&stderr={offsets.stderr}"


def _start_frame(request: t.ExecStartRequest) -> bytes:
    return _control_frame({"op": "start", "request": request.to_dict()})


def _stdin_frame(data: bytes) -> bytes:
    return b"\x04" + bytes(data)


def _control_frame(op: dict) -> bytes:
    return b"\x05" + json.dumps(op).encode()


def _tunnel_close_error(closed: ConnectionClosed) -> Optional[TransportError]:
    """The error a tunnel's close means, or None for a clean end (close 1000)."""
    if closed.rcvd is not None and closed.rcvd.code == 1000:
        return None
    reason = closed.rcvd.reason if closed.rcvd else "no close frame"
    return TransportError(f"the guest connection failed: {reason}")


def _reset(sock) -> None:
    """Make the next close of a local forwarded connection a reset (RST), not a FIN."""
    try:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
    except OSError:
        pass


def _command_request(argv, cwd, env, inherit_image_env, user, stdin: bool, timeout, session=None) -> t.ExecStartRequest:
    """The exec request `run` sends, under a fresh id."""
    return t.ExecStartRequest(
        id="py-" + os.urandom(6).hex(), argv=list(argv), cwd=cwd, env=dict(env or {}),
        inherit_image_env=inherit_image_env, user=user, stdin=stdin, timeout_sec=timeout,
        session=session,
    )


class ExecStream:
    """One WebSocket on an exec's output. Not safe for use from several threads at once."""

    def __init__(self, ws: ClientConnection, offsets: Offsets):
        self._ws = ws
        self.offsets = Offsets(offsets.stdout, offsets.stderr)

    def next(self, timeout: Optional[float] = None) -> Optional[ExecEvent]:
        """The next event, or None when the stream closed without an exit event."""
        while True:
            try:
                message = self._ws.recv(timeout=timeout)
            except ConnectionClosed:
                return None
            event = _decode(message, self.offsets)
            if event is not None:
                return event

    def send_stdin(self, data: bytes) -> None:
        self._ws.send(_stdin_frame(data))

    def close_stdin(self) -> None:
        self._ws.send(_control_frame({"op": "stdin_close"}))

    def signal(self, sig: str) -> None:
        self._ws.send(_control_frame({"op": "signal", "sig": sig}))

    def ack(self) -> None:
        """On a start socket: release the exec at its exit."""
        self._ws.send(_control_frame({"op": "ack"}))

    def close(self) -> None:
        self._ws.close()


class ExecFollower:
    """Follows one exec to its end, reconnecting from the last offsets when the stream drops
    (a suspend and resume drops every WebSocket, PLATFORM-FINDINGS.md T11). Iterate it."""

    RECONNECT_FOR = 300.0

    def __init__(self, daemon: "Daemon", exec_id: str, start: Optional[t.ExecStartRequest] = None):
        self._daemon = daemon
        self.exec_id = exec_id
        self.offsets = Offsets()
        self.reconnects = 0
        self._stream: Optional[ExecStream] = None
        self._done = False
        # With `start`, each connection starts the exec (or attaches to it) until a frame
        # shows it started; reconnects after that only attach.
        self._start = start
        self._seen = False

    def _open(self) -> ExecStream:
        if self._start is not None and not self._seen:
            return self._daemon.exec_start_stream(self._start, self.offsets)
        return self._daemon.exec_stream(self.exec_id, self.offsets)

    def stream(self) -> ExecStream:
        """The open stream, for stdin or signals. Opens one if needed."""
        if self._stream is None:
            deadline = time.monotonic() + self.RECONNECT_FOR
            delay = 0.25
            while True:
                try:
                    self._stream = self._open()
                    break
                except LamboxError as e:
                    if not e.retryable or time.monotonic() + delay > deadline:
                        raise
                    time.sleep(delay)
                    delay = min(delay * 2, 5.0)
        return self._stream

    def __iter__(self) -> "ExecFollower":
        return self

    def __next__(self) -> ExecEvent:
        if self._done:
            raise StopIteration
        start_deadline = time.monotonic() + self._daemon.retry_for
        start_delay = 0.25
        while True:
            stream = self.stream()
            try:
                event = stream.next()
            except (OSError, TransportError):
                event = None
            except ApiError as e:
                # A start socket's retryable start error (the exec limit, a suspending VM):
                # start again, as the POST would be retried.
                stream.close()
                self._stream = None
                if not e.retryable or time.monotonic() + start_delay > start_deadline:
                    raise
                time.sleep(_backoff(start_delay))
                start_delay = min(start_delay * 2, 4.0)
                continue
            if event is None:
                stream.close()
                self._stream = None
                self.reconnects += 1
                continue
            self._seen = True
            self.offsets = Offsets(stream.offsets.stdout, stream.offsets.stderr)
            if isinstance(event, Exit):
                self._done = True
                # A start socket stays open for the ack.
                if self._start is None:
                    stream.close()
                    self._stream = None
            return event

    def ack(self) -> None:
        """Release the exec after its exit: over the start socket while it is open (no request
        of its own), else with `POST /v1/exec/{id}/ack`."""
        stream, self._stream = self._stream, None
        if stream is not None and self._start is not None and self._done:
            try:
                stream.ack()
                # The daemon releases on the ack, then closes: wait for that close.
                while stream.next(timeout=5) is not None:
                    pass
                return
            except (OSError, TimeoutError, ConnectionClosed):
                pass
            finally:
                stream.close()
        self._daemon.exec_ack(self.exec_id)


# ------------------------------------------------------------------------------- tunnel


class Tunnel:
    """One TCP connection to a port inside the guest, over a WebSocket."""

    def __init__(self, ws: ClientConnection):
        self._ws = ws

    def relay(self, sock: socket.socket) -> Tuple[int, int]:
        """Carry `sock` over the tunnel until both sides finish. Returns bytes sent and received.
        A guest-side failure (close 1011) raises `TransportError`, so the caller can reset its
        side rather than report a clean end."""
        counts = {"sent": 0}

        def upstream() -> None:
            try:
                while True:
                    data = sock.recv(64 * 1024)
                    if not data:
                        self._ws.send(json.dumps({"op": "eof"}))
                        return
                    counts["sent"] += len(data)
                    self._ws.send(data)
            except (OSError, ConnectionClosed):
                return

        sender = threading.Thread(target=upstream, daemon=True)
        sender.start()
        received = 0
        try:
            while True:
                try:
                    message = self._ws.recv()
                except ConnectionClosed as closed:
                    error = _tunnel_close_error(closed)
                    if error is not None:
                        # Wake the sender's blocked recv, so the caller can reset `sock` now.
                        try:
                            sock.shutdown(socket.SHUT_RD)
                        except OSError:
                            pass
                        raise error from None
                    break
                if isinstance(message, str):
                    if json.loads(message).get("op") == "eof":
                        try:
                            sock.shutdown(socket.SHUT_WR)
                        except OSError:
                            pass
                    continue
                received += len(message)
                sock.sendall(message)
        finally:
            sender.join(timeout=5)
            self._ws.close()
        return counts["sent"], received


class PortForward:
    """Listens on 127.0.0.1 here and carries each connection to a port in the VM. Loopback only:
    the VM's service becomes reachable by local processes, not by other machines."""

    def __init__(self, daemon: "Daemon", remote_port: int, local_port: int = 0):
        self._daemon = daemon
        self.remote_port = remote_port
        self._listener = socket.create_server(("127.0.0.1", local_port))
        self.port = self._listener.getsockname()[1]
        self._closed = False
        self.errors: List[str] = []
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    def _serve(self) -> None:
        while not self._closed:
            try:
                conn, _ = self._listener.accept()
            except OSError:
                return
            threading.Thread(target=self._one, args=(conn,), daemon=True).start()

    def _one(self, conn: socket.socket) -> None:
        try:
            self._daemon.tcp_open(self.remote_port).relay(conn)
        except LamboxError as e:
            self.errors.append(str(e))
            # Reset, so the local client sees the failure rather than a clean (short) end.
            _reset(conn)
        finally:
            conn.close()

    def close(self) -> None:
        self._closed = True
        self._listener.close()

    def __enter__(self) -> "PortForward":
        return self

    def __exit__(self, *_exc) -> None:
        self.close()


# ------------------------------------------------------------------------------- client


class Daemon:
    """The daemon of one VM. Use `Microvms.daemon(id)`, or `Daemon.direct(url)` for a daemon
    with no platform in front."""

    def __init__(self, base_url: str, auth: Optional[_PlatformAuth] = None, timeout: float = 60.0, retry_for: float = 60.0,
                 keepalive: Optional[float] = None):
        self.base_url = base_url.rstrip("/")
        self._auth = auth
        #: Seconds one HTTP request may take.
        self.timeout = timeout
        #: Seconds to keep retrying a retryable answer (a VM starting or resuming answers 502,
        #: 503 or E_NOT_READY for a while). 0 fails at once.
        self.retry_for = retry_for
        self.port = DAEMON_PORT
        #: Whether the daemon serves the one-request exec: None until a health answer says.
        #: False makes `run` and `exec_run` use the three-request path.
        self.start_stream_feature: Optional[bool] = None
        #: Seconds between the keepalive's health requests, or None when it is off.
        self.keepalive = keepalive
        self._keepalive_stop = threading.Event()
        if keepalive is not None:
            self._start_keepalive(keepalive)

    @classmethod
    def direct(cls, base_url: str, keepalive: Optional[float] = None) -> "Daemon":
        return cls(base_url, keepalive=keepalive)

    @classmethod
    def platform(cls, client, microvm_id: str, endpoint: str, keepalive: Optional[float] = None) -> "Daemon":
        host = endpoint.removeprefix("https://").rstrip("/")
        return cls(f"https://{host}", _PlatformAuth(client, microvm_id, DAEMON_PORT), keepalive=keepalive)

    # ------------------------------------------------------------------- keepalive

    def _start_keepalive(self, interval: float) -> None:
        """Ask for the daemon's health every `interval` seconds, in a daemon thread, until
        `close()` or until this object is collected. The platform counts a request from outside
        as activity, and an open tunnel or exec stream with no traffic is not
        (PLATFORM-FINDINGS.md, T24), so this keeps the VM from an idle suspend. Pick an interval
        well under the VM's idle limit (half is safe). A failed request is skipped and the next
        tick tries again. A request to a suspended VM resumes it (with auto-resume on): call
        `close()` before suspending a VM on purpose."""
        if not interval > 0:
            raise InvalidError("the keepalive interval must be above 0 seconds")
        stop = self._keepalive_stop
        me = weakref.ref(self)

        def run() -> None:
            # Hold the daemon only while a request is in flight, so dropping it ends the thread.
            while not stop.wait(interval):
                daemon = me()
                if daemon is None:
                    return
                try:
                    daemon.health()
                except Exception:  # noqa: BLE001 - a failed ping is retried at the next tick
                    pass
                del daemon

        threading.Thread(target=run, name="lambox-keepalive", daemon=True).start()

    def close(self) -> None:
        """Stop the keepalive, if any. The daemon stays usable."""
        self._keepalive_stop.set()

    def __enter__(self) -> "Daemon":
        return self

    def __exit__(self, *_exc) -> None:
        self.close()

    # ------------------------------------------------------------------- requests

    def _headers(self, fresh: bool = False) -> Dict[str, str]:
        headers = {PROTO_HEADER: str(PROTO_VERSION)}
        if self._auth is not None:
            headers["X-aws-proxy-auth"] = self._auth.token(fresh)
            headers["X-aws-proxy-port"] = str(self.port)
        return headers

    def _send(self, method: str, path: str, body: Body = None, fresh: bool = False, extra: Optional[Dict[str, str]] = None,
              timeout: Optional[float] = None):
        headers = self._headers(fresh)
        headers.update(extra or {})
        data = body
        if body is not None and not isinstance(body, (bytes, bytearray)):
            length = _length(body)
            if length is not None:
                headers["Content-Length"] = str(length)
            data = _chunks(body)
        request = urllib.request.Request(self.base_url + path, data=data, headers=headers, method=method)
        try:
            return urllib.request.urlopen(request, timeout=timeout or self.timeout)  # noqa: S310 - our endpoint
        except urllib.error.HTTPError as e:
            text = e.read().decode(errors="replace")
            raise from_http(e.code, text) from None
        except (urllib.error.URLError, OSError, http.client.HTTPException) as e:
            raise TransportError(str(e)) from e

    def _retrying(self, method: str, path: str, body: Optional[bytes] = None, *, idempotent: bool = True,
                  timeout: Optional[float] = None):
        """For requests whose body can be sent again: retry what is retryable (a resuming VM
        answers 502 or 503 for a moment, its endpoint answers 429 over its request rate), and
        mint a new platform token once on a 403. A timeout or dropped connection leaves the
        outcome unknown, so it is retried only when `idempotent`. `timeout` limits each attempt."""
        deadline = time.monotonic() + self.retry_for
        delay = 0.25
        fresh = False
        while True:
            try:
                return self._send(method, path, body, fresh, timeout=timeout)
            except LamboxError as e:
                if getattr(e, "status", None) == 403 and not fresh and self._auth is not None and not isinstance(e, ApiError):
                    fresh = True
                    continue
                retry = e.retryable and (idempotent or not isinstance(e, TransportError))
                if not retry or time.monotonic() + delay > deadline:
                    raise
                time.sleep(_backoff(delay))
                delay = min(delay * 2, 4.0)

    def _json(self, method: str, path: str, payload=None, *, idempotent: bool = True) -> dict:
        body = None if payload is None else json.dumps(payload).encode()
        timeout = min(self.timeout, _ATTEMPT_TIMEOUT)
        with self._retrying(method, path, body, idempotent=idempotent, timeout=timeout) as response:
            text = response.read()
        return json.loads(text) if text else {}

    # --------------------------------------------------------------------- health

    def health(self) -> t.Health:
        health = t.Health.from_dict(self._json("GET", "/v1/health"))
        if health.proto not in SUPPORTED_PROTO:
            raise ProtocolMismatch(health.proto, SUPPORTED_PROTO)
        self.start_stream_feature = FEATURE_EXEC_START_STREAM in health.features
        return health

    def ping(self) -> None:
        """Check that the API answers: the VM started, and this caller is served."""
        self._json("GET", "/v1/ping")

    def wait_ready(self, timeout: float = 120.0) -> t.Health:
        """Wait until the daemon reports ready and serves this caller."""
        deadline = time.monotonic() + timeout
        while True:
            try:
                health = self.health()
                if health.state == t.DaemonState.READY:
                    self.ping()
                    return health
            except LamboxError as e:
                if not e.retryable:
                    raise
            if time.monotonic() >= deadline:
                raise InvalidError("the daemon did not report ready in time")
            time.sleep(0.5)

    # ----------------------------------------------------------------------- exec

    def exec_start(self, request: t.ExecStartRequest) -> t.ExecInfo:
        """Start an exec. Safe to retry: the same id with the same request is the same exec."""
        return t.ExecInfo.from_dict(self._json("POST", "/v1/exec", request.to_dict()))

    def exec_get(self, exec_id: str) -> t.ExecInfo:
        return t.ExecInfo.from_dict(self._json("GET", f"/v1/exec/{_quote(exec_id)}"))

    def exec_list(self) -> List[t.ExecInfo]:
        return t.ExecList.from_dict(self._json("GET", "/v1/exec")).execs

    def exec_signal(self, exec_id: str, sig: str) -> t.ExecInfo:
        # Sent twice, a signal would be delivered twice: not retried after an unknown outcome.
        return t.ExecInfo.from_dict(self._json("POST", f"/v1/exec/{_quote(exec_id)}/signal", {"sig": sig}, idempotent=False))

    def exec_kill(self, exec_id: str) -> t.ExecInfo:
        return t.ExecInfo.from_dict(self._json("POST", f"/v1/exec/{_quote(exec_id)}/kill"))

    def exec_ack(self, exec_id: str) -> None:
        self._json("POST", f"/v1/exec/{_quote(exec_id)}/ack")

    def exec_stream(self, exec_id: str, offsets: Optional[Offsets] = None) -> ExecStream:
        offsets = offsets or Offsets()
        path = f"/v1/exec/{_quote(exec_id)}/stream?stdout={offsets.stdout}&stderr={offsets.stderr}"
        return ExecStream(self._websocket(path), offsets)

    def exec_follow(self, exec_id: str) -> ExecFollower:
        return ExecFollower(self, exec_id)

    def exec_start_stream(self, request: t.ExecStartRequest, offsets: Optional[Offsets] = None) -> ExecStream:
        """Open a start socket and send its start frame: the daemon starts the exec, or attaches
        to it when it already runs with this request."""
        offsets = offsets or Offsets()
        stream = ExecStream(self._websocket(_start_stream_path(request, offsets)), offsets)
        stream._ws.send(_start_frame(request))
        return stream

    def serves_exec_start_stream(self) -> bool:
        """Whether this daemon starts execs on their stream socket, asking its health once."""
        if self.start_stream_feature is None:
            self.health()
        return bool(self.start_stream_feature)

    def exec_run(self, request: t.ExecStartRequest) -> ExecFollower:
        """Start an exec and follow it. On a daemon that lists `exec-start-stream` the exec
        starts on its stream socket, one request in all (EXEC-ONE-REQUEST.md); otherwise this is
        `exec_start` then `exec_follow`. A start error is raised here on the old path and by the
        first event on the new one, as the same `ApiError`. Call the follower's `ack()` after
        the exit."""
        if self.serves_exec_start_stream():
            follower = ExecFollower(self, request.id, start=request)
            follower.stream()
            return follower
        self.exec_start(request)
        return self.exec_follow(request.id)

    def run(
        self,
        argv: List[str],
        *,
        cwd: Optional[str] = None,
        env: Optional[Dict[str, str]] = None,
        inherit_image_env: bool = False,
        user: Optional[str] = None,
        stdin: Optional[bytes] = None,
        timeout: Optional[int] = None,
        session: Optional[str] = None,
        on_stdout: Optional[Callable[[bytes], None]] = None,
        on_stderr: Optional[Callable[[bytes], None]] = None,
    ) -> CommandResult:
        """Run a command to its end and return its status and output. Output also goes to the
        callbacks as it arrives. The exec is acknowledged afterwards, so it does not linger.
        With `session`, it runs in that session: in its cgroup, behind its fence, as its user."""
        request = _command_request(argv, cwd, env, inherit_image_env, user, stdin is not None, timeout, session)
        follower = self.exec_run(request)
        if stdin is not None:
            stream = follower.stream()
            try:
                for i in range(0, len(stdin), 64 * 1024):
                    stream.send_stdin(stdin[i:i + 64 * 1024])
                stream.close_stdin()
            except ConnectionClosed:
                pass  # The start failed: the first event raises its error.
        out, err = bytearray(), bytearray()
        for event in follower:
            if isinstance(event, Stdout):
                out += event.data
                if on_stdout:
                    on_stdout(event.data)
            elif isinstance(event, Stderr):
                err += event.data
                if on_stderr:
                    on_stderr(event.data)
            elif isinstance(event, Exit):
                try:
                    follower.ack()
                except LamboxError:
                    pass
                return CommandResult(exit_status(event.result), bytes(out), bytes(err), event.result)
        raise InvalidError("the exec stream ended without a result")

    # ------------------------------------------------------------------------- home

    def home_put(
        self,
        fs: str,
        home_id: str,
        path: str,
        *,
        ap: Optional[str] = None,
        mode: str = "auto",
        auto_threshold_bytes: Optional[int] = None,
        mount_path: Optional[str] = None,
        state_dir: Optional[str] = None,
        exclude: Optional[List[str]] = None,
        flush_interval_seconds: Optional[int] = None,
        keep_generations: Optional[int] = None,
    ) -> t.HomeInfo:
        """Mount the S3 Files file system `fs` and make the directory `path` persistent: the
        newest verified generation of the home `home_id` is restored first. `mode` is "auto"
        (an overlay from `auto_threshold_bytes`, default 2 GiB, else a tar home), "overlay" or
        "tar"; a home that already has generations keeps its mode. The same arguments again
        return the same home; others raise `ApiError` `E_HOME_CONFLICT`. Needs the daemon
        feature `home`."""
        spec = t.HomeSpec(
            fs=fs,
            home_id=home_id,
            path=path,
            ap=ap,
            mode=t.HomeMode(mode),
            auto_threshold_bytes=auto_threshold_bytes,
            mount_path=mount_path,
            state_dir=state_dir,
            exclude=list(exclude or []),
            flush_interval_seconds=flush_interval_seconds,
            keep_generations=keep_generations,
        )
        return t.HomeInfo.from_dict(self._json("PUT", "/v1/home", spec.to_dict()))

    def home_get(self) -> t.HomeInfo:
        """The home this VM has set up (`E_FS_NOT_FOUND` when none)."""
        return t.HomeInfo.from_dict(self._json("GET", "/v1/home"))

    def home_flush(self) -> t.HomeFlush:
        """Write a new generation of the home now, whether or not anything changed."""
        return t.HomeFlush.from_dict(self._json("POST", "/v1/home/flush"))

    # ------------------------------------------------------------------- sessions

    def session_put(
        self,
        session_id: str,
        user: str,
        *,
        egress: str = "open",
        allow: Optional[List[str]] = None,
        aws_role_arn: Optional[str] = None,
        aws_policy: Union[str, dict, None] = None,
        aws_duration_seconds: Optional[int] = None,
        git: Optional[List[Union[t.SessionGit, dict]]] = None,
    ) -> t.SessionInfo:
        """Create a session (or get the same one again): a cgroup with a network fence and a
        non-root user, for an agent's execs. `egress` is "open" (everything but the metadata
        service), "none" (loopback only) or "allow" (loopback and what `allow` lists: host
        names, `*.name` wildcards, IPv4 addresses or networks, each optionally with `:port`;
        names resolve only when allowed). Raises `ApiError` `E_SESSION_UNFENCED` on a VM
        that cannot fence one (the image needs `additionalOsCapabilities: ["ALL"]`).

        With `aws_role_arn`, the session's execs get credentials for that role, narrowed by
        `aws_policy` (a policy document, as a dict or JSON text), through the daemon's
        container-credentials endpoint; AWS SDKs in the session find them on their own.

        With `git`, a list of `SessionGit` (or dicts with `host`, `repositories`, `vendor` and
        optional `permissions`), git in the session's execs gets short-lived tokens for those
        repositories from each host's vendor function, through a credential helper."""
        aws = None
        if aws_role_arn is not None:
            policy = json.dumps(aws_policy) if isinstance(aws_policy, dict) else aws_policy
            aws = t.SessionAws(role_arn=aws_role_arn, policy=policy, duration_seconds=aws_duration_seconds)
        hosts = [g if isinstance(g, t.SessionGit) else t.SessionGit.from_dict(g) for g in git or []]
        spec = t.SessionSpec(user=user, egress=t.Egress(egress), allow=list(allow or []), aws=aws, git=hosts)
        return t.SessionInfo.from_dict(self._json("PUT", f"/v1/sessions/{_quote(session_id)}", spec.to_dict()))

    def session_get(self, session_id: str) -> t.SessionInfo:
        return t.SessionInfo.from_dict(self._json("GET", f"/v1/sessions/{_quote(session_id)}"))

    def session_list(self) -> List[t.SessionInfo]:
        return t.SessionList.from_dict(self._json("GET", "/v1/sessions")).sessions

    def session_delete(self, session_id: str) -> None:
        """End a session: kill every process in it and remove its cgroup."""
        self._json("DELETE", f"/v1/sessions/{_quote(session_id)}")

    # ------------------------------------------------------------------------- fs

    def stat(self, path: str) -> t.FsStat:
        return t.FsStat.from_dict(self._json("GET", f"/v1/fs/stat?path={_quote(path)}"))

    def fs_manifest(self, path: str, *, hashes: bool = False) -> t.FsManifest:
        """What is under the directory `path`, sorted, with a SHA-256 per file when `hashes`.
        Needs the daemon feature `fs-manifest` (`FEATURE_FS_MANIFEST`)."""
        query = f"/v1/fs/manifest?path={_quote(path)}" + ("&hash=1" if hashes else "")
        return t.FsManifest.from_dict(self._json("GET", query))

    def fs_remove(self, path: str, names: List[str]) -> t.FsRemoveResult:
        """Remove `names` beneath the directory `path` (a directory with its contents). Names
        that do not exist are skipped, so a repeat is harmless. Needs `fs-manifest`."""
        return t.FsRemoveResult.from_dict(self._json("POST", "/v1/fs/remove", {"path": path, "names": list(names)}))

    def download(self, path: str) -> Tuple[Optional[int], Iterator[bytes]]:
        """A file's length (from Content-Length) and its bytes, in chunks."""
        response = self._retrying("GET", f"/v1/fs/file?path={_quote(path)}")
        length = response.headers.get("Content-Length")

        def chunks() -> Iterator[bytes]:
            with response:
                while True:
                    chunk = response.read(_CHUNK)
                    if not chunk:
                        return
                    yield chunk

        return (int(length) if length is not None else None), chunks()

    def read_file(self, path: str) -> bytes:
        return b"".join(self.download(path)[1])

    def upload(self, path: str, data: Body, *, mode: Optional[int] = None, mkdirs: bool = False, user: Optional[str] = None) -> t.FsWriteResult:
        """Write a file atomically. `data` is bytes or a binary file object (streamed)."""
        query = f"/v1/fs/file?path={_quote(path)}"
        if mode is not None:
            query += f"&mode={mode:04o}"
        if mkdirs:
            query += "&mkdirs=1"
        if user is not None:
            query += f"&user={_quote(user)}"
        sender = self._retrying if isinstance(data, (bytes, bytearray)) else self._send
        with sender("PUT", query, data) as response:
            return t.FsWriteResult.from_dict(json.loads(response.read()))

    def tar_upload(self, path: str, data: Body, *, mkdirs: bool = False, user: Optional[str] = None) -> t.FsTarResult:
        """Extract an uncompressed tar stream under the directory `path`."""
        query = f"/v1/fs/tar?path={_quote(path)}"
        if mkdirs:
            query += "&mkdirs=1"
        if user is not None:
            query += f"&user={_quote(user)}"
        sender = self._retrying if isinstance(data, (bytes, bytearray)) else self._send
        with sender("PUT", query, data) as response:
            return t.FsTarResult.from_dict(json.loads(response.read()))

    def tar_download(self, path: str) -> Iterator[bytes]:
        """A tar of `path`: a directory's contents, or a single file under its base name."""
        response = self._retrying("GET", f"/v1/fs/tar?path={_quote(path)}")

        def chunks() -> Iterator[bytes]:
            with response:
                while True:
                    try:
                        chunk = response.read(_CHUNK)
                    except (OSError, http.client.HTTPException) as e:
                        # The daemon aborts the body on a failure after it started.
                        raise TransportError(f"the tar stream broke: {e}") from e
                    if not chunk:
                        return
                    yield chunk

        return chunks()

    # ------------------------------------------------------------------------ tcp

    def tcp_open(self, port: int) -> Tunnel:
        """A tunnel to 127.0.0.1:port inside the guest."""
        return Tunnel(self._websocket(f"/v1/tcp?port={int(port)}"))

    def forward(self, remote_port: int, local_port: int = 0) -> PortForward:
        """Listen on 127.0.0.1:local_port (0 picks one) and forward to remote_port in the VM."""
        return PortForward(self, remote_port, local_port)

    # ------------------------------------------------------------------ websockets

    def _ws_handshake(self, path: str, fresh: bool) -> Tuple[str, Dict[str, str], Optional[List[str]]]:
        """The URL, headers and subprotocols for a WebSocket to `path`. May mint a token."""
        scheme = "wss" if self.base_url.startswith("https://") else "ws"
        url = f"{scheme}://{self.base_url.split('://', 1)[1]}{path}"
        headers = self._headers(fresh)
        subprotocols = None
        if self._auth is not None:
            # The platform also takes its token as WebSocket subprotocols (TEST-PLAN T1).
            subprotocols = [
                f"lambda-microvms.authentication.{headers['X-aws-proxy-auth']}",
                "lambda-microvms",
                f"lambda-microvms.port.{self.port}",
            ]
        return url, headers, subprotocols

    def _ws_refused(self, e: InvalidStatus, fresh: bool) -> Optional[LamboxError]:
        """The error for a refused handshake, or None when a fresh platform token is worth a try."""
        status = e.response.status_code
        error = from_http(status, bytes(e.response.body or b"").decode(errors="replace"))
        if status == 403 and not fresh and self._auth is not None and not isinstance(error, ApiError):
            return None
        return error

    def _websocket(self, path: str) -> ClientConnection:
        """Open a WebSocket, retrying the platform's and the network's failures (see
        `_retry_open`): an open that failed did nothing in the daemon, so a new attempt is safe."""
        deadline = time.monotonic() + self.retry_for
        delay = 0.25
        fresh = False
        while True:
            url, headers, subprotocols = self._ws_handshake(path, fresh)
            try:
                return connect(url, additional_headers=headers, subprotocols=subprotocols,
                               open_timeout=_WS_OPEN_TIMEOUT, max_size=None, **_LEGACY)
            except InvalidStatus as e:
                error = self._ws_refused(e, fresh)
                if error is None:
                    fresh = True
                    continue
            except (OSError, TimeoutError, InvalidHandshake) as e:
                # InvalidHandshake: the server closed or garbled the handshake (InvalidMessage).
                error = TransportError(str(e) or type(e).__name__)
            if not _retry_open(error) or time.monotonic() + delay > deadline:
                raise error
            time.sleep(_backoff(delay))
            delay = min(delay * 2, 4.0)
