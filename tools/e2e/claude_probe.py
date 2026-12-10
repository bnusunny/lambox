"""Prototype: Claude Code on Bedrock inside a MicroVM, as an unprivileged user, with the execution
role fenced away from it and served through a credential endpoint instead
(image/probe/variants/agent). Option 2 of the coding-agent options, minus the per-session role
and the egress allow list (docs/design/CREDENTIAL-BROKER.md).

Costs money: one 512 MiB VM for a few minutes, plus a few Bedrock calls.

    sdks/python/.venv/bin/python tools/e2e/claude_probe.py lmv-agent-claude-arm64 \
        --role arn:aws:iam::048972532408:role/lmv-probe-exec-role --region us-west-2 --profile harold
"""

from __future__ import annotations

import argparse
import json
import time

from lambda_microvms import Daemon, Microvms

PORT = 9180
TOKEN_FILE = "/run/lmv/agent-token"
AGENT_ENV = {
    "HOME": "/home/agent",
    "PATH": "/usr/local/bin:/usr/bin:/bin",
    "CLAUDE_CODE_USE_BEDROCK": "1",
    "AWS_REGION": "us-west-2",
    "ANTHROPIC_MODEL": "us.anthropic.claude-sonnet-4-6",
    "ANTHROPIC_SMALL_FAST_MODEL": "us.anthropic.claude-haiku-4-5-20251001-v1:0",
    # The AWS SDK's container-credentials provider: a loopback URL and a token file. No key in
    # the environment.
    "AWS_CONTAINER_CREDENTIALS_FULL_URI": f"http://127.0.0.1:{PORT}/",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE": TOKEN_FILE,
    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
    "DISABLE_AUTOUPDATER": "1",
}
TASK = ("In the current directory, write fib.js, a Node.js program that prints the 30th Fibonacci number "
        "(fib(1) = fib(2) = 1). Run it with node, then reply with only the number it printed.")
AGAIN = "Run fib.js with node again and reply with only the number it printed."


def sh(d: Daemon, cmd: str, user: str | None = None, env: dict | None = None, label: str = "", timeout: int = 120) -> str:
    r = d.run(["/bin/sh", "-c", cmd], user=user, env=env, timeout=timeout)
    print(f"\n$ [{user or 'root'}] {label or cmd}\n  exit {r.exit_code}")
    for line in (r.stdout + r.stderr).decode(errors="replace").rstrip().splitlines()[-25:]:
        print(f"  | {line}")
    return r.stdout.decode(errors="replace")


def claude(d: Daemon, prompt: str, label: str) -> None:
    t0 = time.monotonic()
    out = sh(d, f"cd /home/agent/work && claude -p {json.dumps(prompt)} --output-format json "
                "--dangerously-skip-permissions --max-turns 12 2>/tmp/claude.err; echo; tail -5 /tmp/claude.err >&2",
             user="agent", env=AGENT_ENV, label=label, timeout=420)
    print(f"  ({time.monotonic() - t0:.1f} s)")
    try:
        doc = json.loads(out.strip().splitlines()[0])
        keep = {k: doc.get(k) for k in ("is_error", "result", "num_turns", "duration_ms", "total_cost_usd", "subtype")}
        print(f"  => {json.dumps(keep)}")
    except (ValueError, IndexError):
        print("  => no JSON result")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("image")
    parser.add_argument("--role", required=True)
    parser.add_argument("--region")
    parser.add_argument("--profile")
    a = parser.parse_args()
    vms = Microvms(region=a.region, profile=a.profile)
    vm = vms.run(a.image, execution_role=a.role, max_idle_seconds=900)
    print(f"# {a.image}: {vm.microvm_id}")
    try:
        d = vms.daemon(vm.microvm_id)
        sh(d, "node --version; claude --version; id agent; claude --help | grep -E -- '--(dangerously-skip-permissions|output-format|max-turns|print)' | cut -c1-110",
           label="tools, and the flags this driver uses")

        print("\n## the fence and the credential endpoint")
        sh(d, "ip route add prohibit 169.254.169.254/32 table 100 && ip rule add pref 100 uidrange 1-4294967294 lookup 100 && echo FENCE=ok",
           label="routing fence: only root reaches the metadata service")
        sh(d, "curl -s -m 3 -o /dev/null -w '%{http_code}' -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' "
              "http://169.254.169.254/latest/api/token; echo \" curl-exit=$?\"", user="agent", label="agent -> metadata service")
        sh(d, f"mkdir -p /run/lmv && setsid -f node /opt/lmv/broker-shim.mjs {PORT} {TOKEN_FILE} agent > /var/log/broker-shim.log 2>&1; "
              f"sleep 1; cat /var/log/broker-shim.log; ls -l {TOKEN_FILE}", label="start the credential endpoint as root")
        sh(d, f"curl -s -m 3 -H \"Authorization: $(cat {TOKEN_FILE})\" http://127.0.0.1:{PORT}/ | grep -o '\"[A-Za-z]*\":' | tr '\\n' ' '; echo; "
              f"curl -s -m 3 -o /dev/null -w 'no token: %{{http_code}}\\n' http://127.0.0.1:{PORT}/",
           user="agent", label="agent -> credential endpoint (field names only)")
        sh(d, "env | sed 's/=.*//' | grep -c -E '^AWS_(ACCESS_KEY_ID|SECRET_ACCESS_KEY|SESSION_TOKEN)$' || true",
           user="agent", env=AGENT_ENV, label="AWS key variables in the agent's environment (count)")

        print("\n## Claude Code on Bedrock, as agent")
        sh(d, "mkdir -p /home/agent/work && cd /home/agent/work && git init -q && echo ok", user="agent", env=AGENT_ENV, label="a git workspace")
        claude(d, TASK, "claude -p: write and run fib.js")
        sh(d, "cat /home/agent/work/fib.js; echo ---; node /home/agent/work/fib.js; ls -l /home/agent/work", label="what it wrote, run by root")

        print("\n## after suspend and resume")
        vms.suspend(vm.microvm_id)
        vms.wait(vm.microvm_id, ["SUSPENDED"])
        vms.resume(vm.microvm_id)
        vms.wait(vm.microvm_id, ["RUNNING"])
        d.wait_ready(120)
        claude(d, AGAIN, "claude -p again, after resume")
        # The bracket keeps the pattern from matching this shell's own command line.
        sh(d, "pkill -USR1 -f '[b]roker-shim.mjs'; sleep 0.5; tail -3 /var/log/broker-shim.log", label="how many credential requests the shim served")
    finally:
        vms.terminate(vm.microvm_id)
        print(f"\nterminate {vm.microvm_id}: {vms.wait(vm.microvm_id, ['TERMINATED', 'TERMINATING'], 120).state}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
