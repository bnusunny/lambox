# `lbx sync`: a one-way push of local changes into a VM

Status: built, 2026-12-14. The wire contract is in `PROTOCOL-DRAFT.md` §7 (`GET /v1/fs/manifest`, `POST /v1/fs/remove`, feature `fs-manifest`). The user guide is "Keep a directory in sync" in `docs/book/src/guides/microvms.md`.

## What the audit found

| Question | Answer |
|---|---|
| Does `lbx cp` copy directories? | Yes. `cp.rs` streams a tar of the whole tree (`append_dir_all`, symlinks stored as links) to `PUT /v1/fs/tar`. It always sends everything, and a directory is nested into an existing destination (`cp ./src vm:/work` writes `/work/src`). |
| What can the daemon do for a diff? | Only `GET /v1/fs/stat` of one path, and `GET /v1/fs/tar` of a whole tree. Nothing lists a tree, nothing hashes, nothing deletes. |
| How does extraction treat existing files? | `tarx::extract` opens each component with `O_NOFOLLOW`, truncates and rewrites a file in place (not atomic), applies the mode with set-id bits dropped and the mtime in whole seconds from the header. A symlink in the way is replaced. A file where a directory must be (or the reverse) fails the upload: the old entry has to be removed first. |
| Limits | Members per request `LAMBOX_INIT_FS_MAX_MEMBERS` (1 million), bytes `LAMBOX_INIT_FS_MAX_BYTES` (8 GiB). One tar is one request. The request rate is per VM: about 8 to 11 per second sustained and a burst of about 30 on a 512 MiB VM, over it a 429 that the SDKs retry; WebSocket frames do not count (`PLATFORM-FINDINGS.md`, "The endpoint's request rate"). Throughput settles at 2 to 3 MiB/s after the first few MiB. |
| SDKs | Each has `stat`, `upload`, `tar_upload`, `tar_download`, `download`. None lists or removes. |

Two consequences. Sending less is worth more than sending fast, because bytes are the slow part. And the request budget is not the problem for a round of two or three requests, but it is for a design that costs a request per file.

## Design

A round is **one manifest request, at most one remove request, at most one tar upload**, whatever the number of files.

1. **Scan** the local tree (CLI side): files, directories and symlinks, with size, mode and whole-second mtime. `.git`, `.gitignore` matches and `--exclude` are left out here, so ignored trees are never read.
2. **Manifest**: `GET /v1/fs/manifest?path=DIR[&hash=1]` returns every entry under DIR with path, type, size, mode, mtime and (for `--checksum`) SHA-256. The tree is listed in one pass inside the VM.
3. **Plan** (pure function, unit tested): a file is sent when it is new, its size or mode differs, or its mtime differs. With `--checksum` it is sent when its SHA-256 differs (hashing local files only when the sizes match). A directory is sent when it is new or its mode differs, a symlink when its target differs. A path whose type changed is removed first. With `--delete`, remote entries that are neither local nor left out by the filters are removed, a directory whole only when nothing beneath it stays.
4. **Remove**: `POST /v1/fs/remove` with names relative to DIR, confined by the daemon.
5. **Upload**: one tar of the changed directories, files and links through the existing `PUT /v1/fs/tar` (`mkdirs=1`). The tar carries each file's local mtime, so after a round the VM's mtime equals the local one and the next comparison is exact.

Nothing else changes in the existing paths. `lbx cp` is untouched.

### Protocol change

Additive, within protocol 1: two routes and the health feature `fs-manifest`. `lambox-proto` gets `FsManifest`, `FsManifestEntry`, `FsRemoveRequest` and `FsRemoveResult`, with schemas and vectors. The three SDKs gain `fs_manifest` and `fs_remove` (each a thin call, tested against the real daemon). The CLI reads `features` once and chooses the path.

**Fallback (no `fs-manifest`)**: the first round sends everything, as `cp` does, and later rounds of the same run send what changed since the previous round, comparing against the CLI's own record of what it sent. `--delete` is refused (exit 2) and so is a type change, because both need the remove route. The note on stderr says so. This costs one request per round.

### Safety rules

- **Delete never leaves the target.** The CLI sends only names that came from the manifest of DIR. The daemon rejects absolute names and `..`, walks each name one component at a time with `O_NOFOLLOW`, and removes a symlink as a link. `--delete` on `/` is refused. A path the filters leave out is never deleted, so an app's cache directory inside the target survives.
- **Symlinks are sent as symlinks and never followed locally.** The CLI skips (with a warning and an entry in the `skipped` list) a link whose target is absolute or climbs out of the synced directory, because the daemon would refuse the whole tar for it. A link already in the VM is replaced, never written through (the existing extraction rule).
- **Modes**: file permission bits are compared and sent on Unix; set-id bits are dropped by the daemon. From Windows no modes are known, so they are not compared, and files go as `0644`, directories as `0755`.
- **Racy mtimes**: mtimes have one-second resolution, so a file modified in the last 2 seconds is not proven unchanged by an equal size and mtime and is sent again (git's rule). `--watch` does not need it: the file events say which files were written.

### `--watch`

The `notify` crate watches each synced directory without recursion, so directories the filters leave out cost no inotify watches. After every round the watch set is made equal to the scanned directories; a new directory is watched and one more round runs to catch writes made before the watch existed. Events are filtered with the same rules as the scan, collected for `--debounce` ms (200) after the last event, and capped at 10 times that (at least 2 s) after the first so continuous writes still sync. The set of written paths goes to the round, which sends those files whatever their mtime.

A failed round that is retryable (after the SDK's own 60 s of retries) is reported as an `error` event and tried again after 1 s, doubling to 15 s, with a full compare. A suspended VM is resumed by the first request when auto-resume is on, so a suspend and resume needs no special handling: the manifest is the VM's real state. Ctrl-C and SIGTERM stop at once, even during a round (an interrupted upload leaves a partial extraction that the next sync repairs), print a summary and exit 0. Watching does not keep the VM awake.

Dependency check: `notify` 8 is CC0-1.0 (a public-domain dedication; no obligations, but no express patent grant), its dependencies are MIT, ISC, Zlib or Apache-2.0. `ignore` is Unlicense OR MIT. Both compile for the six release targets (checked with `cargo check --target` on a crate depending on both: Linux musl x86_64 and aarch64, macOS x86_64 and aarch64, Windows MSVC x86_64 and aarch64; the full `lbx` binary was not linked for the macOS and Windows targets here).

## Platforms

The guest is always Linux; the client is Linux, macOS or Windows. The rules that bridge the two live in `Host` (`sync.rs`) and are unit tested on every OS by passing a `Host` that differs from the machine's:

- **Names.** Wire paths are `/`-joined relative names. Local paths are built component by component (`join_rel`), because a `\\?\` verbatim path takes no `/`. A name with `/` or NUL, over 255 bytes, or in a path over 4096 bytes is skipped with the reason. The verbatim prefix is not shown in messages.
- **Case.** Where the host folds case (macOS, Windows), ignore patterns match case-insensitively, the paths the watcher reports are compared folded, and of two sibling names that differ only by case the first in byte order is sent and the other skipped with a warning, so the tree can be pulled back to that machine. The guest compares exactly.
- **Modes.** Unix keeps real bits. Elsewhere files are `0644` and directories `0755`, and `.exe .com .bat .cmd .ps1 .sh` and `--executable` patterns are `0755`. The derived mode is compared like a real one, so a program made executable in the VM is reset on the next round.
- **Symlinks.** Windows symlinks and junctions are skipped with a warning (reading them needs privileges and they do not map to Linux links). Unix behaviour is unchanged.
- **Time.** Compared in whole seconds. The racy window is 3 s, which also covers FAT's 2 s resolution. The sent mtime is the local one, so an equal comparison needs no tolerance.
- **Bytes.** Hashes are over file bytes; nothing translates line endings.
- **Watch.** `notify` picks inotify, FSEvents or ReadDirectoryChangesW. Events name files; a rename over a file (an editor's atomic save) names the target. More than 10,000 written paths in one burst, or an event with no path, make the next round compare everything.

What ran where: the sync unit tests and a loopback-stub functional test with the real watcher run in CI on Ubuntu, macOS and Windows (`sync-portable` in `ci.yml`). The tests with the real Linux daemon, the CLI binary and the live VM run on Linux only. A live sync from macOS or Windows to a VM was not run.

## Alternatives rejected

| Alternative | Why not |
|---|---|
| **rsync over exec** | The image (`al2023-minimal`) has no rsync, so every image needs a package install and a rebuild, as it does for a new daemon. The client needs rsync too, which Windows lacks. The delta protocol is chatty and the exec stream hides its requests but not its bytes. It gives no `.gitignore` handling. Its one real advantage, rsync's mature delete and ownership rules, does not outweigh a hard dependency on two binaries. |
| **Manifest by exec** (`find -printf`, `sha256sum` through `exec`) | Depends on GNU findutils and coreutils being in the image, parses text, and costs an exec (one request on `exec-start-stream`, three without it). A daemon route is one request, typed and tested. |
| **A new tar-diff route** (client sends its manifest, daemon returns what is missing) | The manifest of a large tree is large to upload every round, and the planning (filters, delete, type changes) would move into the daemon where it cannot see the local `.gitignore`. |
| **Hashing every file in every manifest** | Reads the whole tree in the VM each round, on a small VM. Hashes are opt-in with `--checksum`. |
| **Fold remove into the tar** (a marker member) | A protocol hack that older daemons would write as a file. A separate route is idempotent and absent from older daemons, which the feature flag reports. |
| **A recursive watch of the whole tree** | Watches `node_modules` and `target`, hitting inotify limits on large repositories. |

## Limits

- One-way only: changes made in the VM are overwritten when the local copy differs, and are not pulled back.
- A daemon-side listing holds the whole tree in memory and one response; the cap is the member limit (1 million entries).
- File ownership in the VM is the image's default user.
- Hard links are sent as separate files. Sparse files are read whole.
- Event loss (a watcher error) forces a full compare with the racy rule on.
- On Windows `lbx` prints the verbatim `\\?\` form of the source directory.
- A file edited twice within one second between a scan and its upload could be sent in its first state; the next event repairs it, because the second write is an event of its own.

## Evidence

Tests: `crates/lambox-init/src/syncfs.rs` (manifest and confined remove, including a symlink in the way and `..`), `crates/lambox-init/tests/fs.rs` (the routes), `crates/lbx/src/sync.rs` (filter, scan, plan, tar), `crates/lbx/src/watch.rs` (debounce), `crates/lbx/tests/sync.rs` (the binary against a real daemon, including an older one and `--watch`), and the SDK tests. Live results against a real VM (a first round of 330 bytes in 2 requests, one edited file sent alone, an edit and a delete across a suspend and resume, an older daemon) are in `PLATFORM-FINDINGS.md`, "`lbx sync` against a real VM".
