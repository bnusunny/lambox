/** The keepalive (health requests that keep the platform's idle timer from running out) and a port
 * forward across the cut a suspend makes in every tunnel. */

import assert from "node:assert/strict";
import http from "node:http";
import net from "node:net";
import { test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";

import { Daemon, InvalidError, Microvms } from "../src/index.js";
import { binary, startDaemon, startVm } from "./helpers.js";

const skip = binary() === undefined ? "lambox-init is missing: run cargo build -p lambox-init" : false;

/** A stand-in daemon that counts health requests; the first `refuse` get a 404. */
async function counting(refuse = 0): Promise<{ base: string; count: () => number; stop: () => Promise<void> }> {
  let count = 0;
  const server = http.createServer((_req, res) => {
    count += 1;
    const ok = count > refuse;
    res.writeHead(ok ? 200 : 404, { "content-type": "application/json", connection: "close" });
    res.end(ok ? '{"proto":1,"daemon":"0","state":"ready"}' : "{}");
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", () => resolve()));
  const port = (server.address() as net.AddressInfo).port;
  return {
    base: `http://127.0.0.1:${port}`,
    count: () => count,
    stop: () => new Promise<void>((resolve) => server.close(() => resolve())),
  };
}

async function until(predicate: () => boolean, ms = 5000): Promise<boolean> {
  const deadline = Date.now() + ms;
  while (!predicate() && Date.now() < deadline) await sleep(10);
  return predicate();
}

test("the keepalive asks for health every interval and survives failures", async () => {
  const server = await counting(2);
  const d = Daemon.direct(server.base, 0.1);
  try {
    await sleep(50);
    assert.equal(server.count(), 0, "no request before the first interval");
    // Two refused requests, then healthy ones: the timer goes on after a failure.
    assert.ok(await until(() => server.count() >= 5), `${server.count()} requests`);
  } finally {
    d.close();
    await server.stop();
  }
});

test("close stops the keepalive and leaves the daemon usable", async () => {
  const server = await counting();
  const d = Daemon.direct(server.base, 0.05);
  try {
    assert.ok(await until(() => server.count() >= 2));
    d.close();
    await sleep(150);
    const stopped = server.count();
    await sleep(300);
    assert.equal(server.count(), stopped);
    assert.equal((await d.health()).state, "ready");
  } finally {
    d.close();
    await server.stop();
  }
});

test("the keepalive refuses an interval that is not positive", () => {
  for (const bad of [0, -1, Number.NaN]) {
    assert.throws(() => Daemon.direct("http://127.0.0.1:1", bad), (e: unknown) => e instanceof InvalidError && /above 0/.test(e.message));
  }
  assert.equal(Daemon.direct("http://127.0.0.1:1").keepalive, undefined);
});

test("Microvms.daemon passes the option on", async () => {
  const client = {
    async send() {
      return { microvmId: "a", state: "RUNNING", endpoint: "vm.example", startedAt: new Date(0) };
    },
  };
  const vms = new Microvms({ client, region: "us-west-2" });
  const d = await vms.daemon("a", { keepalive: 3600 });
  assert.equal(d.keepalive, 3600);
  d.close();
  assert.equal((await vms.daemon("a")).keepalive, undefined);
});

// ------------------------------------------------------------------------- forward across a cut

/** A TCP relay in front of a daemon that can cut every connection through it without a close
 * frame, as a suspend does to a tunnel. */
async function cutProxy(target: number): Promise<{ port: number; cut: () => void; stop: () => Promise<void> }> {
  const sockets = new Set<net.Socket>();
  const server = net.createServer((front) => {
    const back = net.connect(target, "127.0.0.1");
    for (const s of [front, back]) {
      sockets.add(s);
      s.on("close", () => sockets.delete(s));
      s.on("error", () => s.destroy());
    }
    front.pipe(back);
    back.pipe(front);
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", () => resolve()));
  return {
    port: (server.address() as net.AddressInfo).port,
    cut: () => sockets.forEach((s) => s.destroy()),
    stop: async () => {
      sockets.forEach((s) => s.destroy());
      await new Promise<void>((resolve) => server.close(() => resolve()));
    },
  };
}

function roundTrip(sock: net.Socket, text: string): Promise<string> {
  return new Promise((resolve, reject) => {
    let got = "";
    const onData = (b: Buffer): void => {
      got += b.toString();
      if (got.length >= text.length) {
        sock.off("data", onData);
        resolve(got);
      }
    };
    sock.on("data", onData);
    sock.once("error", (e: NodeJS.ErrnoException) => reject(e));
    sock.once("end", () => reject(new Error("clean end")));
    sock.write(text);
  });
}

test("a forward resets connections cut by a suspend and serves the next one", { skip }, async () => {
  const proc = await startDaemon();
  await startVm(proc.base);
  const proxy = await cutProxy(Number(new URL(proc.base).port));
  // The guest service: upper-cases each chunk it reads, on any number of connections.
  const service = net.createServer((conn) => {
    conn.on("data", (c: Buffer) => conn.write(c.toString().toUpperCase()));
    conn.on("error", () => undefined);
  });
  await new Promise<void>((resolve) => service.listen(0, "127.0.0.1", () => resolve()));
  const d = Daemon.direct(`http://127.0.0.1:${proxy.port}`);
  const fwd = await d.forward((service.address() as net.AddressInfo).port);
  try {
    const before = net.connect(fwd.port, "127.0.0.1");
    await new Promise<void>((resolve) => before.once("connect", () => resolve()));
    assert.equal(await roundTrip(before, "one"), "ONE");
    proxy.cut();
    // The connection in flight fails with a reset, not a clean end.
    const failed = await new Promise<string>((resolve) => {
      before.on("error", (e: NodeJS.ErrnoException) => resolve(e.code ?? e.message));
      before.on("end", () => resolve("end"));
      before.write("two");
    });
    assert.equal(failed, "ECONNRESET");
    // The same listener serves the next connection.
    const after = net.connect(fwd.port, "127.0.0.1");
    await new Promise<void>((resolve) => after.once("connect", () => resolve()));
    assert.equal(await roundTrip(after, "three"), "THREE");
    after.destroy();
    assert.ok(await until(() => fwd.errors.length === 1), fwd.errors.join("; "));
  } finally {
    await fwd.close();
    service.close();
    await proxy.stop();
    await proc.stop();
  }
});
