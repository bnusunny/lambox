# lambox (Node.js)

Node.js SDK for AWS Lambda MicroVMs. Documentation: <https://bnusunny.github.io/lambox/sdks/node.html>. Source: <https://github.com/bnusunny/lambox>.

```sh
npm install lambox
```

Node 22 or later, ESM, TypeScript types included. The same operations as the Python SDK:

- `Microvms`: the control plane (run, get, list, suspend, resume, terminate), over the AWS SDK's
  `LambdaMicrovmsClient`.
- `Daemon`: the client for the `lambox-init` daemon in a VM: commands with output that follows
  reconnects, files and tar, and TCP port forwarding.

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

The protocol types (`types`) are generated from `schema/` by `cargo xtask types`; never edit
`src/types.ts`. Tests: `cargo build -p lambox-init`, then `npm ci && npm test` here. They run against
a real `lambox-init`.
