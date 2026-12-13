#!/usr/bin/env bash
# Create the probe MicroVM image from the zip already uploaded to the artifact bucket, then
# wait for the build. Usage: create-image.sh <arm64|x86_64> [image-name]
# Needs the build role (iam/create-build-role.sh) and credentials for the test account.
set -euo pipefail
arch=${1:?usage: create-image.sh <arm64|x86_64> [image-name]}
case "$arch" in
  arm64) cpu=ARM_64 ;;
  x86_64) cpu=X86_64 ;;
  *) echo "unknown architecture: $arch" >&2; exit 2 ;;
esac
region=${AWS_REGION:-us-west-2}
account=$(aws sts get-caller-identity --query Account --output text)
bucket=${LAMBOX_PROBE_BUCKET:-lambox-probe-$account-$region}
role=arn:aws:iam::$account:role/lmv-probe-build-role
name=${2:-lambox-probe-$arch}
# The zip in the bucket. Variants are made by build-variants.sh, for example
# LAMBOX_PROBE_ZIP=copyfrom-arm64.zip
zip=${LAMBOX_PROBE_ZIP:-probe-$arch.zip}
# Environment variables baked into the image, as a JSON object. For example the open-bind
# variant of T23: LAMBOX_PROBE_IMAGE_ENV='{"LAMBOX_PROBE_BIND":"0.0.0.0"}'
image_env=${LAMBOX_PROBE_IMAGE_ENV:-"{}"}
# additionalOsCapabilities, as a JSON list; left out when unset. Privileged mode:
# LAMBOX_PROBE_CAPS='["ALL"]'
caps_field=""
[ -n "${LAMBOX_PROBE_CAPS:-}" ] && caps_field="\"additionalOsCapabilities\": $LAMBOX_PROBE_CAPS,"
# GetMicrovmImage takes the image ARN, not the name (measured 2026-12-09).
image_arn=arn:aws:lambda:$region:$account:microvm-image:$name
input=$(mktemp)
trap 'rm -f "$input"' EXIT
cat >"$input" <<JSON
{
  "name": "$name",
  "baseImageArn": "arn:aws:lambda:$region:aws:microvm-image:al2023-1",
  "buildRoleArn": "$role",
  "codeArtifact": { "uri": "s3://$bucket/probe/$zip" },
  "cpuConfigurations": [{ "architecture": "$cpu" }],
  "resources": [{ "minimumMemoryInMiB": 512 }],
  "hooks": {
    "port": 9100,
    "microvmHooks": {
      "run": "ENABLED", "runTimeoutInSeconds": 60,
      "resume": "ENABLED", "resumeTimeoutInSeconds": 60,
      "suspend": "ENABLED", "suspendTimeoutInSeconds": 60,
      "terminate": "ENABLED", "terminateTimeoutInSeconds": 60
    },
    "microvmImageHooks": {
      "ready": "ENABLED", "readyTimeoutInSeconds": 300,
      "validate": "ENABLED", "validateTimeoutInSeconds": 300
    }
  },
  "tags": { "project": "lambox-probe" },
  $caps_field
  "environmentVariables": $image_env
}
JSON
aws lambda-microvms create-microvm-image --region "$region" --cli-input-json "file://$input"
echo "waiting for the build of $name ..."
while :; do
  state=$(aws lambda-microvms get-microvm-image --region "$region" --image-identifier "$image_arn" --query state --output text)
  echo "  state: $state"
  case "$state" in
    CREATING|UPDATING) sleep 15 ;;
    *) break ;;
  esac
done
aws lambda-microvms get-microvm-image --region "$region" --image-identifier "$image_arn" --output json
echo "build logs: /aws/lambda-microvms/$name"
