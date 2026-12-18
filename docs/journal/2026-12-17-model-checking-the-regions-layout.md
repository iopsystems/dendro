---
status: open
opened: 2026-12-17
updated: 2026-12-17
---

# Model checking the regions layout

## Goal

Check the regions layout of `docs/FORMAT-v6-regions.md` (the draft; its
sections are "§R") with a TLA+ model under TLC before it is built: one
writer and up to two readers sharing a file divided into regions, with
failed syncs, dropped pages, failed punches, kills and power losses,
region reuse and cleaning. The model is `spec/tla/Regions.tla`; what it
abstracts is in `spec/tla/README.md` ("What `Regions.tla` models"). The
draft and the journal entry that motivates it ("Regions in one file") are
in PR #150, open when this entry was written; the model follows the draft
as it stood there on 2026-12-17.

The invariants carried over from `V6.tla` are restated for regions:
`NoCorrupt`, `ViewsSound`, `Durable`, `WriterReopens`, `QuietOpen`,
`OpsEnd`, and `PunchSafe` as "no region a durable catalog names is
punched or reused". New: `BlobSound`, a blob read returns the item's
bytes or `Evicted` across region reuse, and `BlobQuiet`, `Evicted` only
when the item's region changed since the view's headers were read.
`ViewsNoExcluded` states the draft's own claim for refresh (§R8.2,
Choice 5).

## Findings

The draft as written fails five ways. Each has a switch in the model
(`Fix*`); the fixed model turns all five on, and each `reg_asis_*` config
turns one off. Each finding is stated against the draft section it
changes. Traces are in `spec/tla/traces/`.

### 1. A failed `MoveBlobs` frees a cold region a durable catalog can name (§R7.4, §R7.2)

§R7.4: if the `MoveBlobs` commit fails, "the open cold region is closed
... The closed cold region holds nothing the catalog names, so §R7.2
frees it." A failed commit is not a commit that will never be durable: its
bytes are in the head region, and a later sync of anything in the file
(here the next cold region's header sync) can make them durable, as can a
kill before the writer leaves the region (§R8.2 says this of any failed
commit; §R6.4 step 2 writes it again at the next open). The trace
(`reg_asis_failed_move`, `PunchSafe`): `Blobs` copied and synced, the
`MoveBlobs` sync fails, the next cleaning opens a new cold region and syncs
its header, which makes the failed `MoveBlobs` durable, then the writer
frees and punches the first cold region, which that durable commit names.

Fix (`FixFailedHold`): a region named by a failed commit is not freed
until the writer has left the head region past that commit, that is,
until the next change's header (whose `prev_end` excludes the failed
commit) is synced. The same holds for the victim's old copies, which the
draft already keeps.

### 2. Refresh lags a region change and presents excluded commits (§R8.2, Choice 5)

§R8.2 step 3 reads the headers only when step 2 found no new record. A
refresh that found records presents them without looking at the headers,
so (a) it keeps a view whose region the writer has already left
(`reg_asis_refresh_lag`, `ViewsSound`; a lag, not wrong data: the view is
the log of an instant before the refresh started, and the writer's new
region already holds a commit the refresh does not see), and (b) it can
present a commit a synced header has excluded, contrary to Choice 5's claim "once the writer
has written the header that excludes a commit, no later refresh presents
it" (`reg_asis_refresh_excluded`, `ViewsNoExcluded`; trace: a commit's
sync fails, the writer writes and syncs the next region's header with
`prev_end` before it, a refresh reads forward, finds the failed commit
and presents it).

With the probe after every forward read, the model found three more
conditions the refresh needs, each from a counterexample met while the
fix was built (those traces were not kept):

- one pass over the headers misses a writer that moves twice during it
  (a header read early shows the old state, one read late the new); the
  probe reads every header twice, and any difference between the passes
  opens again;
- the length must be read again after the first pass, and positions it
  adds read too (the writer grows the file before it writes the new
  header);
- a later head whose `Index` does not check is a change in progress only
  while its header is the one the probe read: a head whose `Index` fails
  because the region was freed after the probe is not. The header is read
  again after the `Index`, and a change opens again.

The view's own header, read in the probe, must also be the view's: a
region freed and reused after step 1 is otherwise taken for the view's
region.

Fix (`FixRefreshProbe`): replace step 3 with: after every forward read,
read the length, every header, the length again (and the headers of
positions it adds), then every header a second time; open again if the
passes differ, if the view's own header changed, if a later head names the
view's region with a `prev_end` before what the view holds, or if a later
head's `Index` checks or its header changed when read again after the
`Index`. Choice 5's cost argument changes: two header passes are paid on
every refresh, not only on one that found nothing.

### 3. Open's `Corrupt` at steps 3 and 4 can be a race (§R5 steps 3–4, "Errors and the header vector")

§R5 step 3 reports `Corrupt` when the newest head's `Index` does not check,
a record after it does, and a second read still fails; step 4 reports
`Corrupt` when a live meta does not check under an unchanged header. Both
can be the writer freeing the region between the reads. So can a vector
with no head region at all, a case step 3 does not cover. In
`reg_asis_err` (`NoCorrupt`) the open reads a length of one region; the
writer grows the file, changes region and frees region 0; the open then
reads region 0's header, finds no head and reports `Corrupt` though
nothing is damaged.

Fix (`FixErrReread`): an error at steps 3 to 5 reads the headers again and
restarts if they changed; it reports the error only when two consecutive
attempts read the same vector and fail at the same step on the same
record. The draft's "Errors and the header vector" already states the
two-attempt rule; steps 3 and 4 should defer to it instead of reporting
at once. One re-read inside an attempt is not enough: a region freed and
then punched reads as zeros in both reads of one attempt (found in an
earlier version of the nononce config, before the rule compared
attempts).

### 4. A failed commit's dropped pages vanish under an unchanged header (§7, §R6.4, §R8.3, §R5 step 4)

A failed sync may drop the commit's dirty pages (§7). They stay readable
until evicted, then read as what was there before. Until the writer's next
region change, the head region's header does not change, so a reader that
took the failed commit into a plain view (§R8.2 allows it) and later reads
its blob finds bytes that no longer check under an unchanged header, which
§R8.3 calls damage. `reg_asis_drop` (`NoCorrupt`; plain view): a commit's
sync fails, an open takes it, its page is evicted, the blob read reports
`Corrupt`.

An open meets the same slot at §R5 step 4 (a live meta that no longer
checks under an unchanged header). With finding 3's fix that is not
reported at once: the next attempt reads the log without the evicted
commit and succeeds. So with a synced view only (`reg_faults`, whose
reader never presents the failed commit), turning `FixDropGone` off
passes.

A refresh meets it a third way. The writer writes the next region's
header after the failed commit, and that header's sync fails too and drops
its page. A refresh then reads the failed commit (or keeps it as its view's
last record), and both pages are evicted before the probe reads that
position. The probe sees no header that excludes the commit, and the
refresh presents a commit that the file held at no instant of the refresh:
throughout it, either the header excluded the commit or the commit was
gone (`reg_faults_plain` with only the first half of the fix below,
`ViewsSound`; two counterexamples, one with the commit found by step 2,
one with it the view's last record; the second is
`traces/regions-refresh-dropped-header.txt`).

Fix (`FixDropGone`): a record that no longer checks, in a head region
whose header did not change, with no record after it that checks, is gone
(a failed commit whose pages were dropped), not damage: a blob read returns
`Evicted` and an open restarts. A record that has a checking record after
it is still damage. A refresh, after its probe, reads again the view's last
record and the records step 2 found (one read, the same tail comparison
step 2 starts with) and opens again if any is gone: a dropped page once
evicted does not come back, so a record still there after the probe was
there throughout, including the instant the probe's two passes agree on.

### 5. `prev_end` after an owed marker that no sync covered (§R2.2, §R6.3, §R6.4 step 1)

§R6.2 writes the owed marker before changing region, and §R6.3 sets
`prev_end` at the end of the base's log, which then includes that marker.
The header sync that follows can fail and drop the marker's page (§R6.4
step 1 says this). After eviction the base's log is shorter than
`prev_end`, and an open of the change in progress reads the base "to its
`prev_end`", meets a span that does not check before it, and reports
`Corrupt` (`reg_asis_prevend`, `NoCorrupt` after a restart). §R6.4 step 1
repairs this at the next writer open, but readers meet it before.

Fix (`FixPrevEnd`): `prev_end` is the end of the last record whose sync
returned, never past an owed marker no sync covered. The marker, if
written, lies after `prev_end` and outside the log; §R6.4 step 1's rewrite
of the marker is then unnecessary.

### Observations (not bugs)

- A synced view can name an item whose region an acknowledged commit it
  leaves out (one nothing follows yet) has freed; a blob read then returns
  `Evicted`. This is §R10's subscriber behind; `BlobQuiet` is therefore
  checked for plain views only.
- The nonce matters only where a `seq` is issued again: a cold region
  opened after the newest `Index` and punched by a writer open that is
  killed before its change header; the next writer open issues its `seq`
  again (§R8.3's own case; `reg_reissue`, `reg_mut_nononce`). A writer open
  takes the next `seq` from the vector it read before punching, so one
  open alone never reissues.
- The seed matters when a reused region was not punched: the old use's
  records then check under any header, and open's search (§R5 step 3)
  finds one (`reg_mut_noseed`).

## Mutations

Each removes one guard from the fixed model; each must give a
counterexample.

| mutation | config | violated | trace (states) | what happens |
|---|---|---|---|---|
| `MutNoSeed` | `reg_mut_noseed` | `NoCorrupt` | 35 | a region freed with a failed punch is reused as a head; before its `Index` is written, an open's search (§R5 step 3) finds the old use's records checking under the new header and reports `Corrupt` |
| `MutNoNonce` | `reg_mut_nononce` | `NoCorrupt` | 34 | see below |
| `MutHdrAfterIndex` | `reg_mut_hdrafterindex` | `NoCorrupt` | 38 | see below |
| `MutNoBlobHdr` | `reg_mut_noblobhdr` | `NoCorrupt` | 23 | the blob's region is freed and punched under the view; the read trusts the CRC alone and reports `Corrupt` instead of `Evicted` |
| `MutNoMetaReread` | `reg_mut_nometareread` | `NoCorrupt` | 18 | a live meta that no longer checks because its region was freed is reported as damage |
| `MutNoStep6` | `reg_mut_nostep6` | `ViewsSound` | 21 | the writer changes region and frees the region the open is reading; without step 6 the open returns a view of a log the file never had |
| `MutEarlyFree` | `reg_mut_earlyfree` | `PunchSafe` | 14 | a region is punched while the commit that frees it is still in its sync, so the durable catalog still names it |

`MutNoNonce`: the cold region a failed `MoveBlobs` named is punched by the
next writer open (the catalog does not name it), and that writer is killed
before it writes its change header. The second writer open reads a vector
without the cold region's `seq`, and the newest `Index` was written before
the cold region was opened, so it issues that `seq` again, at the same
position. A reader that took the failed `MoveBlobs` into its view (a plain
view may) reads the blob: the slot holds the new head's `Index`, the
header's `seq` matches, and without the nonce the read reports `Corrupt`
instead of `Evicted`. This is §R8.3's own case for the nonce; it needs two
kills and two writer opens (`reg_reissue`).

`MutHdrAfterIndex`: with the seeded check, writing the `Index` before the
header is harmless to opens (the `Index` does not check under the old
header) and to crashes; `reg_clean` with `PunchFail` passes with it
(9,673,935 distinct states), and so does `reg_crash` (1,156,197). It fails
a blob read (§R8.3's reason for the order): a cold region holds a `Blobs`
record at its first slot, a failed `Blobs` sync closes the region, its items
are dropped, it is freed with a failed punch and reused as a head, whose
`Index` lands on that slot before the new header. A reader with a view from
before reads the blob: the CRC fails and the header is still the cold
region's, so it reports `Corrupt`.

Both counterexamples lie about 35 steps deep, too deep for a breadth-first
search of the whole space (unconstrained, `reg_mut_nononce` reached depth 27
and 34,890,072 distinct states in 55 minutes; a no-`SyncFail` variant of
`reg_mut_hdrafterindex`, which cannot reach the scenario, depth 49 and
138,879,331 in 75 minutes). Their configs carry a state constraint
(`ShapeNoNonce`, `ShapeHdrAfterIndex`) that lets the reader's open run only
while the writer is idle after its fourth record and its other operation
only at one later point. A constraint only prunes states, so the
counterexamples are behaviours of `Spec`; the fixed model under the same
constraints passes (see Results).

## Results

TLC 1.8.0, 16-core machine, `TLC_HEAP=20g`. Bounds are those of
`spec/tla/README.md`'s base (3 positions, 3 record slots a region, 6
record writes, 3 header writes, one reader, one operation after the
first open) with each config's overrides in `spec/tla/tools/gen.py`.

Run to the end on the final model, with every fix on:

| config | overrides | result | distinct states | depth | time (workers) |
|---|---|---|---|---|---|
| `reg_base` | | pass | 1,089,860 | 94 | 35 s (3) |
| `reg_base_punchfail` | `PunchFail` | pass | 1,351,952 | 95 | 42 s (3) |
| `reg_crash` | one crash, one open, `PowerLoss`, `Markers` | pass | 2,934,737 | 98 | 2 min 27 s (3) |
| `reg_close` | `Closes`, one open, 7 records | pass | 3,515,909 | 99 | 1 min 22 s (3) |
| `reg_faults` | `SyncFail`, `PageDrop`, `Markers`, synced view | pass | 14,855,779 | 104 | 4 min 3 s (4) |
| `reg_faults_plain` | as `reg_faults`, plain view | pass | 21,790,915 | 104 | 20 min 57 s (3) |
| `reg_clean` | `Clean` | pass | 13,364,432 | 97 | 5 min 48 s (3) |
| `reg_live` | `FairSpec`, `OpsEnd`; 2 positions, 5 records, `SyncFail`, synced view | pass | 825,983 | 80 | 1 min 57 s (3) |
| `reg_live_nofair` | as `reg_live` without fairness | `OpsEnd` (18-state trace) | 38,705 | 21 | 3 s (3) |

Stopped at the 75-minute limit with no violation (depth, distinct states,
queued):

| config | overrides | depth | distinct | queued | workers |
|---|---|---|---|---|---|
| `reg_crash_faults` | one crash, one open, `PowerLoss`, `SyncFail`, `PageDrop` | 36 | 58,423,251 | 9,409,318 | 4 |
| `reg_clean_faults` | `Clean`, `SyncFail`, `PunchFail` | 38 | 76,089,432 | 9,525,429 | 3 |
| `reg_clean_crash` | `Clean`, one crash, one open, `PowerLoss` | 38 | 28,565,091 | 3,318,335 | 3 |
| `reg_clean_reopen` | `Clean`, 4 slots, 7 records, one crash (kill), one open | 33 | 31,345,940 | 6,455,514 | 3 |
| `reg_readers` | two readers (one synced), 2 positions, 5 records | 51 | 76,721,151 | 6,360,772 | 3 |
| `reg_reissue` | `Clean`, `SyncFail`, `PageDrop`, two crashes, two opens, 2 positions, 5 records, 4 headers | 28 | 48,806,728 | 11,189,497 | 3 |

`reg_clean_faults`, `reg_clean_crash`, `reg_clean_reopen` and
`reg_readers` ran on the model before the refresh's re-read after the probe
(finding 4's second half). None of them has `PageDrop`, and there the
re-read never fires without the own-header check firing too (a base slot
changes only when the region is punched or reused, which changes its
header), so the state graph is the same: `reg_clean` gives 13,364,432
distinct states on both models.

As-is and mutation configs (each one switch from a passing config; all
found within seconds or minutes):

| config | violated | distinct | depth | time (workers) |
|---|---|---|---|---|
| `reg_asis_failed_move` | `PunchSafe` | 33,364 | 14 | 2 s (3) |
| `reg_asis_refresh_lag` | `ViewsSound` | 56,907 | 27 | 3 s (3) |
| `reg_asis_refresh_excluded` | `ViewsNoExcluded` | 136,258 | 21 | 4 s (3) |
| `reg_asis_err` | `NoCorrupt` | 7,633 | 15 | 1 s (3) |
| `reg_asis_drop` | `NoCorrupt` | 43,873 | 18 | 2 s (3) |
| `reg_asis_prevend` | `NoCorrupt` | 1,002,083 | 29 | 27 s (3) |
| `reg_mut_noseed` | `NoCorrupt` | 331,188 | 35 | 11 s (3) |
| `reg_mut_nononce` | `NoCorrupt` | 2,376,493 | 34 | 1 min 47 s (4) |
| `reg_mut_hdrafterindex` | `NoCorrupt` | 4,494,124 | 38 | 2 min 7 s (4) |
| `reg_mut_noblobhdr` | `NoCorrupt` | 30,054 | 24 | 1 s (3) |
| `reg_mut_nometareread` | `NoCorrupt` | 5,624 | 19 | 1 s (3) |
| `reg_mut_nostep6` | `ViewsSound` | 100,796 | 21 | 4 s (3) |
| `reg_mut_earlyfree` | `PunchSafe` | 678 | 14 | 0 s (3) |

The fixed model under the two mutations' constraints passes to the end:
`reg_shape_nononce` 21,789,559 distinct states, depth 100, 19 min 56 s;
`reg_shape_hdrafterindex` 51,478,261, depth 118, 13 min 11 s (5 workers
each).

Earlier, on the model before the refresh re-read: `reg_asis_drop` on
`reg_faults` (synced view) passed (17,350,255 distinct states, 11 min
54 s), which is why it now uses a plain view.

## Crash table coverage (§R12)

Covered (a config stopped at the 75-minute limit covers its rows only to
the depth it reached):

- a commit's write or sync in progress: `reg_crash`, `reg_crash_faults`;
- a lost marker: `Markers` in `reg_crash` and `reg_faults`;
- growth before the header is written: `reg_crash`;
- a torn change header: `reg_crash`;
- header synced, `Index` not: `reg_crash`, `reg_clean_crash`;
- a retried change's header torn after a failed `Index` sync:
  `reg_crash_faults`; a `seq` issued again after two writer opens:
  `reg_reissue`, and without the nonce `reg_mut_nononce`;
- a punch in progress, as a punch that fails whole: `reg_clean_faults`,
  `reg_base_punchfail`;
- `Blobs` synced, `MoveBlobs` not durable; `MoveBlobs` durable, victim not
  punched: `reg_clean_crash`, `reg_clean_reopen`;
- a sync fails, then a power loss before the next header: `reg_crash_faults`;
- a sync fails, the writer changes region: `reg_faults`;
- killed after a failed sync whose pages were dropped: `reg_crash_faults`.

Not expressible in the model: `ENOSPC` while extending or reusing (no
full volume), and a punch that frees part of a region (a punch frees the
whole region or nothing).

## Draft changes

1. §R7.4 and §R7.2: a region a failed commit names is held until the
   writer has left the head region past that commit (finding 1).
2. §R8.2 and Choice 5: after every forward read, two header passes with
   the length between them, the own header checked, and a later head's
   header read again after its `Index` (finding 2).
3. §R5 steps 3 and 4: errors defer to the two-attempt rule of "Errors and
   the header vector", re-reading the headers first (finding 3).
4. §R8.3 and §R5 step 4: a record that no longer checks with nothing
   after it in an unchanged head region is gone (`Evicted`, or restart),
   not damage; §R8.2: after the probe, read again the tail from the view's
   last record through what step 2 found, and open again if it changed
   (finding 4).
5. §R2.2 and §R6.3: `prev_end` is the end of the last record whose sync
   returned; drop §R6.4 step 1's marker rewrite (finding 5).
