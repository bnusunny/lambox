# Plugin context schema 1: `microvm_images` addition

Status: draft for review, 2026-12-09. The plugin side (section 6) is implemented in `lbx` (2026-12-10: `crates/lambox-plugin`, tested with a context SAM CLI wrote and through SAM CLI's launcher, `PLATFORM-FINDINGS.md`). The SAM CLI side (sections 2 to 4) is not: SAM CLI does not write `microvm_images` yet, so `lbx run` needs an image argument until it does.
Base: `samcli/lib/plugins/context_schema_v1.json` on the `feat/sam-dev-ldk` branch of a SAM CLI development checkout.
Context: research README §10 and §14.

## 1. Why, and why it stays inside schema 1

The context carries a `functions` inventory and nothing for `AWS::Serverless::MicrovmImage` or `AWS::Lambda::MicrovmImage`. A plugin such as `lbx` launched by `sam microvm run MyImage` would otherwise have to parse the template and read the stack itself, which is what the context exists to prevent.

The schema's own rule allows this: "within schema 1, fields are only ever ADDED, and optional; a plugin ignores fields it does not know." So:
- the schema number stays 1, and plugin manifests with `api: {min: 1, max: 1}` keep working;
- `microvm_images` is optional, defaults to an empty array, and `functions` stays required (it may be empty);
- `ldk` ignores it.

## 2. Schema fragment

Add under `properties`:

```json
"microvm_images": {
  "type": "array",
  "description": "Every MicrovmImage resource in the template's root stack. Absent or empty when there are none.",
  "items": {
    "type": "object",
    "required": ["logical_id", "resource_type"],
    "properties": {
      "logical_id": { "type": "string" },
      "resource_type": { "enum": ["AWS::Serverless::MicrovmImage", "AWS::Lambda::MicrovmImage"] },
      "name": { "type": ["string", "null"], "description": "The image's Name property when it is a literal string." },
      "physical_id": { "type": ["string", "null"], "description": "The deployed resource's physical id from the stack, as CloudFormation reports it. Null when not deployed or no stack." },
      "image_arn": { "type": ["string", "null"], "description": "The deployed image ARN when it can be determined from physical_id or the service, else null." },
      "latest_active_version": { "type": ["string", "null"], "description": "latestActiveImageVersion from GetMicrovmImage, best effort. Null when not deployed or not readable." },
      "code_uri": { "type": ["string", "null"], "description": "Absolute source directory of a Serverless image (CodeUri), else null." },
      "code_artifact": {
        "type": ["object", "null"],
        "description": "S3 location of the code package of a Lambda-type image, else null.",
        "properties": { "bucket": { "type": "string" }, "key": { "type": "string" } }
      },
      "dockerfile": { "type": ["string", "null"], "description": "Absolute path of the Dockerfile at the root of code_uri, if present." },
      "base_container_image": { "type": ["string", "null"], "description": "The FROM reference of the Dockerfile's final stage, exactly as written. SAM CLI does not interpret it." },
      "base_image_arn": { "type": ["string", "null"] },
      "base_image_version": { "type": ["string", "null"] },
      "architectures": { "type": "array", "items": { "enum": ["x86_64", "arm64"] } },
      "memory_mib": { "type": ["integer", "null"] },
      "additional_os_capabilities": { "type": "array", "items": { "type": "string" } },
      "egress_network_connectors": { "type": "array", "items": { "type": "string" }, "description": "Connector ARNs the image declares. ARNs only." },
      "hook_port": { "type": ["integer", "null"], "description": "The port the image declares for lifecycle hooks." }
    }
  }
}
```

Never carried, following the schema's existing rule: credentials, environment variable values, tags, or the build role's permissions. Environment variable names and values are left out entirely because an image's environment can hold secrets.

## 3. Field notes and what is not verified

| Field | Source | Verification state |
|---|---|---|
| `resource_type`, `logical_id`, `name`, `code_uri`, `base_image_arn`, `base_image_version` | The template. Property names `Name`, `CodeUri`, `BaseImageArn`, `BaseImageVersion` come from the test template on branch `feat-microvm` | Observed in that branch's test fixtures |
| `code_artifact` | `AWS::Lambda::MicrovmImage` `CodeArtifact` (the key the provider's `CODE_PROPERTY_KEYS` uses) | Key name observed. Inner shape (`bucket`, `key`) not verified |
| `architectures` | Mapped from `ARM_64` and `X86_64`, defaulting to `arm64`, as the existing provider does | The provider on `feat-microvm` accepts only `ARM_64` today. See research README §6 item 5 |
| `memory_mib`, `additional_os_capabilities`, `egress_network_connectors`, `hook_port` | `create-microvm-image` has `--resources`, `--additional-os-capabilities`, `--egress-network-connectors`, `--hooks` | CLI parameters observed. The CloudFormation and SAM property names and the shape of `--resources` and `--hooks` are not verified |
| `physical_id`, `image_arn` | CloudFormation `ListStackResources`. Whether the physical id is an ARN or a name is not known | Not verified. Hence two fields |
| `latest_active_version` | `GetMicrovmImage.latestActiveImageVersion` | Field observed in CLI output help |
| `dockerfile`, `base_container_image` | Read from `code_uri/Dockerfile` | Parsing rules below |

## 4. How SAM CLI fills it

Extend `build_context` in `samcli/lib/plugins/context.py`:
1. Reuse `SamMicrovmImageProvider` from branch `feat-microvm` of the `PRIVATE-aws-sam-cli` checkout. It already extracts `AWS::Serverless::MicrovmImage` and `AWS::Lambda::MicrovmImage` from the stacks, resolves `CodeUri`, and skips S3 code. The two branches (`feat/sam-dev-ldk` for plugins, `feat-microvm` for the provider) must be merged or rebased in a defined order. Open.
2. `physical_names` today lists only `AWS::Lambda::Function`. Add a pass over `AWS::Lambda::MicrovmImage` (and the SAM resource, which CloudFormation reports as `AWS::Lambda::MicrovmImage` after transform, if so; not verified) to fill `physical_id`.
3. If the template has a literal `Name` and no stack, confirm existence with `GetMicrovmImage` through `session.client("lambda-microvms")`, mirroring the function fallback. The same call fills `latest_active_version` and `image_arn`. Failures are logged at debug level and leave the fields null, as the function path does.
4. Parse the Dockerfile's `FROM` lines only far enough to return the final stage's base reference as written. Handle `AS` stage names, `--platform=`, build args left unexpanded (return the literal string), and a missing file (null). Do not resolve registries or evaluate `ARG`.
5. Validate the result against the JSON Schema, as `validate(context)` already does.

Requirement: the installed `boto3` must include the `lambda-microvms` service model. Not checked against SAM CLI's pin. If absent, steps 3 and the version lookup are skipped.

## 5. Example

```json
{
  "schema": 1,
  "command": {"path": ["microvm", "run"]},
  "project_root": "/work/app",
  "template": "/work/app/template.yaml",
  "region": "us-east-2",
  "profile": "dev",
  "stack_name": "app",
  "functions": [],
  "microvm_images": [
    {
      "logical_id": "Sandbox",
      "resource_type": "AWS::Serverless::MicrovmImage",
      "name": "my-sandbox",
      "physical_id": "my-sandbox",
      "image_arn": "arn:aws:lambda:us-east-2:123456789012:microvm-image:my-sandbox",
      "latest_active_version": "3",
      "code_uri": "/work/app/sandbox",
      "code_artifact": null,
      "dockerfile": "/work/app/sandbox/Dockerfile",
      "base_container_image": "public.ecr.aws/<alias>/lambox-base:1@sha256:...",
      "base_image_arn": "arn:aws:lambda:us-east-2:aws:microvm-image:al2023-1",
      "base_image_version": "0",
      "architectures": ["arm64"],
      "memory_mib": 2048,
      "additional_os_capabilities": [],
      "egress_network_connectors": [],
      "hook_port": 9100
    }
  ],
  "samconfig": {}
}
```
The ARN shape above is illustrative. The real image ARN format was not checked.

## 6. How `lbx` uses it

| Command | Reads |
|---|---|
| `run [IMAGE]` | When `IMAGE` matches a `logical_id`: run `image_arn`, else `physical_id`; refuse an image with neither as not deployed. `egress_network_connectors` become the VM's unless `--egress-connector` is typed. An `IMAGE` that matches no logical ID is an image name or ARN. With no `IMAGE`: the only entry; several are refused with their logical IDs, as `ldk` does for functions. `latest_active_version` is not used: lbx passes no `imageVersion`, so the platform picks the version (which one it picks is not checked) |
| every command | `region` and `profile` unless typed; `samconfig` for `run` (`idle_timeout`, `suspended_for`, `max_duration`, `payload`, `no_auto_resume`, `no_wait`, `egress_connector`, `image`) unless typed |
| `exec`, `cp`, `port-forward` | Nothing from the image once the MicroVM exists |
| `run` warnings | A `hook_port` other than 9100 (lambox-init's port), and a `dockerfile` that mentions neither `lambox-init` nor `lambox-base`: `exec`, `cp` and tunnels will not work on that image. The run goes ahead. Whether an image has the daemon is lbx's rule, not SAM CLI's |

Absent `microvm_images` means "not provided": `lbx run` then needs `IMAGE`. Callers other than SAM CLI pass a schema-1 file with `--context` or `LAMBOX_CONTEXT_FILE`.

## 7. Compatibility and tests

- Within schema 1 only. No schema number change, no manifest range change.
- A reader that predates the field sees an extra optional key and ignores it. A plugin that needs the field must treat absence as "not provided", never as "no images".
- SAM CLI tests: build a context from a template with one Serverless image, one Lambda-type image, an S3-coded image (skipped, as the provider skips it), and none; validate each against the JSON Schema.
- Plugin tests: parse a context SAM CLI really wrote (a checked-in fixture), as the `ldk` side does with `sam-context-v1.json`.
- Test a template with an unresolved intrinsic in `CodeUri` (the build branch warns on this) and with a multi-stage Dockerfile.

## 8. Open points

- The CloudFormation property names for memory, hooks, capabilities and connectors.
- Whether the physical id is an ARN or a name, and the image ARN format.
- Merge order of `feat/sam-dev-ldk` and `feat-microvm`.
- Whether `latest_active_version` is worth a network call on every plugin launch. A lazy option: leave it null and let the plugin ask.
