"""Claude Code on Bedrock working on a real repository in a MicroVM session, with both kinds of
brokered credentials: AWS (Bedrock, through the session role) and git (a GitHub App token, read
only). Image: image/probe/variants/agent with `ALL` (lmv-broker-git-arm64); execution role
lmv-probe-exec-role; session role lmv-probe-session-role; vendor lmv-probe-github-vendor.

The task: clone the private bnusunny/lambox, run the Node.js SDK's tests with none skipped (the
daemon tests need an lambox-init binary, which the agent has to find), and report the counts.
Nothing is pushed. Prints the agent's answer, turns, time and Bedrock cost at list price.

Costs money: one 512 MiB VM for up to 15 minutes, plus Bedrock calls (well under $1).

    sdks/python/.venv/bin/python tools/e2e/claude_repo_probe.py lmv-broker-git-arm64 \
        --region us-west-2 --profile harold
"""

from __future__ import annotations

import argparse
import json
import re
import time

from lambox import Daemon, Microvms

ACCOUNT = "048972532408"
EXEC_ROLE = f"arn:aws:iam::{ACCOUNT}:role/lmv-probe-exec-role"
SESSION_ROLE = f"arn:aws:iam::{ACCOUNT}:role/lmv-probe-session-role"
VENDOR = "lmv-probe-github-vendor"
BEDROCK_ONLY = {"Version": "2012-10-17", "Statement": [
    {"Effect": "Allow", "Action": ["bedrock:InvokeModel", "bedrock:InvokeModelWithResponseStream"], "Resource": "*"}]}
ENV = {
    "HOME": "/home/agent",
    "PATH": "/usr/local/bin:/usr/bin:/bin",
    "GIT_TERMINAL_PROMPT": "0",
    "CLAUDE_CODE_USE_BEDROCK": "1",
    "ANTHROPIC_MODEL": "us.anthropic.claude-sonnet-4-6",
    "ANTHROPIC_SMALL_FAST_MODEL": "us.anthropic.claude-haiku-4-5-20251001-v1:0",
    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
    "DISABLE_AUTOUPDATER": "1",
}
TASK = ("Clone https://github.com/bnusunny/lambox into ./lambox (git is already set up to authenticate). "
        "Run the Node.js SDK's test suite in lambox/sdks/node with no tests skipped: if tests are skipped, "
        "read why and fix the environment (do not change any file in the repository). "
        "When done, reply with exactly one line: tests=<n> pass=<n> fail=<n> skipped=<n> "
        "followed by one sentence saying what you had to set up.")

failures = 0


def check(name: str, ok: bool, detail: str = "") -> None:
    global failures
    print(f"{'PASS' if ok else 'FAIL'}  {name}{('  ' + detail) if detail and not ok else ''}", flush=True)
    failures += 0 if ok else 1


def sh(d: Daemon, cmd: str, timeout: int = 60) -> str:
    r = d.run(["/bin/sh", "-c", cmd], timeout=timeout, env=ENV, session="s-claude")
    return (r.stdout + r.stderr).decode(errors="replace").strip()


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("image")
    parser.add_argument("--region")
    parser.add_argument("--profile")
    a = parser.parse_args()
    vms = Microvms(region=a.region, profile=a.profile)
    vm = vms.run(a.image, execution_role=EXEC_ROLE, max_idle_seconds=900, max_duration_seconds=1800)
    print(f"# {a.image}: {vm.microvm_id}", flush=True)
    try:
        d = vms.daemon(vm.microvm_id)
        s = d.session_put("s-claude", "agent", aws_role_arn=SESSION_ROLE, aws_policy=BEDROCK_ONLY,
                          git=[{"host": "github.com", "repositories": ["bnusunny/lambox"],
                                "permissions": {"contents": "read"}, "vendor": VENDOR}])
        check("the session has Bedrock through the session role and git through the vendor",
              s.aws_role_arn == SESSION_ROLE and s.git_hosts == ["github.com"], repr(s))
        keys = sh(d, "env | grep -c -E '^AWS_(ACCESS_KEY_ID|SECRET_ACCESS_KEY|SESSION_TOKEN)='; true")
        check("no AWS key in the agent's environment", keys == "0", keys)
        print(f"      claude: {sh(d, 'claude --version')}", flush=True)

        t0 = time.monotonic()
        out = sh(d, f"mkdir -p /home/agent/work && cd /home/agent/work && claude -p {json.dumps(TASK)} "
                    "--output-format json --dangerously-skip-permissions --max-turns 40 2>/tmp/claude.err; echo; "
                    "tail -3 /tmp/claude.err >&2", timeout=900)
        took = time.monotonic() - t0
        try:
            doc = json.loads(out.splitlines()[0])
        except (ValueError, IndexError):
            doc = {}
        result = str(doc.get("result") or "")
        print(f"      result: {result[:600]}")
        print(f"      {json.dumps({k: doc.get(k) for k in ('is_error', 'num_turns', 'duration_ms', 'total_cost_usd')})} ({took:.0f} s)")
        check("Claude Code finished without an error", bool(doc) and not doc.get("is_error"), out[:400])
        m = re.search(r"tests=(\d+) pass=(\d+) fail=(\d+) skipped=(\d+)", result)
        check("it reports the counts", bool(m), result[:200])
        if m:
            tests, passed, failed, skipped = map(int, m.groups())
            check("every test passed and none was skipped", tests == passed and tests > 0 and failed == 0 and skipped == 0,
                  m.group(0))
        cloned = sh(d, "git -C /home/agent/work/lambox log -1 --format='%h %s' 2>&1")
        print(f"      clone: {cloned}")
        check("the clone of the private repository is there", not cloned.startswith("fatal"), cloned)
        clean = sh(d, "git -C /home/agent/work/lambox status --porcelain --untracked-files=no | wc -l")
        check("it changed no tracked file", clean == "0", clean)
    finally:
        vms.terminate(vm.microvm_id)
    print(f"failures: {failures}")
    return failures


if __name__ == "__main__":
    raise SystemExit(main())
