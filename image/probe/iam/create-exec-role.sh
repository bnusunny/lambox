#!/usr/bin/env bash
# Creates the execution role for the metadata-fence probes: the role a MicroVM runs as. Run it
# yourself with an identity that may create IAM roles in the test account. The agent sandbox
# cannot, on purpose.
#
# The role can only write runtime logs. The probe reads the credentials the platform puts in the
# metadata service, calls sts:GetCallerIdentity (which needs no permission) to see the role
# session name, and checks that logs still reach CloudWatch with a fence on.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
role=lmv-probe-exec-role
aws iam create-role --role-name "$role" \
  --assume-role-policy-document "file://$here/exec-role-trust.json" \
  --description "Execution role for lambox-probe MicroVMs (test only)" \
  --query Role.Arn --output text
aws iam put-role-policy --role-name "$role" --policy-name lmv-probe-exec \
  --policy-document "file://$here/exec-role-policy.json"
echo "created $role"
