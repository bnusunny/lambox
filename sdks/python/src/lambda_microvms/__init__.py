"""Python SDK for AWS Lambda MicroVMs.

- `Microvms`: the control plane (run, get, list, suspend, resume, terminate), over boto3.
- `Daemon`: the client for the `lmv-init` daemon in a VM: commands with output that follows
  reconnects, files and tar, and TCP tunnels.
- `lambda_microvms.aio`: the same operations for asyncio (`AsyncMicrovms`, `AsyncDaemon`).

Access to a VM's daemon is the IAM permission `CreateMicrovmAuthToken` on that VM; the daemon
has no token of its own. Any VM whose image runs `lmv-init` can be used, whoever started it.

    from lambda_microvms import Microvms
    vms = Microvms(region="us-west-2")
    vm = vms.run("my-image")
    d = vms.daemon(vm.microvm_id)
    print(d.run(["uname", "-a"]).stdout)
    vms.terminate(vm.microvm_id)
"""

from . import _types as types
from .control import RUN_HOOK_PAYLOAD_MAX, Info, Microvms, Started
from .daemon import (
    DAEMON_PORT,
    PROTO_VERSION,
    CommandResult,
    Daemon,
    ExecFollower,
    ExecStream,
    Exit,
    Gap,
    Offsets,
    PortForward,
    Stderr,
    Stdout,
    Tunnel,
    exit_status,
)
from .errors import (
    ApiError,
    AwsError,
    HttpError,
    InvalidError,
    LmvError,
    ProtocolMismatch,
    TransportError,
)

__version__ = "0.0.1"

__all__ = [
    "DAEMON_PORT",
    "PROTO_VERSION",
    "RUN_HOOK_PAYLOAD_MAX",
    "ApiError",
    "AwsError",
    "CommandResult",
    "Daemon",
    "ExecFollower",
    "ExecStream",
    "Exit",
    "Gap",
    "HttpError",
    "Info",
    "InvalidError",
    "LmvError",
    "Microvms",
    "Offsets",
    "PortForward",
    "ProtocolMismatch",
    "Started",
    "Stderr",
    "Stdout",
    "TransportError",
    "Tunnel",
    "exit_status",
    "types",
]
