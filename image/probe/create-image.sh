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
bucket=${LMV_PROBE_BUCKET:-lmv-probe-$account-$region}
role=arn:aws:iam::$account:role/lmv-probe-build-role
name=${2:-lmv-probe-$arch}
input=$(mktemp)
trap 'rm -f "$input"' EXIT
cat >"$input" <<JSON
{
  "name": "$name",
  "baseImageArn": "arn:aws:lambda:$region:aws:microvm-image:al2023-1",
  "buildRoleArn": "$role",
  "codeArtifact": { "uri": "s3://$bucket/probe/probe-$arch.zip" },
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
  "tags": { "project": "lmv-probe" }
}
JSON
aws lambda-microvms create-microvm-image --region "$region" --cli-input-json "file://$input"
echo "waiting for the build of $name ..."
while :; do
  state=$(aws lambda-microvms get-microvm-image --region "$region" --image-identifier "$name" --query state --output text)
  echo "  state: $state"
  case "$state" in
    CREATING|UPDATING) sleep 15 ;;
    *) break ;;
  esac
done
aws lambda-microvms get-microvm-image --region "$region" --image-identifier "$name" --output json
echo "build logs: /aws/lambda-microvms/$name"
