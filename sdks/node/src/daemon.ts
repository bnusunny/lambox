/**
 * Client for the `lambox-init` daemon API in a MicroVM (docs/design/PROTOCOL-DRAFT.md).
 *
 * A `Daemon` reaches one VM's daemon, either through the platform endpoint (minting and
 * refreshing an auth token scoped to the daemon port with `CreateMicrovmAuthToken`) or directly
 * at a base URL (a local daemon in tests). The daemon has no token of its own: the platform
 * token, which IAM controls, is the only credential.
 */

import { randomBytes } from "node:crypto";
import net from "node:net";
import { setTimeout as sleep } from "node:timers/promises";
import { CreateMicrovmAuthTokenCommand } from "@aws-sdk/client-lambda-microvms";
import WebSocket from "ws";

import { ApiError, HttpError, InvalidError, LamboxError, ProtocolMismatch, TransportError, fromAws, fromHttp } from "./errors.js";
import * as t from "./types.js";

export const DAEMON_PORT = 9100;
export const PROTO_HEADER = "X-Lambox-Proto";
export const PROTO_VERSION = 1;
const SUPPORTED_PROTO: readonly [number, number] = [PROTO_VERSION, PROTO_VERSION];

const TOKEN_MINUTES = 30;
const TOKEN_MARGIN_MS = 5 * 60_000;
const STDIN_CHUNK = 64 * 1024;
/** One attempt of a control request (health, exec start, ack...). The daemon answers these at
 * once, so a longer attempt is stalled and is retried. Exported for tests. */
export const RETRY = {
  attemptTimeoutMs: 20_000,
  /** One attempt to open a WebSocket. The daemon answers an upgrade at once and the platform in
   * about 2 s even with ten opening together, so a longer wait is a lost attempt. */
  wsOpenTimeoutMs: 10_000,
};

/** The wait before the next attempt: `delay` plus up to `delay` again at random, so clients
 * refused together do not retry together. */
function backoff(delay: number): number {
  return delay + Math.random() * delay;
}

/** Retry a failed WebSocket open? The platform's answers (429, 502 to 504) and network failures,
 * yes. The daemon's own answer about the stream or tunnel (no such exec, nothing listening on
 * the port) goes back to the caller at once, retryable or not. */
function retryOpen(e: unknown): boolean {
  return e instanceof LamboxError && e.retryable && !(e instanceof ApiError);
}

/** What the SDK needs from an AWS SDK client: `send`. A `LambdaMicrovmsClient`, or a stub. */
export interface CommandSender {
  send(command: object): Promise<unknown>;
}

/** A request body: bytes, text, or a stream of bytes (sent chunked). */
export type Body = Uint8Array | string | AsyncIterable<Uint8Array>;

class PlatformAuth {
  private value: string | undefined;
  private expires = 0;
  private pending: Promise<string> | undefined;

  constructor(
    private readonly client: CommandSender,
    private readonly microvmId: string,
    private readonly port: number,
  ) {}

  token(fresh = false): Promise<string> {
    if (!fresh && this.value !== undefined && Date.now() < this.expires - TOKEN_MARGIN_MS) {
      return Promise.resolve(this.value);
    }
    this.pending ??= this.mint().finally(() => {
      this.pending = undefined;
    });
    return this.pending;
  }

  private async mint(): Promise<string> {
    let out: { authToken?: Record<string, string> };
    try {
      out = (await this.client.send(
        new CreateMicrovmAuthTokenCommand({
          microvmIdentifier: this.microvmId,
          expirationInMinutes: TOKEN_MINUTES,
          allowedPorts: [{ port: this.port }],
        }),
      )) as { authToken?: Record<string, string> };
    } catch (e) {
      throw fromAws(e);
    }
    const token = out.authToken?.["X-aws-proxy-auth"];
    if (!token) throw new InvalidError("CreateMicrovmAuthToken returned no X-aws-proxy-auth");
    this.value = token;
    this.expires = Date.now() + TOKEN_MINUTES * 60_000;
    return token;
  }
}

function quote(value: string): string {
  return encodeURIComponent(value).replace(/%2F/g, "/");
}

// ------------------------------------------------------------------------------- events

/** Bytes consumed so far on each output channel. */
export interface Offsets {
  stdout: number;
  stderr: number;
}

export type ExecEvent =
  | { type: "stdout"; data: Buffer }
  | { type: "stderr"; data: Buffer }
  /** Bytes [start, end) of `channel` (1 stdout, 2 stderr) were dropped by the daemon's ring. */
  | { type: "gap"; channel: number; start: number; end: number }
  | { type: "exit"; result: t.ExecResult };

/** What `Daemon.run` returns. */
export interface CommandResult {
  exitCode: number;
  stdout: Buffer;
  stderr: Buffer;
  result: t.ExecResult;
}

const SIGNALS: Record<string, number> = {
  HUP: 1, INT: 2, QUIT: 3, ILL: 4, TRAP: 5, ABRT: 6, BUS: 7, FPE: 8, KILL: 9, USR1: 10, SEGV: 11,
  USR2: 12, PIPE: 13, ALRM: 14, TERM: 15,
};

/** The status a shell reports: the code, 128 plus the signal, 124 for a timeout and 137 for a
 * kill by the daemon (protocol draft, section 6). */
export function exitStatus(result: t.ExecResult): number {
  if (result.kind === t.ExecResultKind.TIMEOUT) return 124;
  if (result.kind === t.ExecResultKind.KILLED) return 137;
  if (result.kind === t.ExecResultKind.SIGNALED) {
    const sig = result.signal ?? "";
    return 128 + (SIGNALS[sig] ?? (/^\d+$/.test(sig) ? Number(sig) : 1));
  }
  return result.code ?? 1;
}

function decodeFrame(data: Buffer, offsets: Offsets): ExecEvent | null {
  if (data.length === 0) return null;
  const channel = data[0];
  const payload = data.subarray(1);
  if (channel === 1) {
    offsets.stdout += payload.length;
    return { type: "stdout", data: Buffer.from(payload) };
  }
  if (channel === 2) {
    offsets.stderr += payload.length;
    return { type: "stderr", data: Buffer.from(payload) };
  }
  if (channel === 3) {
    const event = JSON.parse(payload.toString("utf8")) as Record<string, unknown>;
    if (event.event === "exit") return { type: "exit", result: t.ExecResult.decode(event.result) };
    if (event.event === "gap") {
      const gap = { type: "gap" as const, channel: Number(event.channel), start: Number(event.from), end: Number(event.to) };
      if (gap.channel === 1) offsets.stdout = gap.end;
      else if (gap.channel === 2) offsets.stderr = gap.end;
      return gap;
    }
    // A start socket whose start failed: the error `POST /v1/exec` would have thrown.
    if (event.event === "error") throw fromHttp(Number(event.status ?? 400), JSON.stringify(event.error));
  }
  return null;
}

/** The health feature of a daemon that starts and streams an exec on one socket. */
export const FEATURE_EXEC_START_STREAM = "exec-start-stream";
/** The health feature of a daemon that serves `fsManifest` and `fsRemove`. */
export const FEATURE_FS_MANIFEST = "fs-manifest";

function controlFrame(op: Record<string, unknown>): Buffer {
  return Buffer.concat([Buffer.from([5]), Buffer.from(JSON.stringify(op))]);
}

// ------------------------------------------------------------------------------- websockets

interface Frame {
  data: Buffer;
  binary: boolean;
}

function toBuffer(data: WebSocket.RawData): Buffer {
  if (Buffer.isBuffer(data)) return data;
  if (Array.isArray(data)) return Buffer.concat(data);
  return Buffer.from(data);
}

/** The frames of one WebSocket, read in order. Pauses the socket while the reader lags. */
class Inbox {
  private readonly frames: Frame[] = [];
  private wake: (() => void) | undefined;
  /** The close code and reason, once the socket closed. 1006 means no close frame arrived. */
  closed: { code: number; reason: string } | undefined;

  constructor(readonly ws: WebSocket) {
    ws.on("message", (data, binary) => {
      this.frames.push({ data: toBuffer(data), binary });
      if (this.frames.length > 64) ws.pause();
      this.notify();
    });
    ws.on("close", (code, reason) => {
      this.closed = { code, reason: reason.toString() };
      this.notify();
    });
    ws.on("error", () => {
      // The close event follows with code 1006; the reader sees that.
    });
  }

  private notify(): void {
    const wake = this.wake;
    this.wake = undefined;
    wake?.();
  }

  /** The next frame, or undefined once the socket closed and every frame was read. */
  async take(timeoutMs?: number): Promise<Frame | undefined> {
    for (;;) {
      const frame = this.frames.shift();
      if (frame !== undefined) {
        if (this.frames.length < 16 && this.ws.isPaused) this.ws.resume();
        return frame;
      }
      if (this.closed !== undefined) return undefined;
      await new Promise<void>((resolve, reject) => {
        this.wake = resolve;
        if (timeoutMs !== undefined) {
          const timer = setTimeout(() => {
            if (this.wake === resolve) this.wake = undefined;
            reject(new TimeoutError("no frame in time"));
          }, timeoutMs);
          this.wake = () => {
            clearTimeout(timer);
            resolve();
          };
        }
      });
    }
  }

  send(data: Buffer | string): Promise<void> {
    return new Promise((resolve, reject) => {
      this.ws.send(data, (err) => (err ? reject(new TransportError(err.message, { cause: err })) : resolve()));
    });
  }

  close(): void {
    if (this.ws.readyState === WebSocket.OPEN || this.ws.readyState === WebSocket.CONNECTING) this.ws.close();
  }
}

/** No event arrived within the timeout passed to `ExecStream.next`. */
export class TimeoutError extends Error {
  override name = "TimeoutError";
}

function openSocket(url: string, protocols: string[] | undefined, headers: Record<string, string>): Promise<Inbox> {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url, protocols, { headers, handshakeTimeout: RETRY.wsOpenTimeoutMs, maxPayload: 1 << 30, perMessageDeflate: false });
    let settled = false;
    const inbox = new Inbox(ws);
    ws.once("open", () => {
      settled = true;
      resolve(inbox);
    });
    ws.once("unexpected-response", (request, response) => {
      const chunks: Buffer[] = [];
      response.on("data", (c: Buffer) => chunks.push(c));
      // Read the whole body before closing: it holds the daemon's error code.
      response.on("end", () => {
        settled = true;
        reject(fromHttp(response.statusCode ?? 0, Buffer.concat(chunks).toString("utf8")));
        request.destroy();
      });
      response.on("error", () => {
        settled = true;
        reject(new HttpError(response.statusCode ?? 0, ""));
        request.destroy();
      });
    });
    ws.once("error", (err) => {
      if (settled) return;
      settled = true;
      reject(new TransportError(err.message, { cause: err }));
    });
  });
}

// ------------------------------------------------------------------------------- exec

/** One WebSocket on an exec's output. Use from one task at a time. */
export class ExecStream {
  readonly offsets: Offsets;

  constructor(
    private readonly inbox: Inbox,
    offsets: Offsets,
  ) {
    this.offsets = { ...offsets };
  }

  /** The next event, or null when the stream closed without an exit event. Throws
   * `TimeoutError` when `timeoutMs` passes with no event. */
  async next(timeoutMs?: number): Promise<ExecEvent | null> {
    for (;;) {
      const frame = await this.inbox.take(timeoutMs);
      if (frame === undefined) return null;
      if (!frame.binary) continue;
      const event = decodeFrame(frame.data, this.offsets);
      if (event !== null) return event;
    }
  }

  sendStdin(data: Uint8Array): Promise<void> {
    return this.inbox.send(Buffer.concat([Buffer.from([4]), data]));
  }

  closeStdin(): Promise<void> {
    return this.inbox.send(controlFrame({ op: "stdin_close" }));
  }

  signal(sig: string): Promise<void> {
    return this.inbox.send(controlFrame({ op: "signal", sig }));
  }

  /** On a start socket: release the exec at its exit. */
  ack(): Promise<void> {
    return this.inbox.send(controlFrame({ op: "ack" }));
  }

  /** On a start socket: the first frame, which starts the exec or attaches to it. */
  start(request: t.ExecStartRequest): Promise<void> {
    return this.inbox.send(controlFrame({ op: "start", request: t.ExecStartRequest.encode(request) }));
  }

  close(): void {
    this.inbox.close();
  }

  /** For tests: drop the connection, as a suspend and resume does. */
  terminate(): void {
    this.inbox.ws.terminate();
  }
}

/** Follows one exec to its end, reconnecting from the last offsets when the stream drops (a
 * suspend and resume drops every WebSocket, PLATFORM-FINDINGS.md T11). Use `for await`. */
export class ExecFollower implements AsyncIterableIterator<ExecEvent> {
  static reconnectForMs = 300_000;
  offsets: Offsets = { stdout: 0, stderr: 0 };
  reconnects = 0;
  private current: ExecStream | undefined;
  private done = false;
  /** Whether any frame arrived, so the exec started and reconnects only attach. */
  private seen = false;

  /** With `start`, each connection starts the exec (or attaches to it) until a frame shows it
   * started; reconnects after that only attach. */
  constructor(
    private readonly daemon: Daemon,
    readonly execId: string,
    private readonly start?: t.ExecStartRequest,
  ) {}

  private open(): Promise<ExecStream> {
    if (this.start !== undefined && !this.seen) return this.daemon.execStartStream(this.start, this.offsets);
    return this.daemon.execStream(this.execId, this.offsets);
  }

  /** The open stream, for stdin or signals. Opens one if needed. */
  async stream(): Promise<ExecStream> {
    if (this.current === undefined) {
      const deadline = Date.now() + ExecFollower.reconnectForMs;
      let delay = 250;
      for (;;) {
        try {
          this.current = await this.open();
          break;
        } catch (e) {
          if (!(e instanceof LamboxError) || !e.retryable || Date.now() + delay > deadline) throw e;
          await sleep(delay);
          delay = Math.min(delay * 2, 5000);
        }
      }
    }
    return this.current;
  }

  [Symbol.asyncIterator](): this {
    return this;
  }

  async next(): Promise<IteratorResult<ExecEvent>> {
    if (this.done) return { done: true, value: undefined };
    const startDeadline = Date.now() + this.daemon.retryForMs;
    let startDelay = 250;
    for (;;) {
      const stream = await this.stream();
      let event: ExecEvent | null;
      try {
        event = await stream.next();
      } catch (e) {
        if (e instanceof ApiError) {
          // A start socket's retryable start error (the exec limit, a suspending VM): start
          // again, as the POST would be retried.
          stream.close();
          this.current = undefined;
          if (!e.retryable || Date.now() + startDelay > startDeadline) throw e;
          await sleep(backoff(startDelay));
          startDelay = Math.min(startDelay * 2, 4000);
          continue;
        }
        if (!(e instanceof TransportError)) throw e;
        event = null;
      }
      if (event === null) {
        stream.close();
        this.current = undefined;
        this.reconnects += 1;
        continue;
      }
      this.seen = true;
      this.offsets = { ...stream.offsets };
      if (event.type === "exit") {
        this.done = true;
        // A start socket stays open for the ack.
        if (this.start === undefined) {
          stream.close();
          this.current = undefined;
        }
      }
      return { done: false, value: event };
    }
  }

  /** Release the exec after its exit: over the start socket while it is open (no request of
   * its own), else with `POST /v1/exec/{id}/ack`. */
  async ack(): Promise<void> {
    const stream = this.current;
    this.current = undefined;
    if (stream !== undefined && this.start !== undefined && this.done) {
      try {
        await stream.ack();
        // The daemon releases on the ack, then closes: wait for that close.
        while ((await stream.next(5000)) !== null);
        return;
      } catch {
        // Fall back to the request below.
      } finally {
        stream.close();
      }
    }
    await this.daemon.execAck(this.execId);
  }

  async return(): Promise<IteratorResult<ExecEvent>> {
    this.done = true;
    this.current?.close();
    this.current = undefined;
    return { done: true, value: undefined };
  }
}

// ------------------------------------------------------------------------------- tunnel

/** One TCP connection to a port inside the guest, over a WebSocket. */
export class Tunnel {
  constructor(private readonly inbox: Inbox) {}

  /** Carry `socket` over the tunnel until the guest side finishes. Resolves with the bytes sent
   * and received. A guest-side failure (close 1011, or no close frame) rejects with
   * `TransportError`, so the caller can reset its side rather than report a clean end. The
   * socket should allow half-open connections. */
  async relay(socket: net.Socket): Promise<{ sent: number; received: number }> {
    let sent = 0;
    let received = 0;
    const ws = this.inbox.ws;
    socket.on("data", (chunk: Buffer) => {
      sent += chunk.length;
      ws.send(chunk, () => {
        if (ws.bufferedAmount < 256 * 1024 && socket.isPaused()) socket.resume();
      });
      if (ws.bufferedAmount > 1024 * 1024) socket.pause();
    });
    socket.on("end", () => {
      if (ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify({ op: "eof" }));
    });
    socket.on("error", () => this.inbox.close());
    try {
      for (;;) {
        const frame = await this.inbox.take();
        if (frame === undefined) break;
        if (!frame.binary) {
          const op = (JSON.parse(frame.data.toString("utf8")) as { op?: string }).op;
          if (op === "eof") socket.end();
          continue;
        }
        received += frame.data.length;
        if (!socket.write(frame.data)) {
          await new Promise<void>((resolve) => {
            socket.once("drain", resolve);
            socket.once("close", resolve);
          });
        }
      }
    } finally {
      this.inbox.close();
    }
    const closed = this.inbox.closed;
    if (closed === undefined || closed.code !== 1000) {
      throw new TransportError(`the guest connection failed: ${closed?.reason || "no close frame"}`);
    }
    return { sent, received };
  }
}

/** Listens on 127.0.0.1 here and carries each connection to a port in the VM. Loopback only:
 * the VM's service becomes reachable by local processes, not by other machines. */
export class PortForward {
  readonly errors: string[] = [];
  private readonly connections = new Set<net.Socket>();
  private constructor(
    private readonly server: net.Server,
    readonly remotePort: number,
    readonly port: number,
  ) {}

  /** Use `Daemon.forward`. */
  static async start(daemon: Daemon, remotePort: number, localPort: number): Promise<PortForward> {
    let forward: PortForward | undefined;
    const server = net.createServer({ allowHalfOpen: true }, (conn) => {
      forward?.connections.add(conn);
      conn.on("close", () => forward?.connections.delete(conn));
      daemon
        .tcpOpen(remotePort)
        .then((tunnel) => tunnel.relay(conn))
        .then(() => conn.end())
        .catch((e: unknown) => {
          forward?.errors.push(e instanceof Error ? e.message : String(e));
          // Reset, so the local client sees the failure rather than a clean (short) end.
          conn.resetAndDestroy();
        });
    });
    await new Promise<void>((resolve, reject) => {
      server.once("error", reject);
      server.listen(localPort, "127.0.0.1", () => resolve());
    });
    const address = server.address() as net.AddressInfo;
    forward = new PortForward(server, remotePort, address.port);
    return forward;
  }

  /** The address the forward listens on. */
  get address(): string {
    return (this.server.address() as net.AddressInfo).address;
  }

  /** Stop listening and drop the connections in flight. */
  async close(): Promise<void> {
    for (const conn of this.connections) conn.destroy();
    await new Promise<void>((resolve) => this.server.close(() => resolve()));
  }
}

// ------------------------------------------------------------------------------- client

export interface RunOptions {
  cwd?: string;
  env?: Record<string, string>;
  inheritImageEnv?: boolean;
  user?: string;
  stdin?: Uint8Array;
  /** Seconds; the exec ends with status 124 after it. */
  timeout?: number;
  /** Run in this session: in its cgroup, behind its fence, as its user (`Daemon.sessionPut`). */
  session?: string;
  onStdout?: (data: Buffer) => unknown;
  onStderr?: (data: Buffer) => unknown;
}

export interface WriteOptions {
  /** File mode, for example 0o640. */
  mode?: number;
  mkdirs?: boolean;
  user?: string;
}

/** The daemon of one VM. Use `Microvms.daemon(id)`, or `Daemon.direct(url)` for a daemon with
 * no platform in front. */
export class Daemon {
  readonly baseUrl: string;
  /** Milliseconds until a request's response headers arrive. */
  timeoutMs = 60_000;
  /** Milliseconds to keep retrying a retryable answer (a VM starting or resuming answers 502,
   * 503 or E_NOT_READY for a while). 0 fails at once. */
  retryForMs = 60_000;
  readonly port = DAEMON_PORT;
  /** Whether the daemon serves the one-request exec: undefined until a health answer says.
   * `false` makes `run` and `execRun` use the three-request path. */
  startStreamFeature: boolean | undefined;

  /** Seconds between the keepalive's health requests, or undefined when it is off. */
  readonly keepalive: number | undefined;
  private keepaliveTimer: NodeJS.Timeout | undefined;
  private keepaliveStopped = false;

  private constructor(
    baseUrl: string,
    private readonly auth: PlatformAuth | undefined,
    keepalive?: number,
  ) {
    this.baseUrl = baseUrl.replace(/\/+$/, "");
    this.keepalive = keepalive;
    if (keepalive !== undefined) this.startKeepalive(keepalive);
  }

  /** With `keepalive` (seconds), the handle asks for the daemon's health at that interval until
   * `close()`, so the VM is not suspended for being idle. */
  static direct(baseUrl: string, keepalive?: number): Daemon {
    return new Daemon(baseUrl, undefined, keepalive);
  }

  static platform(client: CommandSender, microvmId: string, endpoint: string, keepalive?: number): Daemon {
    const host = endpoint.replace(/^https:\/\//, "").replace(/\/+$/, "");
    return new Daemon(`https://${host}`, new PlatformAuth(client, microvmId, DAEMON_PORT), keepalive);
  }

  // ------------------------------------------------------------------- keepalive

  /** The platform counts a request from outside as activity, and an open tunnel or exec stream
   * with no traffic is not (PLATFORM-FINDINGS.md, T24), so a health request every `seconds`
   * keeps the VM from an idle suspend. Pick an interval well under the VM's idle limit (half is
   * safe). A failed request is skipped and the next tick tries again. A request to a suspended
   * VM resumes it (with auto-resume on): call `close()` before suspending a VM on purpose. The
   * timer does not keep the process alive. */
  private startKeepalive(seconds: number): void {
    if (!(seconds > 0)) throw new InvalidError("the keepalive interval must be above 0 seconds");
    const tick = (): void => {
      this.keepaliveTimer = setTimeout(() => {
        this.health()
          .catch(() => undefined) // a failed ping is retried at the next tick
          .then(() => {
            if (!this.keepaliveStopped) tick();
          });
      }, seconds * 1000);
      this.keepaliveTimer.unref();
    };
    tick();
  }

  /** Stop the keepalive, if any. The daemon stays usable. */
  close(): void {
    this.keepaliveStopped = true;
    clearTimeout(this.keepaliveTimer);
  }

  // ------------------------------------------------------------------- requests

  private async headers(fresh = false): Promise<Record<string, string>> {
    const headers: Record<string, string> = { [PROTO_HEADER]: String(PROTO_VERSION) };
    if (this.auth !== undefined) {
      headers["X-aws-proxy-auth"] = await this.auth.token(fresh);
      headers["X-aws-proxy-port"] = String(this.port);
    }
    return headers;
  }

  private async send(
    method: string,
    path: string,
    body: Body | undefined,
    opts: { fresh?: boolean; timed: boolean; timeoutMs?: number },
  ): Promise<Response> {
    const init: RequestInit & { duplex?: "half" } = { method, headers: await this.headers(opts.fresh) };
    if (body !== undefined) {
      if (typeof body === "string" || body instanceof Uint8Array) {
        init.body = body;
      } else {
        init.body = body as unknown as ReadableStream;
        init.duplex = "half";
      }
    }
    const controller = new AbortController();
    init.signal = controller.signal;
    const timer = opts.timed ? setTimeout(() => controller.abort(), opts.timeoutMs ?? this.timeoutMs) : undefined;
    let response: Response;
    try {
      response = await fetch(this.baseUrl + path, init);
    } catch (e) {
      const cause = e instanceof Error ? ((e.cause as Error | undefined) ?? e) : undefined;
      throw new TransportError(cause?.message ?? String(e), { cause: e });
    } finally {
      clearTimeout(timer);
    }
    if (!response.ok) {
      const text = await response.text().catch(() => "");
      throw fromHttp(response.status, text);
    }
    return response;
  }

  /** For requests whose body can be sent again: retry what is retryable (a resuming VM answers
   * 502 or 503 for a moment, its endpoint answers 429 over its request rate), and mint a new
   * platform token once on a 403. A timeout or dropped connection leaves the outcome unknown,
   * so it is retried only when `idempotent`. `timeoutMs` limits each attempt. */
  private async retrying(
    method: string,
    path: string,
    body?: Uint8Array | string,
    opts: { idempotent?: boolean; timeoutMs?: number } = {},
  ): Promise<Response> {
    const deadline = Date.now() + this.retryForMs;
    let delay = 250;
    let fresh = false;
    for (;;) {
      try {
        return await this.send(method, path, body, { fresh, timed: true, timeoutMs: opts.timeoutMs });
      } catch (e) {
        if (!(e instanceof LamboxError)) throw e;
        if (e instanceof HttpError && e.status === 403 && !fresh && this.auth !== undefined) {
          fresh = true;
          continue;
        }
        const retry = e.retryable && ((opts.idempotent ?? true) || !(e instanceof TransportError));
        if (!retry || Date.now() + delay > deadline) throw e;
        await sleep(backoff(delay));
        delay = Math.min(delay * 2, 4000);
      }
    }
  }

  private async json(method: string, path: string, payload?: unknown, opts: { idempotent?: boolean } = {}): Promise<unknown> {
    const response = await this.retrying(method, path, payload === undefined ? undefined : JSON.stringify(payload), {
      idempotent: opts.idempotent,
      timeoutMs: Math.min(this.timeoutMs, RETRY.attemptTimeoutMs),
    });
    const text = await response.text();
    return text ? JSON.parse(text) : {};
  }

  // --------------------------------------------------------------------- health

  async health(): Promise<t.Health> {
    const health = t.Health.decode(await this.json("GET", "/v1/health"));
    if (health.proto < SUPPORTED_PROTO[0] || health.proto > SUPPORTED_PROTO[1]) {
      throw new ProtocolMismatch(health.proto, SUPPORTED_PROTO);
    }
    this.startStreamFeature = (health.features ?? []).includes(FEATURE_EXEC_START_STREAM);
    return health;
  }

  /** Check that the API answers: the VM started, and this caller is served. */
  async ping(): Promise<void> {
    await this.json("GET", "/v1/ping");
  }

  /** Wait until the daemon reports ready and serves this caller. */
  async waitReady(timeoutMs = 120_000): Promise<t.Health> {
    const deadline = Date.now() + timeoutMs;
    for (;;) {
      try {
        const health = await this.health();
        if (health.state === t.DaemonState.READY) {
          await this.ping();
          return health;
        }
      } catch (e) {
        if (!(e instanceof LamboxError) || !e.retryable) throw e;
      }
      if (Date.now() >= deadline) throw new InvalidError("the daemon did not report ready in time");
      await sleep(500);
    }
  }

  // ----------------------------------------------------------------------- exec

  /** Start an exec. Safe to retry: the same id with the same request is the same exec. */
  async execStart(request: t.ExecStartRequest): Promise<t.ExecInfo> {
    return t.ExecInfo.decode(await this.json("POST", "/v1/exec", t.ExecStartRequest.encode(request)));
  }

  async execGet(execId: string): Promise<t.ExecInfo> {
    return t.ExecInfo.decode(await this.json("GET", `/v1/exec/${quote(execId)}`));
  }

  async execList(): Promise<t.ExecInfo[]> {
    return t.ExecList.decode(await this.json("GET", "/v1/exec")).execs ?? [];
  }

  async execSignal(execId: string, sig: string): Promise<t.ExecInfo> {
    // Sent twice, a signal would be delivered twice: not retried after an unknown outcome.
    return t.ExecInfo.decode(await this.json("POST", `/v1/exec/${quote(execId)}/signal`, { sig }, { idempotent: false }));
  }

  async execKill(execId: string): Promise<t.ExecInfo> {
    return t.ExecInfo.decode(await this.json("POST", `/v1/exec/${quote(execId)}/kill`));
  }

  async execAck(execId: string): Promise<void> {
    await this.json("POST", `/v1/exec/${quote(execId)}/ack`);
  }

  async execStream(execId: string, offsets: Offsets = { stdout: 0, stderr: 0 }): Promise<ExecStream> {
    const path = `/v1/exec/${quote(execId)}/stream?stdout=${offsets.stdout}&stderr=${offsets.stderr}`;
    return new ExecStream(await this.websocket(path), offsets);
  }

  execFollow(execId: string): ExecFollower {
    return new ExecFollower(this, execId);
  }

  /** Open a start socket and send its start frame: the daemon starts the exec, or attaches to
   * it when it already runs with this request. */
  async execStartStream(request: t.ExecStartRequest, offsets: Offsets = { stdout: 0, stderr: 0 }): Promise<ExecStream> {
    const path = `/v1/exec/${quote(request.id)}/stream?start=1&stdout=${offsets.stdout}&stderr=${offsets.stderr}`;
    const stream = new ExecStream(await this.websocket(path), offsets);
    await stream.start(request);
    return stream;
  }

  /** Whether this daemon starts execs on their stream socket, asking its health once. */
  async servesExecStartStream(): Promise<boolean> {
    if (this.startStreamFeature === undefined) await this.health();
    return this.startStreamFeature === true;
  }

  /** Start an exec and follow it. On a daemon that lists `exec-start-stream` the exec starts on
   * its stream socket, one request in all (EXEC-ONE-REQUEST.md); otherwise this is `execStart`
   * then `execFollow`. A start error is thrown here on the old path and by the first event on
   * the new one, as the same `ApiError`. Call the follower's `ack()` after the exit. */
  async execRun(request: t.ExecStartRequest): Promise<ExecFollower> {
    if (await this.servesExecStartStream()) {
      const follower = new ExecFollower(this, request.id, request);
      await follower.stream();
      return follower;
    }
    await this.execStart(request);
    return this.execFollow(request.id);
  }

  /** Run a command to its end and resolve with its status and output. Output also goes to the
   * callbacks as it arrives. The exec is acknowledged afterwards, so it does not linger. */
  async run(argv: string[], options: RunOptions = {}): Promise<CommandResult> {
    const execId = "js-" + randomBytes(6).toString("hex");
    const follower = await this.execRun({
      id: execId,
      argv: [...argv],
      cwd: options.cwd ?? null,
      env: { ...(options.env ?? {}) },
      inherit_image_env: options.inheritImageEnv ?? false,
      user: options.user ?? null,
      stdin: options.stdin !== undefined,
      timeout_sec: options.timeout ?? null,
      session: options.session ?? null,
    });
    if (options.stdin !== undefined) {
      const stream = await follower.stream();
      try {
        for (let i = 0; i < options.stdin.length; i += STDIN_CHUNK) {
          await stream.sendStdin(options.stdin.subarray(i, i + STDIN_CHUNK));
        }
        await stream.closeStdin();
      } catch (e) {
        // The start failed and the daemon closed the socket: the first event throws its error.
        if (!(e instanceof TransportError)) throw e;
      }
    }
    const out: Buffer[] = [];
    const err: Buffer[] = [];
    for await (const event of follower) {
      if (event.type === "stdout") {
        out.push(event.data);
        await options.onStdout?.(event.data);
      } else if (event.type === "stderr") {
        err.push(event.data);
        await options.onStderr?.(event.data);
      } else if (event.type === "exit") {
        await follower.ack().catch(() => undefined);
        return { exitCode: exitStatus(event.result), stdout: Buffer.concat(out), stderr: Buffer.concat(err), result: event.result };
      }
    }
    throw new InvalidError("the exec stream ended without a result");
  }

  // ------------------------------------------------------------------------- home

  /** Mount an S3 Files file system and make `spec.path` persistent: the newest verified generation
   * of the home is restored first. The same spec again returns the same home; another one fails
   * with \`E_HOME_CONFLICT\`. Needs the daemon feature \`home\`. */
  async homePut(spec: t.HomeSpec): Promise<t.HomeInfo> {
    return t.HomeInfo.decode(await this.json("PUT", "/v1/home", t.HomeSpec.encode(spec)));
  }

  /** The home this VM has set up (\`E_FS_NOT_FOUND\` when none). */
  async homeGet(): Promise<t.HomeInfo> {
    return t.HomeInfo.decode(await this.json("GET", "/v1/home"));
  }

  /** Write a new generation of the home now, whether or not anything changed. */
  async homeFlush(): Promise<t.HomeFlush> {
    return t.HomeFlush.decode(await this.json("POST", "/v1/home/flush"));
  }

  // ------------------------------------------------------------------- sessions

  /** Create a session (or get the same one again): a cgroup with a network fence and a
   * non-root user, for an agent's execs. `egress` is "open" (everything but the metadata
   * service) or "none" (loopback only). Rejects with `ApiError` `E_SESSION_UNFENCED` on a VM
   * that cannot fence one (the image needs `additionalOsCapabilities: ["ALL"]`). */
  async sessionPut(sessionId: string, spec: t.SessionSpec): Promise<t.SessionInfo> {
    return t.SessionInfo.decode(await this.json("PUT", `/v1/sessions/${quote(sessionId)}`, t.SessionSpec.encode(spec)));
  }

  async sessionGet(sessionId: string): Promise<t.SessionInfo> {
    return t.SessionInfo.decode(await this.json("GET", `/v1/sessions/${quote(sessionId)}`));
  }

  async sessionList(): Promise<t.SessionInfo[]> {
    return t.SessionList.decode(await this.json("GET", "/v1/sessions")).sessions;
  }

  /** End a session: kill every process in it and remove its cgroup. */
  async sessionDelete(sessionId: string): Promise<void> {
    await this.json("DELETE", `/v1/sessions/${quote(sessionId)}`);
  }

  // ------------------------------------------------------------------------- fs

  async stat(path: string): Promise<t.FsStat> {
    return t.FsStat.decode(await this.json("GET", `/v1/fs/stat?path=${quote(path)}`));
  }

  /** What is under the directory `path`, sorted, with a SHA-256 per file when `hashes` is set.
   * Needs the daemon feature `fs-manifest` (`FEATURE_FS_MANIFEST`). */
  async fsManifest(path: string, options: { hashes?: boolean } = {}): Promise<t.FsManifest> {
    const query = `/v1/fs/manifest?path=${quote(path)}${options.hashes ? "&hash=1" : ""}`;
    return t.FsManifest.decode(await this.json("GET", query));
  }

  /** Remove `names` beneath the directory `path` (a directory with its contents). Names that do
   * not exist are skipped, so a repeat is harmless. Needs `fs-manifest`. */
  async fsRemove(path: string, names: string[]): Promise<t.FsRemoveResult> {
    return t.FsRemoveResult.decode(await this.json("POST", "/v1/fs/remove", { path, names }));
  }

  /** A file's length (from Content-Length) and its bytes, in chunks (`for await`). */
  async download(path: string): Promise<{ length: number | null; body: AsyncIterable<Uint8Array> }> {
    const response = await this.retrying("GET", `/v1/fs/file?path=${quote(path)}`);
    const length = response.headers.get("content-length");
    return { length: length === null ? null : Number(length), body: chunks(response) };
  }

  async readFile(path: string): Promise<Buffer> {
    const response = await this.retrying("GET", `/v1/fs/file?path=${quote(path)}`);
    return Buffer.from(await response.arrayBuffer());
  }

  /** Write a file atomically. `data` is bytes, text, or a stream of bytes (sent chunked, and
   * not retried). */
  async upload(path: string, data: Body, options: WriteOptions = {}): Promise<t.FsWriteResult> {
    let query = `/v1/fs/file?path=${quote(path)}`;
    if (options.mode !== undefined) query += `&mode=${options.mode.toString(8).padStart(4, "0")}`;
    if (options.mkdirs) query += "&mkdirs=1";
    if (options.user !== undefined) query += `&user=${quote(options.user)}`;
    const response = await this.put(query, data);
    return t.FsWriteResult.decode(await response.json());
  }

  /** Extract an uncompressed tar stream under the directory `path`. */
  async tarUpload(path: string, data: Body, options: { mkdirs?: boolean; user?: string } = {}): Promise<t.FsTarResult> {
    let query = `/v1/fs/tar?path=${quote(path)}`;
    if (options.mkdirs) query += "&mkdirs=1";
    if (options.user !== undefined) query += `&user=${quote(options.user)}`;
    const response = await this.put(query, data);
    return t.FsTarResult.decode(await response.json());
  }

  /** A tar of `path` (`for await`): a directory's contents, or a single file under its base name. */
  async *tarDownload(path: string): AsyncIterable<Uint8Array> {
    const response = await this.retrying("GET", `/v1/fs/tar?path=${quote(path)}`);
    yield* chunks(response);
  }

  private put(query: string, data: Body): Promise<Response> {
    if (typeof data === "string" || data instanceof Uint8Array) return this.retrying("PUT", query, data);
    return this.send("PUT", query, data, { timed: false });
  }

  // ------------------------------------------------------------------------ tcp

  /** A tunnel to 127.0.0.1:port inside the guest. */
  async tcpOpen(port: number): Promise<Tunnel> {
    return new Tunnel(await this.websocket(`/v1/tcp?port=${Math.trunc(port)}`));
  }

  /** Listen on 127.0.0.1:localPort (0 picks one) and forward to remotePort in the VM. */
  forward(remotePort: number, localPort = 0): Promise<PortForward> {
    return PortForward.start(this, remotePort, localPort);
  }

  // ------------------------------------------------------------------ websockets

  private async websocket(path: string): Promise<Inbox> {
    const scheme = this.baseUrl.startsWith("https://") ? "wss" : "ws";
    const url = `${scheme}://${this.baseUrl.split("://", 2)[1]}${path}`;
    const deadline = Date.now() + this.retryForMs;
    let delay = 250;
    let fresh = false;
    for (;;) {
      const headers = await this.headers(fresh);
      // The platform also takes its token as WebSocket subprotocols (TEST-PLAN T1).
      const protocols =
        this.auth === undefined
          ? undefined
          : [`lambda-microvms.authentication.${headers["X-aws-proxy-auth"]}`, "lambda-microvms", `lambda-microvms.port.${this.port}`];
      try {
        // The platform answers with one of the offered subprotocols (measured 2026-12-10), as
        // `ws` requires.
        return await openSocket(url, protocols, headers);
      } catch (e) {
        if (e instanceof HttpError && e.status === 403 && !fresh && this.auth !== undefined) {
          fresh = true;
          continue;
        }
        // An open that failed did nothing in the daemon, so a new attempt is safe.
        if (!retryOpen(e) || Date.now() + delay > deadline) throw e;
        await sleep(backoff(delay));
        delay = Math.min(delay * 2, 4000);
      }
    }
  }
}

async function* chunks(response: Response): AsyncIterable<Uint8Array> {
  if (response.body === null) return;
  try {
    for await (const chunk of response.body as unknown as AsyncIterable<Uint8Array>) yield chunk;
  } catch (e) {
    // The daemon aborts the body on a failure after it started.
    throw new TransportError(`the stream broke: ${e instanceof Error ? e.message : String(e)}`, { cause: e });
  }
}
