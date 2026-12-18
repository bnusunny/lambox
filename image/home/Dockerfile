# lambox home image: lambox-base plus what `lbx run --home` needs, so a VM can mount S3 Files and
# flush its home.
#
#   lbx image ensure image/home --name lambox-home --privileged \
#     --build-role "$LAMBOX_BUILD_ROLE" --bucket "$LAMBOX_IMAGE_BUCKET"
#
# --privileged (additionalOsCapabilities ["ALL"]) is required: mounting needs mount(2). lbx sees
# the FROM lambox-base line and adds no lambox-init. `lbx run --home` starts an image named
# lambox-home when no image is given.
FROM ghcr.io/bnusunny/lambox-base:0

# amazon-efs-utils (4.0.0 or later) provides mount.s3files; util-linux has setpriv, which drops
# CAP_DAC_READ_SEARCH for overlay mounts; tar and zstd write and read generations; the rest is
# what an overlay mount over NFS needs. strace, attr, lsof and psmisc are for looking inside a VM.
RUN dnf install -y amazon-efs-utils nfs-utils stunnel openssl util-linux tar zstd gzip \
        strace attr lsof psmisc \
 && rpm -q amazon-efs-utils \
 && rpm -ql amazon-efs-utils | grep -q mount.s3files \
 && command -v setpriv && command -v tar && command -v zstd \
 && dnf clean all
