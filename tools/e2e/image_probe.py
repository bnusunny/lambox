"""`lbx image` against the real platform (`docs/design/IMAGES.md` §10), driving the CLI.

Builds `lmv-image-probe` twice (versions 1 and 2), starts each version, builds a broken image
that must fail with its reason, retires and restores a version (and records what an INACTIVE
version does to `RunMicrovm`), deletes a version, then both images.

Needs: the probe build role (image/probe/iam/create-build-role.sh), which may read the
artifact bucket's `probe/` prefix, and a static aarch64 lambox-init
(`cargo zigbuild --release -p lambox-init --target aarch64-unknown-linux-musl`).
Costs money: three image builds (about 2 minutes each) and three short VMs.

    sdks/python/.venv/bin/python tools/e2e/image_probe.py --region us-west-2 --profile harold
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LAMBOX = str(ROOT / "target" / "debug" / "lbx")
LAMBOX_INIT = str(ROOT / "target" / "aarch64-unknown-linux-musl" / "release" / "lambox-init")
ACCOUNT = "048972532408"
GOOD = "lmv-image-probe"
BAD = "lmv-image-probe-bad"

failures = 0


def check(name: str, ok: bool, detail: str = "") -> None:
    global failures
    print(f"{'PASS' if ok else 'FAIL'}  {name}{('  ' + detail[-600:]) if detail and not ok else ''}", flush=True)
    failures += 0 if ok else 1


def records(r: subprocess.CompletedProcess) -> list[dict]:
    """The JSON lines of a `--json` command, without its error record: a failed list reads as
    an empty one, and the check that wanted items fails."""
    out = [json.loads(l) for l in r.stdout.splitlines() if l.strip()]
    return [o for o in out if o.get("event") != "error"]


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--region", default="us-west-2")
    parser.add_argument("--profile")
    a = parser.parse_args()
    base = [LAMBOX, "--region", a.region] + (["--profile", a.profile] if a.profile else [])
    env = {
        **os.environ,
        "LAMBOX_BUILD_ROLE": f"arn:aws:iam::{ACCOUNT}:role/lmv-probe-build-role",
        "LAMBOX_IMAGE_BUCKET": f"lambox-probe-{ACCOUNT}-{a.region}",
        "LAMBOX_INIT_BIN": LAMBOX_INIT,
    }

    def lbx(*args: str, timeout: int = 1800, stdin: str | None = None) -> subprocess.CompletedProcess:
        return subprocess.run(base + list(args), capture_output=True, text=True, timeout=timeout, env=env, input=stdin)

    def build(directory: Path, name: str, *extra: str) -> tuple[subprocess.CompletedProcess, float]:
        t0 = time.monotonic()
        r = lbx("image", "build", str(directory), "--name", name, "--prefix", "probe/lmv-images", *extra)
        return r, time.monotonic() - t0

    def run_and_read(*run_args: str) -> str:
        r = lbx("run", GOOD, *run_args, timeout=600)
        if r.returncode != 0:
            return f"run failed: {r.stderr.strip()}"
        vm = r.stdout.strip().splitlines()[-1]
        try:
            out = lbx("exec", vm, "--", "/bin/cat", "/etc/lmv-image-probe", timeout=120).stdout.strip()
            version = lbx("get", vm, timeout=60).stdout.split()
            return f"{out} (image version {version[2].rsplit(':', 1)[-1] if len(version) > 2 else '?'})"
        finally:
            lbx("terminate", vm, timeout=60)

    # A previous run's images may still be deleting: wait until neither is listed, or DELETED.
    for _ in range(60):
        listed = records(lbx("--json", "image", "list"))
        left = [i for i in listed if i["name"] in (GOOD, BAD) and i["state"] != "DELETED"]
        if not left:
            break
        print(f"      waiting for {[(i['name'], i['state']) for i in left]}", flush=True)
        time.sleep(10)

    work = Path(tempfile.mkdtemp(prefix="lmv-image-probe-"))
    good = work / "good"
    try:
        r = lbx("image", "init", str(good))
        dockerfile = (good / "Dockerfile").read_text()
        check("init writes a Dockerfile with lambox-init as the entrypoint", r.returncode == 0 and "ENTRYPOINT" in dockerfile, r.stderr)
        check("and refuses to overwrite it", lbx("image", "init", str(good)).returncode != 0)
        (good / "Dockerfile").write_text(dockerfile + "\nCOPY marker /etc/lmv-image-probe\n")
        (good / "marker").write_text("v1\n")
        (good / ".dockerignore").write_text("*.log\n")
        (good / "noise.log").write_text("x" * 100000)

        r, secs = build(good, GOOD)
        print(f"      build v1 ({secs:.0f} s):\n" + "\n".join("        " + l for l in r.stderr.strip().splitlines()))
        check("build creates the image, version 1", r.returncode == 0 and "built lmv-image-probe version 1.0" in r.stderr, r.stderr)
        check("the .dockerignore'd file is left out (Dockerfile, .dockerignore, marker, lambox-init)",
              "packaged 4 files" in r.stderr, r.stderr)
        seen = run_and_read()
        print(f"      v1 VM: {seen}")
        check("a VM from it has the image's file", seen.startswith("v1"), seen)

        (good / "marker").write_text("v2\n")
        r, secs = build(good, GOOD)
        print(f"      build v2 ({secs:.0f} s): {r.stderr.strip().splitlines()[-1] if r.stderr else ''}")
        check("building again makes version 2", r.returncode == 0 and "version 2.0" in r.stderr and "building a new version" in r.stderr, r.stderr)
        # Right after a version builds, the platform can briefly still start the previous one:
        # try three times, 20 s apart, and show what each started.
        for attempt in range(3):
            seen = run_and_read()
            print(f"      default run, attempt {attempt + 1}: {seen}")
            if seen.startswith("v2"):
                break
            time.sleep(20)
        check("the default run starts version 2", seen.startswith("v2"), seen)
        check("run --image-version 1 starts version 1", run_and_read("--image-version", "1").startswith("v1"))

        r = lbx("--json", "image", "versions", GOOD)
        versions = records(r)
        print(f"      versions: {[(v['version'], v['state'], v['status']) for v in versions]}")
        check("versions lists both, oldest first", [v["version"] for v in versions] == ["1.0", "2.0"], r.stdout + r.stderr)
        r = lbx("image", "get", GOOD)
        print("      get: " + r.stdout.strip().replace("\n", " | "))
        check("get shows the latest version's two builds", r.stdout.count("version 2.0: build graviton") == 2, r.stdout)

        r = lbx("image", "retire", GOOD, "1")
        check("retire marks version 1 INACTIVE", r.returncode == 0, r.stderr)
        retired = run_and_read("--image-version", "1")
        print(f"      run of an INACTIVE version: {retired}")
        check("a VM cannot be started from an INACTIVE version, and lbx says it was retired",
              "version 1.0 is INACTIVE and cannot be started: it was retired" in retired, retired)
        check("restore marks it ACTIVE again", lbx("image", "restore", GOOD, "1").returncode == 0)

        bad = work / "bad"
        bad.mkdir()
        (bad / "Dockerfile").write_text('FROM public.ecr.aws/lambda/microvms:al2023-minimal\nCMD ["/bin/sh", "-c", "echo lmv-image-probe: exiting on purpose; exit 3"]\n')
        t_bad = time.time()
        r, secs = build(bad, BAD, "--no-lambox-init")
        print(f"      bad build ({secs:.0f} s):\n" + "\n".join("        " + l for l in r.stderr.strip().splitlines()[-12:]))
        check("a Dockerfile without lambox-init is warned about", "does not mention lambox-init" in r.stderr, r.stderr)
        check("its build fails with exit 1 and the platform's reason for each build",
              r.returncode == 1 and r.stderr.count("FAILED: MicroVM terminated during the ready lifecycle hook") == 2, r.stderr)
        check("and the image's own output from the build log", "exiting on purpose" in r.stderr, r.stderr)
        r = lbx("image", "logs", BAD, "--since", str(int((time.time() - t_bad) / 60) + 5))
        check("logs prints the image's own output", "exiting on purpose" in r.stdout, r.stdout[-500:] + r.stderr)

        r = lbx("image", "delete", GOOD, "--version", "1", stdin="n\n")
        check("delete asks first, and no means no", r.returncode == 1 and "not deleted" in r.stderr, r.stderr)
        r = lbx("image", "delete", GOOD, "--version", "1", "--yes")
        check("delete --version removes a version", r.returncode == 0, r.stderr)
        for _ in range(30):
            versions = [v["version"] for v in records(lbx("--json", "image", "versions", GOOD))]
            if versions == ["2.0"]:
                break
            time.sleep(10)
        check("and only version 2 is left", versions == ["2.0"], str(versions))
        r = lbx("image", "delete", GOOD, "--version", "2", "--yes")
        check("the last version cannot be deleted on its own", r.returncode != 0 and "last version" in r.stderr, r.stderr)
    finally:
        for name in (GOOD, BAD):
            r = lbx("image", "delete", name, "--yes", timeout=120)
            print(f"      delete {name}: {(r.stderr or r.stdout).strip()}")
    print(f"failures: {failures}")
    return failures


if __name__ == "__main__":
    raise SystemExit(main())
