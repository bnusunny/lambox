"""The asyncio API: `AsyncMicrovms` and `AsyncDaemon`, the same operations as the sync API.

Exec streams and TCP tunnels use websockets' asyncio client, so following many commands or
carrying many connections takes no threads. The short calls (boto3, the daemon's HTTP requests,
token minting) run in a worker thread through the sync client, which keeps one implementation
of retries, token refresh and error mapping.

    import asyncio
    from lambox.aio import AsyncMicrovms

    async def main():
        vms = AsyncMicrovms(region="us-west-2")
        vm = await vms.run("my-image")
        d = await vms.daemon(vm.microvm_id)
        results = await asyncio.gather(*(d.run(["sh", "-c", f"echo {i}"]) for i in range(10)))
        await vms.terminate(vm.microvm_id)

    asyncio.run(main())
"""

from __future__ import annotations

import asyncio
import functools
import inspect
import json
import time
from typing import AsyncIterator, Callable, Dict, Iterator, List, Optional, Sequence, Set, Tuple

from websockets.asyncio.client import ClientConnection
from websockets.asyncio.client import connect as ws_connect
from websockets.exceptions import ConnectionClosed, InvalidHandshake, InvalidStatus

from . import _types as t
from .control import Info, Microvms, Started
from .daemon import (
    Body,
    CommandResult,
    Daemon,
    ExecEvent,
    Exit,
    Offsets,
    Stderr,
    Stdout,
    _WS_OPEN_TIMEOUT,
    _backoff,
    _retry_open,
    _command_request,
    _control_frame,
    _decode,
    _quote,
    _reset,
    _start_frame,
    _start_stream_path,
    _stdin_frame,
    _tunnel_close_error,
    exit_status,
)
from .errors import ApiError, InvalidError, LamboxError, TransportError

_to_thread = asyncio.to_thread


async def _thread_iter(chunks: Iterator[bytes]) -> AsyncIterator[bytes]:
    """A blocking iterator's items, each fetched in a worker thread."""
    done = object()
    try:
        while True:
            chunk = await _to_thread(next, chunks, done)
            if chunk is done:
                return
            yield chunk
    finally:
        close = getattr(chunks, "close", None)
        if close is not None:
            await _to_thread(close)


async def _call(callback: Optional[Callable], data: bytes) -> None:
    if callback is not None:
        result = callback(data)
        if inspect.isawaitable(result):
            await result


# ------------------------------------------------------------------------------- exec


class AsyncExecStream:
    """One WebSocket on an exec's output. Use from one task at a time."""

    def __init__(self, ws: ClientConnection, offsets: Offsets):
        self._ws = ws
        self.offsets = Offsets(offsets.stdout, offsets.stderr)

    async def next(self, timeout: Optional[float] = None) -> Optional[ExecEvent]:
        """The next event, or None when the stream closed without an exit event. Raises
        `TimeoutError` when `timeout` seconds pass with no event."""
        while True:
            try:
                if timeout is None:
                    message = await self._ws.recv()
                else:
                    message = await asyncio.wait_for(self._ws.recv(), timeout)
            except ConnectionClosed:
                return None
            except asyncio.TimeoutError:
                # A distinct class before Python 3.11; raise the builtin one on every version.
                raise TimeoutError("no exec event in time") from None
            event = _decode(message, self.offsets)
            if event is not None:
                return event

    async def send_stdin(self, data: bytes) -> None:
        await self._ws.send(_stdin_frame(data))

    async def close_stdin(self) -> None:
        await self._ws.send(_control_frame({"op": "stdin_close"}))

    async def signal(self, sig: str) -> None:
        await self._ws.send(_control_frame({"op": "signal", "sig": sig}))

    async def ack(self) -> None:
        """On a start socket: release the exec at its exit."""
        await self._ws.send(_control_frame({"op": "ack"}))

    async def close(self) -> None:
        await self._ws.close()


class AsyncExecFollower:
    """Follows one exec to its end, reconnecting from the last offsets when the stream drops
    (a suspend and resume drops every WebSocket, PLATFORM-FINDINGS.md T11). Use `async for`."""

    RECONNECT_FOR = 300.0

    def __init__(self, daemon: "AsyncDaemon", exec_id: str, start: Optional[t.ExecStartRequest] = None):
        self._daemon = daemon
        self.exec_id = exec_id
        self.offsets = Offsets()
        self.reconnects = 0
        self._stream: Optional[AsyncExecStream] = None
        self._done = False
        # With `start`, each connection starts the exec (or attaches to it) until a frame
        # shows it started; reconnects after that only attach.
        self._start = start
        self._seen = False

    async def _open(self) -> AsyncExecStream:
        if self._start is not None and not self._seen:
            return await self._daemon.exec_start_stream(self._start, self.offsets)
        return await self._daemon.exec_stream(self.exec_id, self.offsets)

    async def stream(self) -> AsyncExecStream:
        """The open stream, for stdin or signals. Opens one if needed."""
        if self._stream is None:
            deadline = time.monotonic() + self.RECONNECT_FOR
            delay = 0.25
            while True:
                try:
                    self._stream = await self._open()
                    break
                except LamboxError as e:
                    if not e.retryable or time.monotonic() + delay > deadline:
                        raise
                    await asyncio.sleep(delay)
                    delay = min(delay * 2, 5.0)
        return self._stream

    def __aiter__(self) -> "AsyncExecFollower":
        return self

    async def __anext__(self) -> ExecEvent:
        if self._done:
            raise StopAsyncIteration
        start_deadline = time.monotonic() + self._daemon.retry_for
        start_delay = 0.25
        while True:
            stream = await self.stream()
            try:
                event = await stream.next()
            except (OSError, TransportError):
                event = None
            except ApiError as e:
                # A start socket's retryable start error (the exec limit, a suspending VM):
                # start again, as the POST would be retried.
                await stream.close()
                self._stream = None
                if not e.retryable or time.monotonic() + start_delay > start_deadline:
                    raise
                await asyncio.sleep(_backoff(start_delay))
                start_delay = min(start_delay * 2, 4.0)
                continue
            if event is None:
                await stream.close()
                self._stream = None
                self.reconnects += 1
                continue
            self._seen = True
            self.offsets = Offsets(stream.offsets.stdout, stream.offsets.stderr)
            if isinstance(event, Exit):
                self._done = True
                # A start socket stays open for the ack.
                if self._start is None:
                    await stream.close()
                    self._stream = None
            return event

    async def ack(self) -> None:
        """Release the exec after its exit: over the start socket while it is open (no request
        of its own), else with `POST /v1/exec/{id}/ack`."""
        stream, self._stream = self._stream, None
        if stream is not None and self._start is not None and self._done:
            try:
                await stream.ack()
                # The daemon releases on the ack, then closes: wait for that close.
                while await stream.next(timeout=5) is not None:
                    pass
                return
            except (OSError, TimeoutError, ConnectionClosed):
                pass
            finally:
                await stream.close()
        await self._daemon.exec_ack(self.exec_id)


# ------------------------------------------------------------------------------- tunnel


class AsyncTunnel:
    """One TCP connection to a port inside the guest, over a WebSocket."""

    def __init__(self, ws: ClientConnection):
        self._ws = ws

    async def relay(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> Tuple[int, int]:
        """Carry a local stream over the tunnel until the guest side finishes. Returns bytes sent
        and received. A guest-side failure (close 1011) raises `TransportError`, so the caller
        can reset its side rather than report a clean end. The writer is not closed."""
        sent = 0

        async def upstream() -> None:
            nonlocal sent
            try:
                while True:
                    data = await reader.read(64 * 1024)
                    if not data:
                        await self._ws.send(json.dumps({"op": "eof"}))
                        return
                    sent += len(data)
                    await self._ws.send(data)
            except (OSError, ConnectionClosed):
                return

        sender = asyncio.ensure_future(upstream())
        received = 0
        try:
            while True:
                try:
                    message = await self._ws.recv()
                except ConnectionClosed as closed:
                    error = _tunnel_close_error(closed)
                    if error is not None:
                        raise error from None
                    break
                if isinstance(message, str):
                    if json.loads(message).get("op") == "eof" and writer.can_write_eof():
                        try:
                            writer.write_eof()
                        except OSError:
                            pass
                    continue
                received += len(message)
                writer.write(message)
                await writer.drain()
        finally:
            # The guest closed the tunnel, so nothing more can go up it.
            sender.cancel()
            try:
                await sender
            except asyncio.CancelledError:
                pass
            await self._ws.close()
        return sent, received


class AsyncPortForward:
    """Listens on 127.0.0.1 here and carries each connection to a port in the VM. Loopback only:
    the VM's service becomes reachable by local processes, not by other machines.

    `async with daemon.forward(8080) as fwd:` or `fwd = await daemon.forward(8080).start()`."""

    def __init__(self, daemon: "AsyncDaemon", remote_port: int, local_port: int = 0):
        self._daemon = daemon
        self.remote_port = remote_port
        self._local_port = local_port
        self._server: Optional[asyncio.AbstractServer] = None
        self._connections: Set[asyncio.Task] = set()
        #: The local port, once started.
        self.port = 0
        self.errors: List[str] = []

    async def start(self) -> "AsyncPortForward":
        self._server = await asyncio.start_server(self._one, "127.0.0.1", self._local_port)
        self.port = self._server.sockets[0].getsockname()[1]
        return self

    async def _one(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        task = asyncio.current_task()
        if task is not None:
            self._connections.add(task)
        try:
            tunnel = await self._daemon.tcp_open(self.remote_port)
            await tunnel.relay(reader, writer)
        except (LamboxError, OSError) as e:
            self.errors.append(str(e))
            # Reset, so the local client sees the failure rather than a clean (short) end.
            sock = writer.get_extra_info("socket")
            if sock is not None:
                _reset(sock)
        finally:
            if task is not None:
                self._connections.discard(task)
            writer.close()

    async def close(self) -> None:
        """Stop listening and drop the connections in flight."""
        if self._server is None:
            return
        self._server.close()
        for task in list(self._connections):
            task.cancel()
        await asyncio.gather(*self._connections, return_exceptions=True)
        await self._server.wait_closed()
        self._server = None

    async def __aenter__(self) -> "AsyncPortForward":
        return await self.start()

    async def __aexit__(self, *_exc) -> None:
        await self.close()


# ------------------------------------------------------------------------------- client


class AsyncDaemon:
    """The daemon of one VM. Use `AsyncMicrovms.daemon(id)`, or `AsyncDaemon.direct(url)` for a
    daemon with no platform in front. `sync` is the sync client it runs the short calls on."""

    def __init__(self, sync: Daemon):
        self.sync = sync

    @classmethod
    def direct(cls, base_url: str, keepalive: Optional[float] = None) -> "AsyncDaemon":
        return cls(Daemon.direct(base_url, keepalive=keepalive))

    @classmethod
    def platform(cls, client, microvm_id: str, endpoint: str, keepalive: Optional[float] = None) -> "AsyncDaemon":
        return cls(Daemon.platform(client, microvm_id, endpoint, keepalive=keepalive))

    def close(self) -> None:
        """Stop the keepalive, if any (it runs in a thread). The daemon stays usable."""
        self.sync.close()

    @property
    def retry_for(self) -> float:
        """Seconds to keep retrying a retryable answer; see `Daemon.retry_for`."""
        return self.sync.retry_for

    @retry_for.setter
    def retry_for(self, value: float) -> None:
        self.sync.retry_for = value

    # --------------------------------------------------------------------- health

    async def health(self) -> t.Health:
        return await _to_thread(self.sync.health)

    async def ping(self) -> None:
        await _to_thread(self.sync.ping)

    async def wait_ready(self, timeout: float = 120.0) -> t.Health:
        """Wait until the daemon reports ready and serves this caller."""
        deadline = time.monotonic() + timeout
        while True:
            try:
                health = await self.health()
                if health.state == t.DaemonState.READY:
                    await self.ping()
                    return health
            except LamboxError as e:
                if not e.retryable:
                    raise
            if time.monotonic() >= deadline:
                raise InvalidError("the daemon did not report ready in time")
            await asyncio.sleep(0.5)

    # ----------------------------------------------------------------------- exec

    async def exec_start(self, request: t.ExecStartRequest) -> t.ExecInfo:
        """Start an exec. Safe to retry: the same id with the same request is the same exec."""
        return await _to_thread(self.sync.exec_start, request)

    async def exec_get(self, exec_id: str) -> t.ExecInfo:
        return await _to_thread(self.sync.exec_get, exec_id)

    async def exec_list(self) -> List[t.ExecInfo]:
        return await _to_thread(self.sync.exec_list)

    async def exec_signal(self, exec_id: str, sig: str) -> t.ExecInfo:
        return await _to_thread(self.sync.exec_signal, exec_id, sig)

    async def exec_kill(self, exec_id: str) -> t.ExecInfo:
        return await _to_thread(self.sync.exec_kill, exec_id)

    async def exec_ack(self, exec_id: str) -> None:
        await _to_thread(self.sync.exec_ack, exec_id)

    async def exec_stream(self, exec_id: str, offsets: Optional[Offsets] = None) -> AsyncExecStream:
        offsets = offsets or Offsets()
        path = f"/v1/exec/{_quote(exec_id)}/stream?stdout={offsets.stdout}&stderr={offsets.stderr}"
        return AsyncExecStream(await self._websocket(path), offsets)

    def exec_follow(self, exec_id: str) -> AsyncExecFollower:
        return AsyncExecFollower(self, exec_id)

    async def exec_start_stream(self, request: t.ExecStartRequest, offsets: Optional[Offsets] = None) -> AsyncExecStream:
        """Open a start socket and send its start frame; see `Daemon.exec_start_stream`."""
        offsets = offsets or Offsets()
        stream = AsyncExecStream(await self._websocket(_start_stream_path(request, offsets)), offsets)
        await stream._ws.send(_start_frame(request))
        return stream

    async def serves_exec_start_stream(self) -> bool:
        """Whether this daemon starts execs on their stream socket, asking its health once.
        Shared with `sync`: set `sync.start_stream_feature = False` for the three-request path."""
        if self.sync.start_stream_feature is None:
            await self.health()
        return bool(self.sync.start_stream_feature)

    async def exec_run(self, request: t.ExecStartRequest) -> AsyncExecFollower:
        """Start an exec and follow it; see `Daemon.exec_run`."""
        if await self.serves_exec_start_stream():
            follower = AsyncExecFollower(self, request.id, start=request)
            await follower.stream()
            return follower
        await self.exec_start(request)
        return self.exec_follow(request.id)

    async def run(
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
        on_stdout: Optional[Callable[[bytes], object]] = None,
        on_stderr: Optional[Callable[[bytes], object]] = None,
    ) -> CommandResult:
        """Run a command to its end and return its status and output. Output also goes to the
        callbacks (plain functions or coroutine functions) as it arrives. The exec is
        acknowledged afterwards, so it does not linger. With `session`, it runs in that
        session; see `Daemon.session_put`."""
        request = _command_request(argv, cwd, env, inherit_image_env, user, stdin is not None, timeout, session)
        follower = await self.exec_run(request)
        if stdin is not None:
            stream = await follower.stream()
            try:
                for i in range(0, len(stdin), 64 * 1024):
                    await stream.send_stdin(stdin[i:i + 64 * 1024])
                await stream.close_stdin()
            except ConnectionClosed:
                pass  # The start failed: the first event raises its error.
        out, err = bytearray(), bytearray()
        async for event in follower:
            if isinstance(event, Stdout):
                out += event.data
                await _call(on_stdout, event.data)
            elif isinstance(event, Stderr):
                err += event.data
                await _call(on_stderr, event.data)
            elif isinstance(event, Exit):
                try:
                    await follower.ack()
                except LamboxError:
                    pass
                return CommandResult(exit_status(event.result), bytes(out), bytes(err), event.result)
        raise InvalidError("the exec stream ended without a result")

    # ------------------------------------------------------------------------- home

    async def home_put(self, fs: str, home_id: str, path: str, **options) -> t.HomeInfo:
        """See `Daemon.home_put` (`ap`, `mode`, `auto_threshold_bytes`, `mount_path`, `state_dir`,
        `exclude`, `flush_interval_seconds`, `keep_generations`)."""
        return await _to_thread(functools.partial(self.sync.home_put, fs, home_id, path, **options))

    async def home_get(self) -> t.HomeInfo:
        return await _to_thread(self.sync.home_get)

    async def home_flush(self) -> t.HomeFlush:
        return await _to_thread(self.sync.home_flush)

    # ------------------------------------------------------------------- sessions

    async def session_put(self, session_id: str, user: str, *, egress: str = "open", **aws) -> t.SessionInfo:
        """See `Daemon.session_put` (`allow`, `aws_role_arn`, `aws_policy`, `aws_duration_seconds`, `git`)."""
        return await _to_thread(functools.partial(self.sync.session_put, session_id, user, egress=egress, **aws))

    async def session_get(self, session_id: str) -> t.SessionInfo:
        return await _to_thread(self.sync.session_get, session_id)

    async def session_list(self) -> List[t.SessionInfo]:
        return await _to_thread(self.sync.session_list)

    async def session_delete(self, session_id: str) -> None:
        await _to_thread(self.sync.session_delete, session_id)

    # ------------------------------------------------------------------------- fs

    async def stat(self, path: str) -> t.FsStat:
        return await _to_thread(self.sync.stat, path)

    async def fs_manifest(self, path: str, *, hashes: bool = False) -> t.FsManifest:
        """What is under the directory `path`, sorted, with a SHA-256 per file when `hashes`."""
        return await _to_thread(functools.partial(self.sync.fs_manifest, path, hashes=hashes))

    async def fs_remove(self, path: str, names: List[str]) -> t.FsRemoveResult:
        """Remove `names` beneath the directory `path` (a directory with its contents)."""
        return await _to_thread(self.sync.fs_remove, path, names)

    async def download(self, path: str) -> Tuple[Optional[int], AsyncIterator[bytes]]:
        """A file's length (from Content-Length) and its bytes, in chunks (`async for`)."""
        length, chunks = await _to_thread(self.sync.download, path)
        return length, _thread_iter(chunks)

    async def read_file(self, path: str) -> bytes:
        return await _to_thread(self.sync.read_file, path)

    async def upload(self, path: str, data: Body, *, mode: Optional[int] = None, mkdirs: bool = False, user: Optional[str] = None) -> t.FsWriteResult:
        """Write a file atomically. `data` is bytes or a binary file object (streamed)."""
        return await _to_thread(functools.partial(self.sync.upload, path, data, mode=mode, mkdirs=mkdirs, user=user))

    async def tar_upload(self, path: str, data: Body, *, mkdirs: bool = False, user: Optional[str] = None) -> t.FsTarResult:
        """Extract an uncompressed tar stream under the directory `path`."""
        return await _to_thread(functools.partial(self.sync.tar_upload, path, data, mkdirs=mkdirs, user=user))

    def tar_download(self, path: str) -> AsyncIterator[bytes]:
        """A tar of `path` (`async for`): a directory's contents, or a single file under its
        base name."""

        async def chunks() -> AsyncIterator[bytes]:
            async for chunk in _thread_iter(await _to_thread(self.sync.tar_download, path)):
                yield chunk

        return chunks()

    # ------------------------------------------------------------------------ tcp

    async def tcp_open(self, port: int) -> AsyncTunnel:
        """A tunnel to 127.0.0.1:port inside the guest."""
        return AsyncTunnel(await self._websocket(f"/v1/tcp?port={int(port)}"))

    def forward(self, remote_port: int, local_port: int = 0) -> AsyncPortForward:
        """A forward from 127.0.0.1:local_port (0 picks one) to remote_port in the VM. Start it
        with `async with` or `await ....start()`."""
        return AsyncPortForward(self, remote_port, local_port)

    # ------------------------------------------------------------------ websockets

    async def _websocket(self, path: str) -> ClientConnection:
        """Open a WebSocket, retrying as `Daemon._websocket` does, with the waits on the loop."""
        deadline = time.monotonic() + self.sync.retry_for
        delay = 0.25
        fresh = False
        while True:
            # The handshake may mint a platform token with boto3, which blocks.
            url, headers, subprotocols = await _to_thread(self.sync._ws_handshake, path, fresh)
            try:
                return await ws_connect(url, additional_headers=headers, subprotocols=subprotocols,
                                        open_timeout=_WS_OPEN_TIMEOUT, max_size=None)
            except InvalidStatus as e:
                error = self.sync._ws_refused(e, fresh)
                if error is None:
                    fresh = True
                    continue
            except (OSError, asyncio.TimeoutError, TimeoutError, InvalidHandshake) as e:
                error = TransportError(str(e) or type(e).__name__)
            if not _retry_open(error) or time.monotonic() + delay > deadline:
                raise error
            await asyncio.sleep(_backoff(delay))
            delay = min(delay * 2, 4.0)


# ------------------------------------------------------------------------------- control


class AsyncMicrovms:
    """MicroVMs in one region. Pass a boto3 client, or a session, region and profile. boto3 has
    no asyncio client, so each control-plane call runs in a worker thread; waits poll with
    `asyncio.sleep`, so a waiting `run` holds no thread."""

    def __init__(self, client=None, *, session=None, region: Optional[str] = None, profile: Optional[str] = None):
        self.sync = Microvms(client, session=session, region=region, profile=profile)

    @property
    def client(self):
        return self.sync.client

    @property
    def region(self) -> str:
        return self.sync.region

    async def image_arn(self, image: str) -> str:
        return await _to_thread(self.sync.image_arn, image)

    async def image_versions(self, image: str) -> List[str]:
        return await _to_thread(self.sync.image_versions, image)

    async def resolve_image_version(self, image: str, asked: str) -> str:
        return await _to_thread(self.sync.resolve_image_version, image, asked)

    async def run(
        self,
        image: str,
        *,
        app_payload: Optional[str] = None,
        max_idle_seconds: int = 900,
        suspended_seconds: int = 300,
        auto_resume: bool = True,
        max_duration_seconds: int = 3600,
        egress_connectors: Sequence[str] = (),
        execution_role: Optional[str] = None,
        image_version: Optional[str] = None,
        wait: bool = True,
        timeout: float = 300.0,
    ) -> Started:
        """Start a VM; see `Microvms.run`. With `wait`, return once the VM is running and its
        daemon is ready."""
        started = await _to_thread(functools.partial(
            self.sync.run, image, app_payload=app_payload, max_idle_seconds=max_idle_seconds,
            suspended_seconds=suspended_seconds, auto_resume=auto_resume,
            max_duration_seconds=max_duration_seconds, egress_connectors=egress_connectors,
            execution_role=execution_role, image_version=image_version, wait=False,
        ))
        if wait:
            await self.wait(started.microvm_id, ["RUNNING"], timeout)
            await AsyncDaemon.platform(self.client, started.microvm_id, started.endpoint).wait_ready(timeout)
        return started

    async def get(self, microvm_id: str) -> Info:
        return await _to_thread(self.sync.get, microvm_id)

    async def list(self) -> List[Info]:
        return await _to_thread(self.sync.list)

    async def suspend(self, microvm_id: str) -> None:
        await _to_thread(self.sync.suspend, microvm_id)

    async def resume(self, microvm_id: str) -> None:
        await _to_thread(self.sync.resume, microvm_id)

    async def terminate(self, microvm_id: str) -> None:
        await _to_thread(self.sync.terminate, microvm_id)

    async def wait(self, microvm_id: str, states: Sequence[str], timeout: float = 300.0) -> Info:
        """Poll until the VM is in one of `states`, or fail when it terminates or time runs out."""
        deadline = time.monotonic() + timeout
        while True:
            info = await self.get(microvm_id)
            if info.state in states:
                return info
            if info.state == "TERMINATED":
                raise InvalidError(f"{microvm_id} terminated: {info.state_reason or 'no reason given'}")
            if time.monotonic() >= deadline:
                raise InvalidError(f"{microvm_id} is still {info.state} after {timeout:.0f}s")
            await asyncio.sleep(1)

    async def daemon(self, microvm_id: str, *, keepalive: Optional[float] = None) -> AsyncDaemon:
        """The daemon of VM `microvm_id`, through its platform endpoint. `keepalive` (seconds)
        keeps the VM from an idle suspend while the handle lives; see `Daemon.close`."""
        return AsyncDaemon(await _to_thread(self.sync.daemon, microvm_id, keepalive=keepalive))
