# Changelog

Notable changes per release. This file follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); this crate follows
[Semantic Versioning](https://semver.org/spec/v2.0.0.html), with the caveat
that while the major version is 0 **any minor release may break**; see
*Before 1.0* below.

The minor is where a break goes, and that is Cargo's rule rather than a
preference: `dendro = "0.1"` resolves to `>=0.1.0, <0.2.0`, so every `0.1.z` is
compatible with every other and a patch release reaches existing callers on
their next `cargo update`. A removed public item therefore goes to `0.2.0`, not
`0.1.1` -- otherwise the break arrives as an upgrade nobody asked for.

The reasoning behind a change lives in [`docs/journal/`](docs/journal/README.md),
one entry per effort. This file says what changed; the journal says why, and
carries the measurements.

## Releasing

A release is one pull request and two workflows. The pull request, titled
`release: prepare vX.Y.Z`, sets `version` in `Cargo.toml`, renames the
`[Unreleased]` section below to `[X.Y.Z] - YYYY-MM-DD`, and adds a new empty
`[Unreleased]` above it. Merging it runs `tag-release.yml`, which checks that
the commit names the manifest version, creates the tag `vX.Y.Z`, and pushes
the next development version (`X.Y.(Z+1)-alpha.0`) to `main`. The tag runs
`release.yml`, which runs the checks CI runs, publishes the crate to
crates.io, and creates the GitHub release with this file's `[X.Y.Z]` section
as its notes. A version with no section here is refused. If that run fails,
fix the cause on `main` and run `release.yml` by hand with the tag as its
input; a tag push runs the workflow as it was at the tagged commit, so a fix
cannot reach a failed release any other way.

A prerelease (`X.Y.Z-alpha.N`, `X.Y.Z-rc.N`) is a pull request that sets
`version` in `Cargo.toml`, renames `[Unreleased]` to
`[X.Y.Z-alpha.N] - YYYY-MM-DD` and adds a new empty `[Unreleased]` above it,
then an annotated tag `vX.Y.Z-alpha.N` on the merged commit, pushed by hand.
The squashed commit's title must not be `release: vX.Y.Z-alpha.N` or
`release: prepare vX.Y.Z-alpha.N`, and its message must not contain
`release/vX.Y.Z-alpha.N`; either makes `tag-release.yml` tag it and push
`X.Y.(Z+1)-alpha.0` to `main`. `release.yml` runs the same checks as for a
release, including `cargo publish --dry-run`, and creates a GitHub
prerelease, but does not publish to crates.io.

## [Unreleased]

### Added

- Readers open version 6 files laid out in fixed regions, the layout 0.9.0
  will write (FORMAT-v6-regions, still a draft): a file whose header sets
  bit 0 of its `reserved` field and gives `region_bytes`. `Archive::open`,
  `Archive::open_bytes`, `refresh` and `verify` read such a file, and a
  read of an item in a region the writer freed or reused under the handle
  returns `Error::Evicted`, never another item's bytes. An `Index` may
  name parts (the `Parts` section): source metadata and segment entries
  kept in cold regions, which open, `refresh` and `verify` read and merge
  into the catalog. A refresh, and the open a refresh makes after the
  writer changes region, do not read again a part the handle has read
  while its region still holds the `seq` and nonce it was read under. A
  damaged part, a part whose region was freed or reused while an `Index`
  in the newest head region's log names it, or a live entry of a part
  that names a segment in such a region, makes the open `Error::Corrupt`;
  a dead entry's references are not followed, so a part that names
  segments dropped since, in a region freed since, opens. An open whose
  parts cost more than eight times the file's length plus 1 MiB to
  read, check and merge is `Error::Corrupt`, with an error that says so;
  an earlier `Index` of the log whose source ids, stream ids, inline
  segment keys and `Parts` entries, less the keys a metadata part's
  entry lists as removed, equal those of an `Index` already checked is
  not checked again, so cycles that append rows, change metadata or
  remove keys of a metadata part, and change no source, stream, segment
  or part body, do not add to that cost. The newest `Index` is always
  read, merged and charged.
  `verify` at `Depth::Full` also reports a part that is not the one blob
  of a `Blobs` record in a cold region, for each distinct part reference
  an `Index` of the newest head region's log names. A `Parts` section that does
  not decode, one of no bytes included, is `Error::Corrupt`, and one that
  names no part is accepted; earlier builds of this reader refused any
  `Parts` section with `Error::UnsupportedFeature`. A region
  header of a later layout (a `role` above 2) and a part of a kind this
  release does not know are refused with `Error::UnsupportedFeature`.
  Readers apply the cleaning operations `MoveBlobs`, `CarryCallerRows`
  and `CarryDocument` (FORMAT-v6-regions §R7.8): a segment's data or
  caller index read from a copy in a cold region, a name's caller rows
  and a document's body restated in a later record. An operation whose
  target does not exist or whose copy is not the blob it replaces is
  `Error::Corrupt`, as is a log that ends with a segment read from a
  region freed since; a view held from before a move reads the old copy
  until its region is freed, then reports the read as evicted. `verify`
  at `Depth::Full` checks each moved blob through the reference that
  names it. A linear file holding one of these operations is refused as
  one holding any unknown operation with the high bit set.
  A synced read, which a publisher makes, leaves out a last commit that
  neither a record after it nor a later head region's `prev_end` shows
  synced, and reads the state before it, also when the marker after the
  commit before it was lost (FORMAT-v6-regions §R8.1, "A synced view's
  cut"); `verify` of a view whose last marker is lost later, with a commit
  after it, reports `LostSyncMarker`.
  By default every writer still writes
  the layout of the earlier 0.9.0 prereleases, and `ArchiveMut::open` and
  `Writer::open` refuse a region file with `Error::UnsupportedFeature`.
  Files of the earlier layout read as before.
- A reader of a region file that is overwritten in place under it
  returns `Error::Evicted` from `refresh` and from a synced read. This
  covers an earlier copy of the same file restored over it,
  and another file copied over it. A blob read under a held view returns
  the blob when the copy holds it at the same range, and `Evicted` when
  it does not. A copy that lacks only records a failed sync can drop at
  the end of a plain view is read without an error, as those dropped
  pages would be: the view's last commit when no marker follows it, or
  an `Index` at the view's end, and the marker before either. Once a
  writer has opened a restored copy and gone on, the file can hold no
  trace of the restore (a copy of a cleanly closed file written past the
  view's last record, or one whose regions that showed it were freed);
  a refresh of the handle then reads the copy's history without an
  error. After `Evicted`, open the path again rather than retrying on
  the handle (FORMAT-v6-regions §R8.2, "A file overwritten in place").
- `ArchiveMut::create_with_layout` and `ArchiveMut::open_with_layout`
  with `archive::Layout::Regions { region_bytes }` (or `Layout::regions()`,
  8 MiB regions) write the region layout: create, filling a region with
  the zeros ahead inside it, region changes with retries at another
  position after a failed header, leaving a region after a failed write or
  sync, the writer open after a clean or unclean end, and close. Unstable
  until the region layout becomes the only one; the default,
  `Layout::Linear`, is unchanged. A linear writer refuses a region file
  and a region writer a linear file, with `Error::UnsupportedFeature`.
  An `Index` whose inline size would exceed the smaller of a quarter
  region and 2 MiB moves entries into parts, written and synced to a cold
  region before the `Index` that names them: the oldest segments first,
  one source at a time, then metadata, largest first, each part only
  when it makes the `Index` shorter. Later `Index`
  records name a part again with the `dead` bits of the segments dropped
  or replaced since and the metadata keys patched or removed. A part is
  named no more when all of it is dead, or when half or more of its
  entries are dead not counting those older than its oldest live one
  (a metadata part: when its removed keys and the inline map over it
  exceed half of it); its live entries then go back inline, and into a
  new part only if the `Index` would still exceed that size. Every
  region an `Index` in the head region's log names, by a part or an inline reference, stays in use
  until the next region change, and so does a cold region holding parts
  synced for an `Index` not yet written. The writer changes region
  before an `Index` in the head region would take what its region's
  `Index` records cost a reader to read, check and merge parts past half
  the limit the reader sets, so an open does not refuse the file for the
  cost of its parts. A failed sync of parts, of a cold region's header,
  or before a free, leaves the head region as a failed commit does when
  a record there, such as an owed sync marker, is not yet synced, and a
  cold region left after a failed part or header counts toward the cap
  on regions left after failures; once the writer stops at the cap, an
  `Index` on request is refused as a commit is. `verify` at
  `Depth::Full` checks a cold region only up to the end the newest
  `Index` gives it, and a cold region no `Index` lists up to its first
  record that does not check, so a part torn by a power loss before its
  sync, which nothing names, is not reported. A writer open adopts a
  file whose `Index` names parts. After each commit's sync the writer
  runs a cleaning pass (FORMAT-v6-regions §R7.4): while the bytes of the
  regions in use exceed 1.2 times the live bytes, it cleans, of the closed
  regions in use when the pass began, the one with the fewest live bytes,
  if they are at most half of what it holds and of what an empty region
  can hold beside its `Index`, restating its rows,
  segment blobs, caller rows, document bodies and `Index` parts in the
  head and a cold region. A cleaned region is freed once no `Index` in the
  head region's log names it, usually at the next region change. A
  failed write or sync of a cleaning ends the pass, and so does a failed
  write after one of a cleaning's commits (its sync marker), before the
  cleaning's next call; a failure in the frees a region change makes
  inside the pass does not, unless it leaves the head region. One pass
  consumes at most two regions or positions. A cleaning that is refused
  (rows of one stream or name that do not fit one commit, checked for
  every stream and name before any row is read; a document revision that
  cannot be restated; a row, body or blob that does not match its CRC)
  still moves the victim's other items, in the same step and the later
  ones, and leaves in the region the items refused and its parts; later
  passes do not choose it again until the next region change, and the
  same holds after a read that fails. A cleaning reads the framing and
  meta of a record holding many caller names' rows once to check their
  carries fit and once for each batch of names it carries, not once for
  each name. A cleaning's failures are
  counted apart from the caller's and never stop the writer; no pass
  runs while they pass the cap's limit within an hour, after a failed
  pass on a full volume or one that met a failed growth of the file
  until the next region change, or while the next `Index` does not fit
  an empty region. Carries are grouped into commits of at most 4 MiB,
  half a region, or the room beside the newest `Index`, whichever is
  least, read one at a time; a group that is refused is committed one
  operation at a time. The writer frees a left head region or cold region that nothing
  keeps while it runs, as well as at a writer open and after a failed
  header; a punch queued for a region is dropped when its position is
  freed or reused. A `MoveBlobs` whose commit would not fit is refused
  before any blob is written. The background `Writer` has no layout option
  yet. An `Index` larger
  than an empty region with what can move in parts moved cannot be
  written: the first commit that needs a region change after that is
  refused with nothing written, and so are every later commit and close,
  in this handle and after a writer open. The file stays readable. A
  commit larger than an empty region less the last `Index` written (or,
  when that leaves no room, the next `Index` with what can move in parts
  moved) is refused and is not written, including in the first commits after a writer open of
  a cleanly closed file; when the catalog grew since the last `Index`, a
  region change is made first.
  A writer open returns the error when its read of the newest `Index`
  fails.
  A writer open zeroes and syncs the header block of a last region that
  the file holds only in part, which a power loss leaves when it keeps a
  region header's write and loses the growth of the file before it, so
  the header cannot read again beside a later header with its `seq`; the
  open fails when that write or sync fails.
  A region writer refuses `ArchiveMut::rebase` with
  `Error::UnsupportedFeature`. It converts a v4 or v5 file in place, as
  `ArchiveMut::open` does, to a region file (`Error::ReadV5Disabled`
  without the `read-v5` feature); a v4 or v5 file with a blob that does
  not fit a region, such as a 9 MiB segment at the default 8 MiB
  regions, is refused and left unchanged, and a larger `region_bytes`
  converts it. `Archive::snapshot_into` and
  `Archive::serialize` of a region file write a region file of the same
  `region_bytes`, with each head region filled before the next, and run
  no cleaning pass; a linear file still gives a linear file. Into a region file, these copies, the
  conversion and `rewrite::copy_sources_into` and
  `copy_sources_into_as_copies` write rows first, segments in order of
  their last timestamp, and documents last, and a copy of a region file
  reads its blobs ahead, oldest region first, up to 256 MiB, each
  released when the copy uses it and the rest when the copy returns. A
  copy of a region file is whole regions, at least one, and is refused,
  writing no file, when a segment, a document or one row (a caller row
  with its name) that filled most of a source region no longer fits
  beside the copy's `Index`, which holds the rows and clock offsets
  copied before the segments, or when many small caller rows, each
  operation of which adds an entry to the `Index`, no longer fit. Into a
  region file, `snapshot_into`, `serialize` and the conversion write the
  rows of one stream or one name in operations of at most 256 KiB of
  rows, each row counted with 36 bytes of meta and the operation's name
  not counted, or of fewer rows when an operation fits neither the head
  region nor an empty region beside the `Index`, or of one larger row;
  `copy_sources_into*` stage the rows of one stream or one name as one
  operation.
  `copy_sources_into` into a region file is one commit, as into a linear
  one, so a copy larger than a region is refused with nothing written.
  Behind `test-support`: `ArchiveMut::create_with_layout_and_faults` and
  `ArchiveMut::open_with_layout_and_faults`, and `DENDRO_TEST_LAYOUT=regions`
  (or `regions:<MiB>`), under which `ArchiveMut::create` and
  `ArchiveMut::open` write the regions layout.
- `SpaceStats::regions` (`RegionSpaceStats`): for a region file, the
  region size, regions in the file and in use, live and in-use bytes,
  regions left after a failure, failed punches, held positions, the
  regions cleaned and the live bytes their cleanings moved, and the
  regions that wait to be freed, whose cleaning was refused, or that hold
  a stream's `rows_from` or `carry` record.
  On a region file `SpaceStats::live_bytes` is the writer's live count,
  `log_bytes` the file offset where the head region's log ends, and
  `block_size` the filesystem block. Unstable, like the layout.
- Behind `test-support`: `archive::RegionFixture`, a writer of region files
  in memory for tests of the readers. It is not part of the API and can
  change in any release.

### Changed

- `rewrite::copy_sources_into` and `copy_sources_into_as_copies` start
  again when a blob they read is gone under the reader
  (`Error::Evicted`), with nothing staged from the run that met it, three
  runs in all, as `Archive::snapshot_into` does (FORMAT-v6.md §11.3); and
  they stage every source's rows before the segments, which go in order
  of their last timestamp, then the stream bounds and documents. Inside a
  caller's `Archive::read_snapshot`, these copies and `snapshot_into` and
  `serialize` run once and return `Error::Evicted`, rather than open the
  file again and move the caller's view.
- FORMAT-v6.md §14.6 now states the rule for the four reserved fields of a
  version 6 file's header: a reader refuses a file with a non-zero value
  in any of them with `Error::UnsupportedFeature`, and a later 6.x may use
  a bit of the `reserved` field after `format_version`, in a new file
  only, to lay out everything after the header differently, without a
  version 7. Every 0.9.0 prerelease already refuses such a file, so none
  misreads one. The error now names the value it found. Files this release
  writes are unchanged. Bit 0 of the `reserved` field now means the region
  layout (above), and only bits 1 to 15 are refused.
- A v6 commit no longer copies the writer's whole in-memory catalog (every
  source's metadata and every live row) to check it before writing, nor a
  second time when the previous commit's sync marker was still owed. Since
  0.9.0-alpha.1 a commit through a transaction made at least two such
  copies, so its cost grew with the metadata and live rows held rather
  than with what it changed. One copy remains, made when a transaction
  starts. Files written and errors returned are unchanged.
- `ArchiveMut::insert_wal_rows`, `insert_wal_rows_batch` and
  `Transaction::insert_wal_rows` refuse a row at or below its stream's
  newest row, sealed or live, with the new `Error::OutOfOrder`; none of the
  rows of that call is written, and the single insert and the batch write
  nothing. Before, such a row was written (live when above the stream's
  floor, and then never shipped as a live row by a replication publisher
  already past it), except at a live row's timestamp, which was refused
  with `Error::Message`. The comparison is with the archive before the
  commit, so rows may arrive in any order within one commit, and `Writer`
  is unaffected. Deleting a stream's newest segment and inserting rows at
  or below its end in one transaction is now refused: use two commits
  (when the stream has no newer live row), or insert a replacement
  segment. The stream's recorded bound is not checked, so after
  `delete_segment` removes the newest segment a later commit can still
  insert a live row that a publisher has passed and will not ship as a
  live row.

### Fixed

- A call on the `Transaction` that `ArchiveMut::transaction` hands its
  closure, and `rewrite::copy_sources_into`,
  `rewrite::copy_sources_into_as_copies` and
  `rewrite::copy_documents_into` on it, now stage nothing when they
  return `Err`. Before, such a call could leave part of its work staged,
  and a closure that ignored the error and returned `Ok` wrote that part.
  0.8.5 is affected in `Transaction::insert_wal_rows`, which kept the
  rows before the refused one, and in the copies of sources, which could
  write a source whose encoder refused, marked complete if the original
  was. In 0.9.0-alpha.1 through 0.9.0-alpha.3, for example:
  `Transaction::insert_segment` or `Transaction::insert_wal_rows` refused
  on a new stream still defined the stream; `Transaction::set_heartbeat`
  refused for a negative heartbeat still set the interval given with it;
  rows refused on an existing stream (two at one timestamp) could stay
  live in what the closure had staged, so a later row at that timestamp in
  the same closure was refused as a second live row, and a later
  `Transaction::delete_segment` of the stream failed with `Error::Corrupt`
  on an undamaged file; `Transaction::delete_segment` refused for a
  damaged live row still dropped the segment; a copy of sources whose
  encoder refused a live tail still wrote the source, marked complete if
  the original was, with the streams before the refused one whole, the
  refused stream without its live tail, and the streams after it
  missing; a copy refused for a source the destination already held
  still wrote the sources before it; and a copy of documents refused for
  a damaged revision still wrote the revisions before it. A closure that
  returns the error writes nothing, as before, and calls that succeed
  stage what they did.
- A version 6 writer's open (`ArchiveMut::open`, `Writer::open`) now
  syncs the archive's directory for every file, not only for a rebased
  one. When a create's directory sync after its rename failed, or the
  process was killed before it, a second create returned
  `AlreadyExists`, and a writer that then opened the file acknowledged
  commits in a file whose name a power loss could remove, taking those
  commits with it. The open now fails if that directory sync fails. The
  directory sync runs on unix only; on Windows it does nothing, as
  before. Affects 0.9.0-alpha.1 through 0.9.0-alpha.3.
- A version 6 reader's synced view (the one `ArchivePublisher` reads) no
  longer reports `Error::Corrupt` for an undamaged archive when the
  writer punched records while the view was opened (its first read, or a
  refresh that opens the file again). When the last record was a
  commit not yet synced, the read opened the file again cut at that
  commit, and that open could not see the length change that marks a
  record as punched under it. It now opens again after any `Corrupt`
  from that cut open, up to three times. When the last attempt fails the
  same way, it returns `Error::Evicted` (retryable) if the file's length
  moved, and `Corrupt` if it did not. Affects 0.9.0-alpha.1 through
  0.9.0-alpha.3.

## [0.9.0-alpha.3] - 2026-12-16

### Added

- `Archive::path_refused`: after a refresh, whether the path the handle was
  opened from names a file `refresh` did not move to (a plain copy, another
  archive, a v4 or v5 file) or no file. `refresh` returns `Ok` in that case
  and the handle keeps reading its own file, so a caller following a live
  archive could not tell it from a file with no new commit. A handle on a
  v4 or v5 file's copy, which never follows its path, returns `true` from
  the open; a handle from `open_bytes` returns `false`.
- Behind `test-support`: `sim`, a simulated filesystem under the v6
  reader's and writer's file calls and a deterministic harness that runs
  one writer and several readers on it, interleaved at every file call,
  with process kills, power losses, I/O errors, short writes and full
  volumes chosen by a seed or by fuzz input, and checks each read and
  crash image against a model. It is hidden from the documentation and is
  not part of the API: it can change in any release. A build without
  `test-support` makes the same file calls as before.
- `Problem::LostSyncMarker { offset }`, which `verify` reports for a version
  6 sync marker that does not check between a commit and the next record,
  which does. The marker carries no data, so nothing was lost; a power loss
  can leave it when the marker ends at or crosses a boundary of the
  device's power-fail write unit. Like any problem it
  makes `Report::is_sound` return `false`. `Problem` is `#[non_exhaustive]`,
  so a match with a wildcard arm still compiles.

### Changed

- This prerelease, and the 0.9.0 prereleases after it, are not published
  to crates.io; 0.9.0-alpha.1 and 0.9.0-alpha.2 were, and are now yanked.
  Depend on the git tag instead: `dendro = { git =
  "https://github.com/iopsystems/dendro", tag = "v0.9.0-alpha.3" }`.
  Releases are still published.
- A version 6 writer now carries live rows forward (FORMAT-v6.md §10.4)
  once the records holding only live rows exceed 8 MiB and 1.5 times what
  carrying those rows would write. Records that also hold content a carry
  does not free (a segment, a caller index, a caller-row run, a document
  or a stream's newest reset) are not counted. The previous condition, 64
  MiB and 4 times the rows' bytes, never held in a rolling buffer such as
  a 15-minute `rezolus hindsight`, whose tick records stayed live about
  300 seconds after most of their rows were sealed: about 30 MB of records
  for 7 to 9 MB of live rows. A carry rewrites live rows, so such a buffer
  now appends more bytes and holds fewer. A stream that is never sealed,
  beside streams sealed every tick, is the costly case: once its rows pass
  the floor, each carry rewrites all of them, so the writer appends a
  multiple of the bytes it would without carrying, while holding far fewer
  live. `docs/journal/2026-12-14-hindsight-carry.md` has the measurements.
  Because the file grows faster, a rolling buffer that rebases while
  writing rebases more often (`docs/journal/2026-12-14-hindsight-carry.md`
  counts them). A carry's record is now dead once it holds no live row;
  before, it stayed live until the stream's next carry or reset.
  `SpaceStats::wal_record_bytes` now counts a carry's record while it
  holds a live row; it was left out before, because it was also kept live
  by the carry.

- The background `Writer` requests a post-retention `Index` only when at
  least 1 MiB of whole blocks is punchable. Smaller amounts wait for a
  later pass or the regular index cadence, reducing repeated metadata
  writes in rolling buffers. Explicit `ArchiveMut::reclaim` calls and
  reclaim at clean close keep their previous behaviour.
  `writer::reclaim_if_fragmented`, which the `Writer` runs after each
  retention pass, now does nothing until at least 1 MiB of whole blocks is
  punchable; call `ArchiveMut::reclaim` to punch everything at once.

- A writing handle on a v6 file keeps the file longer than its log: it writes
  zeros up to the next 8 MiB past the log when an append crosses the file's
  length, so later commits overwrite blocks inside the file and their sync
  commits no change of size (FORMAT-v6.md §10.1). The file's length
  (`st_size`, `Archive::archive_bytes`, `Overview::bytes`,
  `SpaceStats::apparent_bytes`) is now longer than the log while a writer
  runs or after one was killed: by less than 8 MiB plus 4 KiB past
  the furthest byte of a record written, a failed append's included, plus
  a block for each index, failed append and writer open since the last
  append that ended past the largest length the writer had seen and whose
  sync succeeded (§10.5). After a failed append of a 16,776,824-byte
  record and a small commit, the zeros came to 25,173,376 bytes, a little
  over 24 MiB. A byte of
  the log is written up to twice: bytes inside the file's length are written
  first as zeros. Opening such a file reads the zeros after the log to find
  its end. Close truncates the file to its log, so a
  closed archive is exactly its log, except when the volume is full and
  neither truncate nor punch then truncate succeeds. Close uses the shared
  zero fallback in that case, leaving zeros after the log and still running
  the full sync. `SpaceStats` has a new field,
  `log_bytes`, the length of the log, and the space-stats line a new key of
  the same name; the rebase triggers compare the log's length, not `st_size`.
  Copies that write their index only at close (conversion, `snapshot_into`,
  `serialize`, a rebase before its rename) keep preallocating with
  `FALLOC_FL_KEEP_SIZE` instead.
  Because such a writer appends without changing the file's length, a
  reader counts a record that fails to check in two reads of the log as
  damage when the logs the two reads found end at different records, not
  only when the length differs (FORMAT-v6.md §4.2, "Restarts"). A
  0.9.0-alpha.1 or 0.9.0-alpha.2 reader counts it only when the length
  differs, so on a damaged file that a writer from this release is
  appending to it can give `Evicted` instead of `Corrupt`, more often the
  faster the writer commits.

- A writing handle on a version 6 file now writes a commit's sync marker
  before any other record that follows the commit. 0.9.0-alpha.1 and
  0.9.0-alpha.2 wrote an `Index` or a carry commit directly after a
  commit when it came before the marker, and after a marker's write failed
  wrote the next record where the marker had been. If a power loss then
  lost that record's head, bytes a caller wrote into it could be read as
  a later commit by the rule that reads past a lost marker (see Fixed).
  Files written from this version on cannot hold that case; files written
  by those builds still can. Two effects are visible: an `Index` written
  after a commit is preceded by a 64-byte marker, and after a marker's
  write fails, the next commit, `reclaim` and the close write the marker
  first and return its error, writing nothing else, if it fails again;
  `rebase` then leaves the old file without `Superseded`, as for any
  failed `Superseded`.
- A rebase of a version 6 file writes its segments in order of `last_ts`
  across all streams, in commits of at most 4 MiB of segment bytes, after
  the live rows and caller rows, which are in commits of their own. It
  used to write each stream's segments together in commits of up to 64
  MiB. Retention drops segments oldest `last_ts` first, so each of those
  commits stayed allocated until its newest segment left retention, about
  one window after the rebase. Now they leave in the order written, so a
  rolling buffer that rebases holds less between rebases, and bytes
  appended are unchanged; `docs/journal/2026-12-14-time-ordered-copy.md`
  has the measurements. At 15-minute retention, where no rebase runs,
  nothing changes. The copy checks its 5 s deadline before its first
  commit and then before each commit that would pass another 64 MiB of
  copied blobs; it used to check before every commit, which with 64 MiB
  commits was about as often, and a copy past the deadline is still
  abandoned at the next check. The copy's commits are no longer synced one
  by one. Before each check of the deadline after the first, the rebase
  writes the copy back to the device with one sync, so the check covers
  that write, and it syncs the new file fully once before renaming it over
  the archive, as before, so a copy makes fewer syncs than it did. After
  the last check at most about 64 MiB of the copy is read from the archive
  and written back with no deadline, so a rebase's pause is at most about
  5 s plus reading and writing back those 64 MiB, the rename and the
  directory sync. On macOS the final full sync (`F_FULLFSYNC`) also waits
  for the drive to flush its cache. `snapshot_into`, `serialize` and v5
  conversion keep each stream's segments together, so a converted rolling
  buffer takes the new layout at its first rebase. A reader makes the same
  number of reads of the same size either way.

### Fixed

- A live version 2 replication subscriber is now told about rows retention
  removed before they were shipped, even when retention evicted every segment
  of the stream between polls. Previously it could receive later rows with
  an unreported gap. `Frame::Unavailable`'s `after` can now be the end of a
  gap already reported on the connection rather than a row the copy holds,
  and when the publisher holds no row of the stream its `before` is one
  past the stream's bound; a later `Sync` point can then be above every
  row the copy holds. Affects 0.8.0 through 0.8.3, 0.9.0-alpha.1 and
  0.9.0-alpha.2.
- On a version 6 file on a full APFS volume, after a commit failed, every
  later commit failed with `ENOSPC` until space was freed elsewhere, because
  the truncate of the failed commit's bytes fails there. The writer now
  punches the blocks after the log and truncates again, or overwrites the
  failed bytes with zeros. Affects 0.9.0-alpha.1 and
  0.9.0-alpha.2.
- On a version 6 file, when a commit failed and the writer's truncate of
  its bytes failed too, the threaded `Writer`'s periodic sync could sync
  those bytes, so after a power loss the file could hold a commit whose
  call had returned `Err`. The sync now retries the truncate first. On a
  full APFS volume the sync's retry uses the fallback described above. Any
  call that would write a commit but has no operation to write (a
  `transaction` whose closure issues no operation, `insert_wal_rows` with
  no rows, a retention or prune with nothing to remove) also retries it
  and returns its error instead of `Ok`. With nothing owed, these calls
  write and sync nothing. Affects 0.9.0-alpha.1 and 0.9.0-alpha.2.
- After a power loss, a version 6 file whose sync marker was lost while the
  commit written after it was kept could not be opened: every reader and
  writer got `Corrupt` ("the record at offset N, which the log or the newest
  index's LiveRecords names, does not check"), and the acknowledged commit
  before the marker was lost with the file. A device can keep the later
  commit and lose the marker when the two lie in different units of its
  power-fail write atomicity, that is when the marker ends at or crosses a
  boundary of that unit: 8 of every 64 marker positions with 512-byte
  units, 8 of every 512 with 4 KiB units. Open, a reader's refresh and a
  writer's open now read past the marker and keep both commits.
  A writer's `space_stats` counts each lost marker's 64 bytes as `dead_bytes`
  from its open, and a later punch frees them with the dead records around
  them. 0.9.0-alpha.1 and 0.9.0-alpha.2 have the open failure.
- A reader of a version 6 file (`Archive::open`, or a refresh of an open
  `Archive`) could panic with "chain[0] is an index record" while a writer
  wrote the file and the sync of the writer's `Index` record failed. The
  writer truncates the failed `Index` away and writes its next record at
  the same offset with the same number; a reader that had read the `Index`
  and then read the new record took it for the index. The reader now
  checks the record's kind, length and index offset as well as its number,
  and reads the log again when they differ. 0.9.0-alpha.1 and
  0.9.0-alpha.2 have it.
- A reader of a version 6 file (`Archive::open`, or a refresh of an open
  `Archive`) could fail with `Corrupt` ("the record at offset N ... does
  not check") on a file that was not damaged, while a writer's sync failed
  two or more times in a row at one offset and the writer replaced the
  record there each time. The reader now reads the log again without
  counting the replaced record as damaged, and if it reaches the restart
  limit fails with `Evicted`, which is retryable. 0.9.0-alpha.1 and
  0.9.0-alpha.2 have it.
- A reader of a version 6 file (`Archive::open`, or a refresh of an open
  `Archive`) could fail with `Corrupt` ("the record at offset N, which the
  log or the newest index's LiveRecords names, does not check") on a file
  that was not damaged, when its open spanned a writer's writing of two
  `Index` records and the punch of the records each one made dead. The
  reader now reads the log again, without counting the record as damaged,
  when the file's length changed while it read and the record reads as a
  punched one: its head is all zeros, the 512-byte-aligned block holding
  its first or its last byte is all zeros, the whole blocks inside it are
  all zeros for some block size from 512 bytes to 1 MiB, or the file now
  ends inside its head (FORMAT-v6.md §4.2, "Restarts"). A damaged record
  of that kind, in a file whose length changes during every read of the
  log, now gives `Evicted` until the writer stops or no longer needs the
  record. That includes a record whose damaged length reaches a punched
  range before the next record the reader needs, and a record in which a
  long run of zeros in a row covers the whole blocks inside it, whatever
  its size or number of rows. Other damage, such as a flipped bit in a
  commit whose rows hold short runs of zeros, still gives `Corrupt`.
  0.9.0-alpha.1 and 0.9.0-alpha.2 have it.
- Opening a damaged version 6 file whose record head gives a body length
  within 8 bytes of `u64::MAX` panicked with an arithmetic overflow in a
  build with overflow checks, such as a debug build, in
  `Archive::open`, `Archive::open_bytes` and `ArchiveMut::open`. Such a
  record is now invalid, as any record that runs past the end of the file
  is. 0.9.0-alpha.1 and 0.9.0-alpha.2 have it.
- A damaged version 6 file whose catalog places a zero-length blob (a live
  row, caller row, segment index or document body) past the end of the file
  read as an empty value through `Archive::open` and as `Error::Corrupt`
  through `Archive::open_bytes`. Both now return `Error::Corrupt`.
  0.9.0-alpha.1 and 0.9.0-alpha.2 have it. A zero-length blob in a record
  that a reader read before a writer's failed append truncated it away now
  fails as a longer blob does, where it read as empty.
- A read of a damaged version 6 file whose catalog gives a blob a length
  far past the end of the file allocated that length, up to 1 GB, before
  finding the range outside the file: a 4 KB file made a `documents` call
  allocate 889 MB. A read longer than 1 MiB now checks the range against
  the file's length first, and a writer carrying live rows forward does
  the same. 0.9.0-alpha.1 and 0.9.0-alpha.2 have it.
- `Archive::open`, `ArchiveMut::open`, `Writer::open`,
  `Archive::open_bytes` and `rewrite::copy_forward` of a v5 archive whose
  `sources` table holds two sources with one uuid, which dendro 0.7 or
  earlier could write, failed with `Error::DuplicateSource` ("a source
  with uuid … is already in the archive; a uuid names one source"). The
  conversion now keeps the first source with that uuid under it and gives
  each later one a fresh uuid, with the repeated uuid as its `origin` (or
  the `origin` it already had), so each source keeps the identity
  `SourceRow::identity` gave it in the file. Every row of every source
  converts. A conversion that leaves the v5 file in place
  (`Archive::open`, `Archive::open_converting_in`, `Archive::open_bytes`)
  mints that uuid again each time it converts, as it does for a source
  with no uuid; within one process `Archive::open` reuses its copy while
  the file is unchanged. The in-place conversion writes the uuid to the
  file, so later opens read the same one. 0.9.0-alpha.1 and 0.9.0-alpha.2
  have it.
- On Linux, after a version 6 writer's sync failed with an I/O error, the
  bytes that sync dropped could stay off the disk while the writer went on
  acknowledging commits after them. At the next power loss, depending on
  which blocks were dropped, `verify` reported bytes that are not a
  record, a blob read as `Error::Corrupt`, the file did not open, or
  commits acknowledged after the dropped bytes were lost. A failed sync
  leaves the pages it could not write clean, so the next sync succeeded
  without writing them. Two ways reached it: a writer killed after a
  commit's sync failed, whose commit the next `ArchiveMut::open` or
  `Writer` open synced without writing; and, within one writer, a sync
  marker written after one commit and dropped by the next commit's failed
  sync. A writer now writes those bytes again before the next sync: its
  open rewrites the log's last record and the sync markers before it
  before each sync until one succeeds, and a handle whose sync failed
  rewrites the markers it kept since its last successful sync.
  0.9.0-alpha.1 and 0.9.0-alpha.2 have it. Every writer open now
  overwrites the log's last record, so on a full copy-on-write volume (or
  APFS while a snapshot shares the blocks) the open can fail with `ENOSPC`
  where it used to succeed.

## [0.9.0-alpha.2] - 2026-12-09

### Added

- The background `Writer` rebases the archive while writing (FORMAT-v6.md
  §10.6), between messages, when its live bytes are at most 256 MiB and
  either its length passes max(1 GiB, 16 × live bytes) or, after the
  filesystem refused a punch, the bytes that are not live pass
  max(64 MiB, live bytes). A rolling buffer's file length then stays
  bounded, and on a filesystem without hole punching so does its disk
  use. Appends wait on the writer during the rebase, as they do during a
  commit, and the pause itself drops no tick. If the directory sync after
  the rename fails, later ticks fail and count as dropped while the
  directory cannot be synced, as after any rebase. The copy stops at a
  5 s deadline; the sync and rename after it have none, and a rebase that
  starts just before SIGTERM delays the shutdown seals by up to 5 s plus
  those steps. A rebase that fails before its rename, or passes its
  deadline, is counted in `rebases_skipped` with a reason starting "while
  writing"; the next try waits 60 s, doubling with each further skip in a
  row up to 1 h. A copy that never finishes in 5 s therefore stalls
  appends for about 5 s, and writes and deletes up to 256 MiB, six times
  in the first hour and about once an hour after that. With
  `DENDRO_SPACE_STATS=1` each attempt appends a line with `rebase` and
  `rebase_trigger` (`apparent` or `unpunched`). The file (inode) at the
  path changes at each rebase. `Archive::lineage_uuid` stays the same
  across a rebase, as it does across a plain copy of the file. While a
  rebase runs, its temporary file adds up to the live bytes to disk use.
- `Writer::space_stats`, the archive's `SpaceStats` from the writer
  thread.
- Behind `test-support`: `archive::RebaseWhileWriting` and
  `Writer::set_rebase_while_writing`, which set the thresholds, deadline
  and retry waits of the rebase while writing, `Faults::refuse_punches`,
  which reports every punch as refused, and `Faults::fail_in_next_rebase`,
  which fails a call of the next rebase.

### Changed

- A reader whose file had another archive copied into it in place
  (`cp backup.dendro a.dendro` onto an existing path, or `rsync --inplace`)
  now gets `Error::Evicted` from its next refresh and every read after it,
  as does a publisher on it, when the copy has another `file_uuid` or
  header `generation` than the file it held. Open the path again to read
  the copy. In 0.9.0-alpha.1 the reader read the copy's log through the
  file it held, whatever the copy's generation, so a backup restored this
  way moved it back in history. The refusal of a restored copy with a
  generation at most the reader's applied only to a copy renamed over the
  path. A copy of the reader's own file, with its `file_uuid` and
  generation, is still read as that file. `Error::is_retryable` is true
  for this `Evicted`, but refreshing the same handle returns it again.
- `SourceWriter::sync` returns the new `Error::DroppedTicks { source_id,
  count }` when a tick of its source sent before the call was dropped
  since the previous `sync` on that handle, or since the handle was created
  (its commit failed after the writer's retries, as on a full or failing
  disk). Before, `sync` returned `Ok` for such a tick, so a caller that
  took `Ok` as the tick being in the file lost it unknowingly. The writer
  goes on after the error and `dropped_ticks` still counts the tick; 30
  failures in a row of commits (ticks, caller rows or clock offsets) or
  caller-row floor reads still stop the writer. `SourceWriter::finalize`
  does not report it. The replication `Subscriber`'s `sync` and `finish`
  report it, as an `Error::Message` naming the source, only for a resumed
  subscriber, as before. `Error::is_retryable` is false for it.

### Fixed

- `Archive::open` run as root converted a v5 file that has a `-wal` again
  on every open instead of reusing the cached copy: SQLite running as root
  calls `fchown` on the `-wal` it opens, which changes its ctime, and the
  cache key held the `-wal`'s ctime. The key no longer holds a
  sidecar's ctime, so a `-wal` rewritten in place with the same size,
  first 32 bytes and mtime is no longer detected (FORMAT-v6.md §14.3).
  Present in 0.9.0-alpha.1.
- A synced view (the one `ArchivePublisher` reads) whose open framed a
  commit that the writer then truncated after its sync failed returned
  the non-retryable `Error::Message("failed to read ...: failed to fill
  whole buffer")`. It now leaves that commit out. A refresh that measured
  the file before such a truncate failed the same way; it now opens the
  file again. Present in 0.9.0-alpha.1.
- On a filesystem whose directory `fsync` fails with `EINVAL`, `ENOTSUP`
  or `EOPNOTSUPP` (some network and FUSE filesystems),
  `ArchiveMut::create`, an in-place conversion, `copy_forward` and
  `snapshot_into` returned that error after their rename, and every
  append after a rebase and every writer open of a rebased file failed.
  Those errors are now treated as the filesystem not syncing directories,
  as `PermissionDenied` on opening the directory already was. Present in
  0.9.0-alpha.1.
- `Archive::open` or `ArchiveMut::open` of a v6 file that a v4 or v5 file
  replaced between the open's sniff and its open, while another thread's
  `Archive::open` was converting that v4 or v5 file, closed a descriptor on
  it and so released that conversion's SQLite lock, letting another
  process convert the file in place under it. The open now reads the
  header through the in-process registry's descriptor and keeps a
  descriptor only on a v6 file. This narrows the window without closing
  it: a rename over the path between the registry's `stat` of it and an
  open, including a writer open's second open of the path, is not covered
  (FORMAT-v6.md §14.3). Present in 0.9.0-alpha.1.
- `copy_forward`, the conversion of a v4 or v5 file by `Archive::open`,
  `ArchiveMut::open` and `Writer::open`, `snapshot_into` and the rebase
  left a hole in the v6 file they wrote once the copy passed 16 MiB or
  4,096 commits: the copy wrote an `Index` part way, the closing `Index`
  made it dead, and the writer punched the whole blocks inside it. On a
  43 MB recording the copy's apparent size was 819,088 bytes larger than
  its allocated size on APFS, ext4 and xfs. `serialize`, and
  `Archive::open_bytes` of v4 or v5 bytes, wrote the part-way `Index` into
  their in-memory copies too. These copies now write their `Index` only
  when they close (FORMAT-v6.md §4.3). Present in 0.9.0-alpha.1.
- Opening a closed v6 file for writing and closing it with nothing
  written appended a new `Index` and `Closed` and punched the whole blocks
  inside the old `Index`, which left a hole. `ArchiveMut::open` of a v5
  file did this whenever the handle was closed with nothing written: after
  the in-place conversion of a 43 MB recording, the file's apparent size
  was 819,152 bytes larger than its allocated size on ext4 and xfs. Such a
  close now writes no record (FORMAT-v6.md §4.4). Present in 0.9.0-alpha.1.
- `ArchiveMut::rebase`, `rewrite::compact`, or `ArchiveMut::reclaim`
  (which `Writer` runs at a clean finish), followed by a close with
  nothing written, appended a second `Index` after the one they wrote,
  which made that `Index` dead, and the writer punched the whole blocks
  inside it. The file then had a hole about one `Index` long (1.36 MB for
  a 1.36 MB `Index` after a rebase on APFS), unless the rebase at close
  ran.
  A close of a log whose last record is an `Index` now writes only
  `Closed` (FORMAT-v6.md §4.4). Present in 0.9.0-alpha.1.
- Corrections to the 0.9.0-alpha.1 notes:
  - `ArchivePublisher` ships the commits a reader takes as synced, which
    are not always the commits whose writer sync returned success
    (FORMAT-v6.md §2.4). A commit whose sync failed with `EIO` and whose
    truncate failed too is shipped once a later writer open syncs the file
    and writes its marker, although its caller was told it failed. After a
    power loss, a truncate that was not made durable can leave the file
    long enough that a shorter commit written in the truncated record's
    place counts as synced.
  - The writer appends a sync marker after a commit's sync only while the
    commit is the last record. When it appends an index or a carry commit
    right after the commit, no marker follows that commit; the record
    after it puts bytes there.
  - `SpaceStats` also has `wal_record_bytes`, `oldest_wal_record_ts`,
    `last_commit_punchable_increase` and `block_size`.
  - A writer killed during a rebase leaves `<path>.dendro-rebase`, up to
    the archive's live bytes (at most 256 MiB for a rebase while writing
    and at close). Only a later writer's open, or a later rebase, removes
    it, so beside a finished archive that no writer opens again it stays.

## [0.9.0-alpha.1] - 2026-12-07

### Changed

- Archives are format version 6 (`docs/FORMAT-v6.md`). dendro 0.8.3 and
  earlier cannot open a version 6 file. Every create writes version 6 and
  every open reads it. A version 6 archive is one append-only file of
  checksummed records, with no `-wal`, `-shm` or `-lock` beside it
  in any state, except as left by an in-place conversion of a version 4 or
  5 file (FORMAT-v6.md §14.3): a crash between its rename and its removal
  of the old file's sidecars leaves them, and a reader that opened the old
  file with SQLite before the rename can create `-wal` and `-shm` beside
  the new one. `ArchiveMut::open` and `Writer::open` of a version 6 file
  remove a `-wal`, `-shm`, `-journal` or `-lock` beside it, unless the
  `-lock` is locked. `Error::SchemaTooOld` (a document written into a
  version 4 archive) is no longer returned. `Error::UnsupportedSchema` is
  returned for a stamped version other than 4, 5 or 6.
- A version 4 or 5 archive (a SQLite file, written by 0.8.3 and earlier) is
  copied forward to version 6 when it is opened (FORMAT-v6.md §14.3).
  `Archive::open` writes a full version 6 copy into an unlinked file in
  `std::env::temp_dir()` (`Archive::open_converting_in` names another
  directory), reads that, and adds no byte to the file it read; SQLite's
  read-only connection may leave `-wal` and `-shm` beside it. Within a
  process, and not on Windows, a reopen of an unchanged file reuses the
  copy. The handle is a snapshot as of one
  commit: a caller following a file that an older build is still writing
  reopens it to see later commits. `ArchiveMut::open` and `Writer::open`
  convert the file in place, after which 0.8.3 and earlier cannot open
  it; they refuse a read-only file (`Error::ReadOnly`), a file with
  another hard link (`Error::HardLinked`), and a file another writer or
  reader holds (`Error::InUse`). `Archive::open_bytes` converts a version
  4 or 5 image in memory, on wasm32 too. `Archive::open` of a version 4 or
  5 file on a writable filesystem now needs to be able to create files
  beside it. On read-only media, when SQLite cannot open the file read-only,
  it is read with `immutable=1` only if no `-wal` or `-journal` is beside it
  and no writer holds its `-lock`, and is refused otherwise (FORMAT-v6.md
  §14.2). `sniff` reports a file stamped 1004 or 1005, which an
  interrupted in-place conversion leaves, as version 4 or 5. Within a
  process, `sniff` and every open of a file that an in-place conversion
  is converting wait up to 5 s for it to finish, then return
  `Error::InUse`. An in-place conversion of a file owned by another user
  or group fails with `Error::Io` unless the process may give the copy
  that owner (`fchown`).
- A failed write, sync, truncate or lock of the archive is `Error::Io`;
  before it was `Error::Sqlite`. `Error::sqlite_code` is `None` for every
  error a version 6 archive produces, so `Error::is_constraint` is false
  for all of them: a second live row at one `(stream, ts)` passed to
  `insert_wal_rows` is `Error::Message`, where 0.8.3 returned
  `Error::Sqlite` with `is_constraint` true. A failure to read an archive
  is `Error::Message`.
- A reader reads the file the writer writes, so it can see a commit before
  the writer's sync returns. When the write lands and the sync fails, the
  writer reports the commit as failed, and the commit disappears from the
  reader's next view once the writer truncates it (FORMAT-v6.md §12.1).
- `ArchivePublisher` ships only commits whose writer sync returned
  success, from a view that leaves out a last commit with operations
  unless the file, read after the commit, is longer and still holds that
  commit at its offset (FORMAT-v6.md §2.4, §12.1). After each commit's
  sync the writer appends a 64-byte empty commit, without a sync, so the
  newest commit ships without waiting for another. `Writer::open` and
  `ArchiveMut::open` sync the file once before appending, and the
  directory too when the file was made by a rebase, and write that
  marker when the last commit lacks one; a failed sync at open fails the
  open. A marker whose write failed is written again by the writer's next
  periodic sync check (`CHECKPOINT_INTERVAL`). A writer killed between a
  commit's sync and its marker holds that commit back from publishers
  until a writer opens the file. A publisher over `Archive::open_bytes`
  ships every commit.
- Each public read answers from one view of the file, refreshed once when
  it is called. A read outside `read_snapshot` returns `Error::Evicted`
  only when the writer removed a record the read needed (after a failed
  write or sync) or punched it, between the refresh and the read; before,
  a read never returned it. A reader holding a view inside `read_snapshot`
  gets its view's bytes or `Evicted`. A blob that fails its CRC is
  `Error::Corrupt` inside and outside `read_snapshot`, and in
  `snapshot_into` (FORMAT-v6.md §12.3).
  `Archive::verify` on a reader whose view the writer has punched under
  re-verifies a refreshed view, up to three times, and returns `Evicted`
  inside `read_snapshot` or after three views with differing problems; it
  does not report the punched bytes as problems. The same problems in two
  views in a row are reported. An open returns `Evicted` when a writer
  kept changing the file across its attempts; open again.
- A writer preallocates the file in 16 MiB chunks and releases what is
  left at close and at every writer open, which frees what a killed
  writer preallocated. It punches the blocks of records the catalog no
  longer names once an index follows them, so retention, discards, seals
  and compaction free disk blocks; the file's length (`archive_bytes`) still
  grows with every byte written (FORMAT-v6.md §10.1 to §10.3, §10.5). A
  stream that never seals beside streams that do no longer keeps every
  tick's record allocated: its live rows are rewritten forward once the
  records holding live rows pass 64 MiB and four times those rows
  (§10.4). Where the filesystem refuses punching, the writer counts it and
  stops trying.
- Dropping a writing handle rebases the archive first when every source is
  complete and punched bytes are at least a quarter of the file's length:
  the live content is written to `<path>.dendro-rebase` and renamed over
  the archive, which keeps its `lineage_uuid` and gets a new `file_uuid`.
  A symlinked path is resolved first; a file with a second hard link, or a
  path that no longer names the file the handle writes, is not rebased.
  An archive with more than 256 MiB of live bytes is not rebased at
  close. The copy checks a 5 s deadline before each of its commits; past
  it, the rebase is abandoned, the temporary file removed, and the archive
  closes as it was (§10.6). The index, syncs, rename and directory sync
  after the copy do not check the deadline, so a drop has no hard time
  bound. `rewrite::compact` rebases after merging, so
  the file shrinks; `compact_stream` frees blocks and keeps the length.
- A rebase, at close or on request, replaces the archive's inode. A
  caller holding a descriptor or an inotify watch on the archive, or
  comparing file identity, sees a different file afterwards;
  a check that a reopened path is the same archive compares
  `Archive::lineage_uuid`, not the inode. The new file gets the old
  one's mode bits, and its owner and group only where `fchown` permits;
  extended attributes and ACLs are not copied.
- Readers and writers of a version 6 archive should run the same
  release. A reader follows a rebase by the rules of its own release
  (FORMAT-v6.md §12.1), so a reader from another release may stay on a
  replaced file, or move to a file this release's rules refuse.
- A directory sync after a rename (create, rebase, `snapshot_into`)
  that cannot open the directory because of `PermissionDenied` is skipped
  and the call succeeds; that rename is then durable only as far as the
  filesystem orders its metadata (FORMAT-v6.md §7).
- A writer's open (`ArchiveMut::open`, `Writer::open`) reads the head,
  meta and tail of every record from the header on, to find the dead
  records a killed writer did not punch (FORMAT-v6.md §8.1), so its time
  grows with the file.
- `Writer::create_checkpointing_every`, `Writer::open_checkpointing_every`
  and `writer::CHECKPOINT_INTERVAL` set how often an idle writer checks for
  a due full sync (`F_FULLFSYNC` on macOS). A full sync runs at most once
  per 10 s; every commit has its own data sync. Before, they set SQLite's
  WAL checkpoint cadence. `RECLAIM_AT_CLOSE_BUDGET` and `should_reclaim`
  have no effect. `writer::reclaim_if_fragmented` calls
  `ArchiveMut::reclaim`, so the records a retention pass killed are
  punched at once.
- `Evicted::wal_rows` is always 0.
- `Archive::verify` with `Depth::Quick` checks every blob a read can return
  against its CRC and the records from the newest index on; `Depth::Full`
  also checks every record from the header on.
- A reader takes no lock and writes nothing, so a writer can open an
  archive that is being read. A second writer is still refused with
  `Error::InUse`.
- `Archive::read_wal` returns live rows only (FORMAT-v6.md §5.1).
- A read given a source id outside `0..=4294967295` (`u32`), which no
  version 6 archive can hold, returns `Error::Message` naming the range;
  before, it returned nothing.
- `Archive::page_stats` reports the file's length in 4096-byte pages. On a
  writing handle `free` counts the pages of records that are dead or
  awaiting an index and not yet punched, and `read::Overview::free_bytes`
  is `free` in bytes; on a reader both are 0.
- `Archive::vacuum_into` writes a version 6 copy, the same as
  `snapshot_into`.
- `Archive::serialize` returns a version 6 image, which 0.8.3 and earlier
  cannot open.
- `Archive::schema_version` is 6 for every handle, including one reading a
  converted version 4 or 5 file; `Archive::converted_from` gives that
  file's version.
- `Writer::wal_tick` refuses a tick naming a source the archive does not
  hold, with an error naming it, and writes nothing in that tick. A tick
  now commits for every source in it or for none; before, a tick whose
  commit failed was retried one source at a time.
- An encoder that returns `Err` during a seal defers that stream's seal,
  and the other streams in the batch seal. Before, it stopped the writer.
  A panicking encoder still stops it. Deferral has no cap: each later seal
  of the stream re-encodes all its live rows, which keep growing until the
  encoder accepts them; `SourceWriter::deferred_seals` counts the deferrals.
- The writer retries a retention pass whose write fails, as it retries a
  tick or a seal.
- `Writer::add_source` and `Writer::resume_source` each write one commit.
- `crc32c` is a dependency of the `archive` feature, as are `libc` (unix
  only) and `getrandom` 0.3 (every target except
  `wasm32-unknown-unknown`). On `wasm32-unknown-unknown`, `wasm-js`
  adds `getrandom` 0.2 and `js-sys`. `rusqlite` (and `sqlite-wasm-rs`
  on wasm32) is a dependency of the new `read-v5` feature, not of
  `archive`, and `Error::Sqlite`, `Error::sqlite` and `Error::sqlite_code`
  exist only with `read-v5`. `archive::APPLICATION_ID` stays under
  `archive`.

### Added

- `Error::Corrupt`, `Error::UnsupportedFeature` and `Error::Evicted`, the
  errors of archive format version 6. `Error::is_retryable` is true for
  `Evicted`.
- `Error::Io`, a failed file operation, retryable unless its kind
  is `PermissionDenied`, `ReadOnlyFilesystem`, `Unsupported` or `NotFound`.
- `Archive::lineage_uuid`, `Archive::file_uuid`, `Archive::refresh`,
  `Archive::snapshot_into` and `Archive::stream_bound`. A reader whose file
  a rebase replaced reopens the path at its next refresh. It moves when
  the old file ends in `Superseded`, or when the path names a file with
  another device and inode (a rebase that stopped before writing
  `Superseded`). It takes only a file of the same `lineage_uuid` with a
  `rebased_from` and a larger header `generation`, a counter that is 0 at
  create and conversion and that each rebase sets to the replaced file's
  plus one. It refuses a plain copy of the file restored over the path
  while the copy's generation is at most the reader's. Each rebase of the
  restored copy raises its generation by one, and once it is larger than
  the reader's the reader moves into the copy's history, which may lack
  commits it already returned. A reader that stays on its file, because
  the path names a file that is not a successor, sees no later commit and
  `refresh` returns no error; open the path again.
- `ArchiveMut::rebase`, the dense rewrite of FORMAT-v6.md §10.6 on
  request; `ArchiveMut::reclaim`, which writes an index so dead records
  are punched now; and `ArchiveMut::space_stats` with `SpaceStats`: the
  file's apparent and allocated bytes, live, awaiting, dead, punched and
  punchable bytes, and counts of refused preallocations and punches and of
  rebases run and skipped (§10.7).
- With the environment variable `DENDRO_SPACE_STATS=1`, a writing handle
  on a file appends a JSON line of those fields to `<path>.space-stats`
  every 10 minutes and when it closes, the close line with the rebase's
  outcome. It is measurement instrumentation and may change.
- The `read-v5` feature, on by default, which reads version 4 and 5
  archives to copy them forward and builds for wasm32. Without it every
  open of a version 4 or 5 file returns `Error::ReadV5Disabled`, whose
  message names the feature, and the crate links no SQLite. A crate that
  depends on dendro with `default-features = false` must enable `read-v5`
  to open v4 or v5 files.
- New `wasm-js` feature, off by default: on `wasm32-unknown-unknown`,
  file and source uuids come from `crypto.getRandomValues` and wall-clock
  times from `Date.now()`, through wasm-bindgen, with no `RUSTFLAGS`. A
  browser build that writes archives (`ArchiveMut::create_in_memory`,
  `serialize`) enables it. Without it on that target, `create_in_memory`
  and `serialize` work, uuids (including `Archive::mint_uuid`'s) repeat
  between runs of one build, and the header's and documents'
  `created_wall_ns` and the publisher's `SourceUpdate` `ts` are 0
  (FORMAT-v6.md §12.4). It has no effect on other targets.
- `rewrite::copy_forward(src, dest)`, which writes a version 6 copy of a
  version 4, 5 or 6 archive to a new path and leaves `src` as it was:
  how to keep a version 4 or 5 file, or convert one that is read-only or
  hard-linked.
- `Archive::converted_from`, the version (4 or 5) of the file a handle
  reads a copy of; `Archive::open_converting_in`, `Archive::open` with the
  copy in a directory the caller names; `archive::clear_conversion_cache`;
  and `Error::HardLinked`.
- Behind `test-support`: `archive::test_hooks`, which pauses a conversion
  at a named point and counts conversions per file.
- `SourceWriter::dropped_ticks`, the ticks dropped after their commit
  failed, and `SourceWriter::deferred_seals`, per stream the seals deferred
  since it last sealed.
- Behind `test-support`: `archive::Faults`, which fails or crashes the
  archive's file operations at a chosen call, and whose
  `set_wall_clock_ns` sets the wall clock a rebase stamps in its header;
  `ArchiveMut::create_with_faults`, `ArchiveMut::open_with_faults`,
  `Writer::create_with_faults` and `Writer::open_with_faults`, which pass
  a `Faults` to the writer; and
  `ArchiveMut::set_rebase_at_close_limits`, which sets the rebase at
  close's deadline and size limit.

### Fixed

- A writer stops after 30 failed commits of ticks, clock offsets or caller
  rows with no tick committing between them. In 0.8.3 a clock offset or
  caller rows committing between those failures reset the count, so a
  writer kept dropping ticks without stopping.
- A panic in a `StreamFilter` or `CallerRowFloorFn` is returned by the
  retention or discard call as an error naming the panic; before, it ended
  the writer thread.
- A seal batch that names a stream twice seals it once; before, it stopped
  the writer.

### Removed

- `Writer::create_with_busy_timeout` and `ArchiveMut::set_busy_timeout`
  (use `Writer::create_with_faults` to test failing writes),
  `ArchiveMut::checkpoint_passive`, `ArchiveMut::ensure_heartbeat_columns`,
  `ArchiveMut::incremental_vacuum` and `archive::PAGE_SIZE`. Each is a
  SQLite operation or constant a version 6 archive does not have.

## [0.8.5] - 2026-12-21

### Fixed

- A live version 2 replication subscriber was not told about rows that
  retention (`evict_before`) removed after the connection opened and before
  the publisher shipped them, when retention removed every segment of the
  stream the publisher had not shipped. It received later rows with an
  unreported gap, and a reconnect did not report it either, because the
  copy's newest row had moved past the gap. The publisher now sends an
  `Unavailable` for the gap on the next poll. Affects 0.8.0 through 0.8.4;
  0.7.x has no `Unavailable` frame.

## [0.8.4] - 2026-12-21

### Fixed

- Committed rows were lost after a refused `ArchiveMut::open` or `Writer::open`
  while another process was writing the archive. In 0.8.0 through 0.8.3, the
  open took SQLite's lock and then the writer lock; when the writer's process
  had called `sniff` on the file (which drops that process's SQLite lock on
  unix), the second process was admitted by SQLite, refused by the writer lock
  as `Error::InUse`, and its connection's close then checkpointed and deleted
  the writer's `-wal`. Rows the writer committed before that were gone if it
  was killed afterwards. The GitHub-only prereleases v0.9.0-alpha.1 to alpha.3
  have the same order. A write open now takes the writer lock before SQLite
  opens the file, and a connection that ends in a refusal never checkpoints on
  close, including when the file opened is not the one that was locked. The
  writer lock is still one per file through symlinks. `sniff` still drops the
  calling process's SQLite lock on a file it holds a writer on, so do not call
  it in a process that holds a writer.

### Changed

- A refused write open may now leave an empty `-lock` file beside the file.

## [0.8.3] - 2026-11-24

### Added

- `rewrite::copy_sources_into_as_copies`: as `copy_sources_into`, except
  that a source the destination already holds is inserted under a fresh
  uuid, with the uuid it copies recorded as its `origin`, instead of being
  refused as `Error::DuplicateSource`. Two copies of one source (two
  snapshots of one recording, or an archive an older build wrote holding a
  source twice) can then be put in one archive. `SourceRow::origin` and
  `read::SourceCatalog::origin` read it, and `SourceRow::identity` is the
  origin when set, else the uuid.
- `sources.origin`, a nullable column (FORMAT.md §3.1). An archive created
  before it reads every origin as `NULL`, and gains the column when a copy
  that has an origin is inserted into it; the schema version is unchanged.
  Replication does not carry it.
- `Transaction::set_origin`.

## [0.8.2] - 2026-11-23

### Added

- `ArchiveMut::replace_segment_index` and
  `Transaction::replace_segment_index` replace an existing segment's caller
  index, or remove it with `None`, leaving the segment's bytes and catalog
  row as they are. A reader whose index format grew after a segment was
  written can rewrite the index without re-encoding the segment, in one
  transaction for many segments. On schema 5 this writes only the index
  row; on schema 4 the index is a column of the segment's row, so SQLite
  rewrites the row with its bytes. Each returns `true` when the segment
  exists and the archive can hold an index, and `false` when there is no
  such segment or on a schema 4 archive from before the index column. A
  copy already made by replication keeps the index it was sent with until
  a segment is sent to it again.

## [0.8.1] - 2026-11-18

### Added

- Replication protocol version 2 has a `SegmentGroup` frame (kind 10,
  WIRE.md §4.10). A publisher sends one before two or more `SegmentAfter`
  frames that replace a copy's live rows, as the parts of a capped seal do,
  and a `Subscriber` adopts those frames in one transaction. Before, it
  adopted each alone, and a connection lost between them could leave the
  copy holding live rows whose earlier row the first segment had deleted;
  for an encoder whose rows depend on an earlier row, a later `Sync` then
  deleted them as unsealable. The kind is skippable, so a subscriber on
  0.8.0 adopts the frames one at a time, as before. A `Subscriber` holds up
  to `MAX_STAGED_GROUP_BYTES` (256 MiB) of a group's segments and caller
  indexes in memory; past that it adopts the frames it holds together and
  each later frame as it arrives.

### Changed

- While a `SegmentGroup` of a source has not completed, a resumed
  `Subscriber` refuses any frame of that source other than the group's next
  `SegmentAfter` or a `Handshake`, and the source stops. A `Handshake` for
  its ordinal is refused as before and does not stop the source.
  `Subscriber::finish` returns an error for a source whose group has not
  completed, and does not finalize it.
- For a `SegmentGroup` within the staging limit, `Subscriber::apply` of a
  `SegmentAfter` before the last holds the frame in memory, writes nothing,
  and returns an `Applied` with no segments counted; the last reports all
  of them. Past the limit, the frame that passes it reports the frames
  held, and each later frame reports itself.
  `Subscriber::sync` does not write held frames. The staging limit can be
  changed only under the `test-support` feature, and the frames held can
  exceed it by one frame, which can be up to `MAX_SPLIT_FRAME_BYTES`
  (1 GiB).

## [0.8.0] - 2026-11-16

### Changed

- Eviction never deletes a live WAL row (one stamped after its stream's
  newest segment, or any row of a stream with no segment).
  `ArchiveMut::evict_before`, `evict_streams_before`, their `_with_floor`
  forms and the matching `SourceWriter` methods delete segments wholly
  before the cutoff and the WAL rows before it that a segment covers, and
  keep live rows whatever their timestamp. Before, a live row older than the
  cutoff was deleted though no segment held it, and for an encoder that
  states a schema once per segment, deleting a stream's oldest live rows
  could leave the rest undecodable. A stream that goes longer without
  sealing than the retention window (the span from the cutoff to the
  stream's newest row) now keeps rows older than the cutoff until it seals.
  `Evicted::live_rows`, the count of live rows deleted, is replaced by
  `Evicted::kept_live_rows`, the count of live rows before the cutoff that
  the pass kept. A caller that evicts at `i64::MAX` to remove a stream
  entirely must call `discard_live_rows` for it as well, or its live rows
  stay. A stream whose rows the encoder refuses keeps them through retention
  too, so its next seal fails until `discard_live_rows` deletes them.
- A writer retention pass no longer leaves out a stream whose deferred seal
  still cannot commit: it evicts that stream's segments and caller rows and
  keeps its live rows, as for any stream, and the seal is retried before the
  next pass. A whole-source pass stays whole-source while a seal is
  deferred, so clock offsets are cut at the cutoff as in any whole-source
  pass. `Evicted::held_streams`, which counted the streams left out, is
  removed.
- An archive holds at most one source per uuid.
  `ArchiveMut::insert_source_with_uuid`,
  `Transaction::insert_source_with_uuid`, `rewrite::copy_sources_into` and
  `Writer::add_source_with_uuid` refuse a uuid the archive already holds as
  the new `Error::DuplicateSource`; a copy of the same archive twice into
  one destination used to succeed with two sources claiming one identity.
  New archives carry a `UNIQUE` index on `sources.uuid`; the schema version
  is unchanged, and an archive created earlier, which has no index, is
  checked at each insert instead. `verify` reports a duplicate already in a
  file as the new `Problem::DuplicateUuid`.
- A replication `Subscriber` from `Subscriber::new` refuses a `Handshake`
  whose uuid its archive already holds, as `Error::DuplicateSource`. A
  reconnect, or a restart that opened the same archive, used to copy every
  source again under the same uuid. On protocol version 1, catch up into a
  new archive. To continue a copy, open the subscriber with
  `Subscriber::resume` and the publisher with `ArchivePublisher::resuming`
  (below). A source whose handshake has no uuid is still added, as before.
- The writer drops an append at or below its stream's newest live row,
  as it already dropped one at or below the newest sealed row, and counts it
  in `SourceWriter::dropped_out_of_order`. Such a row was stored and
  readable, and a tailing `ArchivePublisher`, which ships the rows after the
  newest it has sent, never replicated it. A repeat of a stream's newest
  row, which used to collide and cost the whole tick, is dropped the same
  way. Within one tick a stream's rows may still arrive in any order. A
  producer that relied on appending a stream's rows out of order across
  ticks now loses the late ones; the count says how many.
- A stream's bound survives the deletes that remove its newest rows:
  `discard_live_rows`, every retention pass (`evict_before`,
  `evict_streams_before`, with or without a floor), `prune_wal` past the
  stream's watermark, and `Transaction::delete_segment`. In the writer that
  ran the delete, a row at or below the removed rows is dropped and
  counted. A later writer that resumes the source refuses it, since its
  floor includes the bound: `SourceWriter::wal` returns
  `Error::TimelineBackwards`, and `Writer::wal_tick` drops that source's
  whole tick and logs it. On a source a later writer did not resume,
  `wal_tick` drops and counts the row.
  Before, such a row was taken, and a running `ArchivePublisher`
  whose cursor was past it never shipped it. The bound is kept in a new
  table, `bounds`, which a new file has from creation and an existing file
  gets at its first such delete; the schema
  version is unchanged, and a writer from an earlier release ignores the
  table. `resume_source` refuses an anchor at or below a source's bound
  and returns it as the floor, so a source evicted to nothing still has
  one. `rewrite::copy_sources_into` carries each copied stream's bound.
  Writing corrected rows at the timestamps of discarded ones is no longer
  possible, and a source whose rows were stamped in the future cannot be
  resumed until the clock passes them, even after they are discarded or
  evicted.
- `SourceWriter::caller_rows` drops, and counts in the new
  `SourceWriter::dropped_caller_rows_out_of_order`, a row whose `ts` is
  below its name's newest, or at or below the newest rows a retention pass
  removed or a time-bounded `copy_sources_into` left out. Rows at a name's
  newest `ts` are kept, so several may share one, and within one call rows
  may arrive in any order. A caller that wrote caller rows out of order
  across calls now loses the late ones; the count says how many. A
  `Subscriber` writes `Index` frames the same way, so a producer must send a
  stream's entries in `ts` order, as `ArchivePublisher` does.
- Every writing handle (`Writer`, `ArchiveMut::create`, `ArchiveMut::open`)
  holds an exclusive advisory lock on `<archive>-lock` for its life, and a
  second one on the same archive is refused as `Error::InUse`, in the same
  process or another. A second `Writer::open` on an archive a `Writer` was
  still writing used to succeed; both writers then took the same `seq`, and
  the second one's seal failed on the `segments` UNIQUE constraint, ending
  that writer for all its sources. The `-lock` file is created on first
  use and left in place; it holds no data and a copy of the archive does
  not need it. The lock is released when its handle is dropped or its
  process ends. A child process forked or spawned while it is held keeps a
  copy of it until the child execs or exits, so in that window a writer the
  parent dropped can be refused as `Error::InUse` when it reopens.

### Added

- `CopySpec::keep_sources`, a per-source filter for `copy_sources_into`, so
  a combine of archives that share a source can leave the shared ones out
  (`shared_sources` lists them) instead of being refused.
- The high bit of a replication frame's `kind`
  (`wire::KIND_MUST_UNDERSTAND`) marks a kind a reader must understand.
  `FrameReader::next_frame` returns an error for an unknown kind with the
  bit set, and still skips one without it. No version 1 kind sets it, so
  existing streams read as before. A reader on 0.7.1 or earlier skips such
  a frame (WIRE.md §7).
- Replication protocol version 2 (WIRE.md §2.1). Every frame carries a
  number, so `FrameReader` refuses a stream that lost, repeated or reordered
  a frame, and a frame above `MAX_FRAME_BYTES` travels in parts up to
  `MAX_SPLIT_FRAME_BYTES` (1 GiB), so a segment above 64 MiB can be sent
  through a `FrameWriter` opened for version 2.
  `wire::FrameWriter` writes either version. `FrameReader` reads both and
  reports which (`FrameReader::version`), so a caller that matches frames
  with a catch-all arm can now receive the version 2 frames from a version 2
  stream. `write_preamble`, `encode_frame` and `encode` still write version 1
  and refuse the version 2 frames. A reader on 0.7.1 or earlier refuses a
  version 2 stream at the preamble.
- Version 2 frames `Frame::Sync`, `Frame::SegmentAfter` and
  `Frame::Unavailable` (WIRE.md §4.7 to §4.9).
- `ResumeRequest`, with `encode` and `decode` (WIRE.md §8): what a copy
  holds of each source, for the publisher it resumes from.
- `Subscriber::resume` opens a subscriber on an archive that already holds
  a copy and returns the `ResumeRequest` describing it (WIRE.md §8.1). A
  handshake for a source the request names continues that source, and the
  subscriber applies `Sync`, `SegmentAfter` and `Unavailable` to it, counted
  in the new `Applied::syncs`, `rows_unsealable`, `rows_replaced`,
  `rows_pruned` and `unavailable`. A source stops at a frame that fails,
  including a `Rows` frame whose index state the copy does not hold, and at
  a write its writer drops: `apply`, `sync` and `finish` return an error,
  `finish` does not finalize it, and the writer writes none of its rows,
  index entries, segments or syncs after that. A resumed subscriber refuses
  `seal`.
- `ArchivePublisher::resuming` answers a `ResumeRequest` with a version 2
  stream (WIRE.md §8.2), so a copy continues across a reconnect or a
  restart instead of catching up into a new archive. Each stream the copy
  holds continues from a sync point the publisher picks: the copy's newest
  row when the publisher has sealed nothing past the copy's watermark,
  otherwise a point inside no segment of either side, picked as WIRE.md
  §8.2 gives, with a `Sync` to it unless it is the copy's watermark, then
  the publisher's segments above it as `SegmentAfter` frames. A span
  retention removed past the copy's newest row is reported as
  `Unavailable`, on resume and while tailing. While tailing, a seal is
  shipped as `SegmentAfter` frames, so a seal that outruns a poll is not an
  error as on version 1. A request ahead of the publisher's archive, or a
  stream with no sync point, is refused.
- `Applied::rows_repeated` counts the rows of a `Rows` frame a `Subscriber`
  did not write because they were at or below the newest timestamp the
  connection had already delivered for their stream, or repeated a
  `(stream, ts)` within the frame.
- `Writer::encoder_version`, the version the archive's encoder reports.
- `Transaction::record_stream_bound` and `Transaction::record_caller_row_bound`
  record a stream's or a caller-row name's bound in `bounds` (FORMAT.md
  §3.7), as a copy does for the rows a time-bounded copy left out.

### Fixed

- A retention pass failed with `SQLITE_BUSY` at once when another
  connection held the write lock, instead of waiting for the busy timeout.
  Its transaction's first statement reads, and SQLite does not wait when a
  deferred transaction that has read asks for the write lock. Retention now
  begins `IMMEDIATE`, taking the lock at `BEGIN` through the busy handler.
  Present since 0.1.0.
- A seal deletes the WAL rows its segments cover in the same transaction as
  the segments. The writer used to delete them in a separate commit after the
  seal, so a crash between the two, or a failed delete, left the segments
  committed and the covered rows in the `wal` table. Reads never returned
  those rows, but they took space until the stream sealed again or retention
  evicted them. A failed delete also skipped the deletes of the streams after
  it in the batch, and a retry of the seal did not make them. Now a failed
  delete undoes the whole seal: a retryable error defers it, and any other
  error stops the writer, as before. Archives written by earlier versions may
  still hold covered rows, and reads still skip them. Present since 0.1.0.
- `ArchivePublisher` never shipped a clock offset whose timestamp was at or
  below one it had already shipped. Offsets are not recorded in timestamp
  order: a seal records its observation at the newest row it sealed, so
  sealing one stream to 100 and then another to 80 records 80 after 100,
  and the copy never received the 80. `SourceWriter::clock_offset` with an
  earlier timestamp did the same. Every offset recorded after the publisher
  opened, and every offset at or after a catch-up's `since` held when it
  opened, is now shipped once. Present since 0.2.0.
- `FrameReader::next_frame` returned `Ok(None)`, the clean end of a stream,
  for a stream that stopped one to three bytes into a frame's four-byte
  length prefix, so a cut that landed there read as the end of the
  recording. It is now an error, as a cut anywhere else in a frame already
  was. Present since 0.2.0.
- `Subscriber::apply` accepted a `Handshake` for an ordinal an earlier
  handshake on the connection had already assigned. It created a second
  source and sent every later frame for that ordinal to it, and the first
  source stopped receiving with nothing said. Such a handshake is now
  refused, before any source row is written. Present since 0.2.0. A caller
  that fed a reconnect's frames to the same `Subscriber` now gets this
  error where it used to get a duplicate source; open a new `Subscriber`
  per connection: `Subscriber::new` on a new archive, or
  `Subscriber::resume` on the copy.
- `Subscriber::finish` finalized a complete source whose publisher had sent
  no `ClockOffset` frame with the observation `(0, 0)`, so the copy's
  `clock_offsets` held an entry no publisher made. It now finalizes such a
  source with no observation. Present since 0.2.0.
- A `Rows` frame that repeated one row the connection had already
  delivered, such as a frame an at-least-once transport sent twice, lost
  every row in it: the repeat collided in the subscriber's WAL, and a
  collision costs the writer the whole tick. `Applied::rows` still counted
  them all. The subscriber now drops the repeats and writes the rest. A row
  older than one the connection already delivered for its stream, which
  0.7.1 wrote, is now dropped too and counted the same way.
  `Applied::rows` counts the rows handed to the writer, which commits them
  by the next `Subscriber::sync`. Present since 0.2.0.
- A `Subscriber` accepted a `Handshake` whose source was written with an
  encoder version other than its own, though WIRE.md §7 said such a
  subscriber is refused. It then sealed the publisher's rows with an
  encoder not known to decode them, and its copy's `encoder` key named its
  own version. The handshake is now refused before any source row is
  written; either side reporting no version is not a mismatch, as on every
  read path. Present since 0.2.0.
- `ArchivePublisher::next` put every row of a source since the last poll
  into one `Rows` frame. Past `MAX_FRAME_BYTES` (64 MiB) that frame could
  not be encoded, and the publisher's cursor had already moved past its
  rows, so the next poll shipped none of them. An interval's rows are now
  split across several `Rows` frames sharing its `seq` (WIRE.md rule 6). A
  subscriber built on an earlier release applies split frames as it applies
  any other. Present since 0.2.0.
- A call to `ArchivePublisher::next` that returned `Err` had already moved
  the cursors of every source it polled before failing, and of the failing
  source's index entries and clock offsets, so a later call never sent
  those frames; a missing index entry made the subscriber skip every later
  row of its source. A failed call now leaves the publisher as it was.
  `next` also fails, where it used to return a frame that could not be
  encoded, when one row, or on protocol version 1 a segment of a stream
  first seen sealed, makes a frame above `MAX_FRAME_BYTES` on its own; that
  error repeats on every call and holds back every source until the row is
  discarded with `discard_live_rows`, or the segment evicted.
  Present since 0.2.0.
- A seal whose encoder returned a segment with a `last_ts` that is not the
  timestamp of one of its input rows panicked the writer thread, so every
  source's handle reported `WriterGone` and `Writer::join` returned "the
  archive writer thread panicked". The span passed the contract check
  whenever the count of input rows inside it matched `rows`, for example one
  row over `[20, 25]` from rows at 10, 20 and 30. Present since 0.1.0.
  `segment::materialize` now refuses as `Error::EncoderContract` a segment
  whose `first_ts` or `last_ts` is not an input row's timestamp, on the
  seal, copy and read paths. An encoder whose `first_ts` was off a row
  sealed without error in 0.7.1 and is now refused, which ends the writer
  as any encoder breach does.
- `read::stream_range` returned nothing from the live tail for an encoder
  that needs an earlier row of the tail to encode the rest, such as one
  that states a schema in the first row after a seal. Present since 0.1.0.
  When the tail holds a row in the range it is now encoded whole, as
  `read::read_archive` encodes it, so the tail segment can hold rows before
  `start` and after `end`, as a sealed segment at the edge can; filter by
  timestamp; a caller that read only the tail and relied on it being cut to
  the range must now filter. When the tail holds a row in the range, an
  encoder error on any live row now fails the ranged read, as it fails
  `read_archive`.
- `ArchiveMut::open` and `Writer::open` refused a SQLite database that is
  not an archive as `Error::NotAnArchive`, then modified it: the refused
  read-write connection was the last one on the file, and SQLite
  checkpoints a WAL database when that connection closes, so a foreign
  database with commits in its `-wal` had them folded into its main file
  and the `-wal` deleted. The same happened to an archive refused for its
  schema version. A refused open no longer folds a `-wal` that holds
  commits into the main file: both are left as they were, though a refused
  `Writer::open` can leave a `-shm` beside them. A non-WAL database with a
  hot rollback journal is still rolled back by the open. Present since
  0.1.0.
- `rewrite::copy_sources_into`, and every copy built on it, lost the live
  rows of a source that its encoder left out of the tail's segment: a
  trailing run it drops (a record still incomplete), or the whole tail when
  it returns no segment. The source keeps those rows live until its next
  seal; the copy encoded the tail and copied only the segment. Those rows
  are now copied into the destination's WAL, where they stay live. A
  stream projected with `CopySpec::keep_columns` still leaves them out,
  because a WAL row cannot be projected. Present since 0.1.0.
- A source whose `SourceWriter` was dropped without `finalize` kept its
  heartbeat going for as long as its `Writer` ran, so `HeartbeatWatch`
  reported a running writer for a source nothing could append to. Its
  heartbeat now stops when its handle is dropped, and a reader sees it as
  stopped; the writer's other sources go on beating. Present since 0.3.4.

## [0.7.1] - 2026-11-11

### Added

- `SourceWriter::discard_live_rows` and `ArchiveMut::discard_live_rows`
  delete the live WAL rows (the rows after a stream's newest sealed row, or
  every row of a stream with no segment) of the streams a predicate accepts,
  and keep the streams' segments. A caller whose encoder cannot seal a
  stream's rows can remove them and keep what the stream sealed before. Through a running writer the only way before was
  `evict_streams_before` at `i64::MAX`, which deleted the segments too. The
  discard is not replicated.

## [0.7.0] - 2026-11-09

### Changed

- **Breaking:** rusqlite is 0.41 (was 0.40), which bundles SQLite 3.54.0 or
  later through libsqlite3-sys 0.39. This clears RUSTSEC-2026-0459 (libsqlite3-sys
  before 0.39, from a CVE in the bundled C SQLite). rusqlite types appear in
  the public API, so a caller must use the same version: `Error::Sqlite`
  holds a `rusqlite::Error`, `Error` implements `From<rusqlite::Error>`,
  `Error::sqlite` takes a `rusqlite::Error`, and `Error::sqlite_code`
  returns a `rusqlite::ErrorCode`.
- On wasm32-unknown-unknown, SQLite comes from sqlite-wasm-rs, not
  libsqlite3-sys, and dendro holds it below 0.6 (0.5.5 bundles SQLite
  3.53.0), as rusqlite 0.40 did: sqlite-wasm-rs 0.6 links only in a program
  that supplies its `rust_sqlite_wasm_host_*` symbols. SQLite 3.53 predates
  the fix for RUSTSEC-2026-0459, which needs a database opened together with
  a `-wal` file. `Archive::open_bytes` opens an image in memory with no
  `-wal` file. `Archive::open` and `ArchiveMut::open` also build for wasm32,
  where a path names a file in sqlite-wasm-rs's in-memory VFS, which holds
  only files the program put there; a program that puts an untrusted
  database and `-wal` pair there and opens it by path can be exposed.
- **Breaking:** the minimum supported Rust version is 1.89 (was 1.88), the
  floor rusqlite 0.41 sets.
- `Archive::serialize` copies the database into a private in-memory database
  with SQLite's backup API and serializes the copy, because rusqlite 0.41's
  `Connection::serialize` takes `&mut self`. Its signature is unchanged,
  `open_bytes` reads what it returns, and it holds one more copy of the
  database in memory than before while it runs (two more for an archive
  opened with `open_bytes`).

## [0.6.2] - 2026-11-06

### Changed

- `Archive::open` opens a finished archive (at least one source, every
  source finalized) read-write with `query_only` set. When it is the last
  connection to close, SQLite checkpoints the WAL and removes the `-wal`
  and `-shm` files. Previously every read of a finished archive left both.
- A read can change a finished archive's bytes and modification time: if a
  reader was open when the writer closed, the sidecars remain, and the next
  read checkpoints them into the file.
- The reader does not checkpoint an archive with an unfinished source, or
  one that gained or resumed a source before the handle dropped.

## [0.6.1] - 2026-10-27

### Added

- `Frame::SourceUpdate` (wire kind 6, WIRE.md §4.6): a source's labels and
  metadata after its handshake, both maps whole, and `ts`, the publisher's
  wall time when it saw the change. `Subscriber` replaces its copy's labels
  and metadata with them, except the copy's `encoder` and `writer_sessions`
  where it has them; any other key the publisher removed is removed. It
  counts them in `Applied::source_updates`. A `FrameReader` on dendro 0.3.0
  or later that does not know the kind skips it (WIRE.md §7);
  `wire::decode_payload` before this release refuses it.
- `SourceWriter::set_identity` and `ArchiveMut::set_source_identity`, which
  replace a source's labels and metadata in one transaction, keeping the
  source's `encoder` and `writer_sessions` where it has them, since they
  describe the file's own encoder and writer sessions; every other key,
  `events` included, is replaced. `Transaction::set_source_identity` writes
  both maps as given.

### Changed

- `ArchivePublisher::next` reads the archive's sources on every poll. It sends
  a `SourceUpdate` for a source whose labels or metadata changed since they
  were last sent, ahead of that source's other frames, and a `Handshake`,
  with the next ordinal, for a source created after the publisher opened,
  followed by what the opening catch-up would ship for it: segments and clock
  offsets from `catching_up`'s `since` (all of them for `tailing`), index
  entries and live rows. Before this the publisher read the sources once,
  when it opened, so a subscriber kept the identity it saw at connect and
  never received a source added later. A caller of `next` that assumed a
  fixed set of sources now sees handshakes after the first batch.

### Fixed

- `ArchivePublisher::next` ships as `Segment` frames the sealed rows of a
  stream that had no rows when a `tailing` publisher opened, no segments
  when a `catching_up` one opened, or that did not exist then, and that was
  sealed before a poll shipped any of its rows. Such a stream lost those
  rows without an error: it had no cursor to compare the seal's watermark
  with, and the live tail held only the rows after the seal. Every stream of
  a source created after the publisher opened and handshaken while empty was
  exposed to this.

## [0.6.0] - 2026-10-19

This is 0.6.0, not 0.5.2. Archives this release creates are schema version
5, which releases up to 0.5.1 refuse (`unsupported archive schema version
5`). A patch release would reach `dendro = "0.5"` callers on a `cargo
update`, and a process on the new build would then write files that their
other processes, still on the old one, cannot open: the same break-by-upgrade
the minor exists to prevent (see 0.2.0 below). `Error` gains variants, which
`#[non_exhaustive]` allows, and `Error::UnsupportedSchema` now reports
`reads: 4`.

### Added

- Archive-level documents: named JSON documents that belong to the archive
  rather than to a source, in a new `documents` table (FORMAT.md §3.6). A
  document is `(kind, name)` with a caller-chosen `schema` string naming its
  body's type and version. Writes append a revision and never overwrite one;
  the current revision is the newest, and a delete is a revision with no
  body. Written with `ArchiveMut::put_document`, `put_document_if_current`
  (which takes the uuid of the revision the caller read, and is refused as
  the new `Error::DocumentConflict` when another revision is current) and
  `delete_document`, which return the new revision's `archive::RevisionId`
  (id and uuid), so conditional saves chain without a read between them;
  the same three on `Transaction`, and on `Writer` for an archive being
  recorded, which an `ArchiveMut` cannot open. Read with
  `Archive::document`, `documents`, `document_kinds` and `document_history`
  (types `archive::{Document, Deletion, Revision}`). A body must be JSON
  (RFC 8259, no nesting limit). Kinds beginning `dendro.`
  (`archive::RESERVED_KIND_PREFIX`) are refused.
- `rewrite::copy_documents_into`, which copies every document revision of
  one archive into a destination transaction, skipping revisions the
  destination already holds (by uuid) and failing on one it holds with
  different contents. It returns `archive::CopiedDocuments`: the revisions
  inserted, the documents whose current revision came from this input, and
  which of those displaced a revision they do not supersede (`forked`, each
  an `archive::Fork` with the displaced and current revisions' uuids), for
  a combine that must choose or rename.
- `Archive::schema_version`, and `Error::SchemaTooOld`, returned for a
  document written into a v4 archive.

### Changed

- **Breaking (format):** the schema version is 5 (was 4). Every archive this
  release creates has the `documents` table and is stamped 5; this release
  reads 4 and 5. A v4 archive reads as holding no documents, and is still
  written in place as v4 (a writer resumes it, metadata edits and compaction
  run), but no document is written into it: copy it forward with
  `rewrite::copy_sources_into` into a new archive, which is v5. The reason
  is in FORMAT.md §8: 0.5.1's copier drops a table it does not know, and
  documents are data people wrote.
- **Breaking (format):** on schema 5 the caller's per-segment index is a
  row of a new `segment_indexes` table, keyed like its segment, instead of
  the `segments.caller_index` column (FORMAT.md §3.2). SQLite stores a
  row's columns in order and spills a large BLOB onto overflow pages, so an
  index after the segment bytes was reachable only through them: reading
  every index of a cold archive cost as much I/O as reading the segments.
  `Archive::read_segment_indexes` now reads no segment row on v5. The table
  cascades on segment delete, so retention, compaction and
  `Transaction::delete_segment` remove an index with its segment. A v4
  archive keeps its indexes in the column, is written there when written in
  place, and is read through the same API; a copy into a new archive moves
  them to the table. The Rust API is unchanged: `SegmentRow::caller_index`
  and `insert_segment_with_index` carry the index as before.
- **Breaking:** `SegmentEncoder::encode` and `encode_after` take
  `&segment::EncodeContext` in place of the stream name, and
  `segment::materialize` takes one too. The context carries the stream
  (`ctx.stream`), the source's row id in the archive (`ctx.source_id`) and
  its uuid (`ctx.source_uuid`). Before, an encoder was told only the stream
  name, which one writer with several sources (two hosts recording `cpu`)
  repeats, so an encoder keeping per-stream state could not key it. The
  writer, a reader materializing a tail and a copy all pass the source the
  rows are in; a copy passes the source archive's, not the destination's.
  The struct is `#[non_exhaustive]`, so fields are added without a break.
  For an implementor: replace `stream: &str` with `ctx: &EncodeContext<'_>`
  and read `ctx.stream`; calls an implementation makes to its own `encode`
  or `encode_after` (an `encode_after` that falls back to `encode`, say)
  pass `ctx` instead of the stream too. metriken-storage needed about eight
  lines in three files. A caller driving an encoder itself (a test) builds
  one with `EncodeContext::new(source_id, stream)`. Key state that outlives
  one archive by `source_uuid`: a copy renumbers `source_id`.
- `rewrite::copy_sources_into` also copies the source archive's documents,
  every revision, whatever the `CopySpec` selects. Called once per input,
  as a combine does, it carries each input's documents; call
  `copy_documents_into` first for the report.

## [0.5.1] - 2026-10-19

### Added

- `ArchiveMut::update_source_labels`, which replaces one source's labels in
  place, as `update_source_metadata` replaces its metadata. The source keeps
  its `uuid`. An assembly of several archives uses it to tag each copied
  source (an A/B arm) without rewriting segments.

## [0.5.0] - 2026-10-14

### Changed

- **Breaking:** arrow and parquet are 60 (were 58). Parquet 59 and later no
  longer depend on `thrift`, which clears GHSA-2f9f-gq7v-9h6m (thrift 0.17).
  Arrow and parquet types appear in the public API, so a caller must use the
  same major version: `segment::encode_batch` takes an arrow `Schema` and
  `RecordBatch`, `segment::writer_props` returns a parquet
  `WriterProperties`, `CompactSpec::writer_props` and
  `CopySpec::writer_props` hold one, `MergeInput` carries parquet
  `KeyValue`s and arrow `Fields`, `MetadataMerge::finish` returns
  `KeyValue`s, and `ColumnFilter`'s methods take an arrow `Field`.
- **Breaking:** the minimum supported Rust version is 1.88 (was 1.85), the
  floor arrow and parquet 60 set. Parquet 59 would clear the advisory at
  1.85; 60 matches the metriken crates, which take arrow and parquet types
  across this API and move to 60 with it.

## [0.4.2] - 2026-10-13

### Added

- `SourceWriter::seal_capped(batch, max_rows)`: a seal that writes no
  segment with more than `max_rows` WAL rows. A stream with more live rows
  than that is sealed as consecutive segments of `max_rows` rows, oldest
  first, and a last one with the remainder (7 live rows at a cap of 2 are
  segments of 2, 2, 2 and 1), each with its own catalog entry and `seq`,
  all in the batch's one transaction. The cap counts WAL rows, as the
  catalog's `rows` does, not the parquet rows an encoder writes for them.
  Only the row cap is applied: the byte cap and the age bound remain
  triggers for when the caller seals, because the writer does not have the
  byte estimate the caller's `SegmentAccount` charged per row. A seal that
  is deferred (its transaction could not commit) leaves its rows live, and
  the next capped seal of the stream splits them with the rest.
- `SegmentEncoder::encode_after(stream, before, rows)`: how a capped seal
  encodes each part after the first, with the stream's earlier live rows
  as `before`. The default ignores `before` and calls `encode`, which is
  right when every row decodes on its own. An encoder whose rows depend on
  earlier ones (a schema carried only by the first row after a seal) must
  implement it before its caller uses `seal_capped`. A part whose segment
  drops a row at an edge it shares with another part, or that yields no
  segment, abandons the split for that stream, which is then sealed as one
  segment as `seal` would, so a split never loses a row. That holds only
  for an encoder whose segment reports the rows it wrote: one that claims
  rows it skipped hides the gap from this check.
- `Evicted::held_streams`: how many streams a writer retention pass left
  out because their seal was deferred and still could not commit.

### Fixed

- A writer retention pass (`SourceWriter::evict_before` and its variants)
  deleted the live rows of a stream whose seal had been deferred, the same
  as any other live row past the cutoff. For an encoder whose rows depend
  on an earlier one (a schema stated once at a segment's start), that cut
  the row the survivors needed, and the next seal decoded none of them.
  The writer now remembers which streams' seals deferred, seals them at the
  start of the next pass (retried like any seal), and leaves out of the
  pass any stream it still cannot seal; that stream is evicted by the
  first pass after its seal commits. The stream is left out whole, its
  sealed segments and caller rows included. While a stream is held, a
  whole-source pass runs stream by stream, so a `CallerRowFloor` is asked
  for every stream name rather than only the names with caller rows. A
  pass after a deferral first retries the deferred streams' seals, each in
  its own transaction, on the writer thread; after the first one that
  still cannot commit (one retry schedule: up to four busy timeouts and
  310 ms) the rest are held without being tried. A retried seal that
  fails with an error that is not retryable, such as an encoder error, is
  not held: it is logged, the pass evicts the
  stream's live rows as it did before, and a `Seal` of the stream that
  fails the same way stops the writer, as it always has.
- A seal put every live row of a stream into one segment, so a caller that
  checked `SegmentAccount::is_due` once after several rows had arrived
  (frames that queued while a slow seal ran) got segments past its
  policy's `max_rows`: 3- and 4-row segments against a cap of 2 at 10 Hz
  with ~350 ms seals. `seal_capped` with the policy's `max_rows` bounds
  them. `seal` is unchanged.

## [0.4.1] - 2026-10-12

### Added

- `rewrite::compact_with` and `rewrite::compact_stream_with`: compaction
  with a caller-supplied `rewrite::MetadataMerge` that decides the merged
  segment's file key-value metadata. It is a fold over the run's segments in
  order, each given once as a `rewrite::MergeInput` (its metadata, columns
  and row count): `start` with the first, `extend` with each next one, which
  may refuse it and so end the run before it, and `finish` for the segments
  merged. A segment the `SchemaPolicy` refuses ends the run before the merge
  is given it. A merge that keeps what it has decoded in its `Run` costs time
  linear in the run. `compact` and `compact_stream` use
  `rewrite::IdenticalMetadata`, which merges only segments whose metadata has
  the same entries; its `Run` is `rewrite::IdenticalMetadataRun`. A caller
  whose metadata changes at every segment, such as a list of the occupants
  the rows refer to, which changes whenever the population does, can merge
  across those changes by combining the lists.
  `MergeInput::new` builds an input by hand, for testing a merge without an
  archive; `MergeInput::rows` is the segment's parquet row count, which for a
  stream that writes several parquet rows per WAL row is larger than the
  catalog's `SegmentMeta::rows`.
- `rewrite::compaction_opens` (`test-support`): how many segments compaction
  has opened on the calling thread.

### Fixed

- Compaction (`rewrite::compact`, `rewrite::compact_stream`) cataloged a
  merged segment's `rows` as its parquet row count. Everywhere else the
  catalog's `rows` counts the WAL rows a segment covers (the seal path
  writes it, and `segment::materialize` refuses a segment whose count
  differs), and the two differ for an encoder that writes several parquet
  rows per WAL row, such as a long layout with one parquet row per occupant
  per WAL row. On one long recording, 0.4.0's `compact` took a
  `cpu_usage_task/occupants` stream from 3,383 catalog rows to 264,286, and
  with `CompactSpec::unioning_fields` it also took `cpu_usage_task` from
  34,678 to 76,182,021 and metriken's `ArchiveReader::interval()` from 1 s to
  0.001 s; this release's caller merge would have done the same to
  `cpu_usage_task` without the fix. A merged segment now catalogs the sum of
  its inputs' `rows`. Segments already compacted keep the inflated count, and
  the compaction planner, which sizes runs by that count, treats each as over
  any target below it, so they are not merged again.
- Compaction (`rewrite::compact`, `rewrite::compact_stream`) did not carry
  the parquet file key-value metadata of the segments it merged into the
  merged segment's file metadata. Under `StopAtChange` it moved the entries
  into the merged file's embedded `ARROW:schema`, and under `UnionFields` it
  dropped them entirely, so a caller that describes a segment there (a
  layout marker, a per-column list of what the rows refer to) got a merged
  segment that read as a different kind of segment. The merged segment now
  carries its inputs' metadata, Arrow's schema entry aside, with an input's
  value replacing the writer properties' for the same key. A run stops
  where any input's metadata has different entries from the first's,
  compared without regard to their order, under either `SchemaPolicy`;
  before, only `StopAtChange` stopped there, because it compares whole
  Arrow schemas, and `UnionFields` merged across the change. Segments
  already compacted are not repaired.
- `rewrite::project_segment_columns` wrote a key twice when the writer
  properties and the segment both carried it. The segment's value now
  replaces the properties', as in compaction.

## [0.4.0] - 2026-10-11

### Changed

- **Breaking:** a feature `archive`, on by default, gates the container and
  everything that reads or writes it: `archive`'s SQLite part, `read`,
  `rewrite`, `segment`, `replicate::ArchivePublisher`, the `Error::Sqlite`
  variant, `Error::sqlite`, `Error::sqlite_code` and
  `From<rusqlite::Error> for Error`, and the arrow, bytes, parquet, rusqlite,
  serde_json and tracing dependencies. `write` implies it. With no features
  the crate is the replication wire (`replicate::{Frame, wire, IndexKind,
  IndexState, NO_INDEX_STATE}`, `keys`, `archive::{WalRow, SegmentMeta}`,
  `seal`, `Error`) and has no dependencies. A user that sets
  `default-features = false` and reads archives adds
  `features = ["archive"]`. `Error::is_retryable` and `Error::is_constraint`
  are false without it.

### Fixed

- The docs.rs build. It failed for 0.3.3 and 0.3.4 because nightly removed
  `feature(doc_auto_cfg)`; the crate now enables `feature(doc_cfg)`.

## [0.3.4] - 2026-10-02

### Added

- A writer heartbeat. `sources` gains two nullable columns, `heartbeat` and
  `heartbeat_interval_ns` (no schema version change, FORMAT.md §3.1 and §8).
  The writer sets the interval when it adds or resumes a source and bumps
  the heartbeat of every source it has open every `HEARTBEAT_INTERVAL`
  (5 s), whether or not it has rows to commit, until the source is
  finalized. A writer that reopens an older archive adds the columns.
  Copies carry both values unchanged.
- `SourceRow::heartbeat` and `SourceRow::heartbeat_interval_ns`, and
  `archive::HeartbeatWatch`, which turns successive reads of a source into a
  `WriterState`: `Complete`, `Live`, `Stopped` (the heartbeat has not
  changed for `STOPPED_AFTER_INTERVALS` = 3 intervals: a killed writer or a
  copy) or `Unknown` (no heartbeat).
- `writer::HEARTBEAT_INTERVAL`, `archive::STOPPED_AFTER_INTERVALS`,
  `Transaction::set_heartbeat`, `Transaction::set_heartbeat_interval`,
  `Transaction::beat` and `ArchiveMut::ensure_heartbeat_columns`.
  `WriterState` is `#[non_exhaustive]`. A resumed source continues its
  heartbeat count; an interval of zero or less reads as `Unknown`.
- `Writer::create_beating_every` (feature `test-support`) chooses the
  heartbeat interval.

## [0.3.3] - 2026-09-29

### Added

- `ColumnFilter::projects(stream)`, default `true`: a stream it returns
  `false` for is copied as it is by a `keep_columns` pass, sealed segments
  byte for byte and its tail unprojected. For a companion stream whose
  columns a field-by-field filter cannot tell from the data's.

### Fixed

- `project_segment_columns` keeps the source file's key-value metadata
  (all but `ARROW:schema`, which the writer writes for the projected
  schema). It wrote the projection with only the caller's properties, so a
  segment marked by its caller (a layout, a list of what its rows refer to)
  lost the mark and could read back as another kind of segment.

## [0.3.2] - 2026-09-28

### Fixed

- `Archive::vacuum_into` works on the read handle. `Archive::open` sets
  `query_only`, and SQLite refused `VACUUM INTO` under it ("attempt to write
  a readonly database") although the statement writes only the
  destination, so a live archive, which allows a second party no other
  handle, could not be dumped this way. `query_only` is lifted for the one
  statement and restored on every path; the connection is still
  `SQLITE_OPEN_READ_ONLY`, so the archive stays unwritable.

## [0.3.1] - 2026-09-28

### Added

- `Archive::last_caller_row_at_or_before(source_id, stream, upto, pred)`:
  the newest caller row at or before `upto` that `pred` accepts, walking
  back and decoding rows only until one matches. A reader of a log that
  restates its state periodically finds the restatement to replay from
  without reading the log from its start.

## [0.3.0] - 2026-09-27

### Changed

- **Breaking:** `Frame` is `#[non_exhaustive]`. A `match` on it needs a
  wildcard arm; adding a frame kind is then not a breaking change.
- `FrameReader::next_frame` skips a frame of a kind it does not know and counts
  it in the new `FrameReader::skipped`, as `WIRE.md` §7 already said it did. It
  returned an error, so a subscriber older than its publisher stopped at the
  first new kind rather than losing only what that kind carried.
  `decode_payload` on a single payload still refuses an unknown kind.

### Fixed

- `verify` returned an error when SQLite's integrity check ran into the damage
  it was walking and failed partway with `SQLITE_CORRUPT`. That is the check
  finding corruption, and it is now reported as `Problem::Corrupt` like any
  other line. Damage to page 2, the first pointer-map page, reproduced it on
  every archive; a new test sweeps a damaged page across the file.

## [0.2.2] - 2026-09-25

### Added

- **`caller_rows` floors on retention.** `ArchiveMut::evict_before_with_floor`
  and `evict_streams_before_with_floor`, and the `SourceWriter` methods of the
  same names, take a floor function (`CallerRowFloor`, boxed as
  `writer::CallerRowFloorFn`). The pass calls it once per name it touches,
  inside its transaction and after the segment and WAL deletes, with the
  oldest row that name still holds, and deletes the name's caller rows only
  below `min(floor, cutoff)`. The existing eviction methods are unchanged.

  Retention cut a stream's `caller_rows` at the segment cutoff, in the same
  transaction as the segments, with no way for the caller to keep more. For an
  identity log of `Full` and `Delta` entries, a cutoff between a `Full` and
  the deltas after it deleted the `Full` while the deltas and the rows they
  describe remained, so a reader could not attribute those rows. The caller
  knows which entry is a `Full` and dendro does not read the blobs, so the
  caller supplies the floor: the latest `Full` at or before the oldest row the
  stream still holds, or `i64::MIN` for a stream with none. The oldest row
  rather than the cutoff, because a segment spanning the cutoff is kept with
  rows older than it; and asked inside the pass, because a seal between a
  caller's own query and the pass can create such a segment.
- `SourceWriter::evict_before` was documented as fire-and-forget. It waits for
  the pass and returns its result; the doc now says so.

### Changed

- `Frame::Rows.seq` **counts intervals, not frames**, and a gap means intervals
  the subscriber did not receive — *not* "frames lost in transit and nothing
  else", which 0.2.1 said and which no publisher that declines to buffer can
  hold.

  Rule 6 assumed a publisher can always emit. One that refuses to buffer without
  bound for a stalled consumer cannot, and buffering without bound is the worse
  failure. So an interval may legitimately go unserved, and the contract now has
  three states rather than two: served with data, served with nothing (the empty
  frame), and not served (a gap).

  This does **not** reinstate the interval index. A per-interval counter kept by
  the producer's own loop needs no clock and does not alias; dividing an
  observation timestamp still does.
- The `write` feature's description said `std::thread::spawn` "panics at
  runtime" on wasm32. This crate uses
  `std::thread::Builder::spawn`, which returns `io::Result` and is reported by
  name, so the failure is diagnosable rather than a trap. Also records why a
  compile check cannot verify the reader configuration's thread-freedom.


## [0.2.1] - 2026-09-18

### Changed

- `Frame::Rows.seq` is a **plain sequence number** — strictly increasing,
  contiguous, one per frame, not a timestamp — and a gap means **frames lost in
  transit**. This reverses guidance added earlier in this section, which
  recommended an interval index; that recommendation was wrong and is removed.

  It contradicted rule 6, in the same sentence. Rule 6 already requires a frame
  per interval, empty when nothing was observed, so there is no skipped interval
  for a counter to miss — the empty frame is how "nothing was observed" is
  stated. An interval index merges that fact with "a frame did not arrive",
  losing the distinction, and aliases on sub-interval jitter: a reading taken
  slightly early lands in the previous bucket, which invents gaps that did not
  happen and hides gaps that did.

  What survives from that guidance is that `seq` **need not start at zero**,
  which the code never required.

## [0.2.0] - 2026-09-18

**This is 0.2.0, not 0.1.1.** The root re-exports below are removed public
items, which Cargo's SemVer reference calls a major change, and for a `0.x`
crate the minor is the major position. `0.1.1-alpha.0` was the automated
post-release bump (`chore: begin next development iteration`) rather than a
decision, and shipping under it would break `dendro = "0.1"` callers on a
`cargo update`. The replication work on its own would have been a legitimate
`0.1.1`.

**The crate version and the schema version answer different questions.** The
archive schema version is unchanged at **4** -- nothing on disk moves, existing
archives are unaffected, and `FORMAT.md` section 8 governs that surface alone.
The Rust API broke separately. Neither implies the other.

### Added

- `replicate::wire::LENGTH_PREFIX_BYTES`, the offset at which a frame's payload
  begins. `encode` returns a whole frame and `decode_payload` takes the payload
  alone, because `FrameReader` has already consumed the prefix; a caller pairing
  the two by hand needed a bare `4`.
- **Replication**: frame types and a wire codec,
  `Subscriber` (apply frames to an archive) and `ArchivePublisher` (tail one).
  Transport is not included. One frame kind per table that `rewrite` carries, so
  the set has a completeness check rather than a guess; a live tail ships rows
  and the subscriber seals its own, while a catch-up ships sealed segments. An
  index entry stays opaque — the state hash a subscriber needs travels outside
  the blob. The wire format is specified in `WIRE.md`. It is not behind a
  feature — it adds no dependency and builds wherever the crate does, including
  wasm32. `Subscriber` alone needs `write`, because it drives the writer's
  thread; publishing is a read.
- `Writer::add_source_with_uuid`, which carries an identity minted elsewhere so
  a copy **is** the source rather than another one with the same labels.
- `SourceWriter::adopt_segment`, which inserts a segment built elsewhere at a
  stream's next `seq`. Refuses one that straddles the stream's watermark or
  reaches an unsealed row, and reports one the watermark already covers as
  already held rather than as a failure.
- `SourceWriter::clock_offset` and `ArchiveMut::insert_source_with_uuid`, for
  carrying a clock-drift series and an identity that were observed elsewhere.


### Removed

- **Breaking:** the crate-root re-exports of `Archive`, `ArchiveMut`,
  `Transaction`, `Writer` and `SourceWriter`. Spell them by their module —
  `dendro::archive::Archive`, `dendro::writer::Writer` — which is what this
  crate's own tests, doc examples and intra-doc links already did; nothing
  inside dendro used the root path for any of them. `Error`, `Result` and
  `ReadOnly` stay at the root, which is what callers actually reach for.

  The rule is now statable: the error type and `Result` live at the crate root,
  every other type lives in its module. `replicate` already followed it and
  stops being an exception.

### Changed

- `SegmentEncoder::version` documents why it is a borrowed string: the value
  lands in `sources.metadata`, which the format defines as string to string, and
  dendro compares it for equality only. No signature change.

## [0.1.0] - 2026-09-16

First release. The crate is a segmented Parquet archive with a write-ahead
log, in a single SQLite file: rows land in the WAL and are periodically sealed
into immutable parquet segments, with the catalog, retention, crash recovery
and rewriting around them. A row is a timestamp, a wall-clock offset and opaque bytes; what the
bytes *mean* is the caller's, expressed through one trait.

### Added

- Writer, source, stream, segment and row model, with the WAL readable rather
  than a staging area, and snapshot isolation for readers.
- `SegmentEncoder`, the whole schema boundary, plus an encoder version marker
  that refuses a reader whose encoder disagrees with the writer's.
- Per-stream retention by time, with the size accounting a cap needs.
- Reopening an archive and resuming a source, with writer sessions recorded
  and a floor that refuses an append behind where the previous session stopped.
- Out-of-order appends are dropped rather than silently stored, counted per
  source and logged once per stream.
- The caller's time-keyed store, `caller_rows`: opaque rows against
  `(source, stream, ts)` that the archive reads by range, evicts by the same
  cutoff as segments, carries verbatim in every copy, and never decodes or
  merges. `Transaction::insert_caller_rows`, `ArchiveMut::insert_caller_rows`,
  `SourceWriter::caller_rows`, `Archive::read_caller_rows` and
  `Archive::caller_row_streams`; `Evicted::caller_rows` counts what
  retention removed. A store row does not make a stream exist. This is the
  store the schema-churn journal entry owed to a caller that keeps column
  identity in a secondary index.
- An opaque per-segment index slot, so a caller that builds its own index over
  segment contents can keep it in the archive and stay one file.
- `Archive::verify`, reporting every problem it finds in one pass.
- `read::describe`, one call for the whole catalog plus the file's own size.
- Optional wall-clock alignment for segment boundaries.
- `rewrite::compact`, merging a stream's small segments and reclaiming the
  space, measured at 18.2x read and 2.38x size between 400 segments and one.
- `SchemaPolicy::UnionFields`, opting into merging across a column set that
  grew or shrank.
- Rewriting: combine, trim, range-copy and opt-in column projection.
- An archive is exactly a file that carries dendro's header stamp. There is
  no fallback to a catalog table and no legacy schema: a `.rez` recording
  from before dendro is upgraded by rezolus, which still reads it.
- `archive::ArchiveMut`, the write handle, beside `Archive`, which now only reads.
  `Archive::open` is read-only (the former `open_read_only`), works on read-only
  media and on a file another process is writing, and is the only open the
  read paths use. `ArchiveMut::create` makes a new archive; `ArchiveMut::open` takes an
  existing one with SQLite's exclusive locking mode, so it is refused as
  `Error::InUse` while anything else holds the file, and it refuses read-only
  media by name. `ArchiveMut` derefs to `Archive`. Before this, a
  second read-write connection on a file the writer thread held wrote
  silently and left the writer's cached sequence numbers and watermarks
  wrong. Seven crate-internal methods (`open_for_write`, `remove_archive`,
  `next_seqs`, `source_time_span`, `total_wal_rows`, the pragma readers) left
  the public surface, and `ReadOnly::Handle` is gone because a read handle
  has nothing to refuse.
- Each `writer_sessions` entry records the dendro crate version that
  appended, under `dendro`. Provenance for tracing a defect to the sessions
  that had it, never a gate: readability is the header's schema version.
- `keys::PRODUCER_VERSION`, a reserved metadata key for the version of the
  software that produced a source's values. Written by the producer, stored
  opaquely, never parsed. Distinct from `encoder`, which versions the row
  *encoding* and which dendro enforces: a producer that keeps its encoding and
  changes what it measures moves every value while the encoder version stays
  identical, which is the case `encoder` cannot see.
  (rezolus [#1195](https://github.com/iopsystems/rezolus/issues/1195).)

### Notes

- **Minimum supported Rust version is 1.85**, the floor the dependency graph
  sets. Raising it is a minor-version change and is gated in CI.
- The reader configuration (`--no-default-features`) drops the writer thread
  and is what builds for `wasm32-unknown-unknown`. It is a supported
  configuration, tested in CI.

## Before 1.0

These are release commitments tracked here rather than in the journal:

- **`#[non_exhaustive]` on the caller-constructed types.** The types dendro
  returns carry it already. The specification types — `SealPolicy`,
  `CopySpec`, `CompactSpec` — and the model types `Segment`, `WalRow`,
  `SourceMeta` and `SegmentMeta` do not, because marking them requires
  constructors and breaks every struct literal downstream. Each of those
  specification types has already gained a field at least once, so this is
  the one most likely to break a downstream build.
- **`wall_offset` and `clock_offsets` may move.** A row carries a wall-clock
  offset, and the archive derives a per-source `clock_offsets` series from
  it. Both are a telemetry concept living in the container, as the
  encoder-boundary journal entry records. They stay in 0.x because the one
  caller uses them, and they may move into
  the encoder's payload or the source's metadata before 1.0. Build on the
  timestamp; treat the offset as provisional.
- **The encoder boundary has one caller.** Recorded as an open journal entry
  rather than a defect: the generality claim is not yet earned by a second
  implementation.

Done since this list was written: every public field is documented
(`#![warn(missing_docs)]` with warnings denied in CI), and `FORMAT.md` §8
states the compatibility policy.
