# SAM CLI plugin

`lmv` is also a plugin for the [AWS SAM CLI](https://github.com/aws/aws-sam-cli), meant to appear as `sam microvm`. SAM CLI asks the binary for its manifest:

```sh
lmv plugin-manifest
```

The manifest declares one command group, `microvm`, with lmv's commands under it.

## What plugin mode changes

When SAM CLI launches lmv, it passes a context file (`SAM_CONTEXT_FILE`, schema 1) that describes the project. lmv then takes from it:
- the Region and profile, so `--region` and `--profile` are not needed;
- the project's `samconfig` settings;
- the image: `lmv run MyImage` takes the template's logical ID, and with exactly one MicroVM image in the template the argument can be left out;
- the egress connectors the template's image declares, as defaults for `--egress-connector`.

Output follows SAM CLI's mode (`SAM_OUTPUT_MODE=json` means `--json`), and lmv stops cleanly on SAM CLI's stop signal.

You can try plugin mode without SAM CLI by passing a context file yourself, with `--context FILE` or `LMV_CONTEXT_FILE`.

## Status

The plugin side is implemented and tested through SAM CLI's own launcher. SAM CLI does not mount `sam microvm` yet, and does not yet write the template's MicroVM images into the context (the proposed `microvm_images` field, [design note](https://github.com/bnusunny/lmv/blob/main/docs/design/CONTEXT-SCHEMA-ADDITION.md)). Until it does, pass the image name to `lmv run`.
