#!/usr/bin/env bash
# The daemon's peer check in a real VM: a probe running as nobody inside the guest calls the
# daemon (expect 403 E_FORBIDDEN_PEER), and the root app makes the same call (expect 200).
# Prints what each probe recorded. Usage: peer-check.sh <microvm-id> [lbx-binary]
set -uo pipefail
id=${1:?usage: peer-check.sh <microvm-id> [lbx-binary]}
lbx=${2:-target/release/lbx}
work=$(mktemp -d)
pids=()
cleanup() {
  for p in "${pids[@]}"; do kill "$p" 2>/dev/null; done
  rm -rf "$work"
}
trap cleanup EXIT

"$lbx" exec "$id" --user nobody -- /usr/local/bin/lambox-probe --port 9200 >"$work/nobody-probe.out" 2>&1 &
pids+=($!)
"$lbx" port-forward "$id" 0:9200 2>"$work/pf-nobody.err" &
pids+=($!)
"$lbx" port-forward "$id" 0:9101 2>"$work/pf-root.err" &
pids+=($!)
for _ in $(seq 1 50); do
  grep -q Forwarding "$work/pf-nobody.err" && grep -q Forwarding "$work/pf-root.err" && break
  sleep 0.2
done
nobody=$(sed -n 's/^Forwarding \([0-9.:]*\) .*/\1/p' "$work/pf-nobody.err")
root=$(sed -n 's/^Forwarding \([0-9.:]*\) .*/\1/p' "$work/pf-root.err")
for _ in $(seq 1 40); do
  curl -s --max-time 5 "http://$nobody/healthz" | grep -q ok && break
  sleep 0.5
done
echo "nobody probe health: $(curl -s --max-time 5 "http://$nobody/healthz")"
echo "nobody probe uid: $(curl -s --max-time 5 "http://$nobody/_probe/state" | grep -o '"uid":[0-9]*' | head -1)"
selfcall='/_probe/selfcall?port=9100&path=/v1/ping&count=1&every_ms=10'
echo "selfcall as nobody: $(curl -s -o /dev/null -w '%{http_code}' --max-time 20 -X POST "http://$nobody$selfcall")"
echo "selfcall as root: $(curl -s -o /dev/null -w '%{http_code}' --max-time 20 -X POST "http://$root$selfcall")"
sleep 1.5
echo "== nobody probe recorded"
curl -s --max-time 20 "http://$nobody/_probe/seen?since=0" | python3 -c 'import json,sys; [print(e["kind"], e["note"], e["body"][:200]) for e in json.load(sys.stdin)["events"] if e["kind"].startswith("selfcall")]'
echo "== root app recorded"
curl -s --max-time 20 "http://$root/_probe/seen?since=0" | python3 -c 'import json,sys; [print(e["kind"], e["note"], e["body"][:200]) for e in json.load(sys.stdin)["events"] if e["kind"].startswith("selfcall")]'
echo "== nobody probe output"
head -5 "$work/nobody-probe.out"
