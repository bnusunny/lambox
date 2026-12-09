#!/usr/bin/env bash
# Run one probe MicroVM and print its id and endpoint. Usage: run-vm.sh [image-name]
# The VM ends by itself after 30 minutes. Terminate it sooner with:
#   aws lambda-microvms terminate-microvm --microvm-identifier <id>
set -euo pipefail
region=${AWS_REGION:-us-west-2}
image=${1:-lmv-probe-arm64}
# RunMicrovm takes the image ARN, not the name (measured 2026-12-09).
case "$image" in
  arn:*) ;;
  *) image=arn:aws:lambda:$region:$(aws sts get-caller-identity --query Account --output text):microvm-image:$image ;;
esac
http_ingress=arn:aws:lambda:$region:aws:network-connector:aws-network-connector:HTTP_INGRESS
out=$(aws lambda-microvms run-microvm --region "$region" --image-identifier "$image" \
  --ingress-network-connectors "$http_ingress" \
  --idle-policy '{"autoResumeEnabled":true,"maxIdleDurationSeconds":900,"suspendedDurationSeconds":300}' \
  --maximum-duration-in-seconds 1800 --output json)
id=$(printf '%s' "$out" | grep -o '"microvmId": *"[^"]*"' | head -1 | cut -d'"' -f4)
echo "$out"
while :; do
  state=$(aws lambda-microvms get-microvm --region "$region" --microvm-identifier "$id" --query state --output text)
  echo "  state: $state"
  case "$state" in PENDING) sleep 3 ;; *) break ;; esac
done
echo "microvm: $id"
