#!/usr/bin/env python3
"""Layer A of the skill benchmark: static checks of skills/lambox against the built lbx.

Offline and free. Fails (exit 1) on any drift between the skill's text and `lbx schema`,
the Rust error codes, the book pages the skill links to, and the installer's embedded copy.

    python3 tools/skill-bench/check_static.py [--lbx target/debug/lbx] [--json out.json]
"""
import argparse
import json
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SKILL = ROOT / "skills" / "lambox"
DOCS = "https://lambox.awsguru.dev/docs/"
MAX_SKILL_LINES = 500  # agentskills.io: keep SKILL.md under 500 lines
TASKS = Path(__file__).with_name("tasks.json")

# Terminators of an lbx command line inside a code span or a shell line.
CUT = re.compile(r"[|;&)'`>#]| -- |$")
FLAG = re.compile(r"^(--[a-z][a-z0-9-]*|-[a-zA-Z])(=.*)?$")


class Schema:
    def __init__(self, doc):
        self.doc = doc
        self.globals = {f["long"] for f in doc["globalFlags"] if f["long"]}
        self.globals |= {f["short"] for f in doc["globalFlags"] if f["short"]}
        self.globals |= {"--help", "-h", "--version", "-V"}
        self.all_longs = set(self.globals)
        self.events = set()
        self._walk(doc["commands"])

    def _walk(self, cmds):
        for c in cmds:
            for a in c["arguments"]:
                if a["long"]:
                    self.all_longs.add(a["long"])
            for line in (c.get("output") or {}).get("lines", []):
                if line.get("event"):
                    self.events.add(line["event"])
            self._walk(c["commands"])

    def resolve(self, tokens):
        """The command for the leading tokens: (command dict or None, tokens left)."""
        cmds, cur, i = self.doc["commands"], None, 0
        while i < len(tokens):
            nxt = next((c for c in cmds if c["name"] == tokens[i]), None)
            if nxt is None:
                break
            cur, cmds, i = nxt, nxt["commands"], i + 1
        return cur, tokens[i:]

    def flags_of(self, cmd):
        flags = set(self.globals)
        for a in cmd["arguments"]:
            flags |= {x for x in (a["long"], a["short"]) if x}
        return flags


def lbx_lines(text):
    """Every `lbx ...` invocation in a markdown text, as a token list after `lbx`."""
    spans = []
    for line in text.splitlines():
        # Inline code spans and shell lines alike: look for `lbx ` at a word start.
        for m in re.finditer(r"(?<![\w/.-])lbx ([^`\n]*)", line):
            rest = m.group(1)
            cut = CUT.search(rest)
            rest = rest[: cut.start()] if cut else rest
            spans.append(rest.split())
    return spans


def check_invocation(schema, tokens, where, errs):
    cmd, rest = schema.resolve(tokens)
    if cmd is None:
        # `lbx --help`, `lbx COMMAND --help`, a prose "lbx" plus a word: only flags matter.
        for t in tokens:
            m = FLAG.match(t)
            if m and m.group(1) not in schema.globals:
                errs.append(f"{where}: `lbx {' '.join(tokens)}`: {m.group(1)} is not a global flag")
        return
    known = schema.flags_of(cmd)
    for t in rest:
        if t == "--":
            break
        m = FLAG.match(t)
        if m and m.group(1) not in known:
            errs.append(f"{where}: `lbx {cmd['path'].replace('.', ' ')}` has no flag {m.group(1)}")


def rust_error_codes():
    codes = set()
    for p in (ROOT / "crates").rglob("*.rs"):
        codes |= set(re.findall(r'"(E_[A-Z_]+)"', p.read_text(errors="ignore")))
    return codes


def slug(heading):
    s = re.sub(r"[^\w\- ]", "", heading.strip().lower().replace("`", ""))
    return s.replace(" ", "-")


def run_checks(lbx, schema_doc):
    schema = Schema(schema_doc)
    results = []  # (name, [errors])
    files = [SKILL / "SKILL.md"] + sorted((SKILL / "references").glob("*.md"))
    texts = {f: f.read_text() for f in files}
    skill = texts[SKILL / "SKILL.md"]

    def rel(f):
        return str(f.relative_to(SKILL.parent))

    # 1. Format: frontmatter and size.
    errs = []
    n = len(skill.splitlines())
    if n > MAX_SKILL_LINES:
        errs.append(f"SKILL.md has {n} lines, the limit is {MAX_SKILL_LINES}")
    fm = re.match(r"---\n(.*?)\n---\n", skill, re.S)
    meta = {}
    if not fm:
        errs.append("SKILL.md has no frontmatter")
    else:
        for line in fm.group(1).splitlines():
            k, _, v = line.partition(":")
            meta[k.strip()] = v.strip()
        if meta.get("name") != SKILL.name:
            errs.append(f"name {meta.get('name')!r} differs from the directory {SKILL.name!r}")
        if not re.fullmatch(r"[a-z0-9]+(-[a-z0-9]+)*", meta.get("name", "")) or len(meta["name"]) > 64:
            errs.append("name is not lowercase letters, digits and hyphens, at most 64")
        if not 0 < len(meta.get("description", "")) <= 1024:
            errs.append("description must be 1 to 1024 characters")
        if len(meta.get("compatibility", "")) > 500:
            errs.append("compatibility is over 500 characters")
    results.append(("frontmatter and size", errs))

    # 2. Every lbx command and flag quoted in the skill exists in `lbx schema`.
    errs = []
    count = 0
    for f, text in texts.items():
        for tokens in lbx_lines(text):
            if not tokens:
                continue
            count += 1
            check_invocation(schema, tokens, rel(f), errs)
        # commands.md lists flags in brackets: `lbx run [IMAGE] [--payload PAYLOAD, ...]`.
        # Any other backticked flag must exist on some command.
        for flag in re.findall(r"`(--[a-z][a-z0-9-]*)[ `=]", text):
            if flag not in schema.all_longs:
                errs.append(f"{rel(f)}: no command has the flag {flag}")
    if count < 20:
        errs.append(f"only {count} lbx invocations found: the extractor is broken")
    results.append((f"commands and flags ({count} invocations)", errs))

    # 3. commands.md lists every command and flag, and marks the required flags.
    errs = []
    cmdmd = texts[SKILL / "references" / "commands.md"]

    def leaves(cmds):
        for c in cmds:
            if c["commands"]:
                yield from leaves(c["commands"])
            else:
                yield c

    for c in leaves(schema.doc["commands"]):
        line = next((l for l in cmdmd.splitlines() if l.startswith(f"- `lbx {c['path']} ")
                     or l.startswith(f"- `lbx {c['path']}`")), None)
        if line is None:
            errs.append(f"commands.md lacks `lbx {c['path']}`")
            continue
        for a in c["arguments"]:
            if a["long"] and a["long"] not in line:
                errs.append(f"commands.md: `lbx {c['path']}` lacks {a['long']}")
            if a["long"] and a["required"] and f"{a['long']}" not in line.replace("*", ""):
                errs.append(f"commands.md: {a['long']} not marked")
            if a["long"] and a["required"] and not re.search(rf"{re.escape(a['long'])} [A-Z_]+\*", line):
                errs.append(f"commands.md: `lbx {c['path']}` does not mark {a['long']} as required")
    results.append(("commands.md covers the schema", errs))

    # 4. Exit statuses, error codes and error object.
    errs = []
    rows = dict(re.findall(r"^\| (\d) \| ([^|]+) \|\s*$", skill, re.M))
    want = {str(e["code"]): e["meaning"].casefold() for e in schema.doc["exitCodes"]}
    got = {k: v.strip().casefold().rstrip(".") for k, v in rows.items()}
    if got != want:
        errs.append(f"SKILL.md exit table {got} differs from lbx schema {want}")
    codes = rust_error_codes()
    table = {}
    for line in texts[SKILL / "references" / "exit-codes.md"].splitlines():
        m = re.match(r"^\| (\d) \|", line)
        if m:
            table[m.group(1)] = set(re.findall(r"`(E_[A-Z_]+)`", line))
    if set(table) != set(want):
        errs.append(f"exit-codes.md rows {sorted(table)} differ from the schema's {sorted(want)}")
    for f, text in texts.items():
        for c in set(re.findall(r"`(E_[A-Z_]+)`", text)):
            if c not in codes:
                errs.append(f"{rel(f)}: {c} is not an error code in crates/")
        for m in re.finditer(r"Exit (\d)[ ,(]+(`E_[A-Z_]+`(?:,\s*`E_[A-Z_]+`)*)", text):
            for c in re.findall(r"E_[A-Z_]+", m.group(2)):
                if c not in table.get(m.group(1), set()):
                    errs.append(f"{rel(f)}: says exit {m.group(1)} for {c}; exit-codes.md disagrees")
    for field in schema.doc["errorObject"]["fields"]:
        if field != "event" and f"`{field}`" not in skill:
            errs.append(f"SKILL.md does not name the error object field {field}")
    results.append(("exit statuses and error codes", errs))

    # 5. JSON event names and exit kinds.
    errs = []
    for f, text in texts.items():
        for m in re.finditer(r'"event":\s*"([a-z-]+(?:"\|"[a-z-]+)*)"', text):
            for ev in m.group(1).split('"|"'):
                if ev not in schema.events:
                    errs.append(f"{rel(f)}: event {ev!r} is not in lbx schema")
        for ev in re.findall(r"`([a-z-]+)` event", text):
            if ev not in schema.events:
                errs.append(f"{rel(f)}: `{ev}` event is not in lbx schema")
    exec_cmd = next(c for c in schema.doc["commands"] if c["name"] == "exec")
    kinds = next(f["fields"]["kind"] for f in exec_cmd["output"]["lines"] if f["event"] == "exit")
    schema_kinds = set(kinds.split(": ")[1].split("|"))
    m = re.search(r"`kind`: ([^;)]*)", skill)
    doc_kinds = set(re.findall(r"`([a-z]+)`", m.group(1))) if m else set()
    if doc_kinds != schema_kinds:
        errs.append(f"SKILL.md exit kinds {sorted(doc_kinds)} differ from schema {sorted(schema_kinds)}")
    results.append(("JSON events and exit kinds", errs))

    # 6. Defaults quoted next to a flag.
    errs = []
    defaults = {}
    for c in leaves(schema.doc["commands"]):
        for a in c["arguments"]:
            if a["long"] and a["default"] is not None:
                defaults.setdefault(a["long"], set()).add(a["default"])
    for f, text in texts.items():
        for flag, val in re.findall(r"`(--[a-z-]+)`[^.\n]{0,40}?\(default (\d+)", text):
            if val not in defaults.get(flag, set()):
                errs.append(f"{rel(f)}: {flag} default {val}, schema says {sorted(defaults.get(flag, []))}")
    results.append(("flag defaults", errs))

    # 7. Links: relative files and anchors, links into the book, no orphan reference.
    errs = []
    for f, text in texts.items():
        anchors = {slug(h) for h in re.findall(r"^#+ (.*)$", text, re.M)}
        for target in re.findall(r"\]\(([^)\s]+)\)", text):
            if target.startswith(DOCS):
                page = target[len(DOCS):].split("#")[0]
                page = (page[:-5] + ".md") if page.endswith(".html") else page
                if page and not (ROOT / "docs/book/src" / page).is_file():
                    errs.append(f"{rel(f)}: {target} has no page in docs/book/src")
            elif target.startswith("http"):
                continue
            else:
                path, _, frag = target.partition("#")
                dest = (f.parent / path).resolve() if path else f
                if not dest.is_file():
                    errs.append(f"{rel(f)}: link {target} does not resolve")
                elif frag and dest == f and frag not in anchors:
                    errs.append(f"{rel(f)}: anchor #{frag} does not exist")
        for bare in re.findall(r"(?<![(/])\bhttps://lambox\.awsguru\.dev/docs/[\w./#-]*", text):
            page = bare.split("#")[0][len(DOCS):].rstrip(".")
            page = (page[:-5] + ".md") if page.endswith(".html") else page
            if page and not page.endswith("/") and not (ROOT / "docs/book/src" / page).is_file():
                errs.append(f"{rel(f)}: {bare} has no page in docs/book/src")
    for ref in (SKILL / "references").glob("*.md"):
        if f"references/{ref.name}" not in skill:
            errs.append(f"SKILL.md does not link references/{ref.name}")
    results.append(("links", errs))

    # 8. The copy embedded in lbx is the copy in the tree.
    errs = []
    with tempfile.TemporaryDirectory() as tmp:
        p = subprocess.run([lbx, "skill", "install", "--dir", tmp, "--json"],
                           capture_output=True, text=True)
        if p.returncode != 0:
            errs.append(f"lbx skill install failed: {p.stderr.strip()[-200:]}")
        else:
            out = Path(tmp) / "lambox"
            src = sorted(x.relative_to(SKILL) for x in SKILL.rglob("*") if x.is_file())
            dst = sorted(x.relative_to(out) for x in out.rglob("*") if x.is_file()) if out.is_dir() else []
            if src != dst:
                errs.append(f"installed files {dst} differ from skills/lambox {src}")
            for rel_path in set(src) & set(dst):
                if (SKILL / rel_path).read_bytes() != (out / rel_path).read_bytes():
                    errs.append(f"installed {rel_path} differs from skills/lambox")
    results.append(("lbx skill install matches the tree", errs))

    # 9. skills-ref, when installed (pip install skills-ref).
    errs = []
    # The PyPI package `skills-ref` installs its CLI as `agentskills` (older docs say `skills-ref`).
    exe = shutil.which("agentskills") or shutil.which("skills-ref")
    if exe:
        p = subprocess.run([exe, "validate", str(SKILL)], capture_output=True, text=True)
        if p.returncode != 0:
            errs.append((p.stdout + p.stderr).strip()[-400:])
        results.append(("skills-ref validate", errs))
    else:
        results.append(("skills-ref validate (SKIPPED: pip install skills-ref)", []))

    # 10. The task suite names only commands and flags that exist.
    errs = []
    tasks = json.loads(TASKS.read_text())["tasks"]
    for t in tasks:
        for chk in t["checks"]:
            specs = [chk] + chk.get("of", []) + [chk[k] for k in ("before", "after") if k in chk]
            for spec in specs:
                if "cmd" not in spec:
                    continue
                cmd, left = schema.resolve(spec["cmd"].split())
                if cmd is None or left:
                    errs.append(f"task {t['id']}: no command {spec['cmd']!r}")
                    continue
                for fl in spec.get("flags", []) + spec.get("any_flags", []) + spec.get("absent_flags", []):
                    if fl not in schema.flags_of(cmd):
                        errs.append(f"task {t['id']}: `lbx {spec['cmd']}` has no flag {fl}")
    results.append((f"task suite matches the CLI ({len(tasks)} tasks)", errs))
    return results


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--lbx", default=str(ROOT / "target/debug/lbx"))
    ap.add_argument("--json", help="write the results here")
    args = ap.parse_args()
    p = subprocess.run([args.lbx, "schema"], capture_output=True, text=True)
    if p.returncode != 0:
        sys.exit(f"{args.lbx} schema failed: {p.stderr.strip()}")
    results = run_checks(args.lbx, json.loads(p.stdout))
    failed = 0
    for name, errs in results:
        print(f"{'FAIL' if errs else 'ok  '} {name}")
        for e in errs:
            print(f"       {e}")
        failed += bool(errs)
    if args.json:
        Path(args.json).write_text(json.dumps(
            [{"check": n, "ok": not e, "errors": e} for n, e in results], indent=2) + "\n")
    print(f"\n{len(results) - failed}/{len(results)} checks passed")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
