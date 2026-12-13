#!/usr/bin/env python3
"""Check that every shipped package carries the workspace version.

The source of truth is `[workspace.package].version` in Cargo.toml. It must equal:

- the `version` of the `lambox` and `lambox-proto` entries in `[workspace.dependencies]`
  (crates.io needs a version next to each path dependency),
- `[project].version` in sdks/python/pyproject.toml,
- `version` in sdks/node/package.json and in the root entries of sdks/node/package-lock.json.

    tools/versions.py                  check, exit 1 on a mismatch
    tools/versions.py --tag v0.1.0     also require the tag to match
    tools/versions.py --write          set every other file to the workspace version
    tools/versions.py --print          print the workspace version only
"""

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CARGO = ROOT / "Cargo.toml"
PYPROJECT = ROOT / "sdks/python/pyproject.toml"
PACKAGE = ROOT / "sdks/node/package.json"
LOCK = ROOT / "sdks/node/package-lock.json"
PATH_DEPS = ("lambox", "lambox-proto")

WORKSPACE_RE = re.compile(r'(\[workspace\.package\][^\[]*?\nversion\s*=\s*")([^"]+)(")')
PY_RE = re.compile(r'(\[project\][^\[]*?\nversion\s*=\s*")([^"]+)(")')


def path_dep_re(name: str) -> "re.Pattern[str]":
    return re.compile(r'(\n%s = \{ path = "[^"]+", version = ")([^"]+)(")' % re.escape(name))


def find(pattern: "re.Pattern[str]", text: str, what: str) -> str:
    m = pattern.search(text)
    if not m:
        sys.exit(f"versions: cannot find {what}")
    return m.group(2)


def read() -> dict:
    cargo = CARGO.read_text()
    found = {"Cargo.toml [workspace.package]": find(WORKSPACE_RE, cargo, "[workspace.package] version")}
    for dep in PATH_DEPS:
        found[f"Cargo.toml [workspace.dependencies] {dep}"] = find(path_dep_re(dep), cargo, f"the {dep} path dependency version")
    found["sdks/python/pyproject.toml"] = find(PY_RE, PYPROJECT.read_text(), "[project] version")
    found["sdks/node/package.json"] = json.loads(PACKAGE.read_text())["version"]
    lock = json.loads(LOCK.read_text())
    found["sdks/node/package-lock.json"] = lock["version"]
    found['sdks/node/package-lock.json packages[""]'] = lock["packages"][""]["version"]
    return found


def write(version: str) -> None:
    cargo = CARGO.read_text()
    for dep in PATH_DEPS:
        cargo = path_dep_re(dep).sub(lambda m: m.group(1) + version + m.group(3), cargo)
    CARGO.write_text(cargo)
    PYPROJECT.write_text(PY_RE.sub(lambda m: m.group(1) + version + m.group(3), PYPROJECT.read_text(), count=1))
    for path, edit in ((PACKAGE, lambda d: d.update(version=version)),
                       (LOCK, lambda d: (d.update(version=version), d["packages"][""].update(version=version)))):
        data = json.loads(path.read_text())
        edit(data)
        path.write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n")


def main(argv: list) -> int:
    expected = find(WORKSPACE_RE, CARGO.read_text(), "[workspace.package] version")
    if argv == ["--print"]:
        print(expected)
        return 0
    if argv == ["--write"]:
        write(expected)
        argv = []
    tag = None
    if argv[:1] == ["--tag"] and len(argv) == 2:
        tag = argv[1]
    elif argv:
        sys.exit(__doc__)
    found = read()
    if tag is not None:
        found[f"tag {tag}"] = tag.removeprefix("v") if tag.startswith("v") else f"(no leading v) {tag}"
    bad = {k: v for k, v in found.items() if v != expected}
    for k, v in found.items():
        print(f"{'ok  ' if k not in bad else 'FAIL'} {k}: {v}")
    if bad:
        print(f"versions: expected {expected} everywhere; run tools/versions.py --write to sync", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
