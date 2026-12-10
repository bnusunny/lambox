"""Credential renewal over an hour in one VM (credential broker step 2's open point).

A session with `duration_seconds: 900` should get new credentials once fewer than 5 minutes are
left, about 10 minutes after each mint. The execution role's own credentials (55 minutes in the
metadata service) show when the platform refreshes them, and whether the broker keeps minting
across that. Polls every 60 s for --minutes; prints one line per poll and a summary. Prints no key
material: expirations, LastUpdated, and the last four characters of key ids.

Costs money: one 512 MiB VM for about an hour.

    sdks/python/.venv/bin/python tools/e2e/renewal_probe.py lmv-broker-claude-arm64 \
        --minutes 52 --region us-west-2 --profile harold
"""

from __future__ import annotations

import argparse
import time

from lambda_microvms import Microvms

ACCOUNT = "048972532408"
EXEC_ROLE = f"arn:aws:iam::{ACCOUNT}:role/lmv-probe-exec-role"
SESSION_ROLE = f"arn:aws:iam::{ACCOUNT}:role/lmv-probe-session-role"

SESSION = r"""doc=$(curl -s -m 10 -H "Authorization: $(cat "$AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE")" "$AWS_CONTAINER_CREDENTIALS_FULL_URI")
f() { echo "$doc" | sed -n "s/.*\"$1\" *: *\"\([^\"]*\)\".*/\1/p"; }
ak=$(f AccessKeyId); echo "$(f Expiration) ...$(echo "$ak" | tail -c 5)"
"""
EXECUTION = r"""t=$(curl -s -m 3 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' http://169.254.169.254/latest/api/token)
doc=$(curl -s -m 3 -H "X-aws-ec2-metadata-token: $t" http://169.254.169.254/latest/meta-data/iam/security-credentials/execution_role)
f() { echo "$doc" | sed -n "s/.*\"$1\" *: *\"\([^\"]*\)\".*/\1/p"; }
ak=$(f AccessKeyId); echo "$(f LastUpdated) $(f Expiration) ...$(echo "$ak" | tail -c 5)"
"""


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("image")
    parser.add_argument("--minutes", type=int, default=65)
    parser.add_argument("--region")
    parser.add_argument("--profile")
    a = parser.parse_args()
    vms = Microvms(region=a.region, profile=a.profile)
    # The platform ends the VM after this even if the driver dies.
    vm = vms.run(a.image, execution_role=EXEC_ROLE, max_idle_seconds=1800, max_duration_seconds=a.minutes * 60 + 600)
    print(f"# {a.image}: {vm.microvm_id}", flush=True)
    session_seen: list[str] = []
    exec_seen: list[str] = []
    try:
        d = vms.daemon(vm.microvm_id)
        d.session_put("s-renew", "agent", aws_role_arn=SESSION_ROLE, aws_duration_seconds=900)
        t0 = time.monotonic()
        while time.monotonic() - t0 < a.minutes * 60:
            minute = (time.monotonic() - t0) / 60
            s = d.run(["/bin/sh", "-c", SESSION], session="s-renew", timeout=60).stdout.decode().strip()
            e = d.run(["/bin/sh", "-c", EXECUTION], timeout=60).stdout.decode().strip()
            marks = []
            if not session_seen or session_seen[-1] != s:
                session_seen.append(s)
                marks.append("session: new")
            if not exec_seen or exec_seen[-1] != e:
                exec_seen.append(e)
                marks.append("execution role: new")
            print(f"{time.strftime('%H:%M:%S')} +{minute:5.1f} min  session {s}  |  execution {e}  {'; '.join(marks)}", flush=True)
            time.sleep(60)
    finally:
        vms.terminate(vm.microvm_id)
    print("\n# summary")
    print(f"session credentials seen: {len(session_seen)}")
    for s in session_seen:
        print(f"  {s}")
    print(f"execution role credentials seen: {len(exec_seen)}")
    for e in exec_seen:
        print(f"  {e}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
