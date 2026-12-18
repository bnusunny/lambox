"""Ends what an end-to-end run left behind: every VM started from a test image (lmv-ci-*,
lmv-image-probe*) that is not terminated, then the CI images. The workflow runs it
even when a test fails. Exits 1 if anything could not be ended.

    python3 tools/e2e/ci_cleanup.py <lbx-binary> [--image lmv-ci-e2e ...]
"""

from __future__ import annotations

import argparse
import json
import subprocess

TEST_IMAGES = ("lmv-ci-", "lmv-image-probe")
ENDED = ("TERMINATED", "TERMINATING")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("lbx")
    parser.add_argument("--image", action="append", help="an image to delete; repeatable. Default: lmv-ci-e2e")
    a = parser.parse_args()

    def lbx(*args: str) -> subprocess.CompletedProcess:
        return subprocess.run([a.lbx, *args], capture_output=True, text=True, timeout=300)

    problems = 0
    listed = lbx("--json", "list")
    if listed.returncode != 0:
        print(f"cannot list VMs: {listed.stderr.strip()}")
        return 1
    for line in listed.stdout.splitlines():
        if not line.strip():
            continue
        vm = json.loads(line)
        image = vm.get("imageArn", "").rsplit(":", 1)[-1]
        if not image.startswith(TEST_IMAGES) or vm.get("state") in ENDED:
            continue
        r = lbx("terminate", vm["microvmId"])
        print(f"terminate {vm['microvmId']} ({image}, {vm.get('state')}): {'ok' if r.returncode == 0 else r.stderr.strip()}")
        problems += r.returncode != 0

    for image in a.image or ["lmv-ci-e2e"]:
        r = lbx("image", "delete", image, "--yes")
        print(f"delete {image}: {(r.stderr or r.stdout).strip() or 'ok'}")
        if r.returncode != 0 and "no MicroVM image named" not in r.stderr:
            problems += 1
    return 1 if problems else 0


if __name__ == "__main__":
    raise SystemExit(main())
