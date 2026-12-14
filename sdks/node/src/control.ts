/** The MicroVM control plane, over the AWS SDK's `LambdaMicrovmsClient`. */

import { setTimeout as sleep } from "node:timers/promises";
import {
  GetMicrovmCommand,
  LambdaMicrovmsClient,
  ListMicrovmImageVersionsCommand,
  ListMicrovmImagesCommand,
  ListMicrovmsCommand,
  ResumeMicrovmCommand,
  RunMicrovmCommand,
  type RunMicrovmCommandInput,
  SuspendMicrovmCommand,
  TerminateMicrovmCommand,
} from "@aws-sdk/client-lambda-microvms";

import { type CommandSender, Daemon } from "./daemon.js";
import { InvalidError, fromAws } from "./errors.js";

/** The platform limits `runHookPayload` to 4096 bytes (measured, PLATFORM-FINDINGS.md T2). */
export const RUN_HOOK_PAYLOAD_MAX = 4096;

export interface Info {
  microvmId: string;
  state: string;
  imageArn: string;
  imageVersion: string;
  startedAt: string;
  endpoint?: string;
  stateReason?: string;
  executionRoleArn?: string;
}

export interface Started {
  microvmId: string;
  endpoint: string;
  imageArn: string;
}

export interface MicrovmRunOptions {
  /** The run-hook payload, delivered to the app unchanged. At most 4096 bytes. */
  appPayload?: string;
  maxIdleSeconds?: number;
  suspendedSeconds?: number;
  autoResume?: boolean;
  maxDurationSeconds?: number;
  egressConnectors?: string[];
  /** The ARN of the IAM role the VM runs as. Its credentials reach the guest through the
   * metadata service; without one the VM has no AWS access and no runtime logs. The caller
   * needs `iam:PassRole` on it. */
  executionRole?: string;
  /** The image version to start (`2` means `2.0`). Default: the latest active version. */
  imageVersion?: string;
  /** Resolve once the VM is running and its daemon is ready (default true). */
  wait?: boolean;
  timeoutMs?: number;
}

interface Item {
  microvmId?: string;
  state?: string;
  imageArn?: string;
  imageVersion?: string;
  startedAt?: Date | string;
  endpoint?: string;
  stateReason?: string;
  executionRoleArn?: string;
}

function info(item: Item): Info {
  const out: Info = {
    microvmId: item.microvmId ?? "",
    state: String(item.state ?? ""),
    imageArn: item.imageArn ?? "",
    imageVersion: String(item.imageVersion ?? ""),
    startedAt: item.startedAt instanceof Date ? item.startedAt.toISOString() : String(item.startedAt ?? ""),
  };
  if (item.endpoint) out.endpoint = item.endpoint;
  if (item.stateReason) out.stateReason = item.stateReason;
  if (item.executionRoleArn) out.executionRoleArn = item.executionRoleArn;
  return out;
}

/** MicroVMs in one region. Pass a client (or anything with `send` and a region), or a region
 * and a profile. */
export class Microvms {
  readonly client: CommandSender;
  private readonly regionName: Promise<string>;

  constructor(options: { client?: CommandSender; region?: string; profile?: string } = {}) {
    if (options.client !== undefined) {
      this.client = options.client;
      this.regionName = options.region !== undefined ? Promise.resolve(options.region) : regionOf(options.client);
    } else {
      const config: { region?: string; profile?: string } = {};
      if (options.region !== undefined) config.region = options.region;
      if (options.profile !== undefined) config.profile = options.profile;
      const client = new LambdaMicrovmsClient(config);
      this.client = client;
      this.regionName = client.config.region();
    }
  }

  /** The region the client calls. */
  region(): Promise<string> {
    return this.regionName;
  }

  private async call<T>(command: object): Promise<T> {
    try {
      return (await this.client.send(command)) as T;
    } catch (e) {
      throw fromAws(e);
    }
  }

  /** The image's ARN: `RunMicrovm` takes the ARN, not the name (PLATFORM-FINDINGS.md). */
  async imageArn(image: string): Promise<string> {
    if (image.startsWith("arn:")) return image;
    let nextToken: string | undefined;
    for (;;) {
      const page = await this.call<{ items?: { name?: string; imageArn?: string; state?: string }[]; nextToken?: string }>(
        new ListMicrovmImagesCommand(nextToken ? { nextToken } : {}),
      );
      // A deleted image stays listed for a while, and its name may already be reused.
      const hit = page.items?.find((i) => i.name === image && i.state !== "DELETED");
      if (hit?.imageArn) return hit.imageArn;
      nextToken = page.nextToken;
      if (!nextToken) throw new InvalidError(`no MicroVM image named ${JSON.stringify(image)} in ${await this.region()}`);
    }
  }

  private async versionItems(image: string): Promise<VersionItem[]> {
    const imageIdentifier = await this.imageArn(image);
    const items: VersionItem[] = [];
    let nextToken: string | undefined;
    for (;;) {
      const page = await this.call<{ items?: VersionItem[]; nextToken?: string }>(
        new ListMicrovmImageVersionsCommand(nextToken ? { imageIdentifier, nextToken } : { imageIdentifier }),
      );
      for (const v of page.items ?? []) if (v.imageVersion) items.push(v);
      nextToken = page.nextToken;
      if (!nextToken) return items.sort((a, b) => compareVersions(a.imageVersion ?? "", b.imageVersion ?? ""));
    }
  }

  /** The image's version names, oldest first (`1.0`, `2.0`, ...). */
  async imageVersions(image: string): Promise<string[]> {
    return (await this.versionItems(image)).map((v) => v.imageVersion ?? "");
  }

  /** The image's version that `asked` names: itself, or `N` for `N.0`. */
  async resolveImageVersion(image: string, asked: string): Promise<string> {
    return matchVersion(image, await this.versionItems(image), asked).imageVersion ?? "";
  }

  /** Start a VM. With `wait` (the default), resolve once it is running and its daemon is ready. */
  async run(image: string, options: MicrovmRunOptions = {}): Promise<Started> {
    const payload = options.appPayload;
    if (payload !== undefined && Buffer.byteLength(payload) > RUN_HOOK_PAYLOAD_MAX) {
      throw new InvalidError(`the run hook payload is ${Buffer.byteLength(payload)} bytes; the platform accepts ${RUN_HOOK_PAYLOAD_MAX}`);
    }
    const region = await this.region();
    const input: RunMicrovmCommandInput = {
      imageIdentifier: await this.imageArn(image),
      ingressNetworkConnectors: [`arn:aws:lambda:${region}:aws:network-connector:aws-network-connector:HTTP_INGRESS`],
      idlePolicy: {
        maxIdleDurationSeconds: options.maxIdleSeconds ?? 900,
        suspendedDurationSeconds: options.suspendedSeconds ?? 300,
        autoResumeEnabled: options.autoResume ?? true,
      },
      maximumDurationInSeconds: options.maxDurationSeconds ?? 3600,
    };
    if (payload !== undefined) input.runHookPayload = payload;
    if (options.egressConnectors?.length) input.egressNetworkConnectors = [...options.egressConnectors];
    if (options.executionRole !== undefined) input.executionRoleArn = options.executionRole;
    if (options.imageVersion !== undefined) {
      input.imageVersion = runnableVersion(image, await this.versionItems(input.imageIdentifier ?? image), options.imageVersion);
    }
    const out = await this.call<{ microvmId?: string; endpoint?: string }>(new RunMicrovmCommand(input));
    if (!out.microvmId || !out.endpoint) throw new InvalidError("RunMicrovm returned no microvmId or endpoint");
    const started: Started = { microvmId: out.microvmId, endpoint: out.endpoint, imageArn: input.imageIdentifier ?? "" };
    if (options.wait ?? true) {
      const timeoutMs = options.timeoutMs ?? 300_000;
      await this.wait(started.microvmId, ["RUNNING"], timeoutMs);
      await Daemon.platform(this.client, started.microvmId, started.endpoint).waitReady(timeoutMs);
    }
    return started;
  }

  async get(microvmId: string): Promise<Info> {
    return info(await this.call<Item>(new GetMicrovmCommand({ microvmIdentifier: microvmId })));
  }

  async list(): Promise<Info[]> {
    const out: Info[] = [];
    let nextToken: string | undefined;
    for (;;) {
      const page = await this.call<{ items?: Item[]; nextToken?: string }>(new ListMicrovmsCommand(nextToken ? { nextToken } : {}));
      out.push(...(page.items ?? []).map(info));
      nextToken = page.nextToken;
      if (!nextToken) return out;
    }
  }

  async suspend(microvmId: string): Promise<void> {
    await this.call(new SuspendMicrovmCommand({ microvmIdentifier: microvmId }));
  }

  async resume(microvmId: string): Promise<void> {
    await this.call(new ResumeMicrovmCommand({ microvmIdentifier: microvmId }));
  }

  async terminate(microvmId: string): Promise<void> {
    await this.call(new TerminateMicrovmCommand({ microvmIdentifier: microvmId }));
  }

  /** Poll until the VM is in one of `states`, or fail when it terminates or time runs out. */
  async wait(microvmId: string, states: string[], timeoutMs = 300_000): Promise<Info> {
    const deadline = Date.now() + timeoutMs;
    for (;;) {
      const vm = await this.get(microvmId);
      if (states.includes(vm.state)) return vm;
      if (vm.state === "TERMINATED") throw new InvalidError(`${microvmId} terminated: ${vm.stateReason ?? "no reason given"}`);
      if (Date.now() >= deadline) throw new InvalidError(`${microvmId} is still ${vm.state} after ${Math.round(timeoutMs / 1000)}s`);
      await sleep(1000);
    }
  }

  /** The daemon of VM `microvmId`, through its platform endpoint. With `keepalive` (seconds) the
   * handle asks for the daemon's health at that interval until `close()`, so the VM is not
   * suspended for being idle. */
  async daemon(microvmId: string, options: { keepalive?: number } = {}): Promise<Daemon> {
    const vm = await this.get(microvmId);
    if (!vm.endpoint) throw new InvalidError(`${microvmId} has no endpoint (state ${vm.state})`);
    return Daemon.platform(this.client, microvmId, vm.endpoint, options.keepalive);
  }
}

interface VersionItem {
  imageVersion?: string;
  state?: string;
  status?: string;
  stateReason?: string;
}

/** The version item `asked` names: itself, or `N` for `N.0`. */
function matchVersion(image: string, items: VersionItem[], asked: string): VersionItem {
  const hit = [asked, `${asked}.0`].map((name) => items.find((v) => v.imageVersion === name)).find((v) => v);
  if (hit) return hit;
  const names = items.map((v) => v.imageVersion).join(", ");
  throw new InvalidError(`${image} has no version ${JSON.stringify(asked)}; it has ${names || "none"}`);
}

/** The version `asked` names, if a VM can start from it: the platform starts only `ACTIVE`
 * versions, and for any other answers "No version found". */
function runnableVersion(image: string, items: VersionItem[], asked: string): string {
  const v = matchVersion(image, items, asked);
  if (v.status === "ACTIVE") return v.imageVersion ?? "";
  const why =
    v.state === "SUCCESSFUL"
      ? "it was retired; set it ACTIVE again to start it"
      : `its build is ${v.state}${v.stateReason ? `: ${v.stateReason}` : ""}`;
  throw new InvalidError(`${image} version ${v.imageVersion} is ${v.status} and cannot be started: ${why}`);
}

/** `10.0` sorts after `9.0`. */
function compareVersions(a: string, b: string): number {
  const pa = a.split(".").map((p) => (/^\d+$/.test(p) ? Number(p) : Number.MAX_SAFE_INTEGER));
  const pb = b.split(".").map((p) => (/^\d+$/.test(p) ? Number(p) : Number.MAX_SAFE_INTEGER));
  for (let i = 0; i < Math.max(pa.length, pb.length); i++) {
    const d = (pa[i] ?? -1) - (pb[i] ?? -1);
    if (d !== 0) return d;
  }
  return 0;
}

async function regionOf(client: CommandSender): Promise<string> {
  const config = (client as { config?: { region?: string | (() => Promise<string>) } }).config;
  const region = config?.region;
  if (typeof region === "function") return region();
  if (typeof region === "string") return region;
  throw new InvalidError("pass a region: the client does not say which one it calls");
}
