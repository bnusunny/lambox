#!/usr/bin/env bash
# Creates lmv-ci-e2e, the role .github/workflows/e2e.yml assumes through GitHub's OIDC provider.
# Run it yourself with an identity that may create IAM roles in the test account. The agent
# sandbox cannot, on purpose.
#
# Only jobs in the repository's aws-e2e environment can assume it (the trust policy matches
# the token's sub claim, which names the owner and repository by their immutable ids:
# gh api repos/bnusunny/lambox/actions/oidc/customization/sub), and that environment
# deploys from protected branches only, so a
# pull request from a fork never gets these credentials. The permissions cover the test
# images (lmv-ci-*, lmv-image-probe*), VMs started from them, passing the probe build role,
# reading and writing the build-context prefix in the probe bucket (and listing the bucket,
# without which S3 answers a missing context's HeadObject with 403 instead of 404), and
# reading build logs.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
role=lmv-ci-e2e
aws iam create-role --role-name "$role" \
  --assume-role-policy-document "file://$here/ci-e2e-trust.json" \
  --max-session-duration 3600 \
  --description "GitHub Actions end-to-end tests for bnusunny/lambox (test only)" \
  --query Role.Arn --output text
aws iam put-role-policy --role-name "$role" --policy-name lmv-ci-e2e \
  --policy-document "file://$here/ci-e2e-policy.json"
echo "created $role"
