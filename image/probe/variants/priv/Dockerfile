# Privileged-mode probe: the lmv-init smoke image plus the tools to inspect capabilities and to
# fence the metadata service by uid (nft, iptables, capsh, curl, ps). Create it with
# additionalOsCapabilities ["ALL"] (LMV_PROBE_CAPS='["ALL"]' create-image.sh). Built by
# LMV_INIT_VARIANT=priv build-init.sh. Never shipped.
FROM public.ecr.aws/lambda/microvms:al2023-minimal

RUN dnf install -y nftables iptables-nft libcap curl-minimal procps-ng findutils iproute \
    && dnf clean all

COPY lmv-init /usr/local/bin/lmv-init
COPY lmv-probe /usr/local/bin/lmv-probe

ENV LMV_INIT_APP_HOOK_PORT=9101

ENTRYPOINT ["/usr/local/bin/lmv-init", "--"]
CMD ["/usr/local/bin/lmv-probe", "--port", "9101"]
