"""Sessions in lambox-init (docs/design/CREDENTIAL-BROKER.md §5) against real MicroVMs.

In a VM of the privileged image (`ALL` capabilities, image/probe/variants/priv) it checks:
- health advertises `sessions`;
- a session's execs run in its cgroup, as its user, with LAMBOX_SESSION set;
- `egress: open` refuses the metadata service and keeps other egress and DNS;
- `egress: none` refuses everything but loopback;
- a process in a session can neither leave the cgroup, nor detach the fence, nor drive the daemon;
- PUT is idempotent and conflicts on a different spec; a different user is refused;
- DELETE kills the session's running exec and removes the cgroup;
- the fence survives a suspend and resume.
In a VM of the same image without `ALL`, it checks that the daemon refuses to create a session.

Costs money: two 512 MiB VMs for a few minutes. Prints one line per check; exits with the number
of failures.

    sdks/python/.venv/bin/python tools/e2e/session_probe.py lmv-init-sessions-arm64 \
        lmv-init-sessions-default-arm64 --region us-west-2 --profile harold
"""

from __future__ import annotations

import argparse
import threading
import time

from lambox import ApiError, Daemon, Microvms, types

failures = 0
MD_TOKEN = ("curl -s -m 3 -o /dev/null -w '%{http_code}' -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' "
            "http://169.254.169.254/latest/api/token; echo \" exit=$?\"")
LAMBDA = "curl -s -m 5 -o /dev/null -w '%{http_code}' https://lambda.us-west-2.amazonaws.com/; echo \" exit=$?\""
# A literal address, so name resolution plays no part: curl exit 7 is a refused connect.
BY_ADDRESS = "curl -s -m 5 -o /dev/null -w '%{http_code}' http://1.1.1.1/; echo \" exit=$?\""


def check(name: str, ok: bool, detail: str = "") -> None:
    global failures
    print(f"{'PASS' if ok else 'FAIL'}  {name}{('  ' + detail) if detail and not ok else ''}", flush=True)
    failures += 0 if ok else 1


def out(d: Daemon, cmd: str, **kw) -> str:
    r = d.run(["/bin/sh", "-c", cmd], timeout=60, **kw)
    return (r.stdout + r.stderr).decode(errors="replace").strip()


def expect_api_error(fn, code) -> str:
    try:
        fn()
    except ApiError as e:
        return "ok" if e.code == code else f"got {e.code.value}: {e}"
    return "no error"


def privileged(vms: Microvms, image: str) -> None:
    vm = vms.run(image, max_idle_seconds=600)
    print(f"# {image}: {vm.microvm_id}", flush=True)
    try:
        d = vms.daemon(vm.microvm_id)
        check("health advertises sessions", "sessions" in d.health().features, str(d.health().features))

        s = d.session_put("s-open", "nobody")
        check("PUT creates a session", (s.user, s.uid, s.egress, s.cgroup) == ("nobody", 65534, types.Egress.OPEN, "/sys/fs/cgroup/lambox/s-open"), repr(s))
        check("PUT again with the same spec returns it", d.session_put("s-open", "nobody") == s)
        check("PUT with a different spec conflicts",
              expect_api_error(lambda: d.session_put("s-open", "nobody", egress="none"), types.ErrorCode.E_SESSION_CONFLICT) == "ok")
        check("GET and list show it", d.session_get("s-open") == s and [x.id for x in d.session_list()] == ["s-open"])

        who = out(d, "id -u; cut -d: -f3 /proc/self/cgroup; echo $LAMBOX_SESSION; grep NoNewPrivs /proc/self/status", session="s-open")
        check("a session exec runs as its user, in its cgroup, with LAMBOX_SESSION", who.split() == ["65534", "/lambox/s-open", "s-open", "NoNewPrivs:", "1"], repr(who))
        check("so do its children", out(d, "sh -c 'cut -d: -f3 /proc/self/cgroup'", session="s-open") == "/lambox/s-open")
        check("a different user in a session exec is refused",
              expect_api_error(lambda: d.run(["true"], user="root", session="s-open"), types.ErrorCode.E_EXEC_START) == "ok")

        md = out(d, MD_TOKEN, session="s-open")
        check("open: the metadata service is refused", md == "000 exit=7", md)
        lam = out(d, LAMBDA, session="s-open")
        check("open: other egress works", lam == "403 exit=0", lam)
        dns = out(d, "getent hosts lambda.us-west-2.amazonaws.com | wc -l", session="s-open")
        check("open: DNS works", dns != "0", dns)
        plain = out(d, MD_TOKEN, user="nobody")
        check("outside any session, the same user still reaches the metadata service", plain == "200 exit=0", plain)

        esc = out(d, "echo $$ > /sys/fs/cgroup/cgroup.procs; echo leave=$?; bpf-fence detach /sys/fs/cgroup/lambox/s-open >/dev/null 2>&1; echo detach=$?", session="s-open")
        check("a session process cannot leave its cgroup or detach the fence", "leave=1" in esc and "detach=1" in esc, repr(esc))
        ping = out(d, "curl -s -m 3 http://127.0.0.1:9100/v1/ping", session="s-open")
        check("a session process cannot drive the daemon", "E_FORBIDDEN_PEER" in ping, ping)
        check("the fence's programs are attached",
              out(d, "bpf-fence query /sys/fs/cgroup/lambox/s-open").split() == ["connect4", "programs:", "1", "connect6", "programs:", "1"])

        d.session_put("s-none", "nobody", egress="none")
        ip = out(d, BY_ADDRESS, session="s-none")
        check("none: a connect to another address is refused", ip == "000 exit=7", ip)
        lam = out(d, LAMBDA, session="s-none")
        check("none: a name does not even resolve", lam == "000 exit=6", lam)
        dns = out(d, "getent hosts lambda.us-west-2.amazonaws.com; echo exit=$?", session="s-none")
        check("none: DNS is refused", dns.endswith("exit=2"), dns)
        lo = out(d, "curl -s -m 3 -o /dev/null -w '%{http_code}' http://127.0.0.1:9100/v1/health", session="s-none")
        check("none: loopback works", lo == "200", lo)

        # DELETE ends a running exec.
        d.exec_start(types.ExecStartRequest(id="long", argv=["sleep", "300"], session="s-open"))
        result: dict = {}

        def follow() -> None:
            for event in d.exec_follow("long"):
                if hasattr(event, "result"):
                    result["r"] = event.result

        follower = threading.Thread(target=follow)
        follower.start()
        time.sleep(1)
        t0 = time.monotonic()
        d.session_delete("s-open")
        follower.join(30)
        r = result.get("r")
        check("DELETE kills the session's running exec", r is not None and r.kind == types.ExecResultKind.SIGNALED and r.signal == "KILL", repr(r))
        check("and returns within a few seconds", time.monotonic() - t0 < 6, f"{time.monotonic() - t0:.1f} s")
        check("the session is gone", expect_api_error(lambda: d.session_get("s-open"), types.ErrorCode.E_SESSION_NOT_FOUND) == "ok")
        check("its cgroup is removed", out(d, "test -e /sys/fs/cgroup/lambox/s-open; echo $?") == "1")
        check("an exec in a deleted session is refused",
              expect_api_error(lambda: d.run(["true"], session="s-open"), types.ErrorCode.E_SESSION_NOT_FOUND) == "ok")

        vms.suspend(vm.microvm_id)
        vms.wait(vm.microvm_id, ["SUSPENDED"])
        vms.resume(vm.microvm_id)
        vms.wait(vm.microvm_id, ["RUNNING"])
        d.wait_ready(120)
        check("after resume the session is listed", [x.id for x in d.session_list()] == ["s-none"])
        ip = out(d, BY_ADDRESS, session="s-none")
        check("after resume none still refuses egress", ip == "000 exit=7", ip)
        lo = out(d, "curl -s -m 3 -o /dev/null -w '%{http_code}' http://127.0.0.1:9100/v1/health", session="s-none")
        check("after resume none still allows loopback", lo == "200", lo)
    finally:
        vms.terminate(vm.microvm_id)


def default(vms: Microvms, image: str) -> None:
    vm = vms.run(image, max_idle_seconds=600)
    print(f"# {image}: {vm.microvm_id}", flush=True)
    try:
        d = vms.daemon(vm.microvm_id)
        check("default image: health does not advertise sessions", "sessions" not in d.health().features, str(d.health().features))
        try:
            d.session_put("s-1", "nobody")
            check("default image: PUT is refused as unfenced", False, "a session was created")
        except ApiError as e:
            check("default image: PUT is refused as unfenced", (e.status, e.code) == (501, types.ErrorCode.E_SESSION_UNFENCED), str(e))
            print(f"      ({e.body.message})")
        check("default image: nothing was created", d.session_list() == [])
    finally:
        vms.terminate(vm.microvm_id)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("privileged_image")
    parser.add_argument("default_image")
    parser.add_argument("--region")
    parser.add_argument("--profile")
    a = parser.parse_args()
    vms = Microvms(region=a.region, profile=a.profile)
    privileged(vms, a.privileged_image)
    default(vms, a.default_image)
    print(f"failures: {failures}")
    return failures


if __name__ == "__main__":
    raise SystemExit(main())
