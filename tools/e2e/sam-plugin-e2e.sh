#!/usr/bin/env bash
# lbx in plugin mode, launched by SAM CLI's own plugin host code (sam_plugin_host.py), against a
# real MicroVM. Costs money: one 512 MiB VM for a few minutes.
#
#   tools/e2e/sam-plugin-e2e.sh <sam-cli-checkout> <python-with-sam-deps> <image-name> [lbx-binary]
#
# The project has one MicrovmImage resource, samconfig sets idle_timeout and max_duration for
# `microvm run`, and a stand-in `microvm_images` entry (the proposed context addition) points
# at <image-name>. Checks: run picks the image from the context with no argument, samconfig
# reaches the VM's settings, NDJSON events in json mode, exec's status passes through, SAM
# CLI's SIGTERM stops a running exec in the VM, an error becomes an error event.
set -uo pipefail

sam_cli=${1:?usage: sam-plugin-e2e.sh <sam-cli-checkout> <python> <image-name> [lbx-binary]}
python=${2:?}
image=${3:?}
lbx=$(cd "$(dirname "${4:-target/release/lbx}")" && pwd)/$(basename "${4:-target/release/lbx}")
here=$(cd "$(dirname "$0")" && pwd)
region=${AWS_REGION:-us-west-2}
profile=${AWS_PROFILE:-}
work=$(mktemp -d)
failures=0
id=""

check() {
  local name=$1
  shift
  if "$@"; then echo "PASS  $name"; else echo "FAIL  $name"; failures=$((failures + 1)); fi
}

host() { # sam microvm <args>, the way SAM CLI would run it
  "$python" "$here/sam_plugin_host.py" --sam-cli "$sam_cli" launch --project "$work/app" --lbx "$lbx" \
    --images "$work/images.json" "$@"
}

cleanup() {
  [ -n "${bg:-}" ] && kill "$bg" 2>/dev/null
  if [ -n "$id" ]; then timeout -k 5 120 "$lbx" --region "$region" terminate "$id" >/dev/null 2>&1 || true; fi
  rm -rf "$work"
}
trap cleanup EXIT

# The AWS CLI gets a connect and a read limit per call, and 60 s overall, so a hang ends the call.
awsb() { timeout -k 5 60 aws --cli-connect-timeout 10 --cli-read-timeout 30 "$@"; }

account=$(awsb sts get-caller-identity --query Account --output text)
mkdir -p "$work/app/sandbox"
cat >"$work/app/template.yaml" <<EOF
AWSTemplateFormatVersion: "2010-09-09"
Resources:
  Sandbox:
    Type: AWS::Lambda::MicrovmImage
    Properties:
      Name: $image
EOF
cat >"$work/app/samconfig.toml" <<EOF
version = 0.1
[default.microvm_run.parameters]
idle_timeout = 120
max_duration = 900
EOF
printf 'FROM public.ecr.aws/lambda/microvms:al2023-minimal\nCOPY lambox-init /usr/local/bin/lambox-init\nENTRYPOINT ["/usr/local/bin/lambox-init", "--"]\n' >"$work/app/sandbox/Dockerfile"
cat >"$work/images.json" <<EOF
[{"logical_id": "Sandbox", "resource_type": "AWS::Lambda::MicrovmImage", "name": "$image",
  "physical_id": "$image", "image_arn": "arn:aws:lambda:$region:$account:microvm-image:$image",
  "dockerfile": "$work/app/sandbox/Dockerfile", "egress_network_connectors": [], "hook_port": 9100}]
EOF
profile_args=()
[ -n "$profile" ] && profile_args=(--profile "$profile")

# 1. run with no image argument, json events, SAM CLI's --region and --profile in the context.
SAM_OUTPUT_MODE=json host run --region "$region" "${profile_args[@]}" >"$work/run.out" 2>"$work/run.err"
status=$?
cat "$work/run.err" | sed 's/^/  run: /'
check "run exits 0" test "$status" = 0
id=$(sed -n 's/.*"microvmId":"\([^"]*\)".*/\1/p' "$work/run.out" | head -1)
check "run emits a ready event for the template's image" sh -c "grep -q '\"event\":\"ready\"' '$work/run.out' && grep -q '\"logicalId\":\"Sandbox\"' '$work/run.out'"
[ -n "$id" ] || { echo "no VM id; stopping"; exit 1; }
policy=$(awsb lambda-microvms get-microvm --region "$region" --microvm-identifier "$id" \
  --query '[idlePolicy.maxIdleDurationSeconds, maximumDurationInSeconds]' --output text)
check "samconfig set idle 120 s and max 900 s on the VM" test "$(echo $policy)" = "120 900"

# 2. exec through the host: output and status pass through.
out=$(host exec "$id" -- /bin/sh -c 'echo from-plugin-mode; exit 7' 2>/dev/null)
status=$?
check "exec output passes through" test "$out" = from-plugin-mode
check "exec status passes through (7)" test "$status" = 7

# 3. SAM CLI's SIGTERM: forwarded to lbx, which stops the command in the VM and exits 143.
host exec "$id" -- sleep 300 >/dev/null 2>&1 &
bg=$!
sleep 6
kill -TERM "$bg"
started=$(date +%s)
wait "$bg"
status=$?
bg=""
check "SIGTERM ends lbx exec with 143" test "$status" = 143
check "and within 15 s" test $(($(date +%s) - started)) -le 15
left=$(timeout -k 5 120 "$lbx" --region "$region" exec "$id" -- /bin/sh -c 'for p in /proc/[0-9]*; do tr "\0" " " <$p/cmdline 2>/dev/null; echo; done' | grep -c '^sleep 300')
check "the sleep is no longer running in the VM" test "$left" = 0

# 4. A failure in json mode is an error event on stdout.
SAM_OUTPUT_MODE=json host get microvm-00000000-0000-0000-0000-000000000000 >"$work/err.out" 2>/dev/null
check "a failure is an error event" grep -q '"event":"error"' "$work/err.out"
sed 's/^/  error event: /' "$work/err.out"

host terminate "$id" >/dev/null 2>&1
check "terminate through the host" sh -c "sleep 3; '$lbx' --region '$region' get '$id' | grep -q TERMINAT"
id=""
echo "failures: $failures"
exit "$failures"
