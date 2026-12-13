// The Node.js SDK (sdks/node) end to end against a real MicroVM. Costs money: one 512 MiB VM
// for a few minutes. The image must run lambox-init with lambox-probe as the app on 9101, like the
// images from image/probe/build-init.sh. Build the SDK first (cd sdks/node && npm run build).
//
//     node tools/e2e/node_sdk_e2e.mjs <image> [--region R] [--profile P]
//
// Prints one line per check and exits with the number of failures. The VM is terminated at the end.

import { randomBytes } from "node:crypto";
import net from "node:net";
import { Readable } from "node:stream";
import { parseArgs } from "node:util";

import { ApiError, Microvms, types } from "../../sdks/node/dist/src/index.js";

let failures = 0;
function check(name, ok, detail = "") {
  console.log(`${ok ? "PASS" : "FAIL"}  ${name}${!ok && detail ? "  " + detail : ""}`);
  if (!ok) failures += 1;
}

function ustar(name, data) {
  const h = Buffer.alloc(512);
  h.write(name, 0, 100);
  h.write("0000644\0", 100);
  h.write("0000000\0", 108);
  h.write("0000000\0", 116);
  h.write(data.length.toString(8).padStart(11, "0") + "\0", 124);
  h.write("00000000000\0", 136);
  h.write("        ", 148);
  h.write("0", 156);
  h.write("ustar\0" + "00", 257);
  let sum = 0;
  for (const b of h) sum += b;
  h.write(sum.toString(8).padStart(6, "0") + "\0 ", 148);
  return Buffer.concat([h, data, Buffer.alloc((512 - (data.length % 512)) % 512), Buffer.alloc(1024)]);
}

function httpGet(port, path) {
  return new Promise((resolve) => {
    const c = net.connect(port, "127.0.0.1", () => c.write(`GET ${path} HTTP/1.0\r\nHost: localhost\r\n\r\n`));
    const parts = [];
    c.on("data", (b) => parts.push(b));
    // A reply without a whole header, or a reset (the forward's tunnel failed), resolves as
    // what was received, for the check.
    c.on("end", () => {
      const text = Buffer.concat(parts).toString();
      const at = text.indexOf("\r\n\r\n");
      resolve(at < 0 ? `<no header end in ${JSON.stringify(text)}>` : text.slice(at + 4));
    });
    c.on("error", (e) => resolve(`<${e.code ?? e.message} after ${JSON.stringify(Buffer.concat(parts).toString())}>`));
  });
}

async function collect(iterable) {
  const parts = [];
  for await (const c of iterable) parts.push(Buffer.from(c));
  return Buffer.concat(parts);
}

const { positionals, values } = parseArgs({ allowPositionals: true, options: { region: { type: "string" }, profile: { type: "string" } } });
const image = positionals[0];
if (!image) {
  console.error("usage: node tools/e2e/node_sdk_e2e.mjs <image> [--region R] [--profile P]");
  process.exit(2);
}
const vms = new Microvms({ region: values.region, profile: values.profile });

const t0 = Date.now();
const vm = await vms.run(image, { appPayload: "tenant-node", maxIdleSeconds: 600 });
console.log(`run: ${vm.microvmId} ready in ${((Date.now() - t0) / 1000).toFixed(1)} s`);
try {
  const d = await vms.daemon(vm.microvmId);
  const health = await d.health();
  check("health reports ready with exec, fs, tcp", health.state === types.DaemonState.READY && ["exec", "fs", "tcp"].every((f) => health.features.includes(f)));

  let r = await d.run(["uname", "-m"]);
  check("run prints the guest architecture", r.stdout.toString().trim() === "aarch64", r.stdout.toString());
  r = await d.run(["/bin/sh", "-c", "echo to-stderr >&2; exit 7"]);
  check("run returns the remote status and stderr", r.exitCode === 7 && r.stderr.toString() === "to-stderr\n", JSON.stringify([r.exitCode, r.stderr.toString()]));
  check("stdin reaches the command", (await d.run(["cat"], { stdin: Buffer.from("piped from node") })).stdout.toString() === "piped from node");
  check("a timeout is status 124", (await d.run(["sleep", "30"], { timeout: 1 })).exitCode === 124);

  const t1 = Date.now();
  // Each run's finish time, so a slow round shows whether one run stalled or all were slow.
  const done = [];
  const many = await Promise.all(
    [...Array(10).keys()].map((i) =>
      d.run(["/bin/sh", "-c", `sleep 2; echo ${i}`]).then((x) => {
        done[i] = ((Date.now() - t1) / 1000).toFixed(1);
        return x;
      }),
    ),
  );
  const elapsed = (Date.now() - t1) / 1000;
  // All ten complete with the right output, and at least six within 8 s (run one after another,
  // only four would). A slower one is the platform's request limit plus the SDK's retries (10 s per
  // WebSocket open attempt, 60 s in all), so the bound is that window; the times are always printed.
  console.log(`      ten commands: max ${elapsed.toFixed(1)} s, each: ${done.join(" ")}`);
  const sorted = done.map(Number).sort((a, b) => a - b);
  check("10 two-second commands run at once", many.every((x, i) => x.stdout.toString() === `${i}\n`) && sorted[5] < 8 && elapsed < 60, `${elapsed.toFixed(1)} s, each: ${done.join(" ")}`);

  const data = randomBytes(1024 * 1024);
  await d.upload("/workspace/blob.bin", data, { mode: 0o600, mkdirs: true });
  const st = await d.stat("/workspace/blob.bin");
  check("upload then stat", st.size === data.length && st.mode === "0600", JSON.stringify(st));
  const { length, body } = await d.download("/workspace/blob.bin");
  check("download is identical", length === data.length && (await collect(body)).equals(data));
  await d.upload("/workspace/streamed.bin", Readable.from([data.subarray(0, 300_000), data.subarray(300_000)]));
  check("a streamed (chunked) upload through the endpoint is identical", (await d.readFile("/workspace/streamed.bin")).equals(data));
  await d.tarUpload("/workspace/proj", ustar("src/main.py", Buffer.from("print('hi')\n")), { mkdirs: true });
  const back = await collect(d.tarDownload("/workspace/proj"));
  check("tar up and back down", back.includes(Buffer.from("src/main.py")) && back.includes(Buffer.from("print('hi')")));
  try {
    await d.readFile("/workspace/missing");
    check("a missing file is E_FS_NOT_FOUND", false);
  } catch (e) {
    check("a missing file is E_FS_NOT_FOUND", e instanceof ApiError && e.code === types.ErrorCode.E_FS_NOT_FOUND, String(e));
  }

  const fwd = await d.forward(9101);
  try {
    const bodies = await Promise.all([...Array(5)].map(() => httpGet(fwd.port, "/healthz")));
    check("forward carries 5 connections at once to the app", bodies.every((b) => b === "ok"), `${JSON.stringify(bodies)} errors=${JSON.stringify(fwd.errors)}`);
    check("forward listens on loopback only", fwd.address === "127.0.0.1");
    check("forward recorded no errors", fwd.errors.length === 0, JSON.stringify(fwd.errors));
  } finally {
    await fwd.close();
  }

  // A command that runs across suspend and resume: its output arrives complete.
  await d.execStart({ id: "node-long", argv: ["/bin/sh", "-c", "i=1; while [ $i -le 20 ]; do echo $i; i=$((i+1)); sleep 1; done"] });
  const cycle = (async () => {
    await new Promise((resolve) => setTimeout(resolve, 5000));
    await vms.suspend(vm.microvmId);
    await vms.wait(vm.microvmId, ["SUSPENDED"]);
    await vms.resume(vm.microvmId);
    await vms.wait(vm.microvmId, ["RUNNING"]);
  })();
  const follower = d.execFollow("node-long");
  let out = "";
  for await (const e of follower) if (e.type === "stdout") out += e.data.toString();
  await cycle;
  const expected = [...Array(20).keys()].map((i) => `${i + 1}\n`).join("");
  check("a command's output survives suspend and resume", out === expected, JSON.stringify(out));
  check("and the follower reconnected", follower.reconnects >= 1, `reconnects=${follower.reconnects}`);
} finally {
  await vms.terminate(vm.microvmId);
}
const info = await vms.wait(vm.microvmId, ["TERMINATED", "TERMINATING"], 120_000);
check("terminate", ["TERMINATED", "TERMINATING"].includes(info.state));
console.log(`failures: ${failures}`);
process.exit(failures);
