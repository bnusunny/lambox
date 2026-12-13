#!/usr/bin/env bash
# End-to-end check of the lbx CLI against a real MicroVM. Costs money: one 512 MiB VM for a
# few minutes. Needs AWS credentials for the account and an image built on lambox-init (for
# example the smoke image from image/probe/build-init.sh, whose app is lambox-probe on 9101).
#
#   tools/e2e/cli-e2e.sh <image-name> [lbx-binary]
#
# Prints one line per check and exits non-zero if any fails. The VM is terminated at the end,
# also on failure.
set -uo pipefail

image=${1:?usage: cli-e2e.sh <image-name> [lbx-binary]}
real_lbx=${2:-target/release/lbx}
work=$(mktemp -d)
# Every lbx call is bounded, so a hang ends that call (exit 124) instead of the whole job. The
# slowest call is the 30 s exec across a suspend and resume; 300 s is generous for all of them.
lbx=$work/lbx
printf '#!/bin/sh\nexec timeout -k 5 300 "%s" "$@"\n' "$(cd "$(dirname "$real_lbx")" && pwd)/$(basename "$real_lbx")" >"$lbx"
chmod +x "$lbx"
# The AWS CLI gets the same: a connect and a read limit per call, and 60 s overall.
awsb() { timeout -k 5 60 aws --cli-connect-timeout 10 --cli-read-timeout 30 "$@"; }
step() { echo "STEP  $*"; }
failures=0
id=""

check() { # name, then a command that must succeed
  local name=$1
  shift
  if "$@"; then echo "PASS  $name"; else echo "FAIL  $name"; failures=$((failures + 1)); fi
}

cleanup() {
  [ -n "${pf_pid:-}" ] && kill "$pf_pid" 2>/dev/null
  [ -n "${pf2_pid:-}" ] && kill "$pf2_pid" 2>/dev/null
  [ -n "${exec_pid:-}" ] && kill "$exec_pid" 2>/dev/null
  if [ -n "$id" ]; then "$lbx" terminate "$id" >/dev/null 2>&1 || true; fi
  rm -rf "$work"
}
trap cleanup EXIT

step "run $image"
started=$(date +%s)
id=$("$lbx" run "$image" 2>"$work/run.err")
echo "run: ${id:-none} in $(($(date +%s) - started)) s ($(tail -1 "$work/run.err"))"
[ -n "$id" ] || { cat "$work/run.err"; exit 1; }

check "get reports RUNNING" sh -c "'$lbx' get '$id' | grep -q RUNNING"
check "health lists exec fs tcp" sh -c "'$lbx' health '$id' | grep -q 'features exec,fs,tcp'"

out=$("$lbx" exec "$id" -- uname -m)
check "exec prints the guest architecture" test "$out" = aarch64
"$lbx" exec "$id" -- /bin/sh -c 'echo to-stderr >&2; exit 7' 2>"$work/err.txt"
status=$?
check "exec exits with the remote status" test "$status" = 7
check "exec keeps stderr separate" grep -q to-stderr "$work/err.txt"
out=$(printf 'piped input' | "$lbx" exec -i "$id" -- cat)
check "exec -i forwards stdin" test "$out" = "piped input"
out=$("$lbx" exec "$id" -e GREETING=hello -- /bin/sh -c 'echo "$GREETING"')
check "exec -e sets the environment" test "$out" = hello
"$lbx" exec "$id" --timeout 1 -- sleep 30
check "exec --timeout exits 124" test $? = 124

step "cp"
mkdir -p "$work/tree/src/deep"
echo readme >"$work/tree/README"
head -c 1048576 /dev/urandom >"$work/tree/src/deep/blob.bin"
ln -s src/deep/blob.bin "$work/tree/link"
"$lbx" cp "$work/tree" "$id:/workspace" 2>"$work/cp-up.err"
check "cp uploads a tree" grep -q "members into /workspace" "$work/cp-up.err"
out=$("$lbx" exec "$id" -- /bin/sh -c 'readlink /workspace/link; wc -c </workspace/src/deep/blob.bin')
check "the tree is in the VM" test "$out" = "$(printf 'src/deep/blob.bin\n1048576')"
"$lbx" cp "$id:/workspace" "$work/back" 2>"$work/cp-down.err"
check "cp downloads it identically" diff -r "$work/tree" "$work/back"
echo "cp: $(tail -1 "$work/cp-up.err") / $(tail -1 "$work/cp-down.err")"

step "port-forward"
"$lbx" port-forward "$id" 0:9101 2>"$work/pf.err" &
pf_pid=$!
for _ in $(seq 1 50); do grep -q Forwarding "$work/pf.err" && break; sleep 0.2; done
local_addr=$(sed -n 's/^Forwarding \([0-9.:]*\) .*/\1/p' "$work/pf.err")
check "port-forward listens on loopback only" sh -c "echo '$local_addr' | grep -q '^127\.0\.0\.1:'"
out=$(curl -s --max-time 20 "http://$local_addr/healthz")
check "port-forward reaches the app in the VM" test "$out" = ok
kill "$pf_pid" 2>/dev/null
pf_pid=""

step "exec across suspend and resume"
# An exec that outlives a suspend and resume: its output arrives complete.
"$lbx" exec "$id" -- /bin/sh -c 'i=1; while [ $i -le 30 ]; do echo $i; i=$((i+1)); sleep 1; done' >"$work/long.out" 2>"$work/long.err" &
exec_pid=$!
sleep 6
"$lbx" suspend "$id" --wait && "$lbx" resume "$id" --wait
wait "$exec_pid"
status=$?
exec_pid=""
check "a long exec survives suspend and resume" test "$status" = 0
check "its output is complete and in order" test "$(tr '\n' ' ' <"$work/long.out")" = "$(seq 1 30 | tr '\n' ' ')"
echo "long exec: $(cat "$work/long.err")"

step "peer check as nobody"
# The daemon serves no unprivileged process in the guest. A second probe runs as nobody on
# 9200 and calls the daemon from inside; the app (root, on 9101) makes the same call.
"$lbx" exec "$id" --user nobody -- /usr/local/bin/lambox-probe --port 9200 >/dev/null 2>&1 &
exec_pid=$!
"$lbx" port-forward "$id" 0:9200 2>"$work/pf2.err" &
pf_pid=$!
"$lbx" port-forward "$id" 0:9101 2>"$work/pf3.err" &
pf2_pid=$!
for _ in $(seq 1 50); do grep -q Forwarding "$work/pf2.err" && grep -q Forwarding "$work/pf3.err" && break; sleep 0.2; done
nobody_addr=$(sed -n 's/^Forwarding \([0-9.:]*\) .*/\1/p' "$work/pf2.err")
root_addr=$(sed -n 's/^Forwarding \([0-9.:]*\) .*/\1/p' "$work/pf3.err")
for _ in $(seq 1 25); do curl -s --max-time 5 "http://$nobody_addr/healthz" | grep -q ok && break; sleep 0.4; done
selfcall='/_probe/selfcall?port=9100&path=/v1/ping&count=1&every_ms=10'
curl -s --max-time 20 -X POST "http://$nobody_addr$selfcall" >/dev/null
curl -s --max-time 20 -X POST "http://$root_addr$selfcall" >/dev/null
sleep 1
curl -s --max-time 20 "http://$nobody_addr/_probe/seen?since=0" >"$work/nobody.json"
curl -s --max-time 20 "http://$root_addr/_probe/seen?since=0" >"$work/root.json"
check "a guest process as nobody is refused (403 E_FORBIDDEN_PEER)" sh -c "grep -q 'selfcall_result' '$work/nobody.json' && grep -q '403' '$work/nobody.json' && grep -q E_FORBIDDEN_PEER '$work/nobody.json'"
check "the root app in the guest is served" sh -c "grep -q 'selfcall_result' '$work/root.json' && grep -q '200 OK' '$work/root.json'"
kill "$pf_pid" "$pf2_pid" 2>/dev/null
pf_pid=""
pf2_pid=""
kill "$exec_pid" 2>/dev/null
exec_pid=""

step "terminate"
"$lbx" terminate "$id"
check "terminate ends the VM" sh -c "sleep 3; '$lbx' get '$id' | grep -Eq 'TERMINAT'"
id=""

# A VM started without lbx (the AWS CLI, no run hook payload) is just as usable.
step "start a VM with the AWS CLI"
region=${AWS_REGION:-us-west-2}
account=$(awsb sts get-caller-identity --query Account --output text)
other=$(awsb lambda-microvms run-microvm --region "$region" \
  --image-identifier "arn:aws:lambda:$region:$account:microvm-image:$image" \
  --ingress-network-connectors "arn:aws:lambda:$region:aws:network-connector:aws-network-connector:HTTP_INGRESS" \
  --maximum-duration-in-seconds 600 --query microvmId --output text)
id=$other
# RUNNING is the platform's state; lambox-init may still be starting, so wait for its health.
for _ in $(seq 1 90); do "$lbx" health "$id" >/dev/null 2>&1 && break; sleep 1; done
step "exec on the VM the AWS CLI started"
out=$("$lbx" exec "$id" -- echo started-elsewhere 2>&1)
check "lbx exec works on a VM the AWS CLI started" test "$out" = started-elsewhere
step "terminate the second VM"
"$lbx" terminate "$id"
id=""
echo "failures: $failures"
exit "$failures"
