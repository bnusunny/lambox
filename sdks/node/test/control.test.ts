/** `Microvms` against a stub client that answers the commands it sends. */

import assert from "node:assert/strict";
import { test } from "node:test";

import { AwsError, InvalidError, Microvms } from "../src/index.js";

class StubClient {
  polls = 0;
  readonly calls: { name: string; input: Record<string, unknown> }[] = [];

  async send(command: object): Promise<unknown> {
    const name = command.constructor.name;
    const input = (command as { input: Record<string, unknown> }).input;
    this.calls.push({ name, input });
    switch (name) {
      case "ListMicrovmImagesCommand":
        return { items: [{ name: "img", imageArn: "arn:aws:lambda:us-west-2:1:microvm-image:img" }] };
      case "RunMicrovmCommand":
        return { microvmId: "microvm-1", endpoint: "vm.example" };
      case "GetMicrovmCommand": {
        this.polls += 1;
        const id = input.microvmIdentifier as string;
        const state = id === "gone" ? "TERMINATED" : this.polls > 2 ? "RUNNING" : "PENDING";
        return { microvmId: id, state, endpoint: "vm.example", startedAt: new Date(0) };
      }
      case "TerminateMicrovmCommand":
        return {};
      case "SuspendMicrovmCommand": {
        const err = new Error("MicroVM not found");
        err.name = "ResourceNotFoundException";
        throw err;
      }
      default:
        throw new Error(`unexpected ${name}`);
    }
  }
}

test("Microvms runs, waits, terminates, and passes the execution role", async () => {
  const client = new StubClient();
  const vms = new Microvms({ client, region: "us-west-2" });
  await vms.run("img", { wait: false });
  const plain = client.calls.at(-1)?.input ?? {};
  assert.equal("executionRoleArn" in plain, false, "no role unless one is given");
  assert.deepEqual(plain.ingressNetworkConnectors, ["arn:aws:lambda:us-west-2:aws:network-connector:aws-network-connector:HTTP_INGRESS"]);
  const started = await vms.run("img", { appPayload: "hi", wait: false, executionRole: "arn:aws:iam::1:role/r" });
  assert.ok(started.imageArn.endsWith(":img"));
  const withRole = client.calls.at(-1)?.input ?? {};
  assert.equal(withRole.executionRoleArn, "arn:aws:iam::1:role/r");
  assert.equal(withRole.runHookPayload, "hi");

  const vm = await vms.wait(started.microvmId, ["RUNNING"], 30_000);
  assert.equal(vm.state, "RUNNING");
  assert.equal(vm.startedAt, "1970-01-01T00:00:00.000Z");
  assert.ok(client.polls >= 3);
  await assert.rejects(vms.wait("gone", ["RUNNING"], 30_000), (e: unknown) => e instanceof InvalidError && /terminated/.test(e.message));

  const d = await vms.daemon(started.microvmId);
  assert.equal(d.baseUrl, "https://vm.example");
  await vms.terminate(started.microvmId);
  assert.equal(client.calls.at(-1)?.name, "TerminateMicrovmCommand");
  await assert.rejects(vms.suspend("x"), (e: unknown) => e instanceof AwsError && e.code === "ResourceNotFoundException");
});

test("an oversized run hook payload is refused before any call", async () => {
  const client = new StubClient();
  const vms = new Microvms({ client, region: "us-west-2" });
  await assert.rejects(vms.run("img", { appPayload: "x".repeat(4097), wait: false }), InvalidError);
  assert.equal(client.calls.length, 0);
});

const ARN = "arn:aws:lambda:us-west-2:1:microvm-image:";

/** An image list with a deleted image of the same name on its first page, and three versions. */
class ImageStub {
  readonly calls: { name: string; input: Record<string, unknown> }[] = [];

  async send(command: object): Promise<unknown> {
    const name = command.constructor.name;
    const input = (command as { input: Record<string, unknown> }).input;
    this.calls.push({ name, input });
    switch (name) {
      case "ListMicrovmImagesCommand":
        return input.nextToken
          ? { items: [{ name: "img", imageArn: `${ARN}new`, state: "UPDATED" }] }
          : { items: [{ name: "img", imageArn: `${ARN}old`, state: "DELETED" }], nextToken: "p2" };
      case "ListMicrovmImageVersionsCommand": {
        const active = { state: "SUCCESSFUL", status: "ACTIVE" };
        return {
          items: [
            { imageVersion: "10.0", ...active },
            { imageVersion: "2.0", ...active },
            { imageVersion: "9.0", ...active },
            { imageVersion: "11.0", state: "FAILED", status: "INACTIVE", stateReason: "Access denied" },
            { imageVersion: "12.0", state: "SUCCESSFUL", status: "INACTIVE" },
          ],
        };
      }
      case "RunMicrovmCommand":
        return { microvmId: "microvm-1", endpoint: "vm.example" };
      default:
        throw new Error(`unexpected ${name}`);
    }
  }
}

test("run refuses an inactive version and says why", async () => {
  const client = new ImageStub();
  const vms = new Microvms({ client, region: "us-west-2" });
  await assert.rejects(
    vms.run("img", { imageVersion: "11", wait: false }),
    (e: unknown) => e instanceof InvalidError && e.message === "img version 11.0 is INACTIVE and cannot be started: its build is FAILED: Access denied",
  );
  await assert.rejects(
    vms.run("img", { imageVersion: "12", wait: false }),
    (e: unknown) => e instanceof InvalidError && /img version 12.0 is INACTIVE and cannot be started: it was retired/.test(e.message),
  );
  assert.equal(client.calls.some((c) => c.name === "RunMicrovmCommand"), false);
  // Resolving finds inactive versions too: restoring one needs that.
  assert.equal(await vms.resolveImageVersion("img", "12"), "12.0");
});

test("a deleted image with the same name is skipped", async () => {
  const vms = new Microvms({ client: new ImageStub(), region: "us-west-2" });
  assert.equal(await vms.imageArn("img"), `${ARN}new`);
  await assert.rejects(vms.imageArn("other"), (e: unknown) => e instanceof InvalidError && /no MicroVM image named "other"/.test(e.message));
});

test("versions sort by number, and N means N.0", async () => {
  const vms = new Microvms({ client: new ImageStub(), region: "us-west-2" });
  assert.deepEqual(await vms.imageVersions("img"), ["2.0", "9.0", "10.0", "11.0", "12.0"]);
  assert.equal(await vms.resolveImageVersion("img", "10"), "10.0");
  assert.equal(await vms.resolveImageVersion("img", "2.0"), "2.0");
  await assert.rejects(vms.resolveImageVersion("img", "3"), (e: unknown) => e instanceof InvalidError && /has no version "3"; it has 2.0, 9.0, 10.0, 11.0, 12.0/.test(e.message));
});

test("run passes the resolved version, omits it by default, and refuses a missing one", async () => {
  const client = new ImageStub();
  const vms = new Microvms({ client, region: "us-west-2" });
  await vms.run("img", { wait: false });
  assert.equal("imageVersion" in (client.calls.at(-1)?.input ?? {}), false);
  const started = await vms.run("img", { imageVersion: "9", wait: false });
  const input = client.calls.at(-1)?.input ?? {};
  assert.equal(input.imageIdentifier, `${ARN}new`);
  assert.equal(started.imageArn, `${ARN}new`);
  assert.equal(input.imageVersion, "9.0");
  const before = client.calls.filter((c) => c.name === "RunMicrovmCommand").length;
  await assert.rejects(vms.run("img", { imageVersion: "4", wait: false }), InvalidError);
  assert.equal(client.calls.filter((c) => c.name === "RunMicrovmCommand").length, before);
});
