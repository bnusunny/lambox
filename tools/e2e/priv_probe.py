"""Privileged mode (additionalOsCapabilities ["ALL"]): can lambox-init fence the metadata service so
that only root reaches it? Measures, in a VM of the privileged probe image
(image/probe/variants/priv):

1. lambox-init's capabilities, and those of a root exec and a `nobody` exec.
2. The metadata service: address, IMDSv1 and IMDSv2, and what it lists without a role.
3. Kernel support for owner matching (nft `meta skuid`, iptables `-m owner`).
4. A rule that rejects metadata traffic from every uid but 0: nobody blocked, root not, nobody
   unable to remove it, other egress unaffected, and the same after suspend and resume.
5. setuid and setgid files in the image.

With --compare IMAGE, items 1 and 5 also run in a VM of an unprivileged image. Costs money: one or
two 512 MiB VMs for a few minutes. Needs no execution role.

    sdks/python/.venv/bin/python tools/e2e/priv_probe.py lmv-init-priv-arm64 \
        --compare lmv-init-peer2-arm64 --region us-west-2 --profile harold

Prints every command and its output. The VMs are terminated at the end.
"""

from __future__ import annotations

import argparse
import re
import time

from lambox import Daemon, Microvms

MD = "169.254.169.254"
CAPS = {12: "NET_ADMIN", 13: "NET_RAW", 19: "SYS_PTRACE", 21: "SYS_ADMIN", 16: "SYS_MODULE", 7: "SETUID"}


def sh(d: Daemon, cmd: str, user: str | None = None, label: str = "") -> str:
    r = d.run(["/bin/sh", "-c", cmd], user=user, timeout=60)
    who = user or "root"
    print(f"\n$ [{who}] {label or cmd}\n  exit {r.exit_code}")
    for line in (r.stdout + r.stderr).decode(errors="replace").rstrip().splitlines():
        print(f"  | {line}")
    return r.stdout.decode(errors="replace")


def decode_caps(status: str) -> None:
    for field in ("CapEff", "CapBnd"):
        m = re.search(rf"^{field}:\s*([0-9a-f]+)", status, re.M)
        if m:
            value = int(m.group(1), 16)
            named = ", ".join(f"{name}={'yes' if value >> bit & 1 else 'no'}" for bit, name in sorted(CAPS.items()))
            print(f"  => {field} {m.group(1)}: {bin(value).count('1')} capabilities; {named}")


STATUS = "grep -E '^(Name|Uid|Cap(Inh|Prm|Eff|Bnd|Amb)|NoNewPrivs|Seccomp):' /proc/{pid}/status"


def caps_section(d: Daemon) -> None:
    print("\n## 1. capabilities")
    decode_caps(sh(d, STATUS.format(pid=1) + "; echo comm=$(cat /proc/1/comm)", label="lambox-init (pid 1)"))
    decode_caps(sh(d, STATUS.format(pid="self") + "; cat /proc/self/uid_map", label="a root exec"))
    decode_caps(sh(d, STATUS.format(pid="self"), user="nobody", label="a nobody exec"))


def setuid_section(d: Daemon) -> None:
    print("\n## 5. setuid and setgid files")
    sh(d, "find / -xdev -type f \\( -perm -4000 -o -perm -2000 \\) -exec ls -l {} + 2>/dev/null; "
          "echo find-exit=$?; ls -l /usr/bin/sudo /usr/bin/su /bin/su 2>&1")


def curl(d: Daemon, user: str | None, path: str = "/latest/meta-data/", label: str = "") -> str:
    """IMDSv2 (the guest's MMDS answers v1 with 401): a token, then GET with it. %{http_code} is
    000 when no connection was made; curl's exit code 7 means it could not connect."""
    return sh(d, f"t=$(curl -s -m 3 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' http://{MD}/latest/api/token); "
                 f"echo \"put-exit=$? token-length=${{#t}}\"; "
                 f"curl -s -m 3 -o /dev/null -w '%{{http_code}}' -H \"X-aws-ec2-metadata-token: $t\" http://{MD}{path}; echo \" get-exit=$?\"",
              user=user, label=label or f"IMDSv2 GET {path}")


# Policy routing by uid: needs CAP_NET_ADMIN to set, not netfilter. Every uid but 0 looks up table
# 100 first, which only prohibits the metadata address; other destinations fall through to main.
ROUTE_FENCE = (f"ip route add prohibit {MD}/32 table 100 && "
               "ip rule add pref 100 uidrange 1-4294967294 lookup 100 && "
               "ip rule show && ip route show table 100 && echo FENCE=route")
FENCE_PRESENT = "ip rule show | grep -c 'uidrange'; ip route show table 100 | grep -c prohibit"


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("image")
    parser.add_argument("--compare")
    parser.add_argument("--region")
    parser.add_argument("--profile")
    a = parser.parse_args()
    vms = Microvms(region=a.region, profile=a.profile)
    started = []
    try:
        vm = vms.run(a.image, max_idle_seconds=600)
        started.append(vm.microvm_id)
        print(f"# {a.image}: {vm.microvm_id}")
        d = vms.daemon(vm.microvm_id)
        sh(d, "uname -r; id; ps -eo uid,user,pid,comm 2>/dev/null", label="kernel, id, processes")
        caps_section(d)

        print("\n## 2. metadata service")
        sh(d, "ip -4 addr; ip -4 route; ip -6 route 2>&1 | head -5", label="addresses and routes")
        sh(d, "tr '\\0' '\\n' </proc/1/environ | sed 's/=.*//' | grep -i -E 'aws|cred|meta|imds' || echo none",
           label="lambox-init environment: names that look like credentials or metadata (values hidden)")
        curl(d, None)
        sh(d, f"curl -s -m 3 http://{MD}/latest/meta-data/; echo; curl -s -m 3 -o /dev/null -w '%{{http_code}}\\n' http://{MD}/latest/meta-data/iam/security-credentials/",
           label="IMDSv1 listing, and the credentials path")
        sh(d, f"t=$(curl -s -m 3 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' http://{MD}/latest/api/token); "
              f"echo token-length=${{#t}}; curl -s -m 3 -w '\\nstatus=%{{http_code}}\\n' -H \"X-aws-ec2-metadata-token: $t\" http://{MD}/latest/meta-data/; "
              f"curl -s -m 3 -o /dev/null -w 'iam/security-credentials/ status=%{{http_code}}\\n' -H \"X-aws-ec2-metadata-token: $t\" http://{MD}/latest/meta-data/iam/security-credentials/",
           label="IMDSv2: token, the listing, and the credentials path (no role)")
        curl(d, "nobody", label="GET /latest/meta-data/ as nobody, no rule yet")

        print("\n## 3. kernel support for owner matching")
        sh(d, "nft --version; iptables --version; cat /proc/net/ip_tables_names 2>&1; "
              "grep -E '^(nf_tables|nft_|xt_owner|x_tables|ip_tables)' /proc/modules 2>&1 | cut -d' ' -f1; "
              "ls /lib/modules/$(uname -r) 2>&1 | head -3; "
              "(zcat /proc/config.gz 2>/dev/null || cat /boot/config-$(uname -r) 2>/dev/null) | grep -E 'CONFIG_(NF_TABLES|NFT_REJECT|NETFILTER_XT_MATCH_OWNER|IP_NF_IPTABLES)=' || echo no-kernel-config",
           label="netfilter tools, modules and kernel config")
        sh(d, "nft add table ip lamboxprobe; echo nft-ip-exit=$?; nft list tables; echo nft-list-exit=$?",
           label="nft: does the ip family exist (the inet family did not)")
        nft = sh(d, "nft add table inet lamboxprobe && "
                    "nft add chain inet lamboxprobe out '{ type filter hook output priority 0; policy accept; }' && "
                    f"nft add rule inet lamboxprobe out ip daddr {MD} meta skuid != 0 counter reject && "
                    "nft list table inet lamboxprobe && echo FENCE=nft",
                 label="nft: reject metadata traffic from every uid but 0")
        fence = "nft" if "FENCE=nft" in nft else None
        if fence is None:
            out = sh(d, f"iptables -A OUTPUT -d {MD} -m owner ! --uid-owner 0 -j REJECT && iptables -S OUTPUT && echo FENCE=iptables",
                     label="iptables: the same rule")
            fence = "iptables" if "FENCE=iptables" in out else None
        if fence is None:
            out = sh(d, ROUTE_FENCE, label="policy routing: every uid but 0 gets a prohibit route to the metadata address")
            fence = "route" if "FENCE=route" in out else None
        print(f"\n  => fence: {fence or 'none worked'}")

        print("\n## 4. the fence")
        curl(d, "nobody", label="as nobody, fenced")
        curl(d, None, label="as root, fenced")
        sh(d, "ip rule del pref 100; echo ip-rule-del-exit=$?; ip route flush table 100; echo ip-route-flush-exit=$?; "
              "nft flush ruleset; echo nft-exit=$?; iptables -F OUTPUT; echo iptables-exit=$?", user="nobody",
           label="nobody tries to remove the fence")
        sh(d, FENCE_PRESENT, label="fence still present (rule count, route count)")
        sh(d, "curl -s -m 5 -o /dev/null -w '%{http_code}' https://lambda.us-west-2.amazonaws.com/; echo \" curl-exit=$?\"",
           user="nobody", label="other egress as nobody: the public Lambda endpoint")
        sh(d, "getent hosts lambda.us-west-2.amazonaws.com | head -1", user="nobody", label="DNS as nobody (169.254.53.53)")

        vms.suspend(vm.microvm_id)
        vms.wait(vm.microvm_id, ["SUSPENDED"])
        t0 = time.monotonic()
        vms.resume(vm.microvm_id)
        vms.wait(vm.microvm_id, ["RUNNING"])
        d.wait_ready(120)
        print(f"\n(suspended and resumed; ready {time.monotonic() - t0:.1f} s after ResumeMicrovm)")
        sh(d, FENCE_PRESENT, label="after resume: fence still present")
        curl(d, "nobody", label="after resume: as nobody")
        curl(d, None, label="after resume: as root")

        print("\n## 4b. a network namespace instead")
        sh(d, f"ip netns add lamboxprobe && ip netns exec lamboxprobe sh -c 'ip -4 addr; ip -4 route; "
              f"curl -s -m 3 -o /dev/null -w \"%{{http_code}}\" http://{MD}/latest/api/token; echo \" curl-exit=$?\"'; "
              "echo netns-exit=$?; ip netns del lamboxprobe",
           label="a fresh network namespace: what it can reach")

        setuid_section(d)

        if a.compare:
            cvm = vms.run(a.compare, max_idle_seconds=600)
            started.append(cvm.microvm_id)
            print(f"\n# compare: {a.compare}: {cvm.microvm_id}")
            c = vms.daemon(cvm.microvm_id)
            caps_section(c)
            setuid_section(c)
    finally:
        for microvm_id in started:
            vms.terminate(microvm_id)
        for microvm_id in started:
            print(f"\nterminate {microvm_id}: {vms.wait(microvm_id, ['TERMINATED', 'TERMINATING'], 120).state}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
