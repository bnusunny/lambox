# Python SDK

The `lambox` package has the same operations as the Rust SDK, in two APIs:

- `lambox`: synchronous. `Microvms` for the control plane, `Daemon` for `lambox-init` in a VM.
- `lambox.aio`: asyncio. `AsyncMicrovms` and `AsyncDaemon`. Exec streams and TCP tunnels run on the event loop; the short calls (boto3, the daemon's HTTP requests) run in a worker thread through the sync client.

Requires Python 3.10 or later, `boto3>=1.43.35` (the first release with the Lambda MicroVMs model) and `websockets>=14.2`. The package is on PyPI as `lambox`:

```sh
pip install lambox
```

## Sync

```python
from lambox import Microvms

vms = Microvms(region="us-west-2")
vm = vms.run("my-image")                 # waits until the daemon is ready
try:
    d = vms.daemon(vm.microvm_id)
    r = d.run(["python3", "-c", "print(6 * 7)"])
    print(r.exit_code, r.stdout)
    with open("data.csv", "rb") as f:
        d.upload("/workspace/data.csv", f, mkdirs=True)
    with d.forward(5432) as fwd:         # 127.0.0.1:<fwd.port> here -> 5432 in the VM
        print("postgres is at port", fwd.port)
finally:
    vms.terminate(vm.microvm_id)
```

## asyncio

```python
import asyncio
from lambox.aio import AsyncMicrovms

async def main():
    vms = AsyncMicrovms(region="us-west-2")
    vm = await vms.run("my-image")
    try:
        d = await vms.daemon(vm.microvm_id)
        results = await asyncio.gather(*(d.run(["sh", "-c", f"echo {i}"]) for i in range(10)))
        print([r.stdout for r in results])
        async with d.forward(8080) as fwd:
            print("the VM's port 8080 is at 127.0.0.1:%d" % fwd.port)
    finally:
        await vms.terminate(vm.microvm_id)

asyncio.run(main())
```

Downloads and an exec's events are async iterators (`async for`).

## Commands

`run` starts a command and streams its output over one WebSocket when the daemon lists `exec-start-stream` in its health, so each command costs one request against the VM endpoint's request rate. With older daemons it uses three requests (start, stream, ack). `exec_run(request)` does the same and returns the follower; call its `ack()` after the exit.

`fs_manifest(dir, hashes=False)` lists what is under a directory and `fs_remove(dir, names)` removes names beneath it, confined to it (both on `AsyncDaemon` too). A daemon serves them when its health lists `fs-manifest` (`FEATURE_FS_MANIFEST`).

`home_put(fs, home_id, path, ...)`, `home_get()` and `home_flush()` (both APIs) set up, read and flush a persistent home, the same as `lbx run --home`. See the [persistent home guide](../guides/persistent-home.md). A daemon serves them when its health lists `home`.

## Keepalive and forwards

`vms.daemon(id, keepalive=30)` (the same on `AsyncMicrovms.daemon`) asks for the daemon's health every 30 seconds while the handle lives, so the platform does not suspend the VM for being idle; `d.close()` stops it. Use half the idle timeout or less. See [Keep a VM from suspending](../guides/microvms.md#keep-a-vm-from-suspending).

`forward` opens one tunnel per local connection. After the VM suspends and resumes, connections that were open are reset (`ConnectionResetError`) and new ones work, with no reopening.

## Images and versions

`run` takes an image name or ARN. A name is looked up among the account's images, skipping deleted ones. `run(..., image_version="2")` starts version `2.0` instead of the latest active one; an inactive version (a failed build, or one retired) is refused with the reason before anything starts. `image_versions(image)` lists the versions oldest first. `execution_role=ARN` sets the IAM role the VM runs as, and `get(id).execution_role_arn` reports it.

## Types

The protocol types in `lambox._types` are generated from `schema/` by `cargo xtask types`. Do not edit them by hand.
