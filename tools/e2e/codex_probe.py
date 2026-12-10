"""Codex CLI on Bedrock in a MicroVM session, with only the broker's AWS credentials. Image:
image/probe/variants/agent with `ALL` (lmv-broker-egress2-arm64); execution role
lmv-probe-exec-role; session role lmv-probe-session-role, which may invoke the OpenAI models
(image/probe/iam/session-role-openai-policy.json).

Installs Codex from npm as root (outside any session), then runs `codex exec` in a session
whose only network is Bedrock Runtime in the region, with Codex's built-in
`amazon-bedrock-runtime` provider and no OpenAI login. Prints which other names Codex tried
to reach (refused by the allow list, from the runtime log).

Costs money: one 512 MiB VM for a few minutes, plus a few Bedrock calls.

    sdks/python/.venv/bin/python tools/e2e/codex_probe.py lmv-broker-egress2-arm64 \
        --region us-west-2 --profile harold
"""

from __future__ import annotations

import argparse
import time

import boto3

from lambda_microvms import Daemon, Microvms

ACCOUNT = "048972532408"
EXEC_ROLE = f"arn:aws:iam::{ACCOUNT}:role/lmv-probe-exec-role"
SESSION_ROLE = f"arn:aws:iam::{ACCOUNT}:role/lmv-probe-session-role"
BEDROCK_ONLY = {"Version": "2012-10-17", "Statement": [
    {"Effect": "Allow", "Action": ["bedrock:InvokeModel", "bedrock:InvokeModelWithResponseStream"], "Resource": "*"}]}
MODEL = "us.openai.gpt-6-astra"
CONFIG = f"""model_provider = "amazon-bedrock-runtime"
model = "{MODEL}"
web_search = "disabled"
"""
ENV = {"PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": "/home/agent"}
TASK = ("In the current directory, write fib.js, a Node.js program that prints the 30th Fibonacci number "
        "(fib(1) = fib(2) = 1). Run it with node, then reply with only the number it printed.")

failures = 0


def check(name: str, ok: bool, detail: str = "") -> None:
    global failures
    print(f"{'PASS' if ok else 'FAIL'}  {name}{('  ' + detail) if detail and not ok else ''}", flush=True)
    failures += 0 if ok else 1


def sh(d: Daemon, cmd: str, session: str | None = "s-codex", timeout: int = 60) -> tuple[int, str]:
    r = d.run(["/bin/sh", "-c", cmd], timeout=timeout, env=ENV, session=session)
    return r.exit_code, (r.stdout + r.stderr).decode(errors="replace").strip()


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("image")
    parser.add_argument("--region")
    parser.add_argument("--profile")
    a = parser.parse_args()
    vms = Microvms(region=a.region, profile=a.profile)
    started = time.time()
    vm = vms.run(a.image, execution_role=EXEC_ROLE, max_idle_seconds=900)
    print(f"# {a.image}: {vm.microvm_id}", flush=True)
    try:
        d = vms.daemon(vm.microvm_id)
        t0 = time.monotonic()
        code, out = sh(d, "npm install -g --prefix /usr/local @openai/codex 2>&1 | tail -2; codex --version",
                       session=None, timeout=300)
        print(f"      install ({time.monotonic() - t0:.0f} s): {out.splitlines()[-1] if out else ''}")
        check("Codex installs from npm on arm64", code == 0 and "codex" in out.lower(), out[-300:])

        d.upload("/home/agent/.codex/config.toml", CONFIG.encode(), mkdirs=True)
        sh(d, "chown -R agent:agent /home/agent/.codex && mkdir -p /home/agent/work && chown agent:agent /home/agent/work",
           session=None)
        d.session_put("s-codex", "agent", egress="allow", allow=[f"bedrock-runtime.{a.region}.amazonaws.com:443"],
                      aws_role_arn=SESSION_ROLE, aws_policy=BEDROCK_ONLY)
        _, auth = sh(d, "ls ~/.codex; env | grep -c -E '^(OPENAI_API_KEY|CODEX_API_KEY|AWS_BEARER_TOKEN_BEDROCK|AWS_ACCESS_KEY_ID)='; true")
        check("no OpenAI login, API key or AWS key in the session", "auth.json" not in auth and auth.endswith("0"), auth)

        t0 = time.monotonic()
        code, out = sh(d, f"cd /home/agent/work && codex exec --skip-git-repo-check --sandbox danger-full-access "
                          f"'{TASK}' 2>/tmp/codex.err; echo \"exit=$?\"; tail -15 /tmp/codex.err", timeout=420)
        took = time.monotonic() - t0
        print(f"      codex exec ({took:.0f} s):")
        for line in out.splitlines()[-20:]:
            print(f"        | {line[:200]}")
        check("codex exec on Bedrock answers with only the broker's credentials",
              "832040" in out.split("exit=")[0] and "exit=0" in out, out[-400:])
        _, made = sh(d, "cat /home/agent/work/fib.js 2>&1 | head -3; node /home/agent/work/fib.js")
        check("and the file it wrote runs", made.endswith("832040"), made)
    finally:
        vms.terminate(vm.microvm_id)

    logs = boto3.Session(profile_name=a.profile, region_name=a.region).client("logs")
    lines: list[str] = []
    for _ in range(9):
        try:
            page = logs.filter_log_events(logGroupName=f"/aws/lambda-microvms/{a.image}", filterPattern='"egress refused"',
                                          startTime=int(started * 1000))
            lines = [e["message"].strip() for e in page.get("events", []) if vm.microvm_id in e["logStreamName"]]
        except logs.exceptions.ResourceNotFoundException:
            lines = []
        if lines:
            break
        time.sleep(10)
    names = sorted({l.split("refused: ")[1].split(" ")[0] for l in lines if "refused: " in l})
    print(f"      names Codex tried that the allow list refused: {names or 'none'}")
    print(f"failures: {failures}")
    return failures


if __name__ == "__main__":
    raise SystemExit(main())
