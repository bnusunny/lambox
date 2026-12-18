# Node.js SDK

The `lambox` package for Node.js 22 or later is ESM, written in TypeScript, and ships its types. It has the same operations as the Python SDK:

- `Microvms`: the control plane (run, get, list, suspend, resume, terminate), over the AWS SDK for JavaScript v3.
- `Daemon`: the client for `lambox-init` in a VM: commands with output that follows reconnects, files and tar, and TCP port forwarding.

`vms.daemon(id, { keepalive: 30 })` asks for the daemon's health every 30 seconds until `d.close()`, so the platform does not suspend the VM for being idle. `daemon.forward(port)` opens one tunnel per local connection: after a suspend and resume, connections that were open are reset (`ECONNRESET`) and new ones work. See [Keep a VM from suspending](../guides/microvms.md#keep-a-vm-from-suspending).

The package is on npm as `lambox`:

```sh
npm install lambox
```

## Example

```js
import { Microvms } from "lambox";

const vms = new Microvms({ region: "us-west-2" });
const vm = await vms.run("my-image"); // resolves once the daemon is ready
try {
  const d = await vms.daemon(vm.microvmId);
  const results = await Promise.all([1, 2, 3].map((i) => d.run(["sh", "-c", `echo ${i}`])));
  console.log(results.map((r) => r.stdout.toString()));
  const fwd = await d.forward(8080); // 127.0.0.1:<fwd.port> here -> 8080 in the VM
  await fwd.close();
} finally {
  await vms.terminate(vm.microvmId);
}
```

## Commands

`run` starts a command and streams its output over one WebSocket when the daemon lists `exec-start-stream` in its health, so each command costs one request against the VM endpoint's request rate. With older daemons it uses three requests (start, stream, ack). `execRun(request)` does the same and returns the follower; call its `ack()` after the exit.

`homePut(spec)`, `homeGet()` and `homeFlush()` set up, read and flush a persistent home, the same as `lbx run --home`. See the [persistent home guide](../guides/persistent-home.md). A daemon serves them when its health lists `home`.

## Images and versions

`run` takes an image name or ARN. A name is looked up among the account's images, skipping deleted ones. `run(image, { imageVersion: "2" })` starts version `2.0` instead of the latest active one; an inactive version (a failed build, or one retired) is refused with the reason before anything starts. `imageVersions(image)` lists the versions oldest first. `executionRole` sets the IAM role the VM runs as, and `get(id).executionRoleArn` reports it.

## Types

`src/types.ts` is generated from `schema/` by `cargo xtask types`. Do not edit it by hand.
