"""Command line: `python -m lambox_probe_driver <command>`.

check   run the checks against a URL, or against a probe in a MicroVM (needs boto3)
local   start lambox-probe on this machine and run the checks against it
state   print the probe's /_probe/state
seen    print what the probe recorded (hooks, requests, WebSocket opens and closes)
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import urllib.request
from typing import List, Optional

from .checks import CHECKS, Options, Result, run_checks
from .target import AwsTarget, StaticTarget, Target


def _csv_ints(text: str) -> List[int]:
    return [int(part) for part in text.split(",") if part]


def _target_from(args) -> Target:
    if getattr(args, "microvm_id", None):
        import boto3  # imported here so local runs need no AWS libraries

        session = boto3.Session(profile_name=args.profile, region_name=args.region)
        client = session.client("lambda-microvms")
        return AwsTarget(client, args.microvm_id, args.port)
    headers = dict(h.split("=", 1) for h in (args.header or []))
    return StaticTarget(args.url, headers)


def _print(results: List[Result], as_json: bool) -> int:
    if as_json:
        print(json.dumps([r.__dict__ for r in results], indent=2))
    else:
        width = max((len(r.id) for r in results), default=0)
        for r in results:
            print(f"{'PASS' if r.ok else 'FAIL'}  {r.id:<{width}}  {r.detail}")
    return 0 if all(r.ok for r in results) else 1


def _options(args) -> Options:
    opts = Options()
    if args.sizes:
        opts.sizes = _csv_ints(args.sizes)
    opts.idle_seconds = args.idle_seconds
    return opts


def _add_check_args(p: argparse.ArgumentParser) -> None:
    p.add_argument("--only", help="comma-separated check ids: " + ", ".join(CHECKS))
    p.add_argument("--sizes", help="comma-separated upload and download sizes in bytes")
    p.add_argument("--idle-seconds", type=float, default=5.0)
    p.add_argument("--json", action="store_true")


def _cmd_check(args) -> int:
    only = args.only.split(",") if args.only else None
    return _print(run_checks(_target_from(args), _options(args), only), args.json)


def _spawn_probe(binary: str) -> "tuple[subprocess.Popen, str]":
    proc = subprocess.Popen([binary, "--port", "0"], stdout=subprocess.PIPE, text=True)
    line = proc.stdout.readline().strip() if proc.stdout else ""
    if not line.startswith("lambox-probe listening "):
        proc.kill()
        raise SystemExit(f"the probe did not start: {line!r}")
    return proc, "http://" + line.rsplit(" ", 1)[1]


def _cmd_local(args) -> int:
    proc, url = _spawn_probe(args.probe_bin)
    try:
        only = args.only.split(",") if args.only else None
        return _print(run_checks(StaticTarget(url), _options(args), only), args.json)
    finally:
        proc.terminate()
        proc.wait(timeout=10)


def _get_json(target: Target, path: str) -> dict:
    req = urllib.request.Request(target.base_url + path, headers=target.headers())
    with urllib.request.urlopen(req, timeout=30) as resp:  # noqa: S310 - the URL is operator supplied
        return json.load(resp)


def _cmd_state(args) -> int:
    print(json.dumps(_get_json(_target_from(args), "/_probe/state"), indent=2))
    return 0


def _cmd_seen(args) -> int:
    data = _get_json(_target_from(args), f"/_probe/seen?since={args.since}")
    if args.hooks_only:
        data["events"] = [e for e in data["events"] if e["kind"] == "hook"]
    print(json.dumps(data, indent=2))
    return 0


def _cmd_lifecycle(args) -> int:
    import boto3

    from . import lifecycle

    session = boto3.Session(profile_name=args.profile, region_name=args.region)
    client = session.client("lambda-microvms")
    image = lifecycle.image_arn(client, args.region, args.image)
    if args.test == "t9":
        result = lifecycle.t9_exit(client, args.region, image)
    elif args.test == "t10":
        result = lifecycle.t10_idle(args.region, args.profile, image, window=args.window)
    else:
        result = lifecycle.t12_resume(client, args.region, image)
    print(json.dumps(result, indent=2))
    return 0


def _add_target_args(p: argparse.ArgumentParser) -> None:
    p.add_argument("--url", help="base URL of a probe, for example http://127.0.0.1:9100")
    p.add_argument("--header", action="append", help="extra header NAME=VALUE (repeatable)")
    p.add_argument("--microvm-id", help="reach the probe inside this MicroVM (needs boto3)")
    p.add_argument("--port", type=int, default=9100, help="probe port inside the MicroVM")
    p.add_argument("--region")
    p.add_argument("--profile")


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(prog="lambox-probe-driver", description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("check", help="run the checks")
    _add_target_args(p)
    _add_check_args(p)
    p.set_defaults(fn=_cmd_check)

    p = sub.add_parser("local", help="start lambox-probe here and run the checks")
    default_bin = os.environ.get("LAMBOX_PROBE_BIN", os.path.join(os.path.dirname(__file__), "..", "..", "..", "target", "debug", "lambox-probe"))
    p.add_argument("--probe-bin", default=default_bin)
    _add_check_args(p)
    p.set_defaults(fn=_cmd_local)

    p = sub.add_parser("state", help="print /_probe/state")
    _add_target_args(p)
    p.set_defaults(fn=_cmd_state)

    p = sub.add_parser("seen", help="print what the probe recorded")
    _add_target_args(p)
    p.add_argument("--since", type=int, default=0)
    p.add_argument("--hooks-only", action="store_true")
    p.set_defaults(fn=_cmd_seen)

    p = sub.add_parser("lifecycle", help="start MicroVMs and run T9, T10 or T12 (costs money)")
    p.add_argument("test", choices=["t9", "t10", "t12"])
    p.add_argument("--image", required=True, help="probe image name or ARN")
    p.add_argument("--region", required=True)
    p.add_argument("--profile")
    p.add_argument("--window", type=float, default=240.0, help="T10: seconds to watch each VM")
    p.set_defaults(fn=_cmd_lifecycle)

    args = parser.parse_args(argv)
    if args.command in ("check", "state", "seen") and not (args.url or args.microvm_id):
        parser.error("give --url, or --microvm-id with --region")
    return args.fn(args)


if __name__ == "__main__":
    sys.exit(main())
