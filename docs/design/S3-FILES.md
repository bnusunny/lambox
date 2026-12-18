# A persistent home on S3 Files

Status: phase 1 built. The wire contract is `PUT /v1/home`, `GET /v1/home` and `POST /v1/home/flush` (feature `home`). The user guide is `docs/book/src/guides/persistent-home.md`. Numbers are from live probes of 2026-12-17 on a Lambda MicroVM (4 vCPU, 8 GiB, `aarch64`, kernel 6.1.189 microvm), file system in `us-west-2`, one run each.

## What it does

`lbx run --home` mounts an S3 Files file system and makes one directory of the VM persistent. State survives suspend (the VM freezes, nothing is lost), termination and relaunch (a new VM mounts the same home and restores it). Everything under `<mount>/homes/<home_id>/`:

```
gen/<taken_at ms, 13 digits>/{home.tar.zst | upper.tar.zst, manifest.json}   one generation per flush
lower/<lower_id>/...                                                          overlay base, written once
lower/<lower_id>.json                                                         commits the lower
```

The working copy is always on local disk. The mount is never the place a program works in: small-file work on it costs about 11 ms a file (10,000 files: 72 s for `git add`).

## The two layouts

| | tar | overlay |
|---|---|---|
| `path` | a local directory | an overlayfs; lower on the mount, upper and work on local disk |
| flush | the whole of `path` as one `tar.zst` | the upper only, `tar --sparse --xattrs` plus zstd |
| restore | read and unpack the archive | read and unpack the upper, mount the overlay |
| new home | empty, or what is already in `path` | the lower is a copy of what is in `path`, made before the mount |

Measured (one run each; the 5 GB home's big files are random bytes, which zstd cannot shrink):

| | 1 GB home | 5 GB home |
|---|---|---|
| restore, tar | 7.2 s | 49 s |
| restore, overlay | 4.9 s | 10.8 s (1.3 GB upper; about 2 to 3 s with a 270 MB upper) |
| flush, tar | 7.8 s | 70.8 s |
| flush after a day of changes, overlay | 0.3 s | 0.3 s |
| first read of 50,000 small files, 16 threads, tar / overlay | 3 s / 34 s | 3 s / 31 s |
| writing the lower once | 82 s | 120 s |

Overlay starts and flushes in time that follows the changes. It pays a cold-read cost for lower files (about 0.6 ms a file in parallel, 8 to 10 ms one at a time) that does not depend on the size of the home. So `auto` is tar below 2 GiB and an overlay from 2 GiB (`auto_threshold_bytes`): tar's restore passes about 15 s there, and the owner's guidance is overlay from about 5 GB and tar at 1 GB or less.

The layout is chosen once, when a home has no generation. After that:

- an overlay home stays an overlay (a `tar` request is ignored and says so in `note`);
- a tar home becomes an overlay when asked (`mode: overlay`) or, with `auto`, when its last generation was at least the threshold: it is restored, copied to a new lower and mounted.

## Rules the code keeps

1. **The capability.** Overlayfs cannot encode the NFS file handle of a lower file on S3 Files (144 bytes needed, 128 offered), so with `CAP_DAC_READ_SEARCH` in the mounting process every copy-up fails with `EIO` (probe 5). The daemon mounts only through `lambox-init __cap-exec`, which reads `CapBnd` in its own process and refuses (exit 98) when the bit is set, before it execs `mount`. The bit is cleared by `setpriv --bounding-set=-dac_read_search`, or by `prctl(PR_CAPBSET_DROP)` in the helper itself (`--drop`) when `setpriv` is not installed. If the drop is impossible the setup fails with `E_HOME_FAILED`; there is no path that mounts with full capabilities.
   **`metacopy=on` on every mount.** A `chmod`, `chown` or `touch` of a lower file then copies only the metadata up (probe 12: 28 ms instead of 4.7 to 7 s for a 1 GiB file, and the upper keeps 4 KiB instead of 1 GiB). The upper holds the file at full size with no data and a `trusted.overlay.metacopy` marker, so the option must be on whenever that upper is mounted: first mount, restore on a new VM, resume. The daemon builds the mount options in one place and refuses to run a mount whose options lack `metacopy=on` (`E_HOME_FAILED`); a kernel that does not know the option fails the mount, with the same error. The flush archives the upper with `tar --sparse --xattrs --xattrs-include='trusted.overlay.*'`, so the empty file stays a hole in the archive and keeps its marker, and the restore unpacks it the same way. Generations written before this change (no `--sparse`) unpack as before and mount with `metacopy=on`, which an upper without markers does not care about; the manifest and the SHA-256 check are unchanged. The lower must not change under a metacopy upper (rule 2 already says so).
2. **The lower is written before the mount** and committed by its `.json` file. Nothing writes it behind a live overlay (the kernel would return `ESTALE` or hide the change). A lower is never modified later: a new base is a new `lower/<id>`.
3. **Upper and work are local** (`state_dir`), never on the mount.
4. **A generation is committed by its manifest**, written last, after the archive is complete and fsynced. A restore takes the newest generation whose manifest parses, whose archive has the recorded size and SHA-256 and, for an overlay, whose lower is committed; it does that before unpacking or mounting. A generation that fails is skipped and counted (`skipped_generations`); when generations exist and none verifies, the setup fails with `E_HOME_FAILED` instead of starting empty. Pruning keeps the newest `keep_generations` generations that verify (the one just written counts) and only runs after the new manifest exists.
5. **Ownership.** The access point forces its POSIX user on every file on the mount, so the lower is copied without any `chown`, and the daemon never extracts an archive onto the mount. Archives are unpacked on local disk with `--numeric-owner --same-owner`, so a restored home keeps its owners. Non-root programs see the access point's uid on lower files.
6. **One flush at a time.** A second one gets `E_HOME_CONFLICT`. There is no other concurrency gate.

## Flush triggers

`POST /v1/home/flush` always writes. A timer (`flush_interval_seconds`, default 300, 0 for none), the `/suspend` hook and the `/terminate` hook write only when something under the flushed directory is newer than the last flush. Hook flushes get a 45 s budget inside the platform's 60 s hook limit and never fail the hook. The timer makes no request through the VM's endpoint, so it does not keep an idle VM awake. A flush that runs past a hook's budget keeps running on its thread.

The loss window is the interval, plus anything written between the last flush and an abrupt end.

## What is not in phase 1

- Turning an overlay back into a tar home, and compaction (folding the upper into a new lower; probe 7 measured 4 to 6 minutes of background reads at 1 and 5 GB), and so stacking uppers.
- Reclaiming the local files hidden under the overlay when a new home was seeded from a populated `path`.
- Prewarming small-file trees of a lower.
- Trimming a torn last line of `*.jsonl`, SQLite-aware backups and any allow-list: that is policy for the application that owns the home.
- One IAM role or file system per tenant. A file system policy pins a role to an access point; with one shared execution role a VM can mount another home's access point unless every process that can read the role's credentials is trusted.
- Remount on `/resume` and a generic `--mount`. The mount is kept across suspend; resume behaviour of a dirty NFS mount was measured in probe 6 only.

## Where the build differs from the first design

The first design (`--mount type=s3files` and a `/v1/mounts` route) was a generic mount. The build is one `home` resource that owns the mount, because the flush and restore rules depend on how the mount is used; a generic mount can follow without changing this.
