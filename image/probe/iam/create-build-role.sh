#!/usr/bin/env bash
# Creates the build role the probe image needs. Run it yourself with an identity that may
# create IAM roles in the test account. The agent sandbox cannot, on purpose.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
role=lmv-probe-build-role
aws iam create-role --role-name "$role" \
  --assume-role-policy-document "file://$here/build-role-trust.json" \
  --description "Build role for lambox-probe MicroVM images (test only)" \
  --query Role.Arn --output text
aws iam put-role-policy --role-name "$role" --policy-name lmv-probe-build \
  --policy-document "file://$here/build-role-policy.json"
echo "created $role"
