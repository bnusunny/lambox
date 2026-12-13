/**
 * A real lambox-init for the tests: the binary at $LAMBOX_INIT_BIN, else target/debug/lambox-init (run
 * `cargo build -p lambox-init` first). It runs on a free loopback port as this user, which its peer
 * check serves, and gets the platform's run hook as a VM would.
 */

import { type ChildProcess, spawn } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";

// dist/test/helpers.js -> the repository root.
export const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../../..");

export function binary(): string | undefined {
  const bin = process.env.LAMBOX_INIT_BIN ?? path.join(ROOT, "target", "debug", "lambox-init");
  return existsSync(bin) ? bin : undefined;
}

async function freePort(): Promise<number> {
  const server = net.createServer();
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", () => resolve()));
  const port = (server.address() as net.AddressInfo).port;
  await new Promise<void>((resolve) => server.close(() => resolve()));
  return port;
}

export interface DaemonProcess {
  base: string;
  scratch: string;
  stop(): Promise<void>;
}

export async function startDaemon(): Promise<DaemonProcess> {
  const bin = binary();
  if (bin === undefined) throw new Error("lambox-init is missing: run cargo build -p lambox-init");
  const port = await freePort();
  const child: ChildProcess = spawn(bin, ["--"], {
    env: { PATH: process.env.PATH ?? "/usr/bin:/bin", LAMBOX_INIT_PORT: String(port) },
    stdio: ["ignore", "ignore", "pipe"],
  });
  const base = `http://127.0.0.1:${port}`;
  const deadline = Date.now() + 10_000;
  for (;;) {
    try {
      await fetch(`${base}/v1/health`);
      break;
    } catch {
      if (Date.now() > deadline || child.exitCode !== null) {
        child.kill("SIGKILL");
        throw new Error("lambox-init did not start");
      }
      await sleep(50);
    }
  }
  const scratch = mkdtempSync(path.join(tmpdir(), "lambox-node-"));
  return {
    base,
    scratch,
    async stop() {
      child.kill("SIGKILL");
      if (child.exitCode === null) await new Promise((resolve) => child.once("exit", resolve));
      child.stderr?.destroy();
      rmSync(scratch, { recursive: true, force: true });
    },
  };
}

/** Send the platform's /run hook. */
export async function startVm(base: string): Promise<void> {
  const response = await fetch(`${base}/aws/lambda-microvms/runtime/v1/run`, {
    method: "POST",
    body: JSON.stringify({ microvmId: "microvm-test", runHookPayload: "the app's" }),
  });
  await response.text();
}
