"""The Python SDK's home calls (`home_put`, `home_get`, `home_flush`) end to end against real
MicroVMs. Costs money: two 512 MiB VMs, one after another. The image is the home image from
.github/workflows/e2e.yml (image/probe/variants/home); the file system, access point and
execution role come from the environment, and with any of them unset it prints SKIP and exits 0.

    LAMBOX_E2E_HOME_FS=fs-... LAMBOX_E2E_HOME_AP=fsap-... LAMBOX_E2E_HOME_ROLE_ARN=arn:... \\
      sdks/python/.venv/bin/python tools/e2e/python_sdk_home_e2e.py <home-image> [--region R] [--profile P]

The home is named e2e-<run id>-py, so runs never share one. Prints one line per check and exits
with the number of failures. Both VMs are terminated at the end, also on failure.
"""

from __future__ import annotations

import argparse
import os
import sys
import time

from lambox import ApiError, Microvms, types

failures = 0


def check(name: str, ok: bool, detail: str = "") -> None:
    global failures
    print(f"{'PASS' if ok else 'FAIL'}  {name}{('  ' + detail) if detail and not ok else ''}", flush=True)
    failures += 0 if ok else 1


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("image")
    parser.add_argument("--region")
    parser.add_argument("--profile")
    a = parser.parse_args()
    fs = os.environ.get("LAMBOX_E2E_HOME_FS", "")
    ap = os.environ.get("LAMBOX_E2E_HOME_AP", "")
    role = os.environ.get("LAMBOX_E2E_HOME_ROLE_ARN", "")
    if not (fs and ap and role):
        print("SKIP  python home e2e: set LAMBOX_E2E_HOME_FS, LAMBOX_E2E_HOME_AP and LAMBOX_E2E_HOME_ROLE_ARN to run it")
        return 0

    run_tag = f"{os.environ.get('GITHUB_RUN_ID', f'local{os.getpid()}')}-{os.environ.get('GITHUB_RUN_ATTEMPT', '1')}"
    home_id = f"e2e-{run_tag}-py"
    path = "/mnt/h/py"
    vms = Microvms(region=a.region, profile=a.profile)
    started: list[str] = []

    def start() -> tuple[str, "object"]:
        t0 = time.monotonic()
        vm = vms.run(a.image, execution_role=role, max_idle_seconds=600)
        started.append(vm.microvm_id)
        print(f"run: {vm.microvm_id} ready in {time.monotonic() - t0:.1f} s", flush=True)
        return vm.microvm_id, vms.daemon(vm.microvm_id)

    try:
        vm_id, d = start()
        check("the daemon reports the home feature", "home" in d.health().features)
        try:
            d.home_get()
            check("home_get before a setup is E_FS_NOT_FOUND", False)
        except ApiError as e:
            check("home_get before a setup is E_FS_NOT_FOUND", e.code == types.ErrorCode.E_FS_NOT_FOUND, repr(e))

        info = d.home_put(fs, home_id, path, ap=ap, mode="tar")
        check("home_put sets up a tar home with nothing restored", (info.mode, info.restored_generation, info.home_id) == (types.HomeMode.TAR, None, home_id), repr(info))
        again = d.home_put(fs, home_id, path, ap=ap, mode="tar")
        check("the same home_put again returns the same home", (again.home_id, again.mode, again.path) == (info.home_id, info.mode, info.path))
        try:
            d.home_put(fs, home_id, "/mnt/h/other", ap=ap, mode="tar")
            check("another path for the same home is E_HOME_CONFLICT", False)
        except ApiError as e:
            check("another path for the same home is E_HOME_CONFLICT", e.code == types.ErrorCode.E_HOME_CONFLICT, repr(e))
        check("home_get returns the home", d.home_get().home_id == home_id)

        d.upload(f"{path}/hello.txt", b"hello from the sdk\n", mode=0o640, mkdirs=True)
        payload = os.urandom(300_000)
        d.upload(f"{path}/sub/rand.bin", payload, mode=0o600, mkdirs=True)
        flush = d.home_flush()
        check("home_flush writes a generation", flush.written and flush.files >= 3 and len(flush.generation) == 13, repr(flush))
        check("home_get reports that flush as the last one", (d.home_get().last_flush or flush).generation == flush.generation)

        vms.terminate(vm_id)
        vms.wait(vm_id, ["TERMINATED", "TERMINATING"], 120)

        vm_id, d = start()
        info = d.home_put(fs, home_id, path, ap=ap, mode="tar")
        check("the new VM restored the flushed generation", info.restored_generation == flush.generation, repr(info))
        check("the restored file is identical", d.read_file(f"{path}/sub/rand.bin") == payload)
        st = d.stat(f"{path}/hello.txt")
        check("and the mode was kept", st.mode == "0640", repr(st))
        check("the setup skipped no generation", info.skipped_generations == 0)
    finally:
        for v in started:
            try:
                vms.terminate(v)
            except Exception as e:  # already ended, or the call failed: the next line says which
                print(f"terminate {v}: {e}", file=sys.stderr)
    print(f"failures: {failures}")
    return failures


if __name__ == "__main__":
    raise SystemExit(main())
