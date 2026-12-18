#!/usr/bin/env python3
"""The `lbx` the agent finds on PATH during the benchmark: the real lbx, bounded and recorded.

It runs the real binary ($SKILL_BENCH_REAL_LBX) with the agent's arguments and passes its
output and exit status through unchanged. Around that it

* appends {argv, exit, started VM ids} to $SKILL_BENCH_LOG, so the scorer sees every call;
* refuses commands the benchmark never needs and that could reach beyond its own VMs
  (image build, ensure, delete, retire, restore; agent run; plugin-manifest);
* counts VM starts in $SKILL_BENCH_VM_COUNT and refuses `run` past $SKILL_BENCH_MAX_VMS;
* adds `--max-duration` ($SKILL_BENCH_VM_SECONDS, default 900) to a `run` that has none, so a
  VM every cleanup missed still ends on its own. The log keeps the agent's own arguments;
* bounds each call with a timeout (300 s; `port-forward` and `sync --watch` run until killed);
* with SKILL_BENCH_NO_CREDENTIALS=1, runs lbx with no AWS credentials, so the task sees the
  real exit 3.
"""
import fcntl
import json
import os
import re
import subprocess
import sys
import time

REFUSED = re.compile(r"^(image (build|ensure|delete|retire|restore)|agent|plugin-manifest)\b")
CRED_VARS = ("AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_PROFILE",
             "AWS_DEFAULT_PROFILE", "AWS_WEB_IDENTITY_TOKEN_FILE", "AWS_ROLE_ARN",
             "AWS_CONTAINER_CREDENTIALS_FULL_URI", "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI")


GROUPS = ("image", "agent", "skill")


def words(argv):
    """The subcommand: `run`, or `image delete` for the commands that have subcommands."""
    pos, skip = [], False
    for a in argv:
        if skip:
            skip = False
        elif a in ("--region", "--profile", "--context"):
            skip = True  # global flags that take a value may come first
        elif not a.startswith("-"):
            pos.append(a)
        if len(pos) == 2:
            break
    if not pos:
        return ""
    return " ".join(pos[:2]) if pos[0] in GROUPS and len(pos) > 1 else pos[0]


def bump(path, limit):
    """Add one to the shared VM count; False when that would pass the limit."""
    with open(path, "a+") as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        f.seek(0)
        n = int(f.read().strip() or 0)
        if n >= limit:
            return False
        f.seek(0)
        f.truncate()
        f.write(str(n + 1))
        return True


def refuse(argv, message):
    json_mode = "--json" in argv
    if json_mode:
        print(json.dumps({"event": "error", "code": "E_INVALID", "message": message, "retryable": False,
                          "hint": None, "exitCode": 1}), file=sys.stderr)
    else:
        print(f"lbx: {message}", file=sys.stderr)
    return 1


def main(argv):
    log = os.environ.get("SKILL_BENCH_LOG")
    cmd = words(argv)
    rec = {"t": time.time(), "argv": argv, "started": []}
    args = list(argv)
    code = None
    if REFUSED.match(cmd):
        code = refuse(argv, f"`lbx {cmd}` is not available in this benchmark")
    elif cmd == "run" and not bump(os.environ["SKILL_BENCH_VM_COUNT"], int(os.environ.get("SKILL_BENCH_MAX_VMS", "30"))):
        code = refuse(argv, "the benchmark's VM cap is reached")
    if code is None:
        if cmd == "run" and not any(a == "--max-duration" or a.startswith("--max-duration=") for a in argv):
            args += ["--max-duration", os.environ.get("SKILL_BENCH_VM_SECONDS", "900")]
        env = dict(os.environ)
        if env.get("SKILL_BENCH_NO_CREDENTIALS") == "1":
            for k in CRED_VARS:
                env.pop(k, None)
            env.update(AWS_CONFIG_FILE=os.devnull, AWS_SHARED_CREDENTIALS_FILE=os.devnull,
                       AWS_EC2_METADATA_DISABLED="true")
        real = [os.environ["SKILL_BENCH_REAL_LBX"], *args]
        if cmd == "port-forward" or (cmd == "sync" and "--watch" in argv):
            # Runs until the agent kills it, so it must be the process the agent holds: log, then exec.
            rec["exit"] = None
            write(log, rec)
            os.execve(real[0], real, env)
        bound = ["timeout", "-k", "5", "300", *real]
        if cmd == "run":
            # Read stdout to learn the VM id, and pass it on line by line.
            p = subprocess.Popen(bound, env=env, stdout=subprocess.PIPE, text=True)
            reader_gone = False
            for line in p.stdout:
                m = re.search(r'"microvmId"\s*:\s*"([^"]+)"', line) or re.match(r"^(microvm-[\w-]+)\s*$", line)
                if m and m.group(1) not in rec["started"]:
                    rec["started"].append(m.group(1))
                if not reader_gone:
                    try:
                        sys.stdout.write(line)
                        sys.stdout.flush()
                    except BrokenPipeError:
                        reader_gone = True  # keep reading, so the id is still recorded
            code = p.wait()
        else:
            try:
                code = subprocess.call(bound, env=env)
            except KeyboardInterrupt:
                code = 130
    rec["exit"] = code
    write(log, rec)
    return code


def write(log, rec):
    if log:
        with open(log, "a") as f:
            fcntl.flock(f, fcntl.LOCK_EX)
            f.write(json.dumps(rec) + "\n")


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
