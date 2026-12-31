# TLA+ model of the v6 writer and reader protocol

`V6.tla` models the single-file log of `docs/FORMAT-v6.md`: one writer
process and reader processes sharing one file, with crashes. TLC checks it
over every interleaving of a small model. The constant `Variant` picks the
design: `"zeros"` starts at 4fb9615, with close updated to 1532d0a, and
keeps zeros after the log
(`punch_held`, `written_after`, tail cleanup at close and open, and the
full-volume fallback at close); `"pre-zeros"` is the design before it, at
ef65025, which is now superseded code. `Rebase.tla` models the rebase
(§10.6) and its incremental form. `Regions.tla` models the regions
layout of `docs/FORMAT-v6-regions.md`, a design merged in PR #150 and not
yet built (see "What `Regions.tla` models" below).

The model's findings and the run results are in
`docs/journal/2026-12-09-model-checking-the-v6-protocol.md`.

## Running it

TLC is in `tla2tools.jar` from the tlaplus GitHub releases, version 1.8.0
("The Clarke"), SHA-256
`28db9aefb82351b746c3d87cfab58a9c82ae704ebcc9ee7544b79e68462d6f1b`. Keep it
outside the repository:

```
mkdir -p ~/.cache/tla
gh release download v1.8.0 -R tlaplus/tlaplus -p tla2tools.jar -D ~/.cache/tla
shasum -a 256 ~/.cache/tla/tla2tools.jar
```

Java 11 or later runs it (checked with OpenJDK 26). From this directory:

```
./run.sh zeros_asis.cfg      # one config; an optional second argument sets -workers
./run.sh all                 # every config in expected.txt, one at a time
./run.sh classify out/x.log  # what a TLC log shows
```

`run.sh` runs `java -XX:+UseParallelGC -Xmx24g -cp
~/.cache/tla/tla2tools.jar tlc2.TLC -noGenerateSpecTE -workers auto -config
<cfg> -metadir out/<cfg>.states V6.tla` (or `Rebase.tla` for `rebase*`,
`Regions.tla` for `reg_*`).
`-noGenerateSpecTE` stops TLC writing a trace spec module next to the spec
for each counterexample, and `-metadir` keeps TLC's state files under
`out/`, which `run.sh` removes after the run. `TLA2TOOLS` sets the jar's
path and `TLC_HEAP` the heap. TLC's output goes to `out/<cfg>.log`, and a
one-line summary per state of any counterexample to `out/<cfg>.trace`
(`tools/trace.py` for the V6 configs, `tools/rtrace.py` for `reg_*`). `run.sh` prints the result: the violated invariant or
temporal property, `pass` when TLC finished with no error, or `error` for
any other TLC error (a false assumption, a parse error) or a run that did
not finish. `tools/gen.py` writes the V6 and `reg_*` configs; edit it, not their
`.cfg` files. The `rebase*` configs are written by hand. Run times and
state counts are in the journal entry.

## Configs

`tools/gen.py` writes every V6 config from a base (N = 10 cells, MaxId = 6
records, Chunk = 4, one reader, MaxOps = 1, no faults, no crashes) and the
overrides below. A config may also name a state constraint (TLC's `CONSTRAINT`),
which `gen.py` writes into it. `expected.txt` gives the result `run.sh all`
expects for each config. For a config that was never run to the end, "pass"
is an expectation, not a result; `expected.txt` lists those configs.
`run.sh` counts a run as passed only when TLC reports that it finished. The
journal entry has state counts and historical run times.

| config | what it adds to the base | expected |
|---|---|---|
| `prezeros_asis`, `zeros_asis` | the design as it is | `NoCorrupt` (findings 1 and 2) |
| `prezeros_readers`, `zeros_readers` | two readers, one keeping the synced view; sync markers | none found (not exhausted) |
| `prezeros_faults` | failed syncs and truncates; synced view; markers; `NoPowerStoppedView` | incomplete at the 75-minute limit, no violation found (historical runs passed) |
| `zeros_faults` | failed syncs and truncates; synced view; markers | pass (finding 8 fixed; see the journal) |
| `prezeros_crash`, `zeros_crash` | one kill or power loss and one reopen; synced view; zeros: two salts | none found (not exhausted) |
| `prezeros_crash_markers`, `zeros_crash_markers` | the crash configs with sync markers and `FixLostMarker` | pass |
| `*_crash_markers_nofix` | the `*_crash_markers` config without `FixLostMarker` | `WriterReopens` (finding 5) |
| `zeros_fullvolume` | full volume: the zero write and the grow fail | pass |
| `zeros_fullvolume_faults` | full volume, failed syncs and truncates | `NoCorrupt` (finding 4 (c)) |
| `zeros_reopen` | one kill and one reopen, two salts | none found (not exhausted) |
| `zeros_close` | one kill and one reopen, markers, two operations per reader; `NoPowerIdleView` omits unread durable snapshots and inactive writer internals | incomplete at the 75-minute limit, no violation found |
| `zeros_close_fullvolume` | failed syncs, truncates and zero writes; one writer reopen; `Chunk = 2`; `ShapeClose` fixes a live commit, Index, `Closed`, then a 3-cell commit that can fail after reopen | pass |
| `zeros_close_coverage` | the close regression restricted to a successful padded close before any reader starts; a negative reachability assertion for reading the padded log and reopening it | `CloseReopenReadUnreachable` (coverage witness) |
| `mut_noclosezero` | the close regression with zeroing skipped after the fallback | `ClosedHasZeroTail` |
| `prezeros_shape7`, `zeros_shape7` | MaxId = 9 (zeros: N = 13), one reader that only opens, the fixes for findings 1, 2 and 4; the state constraint `Shape7` fixes the records' kinds and lengths to finding 7's log | pass |
| `f7_<base>` | the config `<base>` with `MutNoDamLen`: a restart on a record that does not check names it without reading the length again | `NoCorrupt` (finding 7) |
| `f4_<base>` | the config `<base>` (named after the prefix) without `FixLenRepeat` | finding 4 |
| `f4_zeros_faults_views` | `f4_zeros_faults` checking only `TypeOK` and `ViewsSound` | `ViewsSound` (finding 4 (c)) |
| `prezeros_live`, `zeros_live` | `OpsEnd` and `CloseEnds` under `FairSpec`, N = 8, MaxId = 4 | pass |
| `prezeros_live_nofair` | `prezeros_live` under `Spec`, checking only `OpsEnd` without fairness (either temporal property can fail; checking one makes the reported name stable) | `OpsEnd`: shows `run.sh` reports a liveness violation |
| `mut_nostep6_*` | step 6 never restarts | `ViewsSound` |
| `mut_nopunchheld_*` | the writer punches regardless of `punch_held` | `NoCorrupt` |
| `mut_nonumbercheck_*` | `written_after` takes a record of any number | none found (see the journal) |
| `rebase` | `Rebase.tla`: 4 seals, 2 other changes, 1 segment per step, 2 rebases | pass |
| `rebase_live` | `rebase` under `FairSpec`, checking `Finishes` | pass |
| `rebase_live_nofair` | `rebase_live` under `Spec`, without fairness | `Finishes`: shows the property can fail |
| `rebase_mut_nodrop`, `rebase_mut_keyonly` | a step keeps stale copies; a step compares by seq only | `NeverAbandoned` |

The historical `zeros_close` check without `VIEW` remains incomplete at its
unchanged bounds: last sampled depth 24, 7,523,014 distinct states and
12,657,451 generated, with no violation found and 2,309,367 states queued.

The viewed checks below ran sequentially with four workers and a
75-minute limit each. Both stopped at the limit without a violation and
remain incomplete. Counts are the last TLC progress sample.

| config and view | depth | distinct projected states | generated states | queued |
|---|---|---|---|---|
| `prezeros_faults` (`NoPowerStoppedView`) | 31 | 14,844,564 | 29,771,421 | 1,429,738 |
| `zeros_close` (`NoPowerIdleView`) | 25 | 10,408,749 | 18,785,285 | 2,909,143 |

`zeros_fullvolume_faults` uses TLC's `VIEW NoPowerView` to merge states
that differ only in `dcells` and `dlen` when `PowerLoss = FALSE`. Enabled
actions only
replace or preserve those snapshots; they never use them to compute any
other next-state field. The only invariant that reads either is `TypeOK`,
whose `dlen` bound predicate is kept in the view. All other variables,
including `syncedIds`, stay in it, so every checked invariant has the same
value and every successor has the same projected behavior. With power
loss enabled the view retains the complete state.

`prezeros_faults` uses `NoPowerStoppedView`, which also
omits writer internals once it is down, closed or refused and no writer
opens remain. Every writer action is then disabled, and reader actions
only preserve those internals. The view retains `wpc` and `wend`, the only
writer fields read by the checked invariants, plus all other fields of
`NoPowerView`. It merges stopped handles with the same observable state
without changing their reader behavior or any invariant value. All scenario
bounds stay unchanged; earlier counts describe raw states unless labelled
with `VIEW`.

`zeros_close` uses `NoPowerIdleView`: it also omits writer internals when
`ENABLED WriterStep` is false, retaining `wpc` and `wend`. This includes
idle writers whose quotas are exhausted. Writer enablement depends only
on the non-reader state; reader actions preserve that state, so a disabled
writer stays disabled. Reader results do not use writer internals, and
the invariants use only the retained status/end fields. Equal views thus
have equal invariant values and projected successors here too.

These views apply only to invariant checks; the liveness configs keep the
full state. See [Specifying Systems, §14.3.3](https://lamport.azurewebsites.net/tla/xmxx01-06-27.pdf#page=250)
for TLC's distinction between safety and temporal checking with views.

Check the close fallback and its two witnesses sequentially with:

```
./run.sh zeros_close_fullvolume.cfg 4
./run.sh mut_noclosezero.cfg 4
./run.sh zeros_close_coverage.cfg 4
```

The first must pass. The second must violate `ClosedHasZeroTail` when it
skips zeroing; the third must violate `CloseReopenReadUnreachable`, which
witnesses a reader opening the closed zero-padded log, a writer reopening
it, and a successful item read. Both witness traces are kept in `traces/`.

The configs that look past a finding turn on its switch: `FixSecondIndex`
(finding 1), `FixNoIndexError` (finding 2), `FixCapped` (finding 3) and
`FixLenRepeat` (finding 4, an oracle rather than a fix). None of them is
in either design. `FixLostMarker` (finding 5) is in the code: the forward
reads of an open and of a refresh step over a lost sync marker
(FORMAT-v6.md §2.4, "A lost sync marker"). It is on only in the
`*_crash_markers` configs; the other configs' results were found without
it. A cell does not carry the byte length the code uses to tell a marker's
span from a commit's, so the model reads it from the record table
(`MarkerSized`): the record the writer wrote in that cell, numbered one past
the commit before it, is a marker.

Earlier unviewed runs of the reader, crash, reopen and close configs were
stopped with millions of states still queued; the journal entry gives
their depths and state counts. Those zeros runs used the model of the
8cbc678 `punch_held` rule, before the spec modelled 4fb9615. The close
fallback checks and the safety views described above are newer.
The `*_crash_markers` configs were run to the end; the journal entry's
results table gives their state counts and times.
Running every config to the end, one at a time, would take more than a
day.

## What `V6.tla` models

### The file

`cells` is the file at the level of cells: a cell stands for a run of bytes
the size of a small record or a filesystem block. A cell holds zeros or
`<<id, part>>`, part `part` of record `id`. A record is 1 cell (head, meta
and tail together: an Index, `Closed`, a sync marker, a small commit) or 3
cells (head and meta, body, tail: a commit with a blob). Record ids are
unique per write, so two records written at one offset with one number
differ, as their CRCs would. `rec[id]` is what the record's bytes say:
number, kind, `index_offset`, length, and for a commit the item it adds or
the item it kills; for an Index the live items (its `LiveRecords`).

A frame checks when the head cell and the tail cell hold the same record;
the body is checked separately, as a blob is (§2.4). Cells past `len` read
as end of file.

`dcells` and `dlen` are what survives a power loss. A sync copies `cells`
and `len` to them.

### The writer

One writer handle at a time, with these steps, each its own TLC action so
readers interleave between them:

- start an append (a commit that adds an item, 1 or 3 cells; a commit that
  kills an item; an Index; `Closed`), after truncating a torn tail if the
  last append failed (`truncate_tail`);
- write the record one cell at a time (a reader sees any prefix, §2.4);
- zeros only: `extend_past`, the zeros to the next multiple of `Chunk`
  plus the handle's offset, or one cell past the largest length the handle
  has had (`max_len`); for an Index, `punch_held` is set when its bytes are
  written and cleared when the length moves past `max_len` (§10.1);
- sync: it returns, or (SyncFail) it fails and the writer truncates the
  record and syncs, either of which may fail (TruncFail); `truncate_tail`
  first records the file's length in `max_len`, unless its stat fails;
- a sync marker, allocated and then written with no sync (§2.4);
- punch one dead record (§10.2: before the newest durable Index, not in its
  `LiveRecords`), keeping or not its first and last cell (the partial
  blocks at a run's ends, §10.3); zeros: not while `punch_held`;
- close: Index unless the log ends with one, then `Closed` (or reuse a
  `Closed` record found at writer open). When the file is longer, truncate
  and commit-sync; on failure in the zeros design, punch whole blocks past
  the log and retry the truncate and commit sync. If the punch cannot run
  or fails, or the retry fails, zero the allocated tail and commit-sync.
  A failed zero write or its sync fails close. Finally release preallocation
  (abstracted away) and full-sync (§4.4, §10.1). A successful close may
  leave zeros after the log. Punching can preserve the cells at the tail's
  boundaries, as in the dead-record punch abstraction;
- kill: the process stops, the file keeps every write;
- power loss (PowerLoss): each cell written since the last sync keeps its
  new or its old value, independently, and the length is the new or the
  synced one; every process stops, readers included;
- reopen (§8.1): §4.2 on the frozen file, truncate to the end of the log
  if the file is longer, sync, rebuild the record table; zeros: `punch_held`
  unless the truncate moved the length, and if there is something to
  punch, move the length first.

The filesystem semantics assumed: writes become visible to readers at
once and in cell order within one record; a sync makes every earlier write
and length change durable; nothing is ordered between syncs (Linux page
cache writeback, `fdatasync`); a punch and a truncate are visible at once
and durable at the next sync. ExtendFail models a full volume: the zero
write fails, and the growing `ftruncate` (or the punch of zeros then the
grow) may move the length or not.

### The readers

Each reader runs operations: an open, then up to MaxOps refreshes or reads.
The open follows `log.rs` (`open_counting`, `attempt`, `attempt_at`,
`build`), each read its own step:

1. read the length L (a capped open, the synced view's open over the file
   cut at a held-back commit, reads its cap);
2. read the chunk: every cell below L, in one step (`Search::word`'s 4 MiB
   chunk; the model's files are smaller than a chunk);
3. the backward search, step 3's index, the forward read (§4.2 steps 2 to
   5) and the end-of-log rule are computed from the chunk and a cache of
   frames (`Search::frames`); each frame not yet in the cache is read from
   the file as it is now, one step per frame;
4. `build`: frame every record of the chain again, check the last commit's
   blob, frame the records the index lists in `LiveRecords` (one step);
5. step 6: read the length again; if it moved, read the head at E
   (`being_written`) and, zeros, the whole record at E (`written_after`);
6. the restart rules: "Errors and the length", the equal-error rule, the
   repeated-damaged-record rule, three restarts then `Evicted` or `Corrupt`,
   and short reads.

A refresh follows `refresh_view` and `append_forward` (the two designs differ
in what a file that ends without a framing record means). A read picks an
item of the view and reads its blob; on a mismatch it opens the file again
(§12.3) and returns `Evicted` when that view no longer holds the item,
`Corrupt` when it does and the bytes still do not match. Readers in `Pub`
keep the synced view: `held_back` (pre-zeros: the file is longer than the
commit; zeros: a non-zero cell follows it) and the capped open. The model
returns the capped open's result; `open_view`'s reopen after a capped open
that fails with `Corrupt` is not modelled.

### Invariants

| name | statement |
|---|---|
| `NoCorrupt` | no reader operation returns `Corrupt` (the model has no damage, so any `Corrupt` is wrong); a read returns the record's bytes or `Evicted` by construction |
| `ViewsSound` | every view an open takes, and every fresh open of a read, ends at the end and last record of a log the file had at some instant of the operation (the log an open of the frozen file finds); a synced view's last commit was covered by a sync that returned |
| `WriterReopens` | a writer's open never refuses the file |
| `Durable` | after a reopen, every item added by an acknowledged commit and not killed by one is in the catalog, and no item an acknowledged commit killed is (items touched by a failed commit are exempt, §2.4) |
| `PunchSafe` | the writer never punches a record holding an item its catalog holds |
| `QuietOpen` | an open or refresh during which the file did not change returns a view, not `Evicted`, `Corrupt` or a read error |
| `ClosedHasZeroTail` | zeros: a closed file is at least as long as its log, and every cell from the log end to the file length reads as zero |
| `ClosedIsLog` | zeros, with `TruncFail = FALSE`: a closed file is exactly its log |
| `OpsEnd`, `CloseEnds` | under `FairSpec` (`*_live` configs): every reader operation ends, and a close that starts ends closed or failed |

### What is abstracted away

- Bytes, CRCs and alignment: a record is 1 or 3 cells, a CRC is the
  record's id. Record-shaped bytes inside a blob (a dendro file stored as
  a blob, §4.2's residual cases) are not modelled, nor another file's
  index copied into a blob, nor undecodable metas or unknown kinds.
- One stream of items, no segments, sources, caller rows or documents. An
  item is a commit that holds a live row; a kill is a commit that makes it
  dead. `CarryRows` and the index cadence are not modelled: the writer
  writes an Index whenever it likes.
- Preallocation (`fallocate KEEP_SIZE`) and its release, including the
  one-byte grow and cut at open. After a failed truncate the
  preallocation end is not lowered, so after close's zero fallback the
  release (`set_len(end + 1)`, then `set_len(end)`) can shorten the file
  before the full sync; the model keeps the length unchanged from the
  zero step to the full sync.
- A punch that fails is modelled as freeing nothing. Whether
  `fallocate` punch-hole can fail after freeing part of its range is not
  known here; if it can, a later failed zero write leaves zeros that are
  not a prefix of the tail.
- The search budget (`OverBudget`) and the network-filesystem reopen.
- Rebase and `Superseded` in `V6.tla`; `Rebase.tla` models them apart.
- The chunk of the backward search is read in one step; on a file larger
  than 4 MiB the real search reads chunks at different times.
- `build`, `append_forward` and a refresh's checks each read in one step.
- A failed write (a short write, or a sync marker's failed write in
  `mark_synced`, which truncates the tail) is modelled only as a failed
  sync.
- The writer open's full-volume path (`zero_allocated` when the truncate
  and the punch-then-truncate both fail) is not modelled: the open's
  truncate always succeeds. The failed append's tail-cleanup fallback is
  not modelled either.
- `Punch` may run at any point where the writer is idle. The code punches
  dead records only after a commit's sync returns (`writer.rs:1393` at 4fb9615), after
  an Index (`writer.rs:1894`) and at a writer's open (`writer.rs:1142`).
  The model therefore allows punches the code does not make; a
  counterexample that needs a punch has to be checked against those three
  places.
- A punch of a 1-cell record removes it, apart from the choice to keep its
  first and last cell when the record is 3 cells. In bytes, a record
  smaller than a block often lies inside a run's partial blocks and
  survives the punch (§10.3). The model reaches states the code reaches
  less often; findings 2, 3 and 4 each need such a punch.
- Crashes: a power loss keeps either the current length or the length at
  the last sync. On ext4 an intermediate `i_size` from an earlier journal
  commit can also be durable; the model does not offer it.
- Bounds: the file holds at most N cells, at most MaxId records are
  written, and so on (the configs).

## What `Regions.tla` models

`Regions.tla` models the regions layout of `docs/FORMAT-v6-regions.md`
(the design, merged in PR #150; the model followed its drafts, and round
6 of the model checks the merged text, the draft's round 9; "§R" sections
are its): the file is divided
into fixed regions, each a header and record slots, and the writer moves the head
from region to region, reuses and punches free regions, and cleans by
moving items. Its findings and run results are in
`docs/journal/2026-12-17-model-checking-the-regions-layout.md`.

### The file

A region is a header slot (slot 0) and `K` record slots. The header slot
holds 0 (zeros, torn bytes, anything that does not check) or a header id
`h`; `hi[h]` is what that header says (`seq`, role, `prev_seq`,
`prev_end`, `first_number`, `head_seq`). Roles are head, cold and, with
`Tomb`, tombstone (a free region). A header id is fresh at every header
write, tombstones included, so it stands for `(seq, nonce)`. A record slot holds 0 or a record id;
`rec[id]` is the record, including the header id it was written under,
its seed (§R2.3). The seeded check is "a record checks only under the
header it was written under" (`Checks`); `MutNoSeed` drops the seed and
`MutNoNonce` seeds with `seq` only.

Items are blobs or rows, one per commit that adds one, located by
`<<seq, position, slot>>`. A catalog is a set of `<<item, seq, position,
slot>>`. Commits with operations: `C` adds an item, `K` drops one
(retention), `R` restates one in the head (`CarryRows`), `V` names a copy
that a `Blobs` record (`B`) in a cold region holds (`MoveBlobs`).

`cells` is what a read sees, `dcells` what survives a power loss. A sync
copies the writer's dirty slots to `dcells`. With `PageDrop` a failed
sync may drop dirty pages: they stay visible in `cells` but no later sync
writes them (`dropped`), and eviction (`Evict`) reverts the cells to
`dcells`. A punch is durable at once and is never dropped; with
`PunchLazy` it reaches `dcells` only at the next sync, so a power loss
before it may undo any part of it. A power loss keeps any subset of the
unsynced record slots and tears (zeros) any subset of unsynced headers.

### The writer

One writer, each step its own action so readers interleave: write a
record (commit, marker, `Blobs`), sync it (success or `EIO`), grow the
file by a region, start a region change at the lowest free position, write
and sync its header, write and sync the first `Index`, punch the old
base's tail after `prev_end` (§R6.3; may fail with `PunchFail`; with
`TailLate`, at a later idle state, below), open a
cold region and copy blobs into it, free a region (punch; may fail with
`PunchFail`), close (`Index`, `Closed`), be killed, lose power, and
reopen (§R6.4, with the free set rebuilt from the catalog). A region a
failed `MoveBlobs` names is held (`w.held`) until the change that leaves
the head region has synced its `Index`; a writer open that finds a change
in progress holds the regions it would punch until it has completed that
change. The ghost `g` keeps what the writer's
invariants need: the acknowledged expectation of the catalog, the items a
failed or in-flight commit makes uncertain, and flags for a refused open,
a lost acknowledged effect and an unsafe punch.

### The readers

A reader's operation is an open (§R5), a refresh (§R8.2) or a blob read
(§R8.3), each step one action. An open reads the length and each header
(step 2), picks the head with the highest `seq` and finds its `Index`
(step 3, the search reading in one step), reads the log forward a record
at a time (step 4), checks each item's region against the header vector
(steps 4 and 5) and reads the length and headers again (step 6). A
refresh reads its head's header, reads forward, then probes (§R8.2
round 4): the length, every header, the length again and the headers of
positions it added, every header a second time; it opens again if the
passes differ, if a later head names its region with a `prev_end` before
a commit it holds (a marker there is dropped), if a later head's `Index`
checks or that head's header changed when read after the `Index`, or if
its last record or one the forward read found no longer checks; otherwise
it presents. A blob
read reads the slot, then the region's header again. `Pub` readers keep
the synced view (§R2.5).

The model checks a view against an oracle: the open that a frozen copy of
the file at that instant would give. `rseen` holds the logs the file had
during each reader's operation, and a view must be one of them (for a
synced view, a prefix of one whose commits were all synced).

### Invariants

| name | statement |
|---|---|
| `NoCorrupt` | no reader operation returns `Corrupt` (the model has no damage) |
| `ViewsSound` | every view an open or refresh takes is a log the file had at some instant of the operation; a synced view's last commit was covered by a sync that returned |
| `ViewsNoExcluded` | the draft's claim for refresh (§R8.2, Choice 5): no operation presents a commit after a durable, visible header has excluded it |
| `ViewsCurrent` | round 5's other claim for refresh (§R8.2), checked on the round-5 probe only: no refresh presents a view older than a head header that was durable and visible when the refresh began (one other than the view's base and its in-progress header, with a higher `seq`, whose `Index` checks or which is the newest head: a change header that a later head with the same `prev_*` superseded is left out, since its log is the one the view holds), or one that keeps an in-progress view after the change completed durably before the refresh began. `ViewsSound` does not include it: such a view can be a log the file had during the refresh. The draft claims it for heads synced before the probe (step 3) began; the model checks only those durable when the refresh began |
| `WriterReopens` | a writer's open never refuses the file |
| `Durable` | after a reopen, the catalog holds every item an acknowledged commit added and did not drop, and none an acknowledged commit dropped (items a failed or in-flight commit touched are exempt) |
| `PunchSafe` | no region a durable catalog names is punched or reused; checked at the punch against the durable catalog of that instant, so a catalog that names the region only later (a failed record made the log again by a torn header) is left to `WriterReopens` |
| `QuietOpen` | an open or refresh during which the file did not change returns a view |
| `BlobSound` | a blob read returns the item's bytes or `Evicted`, across region reuse |
| `BlobQuiet` | a blob read of a non-synced view returns `Evicted` only when the item's region header changed since the view's header vector was read |
| `NoHidden` | when a refresh presents after dropping markers past a later head's `prev_end`, the view holds no commit with operations at or past that `prev_end`: the refresh's check of only the view's last record and what its forward read found misses none (`FEval`'s comment gives the argument) |
| `NoRevived` | with `Parts` (the journal entry's round 7): no open or refresh presents an item that was dropped, or an old location of one that was moved, because a part still holds it: the catalog a view presents is the one the writer meant each `Index` in its log to state (the ghost `full`), with the log applied |
| `OpsEnd` | under `FairSpec` (`reg_live`): every reader operation ends |

### Fixes and mutations

Five switches turn on fixes to the draft, each from a finding in the
journal entry; every `reg_*` config but `reg_asis_*` has all of them on:
`FixFailedHold`, `FixErrReread`, `FixRefreshProbe`, `FixPrevEnd`,
`FixDropGone`. Round 4 of the draft has adopted all five. Each
`reg_asis_*` config turns one off, or restores an older rule
(`HoldToHeader`: the hold ends at the header sync; `OpenPunchEarly`: a
writer open punches before it completes a change in progress), and
fails.

The refresh probe's pieces can be left out one at a time with
`ProbeOff`: `pass2` (the second header pass), `len2` (the length again),
`idxhdr` (a later head's header again after its `Index`), `own` (the
view's own header in the probe), `tail` (the tail re-read after it).
Every config has `own` off: no counterexample needs it. `reg_probe_*`
leaves out one other piece and fails. `TailSure` makes the left region's
tail stop checking whenever a change completes (no failed tail punch; a
writer that retries a failed punch, or overwrites the records, matches
this only if it does so before it writes anything else);
`reg_alt_onepass_*` check a single pass under it. `PresentFirst` is round
3's order of the refresh (present, then open again); `MarkerDrop` (on)
drops a marker past `prev_end` instead of opening again; `Restarts` is
the open's restart limit (8, as §R5 step 6). Each
`reg_mut_*` config removes one guard from the fixed model: `MutNoSeed`,
`MutNoNonce`, `MutHdrAfterIndex` (the change writes its `Index` before
its header is synced), `MutNoBlobHdr`, `MutNoMetaReread` (open reads no
header after the metas), `MutNoStep6` (open skips step 6 only),
`MutEarlyFree` (a region is freed before the commit that frees it is
durable). Their traces are in `traces/regions-*.txt`, written by
`tools/rtrace.py`. The counterexamples of `reg_mut_nononce` and
`reg_mut_hdrafterindex` lie about 35 steps deep, beyond a breadth-first
search of the whole space, so those two configs name a state constraint
(`ShapeNoNonce`, `ShapeHdrAfterIndex`) that lets the reader's operations run
only at the points the scenario needs; so do the `reg_probe_*` configs on
the four-header base `reg_twohop` (`ShapeTwoHop`). A constraint only prunes states, so
what it finds is a behaviour of `Spec`.

`TailLate` takes the left region's tail punch out of `Switch`'s step, as
the writer issues it: after §7's full sync that follows the change
(§R7.3), which can come after more commits into the new head, reader
steps or a close, or inside the change's own frees of held positions or
of cold regions nothing keeps. `Switch` queues `<<position, prev_end, left header>>`
in `w.tq`, and `TailPunch` issues it at any later idle or closed writer
state while the position still holds that header; under `PunchFail` it
may fail. A kill, a power loss or a writer open loses the queue, and
`Free` of the position drops its entry. The model's syncs are all full
syncs, so `TailPunch` may come as early as the step after `Switch`.
`TailBad` sets `PunchSafe`'s flag if the punch would remove a slot the
durable log names. `TailLate` excludes `TailSure`. A writer stopped at
the cap can still issue a queued punch from a full sync, while the
model's stopped writer takes no step; `CapN` is 0 in every late config.
The `reg_late_*` configs have it on; `NoLateTail` and `NoTailCut` are
its witnesses. The table that pairs
each of the region writer's file calls, and each reader read, with the
model's actions is in the journal entry's round 9.

### Round 5's design: tombstones

`Tomb` frees a region as the draft's round 5 does (§R2.7, §R7.3): a
tombstone (a header of role tombstone, with the next `seq` and the
writer's `head_seq`) over the header slot, then a sync (`TombSync`), then
a punch of the rest; a failed sync leaves the region unpunched, and the
header slot is never punched. A writer open frees by tombstone too, after
any change in progress has completed. Each free is its own batch.
`head_seq` is in every header: a head header's own `seq`; a cold header's
or a tombstone's, the highest head `seq` the writer had written; a writer
open starts from the highest in the vector. `Probe5` is round 5's refresh
probe (§R8.2): one length read, one pass, open again if a value read has
`head_seq` above the view's `h` (the in-progress header's `seq` when the
view's open found a change in progress, else the base's), or if the
in-progress change's `Index` now checks (`ipidx` in `ProbeOff` leaves this
out); then the tail re-read. A view whose open found a change in
progress reads forward only to that header's `prev_end`. Mutations:
`MutNoHeadSeq` (only a head header above `h` opens again),
`MutPunchFirst` (the rest punched before the tombstone's sync),
`MutSeqNoTomb` (tombstones do not count toward the next `seq`).
`FixIPHdr` is the model's fix to the probe: open again too if the
in-progress position's header is no longer the view's in-progress header.
It reads the `Index` and that header in one atomic step; the rule it
stands for reads the header again after the `Index` (a read before the
`Index` fails, round 4's `FixIPHdr2`).

The round-3 shapes: `ShapeF1` is the journal's round-5 hand trace of the
draft (four positions, one record a region, heads at positions 0, 1, 2,
3, 1, 0, one failed commit); `ShapeLag` a writer at 0, 1, 2, 0 with the
refresh after it has left the view's region; `ShapeIP` an open that finds
a change in progress with its header synced, `ShapeIPAny` one that finds
it at any point before its `Index` sync; `ShapePF` an open while a
`MoveBlobs`'s sync is pending and no refresh.

### Round 6's and 7's rules: mixed reads

`MixedRead` (draft §R2.8): a header read need not be atomic against a
write of the block. A writer step that writes a header slot opens a
window, which the writer's next step (or an eviction) closes; a read of
that slot in the window may return a mix, written `-h` for the write of
header `h`, which does not check and equals no other value (so two mixes
are equal only if they are of the same write). An operation that starts
in the window may present the log as it was before the write. Only four
reads take a mix: the open's vector and its step 6 (`OHdr`, `OS6`), the
probe (`FProbe`), and the in-progress header's re-read (`FIpHdr`). Every
other header read is atomic in the model and returns the new value. That
gives a mix's answer only where the reader holds a value other than the
one being written: a mix and the new value then both differ from it. Where
the reader already holds the new value (its open read the block during
the write), a mix differs from it and the new value does not, and the
model does not explore the mix: §R8.2 step 1 (`FHdr`) and §R5 step 4's
re-read (`OMeta`) would open again or restart, which is conservative, and
§R8.3's header read after a blob (`BHdr`) would return `Evicted` for a
position not in `rmv`, which `BlobQuiet` would report (a needless
`Evicted`, not a wrong read). No config gives these reads mixes. `Probe6` is round 6's probe (§R8.2): a read that does not
check and whose bytes differ from the view's vector there (zeros past its
length) is read again, up to `ReReads` (3) times, then the refresh opens
again; the gone checks (a), the probe's value at the view's head position
or in-progress position is not that header, and (b), a header or
tombstone with `seq` v or h and another nonce anywhere; the probe's
values go into the view's vector. `FixIPHdr2` is round 7's fix for R1 in
separate steps: the in-progress `Index` after the probe, then that
position's header again; a mixed re-read opens again.

`RetryIdx` is the draft's round-8 retry rule (§R6.3, §R6.4 step 1): a
change whose header's sync returned and whose `Index` write or sync
failed writes and syncs the `Index` again, no header (`IdxSame`: the
same `Index` record again from memory, its `high_seq` included, as round
8 words it; otherwise a new `Index` record with the writer's current
`high_seq`); a change whose header write or sync failed writes a new
header (`seq` one more, a fresh nonce) at the same position; a writer
open that finds a change in progress completes it at another position
(the lowest free, or growth) and holds the in-progress position until a
change completes. Off, every retry writes a new header at the same
position (the draft's round 7). `MutOpenReadBack` is the writer open
round 8 rejects: sync (`Reopen`'s step), read the in-progress header back
in a step of its own (`OpenReadBack`), and continue from the `Index` if
it reads the same. `RetryMove` is the model's fix for round 8's live
retry (round 5 of the journal entry): a header failure is retried at
another position too, never over the change's own header, and the
position left is held until a change completes, then freed with a
tombstone. Round 4's `FixRetrySame` (the same bytes again if the header
was still in the page cache) read the cache in the step that wrote,
which no writer can do; it is gone. `MutRetrySameMem` is the buildable
form of it, the change's last header written again from memory over
whatever the cache holds.

`HSBound`: an open carries the highest `head_seq` its vector held, and a
position that holds it, as a bound used while the probe takes the same
value at that position; the refresh drops the bound otherwise (§R8.2
step 6). `MutHSBNoPos` applies the bound without the position check.

Mutations: `MutReReadHdrOnly`, `MutNoGoneA`, `MutNoGoneB`,
`MutIPHdrFirst`, `MutRetrySameMem`, `MutHSBNoPos`, `MutOpenReadBack` (and round 6's,
below). The round-4, round-5 and round-6 configs (`reg_r6_*`, `reg_r7_*`) have `Tomb`, `Probe5`,
`MixedRead`, `Probe6`, `FixIPHdr2`, `RetryIdx` and `RetryMove` on
(gen.py's `TB6`) unless the name says otherwise. Shapes: `ShapeMix` (the
round-6 review's hazard), `ShapeReissue` (a `seq` issued again that a
view has seen), `ShapeHSB` (an open whose vector holds a `head_seq` above
its h). `ReissueWitness`, `BoundWitness` and `BoundDecidesWitness` are
reachability checks, expected to fail; each is its shape implies the
property (`NoReissueSeen`, `NoBound`, `NoBoundDecides`), since TLC checks
an invariant on states the constraint then prunes.

### Round 6: the merged retry rule and items 17 to 20

The design merged with round 9 of the draft, which adopts the moved
retry. A header failure's retry takes the lowest free position the
writer does not hold whose header block is a tombstone or does not
check, or else growth (§R6.3, §R6.4 step 1). `ChangePos` gives that set
while the writer holds a position for one of the change's header
attempts (`w.hp`, a subset of `w.held`: a failed header sync's position,
and a writer open's in-progress one). A first attempt takes the lowest
free position, whatever its block holds (§R7.3).

- `MoveBack` ("For the model" item 18): `"held"` is the mutation. Once two
  attempts' positions are held, a retry may take the earlier one,
  whatever its block holds. `"gone"` is the experiment: it may do so
  only once that block reads a tombstone or zeros.
- `CapN` and `CapStop` (item 19): the writer counts each region it
  leaves after a failure and each position it comes to hold for a
  failed header attempt, per handle. Past `CapN` its only step is to
  stop.
- `MutFreeHeld` (item 19's mutation) frees a held position before the
  change completes.
- `MutOpenUnnamed` (item 17's third mutation) has a writer open take as
  free every region its catalog does not name, apart from the base and
  the in-progress position.

Shapes:

- `ShapeMove`: a reader opens while the writer holds a failed attempt's
  position.
- `ShapeBack`: a reader opens while the writer holds two.
- `ShapeReissue3`: a reader opens before the writer open, during a
  change, and refreshes after it.
- `ShapeReissue3F`: `ShapeReissue3` with the writer taking no step
  during the reader's open but a kill, an eviction or growth.

Witnesses, each expected to fail:

- `SecondMoveWitness` (`NoSecondMove`): the retry moved twice.
- `CapWitness` (`NoCapDone`): the writer stopped at the cap, and a
  writer open completed the change and freed the held headers.
- `ReissueThirdWitness` and `ReissueThirdWitnessF` (`NoReissueThird`):
  a `seq` was issued again, after the view's headers, at neither the
  view's base nor its in-progress position.

### `Index` parts (the journal entry's round 7)

`Parts` (off in every config but `reg_p_*`) lets an `Index` name parts
(§R3.1). A part is a record of kind `P` in a cold region; its `cat`
holds catalog entries and never changes. An `Index` record's `cat` is
then its inline entries, `pt` the parts it names, and `dead` its dead
marks, each a pair of a part and one of its entries; the catalog it
states is its inline entries and each part's entries whose mark is clear
(`TIdxCat`). Its ghost field `full` is the catalog the writer meant it to
state, the writer's catalog when it wrote the `Index`.

The writer:

- `PartWrite(0)` writes a part holding every entry no part holds
  (§R3.1, "Moving entries"); `PartWrite(q)` writes a part holding the
  live entries of part `q`, which it replaces in the next `Index` (§R7.4
  step 5's rewrite; §R3.1's rule, whose live entries return inline and
  move to a new part in the same `Index`, has the same effect). Either
  goes into the open cold region and is synced (`PartSync`) before any
  `Index` names it; at a region change, before the new header. A failed
  part sync closes the cold region, and the part is never named. At most
  one part is pending (written, synced, named by no `Index` whose sync
  returned).
- Every `Index` (a region change's, a close's, and `LogIndex`, an `Index`
  in the log standing for a cleaning's, §R7.4 step 1) names the parts in
  `w.pt` that hold a live entry, marks dead each of their entries the
  catalog no longer holds, and states inline what no part holds
  (`IdxRec`). So an item dropped or moved after a part was written is
  dead in the next `Index`, and a moved item's new location is inline.
- `CloseCold`: the writer may close its open cold region (it is full, in
  a file). A pending part in a cold region that closes is not named, and
  the part it replaced is named again.
- `w.lp` holds the parts an `Index` in the base's log names whose sync
  returned (§R7.1). `Free` keeps their regions. A completed region
  change sets it to the parts the new `Index` names; a close's or a log
  `Index` adds to it.
- A failed `Index` sync (a change's, a close's, a log `Index`) adds the
  regions of its parts to `w.held` (§R7.2), released when a region change
  completes.
- The writer open keeps the regions of the parts every `Index` in the
  base's log names (§R6.4), and starts `w.lp` from them.

The readers: an open reads the parts of every `Index` in the log, a part
a step (`OMeta`), with §R5's header check (its region's header in the
vector must hold its `seq` as a cold region, else a mismatch) and
restart (a part whose slot does not hold it has its region's header read
again: changed, restart; unchanged, the attempt fails at step 4). The
model reads them after the log rather than as it reaches each `Index`: a
part never changes, so when it is read decides only whether it is still
there, and steps 5 and 6 check the vector after both. A refresh reads the
parts that the `Index` records its forward read found name and that its
view has not read, in `FPres`'s step with the other header reads, and
opens again if one is not there (§R8.2 step 2); their regions go into
the view's vector as §R8.3 says.

Mutations, each on a passing config's bounds:

- `MutPartNewest`: a part is live only while the newest `Index` in the
  base's log names it.
- `MutPartNoSync`: a part is not synced before its `Index`, whose own
  sync is the first to cover it. At a region change the part is written
  after the header's sync, before the `Index`. A part written after its
  `Index` is not synced before it either, so this stands for both.
- `MutNoPartHold`: a failed `Index` does not hold its parts' regions.
- `MutNoCloseHold`: the same for a close's `Index` only.
- `MutNoDead`: an `Index` leaves out its dead marks.
- `MutOpenKeepNoParts`: the writer open's keep set leaves out parts.

Witnesses, each expected to fail:

- `NoPartFreed`: a part a synced `Index` named is gone from its slot with
  no writer open, so the live writer freed it after a region change.
- `NoAdopt`: a writer open's base log holds an `Index` naming parts whose
  sync failed.
- `NoHoldBinds`: a part a failed `Index` named lies in a held region that
  no other rule keeps.
- `NoDeadDrop` and `NoDeadMove`: an `Index` marks dead the entry of an
  item it no longer holds (dropped), or holds at another location
  (moved).
- `NoRewrite`: a synced `Index` names a part that replaced another.
- `NoRefreshPart`: a refresh is about to present, having read a part its
  view had not.
- `NoOpenKeepsPart`: a writer open kept a region for a part.
- `NoCloseParts`: a close's `Index` naming parts is written while the
  crash and the writer open are both still to come.
- `NoOpenPartGone`: an open's next part read finds the part's region
  header as its vector says, and the part gone from its slot.
- `NoSameRetry`: a change's retry syncs again the very `Index` record
  that named parts and failed its sync (`IdxSame`).

**Inline items: the `Index` hold (`IdxHold`, the journal entry's round
8).** §R7.2's `Index` hold keeps every region an `Index` in the base's
log names, inline or through a part, the live writer included, until a
region change whose new `Index` no longer names it, because the reader
resolves every reference of every `Index` in the log (§R5 step 4).
`IdxHold` (on in every `reg_p_*` config, off in every other one)
models it:

- The readers and the writer open resolve the catalog of every `Index`
  in the log (`TIdxRefs`: its inline entries and its parts' entries whose
  dead mark is clear; a dead entry is not a reference, §R3.1) as well as
  the final catalog's references (`TStaticOpen`, `OLog`, `OMeta`). A
  mismatch takes step 5's path, as for the final catalog. A refresh
  still checks the final catalog's references and the parts it has not
  read.
- `w.li` holds the regions an `Index` in the base's log names an entry
  in, and `Free` keeps them. The writer open sets it from every `Index`
  in its base's log, inline references and parts' entries alike (§R6.4,
  §R7.2). A completed region change sets
  it to what the new `Index` names; a log `Index` or a close's `Index`
  adds what it names once its sync returns. The close's addition has no
  effect in the model: `Free` needs the writer idle (or syncing), and a
  closed writer's next step is a writer open, which sets `w.li` again,
  or a power loss. Without `IdxHold`, `Switch` empties `w.li` and the
  live writer frees by the catalog.
- An `Index` whose sync failed adds nothing: until the change that
  excludes it completes, the writer commits nothing, so the catalog it
  states is the writer's catalog, which `Free` keeps. `HoldKept` checks
  this with the rest of the hold.
- `NamedDurably` (so `PunchSafe`) counts the same references.

Three mutations: `MutNoIdxHold`, the live writer keeps no region for an
`Index`'s references (it frees by the catalog); `MutOpenNoIdxHold`,
the writer open keeps none for inline references (its parts' entries
only); and `MutNoLogHold`, a log `Index` adds nothing to the live
writer's hold. Each fails `PunchSafe`. No mutation removes the close's
addition alone, which has no effect (above).

`HoldKept`: while the writer is live, every region an `Index` names (an
entry or a part) is in use, for each `Index` that is in the file under
the header it was written under and is the base's (in its log, or one
whose sync failed) or a change's not yet excluded (its header's seq
above the base's). The passing parts configs check it; the mutations do
not.

The hold is not checked with what only non-parts configs turn on:
`Markers`, `PunchFail` (and `TailSure`), `PunchLazy`, `Pub`, `CapN`,
`HSBound` and `MoveBack` are off in every parts config, and no parts
config has two readers, a reader with two operations after its open
(`MaxOps = 2`), the liveness check (`OpsEnd`), or two crashes with two
writer opens. Nor does any combine a reader with a crash, a writer
open, a close, failed syncs or dropped pages; cleaning (`Clean`) with a
crash, a writer open, failed syncs, dropped pages or a reader's
operation after its open (a refresh, a second open or a blob read); or
`IdxSame` with a reader or dropped pages.

Witnesses:

- `NoHoldRelease`: an `Index` names an item in another region inline, a
  later commit in that base drops it, the next change's durable `Index`
  names nothing there, and the region gets a tombstone after that
  change.
- `NoFailInline`: with the writer idle, an `Index` whose sync failed
  names inline a region that is neither its own nor the base. This is
  `HoldKept`'s case for a failed `Index`.
- `NoLogHoldBinds`: with the writer idle, a log `Index` names a region
  in use that is not the base, the change in progress or the open cold
  region, and that the catalog, a part the log names, the base's first
  `Index` and `w.held` do not keep. It does not exclude another log
  `Index` naming the region, or a writer open's `w.li`; `reg_p_log` has
  no writer open.
- `NoOpenRedoParts` and `NoOpenRedoFailed`: a writer open completes, at
  another position, a change in progress whose parts are synced and
  named by no durable `Index`, without and with a failed `Index` of
  that attempt.
- `NoRewriteOpenFree` and `NoRewriteReadFree`: a durable `Index` names
  a rewritten part, and the old part's region gets a tombstone after a
  writer open that read a durable log, or while a reader's view holds
  the new part.

The ghosts `g.oh`, `g.oseq` and `g.odur` (set by a writer open, only
with `IdxHold`) serve `NoOpenRedoParts`, `NoOpenRedoFailed` and
`NoRewriteOpenFree`.

**A header retry and parts.** With `RetryMove`, a failed header sync
leaves `w.n = -1`. §R6.3 sends that retry to step 2, past the parts, so
`w.hf` (set only with `Parts`) keeps `PartWrite` off until the change
completes or a writer open clears it. A writer open that completes a
change in progress may still write parts before its header (§R12). `NoLateCold` checks the guard:
before any writer open, a change's `Index` being synced names no part
in a cold region whose header was written after one of that change's
failed header attempts (a header at a held position with a `seq` above
the base's). `MutNoHfGuard` removes the guard and fails it.

**What `NoRevived` tests.** A view's catalog is computed from the `rec`
table: each `Index` record's inline entries, parts and dead marks
(`IdxRec`, read back through `TIdxCat`) against the catalog the writer
meant it to state (`full`). So `NoRevived` tests the formula of the dead
marks and inline entries (`IdxRec` against `TIdxCat`); it does not test
interleavings of the writer and the reads.

### Region configs

`expected.txt` marks with `stopped` the configs no run has finished;
`./run.sh all` skips them unless `RUN_STOPPED=1`.

`tools/gen.py` writes them from a base: `NP = 3` positions, `K = 3` record
slots a region, `MaxRec = 6` record writes, `MaxHdr = 3` header writes,
one reader, `MaxOps = 1`, eight restarts, no faults, no crashes. `expected.txt` gives
each result and the run's bounds and size. The round-3 configs (`reg_tomb_*`,
`reg_f1_*`, `reg_lag_*`) are in `gen.py`'s `RTOMB` (each passes) and
`RTOMB_FAIL` (each fails); every tombstone config has `FixIPHdr` on but
`reg_tomb_asis_iphdr` and `reg_tomb_asis_drophdr`. The `reg_f1_*` configs
and `reg_tomb_f1_nohs` check `ViewsNoExcluded` alone, the claim the hand
trace breaks. `reg_tomb_reissue` checks every invariant but `ViewsSound`,
which the draft does not claim with dropped header pages; the other
configs with dropped pages (`reg_tomb_faults`, `reg_tomb_ipdrop`,
`reg_tomb_mut_seq`) check it too. The configs with `Probe5` check
`ViewsCurrent` as well.

Round 5's configs are in `gen.py`'s round-4 block. `reg_r6_retry_r8`
(round 8's rule without `RetryMove`) and `reg_r6_retry_asis` check the
draft's claims (`ViewsNoExcluded`, `ViewsCurrent`, not `ViewsSound`);
`reg_r6_retry_sound` is `reg_r6_retry_r8` with `ViewsSound`, and
`reg_r6_retry` (with `RetryMove`) checks every invariant. The `_idxsame`
configs are `reg_r6_retry`, `reg_r6_mixed`, `reg_r6_hsb` and
`reg_r6_reissue` with `IdxSame`. `reg_r6_orb_drop` has `MutOpenReadBack`,
`reg_r6_hsb_mem` `MutRetrySameMem`, and `reg_r6_hsb_nopos` `MutHSBNoPos`
(with `reg_r6_hsb_crash`, the same bounds without it). `reg_r6_hold_open`
and `reg_r6_hold_open_r8` are `reg_tomb_hold_open`'s bounds with
`PageDrop` and round 8's rule, with and without `RetryMove`. Like
`reg_tomb_hold_open`, they have no readers (`Readers = {}`), so the reader
invariants hold trivially there: they check the writer's side
(`WriterReopens`, `Durable`, `PunchSafe`) only.

The `Index` parts configs (`reg_p_*`, `Parts` and `IdxHold` on, with
`TB6`) are at the end of `gen.py`. They check `NoRevived` as well as
round 6's invariants, and the passing ones `HoldKept`.
By reader:

- `reg_p_base`, `reg_p_drop` and `reg_p_clean_open` have a reader that
  opens only. `reg_p_base` has four positions. With the hold, the
  region of an item a part holds stays in use while the base's `Index`
  names the part, until the next region change. So that region, the
  part's cold region and the base fill three positions, and the change
  that frees the part's region needs a fourth.
- `reg_p_refresh` has a reader that opens and then refreshes or reads
  once. It does not test the hold: with `MutNoIdxHold` it passes every
  invariant it checks, with its reader at the count it has without the
  mutation (11,247,632 distinct states, depth 251).
- `reg_p_rewrite_read` has a reader that opens once (`ShapeRewrite`).
- The others have no readers, so they check the writer's side only.
  `reg_p_faults`, `reg_p_clean` and `reg_p_log` have no writer open
  either (`MaxOpens = 0`, `MaxCrash = 0`), so only `PunchSafe` and
  `HoldKept` see their parts.

Failed syncs and retries:

- `reg_p_faults` reaches the hold of a failed `Index`
  (`reg_p_faults_reach`) and checks it through `HoldKept`:
  `MutNoPartHold` fails `HoldKept` there (a scratch run). `reg_p_crash` and
  `reg_p_faults_crash` (the same with dropped pages) check it through a
  writer open (`WriterReopens`).
- `reg_p_crash_idxsame` is `reg_p_crash` with `IdxSame`: a change's
  retry syncs the same `Index` record again, naming the same parts, as
  §R6.3 says. With `IdxSame` off the live writer's retry writes a new
  `Index`. That `Index` names no part written after the failure
  (`PartWrite` needs `w.n = -1`), and can name fewer parts than the
  failed one: its cold region closed after the failure, `Unpend` drops
  a pending part, and the retry states its items inline.
- No retry by the live writer names a part written after its change's
  failure. After a failed `Index` no part is written while its retry
  is owed. After a failed header, `w.hf` keeps `PartWrite` off until
  the change completes, as §R6.3 says. A writer open clears `w.hf`, and
  may write a part before it completes the change (§R12). `NoLateCold`
  checks the header case on `reg_p_np4`'s bounds, only before any
  writer open and only for a part in a cold region opened after the
  failed header.

Each passing config has a witness (`_reach`, `reg_p_clean_rewrite`,
`reg_p_close_crash_parts`, `reg_p_base_gone`, and round 8's below), and
each mutation (`reg_p_mut_*`) runs on a passing config's bounds.

The journal entry's round 8 adds, with `IdxHold`:

- `reg_p_crash_hold` (`NoHoldRelease`) and `reg_p_crash_failinline`
  (`NoFailInline`) on `reg_p_crash`'s bounds, with the mutations
  `reg_p_mut_noidxhold` and `reg_p_mut_opennoidxhold`.
- `reg_p_np4`, `reg_p_crash`'s kind of run at four positions with five
  record and five header writes, with the witnesses `reg_p_np4_redo`
  and `reg_p_np4_redo_failed`. It also checks `NoLateCold`, and
  `reg_p_mut_nohf` (`MutNoHfGuard` on its bounds) fails it.
- `reg_p_rewrite_open` (five positions, seven records, six headers, a
  kill and a writer open, no reader) and `reg_p_rewrite_read` (the same
  bounds with one reader that opens once, under `ShapeRewrite`), with
  the witnesses `reg_p_rewrite_open_reach` and
  `reg_p_rewrite_read_reach`.
- `reg_p_log` (`reg_p_clean`'s kind of run at two positions, five slots
  a region, seven records and three headers), with the witness
  `reg_p_log_reach` (`NoLogHoldBinds`) and the mutation
  `reg_p_mut_nologhold` (`MutNoLogHold`).

The `reg_late_*` configs (`TailLate`, at the end of `gen.py`) are
`reg_base`, `reg_base_punchfail`, `reg_lazy_crash`, `reg_faults` and
`reg_p_crash` with the tail punch issued late; `reg_late_reach` is the
witness `NoLateTail` on `reg_faults`'s bounds. In `reg_late_base` and
`reg_late_base_punchfail` no commit fails and there are no markers, so
the tail is always empty and `TailPunch` removes nothing; the other
three reach a tail with records. `reg_late_code` checks a late punch
against a reader under the code's rules: `reg_late_base` with `Tomb`,
`Probe5`, `FixIPHdr2`, `MixedRead`, `Probe6`, `RetryIdx`, `RetryMove`,
`IdxSame` and `SyncFail`, `K = 2`, `MaxRec = 4`, `MaxHdr = 4`, and
`ViewsCurrent` added to the invariants; `reg_late_code_reach` is its
witness `NoTailCut` (a queued punch that would remove a record).

Round 6's configs are at the end of `gen.py`, before the parts configs.
`reg_r6_move2` (item 18) and `reg_r6_reissue3` (item 20) check the
draft's claims, not `ViewsSound`. With the moved retry and dropped
pages, two failed header attempts at two positions can both fall inside
an open, and each can be read when it is not there
(`reg_r6_move2_sound`, `reg_r6_reissue3_sound`); the draft does not
claim `ViewsSound` with dropped header pages.
`reg_r6_reissue3f` and `reg_r6_reissue3f_nogoneb` check `ViewsSound` for
gone check (b) with the writer frozen during the open. The
`_freeheld` configs and `reg_r6_move2_back` check the draft's claims, so
TLC names the claim they break, `ViewsNoExcluded`.

### What is abstracted away

- Bytes, CRCs, offsets and alignment: a record is one slot and a CRC is
  the record's id; a region holds `K` records. Only headers tear; a record
  slot after a power loss holds the whole record or what was there before.
- One stream of items; no segments, sources or documents. An `Index`
  carries its catalog whole (`cat`), or with `Parts` its inline entries
  and the parts it names; the `Regions` section is not modelled apart
  from `high_seq`.
- The open's search for a head's `Index` reads in one step; forward reads
  take one record a step.
- A punch frees the whole region or (with `PunchFail`) nothing. It is
  durable as soon as it returns, or (with `PunchLazy`) at the next sync,
  a power loss before which keeps any subset of its slots.
- `ENOSPC` is not modelled (§R7.6), nor the size and cleaning policy
  (§R7.4: F, victim choice, when to change region): the writer may change
  region or clean whenever it is idle.
- `Index` parts (§R3.1), with `Parts`: a part holds catalog entries of
  the one stream, never sources' metadata (`what` 0, `removed`); parts
  have no size, so the 1 MiB limit, the threshold T and the rewrite rule's
  "half or more dead" are not modelled: the writer may move every entry
  no part holds into a new part before any `Index`, and may rewrite any
  named part outside the open cold region, at any time. At most one part
  is pending at a time, and each `Index` names the parts it names
  through `w.pt`. A part's CRC is its record id, and a part is checked
  whole. Damage to a part (a count mismatch, a segment stated twice) is
  not modelled. An open reads the parts after the log, not as it reaches
  each `Index`, and a refresh reads them in its presenting step. An open
  or a refresh that skipped the part reads would not be caught: the
  catalog it presents comes from `rec` whether it read the parts or not,
  and step 6 catches any header change, the tombstone that frees a
  part's region included.
- Torn writes inside a record, and record-shaped bytes inside a blob.
- Crash-table rows (§R12) covered: a commit's write or sync in progress
  (`reg_crash`, `reg_crash_faults`); a lost marker (`Markers` in
  `reg_crash`, `reg_faults`); growth before the header (`reg_crash`);
  a torn change header (`reg_crash`); header synced, `Index` not
  (`reg_crash`, `reg_clean_crash`); a retried change's header torn after a
  failed `Index` sync (`reg_crash_faults`; a `seq` issued again,
  `reg_reissue` and `reg_mut_nononce`);
  a punch in progress, as a failed punch (`reg_clean_faults`,
  `reg_base_punchfail`) and as a punch a power loss partly undoes
  (`reg_lazy_crash`, `reg_lazy_hold_open`); `Blobs` synced,
  `MoveBlobs` not durable, and `MoveBlobs` durable, victim not punched
  (`reg_clean_crash`, `reg_clean_reopen`); the `MoveBlobs` sync fails,
  the change's header sync makes it durable, the `Index` sync fails and
  the retried header is torn (`reg_hold_torn`); the same with a kill after
  the change header and the writer open's retried header torn
  (`reg_hold_open`); the `MoveBlobs` sync fails and the writer is killed
  before it leaves the region (`reg_clean_crash`); a failed sync, then a power
  loss (`reg_crash_faults`); a failed sync, then a region change
  (`reg_faults`); killed after a failed sync with dropped pages
  (`reg_crash_faults`). Not covered: `ENOSPC`. The rows about `Index`
  parts, with `Parts` (the journal entry's round 7): parts written and
  synced, the `Index` not yet durable, at a region change or for an
  `Index` in the log (`reg_p_crash`, `reg_p_faults_crash`), for a close's
  (`reg_p_close_crash`; reached with the crash and the writer open still
  to come: `reg_p_close_crash_parts`); a region change with parts and
  header synced and the new `Index` not (`reg_p_crash`,
  `reg_p_faults_crash` up to the writer open: with three positions it has
  none left to complete the change at while the parts' cold region is in
  place; the writer open's completion at a fourth position,
  `reg_p_np4`, reached: `reg_p_np4_redo`, where the header is in the
  file after a kill before its sync returned; the live retry is in
  `reg_p_faults`'s space, which checks only `PunchSafe` and `HoldKept`
  for parts, and in `reg_p_faults_crash`'s; the
  retry as the same `Index` record, `reg_p_crash_idxsame`, reached:
  `reg_p_crash_idxsame_reach`); the change's `Index` naming new parts
  failing its sync, a kill before the retry, the `Index` adopted or not
  (`reg_p_crash`, `reg_p_faults_crash`; adopted: `reg_p_crash_reach`;
  not adopted, the writer open completing the change at a fourth
  position: `reg_p_np4`, reached: `reg_p_np4_redo_failed`);
  an `Index` naming parts failing, its bytes persisting, a kill before
  the writer leaves the region (`reg_p_crash`, `reg_p_faults_crash`,
  `reg_p_close_crash`; reached with a log `Index`:
  `reg_p_close_crash_reach`; with a close's `Index`, checked by
  `reg_p_mut_noclosehold`); a part rewritten and the new `Index` durable,
  the old part's region not yet freed (`reg_p_clean`; reached:
  `reg_p_clean_rewrite`; `reg_p_clean` has no reader and no writer
  open, and no header write left once the new `Index` is durable, so
  in this state nothing opens the file and the old part's region is
  not freed; with the next open and the free: a writer open,
  `reg_p_rewrite_open`, reached: `reg_p_rewrite_open_reach`, and a
  reader's open, `reg_p_rewrite_read`, reached:
  `reg_p_rewrite_read_reach`); an item of a part dropped or moved after the newest
  `Index` (`reg_p_drop`, `reg_p_clean_open`, `reg_p_clean`;
  reached: `reg_p_drop_reach`, `reg_p_clean_open_reach`,
  `reg_p_clean_reach`). For a row with no witness named, the journal
  entry's scratch runs show it reached, except as stated above. The
  `ENOSPC` retry of the change-`Index` row is not covered.
- §R7.2's condition that a region holding a blob or a part still to name
  is not freed (a `Blobs` record synced for a `MoveBlobs` not yet
  committed, a part synced for an `Index` not yet written) is not
  checked, for blobs or for parts. The live writer closes a cold region
  when the sync of its header, of a `Blobs` record or part in it, or of
  a `MoveBlobs` naming it fails, or by `CloseCold` (with `Parts`). Each
  way it gives up the copies no `MoveBlobs` names yet and the pending
  part (`Unpend`), whose entries stay inline or in the part it was to
  replace. So a blob or part still to name is always in the open cold
  region, which `Free` keeps, and the condition never decides a free.
  With `IdxSame`, a retry can name again a part whose cold region has
  closed; the failed `Index` had named it, so `w.held` keeps that
  region.
