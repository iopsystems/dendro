---
status: superseded
opened: 2026-12-02
updated: 2026-12-03
---

# A fixed v5: what rejecting the single-file container would cost

> Superseded 2026-12-02: the owner adopted v6; v6 builds write v6 only and convert v4/v5 on open. The failure cases here become v6's resilience tests.
> The measurements and the per-finding table below stay as the record of where v5 fails. The recommendation to keep v5 is not adopted. Text below that says a v6 build keeps writing v4 and v5 archives (FORMAT-v6 §14.2, in sections 3 and 5) describes the draft, not the decision.

## Goal

Rezolus readiness decision 18 (`docs/journal/2026-10-08-6-0-release-readiness.md`
in the rezolus repository) holds 6.0.0 until dendro's single-file
container (v6) is adopted or rejected. The format draft specified v6 (`docs/FORMAT-v6.md`
and the criteria in
[2026-11-18-single-file-log-container.md](2026-11-18-single-file-log-container.md),
on a branch that had not merged when this entry was written). A measurement of v6 against v5 was planned; after the adoption it became that entry's Gate 2, which compares v6 with v5 as shipped at fd5f378.

As written, the planned measurement compares v6 with v5 as it stands, known bugs included.
Rejecting v6 does not mean keeping that v5. The storage audit's Disposition
([2026-11-18-storage-audit.md](2026-11-18-storage-audit.md)) reopens its
findings on v5 if the container reaches NO-GO, so the reject arm is "v5 with
the audit's findings fixed". Nobody had costed that. This entry costs it:

1. the fix for each container-level finding on v5, its size, whether it
   changes the format, and its risk;
2. the five failure cases the audit left uncovered, run on Linux;
3. what v6 gives that a fixed v5 cannot;
4. a "fixed v5" arm for the v6 measurement's criteria;
5. a recommendation, with the result that would refute it.

It fixes no finding. Code citations are `file:line` at fd5f378
(0.8.4-alpha.0, `origin/main` on 2026-12-02) unless another commit is named.

## 1. The container-level findings, fixed on v5

The audit cited lines at a7000b5. Every location below was re-read at
fd5f378; where lines moved, the new ones are given. Sizes are estimates from
reading the code, not from a written patch. "Format" says whether the fix
needs a schema version bump (`user_version`); none does.

| # | Fix on v5 | Location (fd5f378) | Size | Format | Risk |
|---|---|---|---|---|---|
| 1 | Take `-lock` before checkpoint-on-close is re-enabled, so a refused write open closes with `NO_CKPT_ON_CLOSE` still set; make the finished-read handle's close checkpoint only while it holds `-lock`; make `sniff` read through a descriptor the process already holds when an in-process writer holds the file. Details and the remaining caller rules below. | `open_with_cache` `src/archive/sqlite.rs:900-958` (re-enables at `:952-954`); `wrap_locked` `:2859-2865`, called after it by `ArchiveMut::open` `:2876-2879` and `open_for_write` `:3625-3628`; `Drop for Archive` `:2810-2820`; `sniff` `:148-161`; `src/archive/lock.rs:52-78` | about 100 lines in 2 files, plus a two-process test of about 100 | code only | medium: changes the order of the refusals an open can return, and creates `-lock` beside a file the gate then refuses as not an archive |
| 2 | Fall back to `immutable=1` only when `statvfs` reports `ST_RDONLY` for the archive's filesystem, or when the reader can take a shared `flock` on an existing `-lock` and holds it for the handle's life (a dendro writer's exclusive `try_lock` is then refused as `InUse`). Otherwise return the open's error. | `Archive::open` `src/archive/sqlite.rs:1019-1038`; `is_readonly_media` `:167-172`; `src/archive/lock.rs` | about 50 lines in 2 files; adds `libc` as a unix dependency (dendro has none today, `Cargo.toml:17-50`) | code only | medium: an archive in a directory the reader cannot write, on a writable filesystem, with no `-lock` beside it, opens today and would be refused; a reader holding the shared lock refuses a dendro writer on that file; a non-dendro writer is not stopped |
| 3 | On every write open, set `journal_mode=WAL` if the file is not in WAL mode (`ArchiveMut::open` holds the file exclusively; the writer holds `-lock` only once finding 1's fix takes it before the open returns). After `VACUUM INTO`, open the destination read-write and set WAL there. In `create_in_memory`, set `auto_vacuum=INCREMENTAL` before the schema. | `open_with_cache` `src/archive/sqlite.rs:900-958`; `vacuum_into` `:2005-2026`; `create_in_memory` `:3600-3618`; `set_journal_mode_wal` `:1333-1343` (today called only from `init_created` `:874`) | about 30 lines in 1 file | code only; FORMAT §2.1 already says WAL | low to medium. On a rollback-mode file with readers attached, the switch to WAL waits the 5 s `busy_timeout` and fails with `SQLITE_BUSY`, so the open must refuse or proceed in rollback mode. Setting `auto_vacuum` in `create_in_memory` reverses the choice documented at `:3596-3599`. A file already written with `auto_vacuum=0` stays so: changing it needs a full `VACUUM` |
| 4 | `PRAGMA journal_size_limit = 4194304` with the other per-connection pragmas. | `apply_connection_pragmas` `src/archive/sqlite.rs:1275-1311`; no `journal_size_limit` anywhere in `src/` | 1 line, a test of about 30, one line in FORMAT §2.1 | code only | low. The `-wal` is truncated at each reset, so a later large seal regrows it; the cost of that is not measured |
| 10 | Issue `page_size` and `auto_vacuum` after `BEGIN`, inside the one rollback-journal transaction that creates the schema and both stamps, and switch to WAL after its commit. `create`, holding `-lock`, opens an existing file through SQLite read-write (which rolls back a hot journal) and adopts it when `page_count` is 0 and no `-wal` exists. | `create_with_page_size` `src/archive/sqlite.rs:809-838` (`create_new` at `:820`); `init_created` `:844-897`; `stamp_header` `:1199-1202` | about 30 lines in 1 file | code only | medium; see below |
| 11 | A decision, three options: `fullfsync` and `checkpoint_fullfsync` on Apple targets; `checkpoint_fullfsync` alone; or narrow the claims. Per-commit ordering (`F_BARRIERFSYNC`, v6's draft choice) is not available on v5; see below. | `apply_connection_pragmas` `src/archive/sqlite.rs:1275-1280` (the comment at `:1276` claims power-loss durability); FORMAT.md:69 ("commits are durable per append") | 1 to 3 lines and the docs | code only | depends on the option; see below |
| 12 | Set `NO_CKPT_ON_CLOSE` immediately after the connection opens, before the gate, as `open_with_cache` does. | `open_finished_read_write` `src/archive/sqlite.rs:1060-1085`: four fallible steps (`:1071-1074`) run before `:1079-1081` | 3 lines moved | code only | low |
| 14 | One helper that binds a `seq` with `i64::try_from` and refuses a value above `i64::MAX`, used at every bind. | nine `seq as i64` binds, not six: `src/archive/sqlite.rs:1535`, `:3739`, `:4182`, `:4196`, `:4219`, `:4237`, `:4278`, `:4285`, `:4315` | about 25 lines in 1 file | code only | low |
| 17 | Take a stream's oldest segment row from its lowest `seq` (`ORDER BY seq LIMIT 1`, one primary-key lookup), which equals `MIN(first_ts)` by audit invariant 5, in `oldest_row`; in the `clock_offsets` eviction, which needs the minimum over every stream of the source, take each stream's lowest-`seq` row, one lookup per stream. | `oldest_row` `src/archive/sqlite.rs:429-440`; the `clock_offsets` eviction in `evict_streams` `:3324-3331` | about 15 lines in 1 file | code only | low. A file written by another tool that breaks invariant 5 would have clock observations evicted early |
| 18 | A covering index, `segments(source_id, stream, seq, first_ts, last_ts, rows, length(bytes))`: in `SCHEMA_SQL` for new files, and `CREATE INDEX IF NOT EXISTS` at write open for existing v5 files, as `ensure_heartbeat_columns` adds columns. | `segment_span` `src/archive/sqlite.rs:1850-1872`; `stream_bytes` `:2306-2316`; `SCHEMA_SQL` `:4368-4403`; `ensure_heartbeat_columns` `:2826-2845` | about 15 lines, a test, the schema listing in FORMAT §3 | additive index, no version bump | low. An older v5 build maintains an index it does not know (SQLite maintains every index), so mixed builds stay correct. Building it on a large existing file at open costs one pass over the table's leaf pages; not measured |

Total: about 270 lines of library code in 2 files (`src/archive/sqlite.rs`,
`src/archive/lock.rs`), and tests. No finding needs a new format version.

### Finding 1 in detail: what dendro can enforce and what stays a caller rule

The mechanism, as the audit reproduced it and as the code still reads at
fd5f378:

- `open_with_cache` disables checkpoint-on-close at `src/archive/sqlite.rs:920`,
  runs the gate, and re-enables it at `:952-954` once the file is an archive.
  Only then do `ArchiveMut::open` (`:2876-2879`) and the writer's own open
  `open_for_write` (`:3625-3628`) call `wrap_locked`, which takes `-lock`
  (`:2859-2865`). A refused write open is therefore closed with
  checkpoint-on-close on.
- SQLite's POSIX locks are per process. Closing any descriptor on the archive
  in the writer's process releases the writer connection's locks. The
  refused open's connection is then the last one on the file, so its close
  checkpoints and deletes the `-wal` the live writer is still appending to.
- `create_with_page_size` already takes `-lock` first (`:810-813`), so create
  is not exposed.

The audit named `ArchiveMut::open`. A refused `Writer::open` from another
process takes the same path (`open_for_write` calls the same
`open_with_cache`), traced and not reproduced.

What dendro can enforce on v5:

1. **A refused write open writes nothing.** Acquire `-lock` inside
   `open_with_cache`, after `Connection::open_with_flags` (the lock is named
   after `conn.path()`, the symlink target, as `wrap_locked` names it today)
   and before checkpoint-on-close is re-enabled. A refusal by `-lock` then
   closes a connection that cannot checkpoint. This holds whatever the
   writer's process did with its locks.
2. **Every dendro connection that can checkpoint at close holds `-lock` when
   it closes.** The finished-archive read handle enables its close checkpoint
   in `Drop` (`:2814-2819`) after checking `is_finished`. It would also try
   `-lock` and enable the checkpoint only when that succeeds. This closes the
   window its doc comment names (`:996-999`).
3. **No dendro function closes a descriptor on an archive held by a dendro
   writer in the same process.** `sniff` is the only `std::fs` open of an
   archive in `src/` outside create and the lock file (`grep` for
   `File::open`, `OpenOptions` and `fs::read` at fd5f378). A process-wide
   registry of the files this process's writers hold, keyed by
   `(st_dev, st_ino)` and holding one open `File` each, lets `sniff` `stat`
   the path and, when it is registered, read the header with `pread` on that
   `File` instead of opening and closing its own. A `stat` opens nothing.
   A race remains between `sniff`'s `stat` and its `open` when a writer opens
   the same file in that interval.

What stays a caller rule on v5:

- No code in the writer's process outside dendro opens and closes the
  archive file. rezolus found two such paths in its live viewer
  (`Container::of_path` and metriken-storage's `file_head`, through
  `RezReader::open_recordings`; and `std::fs::read` in Save as Report) and
  removed both in iopsystems/rezolus#1776 (merged 2026-12-02).
  Any library that reads the file to hash, copy or sniff it is the same
  hazard.
- No non-dendro SQLite client opens a live archive read-write. The `sqlite3`
  shell, Python's `sqlite3` and DB browsers do not know `-lock`; their close
  checkpoints and deletes the `-wal` exactly as the refused open does, once
  the writer's locks are gone, and even with the locks held such a client
  can write the file.
- No second copy of SQLite is linked into the writer's process (two
  `rusqlite` majors, or a system `libsqlite3` beside the bundled one). SQLite
  keeps its per-inode lock table per library instance, so the second copy's
  close releases the first's locks.
- A child forked while the writer is live does not touch the archive before
  `exec`.

Fixing this completely on v5 needs locks that a `close()` elsewhere in the
process does not release. On Linux that is open-file-description locks
(`F_OFD_SETLK`); SQLite's unix VFS uses classic `fcntl` locks and has no
option for OFD locks, so it would take a custom VFS. macOS has no OFD locks.
v6 avoids the problem by not using POSIX locks (FORMAT-v6 §8, `flock` on the
archive itself).

### Finding 10 in detail

The fix relies on two SQLite properties:

- `PRAGMA user_version` and `PRAGMA application_id` are transactional.
  Checked with the `sqlite3` shell 3.54.0: both read 0 after `BEGIN; CREATE
  TABLE t(x); PRAGMA user_version=5; PRAGMA application_id=7; ROLLBACK;`.
- A hot rollback journal for a file that was 0 bytes when the transaction
  began rolls the file back to 0 bytes, because the journal header records
  the original size. Stated from SQLite's journal format, not tested here.

`page_size` and `auto_vacuum` must still come before the first table and
before `journal_mode=WAL` (the comment at `src/archive/sqlite.rs:856-870`).
Issued on their own, before the transaction, they are not harmless: `PRAGMA
auto_vacuum=INCREMENTAL` on an empty file commits page 1 by itself (the
`sqlite3` shell 3.54.0 left a 4,096-byte file with no `-journal`; calls 1
to 6 of the Linux `create` trace are that commit). A kill after it would
leave a one-page file with `user_version` 0, which is finding 10 again.
Issued after `BEGIN`, both take effect in the transaction (a second
run with the same shell: killed before `COMMIT`, a 0-byte file and a
512-byte `-journal`; committed, `page_size` 8192, `auto_vacuum` 2,
`user_version` 5). A kill before the commit's database writes leaves a
0-byte file, possibly beside a `-journal` that is not hot. A kill during
them leaves a non-empty file with a hot journal, which the adopting open
rolls back to 0 pages. `create` adopts either, because it checks
`page_count`, not the file size. A kill after the commit and before
`journal_mode=WAL` leaves a stamped rollback-mode file, which finding 3's
fix converts on the next write open. Section 2 has the result of staging a
kill during today's create on Linux.

### Finding 11 in detail

The bundled SQLite (3.54.1, `libsqlite3-sys` 0.39.1) syncs through
`full_fsync` in its unix VFS (`sqlite3/sqlite3.c:44432` in that crate),
which calls `fsync` or, with `fullfsync` on, `fcntl(F_FULLFSYNC)`. The
source has no `F_BARRIERFSYNC` path. The options:

| Option | Power-loss claim on macOS | Cost per tick on APFS |
|---|---|---|
| a. `fullfsync` + `checkpoint_fullfsync` | every commit | measured in the container probe: 4,254.3 us against 222.8 us (`sqlite_full` against `sqlite_a`, M4 Max, 15 trials), 19x |
| b. `checkpoint_fullfsync` only | no corruption; loses at most the commits since the last checkpoint that moved frames: 10 s or 4 MiB of pages absent a held reader snapshot, unbounded while one is held (a checkpoint that can backfill nothing issues no sync; from SQLite's checkpoint code, not tested). WAL frames carry a cumulative checksum, so recovery stops at the first frame the drive lost | per tick unchanged; two `F_FULLFSYNC` per checkpoint (about 4.2 ms each by the probe's figure), on the writer thread. Not measured |
| c. narrow the claim to "survives a process kill and a kernel panic" | as plain `fsync` gives today | none |

Option b is what v6's draft gives (FORMAT-v6 §7: a periodic `F_FULLFSYNC`,
at most `DURABLE_INTERVAL` of commits lost), without the ordering
`F_BARRIERFSYNC` adds per commit. On v5 the WAL checksums take the place of
that ordering for recovery. That this holds under a real power cut on APFS
is inferred from SQLite's WAL format, not tested. On Linux none of this
applies: `fdatasync` flushes the drive cache.

## 2. The uncovered failure cases, on Linux

### Setup

- **Where.** The iop SystemsLab instance,
  tag `ec2-c7i-xlarge` (c7i.xlarge, 4 vCPU), Debian 13 (trixie), kernel
  `6.12.111+deb13-cloud-amd64`. One host per experiment. Context
  01a238ae-8685-7080-59c9-4ca9eace572c holds every experiment below and the
  probe tarballs each one ran.
- **Filesystems.** Each experiment makes ext4 or xfs fresh on an 8 GiB loop
  device (`losetup --direct-io=on`) backed by a file on the instance's EBS
  root disk, as the container probe did on the rack.
- **Code.** dendro at fd5f378 cloned from GitHub, with the probe in
  [2026-12-02-fixed-v5-reject-arm/crashprobe/](2026-12-02-fixed-v5-reject-arm/crashprobe/)
  built against it (its README has the commands). Bundled SQLite 3.54.1.
- **Faults.** `faultshim.c`, an `LD_PRELOAD` library, counts the writes,
  syncs and truncates a process makes on the archive's files and, at call N,
  sends the process `SIGKILL` before the call runs, or fails the call with
  `EIO`. Each fault point is a fresh process writing a fresh archive. The
  shim works at the libc boundary, so it applies to v6 as written.
- **The check after each fault.** A read-only `Archive::open` and
  `verify(Quick)`; the recovery open (`ArchiveMut::open`, then drop);
  every row of every stream read back, contents compared byte for byte with
  what was written, and the set compared with the ticks the writer
  acknowledged (a tick is acknowledged when `sync` returned `Ok` after it was
  queued); WAL rows the file holds that a segment covers (a half-applied
  seal; added for the targeted wave); `verify(Full)`; then a new `Writer`
  that opens, adds a source, appends, joins, and `verify(Quick)` again. A
  point passes when no acknowledged tick is missing, no row is duplicated or
  wrong, every check is clean, and the next writer works.
- **The check can fail.** Two mutation runs, each on a control point (the
  child runs to the end and is then killed): deleting the `-wal` after the
  kill reports 80 missing rows, the 20 ticks (4 streams each) committed after
  the seal's checkpoint, on ext4 and xfs and in a local run on macOS; inserting a segment over live
  rows without deleting them reports 20 covered WAL rows, on macOS and in
  the targeted wave on ext4 and xfs.
- **What a SIGKILL does not test.** The kernel's page cache survives the
  process. A write the process completed before the kill stays in the page
  cache, where the next open reads it, whether or not its `fsync` ran. These cases test what the file holds when
  the writer dies at each call, not what survives a power cut, which neither
  the audit nor this entry staged.

### Results

| Case | What ran | ext4 | xfs | Experiments |
|---|---|---|---|---|
| SIGKILL during a seal transaction | `seal`: 600 ticks of 4 streams live, then one seal of all four (about 1.15 MB of segment each) and its sync. 5,390 calls in the armed window: 3,524 writes to `-wal` (the seal's frames and its commit frame), 2 `-wal` syncs, then the autocheckpoint the seal triggers (1,862 writes to the archive, 1 truncate, 1 sync). Points 1–20, 60 spread over the rest, and a control; then 10 targeted points: around the commit's sync (calls 3,523 to 3,527), one mid-checkpoint (4,400), and around the truncate and final sync (5,388 to 5,391) | 81 of 81 pass; targeted 10 of 10 | 81 of 81 pass; targeted 10 of 10 | kill: 01a238ae-9a48-7184-b049-8b8ad24b6b9a (ext4), 01a238ae-9add-7178-43c6-b486ad753563 (xfs); targeted: 01a238b9-909d-71ea-3402-7bc6e7b0371a (ext4), 01a238b9-918b-71bc-ca95-747eb4d64531 (xfs) |
| SIGKILL during a checkpoint | `checkpoint`: 3,000 ticks with a seal every 500, counting only calls on the archive file itself, which in WAL mode only a checkpoint writes. 13,391 calls over 29 checkpoints, each ending in a truncate and a sync. Points as above; then every truncate and sync, with the call before and after each (116 points) | 81 of 81 pass; targeted 116 of 116 | 81 of 81 pass; targeted 116 of 116 | as above |
| SIGKILL during `incremental_vacuum` | `vacuum`: 1,000 ticks sealed every 100, then `evict_before(901)`, which deleted 36 of 40 segments; the writer's reclaim runs `incremental_vacuum(100)` before the sync returns. 546 calls: the eviction's commit (27 calls), a second commit of 211 calls, then a checkpoint that truncates the archive to 8,294,400 bytes. That the second commit is the reclaim is inferred from where it falls; the probe did not log SQL. Points as above; then every sync and truncate with its neighbours, one mid-commit point (100) and one mid-checkpoint point (400) | 81 of 81 pass; targeted 13 of 13 | 81 of 81 pass; targeted 13 of 13 | as above |
| SIGKILL during create (finding 10) | `create`: the shim armed from process start. 232 calls: create, then 5 ticks | 30 of 81 pass. Every one of the 51 points at calls 1–127 fails; every one from call 130 on passes | not run | 01a238b4-4c14-71b1-4339-0edb77bbf9d4 |
| EIO at commit, one call | `ioerr`: after 100 ticks, `EIO` from the Nth `-wal` sync (N = 1, 2, 3, 10) or the Nth `-wal` write (N = 1, 5, 50), the call not run | 7 of 7 pass: all 300 ticks present | 7 of 7 pass | 01a238ae-9bc4-7109-77e5-2b08aa7ffa10 (ext4), 01a238ae-9c81-71be-96de-c2429c0b6b62 (xfs) |
| EIO at commit, then SIGKILL | `EIO` from the Nth `-wal` sync (N = 1, 2, 3, 10), `SIGKILL` at the next call | 4 of 4 pass; in each, the tick whose sync failed is present after recovery | 4 of 4, the same | as above |
| EIO on every commit | `EIO` from every `-wal` sync after tick 100 | fails as finding 5 describes: 29 ticks acknowledged and missing | the same | as above |
| `immutable=1` fallback, two users | `alice` writes, `bob` reads, directory `alice:alice` mode 0755, files 0644, ext4 | A: 816 of 872 passes unsound, and 818 of 875 in a second run. B: 6 of 449 passes refused with an error, none wrong. C (control): 816 of 816 and 823 of 823 sound | not run | 01a238ae-9d40-711b-87c9-4894f6fb8684 (A, C); 01a238b6-3e41-71fc-9066-3e14698a7d06 (A, B, C; its first run's case B is void, below) |

What each case shows:

- **Seal, checkpoint and `incremental_vacuum`: no loss, no damage.** At
  every point tried, on both filesystems, every acknowledged tick was
  present, the file opened, `verify(Full)` was clean, and the next writer
  appended. This is SQLite's
  transaction atomicity holding at process death, which the audit expected
  (invariant 3) and had not staged.
- **Create: finding 10 is confirmed, and the window is every commit of
  create before the `user_version` commit.** The audit marked it plausible.
  At each of the 51 points tried in calls 1 to 127 (1 to 21, then about
  every third call; 128 and 129 were not tried), the kill left a
  file every open refused, as "not a dendro archive: a SQLite database
  without dendro's header stamp" (calls 1 to 123) or as unsupported schema
  version 0 (call 127, the sync of the commit that wrote `application_id`;
  `stamp_header` at `src/archive/sqlite.rs:1199-1202` writes
  `user_version` in a later commit). `create` then refused the path:
  "failed to create ...: File exists". Calls 1 to 15 are the rollback
  journal and header writes of `page_size`, `auto_vacuum` and
  `journal_mode=WAL`; from 16 on, the `-shm` sizing writes and then the
  schema batches in WAL mode. From call 130 (the sync after `user_version`)
  every point passed. Section 1's fix makes the pragmas, the schema and both
  stamps one commit, made before WAL mode; once it is written, this scenario
  is its test.
- **One EIO at commit: no loss.** `SQLITE_IOERR` is retryable
  (`Error::is_retryable`, `src/error.rs:348-366`), so `with_retries`
  (`src/writer.rs:1640`) re-runs the whole transaction, which rewrites the
  frames. This holds for the shim's EIO, where the kernel still has the
  data. Linux's real behaviour after a failed `fsync`, where the kernel may
  drop the dirty pages and a retried `fsync` succeeds, is not reproduced;
  that needs a device that fails writes (`dm-flakey`), not run here.
- **EIO then SIGKILL: a failed commit can survive.** SQLite writes the
  frames and the commit frame before the sync, so when the sync fails and
  the process dies before the retry, recovery finds a complete transaction
  in the `-wal` and keeps it. The tick was never acknowledged, so nothing
  the caller was told is contradicted. A caller that retries a tick it saw
  fail would meet the `wal` primary key; dendro's writer retries inside the
  thread, so this does not arise through its API.
- **EIO on every commit: finding 5 on Linux.** `sync` returned `Ok` for
  ticks 101 to 129 although each was dropped after its retries; the writer
  stopped at the 30th consecutive drop, and tick 130's frames, written
  before its failed sync, were recovered. The file is sound. This is writer
  logic; v6 must fix it too (FORMAT-v6 §7).
- **The `immutable=1` fallback, with two real accounts: finding 2 is
  confirmed without `chmod`.** In A, `bob` opened `alice`'s finished archive
  from a directory that account cannot write, so `Archive::open` fell back to
  `immutable=1`; `alice` then resumed the source and wrote 185,498 ticks
  with seals and retention for 35 s. Of `bob`'s 872 passes over the one
  handle, 815 failed with "database disk image is malformed" and one read a
  segment whose rows were cut short ("truncated row"); 56 were sound. In C, the same sequence with `alice` as the reader (directory
  writable, so no fallback) gave 816 of 816 sound passes. The second
  experiment repeated A and C: 818 of 875 unsound, and 823 of 823 sound.
- **A reader that cannot write `-shm` (case B): refused reads, no wrong
  rows.** With `alice`'s writer live, `-wal` and `-shm` exist, owned by
  `alice`, mode 0644. `bob` opened a fresh read handle each pass. SQLite
  opened it (it supports read-only access to a WAL database whose `-shm`
  exists), so `Archive::open` did not reach the `immutable=1` fallback, and
  reads went through the `-wal`. 443 of 449 passes were sound; 6 failed with
  "attempt to write a readonly database" at a read, and none returned a wrong
  row. That a failing pass coincided with the writer's checkpoint is a guess;
  the probe did not log the writer's checkpoints. This was the audit's
  uncovered "`-shm` that exists but is not writable" case. In one run of
  449 passes it returned no wrong row, and 6 passes failed with an error. The first two-user
  experiment's case B is void: its writer passed a resume anchor below the
  source's newest row and was refused (`TimelineBackwards`), so it ran with
  no writer.

### Gate 1 harness on v5 (2026-12-03)

The probe gained the changes the container entry's Gate 1 lists before any
v6 run: a `short` kill mode (half the write, then `SIGKILL`), the
`fallocate` mode in the shim's log, a `name` class of calls (renames,
links, unlinks, and an `fsync` of the archive's directory), a retry of
reads that return `Error::Evicted`, and the scenarios `refused-open`,
`addresume` and `tick2` (rows F1, F8, F13), plus `index`, `punch`, `rebase`
and `convert`, which refuse to run unless the build creates v6. The probe's
README describes each. These runs check the changes against v5: dendro at
9a5fd14 (`src/` as at fd5f378). Linux is ext4 only, tag `ec2-c7i-xlarge`,
Debian 13, kernel `6.12.111+deb13-cloud-amd64`, in context
01a23dd3-44fc-7000-585e-b6235ba3b0ce, two experiments of `run.sh ext4
gate1`: 01a23dd3-462a-711c-f0df-634630189c57 with the probe at a18f336, and
01a23df0-4fd7-71cb-c651-093630370418 with the probe at 261ddc8, after a
review. Between the two, `addresume` gained the check of the resumed
source's beat and dropped its heartbeat-interval check; the other changes
(in the driver, `tick2`'s `read-error` report, the checks for a child that
reached `DONE` without its lines, `torn_final`'s `written > 0`, the
empty-trace exemption for `refused-open` without points, the `require_v6`
message; in the shim, its lock held through a short
write, a 1,024-entry halved vector, `FAULT_FILES=main` applied to the
`name` class) left the other scenarios' outputs and traces byte-identical
between the two runs. Every number below is the same in both runs except
`addresume`'s, which is the second run's. The second experiment's state is
`failure` only because `run.sh` looked for the mutation's torn ticks with
a pattern that could not match (fixed after it ran); its output holds the
torn ticks. macOS is the Mac of the container entry (APFS), without the
shim, so there each scenario runs its control point only.

| Case | Result on v5 | Where |
|---|---|---|
| Shim self-test (`shimtest`) | Every class logged, including a preallocation (`mode=0x1(KEEP_SIZE)`), a punch (`mode=0x3(PUNCH_HOLE\|KEEP_SIZE)`), `rename`, `linkat`, `unlink` and a directory `fsync`; `short` at a 1,000-byte `pwrite` left a 500-byte file and a `SHORT=500` line | ext4 |
| `seal`, `FAULT_MODE=short` | 81 of 81 pass. The trace counted 5,390 calls, the same as at fd5f378. 53 points left a torn final write (the file ends where the half write ended): 39 in the `-wal` during the seal's frames, 14 in the archive during the autocheckpoint. v5 recovered from every one: no acknowledged tick missing, `verify(Full)` clean, next writer ok | ext4 |
| `addresume` (F8) | Fails. 24 points (the 23 calls of the window and the control); 15 fail. `add_source` is four commits, each ending in a `-wal` `fsync` (calls 5, 8, 11 and 14): the source, its session entry, its heartbeat interval and beat, then `encoder`. A kill from call 5 to call 13 leaves the added source without the parts whose commits had not reached their `fsync`. `resume_source` is three commits (`fsync` at calls 17, 20 and 23): `complete = 0`, the session entry, then the beat (`start_heartbeat`). A kill from call 17 to call 19 leaves `complete = 0` with one session entry; from call 20 to call 22, both with the beat not raised. A kill at a commit's `fsync` keeps that commit, because its frames are already in the `-wal`. No acknowledged tick is missing at any point. (The first run's check did not test the beat and reported 12 failures, calls 5 to 13 and 17 to 19) | ext4, second run |
| `tick2` (F13) | The two-source ticks pass: 894 of 894 kill points, every tick in both sources or neither, since `wal_tick` is one commit. The unknown-source tick fails: the known source's 4 rows are written and `wal_tick` and `sync` both return `Ok`, so no error names the source. The `tick2-split` mutation (each source's rows as their own commit) reports a torn tick at 639 of 1,292 points | ext4; the unknown-source result also on macOS |
| `refused-open` (F1) | Fails. The thread's `File`, `sniff` and `Archive::open` succeed. `ArchiveMut::open` and `Writer::open` from the writer's process are refused with `InUse`, and so is `ArchiveMut::open` from a second process, but that refused open deletes the live `-wal`. The shim counted 213 calls in the second process on the archive's files (a `-wal` `fsync`, a directory `fsync`, 208 page writes to the archive, a truncate, an `fsync`, then an `unlink` of the `-wal`); the count spans both of its opens. A temporary size print between the two opens (macOS, not committed) shows the `-wal` gone (from 2,570,912 bytes) and the archive grown from 86,016 to 913,408 bytes once `ArchiveMut::open` has returned `InUse`. The second process's `Writer::open` then fails with "failed to read application_id: disk I/O error". At that open the `-shm` (32,768 bytes) is present and the `-wal` is absent; the failed open leaves a 0-byte `-wal`. That the error comes from the writer's wal-index in the `-shm` naming frames the new `-wal` lacks is inferred; SQL was not traced. Of the 100 ticks the writer acknowledged after it (101 to 200), 158 to 200 are missing (172 rows). A third experiment, 01a23e03-370d-7107-4343-b8c082017720 (probe at 0f1302c, which adds a positive control: tick 100's commit counted under the armed shim; run in the host's `/tmp`, not on the loop device), gave the same 213 calls and missing ticks, with 15 calls counted for the control tick; with a shim file that exists but does not load, the same run fails on the control | ext4; macOS, 4 of 4 runs, the same ticks missing |

What it shows:

- **The harness changes work against v5.** The `short` mode leaves torn
  final writes, the new call class appears in a trace (the `refused-open`
  trace's directory `fsync` and `unlink`), and the `fallocate` mode appears in
  the self-test's log. No v5 trace held a `fallocate`, rename or link call.
- **v5 fails rows F1, F8 and the unknown-source half of F13**, as the audit
  findings say. F1's loss comes from a second process's `ArchiveMut::open`,
  which is refused with `InUse` and still deletes the live `-wal`.
  Because the thread's `close()` in the writer's process released the
  writer connection's SQLite lock, `open_with_cache`'s exclusive read takes
  the lock and passes the header check, and turns SQLite's close checkpoint
  back on (`src/archive/sqlite.rs` at 9a5fd14, near line 952);
  `wrap_locked` is then refused by the `-lock` flock; dropping the
  connection checkpoints the `-wal` into the archive and unlinks it. The writer keeps appending to the unlinked
  `-wal`. The archive grows once more, at tick 157's commit (from 913,408 to
  1,380,352 bytes, macOS), which copies ticks up to 157 into it; ticks 158 to
  200 exist only in the unlinked file and are lost at the kill. Tick 157's
  commit takes the writer's unlinked `-wal` past `wal_autocheckpoint`
  (1,024 frames, 4 MiB at 4,096-byte pages, `WAL_AUTOCHECKPOINT_BYTES`): a
  temporary `fstat` of the writer's unlinked descriptor (macOS, not
  committed) read 1,019 frames before that commit and 1,026 after. That
  file then stays at 4,227,152 bytes through tick 200, because the
  restarted `-wal` reuses it from the start.
- **Not run:** xfs; `refused-open`'s variant without the second process,
  which would say whether the thread's opens alone lose ticks.

## 3. What v6 gives that a fixed v5 cannot

Each item says whether it rests on a measurement, on a documented property
of SQLite or the platform, or on nothing yet.

| What v6 gives | Fixed v5 | Evidence |
|---|---|---|
| One file in every state: open, crashed, being read | Four files while a writer runs or after a crash (archive, `-wal`, `-shm`, `-lock`); two after a clean close (archive and `-lock`, which is never removed: `src/archive/lock.rs:22-25`). No fix changes that: every SQLite journal mode leaves a sidecar or gives up one of a durable commit per append, a valid file at every instant, and reads while the writer commits (container entry, "Why SQLite cannot be configured into one file") | documented SQLite behaviour |
| A crashed archive keeps its committed rows in the one file | A crashed archive's newest commits are only in `-wal`. The probe's mutation run deletes the `-wal` after the kill and loses the 80 rows (20 ticks) committed after the last checkpoint (section 2) | measured, macOS and Linux |
| A plain copy of a stopped or crashed archive is valid with no sidecar to miss (FORMAT-v6 §11.1). A live one still needs `snapshot_into`: §11.1 says a `cp` of a live v6 archive can be unopenable | The archive file alone lags the newest commits by up to 10 s or 4 MiB of pages, and a `cp` that overlaps a checkpoint can copy pages from both sides of it. The supported copies are `vacuum_into` and `serialize`. `open_bytes` (the browser reader) takes one file, so a live or crashed v5 archive must be copied through dendro first; a finished one is one file in both formats | v6: specified, not measured. v5: from the WAL design; the torn copy is not reproduced here |
| Readers on a network filesystem | Not supported: WAL needs shared memory on one host (sqlite.org/wal.html; DESIGN.md:36) | v5: documented. v6: whether NFS or SMB shows appends in order is not measured (container entry) |
| Finding 1 without caller rules: `flock` on the archive, no POSIX locks | The four caller rules in section 1 stay | structural; v6's side not built |
| A reader cannot grow the file | A reader holding a snapshot stops the checkpoint resetting the `-wal`, which grows without bound while it is held (the audit measured 133 MB). `journal_size_limit` (finding 4) truncates only after the reset | v5: measured by the audit. v6: by construction (FORMAT-v6 §10) |
| Tick commit cost on Linux | Unchanged by the fixes: none touches the tick commit (finding 4 truncates at a `-wal` reset, not per commit) | measured for the probe's log arm only: 3.6% faster on ext4 and 4.0% on xfs (G1, Debian 13 guests on loop devices; floors 20 and 41 us). The full v6 writer is the v6 measurement's W1, not measured |
| Tick commit cost on APFS | Unchanged with finding 11 option b or c; 19x slower with option a | log arm 3.1x faster with plain `fsync` on both (G1). v6 with `F_BARRIERFSYNC` not measured |
| A seal writes its segment once | A seal writes the segment into `-wal` and again into the archive at the checkpoint | from the design; the v6 measurement's W2, not measured |
| Catalog open time | With the covering index (finding 18) catalog reads are index-only; the plan is checked, the time is not measured. The audit measured 1,034 page misses for 8,000 segments without it, on a synthetic file | v6: not measured (the v6 measurement's R1, R2). v5 fixed: not measured |
| Space under retention | `auto_vacuum=INCREMENTAL` with a reclaim pass; bounded at the high-water mark between passes | v6: the probe's G2, 1.0625x of the working set with 16 MiB chunks, synthetic records. Neither measured on a real recording (the v6 measurement's S2, S3) |
| Less code to maintain | Smaller: the v5 container is 6,826 lines at fd5f378 (`src/archive/sqlite.rs` 5,942, `src/archive/sqlite/documents.rs` 805, `src/archive/lock.rs` 79), and the fixes add about 270 | v6 adds a container that is not written (its draft specification is 1,058 lines) and keeps all of v5's: in the draft, FORMAT-v6 §14.2 (superseded) has a v6 build read v4 and v5 and keep writing them in place (resume, metadata edits, compaction, retention) until at least the dendro release rezolus 7.0 pins. Line counts measured; v6's size not |

In the draft (superseded; see the banner): the last row has a consequence
beyond size. Under the draft's FORMAT-v6 §14.2, a v6
build keeps writing v5 archives for the whole 6.x line, so findings 1, 2, 3,
4, 10, 12, 14, 17 and 18 apply to that code under the draft's plan. The
audit's Disposition left them unfixed on the premise that the SQLite path
would be replaced. The draft's §14.2 kept it, writes included.

## 4. A fixed-v5 arm for the v6 measurement's criteria

> Not adopted: the owner adopted v6 on 2026-12-02. The container entry's Gate 1 uses this entry's probe, and its Gate 2 compares v6 with v5 at fd5f378. No fixed-v5 arm is run.

The criteria (container entry on the unmerged format-draft branch at 89f198f,
"Design criteria" section) compare v6 with "today's v5". Several of the
v5 numbers they gate on are moved by audit findings: S2 counts the `-wal`
in v5's bytes on disk, and finding 4 leaves it at its high-water size (the
audit saw 21,218,032 bytes after one 20 MiB seal); R1 and R2 time
`read::catalog`, which finding 18 makes read one table page per segment;
S3 and W1's timer iterations include retention, which finding 17 makes read
one page per segment; and on APFS, W1 compares a v6 with a stated
power-loss bound against a v5 whose claim (finding 11) is not met. A v6 that
passes against those numbers may pass only because of bugs the reject arm
fixes anyway.

This entry does not edit the format draft's branch. The suggested edit, against the
criteria as they stand at 89f198f:

**In the section's opening paragraph,** replace "compares v6 against
today's v5" with "compares v6 against v5 with the storage audit's
container-level findings fixed (fixed v5), with today's v5 reported beside
it".

**In "Method common to every criterion", "Arms in one binary",** replace
"keeps the v5 code it starts from (0.8.4-alpha.0 at fd5f378) unchanged and
adds v6 beside it" with "starts from 0.8.4-alpha.0 at fd5f378, applies the
fixed-v5 patch behind a test-only switch, and adds v6 beside it", and let
the switch at create take `DENDRO_FORMAT=5|5u|6` (`5u`: v5 with the patch
switched off).

**In "Method common to every criterion", replace the "Three v5 arms" bullet
with:**

> - **Three fixed-v5 arms, and one unfixed.** The v5 arms (`v5a`, `v5b`,
>   `v5c`) run v5 with the storage audit's container-level fixes, as costed
>   in `docs/journal/2026-12-02-fixed-v5-reject-arm.md` section 1: findings
>   1 (lock before checkpoint-on-close), 3, 4, 10, 12, 14, 17 and 18, and on
>   APFS finding 11 option b (`checkpoint_fullfsync`). `DENDRO_FORMAT=5`
>   selects fixed v5. A fourth arm, `v5u`, runs v5 at fd5f378 unchanged. It
>   is reported beside every criterion and gates none, so the difference
>   the fixes make is shown apart from the difference the format makes. The
>   reference and floor are taken over the three fixed arms. Where a
>   criterion's prediction or refutation names v5, it means fixed v5.

**In "Inputs", I4:** the three copies are made from a `v5a` recorded by the
fixed build, so they carry the covering index from creation. The
`vacuum_into` layout control is made with finding 3's fix, so it is a WAL
file like its source.

**In W1, on APFS:** gate v6 (`F_BARRIERFSYNC` per commit, `F_FULLFSYNC` every
`DURABLE_INTERVAL`) against fixed v5 with `checkpoint_fullfsync`, the
arms with comparable power-loss bounds (about 10 s of commits; v5's holds
only absent a held reader snapshot). Report
v5 with plain `fsync` beside it. Report per trial the number of `-wal`
truncations (finding 4).

**In S2:** report `v5u`'s `-wal` allocated bytes at every sample beside the
fixed arms', as the measured cost of finding 4.

**In "Correctness first", add:**

> 6. **The crash probe passes on both formats.** The probe in
>    `docs/journal/2026-12-02-fixed-v5-reject-arm/crashprobe` runs its
>    `create`, `seal`, `vacuum` and `ioerr` scenarios against v6 and against
>    fixed v5, on ext4 and xfs, with SIGKILL at every sync and truncate call
>    and at least 80 points per scenario. Its `checkpoint` scenario counts
>    writes to the archive file only, which in v6 is every write, so on v6
>    it is replaced by kills during an index record and during a punch
>    (item 5). Its `twouser` cases run against both. An archive that loses
>    an acknowledged tick, fails `verify`, or refuses the next writer fails
>    the format, whichever format it is.

**In "Prototype scope", Must, add:** the fixed-v5 patch for the v5 arms,
about 270 lines (section 1 of this entry), on the prototype branch. If the
owner decides to fix the findings on `main` regardless (section 3, last
row), the prototype takes them from there instead. For correctness item
6, also: `verify(Full)` on v6 (moved from "May leave out"), and the public
calls the probe makes (`Writer::single`, `SourceWriter::evict_before`,
`Writer::resume_source`, `Writer::finalize_single`, and
`ArchiveMut::insert_segment` for its mutation control).

**In "The verdict", add a paragraph:**

> Timing and space criteria cannot show the properties only v6 has: one
> file in every state, finding 1 with no caller rules, readers that cannot
> grow the file, and readers on a network filesystem (the last not yet
> measured on v6). The verdict lists them beside the criteria. A GO against
> fixed v5 means v6 costs no more than the fixed reject arm; a NO-GO means
> those properties would cost what the failing criterion measured, and the
> owner decides whether they are worth it.

## 5. Recommendation

> Superseded 2026-12-02: the owner adopted v6; v6 builds write v6 only and convert v4/v5 on open. The failure cases here become v6's resilience tests.

**Keep v5 with the section 1 fixes, and ship 6.0.0 on schema 5, unless
the v6 measurement, run against the fixed-v5 arm of section 4, finds v6 ahead on
Linux in the read and space criteria (refutation 1 below).** The properties only v6 has (section 3: one file in every state,
finding 1 without caller rules, readers that cannot grow the file) are the
case for it. Whether they are worth a new format before 6.0.0 is the
owner's call, and the evidence below is what that call would rest on.

The evidence, and what each part rests on:

- Every container-level finding has a fix on v5 that needs no format
  version: about 270 lines in two files (section 1, from reading the code at
  fd5f378; no patch written). Finding 1 keeps four caller rules (section 1),
  and finding 11 needs a decision whose cheapest durable option is the same
  bound v6's draft offers.
- On Linux, 752 SIGKILL points during seals, checkpoints and
  `incremental_vacuum` (376 each on ext4 and xfs, plus 12 control kills
  after the windows), 14 single-EIO runs and 8 EIO-then-SIGKILL runs lost no acknowledged tick and left no file that failed `verify` or refused
  the next writer (section 2). The failures seen were all findings the
  audit already had, each with a section 1 fix or a writer fix: a kill
  during create left an unusable file (finding 10), persistent EIO dropped
  acknowledged ticks (finding 5, writer logic that v6 must also fix), and
  the `immutable=1` fallback read corrupt pages (finding 2). These are
  process deaths, not power cuts.
- The measured commit-cost gain of v6 on Linux is 3.6% (ext4) and 4.0%
  (xfs), for the probe's log arm and not the full writer (G1). The 3.1x
  gain is on APFS. rezolus also records on macOS (the readiness entry's
  5.29.2 fixtures came from a macOS agent); I don't know how much recording
  happens there.
  I don't know the size of v6's gains in catalog open, scan or space: none
  is measured against either v5 (the v6 measurement's R1–R4, S1–S3).
- Adopting v6 does not remove the v5 code or its findings. In the draft
  (superseded), FORMAT-v6 §14.2 keeps v4 and v5 read and write paths for the 6.x line, so the section 1
  fixes are needed under both decisions, and v6 adds a second container to
  maintain. It also makes rezolus, metriken-storage and systemslab's
  pinned reader move to a new format before 6.0.0 (rezolus readiness,
  decision 18).

**What would refute this recommendation:**

1. The v6 measurement, with the fixed-v5 arm, finds v6 better than the fixed-v5
   reference by more than T (the larger of the floor and 3%) on ext4 or xfs
   in R1, R2 or R3, or uses less space in S2 or S3 by more than the floor
   plus 5%. Then v6 buys measured performance on Linux beyond the
   single-file property. W1 is left out on purpose: G1 already put the log
   arm 3.6% and 4.0% ahead on Linux, above the 3% minimum effect, and at a
   1 s recording interval a tick commit of 16 to 19 ms (the guests' figure)
   made 4% faster saves under 1 ms a second. A W1 win of that size does not
   change whether a recorder keeps up. A p99 win does count here: v6's W1
   tick p99 below fixed v5's by more than T on ext4 or xfs, where fixed
   v5's p99 exceeds the tick budget the writer's comments plan for (about
   46 ms, `src/writer.rs:89`, `:3449`).
2. A fault on fixed v5 loses an acknowledged tick, leaves a file that does
   not open or fails `verify`, or refuses the next writer, by a mechanism
   no section 1 fix addresses. None did on the cases run here (section 2);
   power loss and Linux's real `fsync` error behaviour were not staged.
3. A caller that cannot follow finding 1's rules: a process that must hold
   a writer and read the same file through `std::fs` or another SQLite.
   rezolus's live viewer was one and was changed (iopsystems/rezolus#1776);
   if another such caller is found and cannot change, finding 1 is not
   fixable on v5 for it.
4. The owner states that one file in every state (open, crashed) is a
   requirement. No v5 fix provides it (section 3, first two rows), so the recommendation then reverses to adopting v6,
   subject to the v6 measurement's criteria.

If the owner wants the decision made on measurement alone, the measurement
that decides it is that measurement, with section 4's arm: v6 passing every criterion
against fixed v5 and winning at least one Linux read or space criterion by
more than T supports adopting v6; v6 passing with no Linux win means the
properties only v6 has (section 3) are the whole case for it.

## Not covered

- Power loss, on any platform. Every kill here leaves the page cache intact.
- Linux's own behaviour after a failed `fsync` (dirty pages dropped, the
  retry reporting success). The shim fails the call without running it;
  a device that fails writes (`dm-flakey`) would test the kernel path.
- macOS. The shim is Linux-only (it names files through `/proc/self/fd`).
- None of the section 1 fixes is written. Sizes are estimates from reading
  the code. The finding 10 fix's reliance on a hot journal rolling a file
  back to an empty database is untested; once the fix is written, the
  `create` scenario is its test.
- That the second commit in the `vacuum` trace is the reclaim is inferred
  from its position, not logged.
- The covering index's effect on catalog open time, and its build time on a
  large existing file.
- Finding 1's two-process reproduction was not rerun on Linux; the audit
  reproduced it on macOS, and the mechanism (POSIX lock release on `close`)
  is the same on Linux.

## Outcome

Superseded. The costing and the Linux runs are done and stay as the record
of where v5 fails. The owner adopted v6 on 2026-12-02, so the fixed-v5 arm
of section 4 is not needed and the recommendation is not followed. A v6 build opens
a v5 file only to convert it: through `Archive::open`'s read open (which
`rewrite::copy_forward` also uses), or read-write under SQLite's exclusive lock for an in-place conversion, which
runs recovery and a checkpoint and sets `user_version` to 1004 or 1005
(FORMAT-v6 §14.1, §14.2). It has no v5 write path. Of the section 1
findings, 2 and the read-handle part of 1 (the close-time checkpoint in
`Drop for Archive`, `src/archive/sqlite.rs:2808-2820`, which takes no
`-lock`; row 1) reach that read path. Finding 12 does not (corrected
2026-12-03): `Archive::open` holds its read-only connection while it opens
the finished-read handle (`src/archive/sqlite.rs:1019-1036`), so that
handle's failed close cannot take the lock a checkpoint needs. §14.2
narrows 2 to the cases it lists, and keeps the close-time checkpoint
(FORMAT-v6 §14.1).
§14.2 lists finding 1 as write-path only; this part of it is not in that
list, no Gate 1 row tests it, and whether the copy-forward's read keeps
the checkpoint is an open question for the copy-forward's implementation. 17 and 18 affect only how long the
conversion's read takes.

Decided (tech lead, 2026-12-03): v5's write path gets none of the section 1
fixes on `main`, which is the v6 line. Finding 2 is handled in the
copy-forward's read open (FORMAT-v6 §14.2). dendro 0.8.x keeps the v5 write
path; a fix goes on a 0.8.x maintenance branch cut from v0.8.3 only if a
consumer that writes v5 archives needs another 0.8.x release. Finding 11
(Apple durability) is about that write path. v6's proposal, which the owner
has not yet confirmed, is FORMAT-v6 §7 (`F_BARRIERFSYNC` per commit,
`F_FULLFSYNC` at close, at finalize and at least every 10 s).

