"""The execution role in a privileged VM (image/probe/variants/priv): what the guest gets and how
the metadata fences treat it.

1. The role's credentials in the metadata service: role name, fields, LastUpdated, Expiration
   (never key values), and whether they change across a suspend and resume.
2. The identity STS reports for them (GetCallerIdentity, signed with curl --aws-sigv4): the role
   session name, and whether it names the MicroVM.
3. With the nft fence on (uid != 0 dropped), and with the cgroup BPF fence: who can still read
   the credentials.
4. Runtime logs: markers written to the app's stdout with no fence, with the nft fence, and with
   the routing fence, then looked up in CloudWatch.
5. Whether the metadata service answers on IPv6 (fd00:ec2::254).

Costs money: one 512 MiB VM for a few minutes.

    sdks/python/.venv/bin/python tools/e2e/role_probe.py lmv-init-priv2-arm64 \
        --role arn:aws:iam::048972532408:role/lmv-probe-exec-role --region us-west-2 --profile harold
"""

from __future__ import annotations

import argparse
import os
import time

import boto3

from lambox import Daemon, Microvms

MD = "http://169.254.169.254"
TOKEN = f"t=$(curl -s -m 3 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 300' {MD}/latest/api/token)"
H = '-H "X-aws-ec2-metadata-token: $t"'

# Prints the role name, the credential document's field names, and its non-secret fields.
CREDS = rf"""#!/bin/sh
{TOKEN} || {{ echo "no token (curl exit $?)"; exit 1; }}
role=$(curl -s -m 3 {H} {MD}/latest/meta-data/iam/security-credentials/)
echo "role=$role"
[ -n "$role" ] || exit 1
doc=$(curl -s -m 3 {H} "{MD}/latest/meta-data/iam/security-credentials/$role")
echo "fields=$(echo "$doc" | grep -o '"[A-Za-z]*" *:' | tr -d ' :"' | tr '\n' ' ')"
for f in Code Type LastUpdated Expiration; do echo "$doc" | grep -o "\"$f\" *: *\"[^\"]*\""; done
echo "access-key-prefix=$(echo "$doc" | sed -n 's/.*"AccessKeyId" *: *"\(....\).*/\1/p')"
"""

# GetCallerIdentity with the metadata credentials; prints only the Arn and Account.
WHOAMI = rf"""#!/bin/sh
{TOKEN}
role=$(curl -s -m 3 {H} {MD}/latest/meta-data/iam/security-credentials/)
doc=$(curl -s -m 3 {H} "{MD}/latest/meta-data/iam/security-credentials/$role")
field() {{ echo "$doc" | sed -n "s/.*\"$1\" *: *\"\([^\"]*\)\".*/\1/p"; }}
out=$(curl -s -m 10 --aws-sigv4 "aws:amz:us-west-2:sts" --user "$(field AccessKeyId):$(field SecretAccessKey)" \
  -H "x-amz-security-token: $(field Token)" \
  --data "Action=GetCallerIdentity&Version=2011-06-15" https://sts.us-west-2.amazonaws.com/)
echo "curl-exit=$?"
echo "$out" | grep -o '<Arn>[^<]*</Arn>\|<Account>[^<]*</Account>\|<Code>[^<]*</Code>'
"""

NOBODY = "setpriv --reuid=65534 --regid=65534 --clear-groups"


def sh(d: Daemon, cmd: str, user: str | None = None, label: str = "") -> str:
    r = d.run(["/bin/sh", "-c", cmd], user=user, timeout=120)
    print(f"\n$ [{user or 'root'}] {label or cmd}\n  exit {r.exit_code}")
    for line in (r.stdout + r.stderr).decode(errors="replace").rstrip().splitlines():
        print(f"  | {line}")
    return r.stdout.decode(errors="replace")


def marker(d: Daemon, name: str) -> str:
    """Write a line to lambox-init's stdout, which the platform ships as runtime logs."""
    text = f"lambox-role-probe-{name}-{os.urandom(4).hex()}"
    sh(d, f"echo {text} > /proc/1/fd/1", label=f"log marker {name}")
    return text


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("image")
    parser.add_argument("--role", required=True)
    parser.add_argument("--region")
    parser.add_argument("--profile")
    a = parser.parse_args()
    vms = Microvms(region=a.region, profile=a.profile)
    vm = vms.run(a.image, execution_role=a.role, max_idle_seconds=600)
    print(f"# {a.image}: {vm.microvm_id}")
    markers = []
    try:
        info = vms.client.get_microvm(microvmIdentifier=vm.microvm_id)
        print(f"executionRoleArn: {info.get('executionRoleArn')}")
        d = vms.daemon(vm.microvm_id)
        d.upload("/opt/role/creds", CREDS.encode(), mode=0o755, mkdirs=True)
        d.upload("/opt/role/whoami", WHOAMI.encode(), mode=0o755)

        print("\n## 1-2. credentials and identity")
        sh(d, "/opt/role/creds", label="root: the role's credentials (no key values)")
        sh(d, "/opt/role/whoami", label="root: GetCallerIdentity with them")
        sh(d, "/opt/role/creds", user="nobody", label="nobody, no fence")
        sh(d, "tr '\\0' '\\n' </proc/1/environ | sed 's/=.*//' | grep -i -E 'aws|cred' || echo none",
           label="lambox-init environment: credential-like names (values hidden)")

        print("\n## 5. IPv6 metadata address")
        sh(d, "curl -s -m 3 -o /dev/null -w '%{http_code}' -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' "
              "'http://[fd00:ec2::254]/latest/api/token'; echo \" curl-exit=$?\"; ip -6 route | head -5",
           label="token PUT to fd00:ec2::254")

        print("\n## 4. runtime logs, no fence")
        markers.append(marker(d, "nofence"))

        print("\n## 3. fences with real credentials")
        sh(d, "nft add table ip lamboxfence && nft add chain ip lamboxfence out '{ type filter hook output priority 0; policy accept; }' "
              "&& nft add rule ip lamboxfence out ip daddr 169.254.169.254 meta skuid != 0 counter drop && echo NFT=ok",
           label="nft fence on")
        sh(d, "/opt/role/creds", label="root, nft fence on")
        sh(d, "/opt/role/creds", user="nobody", label="nobody, nft fence on")
        markers.append(marker(d, "nft"))
        sh(d, "mkdir -p /sys/fs/cgroup/lamboxfence && bpf-fence attach /sys/fs/cgroup/lamboxfence", label="BPF fence on a child cgroup")
        sh(d, "sh -c 'echo $$ > /sys/fs/cgroup/lamboxfence/cgroup.procs && exec /opt/role/creds'",
           label="root inside the fenced cgroup")
        sh(d, "nft delete table ip lamboxfence && ip route add prohibit 169.254.169.254/32 table 100 && "
              "ip rule add pref 100 uidrange 1-4294967294 lookup 100 && echo ROUTE=ok",
           label="swap nft for the routing fence")
        sh(d, "/opt/role/creds", user="nobody", label="nobody, routing fence on")
        markers.append(marker(d, "route"))

        print("\n## 1. after suspend and resume (routing and BPF fences still on)")
        vms.suspend(vm.microvm_id)
        vms.wait(vm.microvm_id, ["SUSPENDED"])
        vms.resume(vm.microvm_id)
        vms.wait(vm.microvm_id, ["RUNNING"])
        d.wait_ready(120)
        sh(d, "/opt/role/creds", label="root, after resume")
        sh(d, "/opt/role/whoami", label="root, GetCallerIdentity after resume")
        sh(d, "/opt/role/creds", user="nobody", label="nobody, after resume")
        markers.append(marker(d, "resume"))
    finally:
        vms.terminate(vm.microvm_id)
        print(f"\nterminate {vm.microvm_id}: {vms.wait(vm.microvm_id, ['TERMINATED', 'TERMINATING'], 120).state}")

    print("\n## 4. runtime logs in CloudWatch")
    session = boto3.Session(profile_name=a.profile, region_name=a.region)
    cw = session.client("logs")
    group = f"/aws/lambda-microvms/{a.image}"
    found: dict[str, bool] = {}
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        for m in markers:
            if found.get(m):
                continue
            try:
                page = cw.filter_log_events(logGroupName=group, filterPattern=f'"{m}"', startTime=int((time.time() - 3600) * 1000))
            except cw.exceptions.ResourceNotFoundException:
                page = {"events": []}
            hits = page.get("events", [])
            if hits:
                found[m] = True
                print(f"  {m}: found in stream {hits[0]['logStreamName']}")
        if all(found.get(m) for m in markers):
            break
        time.sleep(15)
    for m in markers:
        if not found.get(m):
            print(f"  {m}: not found in {group} after 180 s")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
