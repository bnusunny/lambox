#!/usr/bin/env bash
# End-to-end check of the lmv CLI against a real MicroVM. Costs money: one 512 MiB VM for a
# few minutes. Needs AWS credentials for the account and an image built on lmv-init (for
# example the smoke image from image/probe/build-init.sh, whose app is lmv-probe on 9101).
#
#   tools/e2e/cli-e2e.sh <image-name> [lmv-binary]
#
# Prints one line per check and exits non-zero if any fails. The VM is terminated at the end,
# also on failure.
set -uo pipefail

image=${1:?usage: cli-e2e.sh <image-name> [lmv-binary]}
lmv=${2:-target/release/lmv}
work=$(mktemp -d)
export LMV_STATE_DIR="$work/state"
failures=0
id=""

check() { # name, then a command that must succeed
  local name=$1
  shift
  if "$@"; then echo "PASS  $name"; else echo "FAIL  $name"; failures=$((failures + 1)); fi
}

cleanup() {
  [ -n "${pf_pid:-}" ] && kill "$pf_pid" 2>/dev/null
  [ -n "${exec_pid:-}" ] && kill "$exec_pid" 2>/dev/null
  if [ -n "$id" ]; then "$lmv" terminate "$id" >/dev/null 2>&1 || true; fi
  rm -rf "$work"
}
trap cleanup EXIT

started=$(date +%s)
id=$("$lmv" run "$image" 2>"$work/run.err")
echo "run: ${id:-none} in $(($(date +%s) - started)) s ($(tail -1 "$work/run.err"))"
[ -n "$id" ] || { cat "$work/run.err"; exit 1; }

check "token file is private" test "$(stat -c %a "$LMV_STATE_DIR/$id.json")" = 600
check "get reports RUNNING" sh -c "'$lmv' get '$id' | grep -q RUNNING"
check "health lists exec fs tcp" sh -c "'$lmv' health '$id' | grep -q 'features exec,fs,tcp'"

out=$("$lmv" exec "$id" -- uname -m)
check "exec prints the guest architecture" test "$out" = aarch64
"$lmv" exec "$id" -- /bin/sh -c 'echo to-stderr >&2; exit 7' 2>"$work/err.txt"
status=$?
check "exec exits with the remote status" test "$status" = 7
check "exec keeps stderr separate" grep -q to-stderr "$work/err.txt"
out=$(printf 'piped input' | "$lmv" exec -i "$id" -- cat)
check "exec -i forwards stdin" test "$out" = "piped input"
out=$("$lmv" exec "$id" -e GREETING=hello -- /bin/sh -c 'echo "$GREETING"')
check "exec -e sets the environment" test "$out" = hello
"$lmv" exec "$id" --timeout 1 -- sleep 30
check "exec --timeout exits 124" test $? = 124

mkdir -p "$work/tree/src/deep"
echo readme >"$work/tree/README"
head -c 1048576 /dev/urandom >"$work/tree/src/deep/blob.bin"
ln -s src/deep/blob.bin "$work/tree/link"
"$lmv" cp "$work/tree" "$id:/workspace" 2>"$work/cp-up.err"
check "cp uploads a tree" grep -q "members into /workspace" "$work/cp-up.err"
out=$("$lmv" exec "$id" -- /bin/sh -c 'readlink /workspace/link; wc -c </workspace/src/deep/blob.bin')
check "the tree is in the VM" test "$out" = "$(printf 'src/deep/blob.bin\n1048576')"
"$lmv" cp "$id:/workspace" "$work/back" 2>"$work/cp-down.err"
check "cp downloads it identically" diff -r "$work/tree" "$work/back"
echo "cp: $(tail -1 "$work/cp-up.err") / $(tail -1 "$work/cp-down.err")"

"$lmv" port-forward "$id" 0:9101 2>"$work/pf.err" &
pf_pid=$!
for _ in $(seq 1 50); do grep -q Forwarding "$work/pf.err" && break; sleep 0.2; done
local_addr=$(sed -n 's/^Forwarding \([0-9.:]*\) .*/\1/p' "$work/pf.err")
check "port-forward listens on loopback only" sh -c "echo '$local_addr' | grep -q '^127\.0\.0\.1:'"
out=$(curl -s --max-time 20 "http://$local_addr/healthz")
check "port-forward reaches the app in the VM" test "$out" = ok
kill "$pf_pid" 2>/dev/null
pf_pid=""

# An exec that outlives a suspend and resume: its output arrives complete.
"$lmv" exec "$id" -- /bin/sh -c 'i=1; while [ $i -le 30 ]; do echo $i; i=$((i+1)); sleep 1; done' >"$work/long.out" 2>"$work/long.err" &
exec_pid=$!
sleep 6
"$lmv" suspend "$id" --wait && "$lmv" resume "$id" --wait
wait "$exec_pid"
status=$?
exec_pid=""
check "a long exec survives suspend and resume" test "$status" = 0
check "its output is complete and in order" test "$(tr '\n' ' ' <"$work/long.out")" = "$(seq 1 30 | tr '\n' ' ')"
echo "long exec: $(cat "$work/long.err")"

"$lmv" terminate "$id"
check "terminate forgets the token" test ! -e "$LMV_STATE_DIR/$id.json"
id=""
echo "failures: $failures"
exit "$failures"
