# Images

A MicroVM starts from an image version that the platform builds from a Dockerfile. lbx packages the build context, asks for the build, and waits for it.

## The commands

```sh
lbx image init ./my-image          # a starter Dockerfile with lambox-init as the entrypoint
lbx image build ./my-image --name my-image \
  --build-role arn:aws:iam::123456789012:role/lambox-build-role \
  --bucket my-artifact-bucket \
  --lambox-init ./lambox-init
lbx image list                     # your images; --managed lists the platform's bases
lbx image get my-image
lbx image versions my-image
lbx image logs my-image --follow   # the build log from CloudWatch
lbx image retire my-image 1        # a retired version cannot be started
lbx image restore my-image 1
lbx image delete my-image          # or --version V; asks first unless --yes
```

Building again with the same `--name` makes a new version. Versions are named `1.0`, `2.0` and so on, and `1` means `1.0` wherever a version is asked for.

## Getting lambox-init into the image

The image must run `lambox-init` as its entrypoint. There are two ways:

- **From the base image.** `FROM ghcr.io/bnusunny/lambox-base:<version>` and build as usual: lbx knows the base image has the daemon, so it needs no `--lambox-init` and prints no warning. See [The base image](base-image.md).
- **Copied in by lbx.** The Dockerfile from `lbx image init` has `COPY lambox-init /usr/local/bin/lambox-init`. `lbx image build` puts the binary into the build context from `--lambox-init PATH` or `LAMBOX_INIT_BIN`. A release carries it for both architectures (`lambox-init-aarch64-unknown-linux-musl.tar.gz` and `lambox-init-x86_64-unknown-linux-musl.tar.gz`). lbx currently accepts only the static aarch64 build (a known limit, to be lifted), so it builds arm64 images only.

## What `build` does

1. Reads the directory, honouring `.dockerignore`. Symbolic links are refused, and the context may be at most 512 MiB.
2. Adds `lambox-init`, unless `--no-lambox-init` or the Dockerfile is `FROM lambox-base`.
3. Zips it the same way every time and uploads it to `s3://BUCKET/PREFIX/NAME/<sha256>.zip`. An identical upload is skipped.
4. Creates the image, or a new version of it, with `lambox-init`'s lifecycle hooks on port 9100.
5. Waits for both Graviton builds. On a failure it prints each build's reason and the end of the build log.

Options for the image itself: `--memory` (minimum MiB, default 512), `--env KEY=VALUE`, `--egress-connector ARN`, `--privileged` (`additionalOsCapabilities: ["ALL"]`, needed for [coding agents](agents.md)), `--base-image ARN`, `--kms-key`, `--tag`, `--description`. `--no-wait` returns once the platform has the request.

## The build role

The role must be trusted by `lambda.amazonaws.com`. It needs `s3:GetObject` on the upload prefix, and `logs:CreateLogGroup`, `CreateLogStream` and `PutLogEvents` on `/aws/lambda-microvms/*`. The [quickstart](../quickstart.md) creates one. lbx never creates roles or buckets itself. `LAMBOX_BUILD_ROLE` and `LAMBOX_IMAGE_BUCKET` can stand in for the flags.

## Platform limits worth knowing

- Layers must be gzip; zstd is not supported.
- The base can be any image the build can pull: the Lambda base, a public ECR or GHCR image, or a plain distribution image. Private registries need permissions on the build role.
- A build takes about 100 seconds.
