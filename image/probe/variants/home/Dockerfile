# Home e2e image: lambox-init from this commit as the entrypoint (no app), plus what a persistent
# home needs, the same packages as image/home/Dockerfile. image/home builds from the published
# lambox-base, which has the last release's daemon; this one tests the daemon of the commit.
# Built with `--privileged` (mounting needs it) by .github/workflows/e2e.yml. Never shipped.
FROM public.ecr.aws/lambda/microvms:al2023-minimal

RUN dnf install -y amazon-efs-utils nfs-utils stunnel openssl util-linux tar zstd gzip \
 && rpm -q amazon-efs-utils \
 && rpm -ql amazon-efs-utils | grep -q mount.s3files \
 && command -v setpriv && command -v tar && command -v zstd \
 && dnf clean all

COPY lambox-init /usr/local/bin/lambox-init

ENTRYPOINT ["/usr/local/bin/lambox-init", "--"]
