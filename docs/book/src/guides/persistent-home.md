# A persistent home

`lbx run --home` makes one directory of a MicroVM survive suspend, termination and relaunch by keeping it in an [Amazon S3 Files](https://docs.aws.amazon.com/AmazonS3/latest/userguide/s3-files.html) file system. The VM works on local disk; the file system holds generations of that directory and a new VM restores the newest one.

```sh
lbx run --home crew-1 --home-fs fs-0123 --home-ap fsap-0456 --home-path /home/crew
lbx get "$id"                  # a running VM's home is listed under the VM
lbx suspend "$id" --flush      # write a generation now, then suspend
lbx terminate "$id" --flush    # the same before terminating
```

`--home NAME` names the home on the file system (`homes/NAME/`) and needs `--home-fs` and `--home-path`. It sets the home up once the VM is ready, before anything else runs, so it cannot be combined with `--no-wait`. Only the options you type are sent, so the same home put by `lbx` and by an SDK is the same home. The same home with different settings fails with `E_HOME_CONFLICT`. If the setup fails the VM stays running. `lbx` prints its id on stdout before the setup starts, so a script can find it. With `--json` that is a `{"event":"started","microvmId":...}` line; the `ready` line, with the `home` object, follows when the setup is done. A script that reads one line must read the last. A flush also runs every 5 minutes when something changed, before suspend and at terminate; `--flush` writes one even when nothing changed, and stops `suspend` or `terminate` when it fails.

## The image

Without an image, `lbx run --home` starts the image named `lambox-home`, built from [`image/home/Dockerfile`](https://github.com/bnusunny/lambox/blob/main/image/home/Dockerfile). It is `lambox-base` with `amazon-efs-utils` (`mount.s3files`), `nfs-utils`, `stunnel`, `util-linux` (`setpriv`), `tar`, `zstd` and a few inspection tools. Each release also publishes it as `ghcr.io/bnusunny/lambox-home`, with the same tags as `lambox-base`. `lbx run --home` does not use that image by itself: it looks for the image named `lambox-home` in your account, which you build once per account and region:

```sh
lbx image ensure image/home --name lambox-home --privileged \
  --build-role "$LAMBOX_BUILD_ROLE" --bucket "$LAMBOX_IMAGE_BUCKET"
```

If the image does not exist, `lbx run` fails with `E_NOT_FOUND` and prints the `lbx image ensure` command above. The image takes `lambox-init` from `lambox-base`, so rebuild it after a new `lambox-base` is published: an image built from an older one has a daemon without the `/v1/home` routes, and the setup fails.

Name another image to use your own, which must have the same tools: `lbx run my-image --home ...`. A template's own images (plugin mode) are used as they always were. The daemon reports the `home` feature whatever the image has, so a missing tool shows up as a failed setup, not in `lbx health`.

## What the VM needs

- An image built with `lbx image build --privileged` (mounting needs `additionalOsCapabilities: ["ALL"]`), `amazon-efs-utils` 4.0.0 or later with `mount.s3files`, GNU `tar`, and `zstd` (`gzip` is the fallback). `setpriv` from util-linux is used for overlays when present; without it `lambox-init` drops the capability itself.
- An execution role with `s3files:ClientMount` and `s3files:ClientWrite` (and the matching `s3files-endpoint:` actions) on the access point, and `s3:GetObject`, `s3:GetObjectVersion`, `s3:ListBucket` on the bucket. Outbound HTTPS to the file system's S3 Files endpoint is enough; no VPC is needed.
- A file system and access point you created. The access point's POSIX user owns every file on the mount, so use the uid your programs run as.

## Two layouts

| `--home-mode` | What `--home-path` is | A flush writes | A restore |
|---|---|---|---|
| `tar` | a plain local directory | the whole directory, one `tar.zst` | unpacks it |
| `overlay` | an overlay: its base (the lower) is on the file system, its changes (the upper) are on local disk | the upper only | unpacks the upper, mounts the overlay |
| `auto` (default) | `overlay` from `--home-auto-threshold` bytes (default 2 GiB), else `tar` | | |

Measured on one run each, 51,000 files: restoring a 1 GB home took 7.2 s as tar and 4.9 s as overlay; a 5 GB home 49 s and 10.8 s. Flushing took 7.8 s and 71 s as tar, and 0.3 s as overlay after a day of changes at either size. The price of an overlay is that a lower file is read from the file system the first time it is touched: about 0.6 ms a file when many are read at once, 8 to 10 ms one at a time. Reading all 50,000 small files cold took 31 to 34 s, against 3 s on local disk. Small homes, and homes whose work touches every file, do better as `tar`.

How a new home gets its base: with `overlay`, everything that is in `--home-path` when the home is set up is copied to the file system once, with 16 writers (51,000 files took 82 s at 1 GB and 120 s at 5 GB), and the overlay is then mounted over `--home-path`. Put the base in place first (in the image, or with `lbx cp`). The originals stay on local disk, hidden under the mount.

A home keeps its layout. A tar home that grew becomes an overlay when you pass `--home-mode overlay`, or with `auto` when its last generation was at least the threshold. An overlay is not turned back into a tar home.

## What is on the file system

```
homes/<home-id>/gen/<ms>/{home.tar.zst|upper.tar.zst, manifest.json}
homes/<home-id>/lower/<id>/...      (overlay) and <id>.json
```

A generation exists once its `manifest.json` is there; it is written after the archive. The setup restores the newest generation whose archive has the manifest's size and SHA-256 (`skipped_generations` counts the ones that did not), and an unverified archive is never unpacked. When a home has generations but none verifies, the setup fails with `E_HOME_FAILED` instead of starting empty. After each flush, the generations older than the `--home-keep` newest ones that verify are removed; with fewer good ones than that, none is. A flush where `tar` reports a file that changed while it was read still succeeds, and the warning goes to the daemon's log. Overlay lowers are never removed.

## Things to know

- **Overlays are mounted without `CAP_DAC_READ_SEARCH`.** With it, every first write to a file in the lower fails with `EIO` on S3 Files. `lambox-init` drops it for the mounting process, checks that it is gone and refuses to mount otherwise. Programs you run are not affected.
- **Overlays use `metacopy=on`.** Changing the owner, mode or times of a big file in the base does not copy the file into the upper: the change takes milliseconds and the flush stays small. The flush stores such a file as a hole (`tar --sparse`), and every mount of that upper, including a restore, uses the option. Only changes to owner, mode and times avoid the copy: anything that opens the file for writing copies all of it, and so does GNU `touch` without `-c`. Do not change the base under an overlay. A `git status` after changing the metadata of many files can be slower (3.3 s against 0.25 s in one measurement).
- Files you write are flushed on a schedule, not as you write them. A VM that ends between flushes loses up to `--home-flush-interval` seconds.
- Anything written to the file system by another route while an overlay uses it as its lower may be invisible or fail with `ESTALE`. Do not write under `homes/<home-id>/lower/`.
- The VM can mount any access point its role allows. Keep one role per tenant, or a file system policy that pins the role to one access point.
- Hard links are not supported on the file system. The copy of the base stores each name as its own file.
- S3 Files bills 32 KiB minimum per write and requires bucket versioning: add a lifecycle rule that expires noncurrent versions, or pruned generations stay billed.

The design, with the probe numbers, is in [`S3-FILES.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/S3-FILES.md).
