"""Allow-list egress for sessions (`egress: allow`) against a real MicroVM. Image:
image/probe/variants/agent with `ALL`; execution role lmv-probe-exec-role; session role
lmv-probe-session-role.

Session `s-allow` (user `agent`) may reach github.com, `*.amazonaws.com` on port 443, and
1.1.1.1 on port 443. Checks names that resolve and names that do not, connects allowed and
refused by address and by port, DNS sent straight to 8.8.8.8 still answered by the session's
resolver, no AAAA answers, the metadata service, loopback and the credentials endpoint, the
same user outside the session unaffected, the refusals in the runtime log, and Claude Code on
Bedrock working with only `*.amazonaws.com:443` allowed.

Costs money: one 512 MiB VM for a few minutes, plus a few Bedrock calls.

    sdks/python/.venv/bin/python tools/e2e/egress_probe.py lmv-broker-egress-arm64 \
        --region us-west-2 --profile harold
"""

from __future__ import annotations

import argparse
import json
import time

import boto3

from lambda_microvms import Daemon, Microvms

ACCOUNT = "048972532408"
EXEC_ROLE = f"arn:aws:iam::{ACCOUNT}:role/lmv-probe-exec-role"
SESSION_ROLE = f"arn:aws:iam::{ACCOUNT}:role/lmv-probe-session-role"
BEDROCK_ONLY = {"Version": "2012-10-17", "Statement": [
    {"Effect": "Allow", "Action": ["bedrock:InvokeModel", "bedrock:InvokeModelWithResponseStream"], "Resource": "*"}]}
ALLOW = ["github.com", "*.amazonaws.com:443", "1.1.1.1:443"]
ENV = {"PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": "/home/agent"}
AGENT_ENV = {
    **ENV,
    "CLAUDE_CODE_USE_BEDROCK": "1",
    "ANTHROPIC_MODEL": "us.anthropic.claude-sonnet-4-6",
    "ANTHROPIC_SMALL_FAST_MODEL": "us.anthropic.claude-haiku-4-5-20251001-v1:0",
    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
    "DISABLE_AUTOUPDATER": "1",
}
TASK = ("In the current directory, write fib.js, a Node.js program that prints the 30th Fibonacci number "
        "(fib(1) = fib(2) = 1). Run it with node, then reply with only the number it printed.")

# Node's resolver, which sends its own DNS packets (c-ares), to any server we name.
RESOLVE = r"""
const { Resolver } = require("dns").promises;
const [server, name, kind] = process.argv.slice(2);
const r = new Resolver({ timeout: 3000, tries: 1 });
r.setServers([server]);
(kind === "6" ? r.resolve6(name) : r.resolve4(name))
  .then((a) => console.log("ok " + a.join(",")))
  .catch((e) => console.log("err " + e.code));
"""

failures = 0


def check(name: str, ok: bool, detail: str = "") -> None:
    global failures
    print(f"{'PASS' if ok else 'FAIL'}  {name}{('  ' + detail) if detail and not ok else ''}", flush=True)
    failures += 0 if ok else 1


def sh(d: Daemon, cmd: str, session: str | None = "s-allow", user: str | None = None, timeout: int = 60, env=None) -> str:
    r = d.run(["/bin/sh", "-c", cmd], timeout=timeout, env=env or ENV, session=session, user=user)
    return (r.stdout + r.stderr).decode(errors="replace").strip()


def curl(d: Daemon, url: str, **kw) -> str:
    return sh(d, f"curl -sk -m 8 -o /dev/null -w '%{{http_code}}' {url}; echo \" exit=$?\"", **kw)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("image")
    parser.add_argument("--region")
    parser.add_argument("--profile")
    parser.add_argument("--ttl", action="store_true", help="also wait out a learned address's TTL (3.5 min)")
    a = parser.parse_args()
    vms = Microvms(region=a.region, profile=a.profile)
    started = time.time()
    vm = vms.run(a.image, execution_role=EXEC_ROLE, max_idle_seconds=900)
    print(f"# {a.image}: {vm.microvm_id}", flush=True)
    try:
        d = vms.daemon(vm.microvm_id)
        d.upload("/opt/probe/resolve.js", RESOLVE.encode(), mode=0o755, mkdirs=True)
        s = d.session_put("s-allow", "agent", egress="allow", allow=ALLOW,
                          aws_role_arn=SESSION_ROLE, aws_policy=BEDROCK_ONLY)
        check("the session reports its allow list", s.egress.value == "allow" and s.allow == ALLOW, repr(s))
        print(f"      resolv.conf: {sh(d, 'grep nameserver /etc/resolv.conf | head -3', session=None)}")

        got = sh(d, "getent ahostsv4 github.com | head -1")
        check("an allowed name resolves", bool(got) and got.split()[0].count(".") == 3, got)
        check("and is reachable", curl(d, "https://github.com/").startswith(("200", "301", "302")), curl(d, "https://github.com/"))
        refused = sh(d, "getent ahostsv4 example.com; echo exit=$?")
        check("a name not on the list does not resolve", refused.endswith("exit=2"), refused)
        check("and curl cannot reach it", curl(d, "https://example.com/").endswith("exit=6"), curl(d, "https://example.com/"))
        aws = curl(d, "https://bedrock-runtime.us-west-2.amazonaws.com/")
        check("a wildcard name is reachable on its port", aws.endswith("exit=0") and not aws.startswith("000"), aws)
        port80 = curl(d, "http://bedrock-runtime.us-west-2.amazonaws.com/")
        check("but not on another port", port80.endswith("exit=7"), port80)
        check("the apex of a wildcard does not resolve", sh(d, "getent ahostsv4 amazonaws.com; echo exit=$?").endswith("exit=2"))

        one = curl(d, "https://1.1.1.1/")
        check("an allowed address and port is reachable", one.endswith("exit=0"), one)
        check("the same address on another port is refused", curl(d, "http://1.1.1.1/").endswith("exit=7"))
        check("another address is refused", curl(d, "https://1.0.0.1/").endswith("exit=7"))
        gh_ip = got.split()[0] if got else "140.82.112.3"
        check("an address learned from DNS is reachable by address too", curl(d, f"-H 'Host: github.com' https://{gh_ip}/").endswith("exit=0"))

        direct = sh(d, "node /opt/probe/resolve.js 8.8.8.8 example.com")
        check("DNS sent straight to 8.8.8.8 is answered by the session's resolver (refused)", direct == "err ENOTFOUND", direct)
        direct_ok = sh(d, "node /opt/probe/resolve.js 8.8.8.8 github.com")
        check("and an allowed name still resolves that way", direct_ok.startswith("ok "), direct_ok)
        aaaa = sh(d, "node /opt/probe/resolve.js 8.8.8.8 github.com 6")
        check("no AAAA answers", aaaa in ("err ENODATA", "ok "), aaaa)
        v6 = sh(d, "curl -s -m 5 -o /dev/null -6 https://[2606:4700:4700::1111]/; echo exit=$?")
        check("IPv6 is refused", v6.endswith("exit=7"), v6)

        md = curl(d, "http://169.254.169.254/latest/meta-data/")
        check("the metadata service is refused", md.endswith("exit=7"), md)
        creds = sh(d, "curl -s -m 5 -o /dev/null -w '%{http_code}' -H \"Authorization: $(cat $AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE)\" $AWS_CONTAINER_CREDENTIALS_FULL_URI")
        check("the credentials endpoint on loopback works", creds == "200", creds)
        outside = curl(d, "https://example.com/", session=None, user="agent")
        check("the same user outside the session is not limited", outside.startswith(("200", "301", "302")), outside)

        if a.ttl:
            # github.com's TTL is 60 s: the floor (60 s) plus the grace (120 s) plus a sweep (15 s).
            ip = sh(d, "getent ahostsv4 github.com | head -1").split()[0]
            by_ip = f"-H 'Host: github.com' https://{ip}/"
            check("a learned address is reachable", curl(d, by_ip).endswith("exit=0"))
            print("      waiting 210 s for it to expire", flush=True)
            time.sleep(210)
            expired = curl(d, by_ip)
            check("after its TTL and the grace it is refused", expired.endswith("exit=7"), expired)
            again = sh(d, f"getent ahostsv4 github.com | grep -c '^{ip} '")
            renewed = curl(d, by_ip)
            check("a new lookup allows it again", renewed.endswith("exit=0") or again == "0", f"{again} {renewed}")

        sh(d, "mkdir -p /home/agent/work")
        t0 = time.monotonic()
        out = sh(d, f"cd /home/agent/work && claude -p {json.dumps(TASK)} --output-format json "
                    "--dangerously-skip-permissions --max-turns 12 2>/tmp/claude.err; echo; tail -3 /tmp/claude.err >&2",
                 env=AGENT_ENV, timeout=420)
        try:
            doc = json.loads(out.splitlines()[0])
        except (ValueError, IndexError):
            doc = {}
        print(f"      claude: {json.dumps({k: doc.get(k) for k in ('is_error', 'result', 'num_turns', 'total_cost_usd')})} "
              f"({time.monotonic() - t0:.0f} s)")
        check("Claude Code on Bedrock works with only *.amazonaws.com:443 allowed",
              doc.get("result") == "832040" and not doc.get("is_error"), out[:300])
        d.session_delete("s-allow")
    finally:
        vms.terminate(vm.microvm_id)

    logs = boto3.Session(profile_name=a.profile, region_name=a.region).client("logs")
    lines: list[str] = []
    for _ in range(12):
        try:
            page = logs.filter_log_events(logGroupName=f"/aws/lambda-microvms/{a.image}", filterPattern='"egress"',
                                          startTime=int(started * 1000))
            lines = [e["message"].strip() for e in page.get("events", []) if vm.microvm_id in e["logStreamName"]]
        except logs.exceptions.ResourceNotFoundException:
            lines = []
        if any("example.com is not allowed" in l for l in lines):
            break
        time.sleep(10)
    names = sorted({l.split("refused: ")[1].split(" ")[0] for l in lines if "refused: " in l})
    print(f"      log: {len(lines)} egress lines; refused names: {names[:12]}")
    check("the runtime log has the resolver and the refused names",
          any("allow list (3 entries)" in l for l in lines) and "example.com" in names)
    print(f"failures: {failures}")
    return failures


if __name__ == "__main__":
    raise SystemExit(main())
