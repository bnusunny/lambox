"""Checks that run against a probe through any target.

Each check returns a `Result`. A check passes only on a positive observation that the probe
saw what the driver sent (a matching hash, the header the probe recorded). A 200 alone is
never enough.
"""

from __future__ import annotations

import hashlib
import http.client
import json
import time
import urllib.parse
import uuid
from dataclasses import dataclass, field
from typing import Callable, Dict, Iterator, List, Optional

from websockets.exceptions import ConnectionClosed
from websockets.sync.client import connect

from .target import Target

PATTERN_PERIOD = 251  # must match lambox-probe's pattern_byte


@dataclass
class Result:
    id: str
    ok: bool
    detail: str
    data: Dict = field(default_factory=dict)


@dataclass
class Options:
    sizes: List[int] = field(default_factory=lambda: [1 << 20])
    idle_seconds: float = 5.0
    ws_message_sizes: List[int] = field(default_factory=lambda: [1 << 10, 1 << 16, 1 << 20])
    timeout: float = 60.0


def _connection(target: Target, timeout: float) -> http.client.HTTPConnection:
    parts = urllib.parse.urlsplit(target.base_url)
    cls = http.client.HTTPSConnection if parts.scheme == "https" else http.client.HTTPConnection
    return cls(parts.hostname, parts.port, timeout=timeout)


def _request(target: Target, method: str, path: str, opts: Options, headers=None, body=None, chunked=False):
    conn = _connection(target, opts.timeout)
    merged = {**target.headers(), **(headers or {})}
    conn.request(method, path, body=body, headers=merged, encode_chunked=chunked)
    return conn, conn.getresponse()


def expected_bytes(start: int, length: int) -> bytes:
    return bytes((start + i) % PATTERN_PERIOD for i in range(length))


def _pattern_ok(chunk: bytes, offset: int) -> bool:
    return chunk == expected_bytes(offset, len(chunk))


def _payload(size: int, piece: int = 64 * 1024) -> Iterator[bytes]:
    sent = 0
    while sent < size:
        n = min(piece, size - sent)
        yield expected_bytes(sent, n)
        sent += n


def _sha256_of_payload(size: int) -> str:
    digest = hashlib.sha256()
    for piece in _payload(size):
        digest.update(piece)
    return digest.hexdigest()


def check_ws_auth_header(target: Target, opts: Options) -> Result:
    """T1: does the Authorization header reach the probe on a WebSocket upgrade?"""
    sent = "Bearer lmv-probe-test-value"
    headers = {**target.headers(), "Authorization": sent}
    with connect(
        target.ws_url("/ws/echo"),
        additional_headers=headers,
        subprotocols=target.ws_subprotocols() or None,
        open_timeout=opts.timeout,
    ) as ws:
        hello = json.loads(ws.recv(timeout=opts.timeout))
    seen = hello.get("headers", {}).get("authorization")
    ok = seen == sent
    return Result("ws-auth-header", ok, "the probe saw the header" if ok else f"the probe saw {seen!r}", {"seen": seen})


def check_upload(target: Target, opts: Options) -> Result:
    """T3: uploads arrive intact, with Content-Length and chunked."""
    problems, rows = [], []
    for size in opts.sizes:
        want = _sha256_of_payload(size)
        for mode in ("content-length", "chunked"):
            started = time.monotonic()
            if mode == "content-length":
                conn, resp = _request(target, "PUT", "/echo/upload", opts, {"Content-Length": str(size)}, _payload(size))
            else:
                conn, resp = _request(target, "PUT", "/echo/upload", opts, None, _payload(size), chunked=True)
            body = resp.read()
            conn.close()
            if resp.status != 200:
                problems.append(f"{size} {mode}: status {resp.status}")
                continue
            got = json.loads(body)
            rows.append({"size": size, "mode": mode, "seconds": round(time.monotonic() - started, 3),
                         "probe_saw_content_length": got["content_length_header"],
                         "probe_saw_transfer_encoding": got["transfer_encoding_header"]})
            if got["bytes"] != size or got["sha256"] != want:
                problems.append(f"{size} {mode}: probe saw {got['bytes']} bytes, sha256 {got['sha256'][:12]}")
    return Result("upload", not problems, "; ".join(problems) or f"{len(rows)} uploads intact", {"rows": rows})


def check_download(target: Target, opts: Options) -> Result:
    """T3: downloads arrive intact, with and without Content-Length."""
    problems, rows = [], []
    for size in opts.sizes:
        for chunked in (False, True):
            started = time.monotonic()
            conn, resp = _request(target, "GET", f"/echo/download?bytes={size}&chunk=65536&chunked={str(chunked).lower()}", opts)
            offset, ok = 0, True
            while True:
                piece = resp.read(1 << 16)
                if not piece:
                    break
                ok = ok and _pattern_ok(piece, offset)
                offset += len(piece)
            conn.close()
            rows.append({"size": size, "chunked": chunked, "seconds": round(time.monotonic() - started, 3),
                         "content_length": resp.getheader("Content-Length")})
            if resp.status != 200 or offset != size or not ok:
                problems.append(f"{size} chunked={chunked}: status {resp.status}, got {offset} bytes, pattern ok={ok}")
    return Result("download", not problems, "; ".join(problems) or f"{len(rows)} downloads intact", {"rows": rows})


def check_download_range(target: Target, opts: Options) -> Result:
    """T3: Range requests are passed through and answered with 206."""
    total = 100_000
    cases = [("bytes=100-199", 100, 100), ("bytes=99000-", 99000, 1000), ("bytes=-50", total - 50, 50)]
    problems = []
    for header, start, length in cases:
        conn, resp = _request(target, "GET", f"/echo/download?bytes={total}", opts, {"Range": header})
        body = resp.read()
        conn.close()
        if resp.status != 206:
            problems.append(f"{header}: status {resp.status}")
        elif body != expected_bytes(start, length):
            problems.append(f"{header}: wrong bytes")
        elif resp.getheader("Content-Range") != f"bytes {start}-{start + length - 1}/{total}":
            problems.append(f"{header}: Content-Range {resp.getheader('Content-Range')!r}")
    conn, resp = _request(target, "GET", f"/echo/download?bytes={total}", opts, {"Range": f"bytes={total}-"})
    resp.read()
    conn.close()
    if resp.status != 416:
        problems.append(f"unsatisfiable range: status {resp.status}, expected 416")
    return Result("download-range", not problems, "; ".join(problems) or "ranges pass through", {})


def check_download_ttfb(target: Target, opts: Options) -> Result:
    """T3: a slow response is streamed, not buffered: the first byte arrives early."""
    chunk, delay_ms, chunks = 1024, 200, 10
    started = time.monotonic()
    conn, resp = _request(target, "GET", f"/echo/download?bytes={chunk * chunks}&chunk={chunk}&delay_ms={delay_ms}", opts)
    first = resp.read(chunk)
    first_at = time.monotonic() - started
    resp.read()
    total_at = time.monotonic() - started
    conn.close()
    streamed = len(first) > 0 and first_at < total_at / 2
    return Result("download-ttfb", streamed,
                  f"first byte at {first_at:.2f}s of {total_at:.2f}s" + ("" if streamed else " (looks buffered)"),
                  {"first_byte_s": round(first_at, 3), "total_s": round(total_at, 3)})


def check_ws_echo(target: Target, opts: Options) -> Result:
    """T3/T4: WebSocket messages of several sizes come back unchanged."""
    problems = []
    with connect(target.ws_url("/ws/echo"), additional_headers=target.headers(),
                 subprotocols=target.ws_subprotocols() or None, open_timeout=opts.timeout, max_size=None) as ws:
        ws.recv(timeout=opts.timeout)  # hello
        for size in opts.ws_message_sizes:
            message = expected_bytes(0, size)
            try:
                ws.send(message)
                if ws.recv(timeout=opts.timeout) != message:
                    problems.append(f"{size}: echoed bytes differ")
            except ConnectionClosed as err:
                problems.append(f"{size}: connection closed ({err.rcvd.code if err.rcvd else 'no code'})")
                break
    return Result("ws-echo", not problems, "; ".join(problems) or f"{len(opts.ws_message_sizes)} message sizes echoed", {})


def check_ws_idle(target: Target, opts: Options) -> Result:
    """T4: a WebSocket stays open for `idle_seconds` while the probe sends a tick every second."""
    started = time.monotonic()
    ticks, close = 0, None
    with connect(target.ws_url("/ws/echo?send_every_ms=1000&ping_ms=5000"), additional_headers=target.headers(),
                 subprotocols=target.ws_subprotocols() or None, open_timeout=opts.timeout) as ws:
        ws.recv(timeout=opts.timeout)  # hello
        try:
            while time.monotonic() - started < opts.idle_seconds:
                message = ws.recv(timeout=max(5.0, opts.timeout))
                if isinstance(message, str) and '"tick"' in message:
                    ticks += 1
        except ConnectionClosed as err:
            close = f"closed after {time.monotonic() - started:.1f}s with code {err.rcvd.code if err.rcvd else None}"
        except TimeoutError:
            close = f"no message for {max(5.0, opts.timeout):.0f}s"
    held = time.monotonic() - started
    ok = close is None
    return Result("ws-idle", ok, f"held {held:.1f}s, {ticks} ticks" if ok else f"{close}, {ticks} ticks",
                  {"held_s": round(held, 1), "ticks": ticks})


HOOK_NAMES = ["ready", "validate", "run", "resume", "suspend", "terminate"]
HOOK_PREFIX = "/aws/lambda-microvms/runtime/v1/"


def _get_json(target: Target, path: str, opts: Options) -> dict:
    conn, resp = _request(target, "GET", path, opts)
    body = resp.read()
    conn.close()
    if resp.status != 200:
        raise RuntimeError(f"GET {path}: status {resp.status}")
    return json.loads(body)


def check_hook_exposure(target: Target, opts: Options) -> Result:
    """T23: who can reach the hook port from outside the guest?

    The driver calls every lifecycle hook route on the probe's port with each kind of
    credential the target can produce, then reads the probe's own log to see which requests
    actually arrived. The probe's log is the positive marker: a status code from the proxy
    proves nothing about whether the guest saw the request. Each request carries a unique
    header so requests from this run cannot be confused with the platform's own hook calls.

    Not covered here: reaching the guest's address directly from another host (needs a VPC
    connector and a peer), and the effect an outside hook call has on the platform itself.
    """
    expected = target.expected_exposure()
    if not expected:
        return Result("hook-exposure", True, "skipped: this target cannot vary its credentials", {"skipped": True})

    state = _get_json(target, "/_probe/state", opts)
    nonce = uuid.uuid4().hex
    statuses: Dict[str, Dict[str, object]] = {}
    for name in expected:
        variant = target.variant(name)
        statuses[name] = {}
        for hook in HOOK_NAMES:
            try:
                conn, resp = _request(
                    variant,
                    "POST",
                    HOOK_PREFIX + hook,
                    opts,
                    {"Content-Type": "application/json", "X-Exposure-Test": f"{nonce}:{name}"},
                    json.dumps({"exposure_probe": nonce, "variant": name, "hook": hook}).encode(),
                )
                resp.read()
                conn.close()
                statuses[name][hook] = resp.status
            except Exception as err:  # noqa: BLE001 - a refused connection is an answer too
                statuses[name][hook] = f"{type(err).__name__}"

    events = _get_json(target, "/_probe/seen", opts)["events"]
    reached: Dict[str, List[str]] = {name: [] for name in expected}
    peers: Dict[str, List[str]] = {name: [] for name in expected}
    for event in events:
        tag = event.get("headers", {}).get("x-exposure-test", "")
        if event["kind"] == "hook" and tag.startswith(nonce + ":"):
            variant_name = tag.split(":", 1)[1]
            if variant_name in reached:
                reached[variant_name].append(event["route"])
                if event["peer"] not in peers[variant_name]:
                    peers[variant_name].append(event["peer"])

    problems = []
    for name, should_reach in expected.items():
        did_reach = bool(reached[name])
        if did_reach != should_reach:
            problems.append(f"{name}: {'reached' if did_reach else 'did not reach'} the probe, expected {'to reach' if should_reach else 'not to reach'}")
    summary = "; ".join(f"{n}={'reached ' + str(len(r)) + '/6' if r else 'blocked'}" for n, r in reached.items())
    detail = f"bind {state.get('bind')}: {summary}" + (f" | UNEXPECTED: {'; '.join(problems)}" if problems else "")
    return Result(
        "hook-exposure",
        not problems,
        detail,
        {"bind": state.get("bind"), "addrs": state.get("addrs"), "reached": reached, "peers": peers, "statuses": statuses},
    )


CHECKS: Dict[str, Callable[[Target, Options], Result]] = {
    "hook-exposure": check_hook_exposure,
    "ws-auth-header": check_ws_auth_header,
    "upload": check_upload,
    "download": check_download,
    "download-range": check_download_range,
    "download-ttfb": check_download_ttfb,
    "ws-echo": check_ws_echo,
    "ws-idle": check_ws_idle,
}


def run_checks(target: Target, opts: Options, only: Optional[List[str]] = None) -> List[Result]:
    """Run the selected checks. An exception becomes a failed result, so one broken check
    does not hide the others."""
    results = []
    for check_id, fn in CHECKS.items():
        if only and check_id not in only:
            continue
        try:
            results.append(fn(target, opts))
        except Exception as err:  # noqa: BLE001 - report, do not stop the run
            results.append(Result(check_id, False, f"{type(err).__name__}: {err}"))
    return results
