#!/usr/bin/env python3
"""Writes docs/book/src/reference/cli.md from `lmv --help` and every subcommand's help.

    python3 docs/book/cli_reference.py [--check] [--lmv PATH]

Without --lmv it runs `cargo run -q -p lmv --`. --check fails when the committed page differs
from what the binary prints, so CI catches a flag added without the docs following.
"""

import argparse
import os
import re
import subprocess
import sys
from pathlib import Path

PAGE = Path(__file__).resolve().parent / "src" / "reference" / "cli.md"
HEADER = """# CLI reference

Generated from `lmv --help` by `docs/book/cli_reference.py`; do not edit by hand.

"""


def help_text(lmv: list[str], path: list[str]) -> str:
    env = dict(os.environ, COLUMNS="100", NO_COLOR="1")
    out = subprocess.run(
        [*lmv, *path, "--help"], capture_output=True, text=True, env=env, check=True
    ).stdout
    return out.rstrip() + "\n"


def subcommands(text: str) -> list[str]:
    names, inside = [], False
    for line in text.splitlines():
        if line.startswith("Commands:"):
            inside = True
            continue
        if inside:
            m = re.match(r"^  (\S+)", line)
            if not m:
                if line and not line.startswith(" "):
                    break
                continue
            if m.group(1) != "help":
                names.append(m.group(1))
    return names


def render(lmv: list[str]) -> str:
    parts = [HEADER]

    def walk(path: list[str]) -> None:
        text = help_text(lmv, path)
        title = " ".join(["lmv", *path])
        level = "#" * min(len(path) + 1, 4)
        parts.append(f"#{level} `{title}`\n\n```text\n{text}```\n\n")
        for name in subcommands(text):
            walk([*path, name])

    walk([])
    return "".join(parts).rstrip() + "\n"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--check", action="store_true")
    ap.add_argument("--lmv", help="the lmv binary (default: cargo run -q -p lmv --)")
    args = ap.parse_args()
    lmv = [args.lmv] if args.lmv else ["cargo", "run", "-q", "-p", "lmv", "--"]
    page = render(lmv)
    if args.check:
        if not PAGE.exists() or PAGE.read_text() != page:
            print(f"{PAGE} is stale; run python3 docs/book/cli_reference.py", file=sys.stderr)
            return 1
        return 0
    PAGE.parent.mkdir(parents=True, exist_ok=True)
    PAGE.write_text(page)
    print(f"wrote {PAGE}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
