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
# shellcheck source=tools/e2e/bounded.sh
. "$(dirname "$0")/bounded.sh"
lbx=$work/lbx
bounded_wrapper "$real_lbx" "$lbx"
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
  [ -n "${watch_pid:-}" ] && kill "$watch_pid" 2>/dev/null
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

step "sync"
# `lbx sync` against the daemon from this commit. Every round is read from its --json event:
# `requests` is 2 or 3 on the manifest path and 1 on the fallback, so a daemon without
# fs-manifest cannot pass these checks by accident.
check "health lists fs-manifest" sh -c "'$lbx' health '$id' | grep -q 'fs-manifest'"
src=$work/sync-src
mkdir -p "$src/lib" "$src/ignored" "$src/secret" "$src/.git"
for n in $(seq 1 20); do echo "file $n" >"$src/lib/f$n.txt"; done
printf '#!/bin/sh\necho main\n' >"$src/main.sh"
chmod 755 "$src/main.sh"
printf 'ignored/\n*.log\n' >"$src/.gitignore"
echo log >"$src/a.log"
echo db >"$src/ignored/x"
echo s >"$src/secret/s"
echo ref >"$src/.git/HEAD"
ln -s main.sh "$src/link"
ln -s ../../etc/passwd "$src/escape"
# Old mtimes, so the rule that resends a file modified in the last 2 seconds stays out of it.
age() { touch -h -d '5 minutes ago' "$@"; }
age "$src"/lib/* "$src/main.sh" "$src/.gitignore"
remote=/work/sync
vmsh() { "$lbx" exec "$id" -- /bin/sh -c "$1"; }
sync_json() { # output file, then the arguments after `sync`
  local out=$1
  shift
  local t0=$SECONDS
  "$lbx" --json sync "$@" >"$out" 2>"${out%.json}.err"
  local status=$?
  echo "sync: $(jq -r '"round \(.round) requests \(.requests) uploaded \(.uploaded) bytes \(.bytes) removed \(.removed) unchanged \(.unchanged)"' "$out" 2>/dev/null) in $((SECONDS - t0)) s"
  return $status
}
sx="--exclude secret"

want=$(cat "$src"/lib/* "$src/main.sh" "$src/.gitignore" | wc -c)
sync_json "$work/s1.json" $sx "$src" "$id:$remote"
check "sync: the first push is a manifest and one upload" jq -e --argjson b "$want" '.event=="synced" and .trigger=="once" and .requests==2 and .uploaded==22 and .bytes==$b and .removed==0' "$work/s1.json"
check "sync: only what is not ignored arrived" test "$(vmsh "cd $remote && ls -A | tr '\n' ' '")" = ".gitignore lib link main.sh "
check "sync: the mode and the symlink arrived" test "$(vmsh "cd $remote && stat -c %a main.sh && readlink link")" = "$(printf '755\nmain.sh')"
check "sync: a symlink that escapes is skipped with a warning" sh -c "jq -e '(.skipped|length)==1 and .skipped[0].path==\"escape\"' '$work/s1.json' && grep -q 'warning: skipped escape' '$work/s1.err'"

sync_json "$work/s2.json" $sx "$src" "$id:$remote"
check "sync: a second push sends nothing and asks once" jq -e '.requests==1 and .uploaded==0 and .bytes==0 and .removed==0' "$work/s2.json"

echo "changed on purpose" >"$src/lib/f3.txt"
age "$src/lib/f3.txt"
sync_json "$work/s3.json" $sx "$src" "$id:$remote"
check "sync: one edited file sends only that file" jq -e '.requests==2 and .uploaded==1 and (.upload_paths==["lib/f3.txt"]) and .bytes==19' "$work/s3.json"
check "sync: the edit is in the VM" test "$(vmsh "cat $remote/lib/f3.txt")" = "changed on purpose"

chmod 600 "$src/lib/f4.txt"
sync_json "$work/s4.json" $sx "$src" "$id:$remote"
check "sync: a mode change sends that file" jq -e '(.upload_paths==["lib/f4.txt"])' "$work/s4.json"
check "sync: the new mode is in the VM" test "$(vmsh "stat -c %a $remote/lib/f4.txt")" = 600

# Extras in the VM: a stray file, an ignored directory the app wrote, and a sibling of the target.
vmsh "echo x >$remote/extra.txt; mkdir -p $remote/ignored; echo db >$remote/ignored/db; echo mine >/work/sibling.txt" >/dev/null
rm "$src/lib/f5.txt"
sync_json "$work/s5.json" $sx --delete --dry-run "$src" "$id:$remote"
check "sync: --dry-run lists the deletes" jq -e '.dry_run==true and (.remove_paths|sort)==["extra.txt","lib/f5.txt"]' "$work/s5.json"
check "sync: --dry-run changed nothing" test "$(vmsh "ls $remote/extra.txt $remote/lib/f5.txt | wc -l")" = 2
sync_json "$work/s6.json" $sx --delete "$src" "$id:$remote"
check "sync: --delete removes the extras" jq -e '.removed==2 and .uploaded==0' "$work/s6.json"
check "sync: the deleted files are gone" test "$(vmsh "ls $remote/extra.txt $remote/lib/f5.txt 2>&1 | grep -c 'No such file'")" = 2
check "sync: an ignored path, and a sibling outside the target, survive" test "$(vmsh "cat $remote/ignored/db /work/sibling.txt | tr '\n' ' '")" = "db mine "

# --watch in the background, bounded by the wrapper's own timeout. It is stopped with SIGTERM.
events() { grep -c '"event":"synced"' "$work/w.out"; }
await_events() { # count to reach, within 90 s
  for _ in $(seq 1 90); do [ "$(events)" -ge "$1" ] && return 0; sleep 1; done
  return 1
}
"$lbx" --json sync --watch --delete $sx "$src" "$id:$remote" >"$work/w.out" 2>"$work/w.err" &
watch_pid=$!
check "sync --watch: the first round reports" await_events 1
# No `age` here: touching a file is itself a write the watcher reports. --watch does not need
# old mtimes, because the events name the files that were written.
echo "watched edit" >"$src/lib/f6.txt"
check "sync --watch: an edit is sent" await_events 2
check "sync --watch: ... and only that file" sh -c "tail -n 1 '$work/w.out' | jq -e '.trigger==\"change\" and (.upload_paths==[\"lib/f6.txt\"]) and .requests==2'"
check "sync --watch: the edit is in the VM" test "$(vmsh "cat $remote/lib/f6.txt")" = "watched edit"
mkdir -p "$src/newdir/deeper"
echo one >"$src/newdir/deeper/a.txt"
check "sync --watch: a new directory with a file is sent" await_events 3
sleep 1
echo two >"$src/newdir/deeper/b.txt"
check "sync --watch: a file in that new directory is seen" await_events 4
check "sync --watch: both are in the VM" test "$(vmsh "cat $remote/newdir/deeper/a.txt $remote/newdir/deeper/b.txt | tr '\n' ' '")" = "one two "
rm "$src/lib/f7.txt"
check "sync --watch: a delete is sent" await_events 5
check "sync --watch: ... as one removal" sh -c "tail -n 1 '$work/w.out' | jq -e '.removed==1 and (.remove_paths==[\"lib/f7.txt\"])'"
"$lbx" suspend "$id" --wait
check "the VM is suspended" sh -c "'$lbx' get '$id' | grep -q SUSPENDED"
echo "after the suspend" >"$src/lib/f8.txt"
check "sync --watch: an edit made while suspended resumes the VM and is sent" await_events 6
check "sync --watch: it is in the VM after the resume" test "$(vmsh "cat $remote/lib/f8.txt")" = "after the suspend"
stop_bounded "$watch_pid" TERM
wait "$watch_pid"
status=$?
watch_pid=""
check "sync --watch: SIGTERM exits 0" test "$status" = 0
[ "$status" = 0 ] || echo "sync --watch: exit status $status; stderr: $(tail -n 3 "$work/w.err")"
check "sync --watch: it prints a summary" sh -c "tail -n 1 '$work/w.out' | jq -e '.event==\"stopped\" and .rounds>=6 and .uploaded>=4 and .removed>=1' && grep -q 'stopped after' '$work/w.err'"
echo "sync --watch: $(tail -n 1 "$work/w.out")"
# The suite has one image, built from this commit, so there is no older daemon to test the
# fallback against; `crates/lbx/tests/sync.rs` covers it with a daemon that hides fs-manifest.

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
