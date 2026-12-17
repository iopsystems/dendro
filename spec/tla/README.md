# TLA+ model of the v6 writer and reader protocol

`V6.tla` models the single-file log of `docs/FORMAT-v6.md`: one writer
process and reader processes sharing one file, with crashes. TLC checks it
over every interleaving of a small model. The constant `Variant` picks the
design: `"zeros"` starts at 4fb9615, with close updated to 1532d0a, and
keeps zeros after the log
(`punch_held`, `written_after`, tail cleanup at close and open, and the
full-volume fallback at close); `"pre-zeros"` is the design before it, at
ef65025, which is now superseded code. `Rebase.tla` models the rebase
(§10.6) and its incremental form.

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
<cfg> -metadir out/<cfg>.states V6.tla` (or `Rebase.tla` for `rebase*`).
`-noGenerateSpecTE` stops TLC writing a trace spec module next to the spec
for each counterexample, and `-metadir` keeps TLC's state files under
`out/`, which `run.sh` removes after the run. `TLA2TOOLS` sets the jar's
path and `TLC_HEAP` the heap. TLC's output goes to `out/<cfg>.log`, and a
one-line summary per state of any counterexample to `out/<cfg>.trace`
(`tools/trace.py`, for the V6 configs only). `run.sh` prints the result: the violated invariant or
temporal property, `pass` when TLC finished with no error, or `error` for
any other TLC error (a false assumption, a parse error) or a run that did
not finish. `tools/gen.py` writes the V6 configs; edit it, not their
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
| `f4_<base>` | the config `<base>` (named after the prefix) without `FixLenRepeat` | finding 4 (a) for `prezeros`, (d) for `zeros_reopen`; with `KeepLen`, `NoCorrupt` for `zeros_faults` from finding 1 under `FixSecondIndex` (see `expected.txt`), none found for the others |
| `f4_zeros_faults_views` | `f4_zeros_faults` checking only `TypeOK` and `ViewsSound` | none found (finding 4 (c) closed by `KeepLen`; see `expected.txt`) |
| `mut_nokeeplen_<base>` | the config `f4_<base>` with `KeepLen` off: the writer truncates within its life, the model of the finding-4 runs | finding 4 (c), (d), (e) as before |
| `f4_zeros_reopen_openkeeplen` | `f4_zeros_reopen` with `OpenKeepLen`: the writer's open keeps the length too | see `expected.txt` |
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
in either design. From 2026-12-17 `FixSecondIndex` counts its restart as
an attempt during which the file changed, so the restart limit gives
`Evicted`; results with it recorded before then used a restart that was
not counted as changed. `FixLostMarker` (finding 5) is in the code: the forward
reads of an open and of a refresh step over a lost sync marker
(FORMAT-v6.md §2.4, "A lost sync marker"). It is on only in the
`*_crash_markers` configs; the other configs' results were found without
it. A cell does not carry the byte length the code uses to tell a marker's
span from a commit's, so the model reads it from the record table
(`MarkerSized`): the record the writer wrote in that cell, numbered one past
the commit before it, is a marker.

`KeepLen` (finding 4 (c) and (e)) is in the code and on in every config
`tools/gen.py` writes except `mut_nokeeplen_*`: a writing handle that keeps
zeros ahead of its log never takes the length down after its open
(FORMAT-v6.md §10.1). With it off the model is the one every result in this
directory older than 2026-12-17 was found on; with it on, only the configs
`expected.txt` names under 2026-12-17 were rerun. `OpenKeepLen` (finding 4
(d)) is in neither branch: an option for the open, on only in
`f4_zeros_reopen_openkeeplen`.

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
  kills an item; an Index; `Closed`), after cleaning a torn tail if the
  last append failed (`clean_tail`): truncating it, or, with `KeepLen` in
  the zeros design, zeroing it at the same length (§10.1: the length never
  decreases within a handle's life);
- write the record one cell at a time (a reader sees any prefix, §2.4);
- zeros only: `extend_past`, the zeros to the next multiple of `Chunk`
  plus the handle's offset, or one cell past the largest length the handle
  has had (`max_len`); for an Index, `punch_held` is set when its bytes are
  written and cleared when the length moves past `max_len` (§10.1);
- sync: it returns, or (SyncFail) it fails and the writer truncates the
  record (with `KeepLen`, zeros it) and syncs, either of which may fail
  (TruncFail; with `KeepLen`, TruncFail or ExtendFail, `ZeroFail`);
  `clean_tail` first records the file's length in `max_len`, unless its
  stat fails;
- a sync marker, allocated and then written with no sync (§2.4);
- punch one dead record (§10.2: before the newest durable Index, not in its
  `LiveRecords`), keeping or not its first and last cell (the partial
  blocks at a run's ends, §10.3); zeros: not while `punch_held`;
- close: Index unless the log ends with one, then `Closed` (or reuse a
  `Closed` record found at writer open). With `KeepLen`, when the file is
  longer, zero the bytes past the log and commit-sync, then punch them;
  the length stays (a failed zero write or sync fails close). Without it,
  when the file is longer, truncate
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
  if the file is longer (with `OpenKeepLen`, an option no branch has, keep
  the length and zero the bytes past the log instead), sync, rebuild the record table; zeros: `punch_held`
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
commit; zeros: a non-zero cell follows it) and the capped open.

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
