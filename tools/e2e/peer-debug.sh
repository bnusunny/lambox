#!/usr/bin/env bash
# Why was a nobody process served? Keep the nobody probe calling the daemon in a loop and
# list the daemon-port connections (with socket uid and holder) while they are open.
# Usage: peer-debug.sh <microvm-id> [lbx-binary]; expects peer-check.sh's setup to be absent.
set -uo pipefail
id=${1:?}
lbx=${2:-target/release/lbx}
work=$(mktemp -d)
pids=()
cleanup() {
  for p in "${pids[@]}"; do kill "$p" 2>/dev/null; done
  rm -rf "$work"
}
trap cleanup EXIT
"$lbx" exec "$id" --user nobody -- /usr/local/bin/lambox-probe --port 9201 >/dev/null 2>&1 &
pids+=($!)
"$lbx" port-forward "$id" 0:9201 2>"$work/pf.err" &
pids+=($!)
for _ in $(seq 1 50); do grep -q Forwarding "$work/pf.err" && break; sleep 0.2; done
addr=$(sed -n 's/^Forwarding \([0-9.:]*\) .*/\1/p' "$work/pf.err")
for _ in $(seq 1 40); do curl -s --max-time 5 "http://$addr/healthz" | grep -q ok && break; sleep 0.5; done
echo "== who runs the probe on 9201"
"$lbx" exec "$id" -- /bin/sh -c 'for p in /proc/[0-9]*; do c=$(cat $p/cmdline 2>/dev/null | tr "\0" " "); case "$c" in *9201*) echo "pid ${p#/proc/} $(grep -E "^(Uid|Gid):" $p/status | tr "\n" " ") $c";; esac; done'
curl -s -o /dev/null --max-time 10 -X POST "http://$addr/_probe/selfcall?port=9100&path=/v1/ping&count=400&every_ms=5"
echo "== daemon-port connections while nobody calls"
for _ in 1 2 3; do
  "$lbx" exec "$id" -- /bin/sh /tmp/peer-sockets.sh 2>/dev/null | grep -v " 0A \| 06 " | head -8
  echo "--"
done
