---
status: open
opened: 2026-12-09
updated: 2026-12-09
---

# Model checking the v6 writer and reader protocol

## Goal

Check the v6 protocol of `docs/FORMAT-v6.md` with a TLA+ model run under TLC:
one writer and up to two readers sharing one file, with failed syncs, a full
volume, kills and power losses, over every interleaving of a small model.
Two versions of the design are checked: main at ef65025, and the branch
that adds zeros after the log, `punch_held`, `written_after` and truncate at
close (at 8cbc678; called d16 below and in the spec). The rebase and its
incremental form are checked in a second module.

The spec, the configs and the run instructions are in `spec/tla/`
(`spec/tla/README.md` says what each module models and what it leaves out).
No code is changed by this entry.

## Summary

Six findings against the design, each a TLC counterexample with a
concrete scenario below; none was reproduced in Rust:

1. A reader frames an Index written before the length moves and reports
   `Corrupt` (d16; on main after a failed sync).
2. The equal-error rule keeps "no record after the header leads back to an
   index" across a changed length (both).
3. The synced view's capped open reads a length that never moves and
   reports `Corrupt` (both).
4. The length returns to a value a reader read, through a failed-append
   truncate, the writer's open or its close; one path returns a view that
   ends before a synced commit (both; rare in bytes).
5. A power loss that keeps the commit after a sync marker and loses the
   marker leaves a file the writer refuses (both).
6. The repeated-damaged-record rule counts a record replaced after a
   failed append and then the same offset punched (both).

Removing step 6's restart or `punch_held` gives counterexamples; removing
`written_after`'s number check does not, within the model. The
incremental rebase passes, and both of its mutations fail. Seven runs
were stopped before their state spaces were exhausted.

## What was checked

`V6.tla` states these properties. Section numbers are FORMAT-v6's.

| property | statement |
|---|---|
| `NoCorrupt` | no reader operation returns `Corrupt`; the model never damages a byte, so any `Corrupt` is a false report. A read returns the record's bytes or `Evicted` by construction of the read step, so this also covers "a read never returns other bytes". |
| `ViewsSound` | a view an open or refresh takes ends at the end and last record of a log the file held at some instant of the operation; a synced view's last commit was covered by a sync that returned. |
| `WriterReopens` | a writer's open after a kill or power loss never refuses the file. |
| `Durable` | after a crash and reopen, every item added by an acknowledged commit and not killed by one is in the catalog, and no item an acknowledged commit killed is. Items touched by a commit whose sync failed or did not return are exempt (§2.4). |
| `PunchSafe` | the writer never punches a record that holds an item its catalog holds. |
| `QuietOpen` | an open or refresh during which the file did not change returns a view. |
| `ClosedIsLog` | d16: after a close the file is exactly its log. |

Invariant 4 of the task ("the writer never punches a record a reader's view
may read, unless that reader gets `Evicted`") is checked through
`NoCorrupt`: a reader whose blob was punched must open again and get
`Evicted`, and a reader whose open is broken by a punch must restart; any
other outcome is a `Corrupt` the model reports.

`Rebase.tla` checks the incremental rebase as of 80edba2, an unmerged branch
(`Incremental` in `src/archive/store/dense.rs`: `step` at line 366, `finish`
at line 473, `same_content` at line 609), with seals, retention drops, a
newest segment dropped and sealed again at the same seq, index replacements
and state changes committed between steps:

- `NeverAbandoned`: `finish`'s comparison of the copy with the archive
  (`same_content`) never fails, so a rebase is never abandoned for a change
  the steps should have carried;
- `CopiedIsCopy`: what `Incremental::copied` says the copy holds is what the
  copy holds;
- `PathIsArchive`: the file the path names holds the archive's catalog.

## Bounds

A cell stands for a run of bytes the size of a small record or a block. The
file holds N = 10 cells; the header and the first Index take two. A commit
is one cell, or three when it carries a blob; an Index, `Closed` and a sync
marker are one cell. At most MaxId = 6 records are written after the first
Index. `Chunk = 4` cells is d16's extension step. MaxOps = 1: each reader
opens and then refreshes or reads once.

| config | readers | faults | crashes |
|---|---|---|---|
| `prezeros_asis`, `zeros_asis` | 1 | none | 0 |
| `prezeros_readers`, `zeros_readers` | 2, one keeping the synced view | none, sync markers on | 0 |
| `prezeros_faults` | 1, synced view | failed sync, failed truncate | 0 |
| `zeros_faults` | 1, synced view | failed sync, failed truncate | 0 |
| `zeros_fullvolume_faults` | 1, synced view | failed sync, failed truncate, full volume | 0 |
| `zeros_fullvolume` | 1 | full volume | 0 |
| `prezeros_crash`, `zeros_crash` | 1, synced view | none, no sync markers | 1 kill or power loss, 1 reopen |
| `prezeros_crash_markers`, `zeros_crash_markers` | 1, synced view | none, sync markers on | 1 kill or power loss, 1 reopen |
| `zeros_reopen` | 1 | none | 1 kill, 1 reopen, two salts |
| `zeros_close` | 1, two operations | none, sync markers on | 1 kill, 1 reopen, two salts |
| `prezeros_live`, `zeros_live` | 1, synced view, two operations; N = 8, MaxId = 4 | failed sync; d16 also full volume | 0 |
| `rebase` | 1 refresh | none | 0 |

The rebase model holds at most 4 sealed segments and 2 other changes to the
archive's state, copies 1 segment per step, and runs 2 rebases.

## Results

Run on a 16-core, 128 GB macOS machine with TLC 2026.12.06 from
`tla2tools.jar` 1.8.0, with 2 to 4 workers per run and several runs at
once, so the times are for that load, not for one run alone. "States" is
distinct states. A counterexample's length is the number of states in its
trace. Runs marked * used the spec before `FixLenRepeat` was added; with
the switch off the spec behaves the same, but it now keeps one more
boolean per reader, so its state counts would differ a little.

| config | result | states | time |
|---|---|---|---|
| `prezeros_asis` | `NoCorrupt`, finding 2, 25 states | 670,010 | 1 min 54 s |
| `zeros_asis` | `NoCorrupt`, finding 1, 17 states | 11,871 | 1 s |
| `prezeros_readers` | none found; stopped, depth 25 | 68,510,780 | 4 h 38 min |
| `zeros_readers` | none found; stopped, depth 28 | 64,132,805 | 4 h 16 min |
| `prezeros_faults` | `NoCorrupt`, finding 6, 30 states | 16,641,874 | 2 h 17 min |
| `zeros_faults` | `NoCorrupt`, finding 6, 34 states | 16,848,967 | 1 h 13 min |
| `prezeros_crash` | none found; stopped, depth 28 | 14,299,063 | 4 h 16 min |
| `zeros_crash` | none found; stopped, depth 30 | 19,100,019 | 4 h 16 min |
| `prezeros_crash_markers` | `WriterReopens`, finding 5, 10 states | 2,555 | 1 s |
| `zeros_crash_markers` | `WriterReopens`, finding 5, 11 states | 7,720 | 3 s |
| `zeros_fullvolume` | not run with `FixLenRepeat` | | |
| `zeros_fullvolume_faults`* | `NoCorrupt`, finding 4 (b), 22 states | 15,569,701 | 37 min 54 s |
| `zeros_reopen` | none found; stopped, depth 35 | 35,043,585 | 4 h 16 min |
| `zeros_close` | none found; stopped, depth 27 | 24,984,625 | 2 h 48 min |
| `f4_prezeros_faults` | `NoCorrupt`, finding 4 (a), 19 states | 1,488,945 | 3 min 17 s |
| `f4_zeros_faults`* | `ViewsSound`, finding 4 (c), 26 states | 3,751,320 | 8 min 53 s |
| `f4_zeros_reopen`* | `NoCorrupt`, finding 4 (d), 24 states | 2,777,908 | 29 min 7 s |
| `f4_zeros_fullvolume`* | `NoCorrupt`, finding 4 (e), 29 states | 6,391,991 | 33 min 37 s |
| `prezeros_live` | pass | 58,230 | 1 min 0 s |
| `zeros_live` | pass | 122,509 | 1 min 59 s |
| `rebase` | pass | 3,469,247 | 2 min 39 s |

The smoke configs used while building the model (one reader, no faults,
the `asis` bounds, with the fixes for findings 1 and 2 on) passed: main
2,300,575 states in 1 min 52 s, d16 2,235,697 states in 1 min 48 s.

"Stopped" means I stopped the run at 21:42 with states still queued (2.9
to 25 million), so the state space was not exhausted: no violation exists
among the states reached, which is every behaviour up to the given depth
(TLC searches breadth first) and some beyond it. The two reader configs
and `zeros_close` keep `FixSecondIndex`, `FixNoIndexError`, `FixCapped` and
`FixLenRepeat` on; `prezeros_readers` started before `FixLenRepeat` existed,
which does not matter there because main without faults or crashes never
shrinks the file.

## Findings against the design

Findings 1 to 3 and 6, and four of the five paths of finding 4, are
`NoCorrupt` counterexamples: an open reports `Corrupt` on a file that no
fault damaged. Finding 4 (c) is a `ViewsSound` counterexample and finding
5 a `WriterReopens` one. None was reproduced in Rust; each
reachability verdict comes from reading the code. The candidate fixes named
below are what the model's `Fix*` switches do, to look past the finding;
they are not proposals checked against the rest of the code.

### 1. A reader reads an Index written into the zeros before the length moves (d16), or written over a failed commit (main)

Trace: `spec/tla/traces/zeros-second-index-corrupt.txt` (17 states).

d16. The log ends with a commit, then zeros up to the length L (§10.1). A
reader reads L and the chunk below it (zeros after the commit). The writer
writes an Index at the end of the log, into the zeros, and has not yet run
`extend_past`. The reader's forward walk reads frames past its candidate up
to L from the file as it is now, frames the new Index, and `build` fails
with "record after the newest index is a second index"
(`src/archive/v6/log.rs:1215` at 8cbc678). `attempt`
(`log.rs:965` at 8cbc678) reads the length again, finds it unchanged, and
reports `Corrupt`.

The writer's order is in `append_moving` (`src/archive/v6/writer.rs:1233` at
8cbc678): `write_at`, then `extend_past`, then the sync. The window is the
time between the write and the extension, which is short; on a full volume
where the zero write and the growing `ftruncate` both fail, the length
never moves and every open in that state fails until the next append moves
it. Verdict: reachable on d16 in the code as written.

main, trace `spec/tla/traces/prezeros-second-index-after-failed-append.txt`
(19 states). A commit is written at offset E and its sync fails; `append`
truncates it (`src/archive/v6/writer.rs:1190`) and does not advance
`next_number` (`writer.rs:1204`). A reader that read the length while the
commit was there has the commit's frame in its cache. The writer's next
record, an Index (`write_index` after the commit, or at close), is written
at E with the same number. `build` re-frames E, and its number check
(`log.rs:1068`) passes because the number is the same; the record is now an
Index, and `build` fails "second index" (`log.rs:1126`). The length the
reader reads again equals L when the Index is as long as the commit was, so
`Corrupt` stands; a shorter Index gives a changed length and a restart.
Verdict: reachable on main after a failed sync, which needs an I/O error.

Candidate fix modelled (`FixSecondIndex`): treat the second-index failure as
a race, restarting like a changed length.

### 2. The equal-error rule keeps a `Corrupt` the length change should have cleared (both)

Traces: `spec/tla/traces/prezeros-noindex-equal-error.txt` (25 states),
`spec/tla/traces/zeros-noindex-equal-error.txt` (31 states).

A reader reads L. The writer appends a commit and an Index past L, syncs
them, and punches the older Index the reader's candidate leads to. The
reader's backward search ends with "no record after the header leads back
to an index" (`log.rs:952`); the length has changed, so it restarts. The
writer does the same again: another commit and Index past the new length,
and a punch of the Index the new attempt leads to. The second attempt fails
with the same error text, and the equal-error rule in `attempt`
(`log.rs:883`, `last.as_ref() == Some(&key)`) reports it although the length
changed. The error text is constant, so any two such races are equal.

§4.2 names the equal-error residual only for an undecodable index. This
error describes a different state, and the race needs only two indexes
written and punched while one open runs its two attempts. Verdict:
reachable on both branches, needing a writer that writes and punches two
indexes during one open; the window grows with the size of the file, since
the backward search's chunk reads take longer.

Candidate fix modelled (`FixNoIndexError`): this error stands only on an
unchanged length, as `OverBudget` already does.

### 3. The synced view's capped open cannot see the length move (both)

Traces: `spec/tla/traces/prezeros-capped-open-corrupt.txt` (20 states),
`spec/tla/traces/zeros-capped-open-corrupt.txt` (23 states).

A reader that keeps the synced view (`open_view` with `synced`,
`src/archive/store/mod.rs:362`) finds the last commit held back
(`held_back`, `store/mod.rs:405`) and opens again over the file cut at that
commit, through `Capped` (`src/archive/v6/io.rs:102`). `Capped::len_now`
returns `min(file length, cut)`, which stays at the cut while the file is
longer. The writer appends an Index past the cut, syncs it, and punches the
older Index the capped open leads to. The capped open fails "no record after
the header leads back to an index"; step 6 and "Errors and the length" read
the length through `Capped`, see no change, and report `Corrupt`.

Verdict: reachable on both branches for a reader with the synced view
whenever its open overlaps an Index and a punch of the previous one.

Candidate fix modelled (`FixCapped`): a capped open's `Corrupt` is reported
as `Evicted`, since the bytes it needs were removed by a punch the full
length would have shown.

### 4. The length returns to a value a reader read (both)

Step 6 and "Errors and the length" treat an unchanged length as an
unchanged file. The length is not monotonic: a failed append truncates the
file to the end of the log (both branches), and on d16 the writer's open
and close also truncate the zeros after the log. When the length comes
back to the exact value a reader read at its step 1, and the writer punched
records in between, the reader keeps an error or a log it should have
restarted. TLC found five paths.

a. main, after one failed sync. Trace
   `spec/tla/traces/prezeros-length-returns-after-failed-append.txt` (19 states,
   `f4_prezeros_faults`, 1,488,945 states, 3 min 17 s). A reader reads
   the length after the first two of a 3-cell commit's cells are written.
   The commit's sync fails and `append` truncates it
   (`src/archive/v6/writer.rs:1190`). A 1-cell commit and a 1-cell Index
   bring the length back to the value the reader read; the Index is
   synced, the old Index is punched, and the reader's attempt reports
   `Corrupt` ("no record after the header leads back to an index") on an
   unchanged length.

b. d16, a failed sync and then a full volume. Trace
   `spec/tla/traces/zeros-length-returns-after-failed-append.txt` (22 states;
   found by the first `zeros_faults` run, which had ExtendFail on and is now
   `zeros_fullvolume_faults`: 15,569,701 states, 37 min 54 s with 4
   workers). As (a), with the d16 writer: after the failed append is
   truncated (`append_moving`'s error path, `writer.rs:1285` at 8cbc678),
   the zero writes fail, so the following records move the length by
   exactly their sizes. `extend_past` would otherwise grow past `max_len`
   plus a block, which keeps a handle's lengths from repeating.

c. d16, one failed sync, with the open returning a wrong view. Trace
   `spec/tla/traces/zeros-length-returns-view-drops-commit.txt` (26 states,
   `f4_zeros_faults`, 3,751,320 states, 8 min 53 s). The log is header,
   Index I, commit C, then zeros to length B; a reader reads B and its
   chunk. The writer appends a commit killing C's item and an Index I',
   which end exactly at B; the Index's extension grows the file past B.
   The next commit's sync fails and the truncate cuts the file back to the
   end of the log, B. The writer punches C (dead, before the durable I').
   The reader's candidate from its chunk is C; it frames I, then finds C
   punched, so its forward read ends after I, and no candidate is set
   aside past it that would restart. Step 6 reads B again and the open
   returns a log that ends at I, although C's sync returned before the
   open began. `ViewsSound` fails. In this trace the catalog the view holds
   is the same as the file's, because the commit after C killed C's only
   item; the view's end, though, is an offset inside punched bytes, a log
   the file never had during the open. I have not checked what a refresh
   from that view does, or a variant where the dropped commits leave a
   live item.

d. d16, a kill and the next writer's open. Trace
   `spec/tla/traces/zeros-length-returns-after-reopen-truncate.txt` (24
   states, `f4_zeros_reopen`, 2,777,908 states, 29 min 7 s). As (c)
   up to the Index I' ending at B and its extension; the writer punches I
   and C, and is killed. The next writer's open truncates the zeros
   (`adopt_locked`, `writer.rs:1057` and `:1066` at 8cbc678), which brings
   the length back to B, and the reader's attempt reports `Corrupt` on an
   unchanged length.

e. d16, the truncate at close. Trace
   `spec/tla/traces/zeros-length-returns-after-close-truncate.txt` (29
   states, `f4_zeros_fullvolume`, 6,391,991 states, 33 min 37 s). An extension
   stops short at length B (a full volume: the zero write failed part
   way). A reader reads B. The writer appends a commit and an Index; the Index's extension succeeds
   and the writer punches the records before it. It then closes: `Closed`
   ends exactly at B and `close_in_place` truncates the zeros
   (`writer.rs:1900` at 8cbc678), so the length is B again and the
   reader's `Corrupt` stands.

Verdict: all five need the log or a truncate to end at exactly the length
a reader read earlier, with a punch in between, during one open. In the
model, with a 4-cell extension step, that is common. In bytes, (a) needs
the records after a failure to end at a prefix length of the failed write
that a reader saw; (c), (d) and (e) need the log's end to land exactly on an
earlier zero boundary (a multiple of the 8 MiB extension step plus the
handle's salt), which with 8-byte record alignment is one offset in about
a million per extension. I judge all five reachable and rare. (c) is the
one that returns a view instead of an error.

No candidate fix is modelled. To check the rest of the protocol past this
finding, the model has an oracle, `FixLenRepeat`: a reader's length check
also fails when the length went down since the attempt read it. A design
that gives a reader the same information (a length that never repeats
while readers may hold an older one, or a second value read with it) would
pass the same checks; I have not designed one. The `f4_*` configs are the
counterexample configs, without the oracle.

### 5. A power loss keeps the commit after a sync marker and loses the marker (both)

Traces: `spec/tla/traces/prezeros-marker-lost-reopen-refused.txt` (10 states),
`spec/tla/traces/zeros-marker-lost-reopen-refused.txt` (11 states); configs
`prezeros_crash_markers` and `zeros_crash_markers`, found in 1 s and 3 s.
The invariant violated is `WriterReopens`.

1. The writer appends commit C (number n) and its sync returns.
2. It writes the sync marker after C (`mark_synced`,
   `src/archive/v6/writer.rs:1478`), number n + 1, with no sync (§2.4).
3. It writes commit C' (number n + 2, naming the same Index) after the
   marker. Before C''s sync returns, the power fails.
4. Writeback between syncs is unordered, so the disk can hold C' and not
   the marker: zeros where the marker was, then C'.
5. The next writer's open (§4.2) finds C' as the candidate, reads forward
   from the Index, and stops at the zeros after C. C' is numbered above
   n + 1 and names the log's Index, so "The end of the log" takes it for a
   record of this log after a damaged one (`continues_the_log`,
   `src/archive/v6/log.rs:765`) and restarts (`log.rs:1008`). The file does
   not change, so every attempt does the same, and the open fails with
   `Corrupt`. The writer refuses the file, and readers get `Corrupt`.

§2.4 states that "the next record's sync covers the marker's write too",
and `mark_synced`'s comment says a marker lost in a crash "only delays the
commit before it until the next record". Both hold when the marker and the
next record reach the disk together; neither covers a power loss between
the next record's write and its sync, which loses no acknowledged commit
but leaves a file no writer opens. Verdict: reachable on both branches
after a power loss, when the marker's 64 bytes lie in a block the next
record's head and tail do not touch (the marker ends at a block boundary,
or the next record is long enough that its head is written back while the
block holding the marker is not). I have not checked whether the same
happens when the marker and the next record's head share a block and only
the next record's tail survives; that depends on what a failed candidate's
number and index offset are read from.

No candidate fix is modelled. `prezeros_crash` and `zeros_crash` run with markers
off to check the rest of the crash behaviour.

### 6. The repeated-damaged-record rule counts a replaced record and then a punched one (both)

Traces: `spec/tla/traces/zeros-damaged-twice-after-failed-append.txt` (34
states; `zeros_faults`, 16,848,967 states, 1 h 13 min with 3 workers) and
`spec/tla/traces/prezeros-damaged-twice-after-failed-append.txt` (30 states;
`prezeros_faults`, 16,641,874 states, 2 h 17 min with 3 workers). The steps
below follow the d16 trace.

1. The writer writes a 1-cell commit C at offset X. A reader's first
   attempt reads the length and its chunk while C is there; C is its
   candidate.
2. C's sync fails; the writer truncates it and writes a 3-cell commit C2
   at X with C's number, then a commit after it, and syncs both.
3. The first attempt's `build` frames X again: the record there is now C2,
   whose tail lies past the attempt's length, so it does not check. The
   attempt restarts with X as the damaged record, on a length that
   changed.
4. The second attempt reads the length (which includes zeros), and its
   chunk. The writer writes an Index into those zeros, syncs it, and
   punches C2 (dead before the durable Index).
5. The second attempt's forward read meets X punched: damaged again, at
   the same offset, on a different length. `open_counting` reports
   `Corrupt` at once (`src/archive/v6/log.rs:364` at 8cbc678,
   `log.rs:360` on main).

FORMAT §4.2 ("Restarts") and the comment at `log.rs:350` argue that the
rule never meets a punched record twice, because the next attempt reads a
length that holds the newer index, and that a record replaced after a
failed append is always the end of the log, so the rule never counts it.
Here the two attempts meet the same offset for those two different
reasons. The second attempt's length does not hold the newer Index: on
d16 it holds the zeros the Index is later written into, and on main the
second attempt reads its length before the Index is written past it.
Verdict: reachable on both branches after one failed sync, with one
reader open spanning the failure, the replacement append, a new Index and
its punch.

## Mutation runs

Each mutation removes one mechanism and must give a counterexample.

| mutation | config | result |
|---|---|---|
| no step-6 restart, main | `mut_nostep6_prezeros` | `ViewsSound` violated, 18 states, 59,727 states, 5 s (`traces/mut-nostep6-prezeros.txt`): the open takes a view that ends before a commit written past L whose sync returned. |
| no step-6 restart, d16 | `mut_nostep6_zeros` | `ViewsSound` violated, 21 states, 69,310 states, 7 s (`traces/mut-nostep6-zeros.txt`). |
| no `punch_held` | `mut_nopunchheld_fullvolume` | `NoCorrupt` violated, 22 states, 704,067 states, 1 min 27 s (`traces/mut-nopunchheld-fullvolume.txt`): the zero write after an Index fails, the length stays, the writer punches the records before the Index, and a reader whose length predates the punch gets "no record after the header leads back to an index" with the length unchanged. |
| no `punch_held` | the d16 smoke bounds, no faults | no counterexample, the same 2,235,697 distinct states as the base. In `append_moving` the zeros after an Index are written before its sync and the punch runs after the sync, so the length has always moved before the punch; `punch_held` binds only when the extension fails or at a writer open. |
| no `punch_held` | `mut_nopunchheld_reopen`* | `NoCorrupt` violated, 23 states, 2,079,311 states, 24 min 21 s (`traces/mut-nopunchheld-reopen.txt`): the writer writes an Index into the zeros and is killed before `extend_past`; the next writer's open finds the Index as the end of the log with nothing to truncate, and punches the records before it at once; a reader whose length was read before the kill gets "no record after the header leads back to an index" with the length unchanged. The code sets `punch_held` at this open (`writer.rs:1104` at 8cbc678). |
| no number check in `written_after` | the d16 smoke bounds | no counterexample, 2,235,697 distinct states. |
| no number check in `written_after` | `mut_nonumbercheck_crash` | none found; stopped at depth 28 with 11,917,240 states after 2 h 48 min. Its base, `zeros_crash`, found none either. `mut_nonumbercheck_faults` was not run, because its base stops at finding 6. |
| rebase: a step does not drop copies the archive no longer holds | `rebase_mut_nodrop` | `NeverAbandoned` violated, 6 states, 1,027 states, under 1 s: a segment is copied, retention drops it, `finish` compares and fails. |
| rebase: a step keeps a copy while its seq is held, whatever its data | `rebase_mut_keyonly` | `NeverAbandoned` violated, 7 states, 2,425 states, 1 s: a segment is copied, retention drops it, a new seal takes the same seq, and the copy keeps the old data. |

The number check in `written_after` exists for a whole record at E with a
number other than the next one: record-shaped bytes inside a blob, or a
record left by a failed append that a later append overwrote in part. The
model has no record-shaped bytes inside blobs, and a cell is written whole,
so neither case is in the model. A mutation that gives no counterexample
says the model cannot reach the case, not that the check is unneeded.

## Model errors found and fixed while building it

- The first `Durable` invariant counted a commit as acknowledged only after
  its sync returned, and flagged a commit that was written, not
  acknowledged, and kept by the crash. Durability allows that (§2.4); the
  ghost now tracks the set of commits whose fate is unknown.
- A sync marker written while an open ran was missing from the set of logs
  the open could legitimately see, because the marker's record was
  allocated in the same step. Splitting allocation and write fixed it.

## What is not modelled

- Bytes, CRCs and alignment. A CRC is the record's id; a record is 1 or 3
  cells. Record-shaped bytes inside a blob, another archive stored as a
  blob, undecodable metas and unknown kinds are not in the model, so §4.2's
  residual cases are not checked.
- One stream of items: no segments, sources, caller rows, documents or
  `CarryRows`. The writer writes an Index whenever it likes, not on the
  index cadence.
- Preallocation and its release, the one-byte grow and cut at open, the
  search budget (`OverBudget`) and the network-filesystem reopen.
- The backward search reads its chunk in one step; on a file larger than 4
  MiB the real search reads several chunks at different times.
- A failed write is modelled only as a failed sync; a short write is not.
- Rebase in `V6.tla`. `Rebase.tla` models it at the level of catalogs: no
  bytes, no reader opening the temporary file, and the rename is one step.
- The d16 branch moved after 8cbc678 (to 5168281). The later commits change
  the writer's open on a full volume (`zero_allocated` when the truncate
  fails) and `truncate_tail`'s record of the length; the append path, the
  failed-append truncate, the open's read path, `build`, the marker and
  the truncates at open and close are unchanged, so findings 1 to 6 stand
  as described, but the new full-volume open path is not modelled.
- Liveness is checked only at smaller bounds (`prezeros_live`, `zeros_live`:
  N = 8, MaxId = 4, MaxOps = 2, failed syncs, and on d16 a full volume),
  and only as `OpsEnd` and `CloseEnds`. Both pass (the results table has
  the counts). As a check that `OpsEnd` can fail, `prezeros_live` under `Spec`
  without fairness violates it within 5 s. "Punching resumes after an Index once the length
  moves" is not stated as a temporal property: in the model and in
  the code, `extend_past` clears `punch_held` in the same call that sees
  the length moved, so it holds by construction; the two `punch_held`
  mutations above show the hold is needed.
