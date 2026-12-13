# MicroVM images from the CLI: `lbx image`

Status: built 2026-12-11 (`crates/lambox/src/{image,package}.rs`, `crates/lbx/src/image.rs`), and measured live: `tools/e2e/image_probe.py`, 21 of 21 (`PLATFORM-FINDINGS.md`, "`lbx image`"). §11 lists where the build differs from the design below.

Related: `WORKSPACE-AND-RELEASE.md` §4 (the published base image), `CONTEXT-SCHEMA-ADDITION.md` (images declared in a SAM template), `PLATFORM-FINDINGS.md` (image build measurements).

## 1. Problem

`lbx` starts and drives VMs but cannot make the images they start from. Every image so far, `lmv-agents-arm64` included, came from two probe scripts:
- `image/probe/build-init.sh` cross-compiles `lambox-init` and zips it with a Dockerfile.
- `image/probe/create-image.sh` takes a zip already uploaded to S3, calls `CreateMicrovmImage` with lbx's hook settings, and polls until the build ends.

Listing, versions and deletion are `aws lambda-microvms` by hand. The inputs are environment variables and an S3 path typed by hand, and a failed build is diagnosed by finding the right CloudWatch log group. That is enough for probes, but not for anyone else.

## 2. Goals and non-goals

Goals:
- One command from a directory with a Dockerfile to a built image that `lbx run` and `lbx agent run` can start, and the same command again for a new version.
- See an image's versions and builds, and why a build failed, without leaving `lbx`.
- Retire, and delete, versions and images.

Non-goals:
- Creating IAM roles or S3 buckets. `lbx` takes them as inputs and says which permissions they need (§7). Role creation is the account owner's step, as for the execution and session roles.
- Replacing the template path. A SAM project declares its images in the template, and SAM CLI builds and deploys them (`CONTEXT-SCHEMA-ADDITION.md`). `lbx image` is for working without a template: probes, agent images, and trying a Dockerfile before it goes in one.
- Building the container image locally. The platform builds from the Dockerfile; `lbx` packages the build context and asks for the build.

## 3. Platform facts this relies on

From the SDK model (`aws-sdk-lambdamicrovms` 1.26) and `PLATFORM-FINDINGS.md`:
- `CreateMicrovmImage` takes a name, a base image ARN (and optionally its version), a build role, a code artifact (an S3 URI of a zip that holds the build context), CPU configurations, minimum memory, `additionalOsCapabilities`, hooks, environment variables, egress connectors, logging, a KMS key and tags.
- `UpdateMicrovmImage` takes the same fields with PUT semantics (every required field each time) and builds a new version.
- Versions: `ListMicrovmImageVersions`, `GetMicrovmImageVersion`, `DeleteMicrovmImageVersion`, and `UpdateMicrovmImageVersion`, which sets a version's status to `ACTIVE` or `INACTIVE`.
- Builds: each version has one build per Graviton generation (3 and 4), with a state (`PENDING`, `IN_PROGRESS`, `SUCCESSFUL`, `FAILED`) and a reason (`ListMicrovmImageBuilds`, `GetMicrovmImageBuild`).
- `RunMicrovm` takes an optional `imageVersion`.
- Image states: `CREATING`, `CREATED`, `CREATE_FAILED`, `UPDATING`, `UPDATED`, `UPDATE_FAILED`, `DELETING`, `DELETED`, `DELETE_FAILED`. `GetMicrovmImage` takes the ARN, not the name (measured 2026-12-09).
- A build took about 107 s, two in parallel about the same. The applied quota is 10 concurrent builds in `us-west-2`.
- A build whose `/ready` hook fails ends `CREATE_FAILED` with "MicroVM terminated during the ready lifecycle hook", and the image's own log lines are in its CloudWatch log group, `/aws/lambda-microvms/<name>`.
- The build role's credentials are what the metadata service serves during the build. Anything cached before the snapshot keeps that identity (another team's notes, `PLATFORM-FINDINGS.md`).
- The platform builds and runs images for both `ARM_64` and `X86_64` (`PLATFORM-FINDINGS.md`, T15). `lbx image build --arch` picks one (default `arm64`).

## 4. Commands

All take the global `--region`, `--profile` and `--json`.

| Command | What it does |
|---|---|
| `lbx image init DIR` | Writes a starter `Dockerfile` into `DIR`: the platform's base, `lambox-init` copied in, `ENTRYPOINT ["/usr/local/bin/lambox-init", "--"]`, and a placeholder `CMD`. Refuses to overwrite one. |
| `lbx image build DIR --name NAME` | Packages `DIR`, uploads it, creates the image or (when it exists) builds a new version, waits, and reports (§5). |
| `lbx image list` | The account's images: name, state, latest active version, latest failed version, updated. `--managed` lists the platform's base images instead. |
| `lbx image get NAME` | One image, with its latest version's builds and their reasons. |
| `lbx image versions NAME` | Every version: number, state, status (`ACTIVE`/`INACTIVE`), created, reason. |
| `lbx image logs NAME [--since MINUTES] [--follow]` | The image's log lines from CloudWatch, from the last hour by default. (`--version` waits on open point 1.) |
| `lbx image retire NAME VERSION` / `lbx image restore NAME VERSION` | Set a version `INACTIVE` / `ACTIVE`. |
| `lbx image delete NAME [--version V]` | Delete a version, or the whole image. Asks first unless `--yes`, and names any running VMs started from it. |

`lbx run` gains `--image-version V`, passed to `RunMicrovm`, so a known-good version can be pinned while a new one is tried. Versions are named `1.0`, `2.0`, ... (measured); every command that takes one also accepts `1` for `1.0`.

## 5. `lbx image build`

```
lbx image build DIR --name NAME
    [--memory MIB]              default 512
    [--privileged]              additionalOsCapabilities ["ALL"]: needed for sessions (`lbx agent run`)
    [--env KEY=VALUE]...        baked into the image
    [--egress-connector ARN]... the image's build-time and default egress
    [--base-image ARN] [--base-image-version V]   default the platform's al2023 base
    [--description TEXT] [--tag KEY=VALUE]... [--kms-key ARN]
    [--lambox-init PATH | --no-lambox-init]
    --build-role ARN            or LAMBOX_BUILD_ROLE
    --bucket NAME [--prefix P]  or LAMBOX_IMAGE_BUCKET; prefix default "lambox-images"
    [--no-wait]
```

Steps, each printed as a line (`--json`: one event each):
1. **Check the directory.** It must hold a `Dockerfile`. If the Dockerfile does not mention `lambox-init`, warn: the image will build, but the platform's hooks on port 9100 will have nothing to answer them, and `/ready` fails the build (`PLATFORM-FINDINGS.md`).
2. **Add `lambox-init`** to the build context as `./lambox-init`, for the Dockerfile's `COPY lambox-init /usr/local/bin/lambox-init`. It comes from `--lambox-init PATH`, else `LAMBOX_INIT_BIN`, else (once releases exist) the release asset matching this `lbx`'s version, downloaded and checked against its published digest. `lbx` reads the file's ELF header and refuses it unless it is aarch64 and statically linked (no `PT_INTERP`, no `DT_NEEDED`): a dynamically linked binary cannot run in the guest. `--no-lambox-init` skips this step, for a Dockerfile that gets `lambox-init` itself (`FROM` the published base image, §8).
3. **Package** the directory as a deterministic zip: entries sorted, fixed timestamps and modes, so the same tree gives the same bytes. Skipped paths: those `.dockerignore` lists (its common forms: names, globs, `!` exceptions), and always `.git`. The zip's SHA-256 names the S3 object, `s3://BUCKET/PREFIX/NAME/<sha256>.zip`, and the upload is skipped when that object exists. The size is printed; a context over 512 MiB is refused before uploading (the platform's own limit is not documented, §9).
4. **Create or update.** `GetMicrovmImage` for `NAME`: if none exists, `CreateMicrovmImage`; otherwise `UpdateMicrovmImage` with the full field set (PUT semantics). The hooks are lambox-init's, fixed and not flags: port 9100, `run`, `resume`, `suspend` and `terminate` enabled with 60 s timeouts, `ready` and `validate` enabled with 300 s. The SDK gives each request its own client token, kept across its retries. (A token derived from the zip's digest and the flags was tried and is wrong, §11.)
5. **Wait**, unless `--no-wait`. Poll the image every 5 s, and its version's builds, printing state changes: `version 3: build graviton3 IN_PROGRESS`, then `SUCCESSFUL` or `FAILED: <reason>`. On failure, print the last 40 lines of the build's log (`lbx image logs`) and exit 1.
6. **Report**: image ARN, version, the two builds' states and durations, and the command to start it: `lbx run NAME` (or `--image-version V`).

What the flags do not offer, and why:
- Hooks other than lambox-init's: an `lbx` image is one whose entrypoint is `lambox-init`, and the daemon owns the hook port.
- `--arch arm64|x86_64` (default `arm64`): the CPU configuration of the build. The `lambox-init` check is for that architecture and a mismatch names both.

## 6. Code layout

- `crates/lambox` (the Rust SDK) gains image calls on `Microvms`: `create_image`, `update_image`, `get_image`, `list_images`, `list_managed_images`, `list_image_versions`, `list_image_builds`, `set_image_version_status`, `delete_image`, `delete_image_version`, and `wait_image`. An `ImageSpec` struct holds the request fields, with `ImageSpec::lambox(...)` filling in lambox-init's hooks, so the CLI and SDK users build the same request.
- A `package` module in the same crate does steps 1 to 3: the ELF check, `.dockerignore`, the deterministic zip and its digest. It has no AWS calls, so it is unit-tested on its own.
- `crates/lbx/src/image.rs` holds the commands.
- The Python and Node SDKs get the image calls later. Agent and probe images are the first users, and those are made from the CLI.
- `image/probe/create-image.sh` and `build-init.sh` stay for the probe variants until `lbx image build` has replaced them in the probes. The agent image moves to `image/agent/`, built with `lbx image build image/agent --name lambox-agents --privileged`.

## 7. Permissions

The caller (the person or CI running `lbx image`):
- `lambda:CreateMicrovmImage`, `UpdateMicrovmImage`, `GetMicrovmImage`, `ListMicrovmImages`, `ListManagedMicrovmImages`, `ListMicrovmImageVersions`, `GetMicrovmImageVersion`, `UpdateMicrovmImageVersion`, `ListMicrovmImageBuilds`, `GetMicrovmImageBuild`, `DeleteMicrovmImage`, `DeleteMicrovmImageVersion`;
- `iam:PassRole` on the build role;
- `s3:PutObject` and `s3:GetObject` (for the exists check) on `BUCKET/PREFIX/*`;
- `logs:FilterLogEvents` on `/aws/lambda-microvms/*`, for `logs` and failure output;
- `lambda:ListMicrovms`, for `delete`'s running-VM check.

The build role: trusted by `lambda.amazonaws.com`, with `s3:GetObject` on the artifact prefix and `logs:CreateLogGroup`, `CreateLogStream` and `PutLogEvents` on `/aws/lambda-microvms/*`. `image/probe/iam/build-role-trust.json` and `build-role-policy.json` are the role every probe image was built with. For a private ECR base image it also needs ECR read (untested, `PLATFORM-FINDINGS.md`).

`lbx` documents both and checks neither in advance; an `AccessDenied` is printed with the action it names.

## 8. With a published base image

Once the base image is published (`WORKSPACE-AND-RELEASE.md` §4), a Dockerfile starts `FROM <registry>/lambox-base:<version>` and gets `lambox-init` without a `COPY`. Each release now pushes `ghcr.io/bnusunny/lambox-base` (`image/base/Dockerfile`, `.github/workflows/image.yml`) for arm64 and amd64 with gzip layers. A MicroVM image build pulls it from GHCR (`PLATFORM-FINDINGS.md`, T16). Until `lbx image build` detects the base, pass `--no-lambox-init` and ignore its warning. Then:
- `lbx image init` writes that `FROM` line, pinned by digest, instead of the `COPY`.
- `lbx image build` detects the base in the `FROM` line and skips step 2.
- Step 2 stays for Dockerfiles with their own base (`COPY --from` the published image also works, test plan T14).

## 9. Open points

1. **Build log streams:** the log group is known, but not how a build's streams are named or whether they identify the version and chipset. `logs` filters by time window until that is measured.
2. **What `INACTIVE` does:** answered (§11): `RunMicrovm` refuses an inactive version. Whether running VMs from it are affected is not measured.
3. **Artifact size:** the platform's limit on the zip is not documented. The 512 MiB refusal is a guess, to be replaced by the measured limit.
4. **Updates under running VMs:** whether a running VM is affected by a new version or a deleted one. Expected not, since VMs restore from a version's snapshot; to be measured.
5. **Egress at build time:** `CreateMicrovmImage` added `INTERNET_EGRESS` when none was named (measured). Whether `--egress-connector` limits what the build can download, and whether the build's egress and the VMs' default egress are the same setting.
6. **x86_64:** the platform builds `X86_64` images (`PLATFORM-FINDINGS.md`, T15), and `lbx image build --arch x86_64` builds one, checking that `lambox-init` is an x86_64 static binary.

## 10. Testing

- Unit: the ELF check (a static binary of the image's architecture accepted; dynamic, the other architecture and non-ELF refused), `.dockerignore` handling, zip determinism (the same tree twice gives the same digest; a changed file changes it), the request `ImageSpec::lbx` builds (hooks and fields compared with a recorded `create-image.sh` request), state-change printing, and the `delete` prompt.
- Live, in the test account (`tools/e2e/image_probe.py`):
  - `init`, edit the `CMD`, `build` → `CREATED`, `lbx run` and `exec`;
  - change a file, `build` again → version 2, the same command `UPDATED`;
  - `run --image-version 1`;
  - a Dockerfile whose app exits → `FAILED` with the reason and log lines printed, exit 1;
  - `retire` version 1, then `run --image-version 1` (open point 2);
  - `delete --version 1`, then `delete`.
- Then the agent image rebuilt with `lbx image build`, and `lbx agent run` on it, before the probe scripts are retired.

## 11. As built and measured (2026-12-11)

`tools/e2e/image_probe.py`, 21 of 21 on the sixth run. Where the build or the platform differs from the design above:

- **Version names** are `1.0`, `2.0`, ..., and `ListMicrovmImageVersions` returns them newest first. `lbx` sorts them by their numbers and resolves what the user typed (`1` finds `1.0`) before any version call: `UpdateMicrovmImageVersion` answered success for a version that does not exist (`1`) and changed nothing.
- **Client tokens:** the design's token derived from the request was wrong. Rebuilding a context whose image had been deleted sent the same token, and `CreateMicrovmImage` answered `ResourceNotFoundException` for the deleted image instead of creating a new one, every time, minutes later too. The SDK's own per-call token is used instead.
- **Deleted images stay listed** as `DELETED` for a while. Name lookups skip them, so a deleted image's name can be built again at once.
- **Open point 2, answered:** `RunMicrovm` refuses an `INACTIVE` version ("No active version found ... version 1.0"); `restore` makes it usable again.
- **The last version** cannot be deleted on its own ("This is the last version. Please delete the entire image"); `delete` without `--version` does that.
- **A failed build** reported, for both Graviton builds, "MicroVM terminated during the ready lifecycle hook. Please check your CloudWatch logs for failure reason.", and the image's own output was in its log group: `build` prints both, and `logs` finds the same lines.
- **Timing:** each build took 103 s from the request to `CREATED` or `UPDATED` (both builds `PENDING`, then `IN_PROGRESS` after about 6 s); a failing build took about 92 s to `CREATE_FAILED`.
- **Not built:** `lbx image logs --version`, the release-asset download of `lambox-init` (there are no releases yet), and `lbx image init`'s published-base variant (§8). Open points 1 and 3 to 6 stand.
