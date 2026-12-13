"""A real lambox-init for the tests: the binary at $LAMBOX_INIT_BIN, else target/debug/lambox-init (run
`cargo build -p lambox-init` first). It runs on a free loopback port as this user, which its peer
check serves, and gets the platform's run hook as a VM would."""

import json
import os
import socket
import subprocess
import time
import urllib.request
from pathlib import Path

import pytest

from lambox import Daemon

ROOT = Path(__file__).resolve().parents[3]


def _binary() -> Path:
    path = Path(os.environ.get("LAMBOX_INIT_BIN", ROOT / "target" / "debug" / "lambox-init"))
    if not path.exists():
        pytest.skip(f"{path} is missing: run cargo build -p lambox-init")
    return path


def _free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


@pytest.fixture
def daemon_process():
    port = _free_port()
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "LAMBOX_INIT_PORT": str(port)}
    proc = subprocess.Popen([str(_binary()), "--"], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    base = f"http://127.0.0.1:{port}"
    deadline = time.monotonic() + 10
    while True:
        try:
            urllib.request.urlopen(base + "/v1/health", timeout=1).read()
            break
        except OSError:
            if time.monotonic() > deadline or proc.poll() is not None:
                proc.kill()
                raise RuntimeError("lambox-init did not start")
            time.sleep(0.05)
    yield base
    proc.kill()
    proc.wait()
    proc.stderr.close()


def start_vm(base: str) -> None:
    """Send the platform's /run hook."""
    body = json.dumps({"microvmId": "microvm-test", "runHookPayload": "the app's"}).encode()
    req = urllib.request.Request(base + "/aws/lambda-microvms/runtime/v1/run", data=body, method="POST")
    urllib.request.urlopen(req, timeout=10).read()


@pytest.fixture
def daemon(daemon_process) -> Daemon:
    start_vm(daemon_process)
    return Daemon.direct(daemon_process)


@pytest.fixture
def scratch(tmp_path) -> Path:
    return tmp_path


@pytest.fixture(params=[True, False], ids=["start-stream", "three-request"])
def daemon_both(request, daemon_process) -> Daemon:
    """A started daemon, once on the one-request exec and once on the three-request fallback
    (as against a daemon that does not list `exec-start-stream`)."""
    start_vm(daemon_process)
    d = Daemon.direct(daemon_process)
    assert d.serves_exec_start_stream()
    d.start_stream_feature = request.param
    return d
