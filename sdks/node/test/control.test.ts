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
