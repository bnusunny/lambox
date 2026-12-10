/**
 * Node.js SDK for AWS Lambda MicroVMs.
 *
 * - `Microvms`: the control plane (run, get, list, suspend, resume, terminate), over the AWS
 *   SDK's `LambdaMicrovmsClient`.
 * - `Daemon`: the client for the `lmv-init` daemon in a VM: commands with output that follows
 *   reconnects, files and tar, and TCP tunnels.
 *
 * Access to a VM's daemon is the IAM permission `CreateMicrovmAuthToken` on that VM; the daemon
 * has no token of its own. Any VM whose image runs `lmv-init` can be used, whoever started it.
 *
 *     import { Microvms } from "lambda-microvms";
 *     const vms = new Microvms({ region: "us-west-2" });
 *     const vm = await vms.run("my-image");
 *     const d = await vms.daemon(vm.microvmId);
 *     console.log((await d.run(["uname", "-a"])).stdout.toString());
 *     await vms.terminate(vm.microvmId);
 */

export * as types from "./types.js";
export { ProtocolValueError, type Codec } from "./model.js";
export { RUN_HOOK_PAYLOAD_MAX, Microvms, type Info, type MicrovmRunOptions, type Started } from "./control.js";
export {
  DAEMON_PORT,
  PROTO_HEADER,
  PROTO_VERSION,
  Daemon,
  ExecFollower,
  ExecStream,
  PortForward,
  TimeoutError,
  Tunnel,
  exitStatus,
  type Body,
  type CommandResult,
  type CommandSender,
  type ExecEvent,
  type Offsets,
  type RunOptions,
  type WriteOptions,
} from "./daemon.js";
export { ApiError, AwsError, HttpError, InvalidError, LmvError, ProtocolMismatch, TransportError } from "./errors.js";
