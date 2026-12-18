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
draft's motivation is in
[Regions in one file](2026-12-17-regions-in-one-file.md).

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
(`reg_asis_refresh_lag`, `ViewsSound`), and (b) it can present a commit a
synced header has excluded, contrary to Choice 5's claim "once the writer
has written the header that excludes a commit, no later refresh presents
it" (`reg_asis_refresh_excluded`, `ViewsNoExcluded`; trace: a commit's
sync fails, the writer writes and syncs the next region's header with
`prev_end` before it, a refresh reads forward, finds the failed commit
and presents it).

With the probe after every forward read, the model found three more
conditions the refresh needs, each from a trace:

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
can be the writer freeing the region between the reads, and so can a
vector with no head region at all, which step 3 does not provide for. In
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
then punched reads as zeros in both reads of one attempt (found in the
`reg_mut_nononce` runs before the rule compared attempts).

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
commit and succeeds: with the synced view only (`reg_faults`, whose
reader cannot take the failed commit), turning `FixDropGone` off passes.

A refresh meets it a third way. The writer writes the next region's
header after the failed commit, and that header's sync fails too and drops
its page. A refresh then reads the failed commit (or keeps it as its view's
last record), and both pages are evicted before the probe reads that
position. The probe sees no header that excludes the commit, and the
refresh presents a commit that the file held at no instant of the refresh:
throughout it, either the header excluded the commit or the commit was
gone (`reg_faults_plain` with only the first half of the fix below,
`ViewsSound`; two traces, one with the commit found by step 2, one with it
the view's last record).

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
  opened after the newest `Index`, freed, then a writer open that issues
  its `seq` again (§R8.3's own case). `reg_clean_reopen` is shaped for it
  (four slots a region, a kill and a reopen).
- The seed matters when a reused region was not punched: the old use's
  records then check under any header, and open's search (§R5 step 3)
  finds one (`reg_mut_noseed`).

## Mutations

Each removes one guard from the fixed model; each must give a
counterexample.

RESULTS_MUT

## Results

TLC 1.8.0, 16-core machine, `TLC_HEAP=20g`. Bounds are those of
`spec/tla/README.md`'s base (3 positions, 3 record slots a region, 6
record writes, 3 header writes, one reader, one operation after the
first open) with each config's overrides in `spec/tla/tools/gen.py`.

RESULTS_TABLE

## Crash table coverage (§R12)

Covered:

- a commit's write or sync in progress: `reg_crash`, `reg_crash_faults`;
- a lost marker: `Markers` in `reg_crash` and `reg_faults`;
- growth before the header is written: `reg_crash`;
- a torn change header: `reg_crash`;
- header synced, `Index` not: `reg_crash`, `reg_clean_crash`;
- a retried change's header torn after a failed `Index` sync:
  `reg_crash_faults`, and the nonce's part in it, `reg_mut_nononce`;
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
