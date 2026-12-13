import os
import subprocess

import pytest

HERE = os.path.dirname(__file__)
DEFAULT_BIN = os.path.abspath(os.path.join(HERE, "..", "..", "..", "target", "debug", "lambox-probe"))


def probe_binary() -> str:
    path = os.environ.get("LAMBOX_PROBE_BIN", DEFAULT_BIN)
    if not os.path.exists(path):
        pytest.skip(f"build the probe first (cargo build -p lambox-probe); {path} does not exist")
    return path


class RunningProbe:
    def __init__(self, args):
        self.proc = subprocess.Popen([probe_binary(), "--port", "0", *args], stdout=subprocess.PIPE, text=True)
        line = self.proc.stdout.readline().strip()
        assert line.startswith("lambox-probe listening "), line
        self.url = "http://" + line.rsplit(" ", 1)[1]

    def stop(self):
        if self.proc.poll() is None:
            self.proc.terminate()
        self.proc.wait(timeout=10)


@pytest.fixture
def start_probe():
    started = []

    def start(*args):
        probe = RunningProbe(list(args))
        started.append(probe)
        return probe

    yield start
    for probe in started:
        probe.stop()


@pytest.fixture
def probe(start_probe):
    return start_probe()
