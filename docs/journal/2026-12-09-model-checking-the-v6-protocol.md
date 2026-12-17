---
status: open
opened: 2026-12-09
updated: 2026-12-14
---

# Model checking the v6 writer and reader protocol

## Goal

Check the v6 protocol of `docs/FORMAT-v6.md` with a TLA+ model run under TLC:
one writer and up to two readers sharing one file, with failed syncs, a full
volume, kills and power losses, over every interleaving of a small model.
Two designs are checked, chosen by the spec's `Variant` constant:

- "zeros": main at 4fb9615, which keeps zeros after the log and adds
  `punch_held`, `written_after`, the truncate at close and open, and the
  full-volume fallback;
- "pre-zeros": the design before it, at ef65025. It is superseded code;
  its results are kept because finding 4 (a) applies to it alone.

The rebase and its incremental form are checked in a second module.

The spec, the configs and the run instructions are in `spec/tla/`
(`spec/tla/README.md` says what each module models and what it leaves out).
The entry's runs changed no Rust code. Fixes made since for its findings are
named in each finding's status.

## Summary

Eight findings against the design, each with a concrete scenario below.
Findings 1 to 6 and 8 are TLC counterexamples, and 7 is one on the model
without its fix. Findings 7 and 8 were reproduced in Rust; the regression
tests kept with their fixes fail when the fix is reverted. Findings 1 to 6 were
not reproduced in Rust. Lines 1 to 6 say whether the finding holds on
main at 4fb9615.

1. A reader frames an Index written before the length moves and reports
   `Corrupt`. Holds at 4fb9615. The pre-zeros design reaches the same error
   after a failed sync.
2. The equal-error rule keeps "no record after the header leads back to an
   index" across a changed length. Holds at 4fb9615 and in pre-zeros.
3. The synced view's capped open reads a length that never moves and
   reports `Corrupt`. Holds at 4fb9615 and in pre-zeros.
4. The length returns to a value a reader read, through a failed-append
   truncate, the writer's open or its close. Three of the five paths, (c),
   (d) and (e), hold at 4fb9615; (c) can return a view that ends before a
   synced commit. (a) is pre-zeros only. (b) is closed at 4fb9615 by the
   `max_len` rule for `punch_held`. All are rare in bytes.
5. A power loss that keeps the commit after a sync marker and loses the
   marker leaves a file the writer refuses. Holds at 4fb9615 and in
   pre-zeros.
6. The repeated-damaged-record rule counts a record replaced after a
   failed append and then the same offset punched. Holds at 4fb9615 and in
   pre-zeros. The code changed in 80a145d; the corrected model no longer
   reaches it.
7. Two attempts in a row each find the newest Index punched, fall back to
   an older Index and restart on the same punched record, and the open
   reports `Corrupt`. Found in Rust after 80a145d, and by TLC (both
   designs) once the model allowed seven records. Fixed: a restart on a
   record that does not check counts as damage unless the length changed
   during the attempt and the record reads as punched.
8. Restarts on a record that a failed append's successor replaced at an
   unchanged length count as an unchanged file, and the open reports
   `Corrupt`. Found by TLC on the corrected model (zeros design) and
   reproduced in Rust. Fixed: the attempt counts as changed, so the
   restart limit gives `Evicted`. `zeros_faults` passes on the model with
   the same change.
9. Not a TLC finding: two ways a damaged record in a file a writer
   appends to gave `Evicted` where the rule is meant to give `Corrupt`.
   The pair rule compared only lengths, which a writer that extends the
   file ahead of its log keeps unchanged between extensions; and finding
   7's punch check read any all-zero 512-byte block as a punch. Fixed: the
   rule also compares the last candidate, and the punch check reads only
   the blocks a punch must zero. The model has the new rule; the
   configs below pass or give their expected counterexamples.

Removing step 6's restart, `punch_held`, or the length read that fixes
finding 7 gives counterexamples; removing
`written_after`'s number check does not, within the model. The
incremental rebase passes, and both of its mutations fail. Its liveness
property passes under fairness and fails without it. Seven runs were
stopped before their state spaces were exhausted.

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
| `ClosedHasZeroTail` | zeros: after a successful close, the file length is at least the log end and every cell past the log end reads as zero. |
| `ClosedIsLog` | zeros, with truncate faults disabled: after a close the file is exactly its log. |
| `OpsEnd`, `CloseEnds` | under `FairSpec`: every reader operation ends, and a close that starts ends closed or failed. |

The rule that the writer never punches a record a reader's view may still
read, unless that reader gets `Evicted` for it, is checked through
`NoCorrupt` and `PunchSafe`: a reader whose blob was punched must open
again and get `Evicted`, and a reader whose open is broken by a punch must
restart; any other outcome is a `Corrupt` the model reports.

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
- `PathIsArchive`: the file the path names holds the archive's catalog;
- `Finishes`, under weak fairness of the copy step and the final step: a
  rebase in progress ends.

## Bounds

A cell stands for a run of bytes the size of a small record or a block. The
file holds N = 10 cells; the header and the first Index take two. A commit
is one cell, or three when it carries a blob; an Index, `Closed` and a sync
marker are one cell. At most MaxId = 6 records are written after the first
Index. `Chunk = 4` cells is the zeros design's extension step. MaxOps = 1:
each reader opens and then refreshes or reads once. A writing handle draws
its salt (the offset added to the extension target) from `Salts`; with
`DistinctSalts` a new handle draws one other than the last handle's.
The `*_shape7` configs, added for finding 7, allow MaxId = 9 under a
state constraint that fixes the kinds and lengths of the records.

| config | readers | faults | crashes |
|---|---|---|---|
| `prezeros_asis`, `zeros_asis` | 1 | none | 0 |
| `prezeros_readers`, `zeros_readers` | 2, one keeping the synced view | none, sync markers on | 0 |
| `prezeros_faults`, `zeros_faults` | 1, synced view | failed sync, failed truncate | 0 |
| `zeros_fullvolume_faults` | 1, synced view | failed sync, failed truncate, full volume | 0 |
| `zeros_fullvolume` | 1 | full volume | 0 |
| `prezeros_crash`, `zeros_crash` | 1, synced view | none, no sync markers | 1 kill or power loss, 1 reopen; zeros: salts {1, 2}, distinct |
| `prezeros_crash_markers`, `zeros_crash_markers` | 1, synced view | none, sync markers on | 1 kill or power loss, 1 reopen; zeros: salts {1, 2}, distinct |
| `zeros_reopen` | 1 | none | 1 kill, 1 reopen; salts {1, 2}, distinct |
| `zeros_close` | 1, two operations | none, sync markers on | 1 kill, 1 reopen; salts {1, 2}, a new handle may draw the same salt |
| `prezeros_live`, `zeros_live` | 1, synced view, two operations; N = 8, MaxId = 4 | failed sync; zeros also full volume | 0 |
| `rebase`, `rebase_live` | 1 refresh | none | 0 |

The rebase model holds at most 4 sealed segments and 2 other changes to the
archive's state, copies 1 segment per step, and runs 2 rebases.

## Results

Run on a 16-core, 128 GB macOS machine with TLC 2026.12.06 from
`tla2tools.jar` 1.8.0, with 2 to 4 workers per run and several runs at
once, so the times are for that load, not for one run alone. "States" is
distinct states. A counterexample's length is the number of states in its
trace.

The state count of a run that stops at a counterexample depends on how far
each worker got when the first one found it, so it changes with the
worker count and from run to run: `zeros_asis` with 2 workers gave 12,858
and 12,740 distinct states in two runs on the same spec. Only the counts
of runs that pass are reproducible.

The zeros rows were run on this spec, which models 4fb9615, except where
marked †: those ran on an earlier version of the model of the zeros design
at 8cbc678 (a commit of #118), before the `max_len` rule, and were stopped
before the state space was exhausted. Some pre-zeros rows ran on that
earlier version; the change for 4fb9615 does not alter the pre-zeros
variant, whose transitions are the same in both.

| config | result | states | time |
|---|---|---|---|
| `prezeros_asis` | `NoCorrupt`, finding 2, 25 states | 670,010 | 1 min 54 s |
| `zeros_asis` | `NoCorrupt`, finding 1, 17 states | 12,858 | 1 s |
| `prezeros_readers` | none found; stopped, depth 25 | 68,510,780 | 4 h 38 min |
| `zeros_readers`† | none found; stopped, depth 28 | 64,132,805 | 4 h 16 min |
| `prezeros_faults` | `NoCorrupt`, finding 6, 30 states | 16,641,874 | 2 h 17 min |
| `zeros_faults` | `NoCorrupt`, finding 6, 34 states | 17,186,856 | 30 min 5 s |
| `prezeros_crash` | none found; stopped, depth 28 | 14,299,063 | 4 h 16 min |
| `zeros_crash`† | none found; stopped, depth 30 | 19,100,019 | 4 h 16 min |
| `prezeros_crash_markers` | `WriterReopens`, finding 5, 10 states | 2,555 | 1 s |
| `zeros_crash_markers` | `WriterReopens`, finding 5, 11 states | 7,781 | 3 s |
| `zeros_fullvolume` | pass, depth 66 | 27,652,280 | 31 min 29 s |
| `zeros_fullvolume_faults` | `NoCorrupt`, finding 4 (c), 26 states; none of 25 states or fewer | 66,246,675 | 1 h 14 min |
| `zeros_reopen`† | none found; stopped, depth 35 | 35,043,585 | 4 h 16 min |
| `zeros_close`† | none found; stopped, depth 27 | 24,984,625 | 2 h 48 min |
| `f4_prezeros_faults` | `NoCorrupt`, finding 4 (a), 19 states | 1,488,945 | 3 min 17 s |
| `f4_zeros_faults` | `NoCorrupt`, finding 4 (c), 26 states | 4,288,505 | 10 min 24 s |
| `f4_zeros_faults_views` | `ViewsSound`, finding 4 (c), 26 states | 4,577,146 | 6 min 48 s |
| `f4_zeros_reopen` | `NoCorrupt`, finding 4 (d), 24 states | 2,956,012 | 10 min 16 s |
| `f4_zeros_fullvolume` | `NoCorrupt`, finding 4 (e), 29 states | 6,415,341 | 11 min 0 s |
| `prezeros_live` | pass | 58,230 | 45 s |
| `zeros_live` | pass | 122,509 | 1 min 25 s |
| `prezeros_live_nofair` | `OpsEnd` (as intended) | 16,127 | 4 s |
| `rebase` | pass | 3,469,247 | 1 min 25 s |
| `rebase_live` | pass | 3,469,247 | 11 min 59 s |
| `rebase_live_nofair` | `Finishes` (as intended) | 86,505 | 3 s |

Runs on the model with both model errors fixed (#132), 2026-12-11,
with up to five TLC runs at once on the same machine. These replace the
rows above for the same configs.

| config | result | states | time |
|---|---|---|---|
| `prezeros_faults` | pass, depth 69 | 29,110,305 | 2 h 52 min, 2 workers |
| `zeros_faults` | `NoCorrupt`, finding 8, 48 states | 29,910,312 | 2 h 17 min, 2 workers |
| `prezeros_crash_markers` | pass, depth 72 | 79,457,887 | 4 h 39 min, 5 workers |
| `zeros_crash_markers` | pass, depth 85 | 174,883,089 | 6 h 25 min, 5 workers |

The shorter configs also gave their expected results on that model:
`prezeros_asis`, `zeros_asis`, `f4_prezeros_faults`, `f4_zeros_faults`,
`f4_zeros_reopen`, `f4_zeros_faults_views`, `f4_zeros_fullvolume`,
`mut_nostep6_prezeros`, `mut_nostep6_zeros`, `mut_nopunchheld_fullvolume`,
`mut_nopunchheld_reopen`, `prezeros_crash_markers_nofix`,
`zeros_crash_markers_nofix`, `prezeros_live`, `zeros_live` and
`prezeros_live_nofair`. So the model fixes did not hide any counterexample
these configs give. `zeros_fullvolume` and `zeros_fullvolume_faults` were not
rerun.

Run on the model with finding 8's fix, 2026-12-11, one TLC run
at a time. The `zeros_faults` row replaces the one above.

| config | result | states | time |
|---|---|---|---|
| `zeros_faults` | pass, depth 74 | 30,356,220 | 46 min 8 s, 6 workers |
| `mut_nonumbercheck_faults` | pass, depth 74 | 30,356,220 | 30 min 4 s, 6 workers |

Run on the model with finding 7's fix, 2026-12-12, one TLC run at a time
(a cargo test run shared the machine for part of `zeros_shape7`). The
`*_shape7` configs run under the state constraint `Shape7` (finding 7).

| config | result | states | time |
|---|---|---|---|
| `prezeros_shape7` | pass, depth 65 | 46,601,881 | 20 min 51 s, 10 workers |
| `zeros_shape7` | pass, depth 75 | 196,317,735 | 56 min 9 s, 12 workers |
| `f7_prezeros_shape7` | `NoCorrupt`, finding 7, 31 states | 4,053,791 | 1 min 10 s, 10 workers |
| `f7_zeros_shape7` | `NoCorrupt`, finding 7, 37 states | 6,580,530 | 1 min 22 s, 10 workers |

The shorter configs also gave their expected results on that model, each
in under 70 s with 10 workers: `prezeros_asis`, `zeros_asis`,
`mut_nostep6_prezeros`, `mut_nostep6_zeros`,
`prezeros_crash_markers_nofix`, `zeros_crash_markers_nofix`,
`mut_nopunchheld_fullvolume`, `mut_nopunchheld_reopen`, `prezeros_live`,
`zeros_live`, `prezeros_live_nofair`, `f4_prezeros_faults`,
`f4_zeros_faults`, `f4_zeros_faults_views`, `f4_zeros_reopen` and
`f4_zeros_fullvolume`. Each counterexample has the length given for it
above. The long configs were not rerun.

Run on the model whose repeated-damaged-record rule also compares the
two attempts' last candidates (finding 9), 2026-12-12, one TLC run at a
time; a `cargo test` run and a short probe shared the machine during
`prezeros_shape7` and `zeros_shape7`.

| config | result | states | time |
|---|---|---|---|
| `prezeros_faults` | pass, depth 71 | 29,140,879 | 20 min 1 s, 8 workers |
| `zeros_faults` | pass, depth 74 | 30,271,543 | 15 min 30 s, 8 workers |
| `prezeros_shape7` | pass, depth 65 | 46,601,881 | 15 min 54 s, 12 workers |
| `zeros_shape7` | pass, depth 75 | 196,317,735 | 47 min 47 s, 12 workers |
| `prezeros_asis`, `zeros_asis` | `NoCorrupt`, 25 and 17 states | 998,747; 12,095 | 18 s; under 1 s |
| `f7_prezeros_shape7`, `f7_zeros_shape7` | `NoCorrupt`, 31 and 37 states | 3,750,284; 7,275,269 | 55 s; 1 min 22 s |

The `*_shape7` runs found the same distinct-state counts as on the model
before the change. That made me check whether any run reaches the rule at
all. Two throwaway copies of `V6.tla`, not kept, change `damRule` in
`Outer`: one fires on any restart that names a record (`dam # -1`), the
other on two consecutive restarts that name the same record, whatever
their lengths and candidates. Neither gives a counterexample:

| copy | config | result | states | time |
|---|---|---|---|---|
| fires on any named record | `zeros_faults` | pass, depth 74 | 30,219,884 | 12 min 37 s, 10 workers |
| fires on the same record twice | `zeros_faults` | pass, depth 74 | 30,240,169 | 12 min 35 s, 10 workers |
| fires on the same record twice | `prezeros_faults` | pass, depth 71 | 29,103,055 | 16 min 28 s, 10 workers |
| fires on the same record twice | `zeros_shape7` | pass, depth 75 | 196,317,735 | 54 min 21 s, 10 workers |

So at these bounds no attempt ever counts a named record. Every record
the model names was punched or replaced under the open, `ODamLen` turns a
restart on one that moved the length into a changed attempt, and
`FixLenRepeat` rules out the length returning (finding 4). The model has
no damaged records. These runs therefore do not exercise the rule's key,
old or new. What they check is the premise of the argument above: no
record that a writer punched or replaced under the open reaches the
rule. Given that premise, no choice of key makes the rule fire on an
undamaged file. The Rust tests show that `last` must be part of the
key; no test shows that a key is needed at all, since firing on the same
record twice whatever the key also passes them.

The smoke configs used while building the model (one reader, no faults,
the `asis` bounds, with the fixes for findings 1 and 2 on) passed on the
8cbc678 model: pre-zeros 2,300,575 states in 1 min 52 s, zeros (8cbc678)
2,235,697 states in 1 min 48 s.

"Stopped" means the run was stopped with states still queued (2.9 to 25
million), so the state space was not exhausted: no violation exists among
the states reached, which is every behaviour up to the given depth (TLC
searches breadth first) and some beyond it. The two reader configs keep
`FixSecondIndex`, `FixNoIndexError`, `FixCapped` and `FixLenRepeat` on;
`zeros_close` keeps `FixSecondIndex`, `FixNoIndexError` and `FixLenRepeat`
on, and has no reader keeping the synced view, so `FixCapped` does not
apply. `prezeros_readers` started before `FixLenRepeat` existed, which
does not matter there because pre-zeros without faults or crashes never
shrinks the file.

The † runs used the 8cbc678 `punch_held` rule and a `truncate_tail` that
left `max_len` alone. The two changes act in opposite directions (the new
rule holds punches in more states; a larger `max_len` changes which lengths
the file takes), so I do not claim the † results carry over to 4fb9615.
They are partial coverage of the 8cbc678 model.
On the 4fb9615 model, these four configs were run again for about 10
minutes each with 3 workers and stopped, because the machine was shared
with other work (load average above 90). None found a violation:
`zeros_reopen` reached depth 23 (2,402,425 states), `zeros_crash` depth 23
(2,026,579), `zeros_close` depth 21 (3,003,839) and `zeros_readers` depth
22 (4,035,963). That is far less than the † runs reached.

`prezeros_live_nofair` and `rebase_live_nofair`, which drop fairness, show
that `run.sh` reports a temporal property violation as a failure, and a
config with a false `ASSUME` is reported as `error`.

## Close on a full volume (1532d0a)

The model now follows `truncate_tail` and `close_in_place` after 1532d0a:
truncate and commit-sync; on either failure, punch whole blocks past the
log end and retry truncate and commit-sync; otherwise zero the allocated
tail and commit-sync. Failure of the zero write or its sync fails close.
Successful cleanup releases preallocation (not modelled) and runs the full
sync before returning closed. The spec allows reader and crash steps
between each stage and the next, but no config checks a crash inside the
fallback. The fallback starts only after a failed truncate or sync, and
every config with `MaxCrash = 1` has `TruncFail = SyncFail = FALSE`, so
the punch, zero and zero-sync stages are never reached with a kill or a
power loss. The failed-append and writer-open cleanup fallbacks remain
outside this model.

`ClosedHasZeroTail` replaces the unconditional `ClosedIsLog` check. The
latter is retained with `TruncFail = FALSE` as a precondition: a failed
truncate sync has already cut the tail. `zeros_close_fullvolume` allows
failed syncs, truncates and zero writes and one writer reopen. Its
`ShapeClose` constraint fixes a live commit, Index, `Closed`, and a long
commit after reopening. Reader operations still interleave freely and can
read the live item. `Chunk = 2` leaves room for the long failed append and
its zeros within N = 10; all other bounds retain the generator defaults.
`zeros_close_coverage` uses a further constraint: the first close succeeds
with trailing zeros, readers start after that close, and reopens are from
closed rather than down, with no new append after `Closed`. It checks
the negative reachability assertion
`CloseReopenReadUnreachable`: a counterexample witnesses a reader view
whose original file length exceeds its log end, a successful item read,
and a writer reopen. It checks the ordinary invariants as well.
The unfair liveness config now checks only `OpsEnd`; with both temporal
properties enabled, four workers can report either `OpsEnd` or `CloseEnds`
first. The fair configs continue to check both.

Runs on 2026-12-14, sequentially with four workers. Counts are distinct
states; older results above describe earlier versions of the model.

| config | result | distinct states | generated states |
|---|---|---|---|
| `zeros_close_fullvolume` (exploratory, MaxOpens = 2) | stopped, no violation found; last sampled depth 36, not exhausted | 4,043,602 | 8,653,111 |
| `mut_noclosezero` (exploratory, MaxOpens = 2) | `ClosedHasZeroTail`, 27-state counterexample | 339,692 | 764,367 |
| `mut_noclosezero` | ClosedHasZeroTail, 27-state counterexample, depth 27 | 280,047 | 620,102 |
| `prezeros_live` | pass, depth 45 | 58,287 | 90,154 |
| `zeros_live` | pass, depth 50 | 151,576 | 271,718 |
| `prezeros_live_nofair` (both temporal properties) | CloseEnds, 21-state counterexample, depth 22 | 29,960 | 48,476 |
| `zeros_close_coverage` | CloseReopenReadUnreachable, 30-state counterexample (31 in a second run; the length depends on worker scheduling), depth 34 | 2,119 | 6,361 |
| `prezeros_live_nofair` | OpsEnd, 13-state counterexample, depth 23 | 30,955 | 49,994 |
| `zeros_close` (without `VIEW`) | stopped, no violation found; last sampled depth 24, not exhausted | 7,523,014 | 12,657,451 |
| `zeros_close_fullvolume` | pass, depth 77 | 11,144,035 | 25,818,465 |
| `f4_zeros_fullvolume` | NoCorrupt, 29-state counterexample, depth 29 | 6,074,783 | 11,124,694 |
| `zeros_fullvolume` | pass, depth 66 | 25,224,718 | 49,218,325 |
| `zeros_faults` | pass, depth 74 | 33,026,551 | 60,719,363 |
| `zeros_fullvolume_faults` (`NoPowerView`) | NoCorrupt, 26-state counterexample, depth 26 | 66,572,274 | 129,632,568 |

The historical `zeros_close` run without `VIEW` was stopped with 2,309,367
states queued; this is incomplete coverage, not a pass; its `expected.txt`
row gives the expected result. Its bounds are unchanged, and the historical
runs did not exhaust those bounds either. No attempt is made to exhaust
this unviewed check here.

Follow-up checks run sequentially with four workers and a 75-minute limit
per config. A check stopped at that limit is incomplete even when no
violation was found. Counts for interrupted checks are the last TLC progress
sample, using the named safety view at unchanged scenario bounds.

| config | result | distinct projected states | generated states |
|---|---|---|---|
| `prezeros_faults` (`NoPowerStoppedView`) | incomplete at the limit, no violation found; last sampled depth 31 | 14,844,564 | 29,771,421 |
| `zeros_close` (`NoPowerIdleView`) | incomplete at the limit, no violation found; last sampled depth 25 | 10,408,749 | 18,785,285 |

The interrupted `prezeros_faults` check had 1,429,738 states queued;
`zeros_close` had 2,909,143. Neither is a pass; their `pass` rows in
`expected.txt` are expectations. The historical
`prezeros_faults` passes above used earlier model versions.

`zeros_fullvolume_faults` uses `VIEW NoPowerView`, with its original
bounds. The `zeros_faults` check kept its raw state comparison.
When `PowerLoss = FALSE`, `Power` is disabled. Other actions only replace
or preserve `dcells` and `dlen`, never use them to compute another
next-state field. The only
invariant using either is `TypeOK`'s `dlen` bound, which the view keeps as
a predicate. Every other variable, including `syncedIds`, is retained.
Thus equal views have equal invariant values and equal projected
successors. If power loss is enabled, the view uses the full state.
Counts from the earlier raw run and the view must be distinguished.
`prezeros_faults` uses `NoPowerStoppedView`. In addition
to the durable snapshots, this omits writer internals after the last
permitted writer is down, closed or refused. With no opens left and power
loss disabled, every writer action is disabled; reader actions preserve
the writer and compute their results without its internals. `wpc` and
`wend`, the only writer fields read by the invariants, are retained.
Every other variable stays in the view, so both invariant values and
projected reader successors are preserved. All scenario bounds stay the
same.

`zeros_close` uses `NoPowerIdleView`, extending that writer projection to
states with no enabled `WriterStep`, including quota-exhausted idle
writers. Reader actions preserve all non-reader state and writer
enablement does not depend on reader-private state, so a disabled writer
remains disabled. Reader results do not read writer internals; only `wpc`
and `wend` enter the invariants, and both are kept. Thus the same safety
equivalence applies without changing the config's bounds.

Only invariant checks use these views; the liveness configs keep the full state.

The viewed `zeros_fullvolume_faults` counterexample is still finding 4 (c):
a reader's length 4 returns to 4 through failed-append cleanup, and the
old Index is punched before the reader checks the length again. Its
26-state trace contains no close-fallback action.

The saved 30-state coverage witness
(`spec/tla/traces/close-padded-reopen-read.txt`)
closes with log end 5, file length 6 and a zero at offset 5. The reader
opens that file before the writer's reopen truncates it to length 5, then
successfully reads the live commit after the reopen. No later append is
allowed in this probe, so the extra length comes from the closed file's
zero tail. Regenerating all 42 configs with `python3 -I tools/gen.py`
leaves every byte unchanged, including the hand-written rebase configs.
The installed TLC jar matches the checksum in `spec/tla/README.md`.

The mutation skips the zero write while still running both syncs. The
27-state trace (`spec/tla/traces/mut-close-zero-tail.txt`) reopens a
`Closed` record whose append sync failed, writes a 3-cell commit whose
sync and cleanup truncate fail, and closes using the existing `Closed`
record. Its truncate fails and the punch cannot run or fails. Skipping
zeroing then returns closed with nonzero cells at offsets 5, 6 and 7,
log end 5 and file length 9. The invariant rejects those cells even though
the final sync succeeds.

## Findings against the design

Findings 1 to 3 and 6, and four of the five paths of finding 4, are
`NoCorrupt` counterexamples: an open reports `Corrupt` on a file that no
fault damaged. Finding 4 (c) also gives a `ViewsSound` counterexample, and
finding 5 is a `WriterReopens` one. Findings 1 to 6 were not reproduced in
Rust; their reachability verdicts come from reading the code. Findings 7
and 8 were first reproduced in Rust by tests that were not kept; each fix
added a test that reproduces its finding when the fix is reverted. The candidate
fixes named below are what the model's `Fix*` switches do, to look past
the finding; they are not proposals checked against the rest of the code.
Line numbers are at 4fb9615 unless they say ef65025. The two commits after
it on main, 7ea1fae and 13da9d3, change none of the code cited here; they
move `Capped::len_now` in `io.rs` from line 108 to line 146, and leave the
cited lines of `log.rs`, `writer.rs` and `store/mod.rs` where they are.

### 1. A reader reads an Index written into the zeros before the length moves (zeros), or written over a failed commit (pre-zeros)

Trace: `spec/tla/traces/zeros-second-index-corrupt.txt` (17 states).

Zeros design, holds at 4fb9615. The log ends with a commit, then zeros up
to the length L (§10.1). A reader reads L and the chunk below it (zeros
after the commit). The writer writes an Index at the end of the log, into
the zeros, and has not yet run `extend_past`. The reader's forward walk
reads frames past its candidate up to L from the file as it is now, frames
the new Index, and `build` fails with "record after the newest index is a
second index" (`src/archive/v6/log.rs:1216`). `attempt` (`log.rs:966`)
reads the length again, finds it unchanged, and reports `Corrupt`.

The writer's order is in `append_moving` (`src/archive/v6/writer.rs:1270`):
`write_at`, then `extend_past`, then the sync. The window is the time
between the write and the extension, which is short; on a full volume
where the zero write and the growing `ftruncate` both fail, the length
never moves and every open in that state fails until the next append moves
it. Verdict: reachable at 4fb9615 in the code as written.

Pre-zeros, trace `spec/tla/traces/prezeros-second-index-after-failed-append.txt`
(19 states), at ef65025. A commit is written at offset E and its sync
fails; `append` truncates it (`writer.rs:1190` at ef65025) and does not
advance `next_number` (`writer.rs:1204` at ef65025). A reader that read the
length while the commit was there has the commit's frame in its cache. The
writer's next record, an Index (`write_index` after the commit, or at
close), is written at E with the same number. `build` re-frames E, and its
number check (`log.rs:1068` at ef65025) passes because the number is the
same; the record is now an Index, and `build` fails "second index"
(`log.rs:1126` at ef65025). The length the reader reads again equals L
when the Index is as long as the commit was, so `Corrupt` stands; a
shorter Index gives a changed length and a restart. Verdict: reachable in
the pre-zeros code after a failed sync, which needs an I/O error.

At 4fb9615 the same sequence (failed sync, truncate to E, an Index of the
same length at E) also ends in "second index", and the reader's `Corrupt` stands only when
both length reads equal E plus the record's length: the first in the
commit's window before its `extend_past` (or after a failed extension, or
with the commit ending exactly at the zeros' end), the second in the
Index's window. It is narrower than the zeros path. I have read this
from the code, not run it in the model: the configs with failed syncs run
with `FixSecondIndex` on.

Candidate fix modelled (`FixSecondIndex`): treat the second-index failure as
a race, restarting like a changed length.

Status, 2026-12-17: fixed. `build` (`src/archive/v6/log.rs`) restarts on
an `Index` after the newest index, naming no damaged record; a file that
does not change restarts the same way each time and the restart limit
reports `Corrupt`. `FixSecondIndex` is now on in every config but the
`*_asis_nofix` ones. `zeros_asis` passes with it (2,049,070 distinct
states, depth 64, 8 min 21 s with 4 workers on a machine at load average
50 to 170); `zeros_asis_nofix` stops at this finding (17 states). The
Rust test is `an_index_written_into_the_zeros_under_the_search_restarts_the_open`
(`src/archive/v6/tests.rs`); with `log.rs` from before the fix, switch
points from 9 on give "record 4 after the newest index is a second index".

### 2. The equal-error rule keeps a `Corrupt` the length change should have cleared (both designs)

Traces: `spec/tla/traces/prezeros-noindex-equal-error.txt` (25 states),
`spec/tla/traces/zeros-noindex-equal-error.txt` (31 states).

A reader reads L. The writer appends a commit and an Index past L, syncs
them, and punches the records the reader's candidate leads to, the older
Index included. The reader's backward search ends with "no record after
the header leads back to an index" (`log.rs:1035`); the length has
changed, so it restarts. The writer does the same again: another commit
and Index past the new length, and a punch of the records the new attempt
leads to. The second attempt fails with the same error text, and the
equal-error rule in `attempt` (`log.rs:966`, `last.as_ref() == Some(&key)`)
reports it although the length changed. The error text is constant, so
any two such races are equal.

The attempt reports this error only when no candidate failed (`failed` is
empty, `log.rs:1026`); a record that frames but whose Index was punched is
a failed candidate, and the attempt restarts on it instead. So each
attempt needs every record below its L, other than the header, to be dead
and punched by the time its backward search reaches it. §4.2 names the
equal-error residual only for an undecodable index; this error describes a
different state. Verdict: reachable on both designs, needing a writer
that, during one open, twice writes an Index and punches every record
below the length the reader read. That requires every record before each
new Index to be dead, as in a file whose items are all replaced between
indexes. The zeros trace has no truncate, so the 4fb9615 rule for
`punch_held` does not affect it.

Candidate fix modelled (`FixNoIndexError`): this error stands only on an
unchanged length, as `OverBudget` already does.

Status, 2026-12-17: fixed as modelled. `Attempt::OverBudget` is now
`Attempt::IfUnchanged`, and the search that finds no record leading back
to an index returns it too. `prezeros_asis_nofix` stops at this finding
(25 states); `prezeros_asis` with the fixes passes (2,192,355 distinct
states, depth 43, 8 min 49 s). The Rust test is
`no_record_leading_to_an_index_under_two_attempts_on_a_moving_length_restarts`.

### 3. The synced view's capped open cannot see the length move (both designs)

Traces: `spec/tla/traces/prezeros-capped-open-corrupt.txt` (20 states),
`spec/tla/traces/zeros-capped-open-corrupt.txt` (23 states).

A reader that keeps the synced view (`open_view` with `synced`,
`src/archive/store/mod.rs:368`) finds the last commit held back
(`held_back`, `store/mod.rs:413`) and opens again over the file cut at that
commit, through `Capped` (`src/archive/v6/io.rs:108`). `Capped::len_now`
returns `min(file length, cut)`, which stays at the cut while the file is
longer. The writer appends an Index past the cut, syncs it, and punches the
older Index the capped open leads to. The capped open fails "no record after
the header leads back to an index"; step 6 and "Errors and the length" read
the length through `Capped`, see no change, and report `Corrupt`.

Verdict: reachable on both designs for a reader with the synced view
whenever its open overlaps an Index and a punch of the previous one. The
zeros trace has no truncate, so the 4fb9615 rule for `punch_held` does not
affect it.

Candidate fix modelled (`FixCapped`): a capped open's `Corrupt` is reported
as `Evicted`, since the bytes it needs were removed by a punch the full
length would have shown.

Status, 2026-12-17: fixed as modelled, in `open_view`
(`src/archive/store/mod.rs`). The config `zeros_synced` (the base with its
one reader keeping the synced view) passes: 2,252,031 distinct states,
depth 74, 20 min 57 s with 4 workers. `zeros_synced_nofix`, without
`FixCapped`, stops at this finding (23 states, as the trace above). The
Rust test is
`a_synced_open_capped_over_an_index_punched_under_it_is_evicted`; with
`open_view` from before the fix, switch points 3 and 4 give "the
record at offset 344 ... does not check", the message the simulation's
finding 4 gives.

### 4. The length returns to a value a reader read (both designs)

Step 6 and "Errors and the length" treat an unchanged length as an
unchanged file. The length is not monotonic: a failed append truncates the
file to the end of the log (both designs), and in the zeros design the
writer's open and close also truncate the zeros after the log. When the
length comes back to the exact value a reader read at its step 1, and the
writer punched records in between, the reader keeps an error or a log it
should have restarted. TLC found five paths; (c), (d) and (e) hold at
4fb9615.

a. Pre-zeros only, after one failed sync. Trace
   `spec/tla/traces/prezeros-length-returns-after-failed-append.txt` (19
   states, `f4_prezeros_faults`). A reader reads the length after the
   first two of a 3-cell commit's cells are written. The commit's sync
   fails and `append` truncates it (`writer.rs:1190` at ef65025). A 1-cell
   commit and a 1-cell Index bring the length back to the value the reader
   read; the Index is synced, the old Index is punched, and the reader's
   attempt reports `Corrupt` ("no record after the header leads back to an
   index") on an unchanged length. In the zeros design the failed commit's
   extension raises `max_len` past the value the reader read, so the next
   record that crosses the length extends past it too; the length stays at
   the reader's value only when those zero writes fail, which is (b).

b. Zeros design, a failed sync and then a full volume; closed at 4fb9615.
   Trace `spec/tla/traces/zeros-length-returns-after-failed-append.txt`
   (22 states), found on the 8cbc678 model. After the failed append is
   truncated (`append_moving`'s error path, `writer.rs:1323`), the zero
   writes fail, so the following records move the length by exactly their
   sizes, and the Index after them, which crossed the length, released
   `punch_held`. At 4fb9615 `extend_past` releases `punch_held` only when
   the record ends past `max_len` (`writer.rs:1468`), and `max_len` already
   holds the length the failed commit's extension reached, so the punch
   waits until the length passes every length the handle has had, which
   includes any length a reader read from it. After that the length can
   return to a reader's value only through a later truncate, which is (c),
   (d) or (e). TLC confirms this within its bounds: on the 4fb9615 model,
   `zeros_fullvolume_faults`, which stopped at (b) with 22 states on the
   8cbc678 model, reported no counterexample shorter than 26 states (TLC
   breadth first, 3 workers, which does not guarantee the shortest), and
   that counterexample is (c)'s 26-state trace, which has no full-volume
   step (66,246,675 states, 1 h 14 min with 3 workers). A longer path
   through a full volume is not excluded by this run.

c. Zeros design, one failed sync; holds at 4fb9615. Traces
   `spec/tla/traces/zeros-length-returns-view-drops-commit.txt` (26 states,
   `ViewsSound`) and `spec/tla/traces/zeros-length-returns-after-failed-sync-corrupt.txt`
   (26 states, `NoCorrupt`). The log is header, Index I, commit C, then
   zeros to length B; a reader reads B and its chunk. The writer appends a
   commit killing C's item and an Index I', which end exactly at B; the
   Index's extension grows the file past B. The next commit's sync fails
   and the truncate cuts the file back to the end of the log, B. The writer
   punches C (dead, before the durable I'). The reader's candidate from its
   chunk is C; it frames I, then finds C punched, so its forward read ends
   after I, and no candidate is set aside past it that would restart. Step
   6 reads B again and the open returns a log that ends at I, although C's
   sync returned before the open began. `ViewsSound` fails. When the writer
   punches I as well, the same open reports `Corrupt` instead; that is the
   trace `f4_zeros_faults` stops at on the 4fb9615 model, because TLC
   checks `NoCorrupt` and reaches it at the same depth. `f4_zeros_faults_views`, which
   checks only `ViewsSound`, reproduces the view at 4fb9615.
   The `max_len` rule does not apply: the failed commit does not cross the
   length (the Index's extension already moved it), and the punch after
   the Index's sync was never held. In the `ViewsSound` trace the catalog
   the view holds is the same as the file's, because the commit after C
   killed C's only item; the view's end, though, is an offset inside
   punched bytes, a log the file never had during the open. I have not
   checked what a refresh from that view does, or a variant where the
   dropped commits leave a live item.

d. Zeros design, a kill and the next writer's open; holds at 4fb9615.
   Trace `spec/tla/traces/zeros-length-returns-after-reopen-truncate.txt`
   (24 states, `f4_zeros_reopen`). As (c) up to the Index I' ending at B
   and its extension; the writer punches I and C, and is killed. The next
   writer's open truncates the zeros (`adopt_locked`, `writer.rs:1065` and
   `:1083`), which brings the length back to B, and the reader's attempt
   reports `Corrupt` on an unchanged length.

e. Zeros design, the truncate at close; holds at 4fb9615. Trace
   `spec/tla/traces/zeros-length-returns-after-close-truncate.txt` (29
   states, `f4_zeros_fullvolume`). An extension stops short at length B (a
   full volume: the zero write failed part way). A reader reads B. The
   writer appends a commit and an Index; the Index's extension succeeds
   and the writer punches the records before it. It then closes: `Closed`
   ends exactly at B and `close_in_place` truncates the zeros
   (`writer.rs:1942` to `:1945`), so the length is B again and the
   reader's `Corrupt` stands.

Verdict: every path needs the log or a truncate to end at exactly the
length a reader read earlier, with a punch in between, during one open. In
the model, with a 4-cell extension step, that is common. In bytes, (a)
needs the records after a failure to end at a prefix length of the failed
write that a reader saw; (c), (d) and (e) need the log's end to land
exactly on an earlier zero boundary (a multiple of the 8 MiB extension
step plus the handle's salt), which with 8-byte record alignment is one
offset in about a million per extension. I judge (c), (d) and (e)
reachable at 4fb9615 and rare. (c) is the one that returns a view instead
of an error.

No candidate fix is modelled. To check the rest of the protocol past this
finding, the model has an oracle, `FixLenRepeat`: a reader's length check
also fails when the length went down since the attempt read it. A design
that gives a reader the same information (a length that never repeats
while readers may hold an older one, or a second value read with it) would
pass the same checks; I have not designed one. The `f4_<base>` configs are
the config `<base>` without the oracle.

### 5. A power loss keeps the commit after a sync marker and loses the marker (both designs)

Traces: `spec/tla/traces/prezeros-marker-lost-reopen-refused.txt` (10
states), `spec/tla/traces/zeros-marker-lost-reopen-refused.txt` (11
states); configs `prezeros_crash_markers` and `zeros_crash_markers`, found
in 1 s and 3 s. The invariant violated is `WriterReopens`. Holds at
4fb9615.

1. The writer appends commit C (number n) and its sync returns.
2. It writes the sync marker after C (`mark_synced`,
   `src/archive/v6/writer.rs:1728`), number n + 1, with no sync (§2.4).
3. It writes commit C' (number n + 2, naming the same Index) after the
   marker. Before C''s sync returns, the power fails.
4. Writeback between syncs is unordered, so the disk can hold C' and not
   the marker: zeros where the marker was, then C'.
5. The next writer's open (§4.2) finds C' as the candidate, reads forward
   from the Index, and stops at the zeros after C. C' is numbered above
   n + 1 and names the log's Index, so "The end of the log" takes it for a
   record of this log after a damaged one (`continues_the_log`,
   `src/archive/v6/log.rs:809`) and restarts (`Attempt::Restart` with
   `damaged: Some(last.end)`, `log.rs:1105`; `log.rs:765` and `:1022` at
   ef65025). The file does not change, so every attempt does the same, and
   the open fails with `Corrupt`. The writer refuses the file, and readers
   get `Corrupt`.

§2.4 states that "the next record's sync covers the marker's write too",
and `mark_synced`'s comment says a marker lost in a crash "only delays the
commit before it until the next record". Both hold when the marker and the
next record reach the disk together; neither covers a power loss between
the next record's write and its sync, which loses no acknowledged commit
but leaves a file no writer opens. The next record's head starts right
after the marker, so the two share a block unless the marker ends at a
block boundary; within a block, a sector boundary can still separate them.
Verdict: reachable on both designs after a power loss, when the marker
ends at a writeback or sector boundary, or crosses a sector boundary so
that the sector holding its first bytes is lost and the one holding its
last bytes and C''s head survives. The
crash-replay entry (`2026-12-09-crash-replay.md`) measured that the marker
and the next commit go out in one write, so its harness, which never
tears a write inside one bio, cannot reach this state.

No candidate fix is modelled. `prezeros_crash` and `zeros_crash` run with
markers off to check the rest of the crash behaviour.

Status, 2026-12-10: fixed by FORMAT-v6.md §2.4's lost-marker rule, which
the spec models as `FixLostMarker`. The configs named above as
`*_crash_markers` are now `*_crash_markers_nofix` (`WriterReopens` in 1 s
each); `*_crash_markers` turn the rule on, and `FixLenRepeat` with it as
in the crash configs. With the rule on and `FixLenRepeat` off,
`prezeros_crash_markers` stopped at finding 4 (`NoCorrupt`, 20 states, no
marker in the trace) after 4 min 38 s. With both on, the two configs ran
47 min each with 6 workers and were stopped with no violation:
`prezeros_crash_markers` at depth 27, 14,482,596 distinct states, 3,115,534
queued; `zeros_crash_markers` at depth 28, 18,372,981 distinct states,
4,131,449 queued.

### 6. The repeated-damaged-record rule counts a replaced record and then a punched one (both designs)

Traces: `spec/tla/traces/zeros-damaged-twice-after-failed-append.txt`
(34 states; `zeros_faults`, 17,186,856 states, 30 min 5 s with 3 workers) and
`spec/tla/traces/prezeros-damaged-twice-after-failed-append.txt` (30
states; `prezeros_faults`, 16,641,874 states, 2 h 17 min with 3 workers).
The steps below follow the zeros trace.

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
   `Corrupt` at once (`src/archive/v6/log.rs:364`; `log.rs:360` at
   ef65025).

FORMAT §4.2 ("Restarts") and the comment at `log.rs:354` argue that the
rule never meets a punched record twice, because the next attempt reads a
length that holds the newer index, and that a record replaced after a
failed append is always the end of the log, so the rule never counts it.
Here the two attempts meet the same offset for those two different
reasons. The second attempt's length does not hold the newer Index: in the
zeros design it holds the zeros the Index is later written into, and in
pre-zeros the second attempt reads its length before the Index is written
past it. Verdict: reachable at 4fb9615 and in pre-zeros after one failed
sync, with one reader open spanning the failure, the replacement append, a
new Index and its punch. The `max_len` rule does not affect it: no
`punch_held` is set until the new Index, and that Index's extension
succeeds before the punch.

Status, 2026-12-11: the code changed in 80a145d (#126). `build` now
restarts with no damaged record when a chain record it reads again differs
from the walk's frame. It compares number, kind, end and index offset.
Until 2026-12-11 the model's `Build` still named that record's offset and
compared only the number. The model now does what the code does (see
"Model errors found and fixed"). Step 3's restart therefore names no
record, and the two traces above no longer violate `NoCorrupt`. The results
table's rows for `prezeros_faults` and `zeros_faults` are from the model
before that change.

Status, 2026-12-17: findings 1 to 3's fixes are now in the code and on in
every config but the `*_nofix` ones. `zeros_faults` and `prezeros_faults`
already had them on, and neither their configs nor the spec's transitions
changed, so their results in `spec/tla/expected.txt` stand for the code
with the fixes: `zeros_faults` passes (33,026,551 distinct states, depth
74), and `prezeros_faults` was stopped at a 75-minute limit with no
violation. The simulation's punch and random sweeps give no
`Corrupt` from an open with this rule's message, before or after those
fixes (the simulation entry's finding 6).

### 7. Two attempts in a row find the newest Index punched (both designs; found in Rust)

Found while writing the test for the model error below. TLC did not find
it: the model's `MaxId = 6` allows too few records. A writer has a dead
record X right after Index I1, then I4, commit C5, I6, commit C7 and I8.
The labels give each record's position in the log, not its number. It
punches X after I4, I4 after I6 and I6 after I8.

1. An open's first attempt reads a length that ends at C5. It finds I4
   punched (I6 has been written), falls back to I1, and stops at X. C5 is
   a later record of the log, so the attempt restarts with X as the damaged
   record.
2. The second attempt reads a length that ends at I6. It finds I6 punched
   (C7 and I8 have been written), falls back to I1, and restarts on X again.
   The length differs from the first attempt's.
3. `open_counting` reports "the record at offset ... does not check".

FORMAT-v6.md §4.2 argues that a record punched under the open is not met
again, because the next attempt reads a length that holds the newer
Index. That fails when that Index is itself punched under the next
attempt. A Rust test, not kept, reproduced it. The test feeds an open
four images of the file (X punched; I4 punched with I6 appended; C7
appended; I6 punched with I8 appended), switching between them at given
calls, where a call is one `len_now` or `read_exact_at` and
`read_header`'s length read is call 1. Switching at calls 8, 24 and 24
gives the sequence above (the third image is then skipped) and the
`Corrupt`. Switching at 8, 8 and 24 skips the second image, so the second
attempt reads a length ending at C7, and also gives the `Corrupt`. It
needs a reader whose open spans the writing of two Indexes. Not fixed.

Status, 2026-12-12: fixed by the change that adds the test below.
`attempt` (`src/archive/v6/log.rs`) reads the file's length again when it
restarts naming a record that does not check. If the length moved and the
record reads as one a punch could have left (`may_be_punched`: the
512-byte-aligned block holding its first byte, its head, or a
512-byte-aligned block overlapping its extent reads all zeros, the extent
cut at the next record the attempt needs), the
attempt returns `Attempt::Changed` and names no record, so the
repeated-damaged-record rule never counts it and the restart limit gives
`Evicted`. FORMAT-v6.md §4.2, "Restarts", states the rule and replaces the
argument above.

The zero-block condition is needed because a moved length alone does not
show a punch. Without it, a record damaged by a flipped bit in a file a
writer appends to during every attempt gave `Evicted` after four restarts,
where the code before the fix gave `Corrupt` after two; the rule exists to
report that file as `Corrupt`. §10.3 punches whole blocks of the
filesystem's block size, which `sys::block_size_os` takes from `statvfs`
only when it is a power of two in [512, 1 MiB] (4096 otherwise; the
simulator uses 4096). So a byte of a record that a punch zeroed lies in an
all-zero 512-byte-aligned block. Records start on 8-byte boundaries. A
punch ending inside a record's 40-byte head zeros its `sync`, so the head
does not decode; the block holding the head's first byte is then all
zeros, and the check reads it first. A punch starting inside the head
keeps its `sync` and zeros whole 8-byte fields, and `body_len` is either
intact or zero; the extent the head gives then still reaches the zeroed
block. A whole dead record X followed in the same block by a live record
gives the first shape: the punch of X's run ends at the block boundary
inside X's head. The extent is cut at the offset of the next record the
attempt needs (`Damaged::before`: the newest index, or the later record of
the log). Without the cut, a flipped bit in a live record's `body_len`
gave an extent reaching the zeros a writer keeps after its log, and the
open gave `Evicted`. The writer zeros bytes in four other places: the
zeros ahead of the log, and, on a full volume, `truncate_tail`'s
`punch_past_end` and zero fallback after a failed append, and the punch
in `extend_past`'s grow fallback. All four write only past the writer's
log end, so a record they zero was never
committed; an attempt that restarts on one while the length moves gives
`Changed`, as every moved length did before the condition was added.

Why it holds for any number of Indexes punched during one open: the
writer punches a record only after a newer Index is in the file and the
writer has then moved the length past every length it has had (§10.1; an
Index's `extend_past` is forced and sets `punch_held` first), or, at a
writer's open, after its truncate of the tail moved the length down
(writer.rs, `punch_held = w.extends_ahead() && !truncated`). Say an
attempt read length L. At that instant the newest Index ending at or
before L, the records after it up to L, and the records its
`LiveRecords` lists were not punched, because punching any of them needs
a newer Index and then a length other than L. So a record the attempt
finds punched was punched after it read L, after a length move that its
second read sees. Each attempt is judged on its own length, so the count
of Indexes written and punched during the open does not enter. The
argument fails only when the length returns to L, which is finding 4,
and step 6 fails there in the same way.

This is the second option the finding's follow-up named (read the length
again), applied at the restart rather than when the walk meets a punched
span. The first option, naming no damaged record when the set-aside
record names an Index other than the walk's, does not cover the shape TLC
found (below), in which the set-aside record names the walk's own Index.

Effect on findings 2, 4 and 6: the change only turns a restart that named
a damaged record into a changed attempt, which can end an open in
`Evicted` where it ended in `Corrupt`, never the reverse. The equal-error
rule (finding 2) sees only errors `attempt` stores, which a restart is
not. Finding 4's paths need the length to return to the value read, and
then this rule counts the record as before. Finding 6's first restart
already names no record since 80a145d. A capped open (finding 3) reads
its cap on both reads when the file is at least the cap long
(`Capped::len_now` is the smaller of the file's length and the cap), so
for it the length then never changes and nothing differs from before. The
cost is on damaged files: a damaged record that reads as punched, in a
file whose length changes during every attempt, gives `Evicted` until the
writer stops or no longer needs the record, where the rule gave `Corrupt`
once two attempts had each seen an unchanged length. That covers damage
that zeroed a head or a whole aligned block, a commit whose rows already
hold 512 aligned zero bytes, and a damaged length field whose extent
reaches a punched run before the next record the attempt needs. Damage
that leaves no all-zero block, such as a flipped bit in a meta or body
without long runs of zeros, still gives `Corrupt`.

The test `restarts_after_two_newest_indexes_punched_under_one_open_are_changed_attempts`
(`src/archive/v6/tests.rs`) feeds an open the four images above and
switches at every triple of calls a ≤ b ≤ c ≤ 40 (11,480 triples). Every
open returns one image's log or `Evicted`. On the code before the fix,
2,573 triples give `Corrupt` at offset 344, among them (8, 24, 24) and
(8, 8, 24). Keeping the second length read but naming the record whatever
it returns fails 2,688 triples; the extra read shifts the call numbers, so
the failing triples differ. Making `may_be_punched` always return
`false` also fails 2,688 triples. The test
`a_damaged_live_record_in_a_growing_file_is_corrupt`, which scripts one
length per call, gives each attempt its length twice, so that the length
does not change during an attempt. The test
`a_damaged_live_record_in_a_file_growing_during_each_attempt_is_corrupt`
scripts the next record's end as the second read, so the append lands
during each attempt, and expects `Corrupt` after two restarts; making
`may_be_punched` always return `true` makes it give `Evicted`.
`a_damaged_length_field_in_a_file_growing_during_each_attempt_is_corrupt`
does the same with the high byte of `body_len` flipped and 8 KiB of zeros
after the log; removing the cut at `Damaged::before` makes it give
`Evicted`.
`a_record_a_punch_zeroed_part_of_reads_as_punched_and_a_damaged_one_does_not`
calls `may_be_punched` directly on a file of 41 commits of varied size.
For blocks of 512 and 4096 bytes and every run of consecutive records,
it zeros the run's whole blocks, as §10.3 does, and checks every record
the punch reached reads as punched. The cases include punches that start
and that end inside a head. It then flips a byte of each record's meta
and of its `body_len`, with zeros after the log, and checks none reads
as punched. It also checks that the largest record does not read as
punched in a file cut to a length that is not a multiple of 512, with a
run of fewer than 512 zeros before that length. Removing the check of
the first byte's block, the block scan or the cut fails it, and so does
using that length unrounded, or rounding it up. Two open-level tests,
`a_live_record_punched_after_its_head_in_a_file_growing_during_each_attempt_is_evicted`
and
`a_record_at_the_log_end_punched_after_its_head_in_a_file_growing_during_each_attempt_is_evicted`,
zero a 512-byte block of a record's meta and keep its head, so only the
scan of its extent finds the zeros; they expect `Evicted`. Setting
`before` to the record's own offset at either construction site makes
the matching test give `Corrupt`.

0.9.0-alpha.1 and alpha.2 have the bug. I ran the same four images and
the same 11,480 triples against the v0.9.0-alpha.2 source: 2,573 give the
same `Corrupt`, including both triples above. alpha.1's `log.rs`, `io.rs`,
`record.rs`, `codec.rs` and `index.rs` are identical to alpha.2's.

The model now does the same: `Restart` in `V6.tla` reads the length
before a restart that names a record (`ODamLen`), and the mutation
`MutNoDamLen` removes that read. TLC could not reach the finding before
because it needs seven records and `MaxId = 6` allows six. The configs
`prezeros_shape7` and `zeros_shape7` raise MaxId to 9 (zeros: N = 13) and
add the state constraint `Shape7`, which fixes the kinds and lengths of
the records to the log of this finding (two 1-cell commits, then Index,
commit, Index, commit, Index), so that breadth-first search can finish;
the order of writer, punch and reader steps stays free. With the
mutation, TLC finds the `Corrupt` in both designs:
`spec/tla/traces/prezeros-two-indexes-punched-under-one-open.txt` (31
states, `f7_prezeros_shape7`) and
`spec/tla/traces/zeros-two-indexes-punched-under-one-open.txt` (37
states, `f7_zeros_shape7`). Its counterexample is shorter than the Rust
one. The log is H, I1, C3 (adds an item), C4 (kills it); the first
attempt reads the length ending at C4, the writer writes I5 and punches
C3, and the walk from I1 stops at C3 with C4, which names I1, set aside
after it. The second attempt reads a length holding I5; the writer writes
C6 and I7 and punches I5, and the attempt falls back to I1 and meets C3
again. The first attempt met the punched record directly rather than
through a punched newer Index. Run results are in "Results". The model
has no damaged records, so it does not check the zero-block condition;
in it every named record is punched, and `ODamLen` is the rule with the
condition always true. The Rust tests above are the check of the
condition.

### 8. Restarts on a record replaced at an unchanged length count as an unchanged file (zeros design)

Trace: `spec/tla/traces/zeros-replaced-at-one-length-corrupt.txt` (48
states). Config `zeros_faults` on the model with both model errors
fixed: 29,910,312 distinct states, 2 h 17 min, 2 workers, on a heavily
loaded machine.

1. The writer appends at offset X, and the sync fails. It truncates the
   record and writes a different record at X with the same number. Its
   sync fails too, and the writer writes a third record there.
2. Two consecutive attempts of one open each read a length of 6 cells. In
   each, the walk frames the record at X. Before `build` reads it again,
   the writer replaces it. Each attempt restarts with length 6 and
   candidate X, and names no damaged record (80a145d).
3. `open_counting` has now restarted more than `RESTARTS` times, and the
   last two attempts are equal and not changed. It reports `Corrupt`:
   "the newest index, or a record between it and the last record (at
   ...), does not check".

`build`'s own comment says a re-read that differs means the writer changed
the bytes. Still, the restart is counted as one that an unchanged file
would repeat. Reproduced in Rust by a test that was not kept. It needs at
least two failed syncs at one offset, and records that end at the length
an earlier attempt read. `prezeros_faults` on the same model passes
(29,110,305 distinct states, depth 69, 2 h 52 min with 2 workers). Within
TLC's bounds, only the zeros design reaches this. I do not know whether
pre-zeros reaches it with more records.

Status, 2026-12-11: fixed by the change that adds the test below. `build` returns `Attempt::Changed`
when a chain record it reads again differs from the walk's frame, and
`open_counting` counts that attempt as one during which the file changed,
so the restart limit reports `Evicted`. The test
`restarts_on_a_record_replaced_at_one_length_are_changed_attempts`
(`src/archive/v6/tests.rs`) switches one open between two images: the log
with commit P at X, and with a longer commit R at X with the same number,
both padded with zeros to one length. The switches fall at calls c,
c + d, c + 2d and c + 3d, for c in 1 to 60 and d in 1 to 30, with each
image first. Every open returns P's log, R's log, the log ending before
X, or `Evicted`. With `build` restarting as before, 78 of the 1,800 pairs
with P first give the `Corrupt` above, among them (19, 30).

0.9.0-alpha.1 and alpha.2 have the bug, with the message "the record at
offset N ... does not check". Their `build` accepts a re-read record by
number alone and otherwise restarts naming it as damaged, and their
writer is the pre-zeros design, which leaves no zeros after the log. I
ran the same switching scheme against the v0.9.0-alpha.2 source, with
images not padded, as that writer leaves them, and `open_counting`
changed to say which check returned. With four switches, every `Corrupt`
(31 of 1,800 pairs with P first, 28 with R first) came from the
damaged-record rule across two different lengths, the case 80a145d
fixed. With eleven switches, P and R alternating, 10 pairs with P first
and 10 with R first ended at the restart limit with the last two
attempts equal, at a length of 688 or 952 and candidate 560: this
finding. In a file, that needs a writer whose sync fails many times in a
row at one offset, with records of two lengths alternating there. Main
with the fix gives no `Corrupt` on the same eleven-switch schedules,
padded or not.

The fix does not weaken the rule for two restarts on one damaged record
(finding 6) or the equal-error rule (finding 2). Since 80a145d this case
already named no damaged record, so the damaged-record rule never counted
it, and the equal-error rule sees only errors that `attempt` stores,
which this case is not. What changes is the restart limit's outcome when
the last two attempts are equal. A file that does not change returns the
same bytes to both reads of one attempt, so a damaged record in it never
takes this path, and is still reported as damage. A device that returns
different bytes on two reads of one offset does take it, and now gives
`Evicted` where it gave `Corrupt`.

The model's `Build` returns "changed" in this case, and `OBuild` passes
it to `Outer` as a changed attempt (`Outer(r, a.L, CHANGED, -1, TRUE,
FALSE)`), as `open_counting` records `Attempt::Changed`. `zeros_faults`
on that model passes: 30,356,220 distinct states, depth 74, 46 min 8 s
with 6 workers and no other TLC run on the machine.

### 9. A damaged record in a file a writer appends to gives `Evicted` (found in Rust)

Two problems, each making a damaged record in a file a writer appends to
give `Evicted` (retryable) where §4.2's rule for two restarts on one
damaged record is meant to give `Corrupt`.

(a) The rule fired only when the two attempts' lengths differed. The
writer extends the file ahead of its log (`extends_ahead`,
`src/archive/v6/writer.rs`; §10.1), so between two extensions its appends
leave the length unchanged and only the log's last record moves. At the
restart limit the last two attempts then differ in their last candidate,
and the open gives `Evicted`. A reviewer's probe (a writer thread
committing in a loop, a flipped byte in a live record, 500 opens; a debug
build on a MacBook, no noise floor, so the counts are indicative only)
gave 157 `Corrupt` and 343 `Evicted` with a commit every 2 ms on a new
file, 10 and 490 on a file grown by 3,000 commits first, and 2 and 498
with a commit every 200 µs. A trace showed the length at 8,396,192 in
every attempt while the last candidate went 880, 1008, 1136 and on.

(b) Finding 7's fix reads a record as punched, when the length moved
during the attempt, if any whole 512-byte-aligned block of its extent
reads all zeros. Row payloads are stored as written, so a commit of
histogram-like rows often holds such a block. A commit of 20 rows, each 2
KiB of zeros with a nonzero byte at each end, with a bit flipped in its
meta, gave `Evicted` in a file growing during each attempt; the code
before finding 7's fix gave `Corrupt`.

Status, 2026-12-12: fixed by the change that adds the tests below.

For (a), `open_counting` keys the rule on the record's offset, the
attempt's length and its last candidate, and fires when the offset is the
same and either of the other two differs. Why this lets no record a
writer replaced or punched under the open reach the rule: an attempt
names a record only when the length did not change during it, or when it
changed and the record does not read as punched. A punched record is
never named, by finding 7's argument, unless the length returns to the
value read (finding 4), whatever the last candidate. A replaced record is
never named either. Apart from punching, the writer changes bytes only
past the end of its log, which lies past every record whose append
returned (`truncate_tail` truncates or zeros from `self.end`;
`sync_log`'s rewrite writes earlier bytes again as they read). A named
record is one the newest index lists, appended before that index, or one
that a later record of the log follows, appended before that record, so
the writer never rewrites it. A writer's open truncates the tail, which
moves the length, and a record it removed reads past the length read
again, which reads as punched. Finding 8's replacement is met in `build`'s
re-read, which names no record, and finding 2's rule sees only errors
`attempt` stores. The model's `Outer` now compares `<<dam, l, last>>` the
same way. It has no damaged records, so in it the rule can only fire
wrongly. The runs in "Results" show more: at those bounds no attempt
counts a named record at all, so they check the premise above rather
than the key.

For (b), `may_be_punched` reads, besides the block holding the first
byte and the head, the 512-byte block holding the last byte of the
extent, and all of `[round_up(at, bs), round_down(end, bs))` for the
largest power of two `bs` from 512 bytes to 1 MiB that leaves it
non-empty. §10.3 punches `[round_up(s, bs), round_down(e, bs))` of a dead
run `[s, e)` with `s <= at` and `e >= end`, so a punch that reached the
record covers its first byte, covers its last byte, or zeros that range
for its own `bs`; the ranges shrink as `bs` grows, so the one read lies
inside the punched one. The bounds on `bs` are `sys::block_size_os`'s,
now named `PUNCH_BLOCK_MIN` and `PUNCH_BLOCK_MAX` in `log.rs`. The limit
that remains: a record in which a long run of zeros in a row fills that
range reads as punched, whatever its size or number of rows, because a
punch could have reached it, and `bs` is not known to the reader (a copied file or a
network filesystem can have another).

A probe like the reviewer's, not kept: a `LogWriter` on a thread
committing one row then sleeping for the interval, a flipped byte in the
meta of the record the index lists, and 300 opens through
`log::open_counting`. Release build on the MacBook, one run per setting,
with a TLC run on the same machine, so the counts are indicative only.

| interval | commits before | main: `Corrupt` / `Evicted` | this change |
|---|---|---|---|
| 2 ms | 0 | 213 / 87 | 300 / 0 |
| 2 ms | 3,000 | 129 / 171 | 300 / 0 |
| 200 µs | 0 | 3 / 297 | 300 / 0 |

Tests (`src/archive/v6/tests.rs`), each checked by mutation:

- `a_damaged_live_record_in_a_file_appended_to_inside_one_length_is_corrupt`
  and `a_damaged_record_at_the_log_end_in_a_file_appended_to_inside_one_length_is_corrupt`
  read through `GrowingInZeros`, which returns one length throughout and
  shows each attempt a log one commit longer, padded with zeros. Both give
  `Corrupt` after two restarts. With the rule comparing lengths alone, and
  with `log.rs` from main before this change, both give `Evicted`.
- `a_damaged_commit_whose_rows_hold_zero_runs_in_a_file_growing_during_each_attempt_is_corrupt`
  is the 20-row commit above. It gives `Corrupt`; with main's `log.rs`,
  and with a scan of every 512-byte block of the extent, it gives
  `Evicted`.
- `a_live_record_whose_head_a_punch_ends_inside_in_a_file_growing_during_each_attempt_is_evicted`
  zeros the 512-byte block holding a live record's first byte, which ends
  inside its head, and expects `Evicted`; dropping the first-block check
  gives `Corrupt`. Before this, only the direct test of `may_be_punched`
  covered a punch ending inside a head.
- The two tests of a punch after the head
  (`a_live_record_punched_after_its_head_...` and
  `a_record_at_the_log_end_punched_after_its_head_...`) zeroed one
  512-byte block inside a meta with nonzero bytes on both sides, which no
  punch produces. They now zero `[round_up(at, bs), round_down(end, bs))`
  for the smallest `bs` that keeps the head whole (1024 bytes for the
  record they use). Dropping the range check, cutting the extent at the
  record's own offset, or reading the range for the smallest `bs` rather
  than the largest makes the first give `Corrupt`; the first two also fail
  the second.
- `a_record_a_punch_zeroed_part_of_reads_as_punched_and_a_damaged_one_does_not`,
  unchanged, fails when any one of the first-block, last-block and range
  checks is dropped.

## Mutation runs

Each mutation removes one mechanism and must give a counterexample. The
zeros rows ran on the 4fb9615 model unless marked †.

| mutation | config | result |
|---|---|---|
| no step-6 restart, pre-zeros | `mut_nostep6_prezeros` | `ViewsSound` violated, 18 states, 59,727 states, 5 s (`traces/mut-nostep6-prezeros.txt`): the open takes a view that ends before a commit written past L whose sync returned. |
| no step-6 restart, zeros | `mut_nostep6_zeros` | `ViewsSound` violated, 21 states, 67,784 states, 7 s (`traces/mut-nostep6-zeros.txt`). |
| no `punch_held` | `mut_nopunchheld_fullvolume` | `NoCorrupt` violated, 22 states, 718,438 states, 1 min 13 s (`traces/mut-nopunchheld-fullvolume.txt`): the zero write after an Index fails, the length stays, the writer punches the records before the Index, and a reader whose length predates the punch gets "no record after the header leads back to an index" with the length unchanged. |
| no `punch_held` | the zeros smoke bounds, no faults† | no counterexample, the same 2,235,697 distinct states as the base. In `append_moving` the zeros after an Index are written before its sync and the punch runs after the sync, so the length has always moved before the punch; `punch_held` binds only when the extension fails or at a writer open. |
| no `punch_held` | `mut_nopunchheld_reopen` | `NoCorrupt` violated, 23 states, 2,085,240 states, 7 min 13 s (`traces/mut-nopunchheld-reopen.txt`): the writer writes an Index into the zeros and is killed before `extend_past`; the next writer's open finds the Index as the end of the log with nothing to truncate, and punches the records before it at once; a reader whose length was read before the kill gets "no record after the header leads back to an index" with the length unchanged. The code sets `punch_held` at this open (`writer.rs:1131`). |
| no number check in `written_after` | the zeros smoke bounds† | no counterexample, 2,235,697 distinct states. |
| no number check in `written_after` | `mut_nonumbercheck_crash`† | none found; stopped at depth 28 with 11,917,240 states after 2 h 48 min. Its base, `zeros_crash`, found none either. On the model with finding 8's fix, `mut_nonumbercheck_faults` passes with the same 30,356,220 distinct states and depth 74 as its base, `zeros_faults` (30 min 4 s, 6 workers), so at these bounds the number check most likely never binds. |
| a restart on a record that does not check names it without reading the length again (finding 7's fix removed) | `f7_prezeros_shape7`, `f7_zeros_shape7` | `NoCorrupt` violated, 31 and 37 states (`traces/prezeros-two-indexes-punched-under-one-open.txt`, `traces/zeros-two-indexes-punched-under-one-open.txt`); see finding 7. |
| rebase: a step does not drop copies the archive no longer holds | `rebase_mut_nodrop` | `NeverAbandoned` violated, 6 states, 1,027 states, under 1 s: a segment is copied, retention drops it, `finish` compares and fails. |
| rebase: a step keeps a copy while its seq is held, whatever its data | `rebase_mut_keyonly` | `NeverAbandoned` violated, 7 states, 2,425 states, 1 s: a segment is copied, retention drops it, a new seal takes the same seq, and the copy keeps the old data. |

The number check in `written_after` exists for a whole record at E with a
number other than the next one: record-shaped bytes inside a blob, or a
record left by a failed append that a later append overwrote in part. The
model has no record-shaped bytes inside blobs, and a cell is written whole,
so neither case is in the model. A mutation that gives no counterexample
says the model cannot reach the case, not that the check is unneeded.

## Model errors found and fixed

- The first `Durable` invariant counted a commit as acknowledged only after
  its sync returned, and flagged a commit that was written, not
  acknowledged, and kept by the crash. Durability allows that (§2.4); the
  ghost now tracks the set of commits whose fate is unknown.
- A sync marker written while an open ran was missing from the set of logs
  the open could legitimately see, because the marker's record was
  allocated in the same step. Splitting allocation and write fixed it.
- `Rebase.tla` had a property, `ReaderCurrent`, that ended in `\/ TRUE`
  and so held in every state, and a ghost variable `wrong` that no action
  set. Both were removed.

Found on 2026-12-11, after the first complete runs of the
`*_crash_markers` configs:

- `Build` restarted with the offset of a chain record that no longer
  framed as the damaged record, and compared only the record's number.
  The code stopped doing so in 80a145d (#126). In
  `prezeros_crash_markers` (3 h 47 min, 36,552,053 distinct states) and
  `zeros_crash_markers` (4 h 24 min, 72,872,539) the model's open walked
  Index 1 to a `Closed` record and restarted when `build` found it
  punched. It then restarted again on the same offset as the end of
  Index 1's log, once the newer Index had been punched under it, and
  reported `Corrupt`. The test
  `an_open_restarts_twice_on_one_punched_record_when_the_first_was_a_reread`
  (`src/archive/v6/tests.rs`) replays that sequence of files against the
  code. The code returns a log at every pair of switch points. The test
  fails if `build` names the record again. The fix also removes finding 6.
- `Outer` compared the second and third newest attempts when the restart
  limit was reached. `open_counting` compares the newest two
  (`seen[n - 1] != seen[n - 2]` on a 0-indexed `Vec`), and the model had
  copied the indices onto a 1-indexed sequence. `zeros_faults`, run on the
  model with the first fix (1 h 49 min, 19,510,252 distinct states), gave a
  36-state trace (`spec/tla/traces/model-error-zeros-faults-restart-comparison.txt`).
  Its attempts were `<<6, CHANGED>>`, `<<3, CHANGED>>`, `<<3, CHANGED>>`
  and `<<3, 2>>`. The model reported `Corrupt` and the code reports
  `Evicted`. The code's result comes from reading `open_counting`; no
  Rust test was written for it.

## What is not modelled

- Bytes, CRCs and alignment. A CRC is the record's id; a record is 1 or 3
  cells. Record-shaped bytes inside a blob, another archive stored as a
  blob, undecodable metas and unknown kinds are not in the model, so §4.2's
  residual cases are not checked.
- One stream of items: no segments, sources, caller rows, documents or
  `CarryRows`. The writer writes an Index whenever it likes, not on the
  index cadence.
- The writer punches at any idle point; the code punches only after a
  commit's sync returns (`writer.rs:1393`), after an Index
  (`writer.rs:1894`) and at a writer's open (`writer.rs:1142`). The model
  allows punches the code does not make.
- A punch of a 1-cell record removes it. In bytes, a record smaller than a
  block often lies inside a punched run's partial blocks and survives
  (§10.3). Findings 2, 3 and 4 each need such a punch, so in bytes they
  need records large enough, or runs long enough, for the punch to remove
  the record.
- A power loss keeps either the current length or the length at the last
  sync. On ext4 an intermediate `i_size` from an earlier journal commit can
  also be durable; the model does not offer it.
- Preallocation and its release, the one-byte grow and cut at open, the
  search budget (`OverBudget`) and the network-filesystem reopen.
- The writer open's full-volume path at 4fb9615 (`zero_allocated` when the
  truncate and the punch-then-truncate both fail, `writer.rs:1084` to
  `:1097`) is not modelled: the model's open truncate always succeeds.
- The backward search reads its chunk in one step; on a file larger than 4
  MiB the real search reads several chunks at different times.
- A failed write (a short write, or a sync marker's failed write in
  `mark_synced`, which truncates the tail) is modelled only as a failed
  sync.
- Rebase in `V6.tla`. `Rebase.tla` models it at the level of catalogs: no
  bytes, no reader opening the temporary file, and the rename is one step.
- Liveness is checked only at smaller bounds (`prezeros_live`,
  `zeros_live`: N = 8, MaxId = 4, MaxOps = 2, failed syncs, and in the
  zeros design a full volume), and only as `OpsEnd` and `CloseEnds`. Both
  pass (the results table has the counts). `prezeros_live_nofair`, the same
  config under `Spec` without fairness, violates `OpsEnd` in 4 s, so the
  property is not vacuous. "Punching resumes after an Index once the length
  moves" is not stated as a temporal property: in the model and in the
  code, `extend_past` clears `punch_held` in the same call that sees the
  length move past `max_len`, so it holds by construction; the two
  `punch_held` mutations above show the hold is needed.
