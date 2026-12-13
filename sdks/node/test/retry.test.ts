/** Retries against a scripted server: the platform's 429, a stalled attempt, a signal whose
 * outcome is unknown, and WebSocket upgrades refused by the platform or by the daemon. */

import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import net from "node:net";
import { test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";

import { RETRY } from "../src/daemon.js";
import { ApiError, Daemon, HttpError, TransportError } from "../src/index.js";

const HEALTHY = '{"proto":1,"daemon":"0.0.1","state":"ready"}';
const WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

type Step = (sock: net.Socket, request: string) => void;

const answer =
  (status: number, body = ""): Step =>
  (sock) => {
    sock.end(
      `HTTP/1.1 ${status} X\r\ncontent-type: application/json\r\ncontent-length: ${Buffer.byteLength(body)}\r\nconnection: close\r\n\r\n${body}`,
    );
  };

const stall: Step = (sock) => {
  setTimeout(() => sock.destroy(), 5000).unref();
};

const upgrade: Step = (sock, request) => {
  const key = /sec-websocket-key:\s*(\S+)/i.exec(request)?.[1] ?? "";
  const accept = createHash("sha1").update(key + WS_GUID).digest("base64");
  const protocol = /sec-websocket-protocol:\s*([^,\r\n]+)/i.exec(request)?.[1];
  sock.write(
    `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n` +
      (protocol ? `Sec-WebSocket-Protocol: ${protocol.trim()}\r\n` : "") +
      "\r\n",
  );
  setTimeout(() => sock.destroy(), 2000).unref();
};

/** A loopback server that handles its n-th request with steps[n], and counts requests. It counts
 * requests, not connections: after an aborted attempt, fetch may open a connection and close it
 * unused. */
async function scripted(steps: Step[]): Promise<{ base: string; seen: () => number; close: () => void }> {
  let n = 0;
  const server = net.createServer((sock) => {
    let request = "";
    let handled = false;
    sock.on("data", (chunk) => {
      request += chunk.toString("latin1");
      if (!handled && request.includes("\r\n\r\n")) {
        handled = true;
        const step = steps[n++];
        if (step) step(sock, request);
      }
    });
    sock.on("error", () => {});
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as net.AddressInfo;
  return { base: `http://127.0.0.1:${port}`, seen: () => n, close: () => server.close() };
}

test("the platform's 429 is retried until the request succeeds", async () => {
  const s = await scripted([answer(429, "Rate limit exceeded"), answer(429, "Rate limit exceeded"), answer(200, HEALTHY)]);
  try {
    const health = await Daemon.direct(s.base).health();
    assert.equal(health.daemon, "0.0.1");
    assert.equal(s.seen(), 3);
  } finally {
    s.close();
  }
});

test("a 429 still refused after the retry window is returned", async () => {
  const s = await scripted([answer(429, "Rate limit exceeded"), answer(429, "Rate limit exceeded"), answer(429, "Rate limit exceeded")]);
  try {
    const d = Daemon.direct(s.base);
    d.retryForMs = 500;
    await assert.rejects(d.health(), (e: unknown) => e instanceof HttpError && e.status === 429);
  } finally {
    s.close();
  }
});

test("a stalled control request is tried again", async () => {
  const saved = RETRY.attemptTimeoutMs;
  RETRY.attemptTimeoutMs = 500;
  const s = await scripted([stall, answer(200, HEALTHY)]);
  try {
    const t0 = Date.now();
    await Daemon.direct(s.base).health();
    assert.equal(s.seen(), 2);
    assert.ok(Date.now() - t0 < 4000);
  } finally {
    RETRY.attemptTimeoutMs = saved;
    s.close();
  }
});

test("a signal whose outcome is unknown is not sent again", async () => {
  const saved = RETRY.attemptTimeoutMs;
  RETRY.attemptTimeoutMs = 500;
  const s = await scripted([stall, answer(200, "{}")]);
  try {
    await assert.rejects(Daemon.direct(s.base).execSignal("e1", "TERM"), TransportError);
    await sleep(300);
    assert.equal(s.seen(), 1);
  } finally {
    RETRY.attemptTimeoutMs = saved;
    s.close();
  }
});

test("a WebSocket refused with 429 is opened on the next attempt", async () => {
  const s = await scripted([answer(429, "Rate limit exceeded"), upgrade]);
  try {
    const tunnel = await Daemon.direct(s.base).tcpOpen(1);
    assert.ok(tunnel);
    assert.equal(s.seen(), 2);
  } finally {
    s.close();
  }
});

test("a port-denied answer to a WebSocket open is returned at once and is not retryable", async () => {
  const body = '{"code":"E_TCP_PORT_DENIED","message":"port 1 is not allowed","retryable":false}';
  const s = await scripted([answer(403, body), upgrade]);
  try {
    await assert.rejects(
      Daemon.direct(s.base).tcpOpen(1),
      (e: unknown) => e instanceof ApiError && e.code === "E_TCP_PORT_DENIED" && !e.retryable,
    );
    await sleep(300);
    assert.equal(s.seen(), 1);
  } finally {
    s.close();
  }
});

test("a daemon answer to a WebSocket open is returned at once", async () => {
  const body = '{"code":"E_TCP_CONNECT","message":"nothing listens on 1","retryable":true}';
  const s = await scripted([answer(502, body), upgrade]);
  try {
    await assert.rejects(Daemon.direct(s.base).tcpOpen(1), (e: unknown) => e instanceof ApiError && e.code === "E_TCP_CONNECT");
    await sleep(300);
    assert.equal(s.seen(), 1);
  } finally {
    s.close();
  }
});

const drop: Step = (sock) => {
  sock.destroy();
};

const garbage: Step = (sock) => {
  sock.write("\x00\x01 not http\r\n\r\n");
  setTimeout(() => sock.destroy(), 2000).unref();
};

for (const [name, first] of [["closes before answering", drop], ["answers with garbage", garbage], ["never answers", stall]] as const) {
  test(`a WebSocket open where the server ${name} is tried again`, async () => {
    const saved = RETRY.wsOpenTimeoutMs;
    RETRY.wsOpenTimeoutMs = 500;
    const s = await scripted([first, upgrade]);
    try {
      const t0 = Date.now();
      assert.ok(await Daemon.direct(s.base).tcpOpen(1));
      assert.equal(s.seen(), 2);
      assert.ok(Date.now() - t0 < 4000);
    } finally {
      RETRY.wsOpenTimeoutMs = saved;
      s.close();
    }
  });
}

test("a WebSocket open that keeps failing in the handshake is a retryable TransportError", async () => {
  const s = await scripted([drop, drop, drop, drop, drop, drop, drop, drop]);
  try {
    const d = Daemon.direct(s.base);
    d.retryForMs = 600;
    await assert.rejects(d.tcpOpen(1), (e: unknown) => e instanceof TransportError && e.retryable);
    assert.ok(s.seen() >= 2);
  } finally {
    s.close();
  }
});
