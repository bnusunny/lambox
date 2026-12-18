# End-to-end tests for the persistent home

What `.github/workflows/e2e.yml` needs to run the `home` job, and what the job covers. The feature is in [`S3-FILES.md`](S3-FILES.md) and [the guide](../book/src/guides/persistent-home.md).

## What the job needs

| Needed | Where it comes from | In the test account (048972532408, us-west-2) |
|---|---|---|
| An S3 Files file system | repository variable `LAMBOX_E2E_HOME_FS` | `fs-05ff16ec41c217b57` exists (the probes' file system) |
| An access point on it | repository variable `LAMBOX_E2E_HOME_AP` | `fsap-010339f68fcc47f71` exists (root `/home-a`, uid and gid 1000) |
| An execution role that may mount it | repository variable `LAMBOX_E2E_HOME_ROLE_ARN` | `arn:aws:iam::048972532408:role/s3files-probe-exec-role` exists (`s3files:CreateMountSession`, `ClientMount`, `ClientWrite`, S3 read on `s3files-probe-048972532408-us-west-2`; trusts `lambda.amazonaws.com`) |
| `iam:PassRole` on that role for the CI role `lmv-ci-e2e` | `image/probe/iam/ci-e2e-home-policy.json` | **missing**: the CI role's policy passes only the build role |
| An image with `mount.s3files`, `setpriv`, `tar`, `zstd` and this commit's `lambox-init` | built by the job from `image/probe/variants/home`, named `lmv-ci-e2e-home` | built each run; the name is inside the `lmv-ci-*` the CI role already covers |

The variables are not set yet, so the job prints a notice and the home steps are skipped. Nothing else in the workflow changes.

## Setting it up

The agent sandbox cannot write IAM, so these are for the repository owner. First the policy, as a second inline policy so the first one stays as it is:

```sh
aws iam put-role-policy --role-name lmv-ci-e2e --policy-name lmv-ci-e2e-home \
  --policy-document file:///ABSOLUTE/PATH/TO/lambox/image/probe/iam/ci-e2e-home-policy.json
```

Then the variables:

```sh
gh variable set LAMBOX_E2E_HOME_FS --repo bnusunny/lambox --body fs-05ff16ec41c217b57
gh variable set LAMBOX_E2E_HOME_AP --repo bnusunny/lambox --body fsap-010339f68fcc47f71
gh variable set LAMBOX_E2E_HOME_ROLE_ARN --repo bnusunny/lambox --body arn:aws:iam::048972532408:role/s3files-probe-exec-role
```

If the file system should be the tests' own, create another one with an access point (uid and gid 1000, a root directory of its own) and a role like `s3files-probe-exec-role`, and set the variables to those. S3 Files needs bucket versioning on the file system's bucket.

## What stays behind

Each run writes homes named `e2e-<run id>-<attempt>-...` on the file system: generations and, for the overlay, a lower. Nothing deletes them, and S3 Files keeps noncurrent versions. Expire `home-a/homes/e2e-*` with a lifecycle rule on the bucket, or delete the prefix by hand.

## What is covered

`tools/e2e/home-e2e.sh` (CLI, four VMs one after another):

- tar home: `run --home --home-mode tar`, files written, `terminate --flush` prints a generation, a new VM restores it, and the listing (hash, size, mode, symlink targets) is equal;
- overlay: the same home with `--home-mode overlay` becomes an overlay with that generation restored; `get --json` shows `mode: overlay` and `cap_dropped: true`; chmod, append, rename of a file and of a directory, an in-place write to a 4 MiB lower file, delete and create, all without `EIO`; `suspend --flush`, `resume`, the same files; `terminate --flush`;
- auto mode on a new empty path picks tar;
- a bad access point: `run --json` exits non-zero, stdout is the `started` event with the VM id and nothing else, stderr says the home was not set up and names the VM, the VM is still running, and the test ends it;
- `get` and `get --json` on that VM, which has no home: exit 0, nothing on stderr, no `home`;
- the hint when `lambox-home` does not exist (in us-east-1; reported as SKIP when the account may not look there).

`tools/e2e/python_sdk_home_e2e.py` (two VMs): `home_get` before a setup is `E_FS_NOT_FOUND`, `home_put` (the same call returns the same home, another path is `E_HOME_CONFLICT`), `home_flush`, `home_get`'s `last_flush`, and a new VM restoring the generation with the same bytes and mode.

Not covered: the overlay generation restored on a new VM, auto mode on a populated small tree and `--home-auto-threshold`, SIGTERM during setup, retries on 409, 502 and 503, a flush over 20 s, `--home-exclude`, `--home-keep` and the flush interval, x86_64, and the Node and Rust SDKs.
