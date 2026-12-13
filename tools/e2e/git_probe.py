"""Per-session git credentials (credential broker step 3) against a real MicroVM. Image:
image/probe/variants/agent with `ALL`; execution role lmv-probe-exec-role; the stub vendor
lmv-probe-git-vendor (image/probe/iam/create-git-vendor.sh), whose tokens live 7 minutes.

Sessions for the same user `agent`:
- `s-git`: github.com, repositories org/app and org/tools;
- `s-other`: github.com, org/lib only;
- `s-denied`: github.com, org/denied, which the stub vendor refuses;
- `s-plain`: no git.

Checks the git configuration the daemon gives a session, `git credential fill` getting a token
for a listed repository and nothing for others, a real HTTPS request to github.com carrying it,
the token refused from another session and from outside any session, the cache, renewal before
expiry, new tokens after a resume, refusal after DELETE, and the audit lines in the runtime log
and the vendor's log.

Costs money: one 512 MiB VM for about 8 minutes, plus a few Lambda invocations.

    sdks/python/.venv/bin/python tools/e2e/git_probe.py lmv-broker-git-arm64 \
        --region us-west-2 --profile harold
"""

from __future__ import annotations

import argparse
import time

import boto3

from lambox import Daemon, Microvms

ACCOUNT = "048972532408"
EXEC_ROLE = f"arn:aws:iam::{ACCOUNT}:role/lmv-probe-exec-role"
VENDOR = "lmv-probe-git-vendor"
ENV = {"PATH": "/usr/local/bin:/usr/bin:/bin", "GIT_TERMINAL_PROMPT": "0", "HOME": "/home/agent"}

failures = 0


def check(name: str, ok: bool, detail: str = "") -> None:
    global failures
    print(f"{'PASS' if ok else 'FAIL'}  {name}{('  ' + detail) if detail and not ok else ''}", flush=True)
    failures += 0 if ok else 1


def sh(d: Daemon, cmd: str, **kw) -> str:
    r = d.run(["/bin/sh", "-c", cmd], timeout=kw.pop("timeout", 60), env=kw.pop("env", ENV), **kw)
    return (r.stdout + r.stderr).decode(errors="replace").strip()


def fill(d: Daemon, session: str, path: str, host: str = "github.com") -> str:
    return sh(d, f"printf 'protocol=https\\nhost={host}\\npath={path}\\n\\n' | git credential fill 2>&1; echo exit=$?",
              session=session)


def password(out: str) -> str:
    return next((l.split("=", 1)[1] for l in out.splitlines() if l.startswith("password=")), "")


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
        git = [{"host": "github.com", "repositories": ["org/app", "org/tools"],
                "permissions": {"contents": "read"}, "vendor": VENDOR}]
        s = d.session_put("s-git", "agent", git=git)
        check("a session with git reports its hosts", s.git_hosts == ["github.com"] and s.aws_role_arn is None, repr(s))
        d.session_put("s-other", "agent", git=[{"host": "github.com", "repositories": ["org/lib"], "vendor": VENDOR}])
        d.session_put("s-denied", "agent", git=[{"host": "github.com", "repositories": ["org/denied"], "vendor": VENDOR}])
        d.session_put("s-plain", "agent")

        names = sh(d, "env | sed 's/=.*//' | grep -E '^(AWS_|LAMBOX_CREDS|GIT_CONFIG)' | sort | tr '\\n' ' '", session="s-git")
        check("the session's environment has the broker and git config, and no AWS endpoint",
              names.split() == ["GIT_CONFIG_COUNT", "GIT_CONFIG_KEY_0", "GIT_CONFIG_KEY_1", "GIT_CONFIG_KEY_2",
                                "GIT_CONFIG_VALUE_0", "GIT_CONFIG_VALUE_1", "GIT_CONFIG_VALUE_2",
                                "LAMBOX_CREDS_TOKEN_FILE", "LAMBOX_CREDS_URL"], names)
        helpers = sh(d, "git config --show-origin --get-all credential.https://github.com.helper | cat -A", session="s-git")
        check("git sees the reset and then lambox-init as the only helper for github.com",
              helpers.splitlines() == ["command line:^I$", "command line:^I/usr/local/bin/lambox-init git-credential$"], helpers)
        perms = sh(d, "stat -c '%a %U' /run/lambox/sessions/s-git.token")
        check("the token file is the session user's alone", perms == "400 agent", perms)
        plain = sh(d, "env | grep -c -E '^(LAMBOX_CREDS|GIT_CONFIG)'; true", session="s-plain")
        check("a session without git gets none of it", plain == "0", plain)

        first = fill(d, "s-git", "org/app.git")
        minted = time.time()
        print("      fill org/app: " + first.replace(password(first) or "\0", "<redacted>").replace("\n", " | "))
        check("git credential fill gets the vendor's token for a listed repository",
              "username=x-access-token" in first and password(first).startswith("stub_")
              and "password_expiry_utc=" in first and first.endswith("exit=0"), first)
        again = fill(d, "s-git", "org/app")
        check("a second fill, and one for the other listed repository, are served from the cache",
              password(again) == password(first) != "" and password(fill(d, "s-git", "org/tools.git")) == password(first), again)
        other = fill(d, "s-git", "org/lib.git")
        check("a repository the session does not list gets nothing",
              "password=" not in other and "not one of the session's repositories" in other and not other.endswith("exit=0"), other)
        denied = fill(d, "s-denied", "org/denied.git")
        check("the vendor's refusal reaches git", "password=" not in denied and "stub vendor refuses" in denied, denied)
        gitlab = fill(d, "s-git", "org/app.git", host="gitlab.com")
        check("another host has no helper", "password=" not in gitlab and "lambox-init" not in gitlab, gitlab)
        lib = fill(d, "s-other", "org/lib.git")
        check("another session gets its own token for its own repository",
              password(lib).startswith("stub_") and password(lib) != password(first), lib)

        wire = sh(d, "GIT_CURL_VERBOSE=1 git ls-remote https://github.com/org/app.git 2>&1 | "
                     "grep -E 'Authorization: Basic|HTTP/[0-9.]+ [0-9]{3}|fatal' | head -6", session="s-git", timeout=90)
        print("      ls-remote: " + wire.replace("\n", " | "))
        check("git sends the token over HTTPS to github.com (which rejects the stub)",
              "Authorization: Basic <redacted>" in wire and "fatal" in wire, wire)

        helper = ("printf 'protocol=https\\nhost=github.com\\npath=org/app.git\\n\\n' | "
                  "LAMBOX_CREDS_URL=http://127.0.0.1:9180 LAMBOX_CREDS_TOKEN_FILE=/run/lambox/sessions/s-git.token "
                  "/usr/local/bin/lambox-init git-credential get 2>&1; echo exit=$?")
        copied = sh(d, helper, session="s-other")
        check("s-git's token from another session of the same user is refused",
              "403" in copied and "not the session's cgroup" in copied and "password=" not in copied, copied)
        outside = sh(d, helper, user="agent")
        check("and from the same user outside any session", "403" in outside and "password=" not in outside, outside)

        # The stub's tokens live 7 minutes; the broker renews at 5 minutes left.
        wait = 130 - (time.time() - minted)
        if wait > 0:
            print(f"      waiting {wait:.0f} s for the token to come within 5 minutes of expiry", flush=True)
            time.sleep(wait)
        renewed = fill(d, "s-git", "org/app.git")
        check("within 5 minutes of expiry the broker gets a new token",
              password(renewed).startswith("stub_") and password(renewed) != password(first), renewed)

        vms.suspend(vm.microvm_id)
        vms.wait(vm.microvm_id, ["SUSPENDED"])
        vms.resume(vm.microvm_id)
        vms.wait(vm.microvm_id, ["RUNNING"])
        d.wait_ready(120)
        resumed = fill(d, "s-git", "org/app.git")
        check("after a resume the session gets a new token",
              password(resumed).startswith("stub_") and password(resumed) != password(renewed), resumed)

        d.session_delete("s-git")
        gone = sh(d, helper, user="agent")
        check("after DELETE the token is refused and its file is gone", "password=" not in gone and "cannot read" in gone, gone)
    finally:
        vms.terminate(vm.microvm_id)

    session = boto3.Session(profile_name=a.profile, region_name=a.region)
    logs = session.client("logs")

    def lines_in(group: str, pattern: str, want, stream: str = "") -> list[str]:
        found: list[str] = []
        for _ in range(12):
            try:
                page = logs.filter_log_events(logGroupName=group, filterPattern=pattern, startTime=int(started * 1000))
                found = [e["message"].strip() for e in page.get("events", []) if stream in e["logStreamName"]]
            except logs.exceptions.ResourceNotFoundException:
                found = []
            if want(found):
                break
            time.sleep(10)
        return found

    runtime = [l for l in lines_in(f"/aws/lambda-microvms/{a.image}", '"git credentials"',
                                   lambda ls: any("refused" in l for l in ls) and any("until" in l for l in ls),
                                   stream=vm.microvm_id)]
    for l in runtime[:12]:
        print("      log: " + l[:200])
    check("the runtime log has the mints and the refusals, without tokens",
          any("session s-git git credentials for github.com (org/app, org/tools)" in l for l in runtime)
          and any("s-denied git credentials for github.com refused" in l for l in runtime)
          and any("not the session's cgroup" in l for l in runtime) and not any("stub_" in l for l in runtime))
    vendor = lines_in(f"/aws/lambda/{VENDOR}", '"microvm_id"', lambda ls: sum(vm.microvm_id in l for l in ls) >= 4)
    mine = [l for l in vendor if vm.microvm_id in l]
    if mine:
        print("      vendor: " + mine[0][:200])
    check("the vendor was asked with the session, the VM and the permissions",
          any("'session': 's-git'" in l and "'contents': 'read'" in l for l in mine), f"{len(vendor)} lines")
    print(f"failures: {failures}")
    return failures


if __name__ == "__main__":
    raise SystemExit(main())
