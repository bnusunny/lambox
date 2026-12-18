# The base image

`ghcr.io/bnusunny/lambox-base` is the Lambda MicroVMs Amazon Linux 2023 image (`public.ecr.aws/lambda/microvms:al2023-minimal`) with `lambox-init` installed as `/usr/local/bin/lambox-init` and set as the entrypoint. It has no `CMD`.

```dockerfile
FROM ghcr.io/bnusunny/lambox-base:0
RUN dnf install -y git python3 && dnf clean all
# Optional: your app. lambox-init starts it and passes on the platform's hooks.
CMD ["/app/server"]
```

Build it with `lbx image build`. lbx sees the `FROM lambox-base` line and does not add the daemon, which the image already has.

## Tags

Each release pushes:

| Tag | Points at |
|---|---|
| `0.1.0` | That release. Never moves. |
| `0.0` | The newest `0.0.x`. |
| `0` | The newest `0.x`. |
| `latest` | The newest release. |

`ghcr.io/bnusunny/lambox-home` is published with the same tags. It is this image plus the tools for a [persistent home](persistent-home.md), and each version is built on the `lambox-base` of the same version.

Pin an exact version, or a digest, for builds you need to reproduce. The image is built for `linux/arm64` and `linux/amd64` with gzip layers, the only compression Lambda MicroVMs accepts.

## Without an app

With no `CMD`, the VM runs `lambox-init` alone. That is enough for `lbx exec`, `cp`, `ssh` and coding agents.

## With an app

Give the image a `CMD` and `lambox-init` supervises it:
- it starts the app with the daemon's own settings (`LAMBOX_INIT_*`) removed from its environment;
- it forwards the platform's lifecycle hooks (such as run, suspend, resume and terminate) to the app when you set `LAMBOX_INIT_APP_HOOK_PORT` to the port the app serves them on;
- by default it exits with the app's status, so the platform ends the VM when the app ends. `LAMBOX_INIT_ON_CHILD_EXIT=keep` keeps the daemon serving, so you can look inside.

The settings are listed under [Environment variables](../reference/environment.md#lambox-init).

## Copying lambox-init into another base

If your image starts from another base, copy the daemon from this one:

```dockerfile
FROM python:3.13-slim
COPY --from=ghcr.io/bnusunny/lambox-base:0 /usr/local/bin/lambox-init /usr/local/bin/lambox-init
ENTRYPOINT ["/usr/local/bin/lambox-init", "--"]
CMD ["python3", "-m", "http.server", "8080"]
```

`lambox-init` is a static binary, so it does not depend on the base's C library. `COPY --from` picks the architecture that matches the build. Non-Lambda bases have been tested with busybox; a glibc distribution base such as this one has not been tested on the platform yet.
