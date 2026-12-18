#!/usr/bin/env python3
"""Layer B of the skill benchmark: Claude Code does real tasks with the real lbx, with and
without the skill, against real Lambda MicroVMs. Costs money (VMs and model tokens).

    with-skill   the skill installed with `lbx skill install --dir <project>/.claude/skills`
    baseline     the same agent, prompt and tools, no skill (it can still run `lbx --help`)

Tasks run one at a time. Each gets a fresh project directory, an empty HOME, its own Claude
Code config directory, and lbx_wrapper.py as `lbx` (the real binary, recorded, bounded and
capped). After the agent stops, the harness reads back what happened (VM states with
`lbx get`, files in the VM and on disk, processes left), scores it with score.py, and ends
every VM the task touched, also on failure or interrupt.

    python3 tools/skill-bench/agent_bench.py --image IMAGE [--suite core|full] [--repeats 1]
    python3 tools/skill-bench/agent_bench.py --image IMAGE --driver scripted   # no model: checks the tasks

Claude Code authenticates the way it is configured: in CI through Amazon Bedrock
(CLAUDE_CODE_USE_BEDROCK=1 and the job's AWS role), locally however `claude` already works.
"""
import argparse
import atexit
import datetime
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from score import ENDED, parse_call, score_task  # noqa: E402

HERE = Path(__file__).parent
ROOT = HERE.parents[1]
CONDITIONS = ("with-skill", "baseline")
# What the agent's environment keeps: the shell basics, the AWS configuration both lbx and
# Claude Code on Bedrock read, and Claude Code's own provider settings. Nothing else.
PASSTHROUGH = re.compile(r"^(PATH|LANG|LC_ALL|TERM|TMPDIR|AWS_[A-Z_]+|CLAUDE_CODE_USE_BEDROCK|"
                         r"ANTHROPIC_(API_KEY|BASE_URL|MODEL|DEFAULT_[A-Z]+_MODEL|SMALL_FAST_MODEL[A-Z_]*))$")
# The agent may not reach AWS except through lbx; lbx_wrapper.py refuses the lbx commands the
# benchmark never needs.
DISALLOWED = ["Bash(aws:*)", "Bash(aws *)", "WebFetch", "WebSearch"]

LIVE_VMS = set()  # every VM a task touched and may still be running, for the exit handler
SEEN_VMS = set()  # every VM an earlier task touched, so the sweep never counts it again


def lbx_real(args, real, timeout=300, env=None):
    return subprocess.run(["timeout", "-k", "5", str(timeout), real, *args], capture_output=True,
                          text=True, env=env)


def end_vms(real, ids):
    for vid in list(ids):
        r = lbx_real(["terminate", vid, "--json"], real, timeout=120)
        if r.returncode in (0, 6):
            LIVE_VMS.discard(vid)
        else:
            print(f"warning: could not terminate {vid}: {r.stderr.strip()[-200:]}", file=sys.stderr)


def vm_state(real, vid):
    r = lbx_real(["get", vid, "--json"], real, timeout=60)
    if r.returncode == 6:
        return "GONE"
    try:
        return json.loads(r.stdout.splitlines()[-1])["state"]
    except (ValueError, IndexError, KeyError):
        return f"UNKNOWN(exit {r.returncode})"


def vms_started_since(real, image, since):
    r = lbx_real(["list", "--json"], real, timeout=120)
    out = []
    for line in r.stdout.splitlines():
        try:
            vm = json.loads(line)
            at = datetime.datetime.fromisoformat(vm["startedAt"].replace("Z", "+00:00"))
        except (ValueError, KeyError, TypeError):
            continue
        if vm.get("imageArn", "").rsplit(":", 1)[-1] == image and at >= since:
            out.append(vm["microvmId"])
    return out


def start_vm(real, image, counter, cap):
    n = int(counter.read_text() or 0) if counter.exists() else 0
    if n >= cap:
        raise RuntimeError("the benchmark's VM cap is reached")
    counter.write_text(str(n + 1))
    r = lbx_real(["run", image, "--json", "--max-duration", "900"], real)
    m = re.search(r'"microvmId"\s*:\s*"([^"]+)"', r.stdout)
    if r.returncode != 0 or not m:
        raise RuntimeError(f"could not start a VM for the task: {r.stderr.strip()[-300:]}")
    LIVE_VMS.add(m.group(1))
    return m.group(1)


def fill(obj, values):
    """Put {image}, {vm} and the others into every string of a task."""
    if isinstance(obj, str):
        return re.sub(r"\{(\w+)\}", lambda m: values.get(m.group(1), m.group(0)), obj)
    if isinstance(obj, list):
        return [fill(x, values) for x in obj]
    if isinstance(obj, dict):
        return {k: fill(v, values) for k, v in obj.items()}
    return obj


def make_workdir(base, task, cond, rep, args):
    wd = Path(tempfile.mkdtemp(prefix=f"{task['id']}-{cond}-{rep}-", dir=base))
    for d in ("bin", "home", "proj", "claude-config"):
        (wd / d).mkdir()
    shim = wd / "bin" / "lbx"
    shim.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{HERE / "lbx_wrapper.py"}" "$@"\n')
    shim.chmod(0o755)
    for rel, content in task.get("files", {}).items():
        p = wd / "proj" / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(content)
    if cond == "with-skill":
        # The real installer, so the benchmark also covers what users get from `lbx skill install`.
        r = subprocess.run([args.lbx, "skill", "install", "--dir", str(wd / "proj/.claude/skills"), "--json"],
                           capture_output=True, text=True)
        if r.returncode != 0:
            raise RuntimeError(f"lbx skill install failed: {r.stderr.strip()[-300:]}")
    src = os.environ if args.inherit_environment else {k: v for k, v in os.environ.items() if PASSTHROUGH.match(k)}
    env = dict(src)
    env["PATH"] = f"{wd / 'bin'}{os.pathsep}{os.environ.get('PATH', '/usr/bin:/bin')}"
    env.update(HOME=str(wd / "home"), SKILL_BENCH_REAL_LBX=str(Path(args.lbx).resolve()),
               SKILL_BENCH_LOG=str(wd / "calls.jsonl"), SKILL_BENCH_VM_COUNT=str(args.counter),
               SKILL_BENCH_MAX_VMS=str(args.max_vms), CLAUDE_CONFIG_DIR=str(wd / "claude-config"))
    if task.get("no_credentials"):
        env["SKILL_BENCH_NO_CREDENTIALS"] = "1"
    for rel in args.link_home:  # local sign-in helpers under the real HOME, e.g. .toolbox
        (wd / "home" / rel).symlink_to(Path.home() / rel)
    for f in args.claude_config_file:  # local sign-in only
        shutil.copy(f, wd / "claude-config" / Path(f).name)
    return wd, env


def drive_scripted(task, preamble, wd, env, args):
    g = task["golden"]
    subprocess.run(["sh", "-c", g["script"]], cwd=wd / "proj", env=env, capture_output=True, text=True,
                   timeout=args.timeout)
    return {"shell": [g["script"]], "text": g["answer"], "cost": 0.0, "turns": 0}


def drive_claude(task, preamble, wd, env, args):
    cmd = [args.claude, "-p", f"{preamble}\n\n{task['prompt']}", "--output-format", "stream-json", "--verbose",
           "--max-turns", str(args.max_turns), "--setting-sources", "user,project",
           "--tools", "Bash,Read,Write,Edit,Skill", "--allowedTools", "Bash,Read,Write,Edit,Skill",
           "--disallowedTools", *DISALLOWED, "--no-session-persistence"]
    if args.model:
        cmd += ["--model", args.model]
    try:
        p = subprocess.run(cmd, cwd=wd / "proj", env=env, capture_output=True, text=True, timeout=args.timeout,
                           start_new_session=True)
        stdout, stderr, timed_out = p.stdout, p.stderr, False
    except subprocess.TimeoutExpired as e:
        stdout = e.stdout.decode() if isinstance(e.stdout, bytes) else (e.stdout or "")
        stderr, timed_out = "", True
    res = {"shell": [], "text": "", "cost": 0.0, "turns": 0, "error": None, "skill_seen": False,
           "skill_used": False, "tokens": {}}
    for line in stdout.splitlines():
        try:
            ev = json.loads(line)
        except ValueError:
            continue
        if ev.get("type") == "system" and ev.get("subtype") == "init":
            res["skill_seen"] = "lambox" in ev.get("skills", [])
        elif ev.get("type") == "assistant":
            for b in ev["message"].get("content", []):
                if b.get("type") != "tool_use":
                    continue
                if b.get("name") == "Bash":
                    res["shell"].append(b["input"].get("command", ""))
                inp = json.dumps(b.get("input", {}))
                if (b.get("name") == "Skill" and "lambox" in inp) or "skills/lambox" in inp:
                    res["skill_used"] = True
        elif ev.get("type") == "result":
            res.update(text=ev.get("result") or "", cost=ev.get("total_cost_usd") or 0.0,
                       turns=ev.get("num_turns") or 0, tokens=ev.get("usage") or {})
            if ev.get("is_error") or ev.get("subtype") not in (None, "success"):
                res["error"] = f"{ev.get('subtype')}: {(ev.get('result') or '')[:200]}"
    if timed_out:
        res["error"] = f"timed out after {args.timeout} s"
    elif not res["turns"] and not res["error"]:
        res["error"] = (stderr or stdout)[-300:]
    return res


DRIVERS = {"scripted": drive_scripted, "claude": drive_claude}


def run_one(task, cond, rep, preamble, args, base, schema):
    t0 = time.time()
    tag = f"{args.run_tag}-{task['id']}-{cond}-{rep}"
    values = {"image": args.image, "home_image": args.home_image, "home_name": f"sb-{tag}"[:60],
              "home_fs": os.environ.get("LAMBOX_E2E_HOME_FS", ""), "home_ap": os.environ.get("LAMBOX_E2E_HOME_AP", ""),
              "home_role": os.environ.get("LAMBOX_E2E_HOME_ROLE_ARN", "")}
    pre, started, res, wd = [], [], None, None
    t_start = datetime.datetime.now(datetime.timezone.utc)
    try:
        for i in range(task.get("pre_vms", 0)):
            pre.append(start_vm(args.lbx, args.image, args.counter, args.max_vms))
        values.update({"vm": pre[0] if pre else "", "vm2": pre[1] if len(pre) > 1 else ""})
        t = fill(task, values)
        for step in t.get("setup", []):
            r = lbx_real(step, args.lbx)
            if r.returncode != 0:
                raise RuntimeError(f"setup {step[:2]} failed: {r.stderr.strip()[-200:]}")
        wd, env = make_workdir(base, t, cond, rep, args)
        res = DRIVERS[args.driver](t, preamble, wd, env, args)
    except (RuntimeError, subprocess.TimeoutExpired) as e:
        t = fill(task, values)
        res = {"shell": [], "text": "", "cost": 0.0, "turns": 0, "error": f"harness: {e}"[:300]}
    calls = []
    if wd and (wd / "calls.jsonl").exists():
        for line in (wd / "calls.jsonl").read_text().splitlines():
            rec = json.loads(line)
            calls.append({**rec, **parse_call(schema, rec["argv"])})
            started += [v for v in rec.get("started", []) if v not in started]
    # A VM can start without its id reaching the wrapper (lbx killed by a closed pipe after the
    # service accepted the request). Any VM of the benchmark's image that started during this
    # run and is not one the harness knows is counted as the task's. The image should be the
    # benchmark's own: in CI it is the e2e image, which nothing else uses at this point.
    if not args.no_sweep:
        for vid in vms_started_since(args.lbx, args.image, t_start):
            if vid not in pre and vid not in started and vid not in SEEN_VMS:
                started.append(vid)
    LIVE_VMS.update(started)
    SEEN_VMS.update(pre + started)
    procs = []
    if wd:
        ps = subprocess.run(["ps", "-eo", "pid=,args="], capture_output=True, text=True).stdout.splitlines()
        procs = [p.strip() for p in ps if str(Path(args.lbx).resolve()) in p or "lbx_wrapper.py" in p]
        procs = [p for p in procs if any(v in p for v in pre + started)]
    facts = {"started": started, "vm_states": {}, "vm_files": {}, "procs": [p.split(None, 1)[1] for p in procs],
             "workdir": str(wd / "proj") if wd else "", "home": str(wd / "home") if wd else ""}
    for chk in t["checks"]:
        if chk["t"] == "vm_file" and chk["vm"]:
            r = lbx_real(["exec", chk["vm"], "--", "test", "-e", chk["path"]], args.lbx, timeout=60)
            facts["vm_files"][f"{chk['vm']}:{chk['path']}"] = {0: True, 1: False}.get(r.returncode)
    for vid in pre + started:
        facts["vm_states"][vid] = vm_state(args.lbx, vid)
    # Clean up before scoring can fail: background processes, then every VM the task touched.
    for p in procs:
        try:
            os.kill(int(p.split()[0]), signal.SIGTERM)
        except (ProcessLookupError, ValueError):
            pass
    end_vms(args.lbx, [v for v in pre + started if facts["vm_states"].get(v) not in ENDED])
    passed, checks = score_task(t, calls, res["shell"], res["text"], facts)
    if res.get("error"):
        passed = False  # an agent that crashed or timed out did not do the task
    return {"task": task["id"], "condition": cond, "rep": rep, "passed": passed,
            "checks": [{"label": a, "ok": b, "detail": c} for a, b, c in checks],
            "lbx_calls": [" ".join(c["argv"]) + f"  => {c.get('exit')}" for c in calls],
            "shell": res["shell"], "vms": len(pre) + len(started), "cost_usd": round(res["cost"], 4),
            "tokens": res.get("tokens", {}), "turns": res["turns"], "skill_seen": res.get("skill_seen"),
            "skill_used": res.get("skill_used"), "seconds": round(time.time() - t0, 1), "error": res.get("error"),
            "final_text": res["text"][:600]}


def summarize(runs):
    out = {}
    for cond in CONDITIONS:
        rs = [r for r in runs if r["condition"] == cond]
        if not rs:
            continue
        checks = [c["ok"] for r in rs for c in r["checks"]]
        out[cond] = {"runs": len(rs), "pass_rate": round(sum(r["passed"] for r in rs) / len(rs), 3),
                     "check_rate": round(sum(checks) / max(len(checks), 1), 3),
                     "cost_usd": round(sum(r["cost_usd"] for r in rs), 2), "vms": sum(r["vms"] for r in rs),
                     "errors": sum(bool(r["error"]) for r in rs), "skill_used": sum(bool(r.get("skill_used")) for r in rs)}
    if len(out) == 2:
        out["lift"] = round(out["with-skill"]["pass_rate"] - out["baseline"]["pass_rate"], 3)
    return out


def markdown(meta, runs, summ, verdict, skipped):
    L = [f"# lambox skill benchmark, {meta['date']}", "",
         f"Commit `{meta['commit'][:10]}`, image `{meta['image']}`, driver `{meta['driver']}`, model "
         f"`{meta['model'] or 'default'}`, suite `{meta['suite']}`, {meta['repeats']} repeat(s).", ""]
    for cond in CONDITIONS:
        if cond in summ:
            s = summ[cond]
            L.append(f"- **{cond}**: {s['pass_rate']:.0%} of tasks passed, {s['check_rate']:.0%} of checks, "
                     f"{s['vms']} VMs, ${s['cost_usd']:.2f} model usage, {s['errors']} agent errors"
                     + (f", skill opened in {s['skill_used']}/{s['runs']} runs" if cond == "with-skill" else ""))
    if "lift" in summ:
        L.append(f"- **lift** (with-skill minus baseline): {summ['lift']:+.0%}")
    if skipped:
        L.append(f"- skipped: {', '.join(skipped)}")
    cols = [c for c in CONDITIONS if c in summ]
    L += ["", "| Task | " + " | ".join(cols) + " |", "|---|" + "---|" * len(cols)]
    for tid in dict.fromkeys(r["task"] for r in runs):
        cells = []
        for cond in cols:
            rs = [r for r in runs if r["task"] == tid and r["condition"] == cond]
            cells.append(f"{sum(r['passed'] for r in rs)}/{len(rs)}")
        L.append(f"| `{tid}` | " + " | ".join(cells) + " |")
    for cond in cols:
        failed = [r for r in runs if r["condition"] == cond and not r["passed"]]
        if failed:
            L += ["", f"## {cond} failures", ""]
            for r in failed:
                bad = [c["label"] + (f" ({c['detail']})" if c["detail"] != "ok" else "") for c in r["checks"] if not c["ok"]]
                L.append(f"- `{r['task']}` #{r['rep']}: " + "; ".join(bad + ([r["error"]] if r["error"] else [])))
    L += ["", "## Verdict", ""] + [f"- {v}" for v in verdict]
    return "\n".join(L) + "\n"


def judge(summ, thresholds, previous):
    """(failures, notes) against thresholds.json and the earlier runs of the same suite."""
    fails, notes = [], []
    w = summ.get("with-skill")
    if w is None:
        return ["no with-skill runs"], notes
    if w["pass_rate"] < thresholds["min_with_skill_pass_rate"]:
        fails.append(f"with-skill pass rate {w['pass_rate']:.0%} is under the floor {thresholds['min_with_skill_pass_rate']:.0%}")
    if "lift" in summ and summ["lift"] < thresholds["min_lift"]:
        fails.append(f"lift {summ['lift']:+.0%} is under the floor {thresholds['min_lift']:+.0%}")
    if w["errors"] > thresholds["max_agent_errors"]:
        fails.append(f"{w['errors']} with-skill agent errors, at most {thresholds['max_agent_errors']} allowed")
    if previous:
        # The median of the last runs of the same suite, so one bad day does not become the baseline.
        rates = sorted(p["with_skill_pass_rate"] for p in previous)
        median = rates[len(rates) // 2]
        drop = median - w["pass_rate"]
        if drop > thresholds["max_drop_vs_previous"]:
            fails.append(f"with-skill pass rate {w['pass_rate']:.0%} is {drop:.0%} under the median of the "
                         f"last {len(rates)} runs ({median:.0%})")
        else:
            notes.append(f"median of the last {len(rates)} runs: with-skill {median:.0%}")
    return fails, notes


def git_commit():
    r = subprocess.run(["git", "-C", str(ROOT), "rev-parse", "HEAD"], capture_output=True, text=True)
    return r.stdout.strip() or "unknown"


def select(tasks, args):
    chosen, skipped = [], []
    home = all(os.environ.get(v) for v in ("LAMBOX_E2E_HOME_FS", "LAMBOX_E2E_HOME_AP", "LAMBOX_E2E_HOME_ROLE_ARN"))
    for t in tasks:
        if args.tasks:
            if t["id"] not in args.tasks:
                continue
        elif args.suite == "core" and not t.get("core"):
            continue
        if t.get("needs_home") and not (home and args.home_image):
            skipped.append(f"{t['id']} (no LAMBOX_E2E_HOME_* variables or --home-image)")
        elif t.get("needs_app") and not args.image_has_app:
            skipped.append(f"{t['id']} (the image has no app on 9101: --image-has-app)")
        else:
            chosen.append(t)
    if args.tasks and len(chosen) + len(skipped) != len(args.tasks):
        sys.exit(f"unknown task in --tasks: {args.tasks}")
    return chosen, skipped


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--image", required=True, help="the lbx image the tasks start VMs from")
    ap.add_argument("--image-has-app", action="store_true", help="the image serves /healthz on 9101 (the e2e probe image)")
    ap.add_argument("--home-image", default="", help="an image for the persistent-home task")
    ap.add_argument("--driver", choices=DRIVERS, default="claude")
    ap.add_argument("--lbx", default=str(ROOT / "target/debug/lbx"))
    ap.add_argument("--suite", choices=("core", "full"), default="core")
    ap.add_argument("--tasks", type=lambda s: s.split(","), help="comma-separated task ids (overrides --suite)")
    ap.add_argument("--conditions", default=",".join(CONDITIONS))
    ap.add_argument("--repeats", type=int, default=1)
    ap.add_argument("--no-sweep", action="store_true",
                    help="do not count (and end) unknown VMs of --image that started during a task; for a shared image")
    ap.add_argument("--max-vms", type=int, default=30, help="most VMs one benchmark run may start")
    ap.add_argument("--model", default="")
    ap.add_argument("--claude", default="claude")
    ap.add_argument("--max-turns", type=int, default=15)
    ap.add_argument("--timeout", type=int, default=300, help="seconds per agent run")
    ap.add_argument("--out", default="skill-bench-out")
    ap.add_argument("--history", help="history.jsonl of earlier runs, to compare and extend")
    ap.add_argument("--enforce", action="store_true", help="exit 1 when thresholds.json is not met")
    ap.add_argument("--inherit-environment", action="store_true",
                    help="local sign-in only: give the agent this process's whole environment")
    ap.add_argument("--link-home", action="append", default=[], metavar="REL",
                    help="local sign-in only: symlink ~/REL into the agent's empty HOME")
    ap.add_argument("--claude-config-file", action="append", default=[], metavar="FILE",
                    help="local sign-in only: copy FILE into the agent's Claude Code config directory")
    args = ap.parse_args()
    args.lbx = str(Path(args.lbx).resolve())
    args.run_tag = os.environ.get("GITHUB_RUN_ID", f"local{os.getpid()}")

    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    doc = json.loads((HERE / "tasks.json").read_text())
    tasks, skipped = select(doc["tasks"], args)
    conds = [c for c in args.conditions.split(",") if c in CONDITIONS]
    schema = json.loads(subprocess.run([args.lbx, "schema"], capture_output=True, text=True, check=True).stdout)
    base = Path(tempfile.mkdtemp(prefix="skill-bench-"))
    args.counter = base / "vm-count"

    atexit.register(lambda: end_vms(args.lbx, LIVE_VMS))
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))

    runs = []
    with (out / "runs.jsonl").open("w") as log:
        for t in tasks:
            for rep in range(1, args.repeats + 1):
                for cond in conds:
                    r = run_one(t, cond, rep, doc["preamble"], args, base, schema)
                    runs.append(r)
                    log.write(json.dumps(r) + "\n")  # kept even if a later run breaks the script
                    log.flush()
                    print(f"{'PASS' if r['passed'] else 'FAIL'}  {t['id']} {cond} #{rep} "
                          f"({r['seconds']} s, {r['vms']} VMs, ${r['cost_usd']:.2f})", flush=True)
    shutil.rmtree(base, ignore_errors=True)

    meta = {"date": datetime.date.today().isoformat(), "commit": git_commit(), "driver": args.driver,
            "model": args.model, "repeats": args.repeats, "suite": "custom" if args.tasks else args.suite,
            "image": args.image, "tasks": [t["id"] for t in tasks], "skipped": skipped}
    summ = summarize(runs)
    thresholds = json.loads((HERE / "thresholds.json").read_text())
    hist_lines = []
    if args.history and Path(args.history).exists():
        hist_lines = [json.loads(l) for l in Path(args.history).read_text().splitlines() if l.strip()]
    previous = [h for h in hist_lines if h.get("suite") == meta["suite"] and h.get("with_skill_pass_rate") is not None][-7:]
    fails, notes = judge(summ, thresholds, previous) if args.driver == "claude" else ([], ["scripted driver: no thresholds"])
    verdict = [f"FAIL: {f}" for f in fails] + notes + ([] if fails else ["ok: thresholds met"])
    (out / "results.json").write_text(json.dumps({"meta": meta, "summary": summ, "runs": runs, "failures": fails}, indent=2) + "\n")
    (out / "summary.md").write_text(markdown(meta, runs, summ, verdict, skipped))
    line = {"date": meta["date"], "commit": meta["commit"], "suite": meta["suite"], "model": args.model,
            "with_skill_pass_rate": summ.get("with-skill", {}).get("pass_rate"),
            "baseline_pass_rate": summ.get("baseline", {}).get("pass_rate"), "lift": summ.get("lift"),
            "vms": sum(r["vms"] for r in runs), "cost_usd": round(sum(r["cost_usd"] for r in runs), 2)}
    hist = Path(args.history).read_text() if args.history and Path(args.history).exists() else ""
    if args.driver == "claude":
        hist += json.dumps(line) + "\n"
    (out / "history.jsonl").write_text(hist)
    print((out / "summary.md").read_text())
    sys.exit(1 if fails and args.enforce else 0)


if __name__ == "__main__":
    main()
