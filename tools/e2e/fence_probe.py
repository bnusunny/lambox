"""Two more metadata fences in a privileged VM (image/probe/variants/priv), after the routing fence
in priv_probe.py:

A. nftables in the `ip` family (the guest has no `inet` and no `reject`): drop traffic to
   169.254.169.254 from every uid but 0.
B. cgroup BPF: `bpf-fence` attaches cgroup/connect4 and connect6 programs that refuse the
   metadata address (and its IPv4-mapped IPv6 form) for processes in one cgroup, whatever their
   uid. Also: whether bpf_get_current_uid_gid is allowed in those programs.
C. Both fences across a suspend and resume.

Costs money: one 512 MiB VM for a few minutes. Needs no execution role.

    sdks/python/.venv/bin/python tools/e2e/fence_probe.py lmv-init-priv-arm64 --region us-west-2 --profile harold
"""

from __future__ import annotations

import argparse
import time

from lambox import Daemon, Microvms

# One line: who ran it, its cgroup, then the metadata service (token PUT exit code; GET status and
# exit code), the same through ::ffff:169.254.169.254, and the public Lambda endpoint. curl exit 7 is
# "could not connect" (a refused connect); 28 is a timeout (a dropped packet).
MDCHECK = r"""#!/bin/sh
t=$(curl -s -m 3 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' http://169.254.169.254/latest/api/token); p=$?
c=$(curl -s -m 3 -o /dev/null -w '%{http_code}' -H "X-aws-ec2-metadata-token: $t" http://169.254.169.254/latest/meta-data/); g=$?
m=$(curl -s -m 3 -o /dev/null -w '%{http_code}' -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' 'http://[::ffff:169.254.169.254]/latest/api/token'); v=$?
l=$(curl -s -m 5 -o /dev/null -w '%{http_code}' https://lambda.us-west-2.amazonaws.com/); e=$?
echo "uid=$(id -u) cgroup=$(cut -d: -f3 /proc/self/cgroup | head -1) md_put_exit=$p md_get=$c/exit$g mapped6=$m/exit$v lambda=$l/exit$e"
"""

# Move this shell into the cgroup $1, then run the rest of the arguments in it.
INCG = """#!/bin/sh
cg=$1; shift
echo $$ > "$cg/cgroup.procs" || { echo "cannot join $cg"; exit 1; }
exec "$@"
"""

NOBODY = "setpriv --reuid=65534 --regid=65534 --clear-groups"
NFT_RULE = "ip daddr 169.254.169.254 meta skuid != 0 {counter} drop"


def sh(d: Daemon, cmd: str, user: str | None = None, label: str = "") -> str:
    r = d.run(["/bin/sh", "-c", cmd], user=user, timeout=120)
    print(f"\n$ [{user or 'root'}] {label or cmd}\n  exit {r.exit_code}")
    for line in (r.stdout + r.stderr).decode(errors="replace").rstrip().splitlines():
        print(f"  | {line}")
    return r.stdout.decode(errors="replace")


def checks(d: Daemon, cg: str, when: str) -> None:
    sh(d, "/opt/fence/mdcheck", label=f"{when}: root, outside the cgroup")
    sh(d, "/opt/fence/mdcheck", user="nobody", label=f"{when}: nobody, outside the cgroup")
    sh(d, f"/opt/fence/incg {cg} /opt/fence/mdcheck", label=f"{when}: root, inside {cg}")
    sh(d, f"/opt/fence/incg {cg} {NOBODY} /opt/fence/mdcheck", label=f"{when}: nobody, inside {cg}")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("image")
    parser.add_argument("--region")
    parser.add_argument("--profile")
    a = parser.parse_args()
    vms = Microvms(region=a.region, profile=a.profile)
    vm = vms.run(a.image, max_idle_seconds=600)
    print(f"# {a.image}: {vm.microvm_id}")
    try:
        d = vms.daemon(vm.microvm_id)
        d.upload("/opt/fence/mdcheck", MDCHECK.encode(), mode=0o755, mkdirs=True)
        d.upload("/opt/fence/incg", INCG.encode(), mode=0o755)
        sh(d, "uname -r; cat /proc/self/cgroup; stat -fc %T /sys/fs/cgroup; "
              "ls /sys/fs/cgroup | head -20; cat /sys/fs/cgroup/cgroup.subtree_control 2>&1; "
              "stat -c '%U %a %n' /sys/fs/cgroup /sys/fs/cgroup/cgroup.procs",
           label="kernel and cgroup filesystem (cgroup2fs means v2)")
        sh(d, "/opt/fence/mdcheck", label="baseline, no fence")

        print("\n## A. nftables, ip family, meta skuid, drop")
        out = sh(d, "nft add table ip lamboxfence && "
                    "nft add chain ip lamboxfence out '{ type filter hook output priority 0; policy accept; }' && "
                    f"nft add rule ip lamboxfence out {NFT_RULE.format(counter='counter')} && echo NFT=ok",
                 label="add the rule, with a counter")
        if "NFT=ok" not in out:
            out = sh(d, f"nft add rule ip lamboxfence out {NFT_RULE.format(counter='')} && echo NFT=ok",
                     label="add the rule, without a counter")
        sh(d, "nft list table ip lamboxfence", label="the table")
        sh(d, "/opt/fence/mdcheck", label="root, nft fence on")
        sh(d, "/opt/fence/mdcheck", user="nobody", label="nobody, nft fence on")
        sh(d, "nft flush ruleset; echo nft-flush-exit=$?; nft delete table ip lamboxfence; echo nft-delete-exit=$?",
           user="nobody", label="nobody tries to remove it")
        sh(d, "nft list table ip lamboxfence | grep -c drop", label="rule still there (drop count)")
        sh(d, "nft delete table ip lamboxfence && echo removed", label="remove it before testing BPF")

        print("\n## B. cgroup BPF")
        sh(d, "bpf-fence uidtest", label="is bpf_get_current_uid_gid allowed in cgroup/connect4")
        cg = "/sys/fs/cgroup/lamboxfence"
        sh(d, f"mkdir -p {cg} && bpf-fence attach {cg} && bpf-fence query {cg}", label=f"attach to {cg}")
        checks(d, cg, "BPF fence on")
        sh(d, f"/opt/fence/incg {cg} {NOBODY} sh -c 'echo $$ > /sys/fs/cgroup/cgroup.procs; echo escape-exit=$?; "
              f"bpf-fence detach {cg}; echo detach-exit=$?; bpf-fence query {cg}; echo query-exit=$?; "
              "cat /proc/self/cgroup'",
           label="nobody inside the cgroup tries to leave it and to detach the programs")
        sh(d, f"bpf-fence query {cg}", label="programs still attached")

        print("\n## C. both fences across suspend and resume")
        sh(d, "nft add table ip lamboxfence && "
              "nft add chain ip lamboxfence out '{ type filter hook output priority 0; policy accept; }' && "
              f"nft add rule ip lamboxfence out {NFT_RULE.format(counter='')} && echo NFT=ok",
           label="put the nft fence back")
        vms.suspend(vm.microvm_id)
        vms.wait(vm.microvm_id, ["SUSPENDED"])
        t0 = time.monotonic()
        vms.resume(vm.microvm_id)
        vms.wait(vm.microvm_id, ["RUNNING"])
        d.wait_ready(120)
        print(f"\n(suspended and resumed; ready {time.monotonic() - t0:.1f} s after ResumeMicrovm)")
        sh(d, f"nft list table ip lamboxfence | grep -c drop; bpf-fence query {cg}", label="after resume: both fences present")
        checks(d, cg, "after resume, both fences on")
    finally:
        vms.terminate(vm.microvm_id)
        print(f"\nterminate {vm.microvm_id}: {vms.wait(vm.microvm_id, ['TERMINATED', 'TERMINATING'], 120).state}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
