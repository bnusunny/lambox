# lmv base image: the Lambda MicroVMs Amazon Linux 2023 base with lmv-init as the entrypoint.
# Without a CMD the VM runs lmv-init alone, which is enough for `lmv exec`, `cp` and `ssh`.
# Give the image a CMD to run your app under lmv-init:
#
#   FROM ghcr.io/bnusunny/lmv-base:0
#   CMD ["/app/server"]
#
# Built for linux/arm64 and linux/amd64 by .github/workflows/image.yml, from a context that
# holds linux/<arch>/lmv-init (static musl builds).
FROM public.ecr.aws/lambda/microvms:al2023-minimal

ARG TARGETPLATFORM
COPY --chmod=0755 ${TARGETPLATFORM}/lmv-init /usr/local/bin/lmv-init

ENTRYPOINT ["/usr/local/bin/lmv-init", "--"]
