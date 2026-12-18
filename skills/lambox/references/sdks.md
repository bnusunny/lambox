# SDKs

The same operations as `lbx`, in code: the control plane (`Microvms`: run, get, list, suspend, resume, terminate) and a client for the daemon in a VM (`Daemon`: commands, files, tar, TCP forwarding, persistent home). Prefer `lbx --json` for a one-off task; use an SDK when a program drives VMs.

| Language | Install | Page |
|---|---|---|
| Rust | `cargo add lambox` | https://lambox.awsguru.dev/docs/sdks/rust.html |
| Python (3.10 or later; sync and `lambox.aio`) | `pip install lambox` | https://lambox.awsguru.dev/docs/sdks/python.html |
| Node.js (22 or later, ESM, ships types) | `npm install lambox` | https://lambox.awsguru.dev/docs/sdks/node.html |

Python, from the SDK page:

```python
from lambox import Microvms

vms = Microvms(region="us-west-2")
vm = vms.run("my-image")                 # waits until the daemon is ready
try:
    d = vms.daemon(vm.microvm_id)
    r = d.run(["python3", "-c", "print(6 * 7)"])
    print(r.exit_code, r.stdout)
finally:
    vms.terminate(vm.microvm_id)         # always end the VM
```

The Rust crate's API and the SDKs' internals are not yet stable; the `lbx` commands and protocol major version 1 are. Errors carry the same `E_*` codes as `lbx`. Read the SDK page before relying on a method: https://lambox.awsguru.dev/docs/llms-full.txt has all pages in one file.
