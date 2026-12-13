# Coding-agent image: Claude Code and Codex CLI (from npm, on AL2023's Node 22) and Kiro CLI,
# run by `lbx agent run` as the unprivileged user `agent` in a fenced session. Create it with
# additionalOsCapabilities ["ALL"] so lambox-init's root can fence sessions. Built by
# LAMBOX_INIT_VARIANT=agent build-init.sh. Never shipped.
FROM public.ecr.aws/lambda/microvms:al2023-minimal

RUN dnf install -y nodejs22 nodejs22-npm git iproute util-linux shadow-utils procps-ng \
        curl-minimal findutils unzip \
    && dnf clean all
# AL2023 names the binaries node-22 and npm-22; give them their usual names when needed.
RUN (command -v node || ln -s "$(ls /usr/bin/node-22* | head -1)" /usr/bin/node) \
    && (command -v npm || ln -s "$(ls /usr/bin/npm-22* | head -1)" /usr/bin/npm) \
    && node --version && npm --version
RUN npm install -g --prefix /usr/local @anthropic-ai/claude-code @openai/codex \
    && claude --version && codex --version
# Kiro's installer puts one binary in root's ~/.local/bin; move it where every user finds it.
RUN curl -fsSL https://cli.kiro.dev/install -o /tmp/kiro-install.sh \
    && bash /tmp/kiro-install.sh --force --no-modify-path </dev/null \
    && install -m 755 /root/.local/bin/kiro-cli /usr/local/bin/kiro-cli \
    && rm -rf /root/.local /tmp/kiro-install.sh \
    && kiro-cli --version
RUN useradd -m -u 1000 agent

COPY broker-shim.mjs /opt/lambox/broker-shim.mjs
COPY lambox-init /usr/local/bin/lambox-init
COPY lambox-probe /usr/local/bin/lambox-probe

ENV LAMBOX_INIT_APP_HOOK_PORT=9101

ENTRYPOINT ["/usr/local/bin/lambox-init", "--"]
CMD ["/usr/local/bin/lambox-probe", "--port", "9101"]
