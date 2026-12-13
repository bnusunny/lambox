#!/usr/bin/env bash
# Creates the session role for the credential-broker probe (tools/e2e/broker_probe.py) and lets
# the probe execution role assume it. Run it with an identity that may create IAM roles in the
# test account. Needs create-exec-role.sh first.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
role=lmv-probe-session-role
aws iam create-role --role-name "$role" \
  --assume-role-policy-document "file://$here/session-role-trust.json" \
  --description "Session role for lambox-init's credential broker probe (test only)" \
  --query Role.Arn --output text
aws iam put-role-policy --role-name "$role" --policy-name lmv-probe-session \
  --policy-document "file://$here/session-role-policy.json"
aws iam put-role-policy --role-name lmv-probe-exec-role --policy-name lmv-probe-assume-session \
  --policy-document "file://$here/exec-role-assume-policy.json"
echo "created $role; lmv-probe-exec-role may assume it"
