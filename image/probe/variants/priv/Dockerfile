# Privileged-mode probe: the lambox-init smoke image plus the tools to inspect capabilities and to
# fence the metadata service: nft, iptables, ip, capsh, curl, ps, setpriv, and bpf-fence (a
# cgroup/connect BPF loader, compiled here from bpf-fence.c). Create it with
# additionalOsCapabilities ["ALL"] (LAMBOX_PROBE_CAPS='["ALL"]' create-image.sh). Built by
# LAMBOX_INIT_VARIANT=priv build-init.sh. Never shipped.
FROM public.ecr.aws/lambda/microvms:al2023-minimal

RUN dnf install -y nftables iptables-nft libcap curl-minimal procps-ng findutils iproute \
        util-linux gcc kernel-headers \
    && dnf clean all

COPY bpf-fence.c /tmp/bpf-fence.c
RUN gcc -O2 -Wall -o /usr/local/bin/bpf-fence /tmp/bpf-fence.c && rm /tmp/bpf-fence.c

COPY lambox-init /usr/local/bin/lambox-init
COPY lambox-probe /usr/local/bin/lambox-probe

ENV LAMBOX_INIT_APP_HOOK_PORT=9101

ENTRYPOINT ["/usr/local/bin/lambox-init", "--"]
CMD ["/usr/local/bin/lambox-probe", "--port", "9101"]
