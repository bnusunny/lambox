#!/usr/bin/env bash
# Creates lambox's GitHub token vendor for tools/e2e/git_push_probe.py (test deployment): a Lambda
# function, its own role (CloudWatch Logs, and the test App's secret), and the probe execution
# role's right to invoke it. Needs the secret lambox-probe/github-app ({app_id, slug, client_id,
# private_key}) and create-git-vendor.sh first. Rerun to update the function's code.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
role=lmv-probe-github-vendor-role
fn=lmv-probe-github-vendor
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
(cd "$here/../github-vendor" && zip -q "$tmp/vendor.zip" index.mjs)
if aws lambda get-function --function-name "$fn" >/dev/null 2>&1; then
  aws lambda update-function-code --function-name "$fn" --zip-file "fileb://$tmp/vendor.zip" \
    --query LastModified --output text
  exit 0
fi
arn=$(aws iam create-role --role-name "$role" \
  --assume-role-policy-document "file://$here/git-vendor-trust.json" \
  --description "Role of lambox's GitHub token vendor (test only)" \
  --query Role.Arn --output text)
aws iam attach-role-policy --role-name "$role" \
  --policy-arn arn:aws:iam::aws:policy/service-role/AWSLambdaBasicExecutionRole
aws iam put-role-policy --role-name "$role" --policy-name lmv-probe-github-app-secret \
  --policy-document "file://$here/github-vendor-secret-policy.json"
sleep 10 # a new role takes a moment to be assumable by Lambda
aws lambda create-function --function-name "$fn" --runtime nodejs22.x --architectures arm64 \
  --role "$arn" --handler index.handler --zip-file "fileb://$tmp/vendor.zip" \
  --timeout 15 --environment 'Variables={LAMBOX_GITHUB_APP_SECRET=lambox-probe/github-app}' \
  --description "GitHub token vendor for lambox's credential broker (test deployment)" \
  --query FunctionArn --output text
aws iam put-role-policy --role-name lmv-probe-exec-role --policy-name lmv-probe-git-vendor \
  --policy-document "file://$here/exec-role-git-vendor-policy.json"
echo "created $fn; lmv-probe-exec-role may invoke it"
