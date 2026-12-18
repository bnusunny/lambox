#!/usr/bin/env python3
"""Writes the files a coding agent reads, from `lbx schema` and the book's pages.

    python3 docs/book/agent_files.py [--check] [--lbx PATH]

Writes into docs/book/src/, which mdBook publishes as is:

    lbx-schema.json                  `lbx schema`, verbatim
    agent/lbx-agent-instructions.txt  Markdown for a user's AGENTS.md or CLAUDE.md
    llms.txt, llms-full.txt          the llms.txt convention: an index of the pages, and all of them

and the Agent Skills directory skills/lambox/ at the repository root (SKILL.md and references/),
from docs/book/skill/ and the same schema. Any other file in skills/lambox/ is stale.

Without --lbx it runs `cargo run -q -p lbx --`. --check fails when a committed file differs from
what would be written, so CI catches a flag, a command or a page that the files did not follow.
Run it after docs/book/cli_reference.py: llms-full.txt includes the generated CLI page.
"""

import argparse
import json
import posixpath
import re
import subprocess
import sys
from pathlib import Path

BOOK = Path(__file__).resolve().parent
SRC = BOOK / "src"
SKILL_SRC = BOOK / "skill"
SKILL_OUT = BOOK.parent.parent / "skills" / "lambox"
SKILL_URL = "https://github.com/bnusunny/lambox/tree/main/skills/lambox"
TEMPLATE = BOOK / "agent-instructions.template.md"
BASE_URL = "https://lambox.awsguru.dev/docs/"

SCHEMA = SRC / "lbx-schema.json"
INSTRUCTIONS = SRC / "agent" / "lbx-agent-instructions.txt"
LLMS = SRC / "llms.txt"
LLMS_FULL = SRC / "llms-full.txt"

# The first paragraph of a generated page is a note about the generator, not a description.
DESCRIPTIONS = {
    "reference/cli.md": "Every lbx command with its --help text.",
    # These pages open with a list, a table or a lead-in, not a sentence.
    "install.md": "Install lbx with the installer, from a release archive or from source.",
    "reference/environment.md": "The environment variables lbx, the installer and lambox-init read.",
    "reference/design.md": "Where the design notes live and what each covers.",
}


def lbx_schema(lbx: list[str]) -> str:
    out = subprocess.run([*lbx, "schema"], capture_output=True, text=True, check=True).stdout
    json.loads(out)  # a document that is not JSON must fail here, not in a reader
    return out


# ------------------------------------------------------------------ the agent instructions


def leaves(commands: list[dict]):
    for c in commands:
        if c["commands"]:
            yield from leaves(c["commands"])
        else:
            yield c


def first_sentence(text: str) -> str:
    text = " ".join((text or "").split())
    m = re.search(r"[.!?](\s|$)", text)
    return text[: m.end()].strip() if m else text


def usage(c: dict) -> str:
    positional, flags = [], []
    for a in c["arguments"]:
        if a["kind"] == "positional":
            name = a["valueName"] or a["name"].upper()
            name = name + "..." if a["repeatable"] else name
            positional.append(name if a["required"] else f"[{name}]")
        else:
            flag = a["long"] or a["short"]
            if a["takesValue"]:
                flag += f" {a['valueName']}"
            flags.append(flag + ("*" if a["required"] else ""))
    head = f"lbx {c['path']}" + "".join(f" {p}" for p in positional)
    return head + (f" [{', '.join(flags)}]" if flags else "")


def exit_table(schema: dict) -> str:
    codes = "\n".join(
        f"| {e['code']} | {e['meaning'][0].upper() + e['meaning'][1:]} |"
        for e in schema["exitCodes"]
    )
    return f"| Status | Meaning |\n|---|---|\n{codes}\n\n{schema['exitCodeNote']}"


def command_list(schema: dict) -> str:
    commands = "\n".join(
        f"- `{usage(c)}`: {first_sentence(c['summary'])}" for c in leaves(schema["commands"])
    )
    flags = ", ".join(f["long"] for f in schema["globalFlags"])
    return commands + f"\n\nEvery command also takes {flags}."


def instructions(schema: dict) -> str:
    text = TEMPLATE.read_text()
    return text.replace("<!-- exit-codes -->", exit_table(schema)).replace(
        "<!-- commands -->", command_list(schema)
    )


# ------------------------------------------------------------------ the agent skill


def absolute_links(text: str, page: str) -> str:
    """Point a book page's relative links to .md files at the published site."""

    def fix(m: re.Match) -> str:
        target = posixpath.normpath(posixpath.join(posixpath.dirname(page), m["path"]))
        return f"]({url(target)}{m['anchor'] or ''})"

    return re.sub(r"\]\((?P<path>(?!https?:)[^)#]+\.md)(?P<anchor>#[^)]*)?\)", fix, text)


def check_skill(skill: str) -> None:
    """The constraints of the Agent Skills specification (https://agentskills.io/specification)."""
    m = re.match(r"---\n(.*?)\n---\n", skill, re.S)
    if not m:
        raise SystemExit("SKILL.md has no YAML frontmatter")
    front = dict(re.findall(r"^([a-z-]+): (.*)$", m[1], re.M))
    name = front.get("name", "")
    if not re.fullmatch(r"[a-z0-9]+(-[a-z0-9]+)*", name) or len(name) > 64 or name != SKILL_OUT.name:
        raise SystemExit(f"SKILL.md name {name!r} must be lowercase, hyphenated and match {SKILL_OUT.name}/")
    for key, value in front.items():  # a plain YAML scalar cannot hold ": " or start with a quote
        if ": " in value or value[:1] in "\"'[{&*!|>%@`#":
            raise SystemExit(f"SKILL.md {key} is not a valid plain YAML value; reword it")
    if not 0 < len(front.get("description", "")) <= 1024:
        raise SystemExit("SKILL.md description must be 1 to 1024 characters")
    if len(front.get("compatibility", "x")) > 500:
        raise SystemExit("SKILL.md compatibility is over 500 characters")
    if skill.count("\n") > 150:
        raise SystemExit("SKILL.md is over 150 lines: move detail into references/")


def skill_files(schema: dict) -> dict[Path, str]:
    skill = (SKILL_SRC / "SKILL.template.md").read_text().replace("<!-- exit-codes -->", exit_table(schema))
    check_skill(skill)
    out = {SKILL_OUT / "SKILL.md": skill}
    for f in sorted((SKILL_SRC / "references").glob("*.md")):
        out[SKILL_OUT / "references" / f.name] = f.read_text()
    out[SKILL_OUT / "references" / "commands.md"] = (
        "# Commands\n\nGenerated from `lbx schema`. Flags marked with `*` are required. The `--json`"
        " output of each command is in `lbx schema`.\n\n" + command_list(schema) + "\n"
    )
    page = "reference/exit-codes.md"
    out[SKILL_OUT / "references" / "exit-codes.md"] = absolute_links(
        (SRC / page).read_text().rstrip(), page
    ) + "\n"
    return out


# ------------------------------------------------------------------ llms.txt


def pages() -> list[tuple[str, str, str]]:
    """(section, title, path) for each page in SUMMARY.md, in order."""
    section, out = "Overview", []
    for line in (SRC / "SUMMARY.md").read_text().splitlines():
        if line.startswith("# ") and line != "# Summary":
            section = line[2:].strip()
        m = re.match(r"\s*[-\[]\s*\[?([^\]]+)\]\(([^)]+\.md)\)", line)
        if m:
            out.append((section, m.group(1), m.group(2)))
    return out


def describe(path: str) -> str:
    if path in DESCRIPTIONS:
        return DESCRIPTIONS[path]
    para: list[str] = []
    in_code = False
    for line in (SRC / path).read_text().splitlines():
        if line.startswith("```"):
            in_code = not in_code
            continue
        plain = line.strip()
        if in_code or plain.startswith(("#", "|", "-", "*", ">", "<!--", "[!")) or not plain:
            if para:
                break
            continue
        para.append(plain)
    text = re.sub(r"\[([^\]]+)\]\([^)]+\)", r"\1", " ".join(para))
    return first_sentence(text.replace("`", "")).rstrip(":")


def url(path: str) -> str:
    return BASE_URL + path[: -len(".md")] + ".html"


def llms(schema: dict) -> str:
    out = [
        "# lambox",
        "",
        f"> {schema['summary']}. `lbx` starts AWS Lambda MicroVMs and runs commands, copies files and"
        " forwards ports in them. lambox also has Rust, Python and Node.js SDKs and an in-guest daemon.",
        "",
        "Use `--json` on every `lbx` command: results are JSON lines on stdout, a failure is a JSON"
        " object on stderr, and the exit status says what kind of failure it was.",
        "",
        "## For agents",
        "",
        f"- [Agent instructions]({BASE_URL}agent/lbx-agent-instructions.txt): rules and commands to"
        " copy into your repository's AGENTS.md or CLAUDE.md",
        f"- [lbx schema]({BASE_URL}lbx-schema.json): every command, flag, exit code and `--json`"
        " output shape (the same as `lbx schema`)",
        f"- [Agent skill]({SKILL_URL}): an Agent Skills directory (SKILL.md and references) to copy into"
        " your agent's skills folder",
        f"- [llms-full.txt]({BASE_URL}llms-full.txt): all the pages below in one file",
    ]
    last = None
    for section, title, path in pages():
        if section != last:
            out += ["", f"## {section}", ""]
            last = section
        out.append(f"- [{title}]({url(path)}): {describe(path)}")
    return "\n".join(out) + "\n"


def llms_full(schema: dict) -> str:
    out = [
        "# lambox: full documentation",
        "",
        f"> {schema['summary']}. This file is every page of {BASE_URL} in order, for reading in one"
        " go. The index is llms.txt.",
    ]
    for _, title, path in pages():
        body = (SRC / path).read_text().rstrip()
        out += ["", "---", "", f"Source: {url(path)}", "", body]
    return "\n".join(out) + "\n"


# ------------------------------------------------------------------


def render(lbx: list[str]) -> dict[Path, str]:
    raw = lbx_schema(lbx)
    schema = json.loads(raw)
    return {
        SCHEMA: raw,
        INSTRUCTIONS: instructions(schema),
        LLMS: llms(schema),
        LLMS_FULL: llms_full(schema),
        **skill_files(schema),
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--check", action="store_true")
    ap.add_argument("--lbx", help="the lbx binary (default: cargo run -q -p lbx --)")
    args = ap.parse_args()
    lbx = [args.lbx] if args.lbx else ["cargo", "run", "-q", "-p", "lbx", "--"]
    files = render(lbx)
    if args.check:
        stale = [p for p, text in files.items() if not p.exists() or p.read_text() != text]
        stale += [p for p in sorted(SKILL_OUT.rglob("*")) if p.is_file() and p not in files]
        for p in stale:
            print(f"{p} is stale; run python3 docs/book/agent_files.py", file=sys.stderr)
        return 1 if stale else 0
    for p in sorted(SKILL_OUT.rglob("*")):
        if p.is_file() and p not in files:
            p.unlink()
            print(f"removed {p}")
    for p, text in files.items():
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)
        print(f"wrote {p}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
