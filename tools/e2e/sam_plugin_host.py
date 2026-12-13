"""Run SAM CLI's own plugin host code against lbx, without a `sam microvm` command.

SAM CLI's plugin launcher (`samcli/lib/plugins/launch.py`) and context builder
(`samcli/lib/plugins/context.py`) exist on its `feat/sam-dev-ldk` branch, but nothing mounts
`sam microvm` yet. This script calls them the way `samcli/lib/dev/ldk.py` does for `sam dev`:
check the manifest's api range, split SAM CLI's own options out of argv, build the context,
launch the plugin with the SAM_* environment, forward SIGTERM, delete the context file.

  context  print the context SAM CLI builds for `sam microvm <cmd>` in a project, after
           validating it against SAM CLI's schema (how crates/lambox-plugin's fixture was made)
  launch   run `sam microvm <cmd> <args>` as SAM CLI would, and exit with lbx's status.
           --images FILE adds a `microvm_images` array to the context, standing in for the
           proposed schema addition SAM CLI does not write yet.

    python sam_plugin_host.py --sam-cli ~/src/aws-sam-cli context --project DIR run
    python sam_plugin_host.py --sam-cli ~/src/aws-sam-cli launch --project DIR --lbx BIN \
        [--images FILE] run [ARGS...]

Needs a Python that has SAM CLI's dependencies; the SAM CLI source is put first on sys.path.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--sam-cli", required=True, help="a SAM CLI checkout with samcli/lib/plugins")
    sub = parser.add_subparsers(dest="mode", required=True)
    ctx = sub.add_parser("context")
    ctx.add_argument("--project", required=True)
    ctx.add_argument("command", help="the lbx subcommand, e.g. run")
    ctx.add_argument("args", nargs=argparse.REMAINDER)
    launch_p = sub.add_parser("launch")
    launch_p.add_argument("--project", required=True)
    launch_p.add_argument("--lbx", required=True)
    launch_p.add_argument("--images", help="JSON file with a microvm_images array to add to the context")
    launch_p.add_argument("command")
    launch_p.add_argument("args", nargs=argparse.REMAINDER)
    a = parser.parse_args()

    sys.path.insert(0, os.path.abspath(a.sam_cli))
    from samcli.lib.plugins import context as plugin_context
    from samcli.lib.plugins import launch

    project = os.path.abspath(a.project)
    command_path = ["microvm", a.command]
    opts = plugin_context.split_host_options(a.args)
    context, env = plugin_context.build_context(command_path, project, opts)
    plugin_context.validate(context)

    if a.mode == "context":
        print(json.dumps(context, indent=1, default=str))
        return 0

    manifest = json.loads(subprocess.run([a.lbx, "plugin-manifest"], capture_output=True, text=True, check=True).stdout)
    launch.check_api(manifest, "lbx")
    if a.images:
        with open(a.images) as f:
            context["microvm_images"] = json.load(f)
    return launch.run([a.lbx, a.command, *opts.rest], command_path, project, context, env, output=opts.output)


if __name__ == "__main__":
    raise SystemExit(main())
