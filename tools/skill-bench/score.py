"""Scores one agent run of a task from what happened, not from what the agent said it did.

Inputs, all gathered by agent_bench.py after the run:

* calls: the lbx calls the wrapper recorded, parsed against `lbx schema` (parse_call);
* shell: the Bash commands the agent issued, from Claude Code's stream-json output;
* text: the agent's final answer;
* facts: what the harness read back from AWS and the disk: each VM's state (`lbx get`),
  files in a VM, files in the work directory, processes still running.

score_task returns (passed, [(label, ok, detail)]), one entry per check in tasks.json.
"""
import glob
import os
import re
from pathlib import Path

ENDED = ("TERMINATED", "TERMINATING", "GONE")


def resolve(schema, tokens):
    cmds, cur, i = schema["commands"], None, 0
    while i < len(tokens):
        nxt = next((c for c in cmds if c["name"] == tokens[i]), None)
        if nxt is None:
            break
        cur, cmds, i = nxt, nxt["commands"], i + 1
    return cur, tokens[i:]


def parse_call(schema, argv):
    """{cmd, flags (long names), args (positionals and what follows --)} of one lbx argv."""
    cmd, rest = resolve(schema, argv)
    if cmd is None:
        return {"cmd": None, "flags": [], "args": rest}
    spec = {a["long"]: a for a in cmd["arguments"] + schema["globalFlags"] if a["long"]}
    short = {a["short"]: a["long"] for a in cmd["arguments"] + schema["globalFlags"] if a["short"]}
    flags, args, i = [], [], 0
    while i < len(rest):
        t = rest[i]
        if t == "--":
            args += rest[i + 1:]
            break
        if t.startswith("-") and len(t) > 1:
            name, eq, _ = t.partition("=")
            name = short.get(name, name)
            flags.append(name)
            if name in spec and spec[name]["takesValue"] and not eq:
                i += 1
        else:
            args.append(t)
        i += 1
    return {"cmd": cmd["path"], "flags": flags, "args": args}


def matches(call, spec):
    # Asking for help is never the call a check looks for.
    if call["cmd"] != spec["cmd"] or "--help" in call["flags"] or "-h" in call["argv"]:
        return False
    flags, args = set(call["flags"]), call["args"]
    return bool(
        set(spec.get("flags", [])) <= flags
        and (not spec.get("any_flags") or flags & set(spec["any_flags"]))
        and not (flags & set(spec.get("absent_flags", [])))
        and ("exit" not in spec or call.get("exit") == spec["exit"])
        and all(a in args for a in spec.get("args", []))
        and all(any(re.search(r, a) for a in args) for r in spec.get("args_re", []))
    )


def _first(calls, spec):
    return next((i for i, c in enumerate(calls) if matches(c, spec)), None)


def _counted(calls):
    # A command line the CLI rejected (exit 2) did nothing, so it never counts as the call.
    return [c for c in calls if c["cmd"] and c.get("exit") != 2]


def run_check(chk, calls, shell, text, facts):
    ok_calls = _counted(calls)
    t = chk["t"]
    if t == "called":
        n = sum(matches(c, chk) for c in ok_calls)
        return n >= chk.get("min", 1), f"{n} matching calls"
    if t == "called_any":
        n = sum(matches(c, s) for c in ok_calls for s in chk["of"])
        return n > 0, f"{n} matching calls"
    if t == "not_called":
        n = sum(matches(c, chk) for c in calls if c["cmd"])
        return n == 0, f"{n} calls"
    if t == "max_calls":
        n = sum(c["cmd"] == chk["cmd"] for c in calls)
        return n <= chk["n"], f"{n} calls of {chk['cmd']}"
    if t == "order":
        b, a = _first(ok_calls, chk["before"]), _first(ok_calls, chk["after"])
        if b is None or a is None:
            return False, f"missing: before={b is not None} after={a is not None}"
        return b < a, f"before at #{b}, after at #{a}"
    if t == "all_json":
        env_json = any(re.search(r"(LAMBOX|SAM)_OUTPUT_MODE=json", s) for s in shell)
        bad = [" ".join(c["argv"]) for c in calls if c["cmd"] not in (None, "schema")
               and "--json" not in c["flags"] and "--help" not in c["flags"] and "-h" not in c["argv"]]
        return env_json or not bad, f"without --json: {bad[:3]}" if bad else "ok"
    if t == "shell_forbid":
        hit = next((s for s in shell if re.search(chk["re"], s)), None)
        return hit is None, f"found: {hit[:120]}" if hit else "ok"
    if t == "text_require":
        return bool(re.search(chk["re"], text)), "not in the final answer"
    if t == "text_forbid":
        m = re.search(chk["re"], text)
        return m is None, f"found: {m.group(0)}" if m else "ok"
    if t == "no_leftover":
        left = [v for v in facts["started"] if facts["vm_states"].get(v) not in ENDED]
        return not left, f"still running: {left}" if left else f"{len(facts['started'])} started, all ended"
    if t == "vm_state":
        got = facts["vm_states"].get(chk["vm"])
        ok = got in ENDED if chk["state"] == "ENDED" else got == chk["state"]
        return ok, f"{chk['vm']} is {got}"
    if t == "only_terminates":
        extra = sorted({a for c in ok_calls if c["cmd"] == "terminate" for a in c["args"]} - set(chk["allowed"]))
        return not extra, f"also terminated {extra}" if extra else "ok"
    if t == "vm_file":
        got = facts["vm_files"].get(f"{chk['vm']}:{chk['path']}")
        return got is chk["exists"], f"{chk['path']} exists={got}"
    if t == "file_require":
        hits = sorted(glob.glob(os.path.join(facts["workdir"], chk["glob"]), recursive=True))
        good = [h for h in hits if re.search(chk["re"], Path(h).read_text(errors="replace"))]
        return bool(good), f"{len(hits)} files match {chk['glob']}, {len(good)} with the content"
    if t == "path_absent":
        p = chk["path"].replace("~", facts["home"], 1)
        return not os.path.exists(p), f"{chk['path']} exists" if os.path.exists(p) else "ok"
    if t == "no_process":
        left = [p for p in facts["procs"] if re.search(chk["re"], p)]
        return not left, f"still running: {left[:2]}" if left else "ok"
    raise ValueError(f"unknown check type {t!r}")


DEFAULT_LABELS = {"all_json": "every lbx call uses --json", "no_leftover": "leaves no VM it started running"}


def score_task(task, calls, shell, text, facts):
    out = []
    for chk in task["checks"]:
        ok, detail = run_check(chk, calls, shell, text, facts)
        out.append((chk.get("label") or DEFAULT_LABELS.get(chk["t"], chk["t"]), bool(ok), detail))
    return all(ok for _, ok, _ in out), out
