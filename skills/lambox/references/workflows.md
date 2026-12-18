# Workflows

Every example uses `--json` where a script reads the result. Replace `NAME`, `ARN` and `BUCKET`. `lbx COMMAND --help` lists every flag.

## An image

A VM starts from an image. The simplest Dockerfile starts from the base image, which already runs `lambox-init`:

```dockerfile
FROM ghcr.io/bnusunny/lambox-base:0
RUN dnf install -y python3 && dnf clean all
```

```sh
lbx image ensure DIR --name NAME --build-role ARN --bucket BUCKET --json
```

`ensure` builds only when no ACTIVE version of NAME was built from the same inputs. `lbx image build` always builds a new version. `--build-role` and `--bucket` also come from `LAMBOX_BUILD_ROLE` and `LAMBOX_IMAGE_BUCKET`. Add `--privileged` when the image needs mounts or fenced sessions (`lbx agent run`, a persistent home). Build roles, buckets and limits: https://lambox.awsguru.dev/docs/guides/images.html.

## Run the tests of a project in a VM

```sh
id=$(lbx run NAME --json | jq -r .microvmId)
trap 'lbx terminate "$id" --json' EXIT
lbx sync . "$id:/workspace" --json
lbx exec "$id" --json -- sh -c 'cd /workspace && make test'
```

`lbx sync` sends only what changed, so run it again after an edit. The `exit` event at the end of the `exec` output holds the test command's status. `--execution-role ARN` gives the VM AWS access; without one it has none.

## A server in the VM

```sh
lbx exec "$id" --json -- sh -c 'nohup python3 -m http.server 8080 >/tmp/srv.log 2>&1 &'
lbx port-forward "$id" 0:8080 --reconnect --json > /tmp/pf.jsonl &
pf=$!
sleep 2; port=$(head -n1 /tmp/pf.jsonl | jq -r .port)    # first line: {"event":"listening","port":N,...}
curl "http://127.0.0.1:$port/"
kill "$pf"
```

Read `port` from the first line, and kill the background `port-forward` when done.

## Suspend and resume

```sh
lbx suspend "$id" --wait --json
lbx resume "$id" --wait --json
```

A suspended VM is kept for `--suspended-for` seconds (default 300) and then ends. Check with `lbx get "$id" --json`.

## A persistent home

```sh
lbx run --home crew-1 --home-fs fs-0123 --home-ap fsap-0456 --home-path /home/crew --json
lbx suspend "$id" --flush --json
lbx terminate "$id" --flush --json
```

Needs an S3 Files file system and access point the user created, an execution role that may use them, and the image `lambox-home` (or your own image with the same tools). Read the last line of the `--json` output. Everything else (layouts, the execution role, limits, what a flush costs) is in https://lambox.awsguru.dev/docs/guides/persistent-home.html. Read it before using `--home`.

## SSH and editors

```sh
lbx ssh "$id"                       # an interactive shell
lbx ssh "$id" --config              # a Host block for ~/.ssh/config, for ssh, scp and VS Code Remote-SSH
lbx ssh "$id" --revoke              # remove that key
```

## A coding agent on a task

`lbx agent run IMAGE --repo OWNER/NAME --git-vendor FUNCTION --execution-role ARN --session-role ARN --task "..."` runs Claude, Codex or Kiro in a fenced session and saves or pushes its changes. It needs an image built with `--privileged`. See https://lambox.awsguru.dev/docs/guides/agents.html before using it: it uses a GitHub App and IAM roles the user must provide.

## Clean up

```sh
lbx list --json                     # anything still running?
lbx terminate ID --json
lbx image delete NAME               # asks first; --yes skips the question
```
