# A persistent home

`lbx home` makes one directory of a MicroVM survive suspend, termination and relaunch by keeping it in an [Amazon S3 Files](https://docs.aws.amazon.com/AmazonS3/latest/userguide/s3-files.html) file system. The VM works on local disk; the file system holds generations of that directory and a new VM restores the newest one.

```sh
lbx home up "$id" --fs fs-0123 --ap fsap-0456 --home-id crew-1 --path /home/crew
lbx home status "$id"
lbx home flush "$id"          # write a generation now
```

`up` is safe to repeat with the same arguments; different arguments for a VM that has a home fail with `E_HOME_CONFLICT`. Run it from the VM's first request on, before anything works in the directory. A flush also runs every 5 minutes when something changed, before suspend and at terminate.

## What the VM needs

- An image built with `lbx image build --privileged` (mounting needs `additionalOsCapabilities: ["ALL"]`), `amazon-efs-utils` 4.0.0 or later with `mount.s3files`, GNU `tar`, and `zstd` (`gzip` is the fallback). `setpriv` from util-linux is used for overlays when present; without it `lambox-init` drops the capability itself.
- An execution role with `s3files:ClientMount` and `s3files:ClientWrite` (and the matching `s3files-endpoint:` actions) on the access point, and `s3:GetObject`, `s3:GetObjectVersion`, `s3:ListBucket` on the bucket. Outbound HTTPS to the file system's S3 Files endpoint is enough; no VPC is needed.
- A file system and access point you created. The access point's POSIX user owns every file on the mount, so use the uid your programs run as.

## Two layouts

| `--mode` | What `--path` is | A flush writes | A restore |
|---|---|---|---|
| `tar` | a plain local directory | the whole directory, one `tar.zst` | unpacks it |
| `overlay` | an overlay: its base (the lower) is on the file system, its changes (the upper) are on local disk | the upper only | unpacks the upper, mounts the overlay |
| `auto` (default) | `overlay` from `--auto-threshold` bytes (default 2 GiB), else `tar` | | |

Measured on one run each, 51,000 files: restoring a 1 GB home took 7.2 s as tar and 4.9 s as overlay; a 5 GB home 49 s and 10.8 s. Flushing took 7.8 s and 71 s as tar, and 0.3 s as overlay after a day of changes at either size. The price of an overlay is that a lower file is read from the file system the first time it is touched: about 0.6 ms a file when many are read at once, 8 to 10 ms one at a time. Reading all 50,000 small files cold took 31 to 34 s, against 3 s on local disk. Small homes, and homes whose work touches every file, do better as `tar`.

How a new home gets its base: with `overlay`, everything that is in `--path` when `up` runs is copied to the file system once, with 16 writers (51,000 files took 82 s at 1 GB and 120 s at 5 GB), and the overlay is then mounted over `--path`. Put the base in place first (in the image, or with `lbx cp`). The originals stay on local disk, hidden under the mount.

A home keeps its layout. A tar home that grew becomes an overlay when you pass `--mode overlay`, or with `auto` when its last generation was at least the threshold. An overlay is not turned back into a tar home.

## What is on the file system

```
homes/<home-id>/gen/<ms>/{home.tar.zst|upper.tar.zst, manifest.json}
homes/<home-id>/lower/<id>/...      (overlay) and <id>.json
```

A generation exists once its `manifest.json` is there; it is written after the archive. `up` restores the newest generation whose archive has the manifest's size and SHA-256 (`skipped_generations` counts the ones that did not), and an unverified archive is never unpacked. `--keep` generations stay.

## Things to know

- **Overlays are mounted without `CAP_DAC_READ_SEARCH`.** With it, every first write to a file in the lower fails with `EIO` on S3 Files. `lambox-init` drops it for the mounting process, checks that it is gone and refuses to mount otherwise. Programs you run are not affected.
- Files you write are flushed on a schedule, not as you write them. A VM that ends between flushes loses up to `--flush-interval` seconds.
- Anything written to the file system by another route while an overlay uses it as its lower may be invisible or fail with `ESTALE`. Do not write under `homes/<home-id>/lower/`.
- The VM can mount any access point its role allows. Keep one role per tenant, or a file system policy that pins the role to one access point.
- Hard links are not supported on the file system. The copy of the base stores each name as its own file.
- S3 Files bills 32 KiB minimum per write and requires bucket versioning: add a lifecycle rule that expires noncurrent versions, or pruned generations stay billed.

The design, with the probe numbers, is in [`S3-FILES.md`](https://github.com/bnusunny/lambox/blob/main/docs/design/S3-FILES.md).
