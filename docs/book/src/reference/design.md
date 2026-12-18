# Design documents

The design notes live in [`docs/design`](https://github.com/bnusunny/lambox/tree/main/docs/design). They record why lbx works the way it does and what was measured on the platform. Where a note and the code disagree, the code wins; most notes end with a section on where the build differs from the design.

| Document | Covers |
|---|---|
| [`PROTOCOL-DRAFT.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/PROTOCOL-DRAFT.md) | The wire protocol between the clients and `lambox-init`. |
| [`SUPERVISOR-AND-HOOKS.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/SUPERVISOR-AND-HOOKS.md) | `lambox-init` as the entrypoint: app supervision and hook forwarding. |
| [`IMAGES.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/IMAGES.md) | `lbx image`: building and managing MicroVM images. |
| [`EXEC-ONE-REQUEST.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/EXEC-ONE-REQUEST.md) | A design, not built: starting and streaming a command on one WebSocket, one request instead of three. |
| [`LBX-SYNC.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/LBX-SYNC.md) | `lbx sync`: a one-way push of local changes, with `--watch`, and the daemon's manifest and remove routes. |
| [`CREDENTIAL-BROKER.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/CREDENTIAL-BROKER.md) | Sessions, network fences and brokered AWS and git credentials. |
| [`S3-FILES.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/S3-FILES.md) | `lbx run --home`: a persistent home on S3 Files, overlay and tar layouts, flush and restore. |
| [`REMOTE-EXECUTOR.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/REMOTE-EXECUTOR.md) | A sketch, not built: the agent runs outside and the VM runs its tools. |
| [`VIRTUAL-FUNCTIONS.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/VIRTUAL-FUNCTIONS.md) | A design, not built: typed calls from a VM to Lambda with credentials kept out of reach. |
| [`CONTEXT-SCHEMA-ADDITION.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/CONTEXT-SCHEMA-ADDITION.md) | The `microvm_images` addition to SAM CLI's plugin context. |
| [`WORKSPACE-AND-RELEASE.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/WORKSPACE-AND-RELEASE.md) | Crate layout, versioning and the release plan. |
| [`NAMING.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/NAMING.md) | Names and their status. |
| [`TEST-PLAN.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/TEST-PLAN.md) | Live tests for platform assumptions. |
| [`PLATFORM-FINDINGS.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/PLATFORM-FINDINGS.md) | What those tests measured. |
