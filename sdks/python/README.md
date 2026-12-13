# lambox

Python SDK for AWS Lambda MicroVMs. Documentation: <https://bnusunny.github.io/lambox/sdks/python.html>. Source: <https://github.com/bnusunny/lambox>.

```sh
pip install lambox
```

Python 3.10 or later. Two APIs with the same operations:

- `lambox`: sync. `Microvms` for the control plane, `Daemon` for the `lambox-init`
  daemon in a VM.
- `lambox.aio`: asyncio. `AsyncMicrovms` and `AsyncDaemon`. Exec streams and TCP
  tunnels run on the event loop with no thread each. The short calls (boto3, the daemon's
  HTTP requests) run in a worker thread through the sync client.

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
