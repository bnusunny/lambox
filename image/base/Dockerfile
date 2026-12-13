# lambox base image: the Lambda MicroVMs Amazon Linux 2023 base with lambox-init as the entrypoint.
# Without a CMD the VM runs lambox-init alone, which is enough for `lbx exec`, `cp` and `ssh`.
# Give the image a CMD to run your app under lambox-init:
#
#   FROM ghcr.io/bnusunny/lambox-base:0
#   CMD ["/app/server"]
#
# Built for linux/arm64 and linux/amd64 by .github/workflows/image.yml, from a context that
# holds linux/<arch>/lambox-init (static musl builds).
FROM public.ecr.aws/lambda/microvms:al2023-minimal

ARG TARGETPLATFORM
COPY --chmod=0755 ${TARGETPLATFORM}/lambox-init /usr/local/bin/lambox-init

ENTRYPOINT ["/usr/local/bin/lambox-init", "--"]
