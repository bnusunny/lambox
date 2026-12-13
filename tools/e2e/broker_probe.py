"""Per-session AWS credentials (credential broker step 2) against a real MicroVM, with Claude Code
on Bedrock as the agent. Image: image/probe/variants/agent with `ALL`; execution role
lmv-probe-exec-role; session role lmv-probe-session-role (image/probe/iam/create-session-role.sh).

Two sessions for the same user `agent`:
- `s-agent`: the session role, narrowed by a session policy that allows Bedrock only;
- `s-wide`: the same role with no session policy.

Checks the environment the daemon gives a session, the identity STS reports, the session policy
taking `s3:ListAllMyBuckets` away, the token refused from anywhere but its own session, Claude Code
working with no credential setup of its own, new credentials after a resume, the audit lines in
the runtime log, and the AssumeRole and denied ListBuckets events in CloudTrail.

Costs money: one 512 MiB VM for a few minutes, plus a few Bedrock calls.

    sdks/python/.venv/bin/python tools/e2e/broker_probe.py lmv-broker-claude-arm64 \
        --region us-west-2 --profile harold
"""

from __future__ import annotations

import argparse
import json
import time

import boto3

from lambox import Daemon, Microvms

ACCOUNT = "048972532408"
EXEC_ROLE = f"arn:aws:iam::{ACCOUNT}:role/lmv-probe-exec-role"
SESSION_ROLE = f"arn:aws:iam::{ACCOUNT}:role/lmv-probe-session-role"
BEDROCK_ONLY = {"Version": "2012-10-17", "Statement": [
    {"Effect": "Allow", "Action": ["bedrock:InvokeModel", "bedrock:InvokeModelWithResponseStream"], "Resource": "*"}]}

failures = 0

# Fetch the session's credentials from the daemon the way an SDK does, then sign two calls with
# them. Prints no key material: the Arn, status codes, the Expiration and the key id's last four.
CALLS = r"""#!/bin/sh
tokfile=${TOKEN_FILE:-$AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE}
doc=$(curl -s -m 10 -w '\nstatus=%{http_code}' -H "Authorization: $(cat "$tokfile" 2>/dev/null)" "${CREDS_URI:-$AWS_CONTAINER_CREDENTIALS_FULL_URI}")
echo "$doc" | tail -1
body=$(echo "$doc" | head -n -1)
field() { echo "$body" | sed -n "s/.*\"$1\" *: *\"\([^\"]*\)\".*/\1/p"; }
ak=$(field AccessKeyId)
if [ -z "$ak" ]; then echo "refused: $(echo "$body" | sed -n 's/.*"message":"\([^"]*\)".*/\1/p')"; exit 0; fi
echo "expiration=$(field Expiration) key=...$(echo "$ak" | tail -c 5)"
sign() { svc=$1; shift; curl -s -m 10 --aws-sigv4 "aws:amz:us-west-2:$svc" --user "$ak:$(field SecretAccessKey)" -H "x-amz-security-token: $(field Token)" "$@"; }
sign sts --data "Action=GetCallerIdentity&Version=2011-06-15" https://sts.us-west-2.amazonaws.com/ | grep -o '<Arn>[^<]*</Arn>'
echo "s3-list-buckets=$(sign s3 -o /dev/null -w '%{http_code}' https://s3.us-west-2.amazonaws.com/)"
"""

AGENT_ENV = {
    "PATH": "/usr/local/bin:/usr/bin:/bin",
    "CLAUDE_CODE_USE_BEDROCK": "1",
    "ANTHROPIC_MODEL": "us.anthropic.claude-sonnet-4-6",
    "ANTHROPIC_SMALL_FAST_MODEL": "us.anthropic.claude-haiku-4-5-20251001-v1:0",
    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
    "DISABLE_AUTOUPDATER": "1",
}
TASK = ("In the current directory, write fib.js, a Node.js program that prints the 30th Fibonacci number "
        "(fib(1) = fib(2) = 1). Run it with node, then reply with only the number it printed.")


def check(name: str, ok: bool, detail: str = "") -> None:
    global failures
    print(f"{'PASS' if ok else 'FAIL'}  {name}{('  ' + detail) if detail and not ok else ''}", flush=True)
    failures += 0 if ok else 1


def sh(d: Daemon, cmd: str, **kw) -> str:
    r = d.run(["/bin/sh", "-c", cmd], timeout=kw.pop("timeout", 60), **kw)
    return (r.stdout + r.stderr).decode(errors="replace").strip()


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
        d.upload("/opt/broker/calls", CALLS.encode(), mode=0o755, mkdirs=True)
        s = d.session_put("s-agent", "agent", aws_role_arn=SESSION_ROLE, aws_policy=BEDROCK_ONLY)
        check("a session with aws reports its role", s.aws_role_arn == SESSION_ROLE, repr(s))
        d.session_put("s-wide", "agent", aws_role_arn=SESSION_ROLE)
        d.session_put("s-plain", "nobody")

        names = sh(d, "env | sed 's/=.*//' | grep '^AWS_' | sort | tr '\\n' ' '", session="s-agent")
        check("the session's environment names the endpoint and region, and holds no key",
              names.split() == ["AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE", "AWS_CONTAINER_CREDENTIALS_FULL_URI", "AWS_DEFAULT_REGION", "AWS_REGION"], names)
        perms = sh(d, "stat -c '%a %U' /run/lambox/sessions/s-agent.token")
        check("the token file is the session user's alone", perms == "400 agent", perms)

        narrow = sh(d, "/opt/broker/calls", session="s-agent")
        print("      s-agent: " + narrow.replace("\n", " | "))
        check("s-agent gets credentials", "status=200" in narrow, narrow)
        check("STS sees the session role, named for the session",
              f"assumed-role/lmv-probe-session-role/lmv-s-agent</Arn>" in narrow, narrow)
        check("the session policy takes ListBuckets away", "s3-list-buckets=403" in narrow, narrow)
        wide = sh(d, "/opt/broker/calls", session="s-wide")
        print("      s-wide:  " + wide.replace("\n", " | "))
        check("without a session policy the role keeps it", "s3-list-buckets=200" in wide and "lambox-s-wide</Arn>" in wide, wide)
        md = sh(d, "curl -s -m 3 -o /dev/null -w '%{http_code}' -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' "
                   "http://169.254.169.254/latest/api/token; echo \" exit=$?\"", session="s-agent")
        check("the session still cannot reach the execution role", md == "000 exit=7", md)

        tok = "TOKEN_FILE=/run/lambox/sessions/s-agent.token CREDS_URI=http://127.0.0.1:9180/v1/creds/aws /opt/broker/calls"
        other = sh(d, tok, session="s-wide")
        check("s-agent's token from another session of the same user is refused",
              "status=403" in other and "not the session's cgroup" in other, other)
        outside = sh(d, tok, user="agent")
        check("and from the same user outside any session", "status=403" in outside and "not the session's cgroup" in outside, outside)
        root = sh(d, tok)
        check("and from root", "status=403" in root and "not the session's" in root, root)
        nobody = sh(d, "TOKEN_FILE=/nonexistent CREDS_URI=http://127.0.0.1:9180/v1/creds/aws /opt/broker/calls; "
                       "cat /run/lambox/sessions/s-agent.token >/dev/null 2>&1; echo read=$?", session="s-plain")
        check("another user cannot read the token, and no token is refused", "status=403" in nobody and "read=1" in nobody, nobody)

        sh(d, "mkdir -p /home/agent/work", session="s-agent")
        t0 = time.monotonic()
        out = sh(d, f"cd /home/agent/work && claude -p {json.dumps(TASK)} --output-format json --dangerously-skip-permissions --max-turns 12 2>/tmp/claude.err; echo",
                 session="s-agent", env=AGENT_ENV, timeout=420)
        try:
            doc = json.loads(out.splitlines()[0])
        except (ValueError, IndexError):
            doc = {}
        print(f"      claude: {json.dumps({k: doc.get(k) for k in ('is_error', 'result', 'num_turns', 'total_cost_usd')})} ({time.monotonic() - t0:.1f} s)")
        check("Claude Code on Bedrock works in the session with no credential setup", doc.get("result") == "832040" and not doc.get("is_error"), out[:300])

        before = sh(d, "/opt/broker/calls | sed -n 2p", session="s-agent")
        vms.suspend(vm.microvm_id)
        vms.wait(vm.microvm_id, ["SUSPENDED"])
        vms.resume(vm.microvm_id)
        vms.wait(vm.microvm_id, ["RUNNING"])
        d.wait_ready(120)
        after = sh(d, "/opt/broker/calls | sed -n 2p", session="s-agent")
        print(f"      before resume: {before}; after: {after}")
        check("after a resume the session gets newly minted credentials", before != after and after.startswith("expiration="), f"{before} / {after}")
        d.session_delete("s-agent")
        gone = sh(d, tok, user="agent")
        check("after DELETE the token is refused and its file is gone", "status=403" in gone or "refused" in gone, gone)
    finally:
        vms.terminate(vm.microvm_id)

    session = boto3.Session(profile_name=a.profile, region_name=a.region)
    logs = session.client("logs")
    group = f"/aws/lambda-microvms/{a.image}"
    lines: list[str] = []
    for _ in range(12):
        try:
            page = logs.filter_log_events(logGroupName=group, filterPattern='"aws credentials"', startTime=int(started * 1000))
            lines = [e["message"].strip() for e in page.get("events", []) if vm.microvm_id in e["logStreamName"]]
        except logs.exceptions.ResourceNotFoundException:
            lines = []
        if any("refused" in l for l in lines) and any("until" in l for l in lines):
            break
        time.sleep(10)
    for l in lines[:8]:
        print("      log: " + l[:200])
    check("the runtime log has the mints and the refusals, without values",
          any("session s-agent aws credentials for" in l for l in lines) and any("refused" in l for l in lines)
          and not any("SecretAccessKey" in l for l in lines))

    trail = session.client("cloudtrail")
    deadline = time.time() + 15 * 60
    assumed = denied = None
    while time.time() < deadline and not (assumed and denied):
        for name in ("AssumeRole", "ListBuckets"):
            for e in trail.lookup_events(LookupAttributes=[{"AttributeKey": "EventName", "AttributeValue": name}],
                                         StartTime=started - 60).get("Events", []):
                ev = json.loads(e["CloudTrailEvent"])
                if name == "AssumeRole" and (ev.get("requestParameters") or {}).get("roleSessionName") == "lambox-s-agent":
                    assumed = ev
                if name == "ListBuckets" and ev.get("errorCode") == "AccessDenied" and "lambox-s-agent" in json.dumps(ev.get("userIdentity")):
                    denied = ev
        if not (assumed and denied):
            time.sleep(30)
    if assumed:
        rp = assumed["requestParameters"]
        print(f"      AssumeRole by {assumed['userIdentity'].get('arn')}: sourceIdentity={rp.get('sourceIdentity')} "
              f"tags={[t.get('key') for t in rp.get('tags', [])]} policy={'policy' in rp}")
    check("CloudTrail: AssumeRole by the execution role, with the session's source identity and tags",
          bool(assumed) and "lmv-probe-exec-role" in assumed["userIdentity"].get("arn", "")
          and assumed["requestParameters"].get("sourceIdentity") == "lambox-s-agent", "not found within 15 minutes" if not assumed else "")
    if denied:
        print(f"      ListBuckets denied for {denied['userIdentity'].get('arn')}, "
              f"sourceIdentity={denied['userIdentity'].get('sessionContext', {}).get('sourceIdentity')}")
    check("CloudTrail: the denied ListBuckets, tied to the session", bool(denied), "not found within 15 minutes")
    print(f"failures: {failures}")
    return failures


if __name__ == "__main__":
    raise SystemExit(main())
