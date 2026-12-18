#!/usr/bin/env bash
# End-to-end check of the persistent home (`lbx run --home`) against real MicroVMs. Costs money:
# four 512 MiB VMs, one after another, and a bad-access-point run that takes about 3.5 minutes.
# Needs AWS credentials for the account, an image with mount.s3files, setpriv, tar and zstd on
# lambox-init (image/probe/variants/home, or `lbx image ensure image/home`), and an S3 Files
# file system with an access point and an execution role that may mount it:
#
#   LAMBOX_E2E_HOME_FS=fs-...  LAMBOX_E2E_HOME_AP=fsap-...  LAMBOX_E2E_HOME_ROLE_ARN=arn:aws:iam::...
#   tools/e2e/home-e2e.sh <home-image-name> [lbx-binary]
#
# With any of the three variables unset the script prints SKIP and exits 0, so a repository that
# has no file system yet still runs the rest of the workflow.
#
# Every home is named e2e-<run>-..., unique per run (GitHub's run id and attempt), so runs never
# share a home. Prints one line per check and exits with the number of failures. Every VM is
# terminated at the end, also on failure. The flushed generations stay on the file system.
set -uo pipefail

image=${1:?usage: home-e2e.sh <home-image-name> [lbx-binary]}
real_lbx=${2:-target/release/lbx}
fs=${LAMBOX_E2E_HOME_FS:-}
ap=${LAMBOX_E2E_HOME_AP:-}
role=${LAMBOX_E2E_HOME_ROLE_ARN:-}
if [ -z "$fs" ] || [ -z "$ap" ] || [ -z "$role" ]; then
  echo "SKIP  home e2e: set LAMBOX_E2E_HOME_FS, LAMBOX_E2E_HOME_AP and LAMBOX_E2E_HOME_ROLE_ARN (repository variables) to run it"
  exit 0
fi

work=$(mktemp -d)
# shellcheck source=tools/e2e/bounded.sh
. "$(dirname "$0")/bounded.sh"
lbx=$work/lbx
bounded_wrapper "$real_lbx" "$lbx"
step() { echo "STEP  $*"; }
failures=0
vms=()
run_tag=${GITHUB_RUN_ID:-local$$}-${GITHUB_RUN_ATTEMPT:-1}

check() { # name, then a command that must succeed
  local name=$1
  shift
  if "$@" >/dev/null; then echo "PASS  $name"; else echo "FAIL  $name"; failures=$((failures + 1)); fi
}

cleanup() {
  local v
  for v in "${vms[@]}"; do "$lbx" terminate "$v" >/dev/null 2>&1 || true; done
  rm -rf "$work"
}
trap cleanup EXIT

# Start a VM with a home; the id goes to $work/id, the daemon's lines to $2.err. Arguments: the
# log name, then the arguments after `lbx run <image>`.
run_home() {
  local name=$1
  shift
  "$lbx" run "$image" --execution-role "$role" --home-fs "$fs" --home-ap "$ap" "$@" >"$work/$name.out" 2>"$work/$name.err"
  local status=$?
  local v
  v=$(head -n 1 "$work/$name.out")
  [ -n "$v" ] && vms+=("$v")
  echo "run $name: ${v:-none} status $status ($(tail -n 1 "$work/$name.err"))"
  return $status
}
last_id() { printf '%s' "${vms[${#vms[@]} - 1]}"; }
gen_of() { sed -n 's/^generation \([0-9]*\):.*/\1/p' "$1" | head -n 1; }
# A flush: the status is 0 and the output names a generation.
flushed() { [ "$1" = 0 ] && [ -n "$(gen_of "$2")" ]; }

# A listing of a directory in the VM: sha256, size and mode of files, targets of symlinks,
# modes of directories. Owners are left out: the access point maps every file on the mount to
# its own uid, so they differ between a VM that wrote a file and one that restored it. The
# guest has no find, so this walks with the shell.
manifest_script='
walk() {
  for f in "$1"/* "$1"/.[!.]*; do
    [ -e "$f" ] || [ -L "$f" ] || continue
    if [ -L "$f" ]; then echo "L $f -> $(readlink "$f")"
    elif [ -d "$f" ]; then echo "D $f $(stat -c %a "$f")"; walk "$f"
    elif [ -f "$f" ]; then echo "F $(sha256sum "$f" | cut -d" " -f1) $(stat -c "%s %a" "$f") $f"
    else echo "O $f"; fi
  done
}
cd "$1" || exit 1
walk . | sort -k2
'
manifest() { # vm id, directory
  printf '%s' "$manifest_script" | "$lbx" exec -i "$1" -- /bin/sh -s -- "$2"
}
vmsh() { "$lbx" exec "$1" -- /bin/sh -c "$2"; }

a_name=e2e-$run_tag-a
a_path=/mnt/h/a

step "tar home: write, terminate --flush, restore on a new VM"
run_home a1 --home "$a_name" --home-path "$a_path" --home-mode tar || { cat "$work/a1.err"; exit 1; }
check "the first VM started with a tar home" test -s "$work/a1.out"
vm=$(last_id)
check "the setup line says tar, nothing restored" grep -q "^Home: $a_name .*: tar, restored generation none" "$work/a1.err"
check "get lists the home under the VM" sh -c "'$lbx' get '$vm' | grep -q '^  home $a_name '"
vmsh "$vm" "mkdir -p $a_path/lo $a_path/sub/deep && echo hello >$a_path/a.txt && chmod 640 $a_path/a.txt &&
  ln -s a.txt $a_path/link && echo deep >$a_path/sub/deep/x &&
  echo chmodme >$a_path/lo/chmod.txt && chmod 600 $a_path/lo/chmod.txt &&
  echo appendme >$a_path/lo/append.txt && echo renameme >$a_path/lo/rename.txt &&
  head -c 4194304 /dev/urandom >$a_path/big.bin"
check "the files were written" test "$(vmsh "$vm" "ls $a_path | wc -l")" = 5
manifest "$vm" "$a_path" >"$work/a-before.txt"
check "the listing of the tar home has every entry" test "$(wc -l <"$work/a-before.txt")" -ge 10
"$lbx" terminate "$vm" --flush >"$work/a1-term.out" 2>"$work/a1-term.err"
status=$?
check "terminate --flush exits 0 and writes a generation" flushed "$status" "$work/a1-term.out"
gen1=$(gen_of "$work/a1-term.out")
echo "flushed: $(head -n 1 "$work/a1-term.out")"

step "overlay: the same home, promoted; copy-up on lower files"
run_home a2 --home "$a_name" --home-path "$a_path" --home-mode overlay || { cat "$work/a2.err"; exit 1; }
vm=$(last_id)
check "the new VM restored that generation as an overlay" grep -q "overlay, restored generation $gen1" "$work/a2.err"
manifest "$vm" "$a_path" >"$work/a-restored.txt"
check "the restored listing equals the one that was flushed" diff "$work/a-before.txt" "$work/a-restored.txt"
"$lbx" get "$vm" --json >"$work/a2-get.json" 2>"$work/a2-get.err"
check "get --json: an overlay with the capability dropped" jq -e --arg h "$a_name" '.home.home_id==$h and .home.mode=="overlay" and .home.cap_dropped==true and .home.skipped_generations==0' "$work/a2-get.json"
check "the overlay is mounted over the path" test "$(vmsh "$vm" "grep -c ' $a_path overlay ' /proc/mounts")" = 1
# Each of these is a first write to a file whose data is on the file system; with the
# capability in place they failed with EIO.
check "copy-up: chmod on a lower file" vmsh "$vm" "chmod 755 $a_path/lo/chmod.txt && test \"\$(stat -c %a $a_path/lo/chmod.txt)\" = 755"
check "copy-up: append to a lower file" vmsh "$vm" "echo more >>$a_path/lo/append.txt && test \"\$(tr '\n' ' ' <$a_path/lo/append.txt)\" = 'appendme more '"
check "copy-up: rename a lower file" vmsh "$vm" "mv $a_path/lo/rename.txt $a_path/lo/renamed.txt && test \"\$(cat $a_path/lo/renamed.txt)\" = renameme"
check "copy-up: rename a lower directory" vmsh "$vm" "mv $a_path/sub $a_path/sub2 && test \"\$(cat $a_path/sub2/deep/x)\" = deep"
check "copy-up: write into a lower file in place" vmsh "$vm" "echo x | dd of=$a_path/big.bin bs=1 count=2 conv=notrunc 2>/dev/null && test \"\$(stat -c %s $a_path/big.bin)\" = 4194304"
check "copy-up: delete a lower file, create a new one" vmsh "$vm" "rm $a_path/a.txt && echo new >$a_path/new.txt"
check "copy-up: a symlink in the lower still reads" test "$(vmsh "$vm" "readlink $a_path/link")" = a.txt
manifest "$vm" "$a_path" >"$work/a-ops.txt"
check "the overlay shows the changes" sh -c "grep -q 'lo/renamed.txt\$' '$work/a-ops.txt' && ! grep -q 'lo/rename.txt\$' '$work/a-ops.txt' && grep -q 'new.txt\$' '$work/a-ops.txt'"

step "overlay: suspend --flush, resume"
"$lbx" suspend "$vm" --flush --wait >"$work/a2-susp.out" 2>"$work/a2-susp.err"
status=$?
check "suspend --flush exits 0 and writes a generation" flushed "$status" "$work/a2-susp.out"
check "the VM is suspended" sh -c "'$lbx' get '$vm' | grep -q SUSPENDED"
"$lbx" resume "$vm" --wait >/dev/null 2>&1
check "the VM is running again" sh -c "'$lbx' get '$vm' | grep -q RUNNING"
manifest "$vm" "$a_path" >"$work/a-resumed.txt"
check "the files are the same after the resume" diff "$work/a-ops.txt" "$work/a-resumed.txt"
check "the overlay is still mounted" test "$(vmsh "$vm" "grep -c ' $a_path overlay ' /proc/mounts")" = 1
"$lbx" terminate "$vm" --flush >"$work/a2-term.out" 2>"$work/a2-term.err"
status=$?
check "terminate --flush of an overlay exits 0 and writes a generation" flushed "$status" "$work/a2-term.out"

step "auto mode on a new, empty path picks tar"
run_home b --home "e2e-$run_tag-b" --home-path /mnt/h/b || { cat "$work/b.err"; exit 1; }
vm=$(last_id)
check "auto chose tar" grep -q ': tar, restored generation none' "$work/b.err"
check "no overlay is mounted on the path" test "$(vmsh "$vm" "grep -c ' /mnt/h/b overlay ' /proc/mounts")" = 0
"$lbx" get "$vm" --json >"$work/b-get.json" 2>/dev/null
check "get --json: a tar home" jq -e '.home.mode=="tar"' "$work/b-get.json"
"$lbx" terminate "$vm"

step "a bad access point: the id first, the VM left running, get quiet without a home"
# Setup waits 50 s for the mount, and the run takes about 3.5 minutes in all.
"$lbx" run "$image" --json --execution-role "$role" --home "e2e-$run_tag-bad" --home-fs "$fs" \
  --home-ap fsap-0123456789abcdef0 --home-path /mnt/h/bad --home-mode tar >"$work/bad.out" 2>"$work/bad.err"
status=$?
bad=$(jq -r 'select(.event=="started") | .microvmId' "$work/bad.out" | head -n 1)
[ -n "$bad" ] && vms+=("$bad")
echo "run bad: ${bad:-none} status $status"
check "run exits non-zero" test "$status" != 0
check "stdout has the started event with the VM id, and nothing after it" sh -c "test \"\$(wc -l <'$work/bad.out')\" = 1 && jq -e '.event==\"started\" and (.microvmId|startswith(\"microvm-\"))' '$work/bad.out'"
check "stderr says the home was not set up and names the VM" grep -q "the home was not set up; $bad is running" "$work/bad.err"
check "stderr carries E_HOME_FAILED" grep -q E_HOME_FAILED "$work/bad.err"
if [ -n "$bad" ]; then
  check "the VM is left running" sh -c "'$lbx' get '$bad' | grep -q RUNNING"
  # The VM has no home, so this is also `get` on a VM without one.
  "$lbx" get "$bad" >"$work/bad-get.out" 2>"$work/bad-get.err"
  status=$?
  check "get on a VM without a home exits 0" test "$status" = 0
  check "get on a VM without a home prints nothing on stderr" test ! -s "$work/bad-get.err"
  check "get on a VM without a home shows no home line" sh -c "! grep -q '^  home ' '$work/bad-get.out'"
  "$lbx" get "$bad" --json >"$work/bad-getj.out" 2>"$work/bad-getj.err"
  check "get --json: exits 0, quiet, no home key" sh -c "test ! -s '$work/bad-getj.err' && jq -e 'has(\"home\")|not' '$work/bad-getj.out'"
  "$lbx" terminate "$bad"
fi

step "the missing-image hint"
# Another region, where nothing named lambox-home exists. Whether the account may look there
# decides the answer, so anything but a not-found error is reported and not counted.
"$lbx" run --home hint --home-fs "$fs" --home-ap "$ap" --home-path /mnt/h/hint --region us-east-1 >"$work/hint.out" 2>"$work/hint.err"
status=$?
if grep -q 'E_NOT_FOUND\|no MicroVM image named' "$work/hint.err"; then
  check "run --home without an image starts lambox-home" grep -q -- '--home without an image starts lambox-home' "$work/hint.err"
  check "the missing image comes with the lbx image ensure command" grep -q 'lbx image ensure image/home --name lambox-home' "$work/hint.err"
  check "run exits non-zero" test "$status" != 0
else
  echo "SKIP  missing-image hint: the account cannot look up images in us-east-1 ($(tail -n 1 "$work/hint.err"))"
  [ -s "$work/hint.out" ] && vms+=("$(head -n 1 "$work/hint.out")")
fi

echo "failures: $failures"
exit "$failures"
