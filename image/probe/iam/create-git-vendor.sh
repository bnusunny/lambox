#!/usr/bin/env bash
# Creates the stub git token vendor for tools/e2e/git_probe.py (test only): a Lambda function,
# its own role (CloudWatch Logs only), and the probe execution role's right to invoke it.
# Run it with an identity that may create IAM roles and Lambda functions in the test account.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
role=lmv-probe-git-vendor-role
fn=lmv-probe-git-vendor
arn=$(aws iam create-role --role-name "$role" \
  --assume-role-policy-document "file://$here/git-vendor-trust.json" \
  --description "Role of lambox's stub git token vendor (test only)" \
  --query Role.Arn --output text)
aws iam attach-role-policy --role-name "$role" \
  --policy-arn arn:aws:iam::aws:policy/service-role/AWSLambdaBasicExecutionRole
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
(cd "$here/../git-vendor" && zip -q "$tmp/vendor.zip" handler.py)
sleep 10 # a new role takes a moment to be assumable by Lambda
aws lambda create-function --function-name "$fn" --runtime python3.13 --architectures arm64 \
  --role "$arn" --handler handler.handler --zip-file "fileb://$tmp/vendor.zip" \
  --timeout 10 --environment 'Variables={LAMBOX_STUB_TTL=420}' \
  --description "Stub git token vendor for lambox's credential broker probe (test only)" \
  --query FunctionArn --output text
aws iam put-role-policy --role-name lmv-probe-exec-role --policy-name lmv-probe-git-vendor \
  --policy-document "file://$here/exec-role-git-vendor-policy.json"
echo "created $fn; lmv-probe-exec-role may invoke it"
