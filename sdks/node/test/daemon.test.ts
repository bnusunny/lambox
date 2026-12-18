/** The SDK's daemon client against a real lambox-init (see helpers.ts). */

import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { createReadStream, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import net from "node:net";
import path from "node:path";
import { after, before, beforeEach, describe, test } from "node:test";

import { ApiError, Daemon, TransportError, types } from "../src/index.js";
import { type DaemonProcess, binary, startDaemon, startVm } from "./helpers.js";

const skip = binary() === undefined ? "lambox-init is missing: run cargo build -p lambox-init" : false;

// ------------------------------------------------------------------ a minimal ustar codec

function header(name: string, size: number, type: "0" | "2" | "5", link = ""): Buffer {
  const h = Buffer.alloc(512);
  h.write(name, 0, 100);
  h.write(type === "5" ? "0000755\0" : "0000644\0", 100);
  h.write("0000000\0", 108);
  h.write("0000000\0", 116);
  h.write(size.toString(8).padStart(11, "0") + "\0", 124);
  h.write("00000000000\0", 136);
  h.write("        ", 148);
  h.write(type, 156);
  h.write(link, 157, 100);
  h.write("ustar\0" + "00", 257);
  let sum = 0;
  for (const b of h) sum += b;
  h.write(sum.toString(8).padStart(6, "0") + "\0 ", 148);
  return h;
}

function tar(entries: { name: string; data?: Buffer; link?: string }[]): Buffer {
  const parts: Buffer[] = [];
  for (const e of entries) {
    if (e.link !== undefined) {
      parts.push(header(e.name, 0, "2", e.link));
      continue;
    }
    const data = e.data ?? Buffer.alloc(0);
    parts.push(header(e.name, data.length, "0"), data, Buffer.alloc((512 - (data.length % 512)) % 512));
  }
  parts.push(Buffer.alloc(1024));
  return Buffer.concat(parts);
}

function tarNames(bytes: Buffer): string[] {
  const names: string[] = [];
  for (let off = 0; off + 512 <= bytes.length; ) {
    const block = bytes.subarray(off, off + 512);
    if (block.every((b) => b === 0)) break;
    const field = (start: number, len: number) => block.subarray(start, start + len).toString("utf8").replace(/\0.*$/s, "");
    const prefix = field(345, 155);
    const name = (prefix ? `${prefix}/` : "") + field(0, 100);
    const size = parseInt(field(124, 12).trim() || "0", 8);
    names.push(name.replace(/\/$/, ""));
    off += 512 + Math.ceil(size / 512) * 512;
  }
  return names;
}

async function collect(chunks: AsyncIterable<Uint8Array>): Promise<Buffer> {
  const parts: Buffer[] = [];
  for await (const c of chunks) parts.push(Buffer.from(c));
  return Buffer.concat(parts);
}

// ------------------------------------------------------------------ tests

describe("Daemon against lambox-init", { skip }, () => {
  let proc: DaemonProcess;
  let d: Daemon;

  before(async () => {
    proc = await startDaemon();
  });
  after(async () => {
    await proc?.stop();
  });

  test("waitReady waits for the run hook", async () => {
    const fresh = await startDaemon();
    try {
      const w = Daemon.direct(fresh.base);
      assert.equal((await w.health()).state, types.DaemonState.WAITING);
      w.retryForMs = 0;
      const started = Date.now();
      await assert.rejects(w.execList(), (e: unknown) => e instanceof ApiError && e.code === types.ErrorCode.E_NOT_READY && e.retryable);
      assert.ok(Date.now() - started < 2000, "retryForMs = 0 fails at once");
      w.retryForMs = 60_000;
      setTimeout(() => void startVm(fresh.base), 600);
      const t0 = Date.now();
      const health = await w.waitReady(10_000);
      assert.ok(Date.now() - t0 >= 500);
      assert.deepEqual(health.features, ["exec", "fs", "tcp", "exec-start-stream", "fs-manifest", "home"]);
    } finally {
      await fresh.stop();
    }
  });

  describe("with the VM started", () => {
    before(async () => {
      await startVm(proc.base);
      d = Daemon.direct(proc.base);
    });
    beforeEach(() => {
      d.retryForMs = 60_000;
    });

    test("run returns status and output, and acknowledges its exec", async () => {
      const seen: Buffer[] = [];
      const r = await d.run(["/bin/sh", "-c", "printf out; printf err >&2; exit 3"], { onStdout: async (b) => void seen.push(b) });
      assert.deepEqual([r.exitCode, r.stdout.toString(), r.stderr.toString()], [3, "out", "err"]);
      assert.equal(r.result.kind, types.ExecResultKind.EXITED);
      assert.equal(Buffer.concat(seen).toString(), "out");
      assert.deepEqual(await d.execList(), []);
    });

    test("stdin reaches the command and the environment is exact", async () => {
      const data = Buffer.alloc(200_000, "x");
      assert.ok((await d.run(["cat"], { stdin: data })).stdout.equals(data));
      const r = await d.run(["env"], { env: { ONLY: "this" } });
      assert.deepEqual(r.stdout.toString().trim().split("\n").sort(), [
        "ONLY=this",
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
      ]);
    });

    test("timeout, kill and signal statuses", async () => {
      assert.equal((await d.run(["sleep", "30"], { timeout: 1 })).exitCode, 124);
      await d.execStart({ id: "k", argv: ["sleep", "30"] });
      await d.execKill("k");
      let kind: string | undefined;
      for await (const e of d.execFollow("k")) if (e.type === "exit") kind = e.result.kind;
      assert.equal(kind, types.ExecResultKind.KILLED);
      assert.equal((await d.run(["/bin/sh", "-c", "kill -TERM $$"])).exitCode, 143);
    });

    test("commands run concurrently", async () => {
      const started = Date.now();
      const results = await Promise.all([...Array(8).keys()].map((i) => d.run(["/bin/sh", "-c", `sleep 1; echo ${i}`])));
      assert.deepEqual(results.map((r) => r.stdout.toString()), [...Array(8).keys()].map((i) => `${i}\n`));
      assert.ok(Date.now() - started < 4000, "the commands ran one after another");
    });

    test("a stream resumes from offsets, times out, and a retried start is the same exec", async () => {
      const request: types.ExecStartRequest = { id: "o", argv: ["/bin/sh", "-c", "printf abcdef; printf XYZ >&2"] };
      await d.execStart(request);
      assert.equal((await d.execStart(request)).id, "o");
      for await (const _ of d.execFollow("o")) {
        // drain
      }
      const stream = await d.execStream("o", { stdout: 3, stderr: 1 });
      const got = { stdout: "", stderr: "" };
      for (;;) {
        const e = await stream.next(10_000);
        if (e === null || e.type === "exit") break;
        if (e.type === "stdout" || e.type === "stderr") got[e.type] += e.data.toString();
      }
      stream.close();
      assert.deepEqual(got, { stdout: "def", stderr: "YZ" });
      await assert.rejects(d.execStart({ id: "o", argv: ["true"] }), (e: unknown) => e instanceof ApiError && e.code === types.ErrorCode.E_EXEC_CONFLICT);

      await d.execStart({ id: "quiet", argv: ["sleep", "30"] });
      const quiet = await d.execStream("quiet");
      await assert.rejects(quiet.next(200), { name: "TimeoutError" });
      await quiet.signal("TERM");
      let last;
      while ((last = await quiet.next(10_000)) !== null && last.type !== "exit") {
        // wait for the exit
      }
      assert.equal(last?.type === "exit" && last.result.kind, types.ExecResultKind.SIGNALED);
      quiet.close();
    });

    test("start failures are typed", async () => {
      await assert.rejects(d.execStart({ id: "x", argv: ["/no/such/program"] }), (e: unknown) => e instanceof ApiError && e.status === 400 && e.code === types.ErrorCode.E_EXEC_START);
      await assert.rejects(d.execGet("nope"), (e: unknown) => e instanceof ApiError && e.code === types.ErrorCode.E_EXEC_NOT_FOUND);
    });

    test("files round trip with mode, from bytes and from a stream", async () => {
      const data = randomBytes(700_000);
      const target = path.join(proc.scratch, "sub", "file.bin");
      assert.equal((await d.upload(target, data, { mode: 0o640, mkdirs: true })).size, data.length);
      assert.equal((await d.stat(target)).mode, "0640");
      const { length, body } = await d.download(target);
      assert.equal(length, data.length);
      assert.ok((await collect(body)).equals(data));
      assert.ok((await d.readFile(target)).equals(data));
      const src = path.join(proc.scratch, "src.bin");
      writeFileSync(src, data.subarray(0, 100_000));
      await d.upload(path.join(proc.scratch, "copy.bin"), createReadStream(src));
      assert.ok(readFileSync(path.join(proc.scratch, "copy.bin")).equals(data.subarray(0, 100_000)));
      assert.equal((await d.stat(path.join(proc.scratch, "missing"))).exists, false);
      await assert.rejects(d.readFile(path.join(proc.scratch, "missing")), (e: unknown) => e instanceof ApiError && e.code === types.ErrorCode.E_FS_NOT_FOUND);
    });

    test("tar up and down, and an escaping member is refused", async () => {
      const dest = path.join(proc.scratch, "dest");
      const archive = tar([{ name: "proj/a.txt", data: Buffer.from("alpha") }, { name: "proj/link", link: "a.txt" }]);
      const result = await d.tarUpload(dest, archive, { mkdirs: true });
      assert.deepEqual([result.members, result.bytes], [2, 5]);
      const back = await collect(d.tarDownload(dest));
      assert.deepEqual(tarNames(back).sort(), ["proj", "proj/a.txt", "proj/link"]);
      const evil = tar([{ name: "../escaped", data: Buffer.from("x") }]);
      await assert.rejects(d.tarUpload(dest, evil), (e: unknown) => e instanceof ApiError && e.code === types.ErrorCode.E_FS_INVALID);
      assert.equal(existsSync(path.join(proc.scratch, "escaped")), false);
    });

    test("a manifest lists a tree and a remove stays beneath its directory", async () => {
      const root = path.join(proc.scratch, "mtree");
      mkdirSync(path.join(root, "a"), { recursive: true });
      writeFileSync(path.join(root, "a", "f"), "abc");
      writeFileSync(path.join(root, "g"), "x");
      const plain = await d.fsManifest(root);
      assert.deepEqual(plain.entries.map((e) => e.path), ["a", "a/f", "g"]);
      assert.ok(plain.entries.every((e) => e.sha256 === undefined || e.sha256 === null));
      const hashed = await d.fsManifest(root, { hashes: true });
      assert.equal(hashed.entries[1]?.sha256, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
      assert.equal((await d.fsManifest(path.join(root, "none"))).exists, false);
      assert.equal((await d.fsRemove(root, ["a", "none"])).removed, 1);
      assert.equal(existsSync(path.join(root, "a")), false);
      await assert.rejects(d.fsRemove(root, ["../x"]), (e: unknown) => e instanceof ApiError && e.code === types.ErrorCode.E_FS_INVALID);
    });

    test("a port forward carries connections both ways, on loopback only", async () => {
      const upper = net.createServer({ allowHalfOpen: true }, (conn) => {
        const parts: Buffer[] = [];
        conn.on("data", (c: Buffer) => parts.push(c));
        conn.on("end", () => conn.end(Buffer.concat(parts).toString().toUpperCase()));
      });
      await new Promise<void>((resolve) => upper.listen(0, "127.0.0.1", () => resolve()));
      const remote = (upper.address() as net.AddressInfo).port;
      const fwd = await d.forward(remote);
      try {
        assert.equal(fwd.address, "127.0.0.1");
        const one = (i: number) =>
          new Promise<string>((resolve, reject) => {
            const c = net.connect(fwd.port, "127.0.0.1", () => c.end(`tunnel ${i} `.repeat(1000)));
            const parts: Buffer[] = [];
            c.on("data", (b: Buffer) => parts.push(b));
            c.on("end", () => resolve(Buffer.concat(parts).toString()));
            c.on("error", reject);
          });
        const got = await Promise.all([0, 1, 2, 3].map(one));
        assert.deepEqual(got, [0, 1, 2, 3].map((i) => `TUNNEL ${i} `.repeat(1000)));
        assert.deepEqual(fwd.errors, []);
      } finally {
        await fwd.close();
        upper.close();
      }
      await assert.rejects(d.tcpOpen(1), (e: unknown) => e instanceof ApiError && e.code === types.ErrorCode.E_TCP_CONNECT && e.retryable);
    });

    test("a port forward resets the local connection when the guest side fails", async () => {
      // A reply cut short by a reset: a clean end would pass it off as the whole of it.
      const cut = net.createServer((conn) => {
        conn.write("HTTP/1.0 200 OK\r\n");
        setTimeout(() => conn.resetAndDestroy(), 200);
      });
      await new Promise<void>((resolve) => cut.listen(0, "127.0.0.1", () => resolve()));
      const fwd = await d.forward((cut.address() as net.AddressInfo).port);
      try {
        const ended = await new Promise<string>((resolve) => {
          const c = net.connect(fwd.port, "127.0.0.1", () => c.write("GET / HTTP/1.0\r\n\r\n"));
          c.on("data", () => {});
          c.on("end", () => resolve("end"));
          c.on("error", (e: NodeJS.ErrnoException) => resolve(e.code ?? e.message));
        });
        assert.equal(ended, "ECONNRESET");
        assert.ok(fwd.errors.some((e) => e.includes("guest connection failed")), fwd.errors.join("; "));
      } finally {
        await fwd.close();
        cut.close();
      }
    });

    test("the follower reconnects when its stream drops", async () => {
      await d.execStart({ id: "r", argv: ["/bin/sh", "-c", "for i in 1 2 3 4 5; do echo $i; sleep 0.2; done"] });
      const follower = d.execFollow("r");
      let out = "";
      let first = true;
      for await (const e of follower) {
        if (e.type !== "stdout") continue;
        out += e.data.toString();
        if (first) {
          // Drop the connection under the follower, as a suspend and resume does.
          (await follower.stream()).terminate();
          first = false;
        }
      }
      assert.equal(out, "1\n2\n3\n4\n5\n");
      assert.ok(follower.reconnects >= 1);
    });
  });
});

test("sessions fail closed on a daemon that cannot fence", { skip: skip || process.geteuid?.() === 0 }, async () => {
  const proc = await startDaemon();
  try {
    await startVm(proc.base);
    const d = Daemon.direct(proc.base);
    await assert.rejects(
      d.sessionPut("s-1", { user: "nobody" }),
      (e: unknown) => e instanceof ApiError && e.status === 501 && e.code === types.ErrorCode.E_SESSION_UNFENCED && !e.retryable,
    );
    assert.deepEqual(await d.sessionList(), []);
    await assert.rejects(d.run(["true"], { session: "s-1" }), (e: unknown) => e instanceof ApiError && e.code === types.ErrorCode.E_SESSION_NOT_FOUND);
    await assert.rejects(d.sessionDelete("s-1"), (e: unknown) => e instanceof ApiError && e.code === types.ErrorCode.E_SESSION_NOT_FOUND);
    assert.equal((await d.health()).features?.includes("sessions"), false);
  } finally {
    await proc.stop();
  }
});

test("a dead daemon is a retryable transport error", async () => {
  const server = net.createServer();
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", () => resolve()));
  const port = (server.address() as net.AddressInfo).port;
  await new Promise<void>((resolve) => server.close(() => resolve()));
  const d = Daemon.direct(`http://127.0.0.1:${port}`);
  d.retryForMs = 0;
  await assert.rejects(d.health(), (e: unknown) => e instanceof TransportError && e.retryable);
});

for (const serves of [true, false]) {
  describe(`run and execRun ${serves ? "on the start socket" : "on the three-request fallback"}`, { skip }, () => {
    let proc: DaemonProcess;
    let d: Daemon;

    before(async () => {
      proc = await startDaemon();
      await startVm(proc.base);
      d = Daemon.direct(proc.base);
      assert.equal(await d.servesExecStartStream(), true);
      d.startStreamFeature = serves;
    });
    after(async () => {
      await proc?.stop();
    });

    test("run returns status, output and stdin, and acknowledges its exec", async () => {
      const r = await d.run(["/bin/sh", "-c", "printf out; printf err >&2; exit 3"]);
      assert.deepEqual([r.exitCode, r.stdout.toString(), r.stderr.toString()], [3, "out", "err"]);
      const data = Buffer.alloc(200_000, "x");
      assert.ok((await d.run(["cat"], { stdin: data })).stdout.equals(data));
      assert.equal((await d.run(["sleep", "30"], { timeout: 1 })).exitCode, 124);
      assert.deepEqual(await d.execList(), []);
    });

    test("start errors are the same ApiError", async () => {
      const isStart = (e: unknown) => e instanceof ApiError && e.status === 400 && e.code === types.ErrorCode.E_EXEC_START;
      await assert.rejects(d.run(["/no/such/program"]), isStart);
      await assert.rejects(d.run(["/no/such/program"], { stdin: Buffer.from("input") }), isStart);
      await d.execStart({ id: "busy", argv: ["sleep", "5"] });
      await assert.rejects(
        (async () => {
          for await (const _ of await d.execRun({ id: "busy", argv: ["sleep", "6"] })) {
            // drain
          }
        })(),
        (e: unknown) => e instanceof ApiError && e.status === 409 && e.code === types.ErrorCode.E_EXEC_CONFLICT,
      );
      await d.execKill("busy");
    });

    test("ack releases the exec, which is kept until then", async () => {
      const follower = await d.execRun({ id: "acked", argv: ["true"] });
      let exit = false;
      for await (const e of follower) exit ||= e.type === "exit";
      assert.ok(exit);
      assert.equal((await d.execGet("acked")).state, types.ExecState.EXITED);
      await follower.ack();
      await assert.rejects(d.execGet("acked"), (e: unknown) => e instanceof ApiError && e.code === types.ErrorCode.E_EXEC_NOT_FOUND);
    });

    test("a stream dropped before any frame reconnects to the same exec", async () => {
      const follower = await d.execRun({ id: "dropped", argv: ["/bin/sh", "-c", "sleep 0.3; echo out"] });
      (await follower.stream()).terminate();
      let out = "";
      for await (const e of follower) if (e.type === "stdout") out += e.data.toString();
      assert.equal(out, "out\n");
      assert.equal(follower.reconnects, 1);
      await follower.ack();
    });
  });
}

test("a VM has no home until one is set up", { skip }, async () => {
  const proc = await startDaemon();
  try {
    await startVm(proc.base);
    const d = Daemon.direct(proc.base);
    await assert.rejects(d.homeGet(), (e: unknown) => e instanceof ApiError && e.status === 404 && e.code === types.ErrorCode.E_FS_NOT_FOUND);
    await assert.rejects(d.homeFlush(), (e: unknown) => e instanceof ApiError && e.code === types.ErrorCode.E_FS_NOT_FOUND);
    await assert.rejects(
      d.homePut({ fs: "not-a-file-system", home_id: "crew", path: "/srv/home", mode: types.HomeMode.OVERLAY }),
      (e: unknown) => e instanceof ApiError && e.status === 400 && e.code === types.ErrorCode.E_BAD_REQUEST,
    );
    assert.equal((await d.health()).features?.includes("home"), true);
  } finally {
    await proc.stop();
  }
});
