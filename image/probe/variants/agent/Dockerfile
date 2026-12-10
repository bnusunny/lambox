# Coding-agent prototype: Claude Code (from npm, on AL2023's Node 22) running as an unprivileged
# user `agent`, calling Bedrock with credentials from broker-shim.mjs. Create it with
# additionalOsCapabilities ["ALL"] so lmv-init's root can fence the metadata service. Built by
# LMV_INIT_VARIANT=agent build-init.sh. Never shipped.
FROM public.ecr.aws/lambda/microvms:al2023-minimal

RUN dnf install -y nodejs22 nodejs22-npm git iproute util-linux shadow-utils procps-ng \
        curl-minimal findutils \
    && dnf clean all
# AL2023 names the binaries node-22 and npm-22; give them their usual names when needed.
RUN (command -v node || ln -s "$(ls /usr/bin/node-22* | head -1)" /usr/bin/node) \
    && (command -v npm || ln -s "$(ls /usr/bin/npm-22* | head -1)" /usr/bin/npm) \
    && node --version && npm --version
RUN npm install -g --prefix /usr/local @anthropic-ai/claude-code && claude --version
RUN useradd -m -u 1000 agent

COPY broker-shim.mjs /opt/lmv/broker-shim.mjs
COPY lmv-init /usr/local/bin/lmv-init
COPY lmv-probe /usr/local/bin/lmv-probe

ENV LMV_INIT_APP_HOOK_PORT=9101

ENTRYPOINT ["/usr/local/bin/lmv-init", "--"]
CMD ["/usr/local/bin/lmv-probe", "--port", "9101"]
