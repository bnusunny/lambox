"""Clone, commit and push to GitHub from a session, with a real GitHub App token (credential
broker step 3). Image: image/probe/variants/agent with `ALL` (lmv-broker-git-arm64); execution
role lmv-probe-exec-role; vendor lmv-probe-github-vendor (image/probe/iam/create-github-vendor.sh),
signing as the test App lmv-test-vendor-bnusunny, installed on bnusunny/lambox only.

Sessions for the user `agent`:
- `s-push`: bnusunny/lambox with contents write;
- `s-read`: bnusunny/lambox with contents read;
- `s-elsewhere`: bnusunny/aws-sam-cli, which the App is not installed on.

Checks a clone of the private repository, a commit pushed to a new branch (and read back through
the GitHub API), a push to another repository refused by the broker, a push refused by GitHub
for a read-only token, the vendor refusing a repository the App cannot reach, and the vendor's
log. Deletes the probe's branch at the end.

Needs `gh` signed in on this machine (to read back and delete the branch). Costs money: one
512 MiB VM for a few minutes, plus a few Lambda invocations.

    sdks/python/.venv/bin/python tools/e2e/git_push_probe.py lmv-broker-git-arm64 \
        --region us-west-2 --profile harold
"""

from __future__ import annotations

import argparse
import json
import subprocess
import time

import boto3

from lambox import Daemon, Microvms

ACCOUNT = "048972532408"
EXEC_ROLE = f"arn:aws:iam::{ACCOUNT}:role/lmv-probe-exec-role"
VENDOR = "lmv-probe-github-vendor"
REPO = "bnusunny/lambox"
OTHER = "bnusunny/aws-sam-cli"
ENV = {"PATH": "/usr/local/bin:/usr/bin:/bin", "GIT_TERMINAL_PROMPT": "0", "HOME": "/home/agent"}
GIT = "git -c user.name=lambox-probe -c user.email=lambox-probe@users.noreply.github.com"

failures = 0


def check(name: str, ok: bool, detail: str = "") -> None:
    global failures
    print(f"{'PASS' if ok else 'FAIL'}  {name}{('  ' + detail) if detail and not ok else ''}", flush=True)
    failures += 0 if ok else 1


def sh(d: Daemon, cmd: str, session: str, timeout: int = 120) -> str:
    r = d.run(["/bin/sh", "-c", cmd], timeout=timeout, env=ENV, session=session)
    return (r.stdout + r.stderr).decode(errors="replace").strip()


def gh(*args: str) -> subprocess.CompletedProcess:
    return subprocess.run(["gh", "api", *args], capture_output=True, text=True, timeout=30)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("image")
    parser.add_argument("--region")
    parser.add_argument("--profile")
    a = parser.parse_args()
    vms = Microvms(region=a.region, profile=a.profile)
    started = time.time()
    vm = vms.run(a.image, execution_role=EXEC_ROLE, max_idle_seconds=900)
    # Literal branch names, so every push target in this file can be read before it runs.
    branch = "lambox-probe/push-from-microvm"
    print(f"# {a.image}: {vm.microvm_id}; branch {branch}", flush=True)
    try:
        d = vms.daemon(vm.microvm_id)
        host = lambda repos, perms: [{"host": "github.com", "repositories": repos, "permissions": perms, "vendor": VENDOR}]  # noqa: E731
        d.session_put("s-push", "agent", git=host([REPO], {"contents": "write"}))
        d.session_put("s-read", "agent", git=host([REPO], {"contents": "read"}))
        d.session_put("s-elsewhere", "agent", git=host([OTHER], {"contents": "write"}))

        clone = sh(d, f"cd /tmp && rm -rf push && git clone -q --depth 1 https://github.com/{REPO}.git push 2>&1; "
                      "git -C push log -1 --format=%h; echo exit=$?", "s-push")
        check("s-push clones the private repository with the vendor's token", clone.endswith("exit=0"), clone)

        commit = sh(d, f"cd /tmp/push && git switch -q -c {branch} && "
                       f"echo 'pushed from {vm.microvm_id} by lambox-init git-credential' > PROBE.txt && "
                       f"git add PROBE.txt && {GIT} commit -q -m 'lbx probe: push from a MicroVM session' && git rev-parse HEAD && "
                       "git push -q origin lambox-probe/push-from-microvm 2>&1; echo exit=$?", "s-push")
        sha = commit.splitlines()[0] if commit else ""
        print(f"      push: {commit.replace(chr(10), ' | ')}")
        check("s-push commits and pushes a new branch", commit.endswith("exit=0") and len(sha) == 40, commit)
        # The git refs API takes a branch name with a slash; /branches/<name> answers 404 for it.
        remote = gh(f"repos/{REPO}/git/ref/heads/{branch}", "--jq", ".object.sha")
        check("GitHub has the branch at the pushed commit", remote.stdout.strip() == sha, remote.stdout + remote.stderr)

        elsewhere = sh(d, "cd /tmp/push && git push https://github.com/bnusunny/aws-sam-cli.git "
                          "HEAD:refs/heads/lambox-probe/push-from-microvm 2>&1; echo exit=$?", "s-push")
        check("a push to another repository is refused by the broker",
              "not one of the session's repositories" in elsewhere and not elsewhere.endswith("exit=0"), elsewhere)

        read = sh(d, f"cd /tmp && rm -rf ro && git clone -q --depth 1 https://github.com/{REPO}.git ro && cd ro && "
                     f"git switch -q -c lambox-probe/push-read-only && echo ro > PROBE.txt && git add PROBE.txt && {GIT} commit -q -m ro && "
                     "git push -q origin lambox-probe/push-read-only 2>&1; echo exit=$?", "s-read")
        print(f"      read-only push: {read.replace(chr(10), ' | ')}")
        check("s-read clones but GitHub refuses its push (contents: read)",
              ("403" in read or "denied" in read.lower()) and not read.endswith("exit=0"), read)
        check("and the read-only branch does not exist", gh("repos/bnusunny/lambox/git/ref/heads/lambox-probe/push-read-only").returncode != 0)

        refused = sh(d, f"printf 'protocol=https\\nhost=github.com\\npath={OTHER}.git\\n\\n' | git credential fill 2>&1; echo exit=$?",
                     "s-elsewhere")
        check("the vendor refuses a repository the App is not installed on",
              "password=" not in refused and "not accessible to the parent installation" in refused, refused)
    finally:
        vms.terminate(vm.microvm_id)
        deleted = gh("-X", "DELETE", f"repos/{REPO}/git/refs/heads/{branch}")
        print(f"      deleted {branch}: {deleted.returncode == 0}", flush=True)

    logs = boto3.Session(profile_name=a.profile, region_name=a.region).client("logs")
    mine: list[dict] = []
    for _ in range(12):
        page = logs.filter_log_events(logGroupName=f"/aws/lambda/{VENDOR}", filterPattern='"minted"',
                                      startTime=int(started * 1000))
        mine = []
        for e in page.get("events", []):
            text = e["message"][e["message"].find("{"):]
            try:
                doc = json.loads(text)
            except ValueError:
                continue
            if doc.get("microvm_id") == vm.microvm_id:
                mine.append(doc)
        if len(mine) >= 3:
            break
        time.sleep(10)
    for doc in mine:
        print("      vendor: " + json.dumps({k: doc.get(k) for k in ("minted", "session", "repositories", "granted", "error")})[:220])
    check("the vendor's log has the mints with the granted permissions, and the refusal",
          any(x.get("session") == "s-push" and x.get("granted", {}).get("contents") == "write" for x in mine)
          and any(x.get("session") == "s-read" and x.get("granted", {}).get("contents") == "read" for x in mine)
          and any(x.get("session") == "s-elsewhere" and not x.get("minted") for x in mine), f"{len(mine)} lines")
    print(f"failures: {failures}")
    return failures


if __name__ == "__main__":
    raise SystemExit(main())
