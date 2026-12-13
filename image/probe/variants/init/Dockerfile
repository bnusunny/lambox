# lambox-init smoke image: the daemon is the entrypoint and owns the hook port (9100), and the
# probe runs as the app on 9101 with its own hook routes, so the probe records every hook the
# daemon forwards. Built by build-init.sh. Never shipped.
FROM public.ecr.aws/lambda/microvms:al2023-minimal

COPY lambox-init /usr/local/bin/lambox-init
COPY lambox-probe /usr/local/bin/lambox-probe

ENV LAMBOX_INIT_APP_HOOK_PORT=9101

ENTRYPOINT ["/usr/local/bin/lambox-init", "--"]
CMD ["/usr/local/bin/lambox-probe", "--port", "9101"]
