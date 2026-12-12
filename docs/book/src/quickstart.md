# Quickstart

This page takes you from nothing to a running MicroVM: build an image that runs `lmv-init`, start a VM from it, use it, and end it. It takes about five minutes, most of it the image build.

You need [lmv installed](install.md), the AWS CLI, and credentials for an account and Region where Lambda MicroVMs is available. The commands use `us-west-2`.

## 1. A build role and a bucket

The platform builds images from a zip of the build context in S3, using a role you give it. Create both once per account:

```sh
aws s3 mb s3://my-lmv-artifacts-123456789012 --region us-west-2

aws iam create-role --role-name lmv-build-role --assume-role-policy-document '{
  "Version": "2012-10-17",
  "Statement": [{"Effect": "Allow", "Principal": {"Service": "lambda.amazonaws.com"}, "Action": "sts:AssumeRole"}]
}'

aws iam put-role-policy --role-name lmv-build-role --policy-name lmv-build --policy-document '{
  "Version": "2012-10-17",
  "Statement": [
    {"Effect": "Allow", "Action": "s3:GetObject",
     "Resource": "arn:aws:s3:::my-lmv-artifacts-123456789012/lmv-images/*"},
    {"Effect": "Allow", "Action": ["logs:CreateLogGroup", "logs:CreateLogStream", "logs:PutLogEvents"],
     "Resource": "arn:aws:logs:us-west-2:123456789012:log-group:/aws/lambda-microvms/*"}
  ]
}'
```

`lmv image build` uploads under `lmv-images/` by default (`--prefix`), so the role only needs to read that prefix.

## 2. An image

Start from the [base image](guides/base-image.md), which already has `lmv-init` as its entrypoint:

```sh
mkdir hello && cd hello
cat > Dockerfile <<'EOF'
FROM ghcr.io/bnusunny/lmv-base:0
RUN dnf install -y python3 && dnf clean all
EOF
```

Build it. `--no-lmv-init` tells lmv the Dockerfile already has the daemon:

```sh
export LMV_BUILD_ROLE=arn:aws:iam::123456789012:role/lmv-build-role
export LMV_IMAGE_BUCKET=my-lmv-artifacts-123456789012
lmv image build . --name hello --no-lmv-init --region us-west-2
```

lmv prints a warning that the Dockerfile does not mention `lmv-init`; with the base image you can ignore it. The build takes about two minutes and ends with `built hello version 1.0`.

## 3. A VM

```sh
export AWS_REGION=us-west-2
id=$(lmv run hello)                         # waits until lmv-init is ready
lmv exec "$id" -- python3 -c 'print(6 * 7)'
echo 'print("from my laptop")' > hi.py
lmv cp hi.py "$id:/tmp/hi.py"
lmv exec "$id" -- python3 /tmp/hi.py
lmv ssh "$id"                               # exit the shell to come back
```

The VM suspends after 15 minutes without traffic (`--idle-timeout`) and resumes on the next request. It ends after an hour at most (`--max-duration`).

## 4. Clean up

```sh
lmv terminate "$id"
lmv image delete hello      # asks first; --yes skips the question
```

## Next

- [Working with MicroVMs](guides/microvms.md): every command for running VMs.
- [Images](guides/images.md): your own Dockerfiles, versions and build logs.
- [Coding agents](guides/agents.md): Claude Code, Codex or Kiro on a task in a fenced VM.
