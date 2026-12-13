# Probe image for the live platform tests (docs/design/TEST-PLAN.md). Never shipped.
#
# The build context is a zip made by build.sh: this file and the static lambox-probe binary for
# one architecture, both at the root.
FROM public.ecr.aws/lambda/microvms:al2023-minimal

COPY lambox-probe /usr/local/bin/lambox-probe

# T8: the platform should run ENTRYPOINT and CMD as one argument vector. The probe ignores the
# CMD words and logs them, and /_probe/state reports its argv.
ENTRYPOINT ["/usr/local/bin/lambox-probe", "--"]
CMD ["cmd-arg-1", "cmd-arg-2"]
