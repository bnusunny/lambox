/** Error mapping, the control plane's remaining paths, and platform token handling. */

import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import net from "node:net";
import { test } from "node:test";

import { Daemon, HttpError, InvalidError, LamboxError, Microvms, ProtocolMismatch, TransportError } from "../src/index.js";
import { ApiError, AwsError, fromAws, fromHttp } from "../src/errors.js";

const HEALTHY = '{"proto":1,"daemon":"0.0.1","state":"ready"}';
const WAITING = '{"proto":1,"daemon":"0.0.1","state":"waiting"}';
const WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

// ------------------------------------------------------------------------- errors

test("AWS failures map to AwsError and LamboxErrors pass through", () => {
  const named = new Error("slow down");
  named.name = "ThrottlingException";
  const e = fromAws(named);
  assert.ok(e instanceof AwsError && e.code === "ThrottlingException" && e.message.includes("slow down"));
  const mine = new InvalidError("x");
  assert.equal(fromAws(mine), mine);
  const odd = fromAws("plain string");
  assert.ok(odd instanceof AwsError && odd.code === "Error" && odd.message.includes("plain string"));
});

test("HTTP errors know what is retryable and bodies are told apart", () => {
  assert.equal(new HttpError(429, "x").retryable, true);
  assert.equal(new HttpError(503, "x").retryable, true);
  assert.equal(new HttpError(500, "x").retryable, false);
  assert.equal(new TransportError("x").retryable, true);
  assert.ok(fromHttp(502, "<html>") instanceof HttpError);
  const e = fromHttp(503, '{"code":"E_NOT_READY","message":"m","retryable":true}');
  assert.ok(e instanceof ApiError && e.retryable && e.status === 503);
});

test("a protocol mismatch names the older side", () => {
  const old = new ProtocolMismatch(0, [1, 1]);
  assert.equal(old.olderSide, "the lambox-init image");
  assert.match(old.message, /Update the lambox-init image/);
  const newer = new ProtocolMismatch(5, [1, 2]);
  assert.equal(newer.olderSide, "this SDK");
  assert.match(newer.message, /1-2/);
  assert.ok(newer instanceof LamboxError);
});

// ------------------------------------------------------------------------- control plane

const ARN = "arn:aws:lambda:us-west-2:1:microvm-image:img";

class Stub {
  readonly calls: string[] = [];
  state = "RUNNING";
  constructor(private readonly runResult: Record<string, string> = { microvmId: "microvm-1", endpoint: "127.0.0.1:1" }) {}
  async send(command: object): Promise<unknown> {
    const name = command.constructor.name;
    this.calls.push(name);
    switch (name) {
      case "ListMicrovmImagesCommand":
        return { items: [{ name: "img", imageArn: ARN }] };
      case "RunMicrovmCommand":
        return this.runResult;
      case "GetMicrovmCommand":
        return { microvmId: "microvm-1", state: this.state, endpoint: "127.0.0.1:1" };
      case "ListMicrovmsCommand": {
        const input = (command as { input: { nextToken?: string } }).input;
        return input.nextToken
          ? { items: [{ microvmId: "b", state: "SUSPENDED" }] }
          : { items: [{ microvmId: "a", state: "RUNNING" }], nextToken: "n" };
      }
      case "CreateMicrovmAuthTokenCommand":
        return { authToken: { "X-aws-proxy-auth": "tok" } };
      case "SuspendMicrovmCommand":
      case "ResumeMicrovmCommand":
        return {};
      default:
        throw new Error(`unexpected ${name}`);
    }
  }
}

test("list pages through results and suspend and resume send their commands", async () => {
  const stub = new Stub();
  const vms = new Microvms({ client: stub, region: "us-west-2" });
  assert.deepEqual((await vms.list()).map((i) => i.microvmId), ["a", "b"]);
  await vms.suspend("a");
  await vms.resume("a");
  assert.deepEqual(stub.calls.slice(-2), ["SuspendMicrovmCommand", "ResumeMicrovmCommand"]);
  assert.equal(await vms.region(), "us-west-2");
});

test("the region comes from the client when none is given", async () => {
  const fromFn = new Microvms({ client: Object.assign(new Stub(), { config: { region: async () => "eu-west-1" } }) });
  assert.equal(await fromFn.region(), "eu-west-1");
  const fromString = new Microvms({ client: Object.assign(new Stub(), { config: { region: "ap-south-1" } }) });
  assert.equal(await fromString.region(), "ap-south-1");
  const none = new Microvms({ client: new Stub() });
  await assert.rejects(none.region(), InvalidError);
});

test("without a client one is built from the region and profile", async () => {
  const vms = new Microvms({ region: "us-west-2", profile: "nobody" });
  assert.equal(await vms.region(), "us-west-2");
  const bare = new Microvms({ region: "us-east-1" });
  assert.equal(await bare.region(), "us-east-1");
});

test("a run answer without an id or endpoint is refused", async () => {
  const vms = new Microvms({ client: new Stub({}), region: "us-west-2" });
  await assert.rejects(vms.run("img", { wait: false }), /returned no microvmId or endpoint/);
});

test("run waits for the VM and then for its daemon", async () => {
  const vms = new Microvms({ client: new Stub(), region: "us-west-2" });
  // The endpoint refuses connections, so the daemon never reports ready.
  await assert.rejects(vms.run("img", { timeoutMs: 700 }), (e: unknown) => e instanceof InvalidError && /did not report ready/.test(e.message));
});

// ------------------------------------------------------------------------- platform auth

type Step = (sock: net.Socket, request: string) => void;

const answer =
  (status: number, body = ""): Step =>
  (sock) => {
    sock.end(
      `HTTP/1.1 ${status} X\r\ncontent-type: application/json\r\ncontent-length: ${Buffer.byteLength(body)}\r\nconnection: close\r\n\r\n${body}`,
    );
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
  setTimeout(() => sock.destroy(), 1000).unref();
};

async function scripted(steps: Step[]): Promise<{ base: string; requests: string[]; close: () => void }> {
  const requests: string[] = [];
  let n = 0;
  const server = net.createServer((sock) => {
    let request = "";
    let handled = false;
    sock.on("data", (chunk) => {
      request += chunk.toString("latin1");
      if (!handled && request.includes("\r\n\r\n")) {
        handled = true;
        requests.push(request);
        const step = steps[n++];
        if (step) step(sock, request);
      }
    });
    sock.on("error", () => {});
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as net.AddressInfo;
  return { base: `http://127.0.0.1:${port}`, requests, close: () => server.close() };
}

class TokenStub {
  calls = 0;
  constructor(private readonly result: unknown = { authToken: { "X-aws-proxy-auth": "tok" } }) {}
  async send(): Promise<unknown> {
    this.calls += 1;
    if (this.result instanceof Error) throw this.result;
    return this.result;
  }
}

/** A platform daemon whose requests go to `base` over plain HTTP (the real one is https). */
function platformAt(client: TokenStub, base: string): Daemon {
  const d = Daemon.platform(client, "microvm-1", "vm.example");
  assert.equal(d.baseUrl, "https://vm.example");
  Object.assign(d, { baseUrl: base });
  return d;
}

test("platform requests carry the token, which is minted once and reused", async () => {
  const s = await scripted([answer(200, HEALTHY), answer(200, HEALTHY)]);
  try {
    const client = new TokenStub();
    const d = platformAt(client, s.base);
    await d.health();
    await d.health();
    assert.equal(client.calls, 1);
    assert.match(s.requests[0] ?? "", /x-aws-proxy-auth: tok/i);
    assert.match(s.requests[0] ?? "", /x-aws-proxy-port: 9100/i);
  } finally {
    s.close();
  }
});

test("a 403 gets one fresh token", async () => {
  const s = await scripted([answer(403, "expired"), answer(200, HEALTHY)]);
  try {
    const client = new TokenStub();
    assert.equal((await platformAt(client, s.base).health()).daemon, "0.0.1");
    assert.equal(client.calls, 2);
  } finally {
    s.close();
  }
});

test("a WebSocket 403 gets one fresh token and then fails", async () => {
  const s = await scripted([answer(403, "no"), answer(403, "no")]);
  try {
    const client = new TokenStub();
    await assert.rejects(platformAt(client, s.base).tcpOpen(1), (e: unknown) => e instanceof HttpError && e.status === 403);
    assert.equal(client.calls, 2);
  } finally {
    s.close();
  }
});

test("a WebSocket 403 is recovered with a fresh token", async () => {
  const s = await scripted([answer(403, "no"), upgrade]);
  try {
    const client = new TokenStub();
    assert.ok(await platformAt(client, s.base).tcpOpen(1));
    assert.equal(client.calls, 2);
    assert.match(s.requests[1] ?? "", /lambda-microvms\.authentication\.tok/);
  } finally {
    s.close();
  }
});

test("token failures are typed", async () => {
  const s = await scripted([]);
  try {
    await assert.rejects(platformAt(new TokenStub({ authToken: {} }), s.base).health(), /no X-aws-proxy-auth/);
    const denied = Object.assign(new Error("no"), { name: "AccessDeniedException" });
    await assert.rejects(platformAt(new TokenStub(denied), s.base).health(), (e: unknown) => e instanceof AwsError);
  } finally {
    s.close();
  }
});

// ------------------------------------------------------------------------- health

test("health rejects an unknown protocol", async () => {
  const s = await scripted([answer(200, '{"proto":99,"daemon":"0.0.1","state":"ready"}')]);
  try {
    await assert.rejects(Daemon.direct(s.base).health(), ProtocolMismatch);
  } finally {
    s.close();
  }
});

test("waitReady stops on a fatal answer and times out otherwise", async () => {
  const fatal = await scripted([answer(404, "gone")]);
  try {
    await assert.rejects(Daemon.direct(fatal.base).waitReady(5000), (e: unknown) => e instanceof HttpError && e.status === 404);
  } finally {
    fatal.close();
  }
  const waiting = await scripted([answer(200, WAITING), answer(200, WAITING)]);
  try {
    await assert.rejects(Daemon.direct(waiting.base).waitReady(0), /did not report ready/);
  } finally {
    waiting.close();
  }
});
