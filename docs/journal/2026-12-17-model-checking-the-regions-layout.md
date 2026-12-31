---
status: open
opened: 2026-12-17
updated: 2026-12-31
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
in PR #150, open when this entry was written and merged since (with the
draft's round 9, which round 6 below checks); the model followed the draft
as it stood there on 2026-12-17, and was checked again against its round 4
(2026-12-18) in round 2 of this entry (see "Round 2").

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
until the region change that excludes that commit has completed, that
is, until the new head's `Index` sync has returned. The same holds for the
victim's old copies, which the draft already keeps.

Round 1 of this entry released the hold once the change's header was
synced. That is unsafe (`reg_asis_hold_hdr`, `HoldToHeader`,
`WriterReopens`, 19 states,
`traces/regions-asis-hold-hdr.txt`): the `MoveBlobs` sync fails; the
change header's sync makes it durable; the `Index` sync fails; the cold
region is freed and punched; the retried header at the same position is
torn by a power loss, so the left region is the newest head again with
the `MoveBlobs` in its log, naming a punched region, and the writer's
open is refused. Round 4 of the draft holds until the `Index` sync
(§R7.2), and the model now releases the hold there; `reg_hold_torn`, the
same bounds with the fix, passes.

A writer open meets the same case (`reg_asis_open_punch`,
`OpenPunchEarly`, `WriterReopens`, 17 states,
`traces/regions-asis-open-punch.txt`): the writer is killed after writing
its change header; the open reads the base to `prev_end`, which excludes
the `MoveBlobs`, punches the cold region as unnamed, and retries the
change header, which a power loss tears; the left region is again the
newest head, with the `MoveBlobs` in its log (the open's own sync made it
durable). The model's writer open now holds the regions it would punch
until it has completed the change; `reg_hold_open` passes. Round 4's
§R6.4 punches after its steps 1 to 3 ("It then runs §7's full sync and
punches"), which is this rule if "then" means after the change's `Index`
sync returned; it does not say what the open does when completing the
change fails.

`PunchSafe` catches neither. It is evaluated at the punch, against the
durable catalog of that instant, which does not name the cold region; the
catalog that names it becomes the newest only later, through a torn
header write. Both configs pass with `WriterReopens` taken out of their
invariants. A check at the punch cannot see a later write, so the model
relies on `WriterReopens` for this, which every config with a power loss
checks with at least one writer open after it.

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

With the probe after every forward read, round 1 of this entry added
more conditions, each from a counterexample met while the fix was built
and not kept. Round 2 tested each by leaving it out alone (`ProbeOff`)
and kept a trace for each that a counterexample needs (see "Round 2"
for the runs):

- the second header pass (`reg_probe_onepass`, `ViewsSound`, 42 states);
- the length read again after the first pass, and the positions it adds
  (`reg_probe_nolen2`, 37 states);
- a later head whose `Index` does not check read again after the `Index`
  (`reg_probe_noidxhdr`, 46 states);
- the view's own header in the probe: no counterexample; dropped;
- the tail read again after the probe (finding 4; `reg_probe_notail`,
  30 states).

The first three each need the left region's tail punch (§R6.3 step 4)
to fail, which §R7.3 allows. With a tail punch that does not fail, the
tail re-read reads an excluded commit as gone whatever the headers did,
and one pass suffices.

Fix (`FixRefreshProbe`): after every forward read, read the length, every
header, the length again (and the headers of positions it adds), then
every header a second time; open again if the passes differ, if a later
head names the view's region with a `prev_end` before a commit the view
holds (a marker there is dropped), or if a later head's `Index` checks or
its header changed when read again after the `Index`; then read the tail
again (finding 4). Round 4 of the draft has adopted this. The cheaper
alternative, one pass with the writer making sure the left region's tail
no longer checks, is in "Round 2".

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
one with it the view's last record; the second is now
`reg_probe_notail`, 30 states, `traces/regions-probe-notail.txt`).

Fix (`FixDropGone`): a record that no longer checks, in a head region
whose header did not change, with no record after it that checks, is gone
(a failed commit whose pages were dropped), not damage: a blob read returns
`Evicted` and an open restarts. A record that has a checking record after
it is still damage. A refresh, after its probe, reads again the view's last
record and the records step 2 found (one read, the same tail comparison
step 2 starts with) and opens again if any is gone: a dropped page once
evicted does not come back, so a record still there after the probe was
there throughout the probe. (Round 1 said "including the instant the
probe's two passes agree on"; two equal passes are no instant, see
"Round 2".)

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

## Round 2 (2026-12-18)

A review of round 1 confirmed the model's main results (`reg_base`'s
count, three traces byte for byte, `gen.py` and `run.sh`) and sent back
five items. Round 4 of the draft (PR #150) pushed during this round; the
model was checked against it.

### The hold on a failed `MoveBlobs`

Finding 1 above, corrected: the hold ends at the excluding change's
`Index` sync, not its header sync, and a writer open holds its punches
until it has completed a change in progress. `reg_hold_torn` is the
reviewer's config (`reg_base` with `Clean`, `SyncFail`, `PowerLoss`, one
crash, one open, 5 records, 4 headers, no readers); `reg_hold_open` the
same with two crashes and two opens; `reg_hold_open_punchfail` (round 3)
that with `PunchFail`, so a held region's later punch may fail too.

### The refresh probe

Each piece was left out alone on `reg_base`, `reg_base_punchfail`,
`reg_clean` with `PunchFail`, and `reg_twohop` (4 headers, 7 records,
`SyncFail`, `PunchFail`) under the state constraint `ShapeTwoHop` (an
open of the first `Index` alone, then one refresh started while a
change's header is synced and its `Index` not yet written, no blob
reads). The reviewer's runs with one pass on `reg_base`, `reg_clean` and
`reg_faults_plain` passed because none of them lets the tail punch fail.

- **Second pass** (`reg_probe_onepass`, `ViewsSound` and
  `ViewsNoExcluded`, 42 states, `traces/regions-probe-onepass.txt`). A
  commit in region 0 fails; the next header, at position 1, excludes it
  and is synced; a refresh starts and reads region 0's header; the change
  completes and its tail punch fails, so the commit still checks, and the
  forward read finds it. The writer changes region again (position 2)
  and frees region 1 before the pass reads position 1; after the pass has
  read it, the writer changes region back to position 1 and frees region 2
  before the pass reads position 2. The pass reads 0 at both, sees no
  later head, and the refresh presents a commit a synced header had
  excluded before it started. The second pass reads position 1's new
  header and opens again.
- **Length again** (`reg_probe_nolen2`, `ViewsSound`, 37 states): the
  region that replaces the excluding header's is at a position the file
  grew to after the probe read the length.
- **A later head's header after its `Index`** (`reg_probe_noidxhdr`,
  `ViewsSound`, 46 states): both passes read the later head at position 2;
  once the second pass has read position 1 the writer changes region there,
  and once it has read position 2 the writer frees region 2, so its
  `Index`, read after the probe, does not check and it passes for a change
  in progress.
- **Own header**: no counterexample on any of the four
  (`reg_clean_punchfail`, `reg_clean` with `PunchFail` and the check off:
  16,672,146 distinct states, pass). Round 4's reason for it, a region freed and reused after
  step 1, has no trace here; every config now runs without it. It costs
  no read (it compares a header the passes already read), so the draft
  may keep it, but not on this model's evidence.
- **Tail re-read** (`reg_probe_notail`, on `reg_faults_plain`,
  `ViewsSound`, 30 states): a failed commit and the header that excluded
  it, both dropped and evicted (finding 4). Under `ShapeTwoHop` with two passes, the tail
  re-read is not needed (4,995,466 distinct states, pass); with one pass
  and a tail punch that cannot fail, it is (34 states).

The first three need the failed tail punch. With `TailSure` (when a
change completes, the left region's records after `prev_end` no longer
check), one pass with neither the length nor the header re-read passes:
`reg_alt_onepass_shape` (2,965,817 distinct states, pass) and `reg_alt_onepass_faults`
(`reg_faults_plain` with `PunchFail`, 31,309,286 distinct states, pass).

Two equal passes do not mean the headers held still between them, as
round 1's model comment said: a dropped header page, once evicted, reads
as the durable header again, and a cold region opened, closed and punched
reads 0, then its header, then 0. Neither breaks the probe: an evicted
header was never synced, so no completed change is lost with it, and a
cold header is not a head. What the second pass relies on is narrower: a
completed change's header leaves its position only when its region is
freed, which needs a later completed change. In `reg_probe_onepass`'s
pattern, hiding a completed change from two passes takes four region
changes during them; that is beyond these bounds and not shown, so two
passes narrow the window rather than close it. `TailSure` does not depend
on timing: once the change that excludes a commit completes, the commit
reads as gone.

(Round 3, after the review of round 2.) Two passes are not a design that
passes; they are one that the bounds of round 2 could not break. The
review's schedule: region 0's tail punch fails, so a failed commit
survives the change that excludes it; during one probe the writer
completes four changes, alternating between positions 1 and 2 and freeing
the other each time; both passes read 0 at positions 1 and 2, and the
tail re-read still finds the excluded commit. It needs about 6 header
writes and 11 record writes. The draft's round 5 gives a schedule of the
same kind at four positions (one free per pass); round 3 of this entry
runs it (`reg_f1_twopass`, below) and two passes fail it. So (a) below
held only at round 2's bounds.

So two designs passed at round 2's bounds, and only (b) has an argument
beyond them:

- (a) round 4's probe: two passes, the length between them, the header
  re-read after a later `Index`, and the tail re-read: two reads per region
  per refresh;
- (b) one pass and the tail re-read, if the writer makes sure that, when
  a change completes, the left region's records after `prev_end` no
  longer check: it retries a failed tail punch, and if that fails too,
  overwrites those records' frame headers (a write into the left region,
  outside its log, which §R6.4 does not otherwise allow after a failure)
  or stops with the error. One read per region per refresh.

(a) has a window: k passes fall to k frees during the probe (above).
(b) halves Choice 5's cost and has no window for exclusion (but see round
3: it leaves a view behind at four positions); it asks the writer for a
write that can itself fail. The model cannot say how often a tail punch
fails; that, and whether such a write is acceptable, is the owner's call.

### The draft's refresh, round 4

- Order: round 3's step 5 presented, then opened again if a later head's
  `Index` checked. `reg_r3_present_first` (`PresentFirst`, on `reg_base`)
  fails `ViewsSound` (33 states), but its trace does not show a stale
  record presented: the refresh's forward read finds nothing, and the
  model counts presenting an empty set as presenting the view unchanged,
  which was the log only before the refresh began (`CheckView`'s
  treatment of an empty present; round 3 corrected this paragraph, which
  said the trace presented a stale view). Under the state constraint
  `ShapeNonEmptyPresent` (a refresh presents only when its forward read
  found records), `reg_r3_present_first_nonempty` fails `ViewsSound` (33
  states, `traces/regions-r3-present-first-nonempty.txt`): the forward
  read finds two synced commits in region 0 after the writer has left it
  for position 1 and committed there, and round 3's order presents them,
  a log the file held only before the refresh began. Round 4 checks
  before presenting, as the model does.
- Markers past `prev_end`: round 4 drops them without opening again.
  `MarkerDrop` is on in every config; the configs with markers
  (`reg_faults`, `reg_faults_plain`, `reg_crash`) pass.
- Every refresh reads every header (round 4); `FixRefreshProbe` is that.
- Restarts: the model's open had a limit of 3, the draft's §R5 step 6
  has 8. At 8, `reg_base` has 1,126,446 distinct states (depth 104), at 3
  1,089,860 (depth 94 with 1 worker, 95 with 3 or 4): opens restart more than three times within these
  bounds, so 3 hid behaviour. Every config now runs with 8.

### Punches undone by a power loss

`PunchLazy`: a punch reaches the disk at the next sync, and a power loss
before it keeps any subset of its slots, which is also a partly punched
region (§R12's "freeing: punch in progress"). `reg_lazy_crash`
(`reg_crash`) and `reg_lazy_hold_open` (`reg_hold_open`: cleaning, failed
syncs, two power losses) pass (3,492,614 and 1,413,101 distinct states,
against 2,995,473 and 662,935 with punches durable at once). This supports §R7.3's claim that
nothing depends on when a punch reaches the disk, at these bounds: an
undone punch brings back a freed region's header and records, which the
catalog does not name, whose `seq` is below the base's, and whose records
check under no later header.

### Index parts

`Regions.tla` can take parts. An `Index` record would name parts, each a
record in a cold region holding part of the catalog, instead of carrying
the catalog whole (`cat`): a change or close writes and syncs its parts
first (a cold-region write like `CopyBlob`), the open reads each part an
`Index` names as it reads metas, with the same header check and restart,
and a part's region is live while any `Index` in the base's log names it
(`FreeCat` and the writer open's keep set). The hold already covers a
failed `Index`: it names regions outside its own as a `MoveBlobs` does.
The mutations to add: free a part's region once the newest `Index` no
longer names it (round 4's §R7.1 says the base's first `Index` still
needs it), and a part written after its `Index`. Each `Index` would cost
one or two more record writes, so `MaxRec` rises by about two. (Round 7
models parts along these lines.)

## Round 3 (2026-12-21)

A review of round 2 reproduced its configs and accepted the model's
changes, with fixes to this entry. The draft's round 5 (PR #150) then
moved to tombstones (ABA-proof region headers); round 3 models them.

### The review's write-up items

- Two passes: the caveat is under "The refresh probe" and in round 2's
  draft change 2: two passes narrow the window and do not close it.
- `reg_r3_present_first`: its trace presents an empty set; under "The
  draft's refresh, round 4", with a new config that presents records.
- Depth: under "Results"; every depth is now given with its worker count.
- `FEval`'s `left` looks only at the view's last record and what the
  forward read found, where the draft says "the view holds a commit past
  that header's `prev_end`". It is kept, with the argument in a comment:
  records lie in slot order, so a commit of the view past the cut is the
  view's last record or is followed by one also past the cut; and a
  marker follows only a commit whose sync returned, which `prev_end`
  never falls before. So the only commit of the view that can lie past
  the cut is its last record. `NoHidden` (in every config) checks it:
  when a refresh presents after dropping markers past a cut, no commit
  under the view's header lies at or past the cut up to the view's last
  record. `reg_crash` passes with it (2,995,473 distinct states, depth
  113).
- `reg_hold_open_punchfail`: `reg_hold_open` with `PunchFail`, passes.
- `TailSure`'s comment: a writer that retries a failed tail punch, or
  overwrites the records, matches the model only if it does so before it
  writes anything else; the model makes the punch part of the change's
  completing step.

### Tombstones (the draft's round 5)

The draft's round 5 makes region headers ABA-proof: freeing a region
writes a tombstone over its header block (the next `seq`, a fresh nonce,
`head_seq`), syncs, then punches the rest; every header and tombstone
carries `head_seq`; and a refresh probes with one pass, opening again on
a `head_seq` above the view's `h` or on the in-progress change's `Index`
now checking, then re-reads its tail. The model has it as `Tomb` (the
writer) and `Probe5` (the refresh); `spec/tla/README.md` says how. Model
choices the draft leaves open: each free is a batch of one (a tombstone,
its own sync, the punch); a tombstone is written only while the writer
is idle between commits; a failed tombstone sync does not make the
writer leave its head region (as a failed `Blobs` sync does not); and a
writer open's frees are later steps of the writer, so a crash can fall
between them. Two places where the model is not the draft as written:
`h` is the in-progress header's `seq` when the open found a change in
progress, else the base's (draft change 7 below: the draft's other
definition, the highest `head_seq` in the vector, can differ); and
`ViewsCurrent` checks heads whose header was durable when the refresh
began, where the draft claims heads synced before the probe (step 3)
began, so a head synced during steps 1 and 2 is not checked.

The journal entry of the design lists what the model must check ("For
the model"); each item, with its config:

1. **Four positions, six header writes, a commit that survives the
   change.** `ShapeF1` is the design's hand trace: one record a region,
   heads at positions 0, 1, 2, 3, 1, 0, one failed commit whose tail
   punch fails. On tombstones (`reg_tomb_f1`, 12,828,667 distinct states, depth 162) it passes.
2. **Tombstones on free**: `Tomb`. A tombstone takes a header write, so
   these configs count them in `MaxHdr`.
3. **Dropped header and tombstone pages**: the model's `PageDrop` already
   drops any dirty page on a failed sync, headers included, visible until
   evicted, then the durable value.
4. **The round-5 probe**: `Probe5`. With no dropped pages and the
   model's fix to the probe (`FixIPHdr`, below), `ViewsSound` and
   `ViewsNoExcluded` hold on every tombstone config below. With dropped header pages and the probe as the draft writes it,
   `ViewsSound` fails, as the draft expects (`reg_tomb_asis_drophdr`,
   a 27-state trace, `traces/regions-tomb-asis-drophdr.txt`): a
   change's header sync fails; an open finds the change in progress and
   takes the base to that header's `prev_end`, leaving out a failed
   commit still in the page cache; the header's page is evicted, so the
   file's log is the base with that commit; the refresh reads forward
   only to `prev_end` and keeps a cut no header in the file makes. With
   `FixIPHdr` the refresh opens again there, and no `ViewsSound` violation with dropped pages turned
   up: `reg_tomb_ipdrop` (opens only while a change is in progress)
   stopped at depth 37 (6,842,396 distinct states); `reg_tomb_faults` stopped at depth 30, 19,427,632 distinct states. What the
   draft does claim with dropped pages, `ViewsNoExcluded` and
   `ViewsCurrent` (no view older than a head whose header was durable
   when the refresh began), is checked by `reg_tomb_reissue`
   (stopped at depth 32, 17,329,262 distinct states) as well.
5. **The old rule**: the hand trace with punched header blocks fails
   `ViewsNoExcluded` with two passes (`reg_f1_twopass`, a 70-state trace,
   `traces/regions-f1-twopass.txt`) and with one (`reg_f1_onepass`,
   a 56-state trace). Each pass falls to one free.
6. **§R5 step 6 on tombstones**: `reg_tomb_step6` (four positions,
   cleaning, opens only, so the writer frees and reuses during an open)
   passes (4,931,770 distinct states, depth 135); without step 6 (`reg_tomb_mut_nostep6`) it
   fails `ViewsSound` (a 22-state trace,
   `traces/regions-tomb-mut-nostep6.txt`): the freed position reads as a
   tombstone at step 6.
7. **Mutations**:
   - no `head_seq`: on the hand trace (`reg_tomb_f1_nohs`,
     a 57-state trace, `traces/regions-tomb-f1-nohs.txt`) the pass reads
     the tombstone of the freed head and learns nothing;
     on the lag shape (`reg_tomb_lag_nohs`, a 47-state trace,
     `traces/regions-tomb-lag-nohs.txt`) it fails `ViewsSound` as
     `reg_lag_tailsure` does; `reg_tomb_mut_nohs` (cleaning, so a freed
     head's position can be a cold region, at `reg_tomb_clean`'s bounds
     but six header writes) passes, 17,489,119 distinct states, depth 127: at those bounds
     no counterexample needs `head_seq` on a tombstone;
   - the rest punched before the tombstone's sync
     (`reg_tomb_mut_punchfirst`, `NoCorrupt`, a 34-state trace, `traces/regions-tomb-mut-punchfirst.txt`; the same bounds
     without the mutation, `reg_tomb_clean_drop`, passes, 62,152 distinct states);
   - the next `seq` ignoring tombstones (`reg_tomb_mut_seq`, a kill
     and a writer open with `SyncFail` and `PageDrop`): no counterexample,
     stopped at depth 33 (3,330,820 distinct states). The model does not
     show at these bounds why tombstones must count toward the next
     `seq`;
   - `reg_probe_nolen2`'s pattern, one length read before the pass, on
     tombstones (`reg_tomb_nolen2`, passes, 40,436,985 distinct states, depth 141).
8. **`TailSure` without tombstones**: `reg_lag_tailsure` fails
   `ViewsSound` (a 46-state trace, `traces/regions-lag-tailsure.txt`), a
   view left behind as the design said, but at three positions, not four:
   the writer, already in a later region before the refresh began, moves
   into a position the pass has read and frees the one the pass has not.
   Round 3 said round 2's `reg_alt_onepass_*` passed because they allowed
   three header writes where this takes four. That is wrong for
   `reg_alt_onepass_shape`: it has four (`MaxHdr` = 4, `NP` = 3, from
   `reg_twohop`). It passed because of `ShapeTwoHop`, which starts the
   refresh only while a change is in progress (its header synced, its
   `Index` not yet written), so the writer cannot already be in a later
   region when the refresh begins, the trace's first move.
   (`reg_alt_onepass_faults` has three.) The same shape on tombstones (`reg_tomb_lag`) passes
   (107,549 distinct states, depth 108).
9. **An open that finds a change in progress**: `reg_tomb_ip` (the open
   runs while a change's header is synced and its `Index` not written,
   then two refreshes) passes (17,441,379 distinct states, depth 136); without the in-progress
   `Index` check (`reg_tomb_ip_noidx`) it fails `ViewsCurrent`
   (a 28-state trace, `traces/regions-tomb-ip-noidx.txt`): the change
   completes, and its header's `head_seq` is the view's `h` itself.
10. Index parts: not modelled (round 2's note above stands).

Other configs on tombstones, each passing: `reg_tomb_base`
(1,160,514 distinct states), `reg_tomb_clean` (17,484,410), `reg_tomb_crash`
(5,828,182), `reg_tomb_hold_open` (9,318,933).

**A new finding: the in-progress `Index` check can be defeated.**
`reg_tomb_asis_iphdr` (`reg_tomb_crash` with the probe as the draft
writes it) fails `ViewsCurrent` (a 39-state trace,
`traces/regions-tomb-asis-iphdr.txt`). An open finds a change in
progress. The change then completes, and the writer
changes into a position the file grows to after the probe's length read,
and frees the region of the change the view knows as in progress: its
tombstone is written after the pass read that position, and its punch
removes the `Index`. Read after the pass, the `Index` does not check, no
value read has `head_seq` above `h`, and the refresh keeps a view the
file left before it began. The fix, on in every tombstone config
(`FixIPHdr`): read that position's header again with the `Index`, and
open again if it is no longer the in-progress header. With the fix
`reg_tomb_crash` passes. In that trace the writer changes region after a
kill and a writer open; round 3 said a trace with a live writer "was not
looked for". The round-3 review found one, and round 4 commits it:
`reg_tomb_asis_iphdr_live` (no crash, 7 records, `ShapeIP`, the probe as
the draft writes it) fails `ViewsSound` (a 41-state trace, 11,501
distinct states, depth 45, `traces/regions-tomb-asis-iphdr-live.txt`).
The writer completes the change, commits in the new region, grows the
file after the probe's length read and changes into the new position;
the pass reads the in-progress position before the writer frees it. The
refresh keeps region 0's log, which the file left before the refresh
began: no instant of the refresh had it (`ViewsSound`), not only a view
behind (`ViewsCurrent`). With `FixIPHdr` the same bounds pass
(`reg_tomb_iphdr_live`, 58,946 distinct states, depth 92).

The order matters. The model reads the in-progress `Index` and the
in-progress header in one atomic step (`FEval`), which reads the header
after the `Index` as much as before it. The rule that works is: read the
header again, **after** the `Index`. Read before it, a writer that
completes the change, frees the region and punches the `Index` between
the two reads defeats it; round 4's `FixIPHdr2` splits the reads into
steps and checks this (below).

**`head_seq` and `high_seq` across a writer crash.** A `seq` can be
issued again, as §R8.3 says: a header whose sync failed, whose page was
dropped and evicted, leaves no trace in the vector or in any `Index`'s
`high_seq`, and the next writer open issues its `seq` again. A reader
can have taken that header as its view's in-progress change, so `h` is
that `seq`. A head the reopened writer then writes with the same `seq`
has `head_seq` equal to `h`, not above it, and the in-progress `Index`
check looks for the old header's `Index`. So the `head_seq` condition
alone misses it; `FixIPHdr` does not, since the in-progress position no
longer holds the view's header (the dropped page was evicted, whether
or not the new head lands there). `reg_tomb_ipdrop` (a kill, a writer
open, `SyncFail` and `PageDrop`, the reader's open only while a change
is in progress) checks `ViewsSound` and `ViewsCurrent` with this case
in its bounds, and found no violation to depth 37 (stopped). That is
the argument's only support: the run was stopped, nothing shows it
reached a reissued `seq`, and with two positions the new head can only
land at the in-progress position; without `FixIPHdr` the evicted header alone already
fails (`reg_tomb_asis_drophdr`, above). A `seq` issued again with
another nonce matters only where the reader compares `seq` alone, which
is the `head_seq` condition.

## Round 4 (2026-12-21)

A review of round 3 accepted it with fixes (Part A, below). The draft's
round 6 (PR #150) then dropped the assumption that a read of a header
block is atomic against a write of it (§R2.8), and added two rules to
§R8.2's probe: a byte comparison that reads a block again, and the
"header the view holds is gone" conditions for a `seq` issued again.
Round 4 models these and round 7's fix for this entry's finding R1 (the
in-progress header read again after its `Index`). Round 7's text was not
available to this round; its rules are modelled as the task stated them.
Every depth below is with 4 workers. Configs are in `tools/gen.py`'s
round-4 block; each has `TB6` on (`Tomb`, `Probe5`, `MixedRead`,
`Probe6`, `FixIPHdr2`, `FixRetrySame`) unless its name or the text says
otherwise. Round 5 replaced `FixRetrySame`, which no writer can build, and
re-ran these configs ("Round 5", below); the numbers in this section are
round 4's.

### The review's write-up items

1. The in-progress `Index` check falls with a live writer too:
   `reg_tomb_asis_iphdr_live` fails `ViewsSound` (depth 45) and
   `reg_tomb_iphdr_live`, with `FixIPHdr`, passes (58,946 distinct
   states, depth 92); under "Tombstones", below.
2. `FixIPHdr` reads the `Index` and the header in one step; the rule is
   to read the header again after the `Index` (item 3 of the next list
   checks the other order).
3. The journal index row no longer says the fix closes the dropped-header
   and repeated-`seq` cases.
4. `reg_alt_onepass_shape` has four header writes; it passed because of
   `ShapeTwoHop` (corrected under "Tombstones" item 8 and in "Draft
   changes").
5. `expected.txt` marks with `stopped` the configs no run has finished;
   `./run.sh all` skips them unless `RUN_STOPPED=1`. Marked: the six V6
   configs the file already listed as stopped and `zeros_close`, and
   `reg_clean_reopen`, `reg_readers`, `reg_reissue`, `reg_tomb_faults`,
   `reg_tomb_reissue`, `reg_tomb_ipdrop`, `reg_tomb_mut_seq`.

### Mixed header reads (§R2.8)

`MixedRead` gives a header write a window, from the writer step that
writes the slot to the writer's next step. A read of that slot in the
window may return a mix: `-h` for the write of header `h`, which does not
check and equals no other value, so two mixes compare equal only when
they are of the same write (one value per write, not per position, so
the model never takes two writes' mixes as equal). An operation that
starts in the window may present the log as it was before the write.
The open's vector and step 6, the probe and the in-progress header's
re-read take mixes; every other header read in the model already reads
the new value, the answer §R2.8 gives a mix there.

`Probe6` is round 6's probe: a read that does not check and whose bytes
differ from the view's vector there (zeros past its length) is read
again, up to three times, then the refresh opens again; the probe's
values go into the view's vector; and the gone checks (a) and (b) below.

1. **The round-6 review's trace cannot occur as drawn; its hazard can.**
   The trace needs a free position B before A when the writer changes
   into A. §R6.3 takes the lowest free position, so B must be freed after
   A's header is written, and its tombstone then carries `head_seq` at
   least A's `seq`, above `h`: the probe's read of B opens again. The
   same hazard is reached with the writer's next head past the probe's
   length read instead (`ShapeMix`, three positions, one record a
   region): the view is region 0's log, opened when the file had one
   region; a commit X fails and survives the change into position 1 (A,
   so a growth position when the view's vector was read; the tail punch
   fails); a refresh's forward read finds X; the probe reads the length
   (two positions); the writer grows to position 2, changes into it, and
   writes A's tombstone while the probe reads A. Round 5's probe takes
   the mix as free (`reg_r6_mixed_asis`, which has `Probe6` off: that
   also turns off the gone checks (a) and (b) and step 6's update of the
   view's vector, not only the re-read; `reg_r6_mut_hdronly` isolates
   the re-read. It fails `ViewsCurrent`, depth 33;
   `reg_r6_mixed_asis_excl`, `ViewsNoExcluded` checked alone, fails it,
   depth 35). The narrower rule, read again only where the vector held a
   header that checks, fails the same way (`reg_r6_mut_hdronly`,
   `ViewsCurrent`, depth 33; `reg_r6_mut_hdronly_excl`,
   `ViewsNoExcluded`, depth 35, `traces/regions-r6-mut-hdronly.txt`):
   the vector held zeros at A. This confirms the design's claim about
   the narrower rule for a growth position. The torn-header case (the
   vector read after a power loss) was not run. Round 6's rule passes
   (`reg_r6_mixed`, 78,957 distinct states, depth 155).
2. **A finding: a change's retry overwrites its own header.** §R2.8
   rests on "a header block is written only to a region that is not in
   use". A change's retry (§R6.3: "retried ... at the same position",
   with "`seq` one more again, and a fresh `nonce`") writes a new header
   over the change's own header, which may be synced: the header's sync
   returned and the `Index` sync failed. An open that reads the block
   during that write reads a mix, takes the base as the newest head, and
   presents the base's log past `prev_end`, with a commit the synced
   header excludes (`reg_r6_retry_asis`, opens only, `ViewsNoExcluded`,
   depth 21, `traces/regions-r6-retry-asis.txt`). Step 6 does not help:
   both reads fall in the same write and return the same mix. With
   `ViewsSound` checked it fails earlier (depth 19), on a retry over a
   header whose sync failed; there the same view arises when that
   header's page is dropped and evicted, which the draft concedes. A fix
   the model checks, `FixRetrySame`: a retry at the change's position
   whose header is still there writes that header's bytes again (same
   `seq` and `nonce`), so a read that overlaps it returns those bytes.
   `reg_r6_retry` passes with every invariant, `ViewsSound` included
   (11,581,246 distinct states, depth 142). Rewriting the same bytes
   breaks round 5's "every write to a header block carries a `seq` above
   every one written before it" for that block, if a tombstone was
   written between the attempts; the model found nothing that depends on
   it. A retry whose header was dropped and evicted writes a new header,
   as now; the block then holds an older value, not the change's. The
   writer open's retry at an in-progress position is the same case
   (`RetryHdr` covers both). Every other round-4 config has the fix on.
   Round 5: `FixRetrySame` read the page cache in the same step as the
   write, which no writer can do; the buildable form, the header written
   again from memory, fails (`reg_r6_hsb_mem`), and so does the draft's
   round-8 rule. See "Round 5".
3. **§R5 step 6 with mixed reads**: `reg_r6_mixed_step6` (opens only,
   four positions, cleaning, so the writer frees and reuses during an
   open, and a read at either of step 2's and step 6's reads can be
   mixed) passes, 23,899,706 distinct states, depth 188.

### A `seq` issued again (§R8.2 step 4, second bullet)

`ShapeReissue`: two positions, one record a region. Regions 0 and 1 are
each left after a failed commit; region 0 is freed (tombstone); the
change into it writes a header whose sync fails, with `PageDrop`; a
reader opens only while a change is in progress, so its `h` can be that
header's `seq`; the writer is killed, the page evicted, and the next
writer's open issues the `seq` again, with a new nonce, at position 0
(the lowest free). The refresh starts once that writer has written its
head. `reg_r6_reissue_reach` checks `NoReissueSeen` (no head has the
`seq` of a view's in-progress header with another nonce). Round 4
reported it failing at depth 21; that state lay outside `ShapeReissue`
(TLC checks an invariant on a state before the constraint prunes it), so
it did not show the shape reaches the case. Round 5 checks
`ShapeReissue => NoReissueSeen` (`ReissueWitness`), which fails with a
29-state trace inside the shape: header 5, issued again with header 4's
`seq` and a new nonce, at position 0. The bounds reach a reissued `seq`
that a view holds.

| config | conditions | result | distinct | depth |
|---|---|---|---|---|
| `reg_r6_reissue` | (a), (b), round 7's re-read | pass | 29,192,872 | 213 |
| `reg_r6_reissue_nogonea` | (b), re-read | pass | 29,192,872 | 214 |
| `reg_r6_reissue_nogoneb` | (a), re-read | pass | 29,192,872 | 214 |
| `reg_r6_reissue_ipre` | re-read only | pass | 29,192,872 | 214 |
| `reg_r6_reissue_r6` | (a), (b) | pass | 29,178,211 | 214 |
| `reg_r6_reissue_a` | (a) only | pass | 29,178,211 | 214 |
| `reg_r6_reissue_b` | (b) only | `ViewsSound` | 1,719,614 | 40 |
| `reg_r6_reissue_asis` | none (round 5) | `ViewsSound` | 1,290,309 | 38 |

(Four runs at a time, then three; times are run stats only: 27 and 22
minutes.) The identical counts say that, with round 7's re-read, neither
(a) nor (b) ever decides a refresh here; without it, (a) alone does all
the work. (b) alone fails on the in-progress header evicted before any
reissue (round 3's `reg_tomb_asis_drophdr` case), which (a)'s
in-progress half catches. `reg_r6_reissue_asis` fails after the reissue:
the probe takes the new head, whose `head_seq` equals `h`, and nothing
else opens again.

No config here reaches a case that only (b) catches. With two positions
the reissued head lands at the in-progress position, which (a) sees. At
another position, under §R6.3's lowest-free rule, the next writer must
find a free position below the in-progress one that was not free when
the failed header was written. The ways the model offers to make one, a
tombstone written after the failed header, consume a `seq` above it (the
next head's `seq` is then above `h`, and `head_seq` opens again), or
need further dropped and evicted pages. The draft's own path moves the
head through `ENOSPC`'s retry at another position, which the model does
not have. So (b) stays argued, not shown; the repeated-`seq` case itself
is now reached, at the same position, and covered by (a) and by round
7's re-read each alone.

### Round 7's fix for R1, in its own steps

`FixIPHdr2` reads the in-progress `Index` after the probe, then that
position's header, each in its own step, so writer steps can fall
between. On the live writer's bounds (no crash, 7 records, `ShapeIP`)
it passes (`reg_r7_iphdr_live`, 454,958 distinct states, depth 170). The
header read before the `Index` (`MutIPHdrFirst`) fails `ViewsSound`
(`reg_r7_iphdr_first`, depth 46, `traces/regions-r7-iphdr-first.txt`):
the header read finds the in-progress header; the change completes, its
region is freed and its `Index` punched; the `Index` read then does not
check. With mixed reads, a mixed re-read of the header is a header that
changed: the refresh opens again (conservative, as §R2.8 says for every
read outside the probe). `reg_r7_iphdr_live` has `MixedRead` on.

### The open's `head_seq` as a bound (round 6's minor finding 1)

Round 7's text was not available, so the rule is modelled as the task
gave it (`HSBound`): an open records the highest `head_seq` in its
vector and a position that holds it, when that is above the view's `h`;
while the probe takes the same value at that position, a value with
`head_seq` up to the bound does not open again. `ShapeHSB` makes one:
three positions; the change into a growth position writes a header whose
sync fails and whose page is dropped; region 0's tombstone then carries
that header's `seq` as `head_seq`; the reader opens after the page is
evicted, so its vector holds the tombstone and not the header. Round 4
reported `reg_r6_hsb_reach` failing `NoBound` at depth 26, on a state
outside `ShapeHSB`; round 5's `BoundWitness` (`ShapeHSB => NoBound`)
fails with a 28-state trace inside it: an open carries a bound.
`reg_r6_hsb` passed (no crash, one refresh, 85,193,020 distinct states,
depth 232). On the live writer's bounds, R1's case, `reg_r6_hsb_live`
has the same 454,958 states as `reg_r7_iphdr_live`: without dropped
pages no value in an open's vector has `head_seq` above its `h`, so no
view there carries a bound, and the config says nothing about the bound.
`NoBound` failing shows only that a view carries one, not that the bound
ever decides a refresh; round 5 adds that check (`BoundDecidesWitness`).
Argued: a value with `head_seq` in
(h, bound] can come only from a writer that did not know the bound's
value, and a writer's next head is above every `seq` it knows, the
bound's tombstone's `seq` included, which is above the bound.

### The headline configs on round 6's and 7's rules

| config | as | result | distinct | depth |
|---|---|---|---|---|
| `reg_r6_crash` | `reg_tomb_crash` | pass | 50,262,891 | 249 |
| `reg_r7_iphdr_live` | the live-writer finding-1 config | pass | 454,958 | 170 |
| `reg_r6_f1` | `reg_tomb_f1` (`ViewsNoExcluded`, `ViewsCurrent`) | pass | 384,423,114 | 197 |
| `reg_r6_drophdr` | `reg_tomb_asis_drophdr`'s bounds | stopped at the 45-minute cap, no violation | 59,321,710 (10,919,685 queued) | 36 |
| `reg_r6_f1_nohs` | mutation | `ViewsNoExcluded` | 96,427 | 57 |
| `reg_r6_mut_punchfirst` | mutation | `NoCorrupt` | 106,272 | 34 |
| `reg_r6_mixed_step6` | `reg_tomb_step6` | pass | 23,899,706 | 188 |
| `reg_r6_np4` | unshaped, 4 positions, 1 record a region, 6 headers | pass | 5,669,464 | 232 |

Every config has `TB6` on, `FixRetrySame` included; it matters only
where `SyncFail` is on (`reg_r6_f1`, `reg_r6_drophdr` and the two
mutations). Several ran at once; times are run stats only.
`reg_r6_np4` is the coverage config the review asked for: every passing
`Probe5` config without a shape had three positions but
`reg_tomb_step6`.

### Does the tombstone design hold?

Yes, at every bound run, with non-atomic header reads and round 6's and
7's rules, given one change outside the tombstone design. No config
with tombstones, `head_seq`, the one-pass probe with its byte
comparison, gone check (a) and round 7's re-read fails any invariant:
`reg_r6_crash`, `reg_r7_iphdr_live`, `reg_r6_mixed`, `reg_r6_mixed_step6`,
`reg_r6_np4`, the reissue configs and `reg_r6_hsb` pass, and so does
the design's hand trace (`reg_r6_f1`, 384,423,114 distinct states); the
dropped-header configs (`reg_r6_drophdr`, `reg_r6_ipdrop`) were stopped
at their caps with no violation. The tombstone mutations still fail
(`reg_r6_f1_nohs`, `reg_r6_mut_punchfirst`). Nothing here refutes the
owner's choice 5.

The one change: a change's retry must not write a new header over the
change's own (finding 1 under "Draft changes", round 4). That hazard
comes from §R6.3's retry and §R2.8's mixed reads, not from tombstones;
it would exist with punched headers too. Every passing round-4 config
has the model's fix for it on (`FixRetrySame`). Round 5 found that fix
unbuildable and re-ran these configs with a buildable rule; its answer
is under "Round 5", "Does the design hold?".

### Part C: the long runs on the PageDrop claim

Each capped at 75 minutes, 4 workers, one Part C run at a time (other
runs of this round shared the machine, and so did other work).

- `reg_r6_ipdrop` (round 3's `reg_tomb_ipdrop`, a kill, a writer open,
  `SyncFail` and `PageDrop`, the open only while a change is in
  progress, now with round 6's and 7's rules): stopped at the cap, no
  violation, depth 54, 104,810,197 distinct states, 7,517,056 queued.
  Load average 7 at its start; other work raised it to about 290 in its
  last minutes. Round 3's run on the older rules stopped at depth 37.
- `reg_tomb_faults` (round 3's rules, `SyncFail`, `PageDrop`,
  `PunchFail`): stopped at the cap, no violation, depth 38,
  124,119,439 distinct states, 17,984,617 queued. Load average 261 at
  its start, from other work, falling to about 20 by its end; round 3's
  run stopped at depth 30.

Neither run finished, so the draft still cannot claim `ViewsSound` with
dropped header pages on these runs alone: no violation to depth 54 and
38.


## Round 5 (2026-12-22)

A review of round 4 accepted it with fixes. Its main finding: round 4's
`FixRetrySame` read the page cache in the same atomic step as the write
(it rewrote the header only if the block still held it at that instant),
which no writer can do. A real writer writes from memory, or reads back
and then writes, and an eviction can fall in between. The draft's round
8 (on its own branch, pushed during this round) replaces the retry rule;
round 5 models it, finds that its live-writer half still fails, and
checks a fix. Every run below has 4 TLC workers; the machine was shared,
with load averages from about 5 to 340 from other work, so times are
run stats only. For a failing config the number given is the length of
the counterexample trace (states); TLC's reported search depth at the
violation can be larger, and with several workers the first violation
found can differ between runs.

`TB6` is now `Tomb`, `Probe5`, `MixedRead`, `Probe6`, `FixIPHdr2`,
`RetryIdx` and `RetryMove`; `FixRetrySame` is gone from the model.

### The retry from memory fails

`MutRetrySameMem` is the buildable form of `FixRetrySame`: the change's
last header written again from memory over whatever the page cache
holds. Under `ShapeHSB` with four header writes (the review's scratch
run, rebuilt in the model) it fails `ViewsCurrent` (`reg_r6_hsb_mem`, 41
states, `traces/regions-r6-hsb-mem.txt`): header 3 at growth position 2
fails its sync and its page is dropped; region 0's tombstone (`head_seq`
3) is written; header 3's page is evicted; a reader opens with `h` = 2
and the bound 3 at position 0; the retry writes header 3 again, and its
sync returns; the refresh's probe takes the tombstone unchanged, the
bound applies, and header 3's `head_seq` 3 is not above it. The view
stays behind a synced head. Rewriting a header with the same `seq`
brings back a value a reader may have seen vanish.

### Round 8's rule (`RetryIdx`)

As the draft's round 8 gives it (§R6.3, §R6.4 step 1):

- a change whose header's sync returned and whose `Index` write or sync
  failed writes and syncs the `Index` again, and no header;
- a change whose header write or sync failed writes a new header (`seq`
  one more, a fresh nonce) at the same position;
- a writer open that finds a change in progress completes it at another
  position (the lowest free, or growth), with the in-progress header's
  `prev_*`, and holds the in-progress position until a change completes.

The round-7 review proposed a different writer open: sync the file,
read the header back, and continue from the `Index` if it is the same.
Round 8 rejects it for the reason the model shows: `MutOpenReadBack` fails `PunchSafe`
(`reg_r6_orb_drop`, 12 states, `traces/regions-r6-orb-drop.txt`). The
header's sync fails and drops its page; the writer is killed; the open's
sync does not write a dropped page, and the read-back reads it from the
page cache unchanged, so the change completes on a header that is not
durable, and the writer frees the durable base. No read through the page
cache tells a durable header from a dropped page not yet evicted.

1. **Finding: the live writer's new header can overwrite a synced
   header.** Round 8 argues that after a failed header sync the old
   header H(s) "was not synced", so a reader's mixed read of the retry
   presents no commit "that a header synced before the read excludes".
   But a header is synced once any sync that covers it returns, not only
   its own: if the failed sync did not drop its page, the next sync in
   the file writes it, as §R6.4 says of a failed record. The writer
   cannot tell, since it cannot tell whether the page was dropped.
   `reg_r6_retry_r8` (round 8's rule, opens only) fails
   `ViewsNoExcluded` (30 states, `traces/regions-r6-retry-r8.txt`):
   header 3's own sync fails; the writer frees region 0, and the
   tombstone's sync, which returns, writes header 3; the retry writes
   header 5 over it; an open reads the block mixed at both step 2 and
   step 6, takes region 1 as the newest head, and presents commit 4,
   which header 3 excludes. This is round 4's retry finding again,
   through a header whose own sync failed and a later sync that
   returned. Round 8 concedes the narrower case, a failed sync that
   wrote the header's page anyway; the later sync is the case its
   argument misses. (If the draft means "its own sync returned" by
   synced, its claim holds here, the model's `ViewsNoExcluded` is
   stronger than it, and the reader is presented a commit that a durable
   header, covered by a sync that returned, excludes.) Holding back
   other syncs until the retry would not close it, by the narrower case.
2. **The model's fix, `RetryMove`**: the live writer, too, retries a
   change whose header write or sync failed at another position, never
   over its own header, and holds the position it leaves until a change
   completes (then a tombstone, as after `ENOSPC`). That is round 8's
   writer-open rule applied to the live writer, and §R2.8's premise ("a
   header block is written only to a region that is not in use") then
   holds for every header write but tombstones. The cost is a region in
   use per failed header attempt until the change completes; round 8's
   "repeated failures do not consume regions" no longer holds for header
   failures (it still does for `Index` failures). `reg_r6_retry`
   (`RetryIdx` and `RetryMove`) passes `ViewsNoExcluded` and
   `ViewsCurrent`, and `ViewsSound` too, which round 8's rule gives up
   (item 3): 30,963,901 distinct states, depth 140. With no header
   written over a change's own, a mixed read is only ever of a free
   region's block or a tombstone's.
3. **`ViewsSound` under round 8's rule.** Round 8 concedes that a read
   of the new header may mix with the unsynced old one;
   `reg_r6_retry_sound` (round 8's rule, `ViewsSound` checked) fails it
   (19 states, `traces/regions-r6-retry-sound.txt`), the view a dropped
   and evicted header gives. Item 1 is the part the concession does not
   cover.
4. **A model check refined.** Round 8's writer open leaves a second
   change header in the file: the in-progress one, durable once the
   open's sync writes it, and the new one with the same `prev_*`. Round
   4's `ViewsCurrent` counted every durable head with a `seq` above the
   view's base as one the view must not lag, and `reg_r6_crash` failed
   it (37 states, `traces/regions-r6-crash-superseded.txt`) on a view
   whose `h` is the new header's `seq`: the superseded header's log is
   the base to the same `prev_end`, the view the reader holds. The
   model's `DurHeads` now leaves out a head whose `Index` does not check
   and which is not the newest head. This is the model's check, not the
   design's rule.

Where round 8's text and the model differ: round 8 writes the `Index`
again with the same bytes from memory, `high_seq` included, which can be
stale; the model's retried `Index` is by default a new record with the
writer's current `high_seq`. `IdxSame` is round 8's form (the attempt's
`Index` record again, from memory, over whatever the cache holds); with
it `reg_r6_retry` (18,359,460 distinct states, depth 139),
`reg_r6_mixed` (67,151, 153), `reg_r6_hsb` (17,922,373, 226) and
`reg_r6_reissue` (1,803,370, 213) pass every invariant, so the stale
`high_seq` breaks nothing at these bounds. Round 8's writer open takes
"the lowest [position] whose header block is a tombstone or does not
check, or else the growth position"; the model's open takes the lowest
position not in use, and a position whose header checks and that the
catalog does not name is in use (held) until a change completes: the
same set at these bounds. Of round 8's item 17: `reg_r6_retry_asis`'s
bounds are `reg_r6_retry_r8` (fails) and `reg_r6_retry` (passes);
`reg_r6_hsb`'s with four header writes pass (`reg_r6_hsb4`, 130,483,
219; with four, a failed header cannot be retried at all), and with six
and round 8's rule alone `reg_r6_hsb_r8` passes (68,205,079, 229)
(`ShapeHSB` lets a reader open only while header 3's block reads zeros,
which keeps `reg_r6_retry_r8`'s path out); `reg_hold_open`'s bounds with
`PageDrop` pass with `RetryMove` (`reg_r6_hold_open`), and with round
8's rule alone `reg_r6_hold_open_r8` passes too (43,877,932 distinct
states, depth 33). Both have `Readers = {}`, as `reg_tomb_hold_open`
does, so the reader invariants (`ViewsSound`, `ViewsNoExcluded`,
`ViewsCurrent`, `QuietOpen`, `NoCorrupt`, `NoHidden`, the blob checks)
hold trivially there; they check the writer's side only. Item 17's
third mutation (the writer open takes the lowest region its catalog does
not name, a held cold region included) was not modelled in round 5;
round 6 adds it (`reg_r6_hold_unnamed`).

### The bound

The review found that the bound was never shown to decide anything:
`reg_r6_hsb_live` has exactly `reg_r7_iphdr_live`'s states, and
`NoBound` failing shows only that a view carries one. Round 5:

- `BoundDecidesWitness` (`ShapeHSB => NoBoundDecides`) fails in
  `reg_r6_hsb`'s space (37 states): a refresh with no new records
  presents while the bound applies and the probe took a value with
  `head_seq` above `h` (the tombstone), where without the bound it would
  open again. So the bound
  is load-bearing there, and `reg_r6_hsb` (`RetryIdx` and `RetryMove`,
  six header writes, the review's shape) passes every invariant:
  21,258,464 distinct states, depth 226. That is the config where the
  bound is load-bearing.
- A refresh now drops the bound when the probe takes another value at
  its position (§R8.2 step 6); round 4 kept it.
- "For the model" item 16, the bound without its position check
  (`MutHSBNoPos`, `reg_r6_hsb_nopos`, `ShapeHSB` with a kill and a
  writer open), fails `ViewsCurrent` (44 states, `traces/regions-r6-hsb-
  nopos.txt`): header 3 and region 0's tombstone (`head_seq` 3) both
  have their pages dropped; a reader opens with the bound 3 at position
  0; the tombstone's page is evicted; the writer is killed, and the
  writer open, which sees neither, issues `seq` 3 again at position 2
  and syncs it. Without the position check the bound still applies and
  the view stays behind that head; with it, position 0 holds header 1,
  not the tombstone, and the refresh opens again. The same bounds
  without the mutation (`reg_r6_hsb_crash`) pass: 308,699,328 distinct
  states, depth 232.
- `reg_r6_hsb_live` is kept and says nothing about the bound (no view
  there carries one); the journal's round-4 "passes where it applies" is
  withdrawn.

### Re-runs with `RetryIdx` and `RetryMove`

Each with `RetryIdx` and `RetryMove`; round 4's numbers (with
`FixRetrySame`) in the last column. `RetryMove` changes where a retry
lands, so a space can grow or shrink.

| config | result | distinct | depth | round 4 |
|---|---|---|---|---|
| `reg_r6_retry` (every invariant) | pass | 30,963,901 | 140 | 11,581,246 / 142 |
| `reg_r6_mixed` | pass | 71,462 | 154 | 78,957 / 155 |
| `reg_r6_mixed_step6` | pass | 23,899,706 | 188 | the same |
| `reg_r6_hsb` | pass | 21,258,464 | 226 | 85,193,020 / 232 |
| `reg_r7_iphdr_live` | pass | 454,958 | 170 | the same |
| `reg_r6_hsb_live` | pass | 454,958 | 170 | the same |
| `reg_r6_crash` | pass | 69,281,149 | 249 | 50,262,891 / 249 |
| `reg_r6_np4` | pass | 5,669,464 | 232 | the same |
| `reg_r6_reissue`, `_nogonea`, `_nogoneb`, `_ipre` | pass | 2,404,936 | 213 | 29,192,872 / 213-214 |
| `reg_r6_reissue_r6`, `_a` | pass | 2,403,894 | 213 | 29,178,211 / 214 |
| `reg_r6_f1` (`ViewsNoExcluded`, `ViewsCurrent`) | pass | 207,398,939 | 194 | 384,423,114 / 197 |
| `reg_r6_hsb_crash` | pass | 308,699,328 | 232 | new |
| `reg_r6_hold_open_r8` (no readers) | pass | 43,877,932 | 33 | new |
| `reg_r6_hold_open` (no readers) | pass | 34,095,915 | 33 | new |

Mutations and as-is configs, each failing as before (trace length in
states): `reg_r6_retry_asis` `ViewsNoExcluded` 21; `reg_r6_mixed_asis`
`ViewsCurrent` 33 (`_excl`: `ViewsNoExcluded` 34); `reg_r6_mut_hdronly`
`ViewsCurrent` 33 (`_excl` 34); `reg_r7_iphdr_first` `ViewsSound` 43;
`reg_r6_f1_nohs` `ViewsNoExcluded` 57; `reg_r6_mut_punchfirst`
`NoCorrupt` 34; `reg_r6_reissue_b` `ViewsSound` 40;
`reg_r6_reissue_asis` `ViewsSound` 38. The traces committed for these in
round 4 are round 4's; this round's runs fail the same invariants by
traces of about the same length (with several workers TLC can report a
different counterexample).

The reissue set shrank from about 29 million states to 2.4 million: with
two positions a header failure retried under `RetryMove` has no other
position (position 1 is the base and there is no growth), so the live
writer's retry paths are gone, and the `seq` is issued again only
through a kill and a writer open after the failed header's page is
evicted. `ReissueWitness` still fails inside the shape (29 states), so
the case is reached. Its conclusions about (a), (b) and round 7's re-
read are unchanged (the four configs with round 7's re-read have equal
counts, as do `_r6` and `_a`; `_b` and `_asis` fail).

Not re-run this round: `reg_r6_drophdr` and `reg_r6_ipdrop` (round 4
stopped them at their caps; the task excluded them), and
`reg_tomb_faults`.

### The review's other items (Part B)

1. The reachability witnesses now carry their shapes (`ReissueWitness`,
   `BoundWitness`): TLC checks an invariant on a state the constraint
   then prunes, so round 4's `NoReissueSeen` (21) and `NoBound` (26)
   failed outside their shapes. Inside: 29 states (header 5, issued
   again with header 4's `seq`, at position 0) and 28. The round-4 text
   is corrected in place.
2. The bound: above.
3. Mixed reads are given only at `OHdr`, `OS6`, `FProbe` and `FIpHdr`.
   The README now says which other reads would answer differently with a
   mix where the reader already holds the new value (`FHdr`, `OMeta`'s
   re-read: a needless reopen or restart; `BHdr`: a needless `Evicted`
   that `BlobQuiet` would report), and that these are not explored.
4. `reg_r6_mixed_asis` has `Probe6` off, which also turns off the gone
   checks and step 6's vector update; said where it is described.
5. `FPres` drops the bound as §R8.2 step 6 says.
6. The run cited for `HSBound` with a kill and two refreshes, which had
   no config, is no longer cited; `reg_r6_hsb_crash` is the config for
   the kill and writer open (one refresh).

### Does the design hold?

The answer turns on what "synced" means for a header. A header can be
*durable*, on the disk because some sync that covered its page returned
(its own, or a later sync of anything in the file), without its *own*
sync having returned. The writer knows only the second; a reader cannot
tell either. The model's `ViewsNoExcluded` takes the first: no operation
presents a commit that a durable header excludes. Read with the second,
round 8's claim holds in the trace below, and the model's check is
stronger than the draft's. The owner settled it as the first, durable
(the draft's choice 13, merged in its round 9), which is the model's
reading.

**With round 8's rule as written: no.** Its live retry after a failed
header write or sync writes a new header at the same position, over a
header that a later sync may have made durable; an open reads that write
mixed and presents a commit the durable header excludes
(`reg_r6_retry_r8`, `ViewsNoExcluded`). Nothing here fails because of
tombstones, `head_seq`, the probe or the bound: it is the retry finding
of round 4 again, through a door round 8 left open. Round 8's writer
open (another position) shows no failure at the bounds run, and where no
header sync fails round 8's rule is the model's: `reg_r6_crash` (kills
and power losses, no failed syncs) passes, and so do `reg_r6_hsb_r8`,
whose shape keeps the failing path out, and `reg_r6_hold_open_r8`
(which has no readers, so its reader invariants hold trivially; it
checks the writer's side: `WriterReopens`, `Durable`, `PunchSafe`).

**With the model's fix (`RetryMove`, a header failure retried at another
position too): yes, at every bound run to the end.** With a buildable
retry rule and the bound on, tombstones, `head_seq`, the byte-comparison
probe with gone check (a), round 7's re-read after the `Index`, and the
bound with its position check hold every invariant checked:
`reg_r6_retry` (`ViewsSound` included), `reg_r6_mixed`,
`reg_r6_mixed_step6`, `reg_r6_hsb` (where the bound decides refreshes),
`reg_r7_iphdr_live`, `reg_r6_crash`, `reg_r6_np4`, the reissue set, the
`_idxsame` configs, `reg_r6_hsb4`, `reg_r6_hold_open` (a failed
`MoveBlobs`, kills, writer opens and a power loss, with `PageDrop`; no
readers, so the writer's side only),
`reg_r6_hsb_crash` (the bound with a kill and a writer open) and the
design's hand trace (`reg_r6_f1`, 207,398,939 distinct states). Two
round-4 runs were not re-run (`reg_r6_drophdr`, `reg_r6_ipdrop`), so
the dropped-header claims rest on bounded, unfinished runs as before. The mutations fail as before.

What the bound needs, shown: its position check (`reg_r6_hsb_nopos`,
item 16), and that no header is written twice with one `seq`
(`reg_r6_hsb_mem`, the retry from memory). Round 8 states the second;
`RetryMove` keeps it.


## Round 6 (2026-12-22)

Round 5's review accepted it with fixes. The design's PR (#150) has
since merged, with round 9 of the draft: the owner chose the moved retry
(choice 13), so a failed header write or sync is retried at another
position (§R6.3, "Held positions", "The cap", "Why another position";
§R6.4 step 1; §R7.6). This round:

- checks the model's `RetryMove` against the merged text;
- runs "For the model" items 17 (its third mutation), 18, 19 and 20;
- fixes round 5's write-up.

Every run has 4 TLC workers. The machine was shared, with load averages
from about 14 to 350 from other work and its swap nearly full at times,
so times are run stats only. For a failing config the number is the
length of the counterexample trace in states.

### `RetryMove` against the merged draft

The merged §R6.3 takes a header failure's retry position by §R6.4
step 1's rule. That position is the lowest free position (§R7.2) that
the writer does not hold and whose header block is a tombstone or does
not check, or else growth. A live writer applies the rule within its
free set. A first attempt (§R6.3 step 1) takes the lowest free position
whatever its block holds. §R7.3 allows that: a region whose tombstone
failed is free to the writer, and the next use overwrites the old header
it may show again.

Round 5's model took `Min(FreePos)` for the retry too, with no check of
the block. Its held positions were in use, so they were never free. The
model now follows the draft (`ChangePos`):

- while the writer holds a position for one of the change's header
  attempts, the change's next header goes to the lowest free position
  whose block reads a tombstone or zeros, or else to growth;
- `w.hp` records those held positions. They are held at a failed header
  sync, and at a writer open's in-progress position;
- the writer open's free set already leaves out every region whose
  header checks (round 5), so for the open the two rules agree.

The new rule differs from round 5's only when a free position shows a
head header that checks. That happens after a tombstone's sync failed
and its page was dropped and evicted, so only configs with `PageDrop`
can see it. `reg_r6_hsb4` has the same count as in round 5 (130,483,
depth 219). `reg_r6_reissue` has the same count too (2,404,936, depth
214; round 5 gave 213, and at 4 workers the reported depth can differ
by one).

`reg_r6_hsb` still passes, with about half round 5's states: 11,026,446
distinct, depth 226, against round 5's 21,258,464. Under `ShapeHSB`, a
tombstone's page can be dropped and evicted before a header failure's
retry. Round 5's model then wrote the retry over the old header that
the evicted page showed again; the rule now skips that position. The
witnesses still fail inside the smaller space: `BoundDecidesWitness` in
37 states and `BoundWitness` in 28. So the bound still decides
refreshes there.

Configs without `PageDrop` cannot reach the difference, and their round-5
results stand: `reg_r6_retry`, `reg_r6_crash`, `reg_r6_f1`,
`reg_r6_mixed`, `reg_r6_mixed_step6`, `reg_r6_np4`, `reg_r7_iphdr_live`,
`reg_r6_hsb_live` and the mutations among them. Configs without
`RetryMove` do not use the rule (`reg_r6_hsb_r8`, `reg_r6_hold_open_r8`,
`reg_r6_orb_drop`, `reg_r6_hsb_mem`).

Not re-run with the rule; their `expected.txt` rows are round 5's
results:

- `reg_r6_hsb_crash` (308,699,328 states in round 5);
- `reg_r6_hsb_idxsame` and `reg_r6_reissue_idxsame`;
- the other reissue configs;
- `reg_r6_hsb_nopos`;
- `reg_r6_mut_punchfirst`.

Held positions are freed when the change completes: `Switch` empties
`w.held` and `w.hp`, and `Free` may then tombstone them. Nothing forces
the free; the cap's witness (below) reaches it. Not modelled:

- §R7.6's preference for an unpunched position under `ENOSPC`;
- an `Index` failure's move under `ENOSPC`.

`ENOSPC` is outside the model.

### Item 18: a second move

`reg_r6_move2` has four positions, one record a region, four record
writes, six header writes, failed and dropped syncs, and one reader that
only opens. Under `ShapeMove` the reader opens only while the writer
holds a failed attempt's position. Its witness, `SecondMoveWitness`
(`ShapeMove => NoSecondMove`), fails in 11 states. The commit fills
region 0. Header 2 at growth position 1 fails its sync, and so does
header 3 at growth position 2. Header 4 is written at growth position
3, with the writer holding 1 and 2. So the moved retry moves twice
within the shape.

`reg_r6_move2` checks the draft's claims (`ViewsNoExcluded`,
`ViewsCurrent`, not `ViewsSound`; see below). It was stopped at the
2-hour limit of the tool that ran it, with no violation: depth 85,
51,597,366 distinct states, 730,889 queued. `expected.txt` marks it
stopped. With three record writes (an `Index`, a commit that fails, and
the completing change's `Index`), `reg_r6_move2_r3` runs to the end and
passes: 3,186,820 distinct states, depth 142. Its witness fails in 11
states too, so the second move is inside it. A held header can still
become durable there: a later attempt's header sync that returns writes
the held header's page too, if that page was not dropped.

**`ViewsSound` with two moves.** `reg_r6_move2_sound` is the same
config checking `ViewsSound`. It fails in 34 states
(`traces/regions-r6-move2-sound.txt`):

1. Commit 2 fails, and the change into position 1 completes.
2. Commit 4 fails in region 1.
3. Header 3 at growth position 2 fails its sync.
4. A reader opens and reads position 0 (header 1).
5. The writer frees region 0. The tombstone's sync fails, and its page
   is dropped.
6. The reader reads position 1 (header 2, the base).
7. The moved retry writes header 5 at position 0, over the tombstone,
   which reads as a tombstone. Its sync fails, and its page is dropped.
8. Header 3's page is evicted, and the reader reads position 2 as zeros.
9. Commit 4's page and header 5's page are evicted. Position 0 reads
   header 1 again, so §R5 step 6's re-read matches the vector.
10. The open presents commit 4.

At every instant of the open, a header whose sync had failed excluded
commit 4: header 3, then header 5. Each was read before it was written
or after it was evicted. Neither was durable, so `ViewsNoExcluded` is
not violated, and the draft does not claim `ViewsSound` once header
pages can be dropped (`reg_tomb_reissue`, round 3). But the merged
§R6.3 says round 9 "gives up nothing there", from `reg_r6_retry`, which
has no dropped pages. With dropped and evicted header pages, the moved
retry gives up `ViewsSound` too: not through a mix, but through two
headers at two positions, each read when it was not there. Round 8's
same-position retry gives it up through a mix (`reg_r6_retry_sound`).
Draft change 1 below.

**Item 18's mutation** (`MoveBack` "held"): once the writer holds two
attempts' positions, a retry may take the earlier one, whatever its
block holds. With `ViewsSound` (`reg_r6_move2_back_sound`) it fails in
25 states. Header 2 at 1 fails, then header 3 at 2 fails and its page is
dropped and evicted. Header 4 is written back over header 2 at 1, and an
open reads the block mixed at both step 2 and step 6 and presents
failed commit 2: round 8's concession. Checked for the draft's claims under `ShapeBack`
(a reader opens only while two attempts' positions are held), it fails
`ViewsNoExcluded` (`reg_r6_move2_back`, 33 states,
`traces/regions-r6-move2-back.txt`), as the item expected:

1. Commit 4 fails in region 1.
2. Header 3 at growth position 2 fails its sync, and its page is not
   dropped.
3. Region 0's tombstone is synced, and the sync writes header 3, which
   is now durable.
4. The moved retry writes header 5 at position 0. Its sync fails, and
   its page is dropped and evicted.
5. The mutation writes header 6 back at position 2, over the durable
   header 3.
6. An open reads position 2 mixed at step 2 and at step 6, and presents
   commit 4.

This is `reg_r6_retry_r8`'s path, one move later.

**Item 18's experiment** (`MoveBack` "gone") lets the second retry take
the first held position only once its block reads a tombstone or zeros.
That is after the page was dropped and evicted, when the header there
can no longer become durable. It ran on `reg_r6_move2_r3`'s bounds
(`reg_r6_move2_gone`, the draft's claims). It was stopped by hand with
no violation at depth 39: 25,601,557 distinct states, 4,569,466 queued.
The extra choice multiplies the space well beyond `reg_r6_move2_r3`'s
3,186,820. Not settled: whether excluding held positions is a need or
only a simplification stays open.

### Item 19: the cap

`CapN` is a small constant. The writer counts each region it leaves
after a failed commit or close, and each position it comes to hold for
a failed header attempt (once, when the position becomes held). The
count is per handle, and a writer open resets it. Once the count
exceeds `CapN`, the writer's only step is `CapStop`, which leaves it
down with its held headers.

`reg_r6_cap` has `CapN` = 1, four positions, three record writes, seven
header writes, failed syncs, one writer open and one reader that only
opens. Its witness (`NoCapDone`) fails in 17 states:

1. Commit 2 fails (the count is 1).
2. Header 2 at growth position 1 fails its sync (the count is 2).
3. The writer stops.
4. The writer open finds header 2 in progress and completes the change
   at growth position 2.
5. Regions 0 and 1 are tombstoned, so no head header but the base's is
   left.

With the witness's bounds, the cap passes every invariant
(`reg_r6_cap`: 9,070,304 distinct states, depth 138).

Item 19's mutation, `MutFreeHeld`, frees a held position before the
change completes. It fails `ViewsNoExcluded` on `reg_r6_retry`'s bounds
(`reg_r6_retry_freeheld`, 26 states,
`traces/regions-r6-retry-freeheld.txt`):

1. Commit 2 fails.
2. Header 2 at position 1 fails its sync, and so does header 3 at
   position 2.
3. Position 2's tombstone is synced, and the sync makes header 2
   durable.
4. Position 1's tombstone is written over header 2.
5. An open reads that block mixed and presents commit 2.

It also fails on the cap's bounds (`reg_r6_cap_freeheld`, 21 states,
`traces/regions-r6-cap-freeheld.txt`):

1. The writer stops at the cap.
2. The writer open's sync makes the in-progress header durable.
3. The open frees the in-progress position before the change completes.

These configs check the draft's claims, not `ViewsSound`. The violation
is "excluded" either way, and TLC names the first invariant in its list
that fails.

### Item 20: a reissue at a third position

`reg_r6_reissue3` has three positions, five record writes, six header
writes, failed and dropped syncs, one kill and one writer open. Under
`ShapeReissue3`, a reader opens only before the writer open, while a
change is in progress or a failed attempt's position is held, and
refreshes only after the writer open. Its witness (`NoReissueThird`)
asks for a header or tombstone written after the view's headers, with
the `seq` of the view's base or its `h`, at a position that is neither
the view's base nor its in-progress position. It fails in 30 states
(`ReissueThirdWitness`):

1. Commit 2 fails, and the change into position 1 completes.
2. Commit 4 fails in region 1.
3. Header 3 at growth position 2 fails its sync, and its page is
   dropped.
4. A reader opens and takes the change in progress (`h` = 3, in-progress
   position 2).
5. The writer is killed, and header 3's page is evicted.
6. The writer open does not see header 3. It issues `seq` 3 again, as
   region 0's tombstone, at a third position.

The witness also fails under `ShapeReissue3F` (30 states), the same
shape with the writer frozen during the reader's open: it takes no step
then but a kill, an eviction or growth.

**Does any trace need (b)?** Round 4 asked this of `ViewsSound` at two
positions, where `reg_r6_reissue_b` and `_asis` fail it with (a) off.
At three positions with dropped pages, `ViewsSound` cannot isolate (b):

- **Without the freeze,** the open itself fails `ViewsSound` by
  `reg_r6_move2_sound`'s path (`reg_r6_reissue3_sound`, 34 states,
  `traces/regions-r6-reissue3-sound.txt`), before any refresh.
- **With it,** a refresh fails `ViewsSound` with no `seq` issued again
  (`reg_r6_reissue3f_nogoneb`, 36 states,
  `traces/regions-r6-reissue3f-nogoneb.txt`):
  1. Header 3, a moved retry at position 2, fails its sync and drops
     its page.
  2. The writer is killed, and the writer open completes the change at
     position 1 with header 4.
  3. The refresh's one-pass probe reads position 1 just before header 4
     is written, and position 2 just after header 3's page is evicted.
  4. It presents a failed commit that header 3, then header 4, excluded
     at every instant of the refresh.

  The probe took only the view's own header, so (b) cannot fire on that
  trace. With (b) on, `reg_r6_reissue3f` fails with the same 36-state
  trace.

So the question goes to the draft's claims (`ViewsNoExcluded`,
`ViewsCurrent`). `reg_r6_reissue3` and
`reg_r6_reissue3_nogoneb` (six header writes) were stopped at depths 34
and 36 with no violation, to make room for five header writes. At
`MaxHdr` = 5 the witness still fails (`reg_r6_reissue3_h5_reach`, 30
states). `reg_r6_reissue3_h5` checks the draft's claims and the other
invariants but `ViewsSound` there, with (b) on, and
`reg_r6_reissue3_h5_nogoneb` does the same with (b) off. Both ran at 4
workers, beside each other and `reg_r6_hold_open`, and both were
stopped at a 90-minute cap with no violation:

| config | gone check (b) | depth | distinct states | queued |
|---|---|---|---|---|
| `reg_r6_reissue3_h5` | on | 49 | 127,985,068 | 16,213,536 |
| `reg_r6_reissue3_h5_nogoneb` | off | 49 | 128,465,850 | 16,259,492 |

At `MaxHdr` = 5, neither run found a violation of the draft's claims to
depth 49, with or without (b).

The `ViewsSound` traces above fail only `ViewsSound`. TLC reports the
first invariant a trace breaks, so each trace was checked against a run
of the draft's claims alone:

- `reg_r6_reissue3_sound` (34 states, five header writes) and
  `reg_r6_reissue3f_nogoneb` (36 states, four header writes;
  `ShapeReissue3F` implies `ShapeReissue3`) lie within
  `reg_r6_reissue3_h5_nogoneb`'s bounds, which found no violation of
  `ViewsNoExcluded` or `ViewsCurrent` to depth 49;
- `reg_r6_move2_sound` (34 states) lies within `reg_r6_move2`'s, which
  found none to depth 85.

### Item 17's third mutation

`MutOpenUnnamed`: a writer open takes as free every region its catalog
does not name, except the base and the in-progress position. That
includes a cold region held for a failed `MoveBlobs` past `prev_end`.
On `reg_r6_hold_open`'s bounds (`reg_r6_hold_unnamed`) it fails
`WriterReopens` (18 states, `traces/regions-r6-hold-unnamed.txt`), as
the item expected:

1. A `MoveBlobs` that names cold region 1 fails its sync.
2. The change header at growth position 2 fails its sync.
3. The writer is killed.
4. The writer open's catalog stops at that header's `prev_end`, so it
   does not name region 1. The mutation takes region 1 as free and
   opens a cold region there, a header of its own. The counterexample
   uses the cold header rather than the change's: any header written
   there breaks the cold header that the `MoveBlobs` relies on.
5. A power loss tears header 3 and keeps the `MoveBlobs`.
6. The next writer open finds region 0 as the newest head, naming a
   blob under a header that no longer checks, and refuses the file.

This is the case §R6.4 step 1 describes ("the §R12 row on a writer
open's torn header"), and `reg_r6_hold_open`, which has the rule,
passes.

### Part B

1. "Does the design hold?" (round 5) now states the difference between
   a durable header and one whose own sync returned, and that the owner
   settled it as durable (choice 13).
2. `reg_r6_hold_open` and `reg_r6_hold_open_r8` have `Readers = {}`, as
   `reg_tomb_hold_open` does. Their reader invariants hold trivially,
   which round 5's section, its table, its "Does the design hold?" and
   the README now say. They were not re-run with readers.
3. `Regions.tla`'s comment on which header reads take a mix (at `Rd`)
   repeated the claim the README corrected in round 5. It now says what
   the README says.

### Does the design hold?

**For the draft's claims, yes, at the bounds run.** With the merged
position rule, every config re-run passes as before, and `reg_r6_hsb`
passes with half its round-5 state count. The second move
(`reg_r6_move2_r3`), the cap (`reg_r6_cap`) and `reg_r6_hold_open`
pass to the end. `reg_r6_hold_open`, re-run with the rule, gives
34,122,035 distinct states, depth 33 (round 5: 34,095,915). It has no
readers, so it checks the writer's side only. Item 20's claims check is in its section above.
Configs that were stopped found no violation before they were stopped.

Each rule the design adds is needed at these bounds. Without it, the
model fails as follows:

- returning to a held position fails `ViewsNoExcluded`;
- freeing a held position before the change completes fails
  `ViewsNoExcluded`;
- a writer open that takes every region its catalog does not name fails
  `WriterReopens`.

One sentence needs a qualifier. With dropped header pages, the moved
retry gives up `ViewsSound`, which §R6.3's "gives up nothing there" can
be read to include. The draft disclaims `ViewsSound` with dropped header
pages (§R8.2), so no claim breaks. The sentence is item 1 of the draft
changes below.

Not re-run under the position rule: `reg_r6_hsb_crash`, the `_idxsame`
configs with dropped pages, the other reissue configs, `reg_r6_hsb_nopos`
and `mut_punchfirst`. The rule changes only which position a change
takes when a header attempt is held, and those configs' results came
from other mechanisms, but they were not checked again.

## Round 7 (2026-12-29): `Index` parts

An `Index` may hold some catalog entries in parts: immutable records in
cold regions that the `Index` names by reference (§R3.1). No writer
writes parts yet. The plan's step 2 asked the model to take them before
the writer does, along round 2's sketch ("Index parts", above). This
round models them behind an option, `Parts`, off in every earlier
config. With `Parts` off, `gen.py` adds the new constants to every
earlier config as `FALSE` and changes nothing else in them.
`reg_base` (1,126,446 distinct states, depth 104), `reg_clean`
(13,871,059, 110) and `reg_crash` (2,995,473, 113) re-run on this model
to the counts `expected.txt` gives. `reg_r6_hold_open` did not finish:
it ran twice on a machine shared with other jobs' builds, and was
stopped at 6,352,835 distinct states after 18 minutes and at 28,946,440
(level 25, 3,595,365 states on the queue, no violation) at the
90-minute cap, against 34,122,035 and depth 33 in `expected.txt`.
A later clean run, with 4 workers, finished and passed: 34,122,035
distinct states, 122,785,004 generated, depth 33. That run's
`Regions.tla` and `gen.py` differed from main's at 4b949782 only in
comments.
`spec/tla/README.md`, "`Index` parts (the journal entry's round 7)",
describes the model; in short:

- A part is a record of kind `P` in a cold region; an `Index` record's
  `cat` is its inline entries, `pt` its parts, and `dead` its dead marks;
  the catalog it states is the inline entries and every part's entries
  whose mark is clear. A ghost, `full`, holds the catalog the writer
  meant it to state.
- The writer writes and syncs a part before the `Index` that names it:
  before the header at a region change, and before a close's `Index` or
  an `Index` in the log (`LogIndex`, standing for a cleaning's, §R7.4
  step 1). Each `Index` marks dead the entries of its parts that the
  catalog no longer holds, states a moved entry's new location inline,
  and stops naming a part whose entries are all dead. A cleaning, or
  §R3.1's rule, rewrites a part's live entries as a new part that the
  next `Index` names in place of the old one (§R7.4 step 5). A part's
  failed sync closes the cold region and the part is never named.
- A part's region is live while an `Index` in the base's log names it
  (`w.lp`, §R7.1). A failed `Index` holds its parts' regions until a
  region change completes (`w.held`, §R7.2). The writer open keeps them
  (§R6.4).
- An open reads the parts of every `Index` in the log with §R5's header
  check and restart; a refresh reads the parts it has not read (§R8.2
  step 2).
- `NoRevived`: an open or refresh never presents an item that was
  dropped, or an old location of one that was moved, because a part
  still holds it. The catalog a view presents must be the one folded
  from each `Index`'s `full`.

Every run has 4 TLC workers, one at a time, on a machine shared with
other builds, so times are run stats only. For a failing config the
number is the length of the counterexample trace in states.

A review of this round's first pass found that `reg_p_close_crash`, at
the bounds first run, did not check the hold of a close's failed
`Index`, that `reg_p_faults` does not check the hold at all, and that the
section on inline items drew a conclusion no run supports. The
corrections are below, in place. The second pass adds a mutation
constant (`MutNoCloseHold`, `FALSE` in every other config) and three
witness invariants; with them off the model's states are unchanged, so
no earlier config was re-run for them. It adds `reg_p_faults_crash`,
`reg_p_crash_idxsame`, three witnesses (`reg_p_close_crash_parts`,
`reg_p_crash_idxsame_reach`, `reg_p_faults_crash_reach`), the open's
gone-part witness `reg_p_base_gone`, and two mutations
(`reg_p_mut_noclosehold`, `reg_p_mut_nohold_faults`), and re-runs
`reg_p_close_crash` and `reg_p_close_crash_reach` at seven records.

### Inline items: which of §R6.4's and §R7.1's rules

When this round began, §R6.4 kept any region an `Index` in the base's
log names, inline items included, where §R7.1 and §R7.2 stated that only
for parts. The owner decided on 2026-12-29: the writer keeps every
region that an `Index` in the base's log names, for inline references as
well as parts, the live writer included, because the reader resolves
every reference of every `Index` in the log (`decode_index_in` in
`src/archive/v6/index.rs`; the comment on `index_seqs` in
`src/archive/v6/writer/regions.rs`). The spec now states it as §R7.2's
`Index` hold, with §R5 step 4 resolving every reference of each `Index`
in the log. The model does not have that rule yet; changing it is later
work (round 8, below, adds it). What the model has:

- What it resolves: the references of the final catalog, the one left
  after the log is applied (`TStaticOpen`, `OLog` and `OMeta`, the
  writer open's `StaticOpen`, and `NamedDurably` apply the item check to
  that catalog alone), and every part of every `Index` in the log. A
  superseded `Index`'s inline references are never checked, so an open
  that meets a freed inline reference of such an `Index` succeeds in the
  model.
- The writer open keeps every region an `Index` in the base's log names
  an entry in, inline or through a part (`w.li`), and every region a
  part it names lies in (`w.lp`). `Switch` clears `w.li` and sets `w.lp`
  to the parts the new `Index` names. For inline references this is what
  `index_seqs` does. `index_seqs` does not read parts: the production
  writer refuses a file whose `Index` names any (`UnsupportedFeature`).
- The live writer frees by the catalog, and keeps the regions of the
  parts in `w.lp` (§R7.1's rule for parts). The decided rule does not
  allow that: it frees a region that only a superseded `Index` in the
  base's log names inline. Today's production writer has no free by the
  catalog at all: `free_positions` is reached only from the writer open
  and from `free_held`.

So no pass in this round is evidence about freeing a region that a
superseded `Index` names inline. A check of that: with every `Index`'s
references resolved in `TStaticOpen`, `reg_p_crash` fails
`WriterReopens` in 13 states (a scratch run): an item in region 0; the
change into 1, whose `Index` states it inline; the item dropped; the
live writer, freeing by the catalog, writes region 0's tombstone; a
kill; the writer open finds the change's `Index` naming region 0 and
refuses the file. That is the model's freeing rule failing against the reader's,
not a rule of the design.

### The configs

Three positions, one reader, with round 6's rules (`Tomb`, `Probe5`,
`MixedRead`, `Probe6`, `FixIPHdr2`, `RetryIdx`, `RetryMove`). An open over
three positions with mixed reads is costly. A reader that also
refreshes, at two record slots a region and six record and six header
writes, passed 21 million distinct states in 13 minutes with 2.7 million
still queued, and was stopped. So the configs with readers are small,
and those for faults, crashes and a writer open have no reader:


| config | reader | bounds | result | distinct states | depth |
|---|---|---|---|---|---|
| `reg_p_base` | opens | K 2, 6 records, 6 headers | pass | 34,727,510 | 152 |
| `reg_p_refresh` | opens, then 1 op | K 3, 5 records, 3 headers | pass | 11,194,518 | 251 |
| `reg_p_drop` | opens | K 3, 7 records, 3 headers | pass | 10,728,465 | 171 |
| `reg_p_clean_open` | opens | K 3, 7 records, 3 headers, cleaning | pass | 78,543,232 | 171 |
| `reg_p_faults` | none | K 2, 6 records, 6 headers, failed syncs, dropped pages | pass | 741,393 | 30 |
| `reg_p_faults_crash` | none | K 2, 6 records, 6 headers, failed syncs, dropped pages, a kill or power loss, a writer open | pass | 6,422,108 | 33 |
| `reg_p_crash_idxsame` | none | as `reg_p_crash`, with `IdxSame` | pass | 336,398 | 28 |
| `reg_p_crash` | none | K 2, 6 records, 6 headers, a kill or power loss, failed syncs, a writer open | pass | 938,447 | 31 |
| `reg_p_close` | none | K 3, 8 records, 6 headers, a close, a writer open | pass | 15,356 | 29 |
| `reg_p_close_crash` | none | K 3, 7 records, 4 headers, a close, a kill or power loss, failed syncs, a writer open | pass | 485,771 | 30 |
| `reg_p_clean` | none | K 3, 8 records, 5 headers, cleaning | pass | 204,153 | 28 |

K is the record slots a region (slot 1 a head's `Index`); every config
has three positions.

The witnesses fail as expected, so each config reaches the state it is
for: `reg_p_base_reach` (`NoPartFreed`, 24 states),
`reg_p_refresh_reach` (`NoRefreshPart`, 28), `reg_p_drop_reach`
(`NoDeadDrop`, 18), `reg_p_clean_open_reach` (`NoDeadMove`, 18),
`reg_p_faults_reach` (`NoHoldBinds`, 14), `reg_p_crash_reach`
(`NoAdopt`, 15), `reg_p_close_reach` (`NoOpenKeepsPart`, 18),
`reg_p_close_crash_reach` (`NoAdopt`, 12), `reg_p_close_crash_parts`
(`NoCloseParts`, 16), `reg_p_faults_crash_reach` (`NoHoldBinds`, 14),
`reg_p_crash_idxsame_reach` (`NoSameRetry`, 14), `reg_p_clean_reach`
(`NoDeadMove`, 18) and `reg_p_clean_rewrite` (`NoRewrite`, 26).
`reg_p_base_gone` (`NoOpenPartGone`, 31) shows an open in
`reg_p_base` meeting a freed part.

**What `reg_p_faults` checks.** It reaches the hold of a failed `Index`
(`reg_p_faults_reach`) but does not check it: with no reader and no
writer open, only `PunchSafe` sees parts, and it is evaluated before the
tombstone's sync. `MutNoPartHold` passes it (751,216 distinct states,
depth 30, in the review that found this). `reg_p_crash` checks the hold,
and so does `reg_p_faults_crash`, which adds dropped pages to it:
`MutNoPartHold` fails there (`reg_p_mut_nohold_faults`).

**`reg_p_close_crash`'s bounds.** At six records, as first run, a
close's `Index` could name a part only after the one crash and the one
writer open were used, so no later step could check its hold: a model
whose close skipped the hold passed (230,419 distinct states, in the
same review). At seven
records it reaches a close's `Index` naming a part with both still to
come (`reg_p_close_crash_parts`), and `MutNoCloseHold` fails
`WriterReopens` (`reg_p_mut_noclosehold`).

**The hold of a log `Index`** has no mutation of its own. A scratch copy
of the model whose `LogSync` takes no hold when the sync fails (the
change and the close keep theirs) fails `WriterReopens` on
`reg_p_close_crash`'s bounds in 14 states.

**`IdxSame`.** §R6.3's retry writes the same `Index` again. Every other
parts config runs `IdxSame = FALSE`, where the retry writes a new
`Index` from the writer's state. That `Index` never names a part written
after the failure: `PartWrite` needs `w.n = -1`, so no part is written
while the `Index`'s retry is owed. (`Unpend` can put back the part that
a pending rewrite replaced, which the failed `Index` did not name; that is not
reached at `reg_p_crash`'s bounds.) Scratch invariants on
`reg_p_crash`'s bounds, outside the tree, over two `Index` records at
slot 1 of the same header (a failed change `Index` and its retry): that
the retry names no part the failed one did not passed (938,447 distinct
states, depth 31, as `reg_p_crash`), and that no such pair names a part
failed in 15 states, so the pass is not vacuous. The retry can name
fewer: an invariant that it names every part the failed `Index` named
failed in 16 states, where the cold region of a pending part closes
after the failure (`CloseCold`), `Unpend` drops the part, and the retry
states the item inline. So no config covers a retry that names a part
written after the failure. §R6.3 does not allow one either: a retry
after a failed `Index` writes the same bytes again, and a retry after a
failed header goes from step 2, past step 1's parts.
`reg_p_crash_idxsame` is `reg_p_crash` with `IdxSame` on; it passes, and
`reg_p_crash_idxsame_reach` shows the retry of a failed `Index` naming a
part, as the same record.

### The mutations

Each mutation runs on a passing config's bounds, so that config is its
control. Each gives a counterexample (trace length in
states; the traces are in `spec/tla/traces/regions-p-mut-*.txt`):

| mutation | config | bounds of | violates | trace |
|---|---|---|---|---|
| `MutPartNewest` | `reg_p_mut_newest` | `reg_p_close` | `PunchSafe` | 21 |
| `MutPartNoSync` | `reg_p_mut_nosync` | `reg_p_crash` | `WriterReopens` | 13 |
| `MutNoPartHold` | `reg_p_mut_nohold` | `reg_p_crash` | `WriterReopens` | 17 |
| `MutNoPartHold` | `reg_p_mut_nohold_faults` | `reg_p_faults_crash` | `WriterReopens` | 17 |
| `MutNoCloseHold` | `reg_p_mut_noclosehold` | `reg_p_close_crash` | `WriterReopens` | 21 |
| `MutNoDead` | `reg_p_mut_nodead` | `reg_p_drop` | `NoRevived` | 35 |
| `MutOpenKeepNoParts` | `reg_p_mut_keepnoparts` | `reg_p_crash` | `PunchSafe` | 15 |

### What the traces show

Record ids are in the order written; "region 1" is position 1.

- `reg_p_base_reach` (24 states): an item is added in region 0; a cold
  region opens at 1 and a part holding the item is written and synced
  there; the change into 2 names the part in its `Index`. The item is
  dropped, region 0 is freed (tombstone, sync, punch), and the change
  into 0 writes an `Index` that names no part, all its entries dead. Once
  that `Index`'s sync returns no `Index` in the base's log names the part;
  the cold region is closed and region 1 freed.
- `reg_p_refresh_reach` (28): a reader opens while the item's commit
  sync is pending and takes it (a plain view). The writer writes a part
  of the item into a cold region and an `Index` in region 0's log naming
  it. A refresh reads that `Index` forward while its sync is pending,
  probes, and is about to present, having read the part it had not.
- `reg_p_drop_reach` (18): two items in region 0; the change into 1
  states them inline; a part holding both is written into a cold region
  at 2; one item is dropped; the log `Index` written next names the part
  with the dropped item's mark set.
- `reg_p_faults_reach` (14): an item, a part of it in cold region 1, the
  change into 2 whose `Index` names the part fails its sync, and the cold
  region is closed: the part is no longer pending, no `Index` whose sync
  returned names it, and only the hold keeps region 1.
- `reg_p_crash_reach` (15): the same to the failed `Index` sync; a kill;
  the writer open finds the `Index` (its page still cached), takes the
  change as completed, and keeps the part's region.
- `reg_p_close_reach` (18): two items, the change into 1, a
  part of both at 2, a close whose `Index` names the part, and a writer
  open after `Closed` that keeps region 2.
- `reg_p_close_crash_reach` (12): an item, a part of it in cold region
  1, a log `Index` in region 0 naming the part whose sync fails, a kill
  before the writer leaves the region, and a writer open that adopts the
  `Index` (still in the page cache) and keeps region 1.
- `reg_p_clean_reach` (18) and `reg_p_clean_open_reach` (18): a part of
  two items, one of them then carried into the head, and the next
  `Index` marks the part's copy dead and states the carried one inline.
- `reg_p_clean_rewrite` (26): an item's blob is copied into cold region 1
  and moved there (`MoveBlobs`); a part of it is written in region 1 and
  named by the change into 2; region 0 is freed and the cold region
  closed; a new cold region at 0 takes a rewrite of the part, and a log
  `Index` names the rewrite in place of the old part.

- `reg_p_close_crash_parts` (16): two items in region 0; the change
  into 1 (its header, then `Index` 4); a cold region at 2 and a part
  (record 5) of both items, synced; a close writes `Index` 6, naming the
  part, and `Closed`, and its sync is pending. No crash and no writer
  open has happened yet.
- `reg_p_crash_idxsame_reach` (14): an item in region 0; a cold region
  at 1 and a part of the item, synced; the change into 2, its header
  synced, its `Index` (record 4, naming the part) fails its sync; the
  retry syncs record 4 again.
- `reg_p_faults_crash_reach` (14): an item in region 0; a cold region at 1 and a
  part of the item, synced; the change into 2, its header synced, its
  `Index` (naming the part) fails its sync; the cold region is closed,
  and only the hold keeps region 1. The same state as
  `reg_p_faults_reach`, here with a crash and a writer open still to
  come.
- `reg_p_base_gone` (31): an item in region 0; a cold region at 1 and a
  part of the item, synced; the change into 2, whose `Index` names the
  part, its sync pending. The reader opens: it reads the three headers,
  picks region 2, reads its log, and is to read the part. The writer's
  `Index` sync returns; the item is dropped; region 0 is freed
  (tombstone, punch); the change into 0 writes an `Index` that names no
  part; once its sync returns, the cold region is closed and region 1
  freed (tombstone, punch). The open's next part read finds region 1's
  header as its vector holds it and the part gone from its slot, so it
  reads the header again and starts over.

The mutations:

- `reg_p_mut_newest` (21, `PunchSafe`): two items; a part of one
  of them in cold region 1; the change into 2 names it; the item is
  dropped; a log `Index` in region 2 names no part (all its entries
  dead), and the writer, keeping only the newest `Index`'s parts, writes
  region 1's tombstone. The base's first `Index` still names the part,
  and the durable log holds it.
- `reg_p_mut_nosync` (13, `WriterReopens`): the change into 2 has
  its header synced; the part is written after it, and the `Index` that
  names it after that; a power loss keeps the `Index` and not the part.
  The writer open finds the change completed, and its `Index` names a
  part whose slot holds nothing.
- `reg_p_mut_nohold` (17, `WriterReopens`): the change's `Index`
  naming a part fails its sync; the cold region is closed, and with no
  hold its region is freed (its tombstone written); a kill; the writer
  open finds the `Index`, still in the page cache, takes the change as
  completed, and its `Index` names a part in a region that now holds a
  tombstone. This is §R7.2's case for a region change's own `Index`.
- `reg_p_mut_noclosehold` (21, `WriterReopens`): two items in region 0;
  the change into 1; a part of both in cold region 2; a close's `Index`
  (record 6) naming the part fails its sync. The writer stays in the
  file; the close's hold being left out, it closes the cold region and
  writes region 2's tombstone; a kill. The writer open finds `Index` 6
  in the page cache and refuses the file: the `Index` names a part in a
  region that now holds a tombstone. This is §R7.2's case for a close's
  `Index`.
- `reg_p_mut_nohold_faults` (17, `WriterReopens`): the same as `reg_p_mut_nohold`: the change's
  `Index` naming a part fails its sync, the cold region is closed, and
  with no hold the part's region gets a tombstone; a kill; the writer
  open finds the `Index` in the page cache and refuses the file. No page
  is dropped on the way: the shortest counterexample does not need it.
- `reg_p_mut_keepnoparts` (15, `PunchSafe`): a kill while the
  change's `Index`, naming a part, is being synced; the writer open takes
  the change as completed but leaves the part's region out of its keep
  set, and frees it, though the durable log's `Index` names it.
- `reg_p_mut_nodead` (35, `NoRevived`): two items stated inline in
  region 1; a part holding both, in cold region 2; one item dropped; a
  log `Index` names the part with no dead mark. A plain view opens while
  that `Index`'s sync is pending, takes it, and presents the dropped item
  again. (No crash is needed: the `Index` states a catalog the writer
  did not mean.)

### §R12's rows about parts

Each of §R12's six rows that name parts, with the config whose space
holds it and the witness that shows it reached, where one does. For a
row or case with no witness, the scratch runs after the list show it
reached, or not.

1. Parts written and synced, the `Index` that names them not yet durable
   (a region change, a cleaning's or a close's `Index`): `reg_p_crash`
   and `reg_p_faults_crash` for a region change and for an `Index` in
   the log, the stand-in for a cleaning's (a kill or power loss after
   `PartSync`), and `reg_p_close_crash` for a close's `Index`, reached
   with the crash and the writer open still to come by
   `reg_p_close_crash_parts`. No witness for the other two.
2. Region change: parts and header synced, the new `Index` not:
   `reg_p_crash` (a kill or power loss before the `Index` is durable, and
   the writer open that follows; its completion of the change at another
   position is not covered while the parts' cold region is in place,
   since the base, the in-progress position and that region use all
   three positions; round 8 covers it with `reg_p_np4`) and
   `reg_p_faults` and `reg_p_faults_crash` (a live writer's retried
   `Index`; `reg_p_faults` checks only `PunchSafe` for parts); the retry
   as the same record, `reg_p_crash_idxsame`, reached by
   `reg_p_crash_idxsame_reach`. No witness for the others.
3. Region change: the `Index` naming new parts fails its sync after the
   header's returned, the writer killed before the retry: `reg_p_crash`;
   the adopted case is `reg_p_crash_reach`'s trace. When the `Index` is
   not adopted, the writer open's completion of the change at another
   position is not covered, for row 2's reason (round 8: `reg_p_np4`). The `ENOSPC` retry at
   another position is not covered (no `ENOSPC`).
4. An `Index` naming parts fails, its bytes persist, the writer killed
   before it leaves the region: `reg_p_crash`, `reg_p_faults_crash` and
   `reg_p_close_crash`; with a close's `Index` the hold is checked by
   `reg_p_mut_noclosehold`; `reg_p_close_crash_reach`'s trace is this
   row with a log `Index` (its sync fails, a kill, the writer open
   adopts it and keeps the part's region).
5. A part rewritten, the new `Index` durable, the old part's region not
   yet freed: `reg_p_clean`, reached by `reg_p_clean_rewrite`. Only
   the state is reached. `reg_p_clean` has no reader and no writer
   open, and no header write left once the new `Index` is durable, so
   nothing opens the file in this state and the old part's region is
   not freed (round 8 adds `reg_p_rewrite_open` and
   `reg_p_rewrite_read`, which do).
6. A segment of a part dropped or moved after the newest `Index`:
   `reg_p_drop` (dropped, with a reader; `reg_p_drop_reach`),
   `reg_p_clean_open` (moved, with a reader; `reg_p_clean_open_reach`),
   `reg_p_clean` (moved; `reg_p_clean_reach`).

For the rows and cases above with no witness, scratch invariants outside
the tree, each saying that the case is not reached, were run on the
smallest config named for it (a copy of the model with ghosts that
record, at a kill or power loss, which case the writer was in). Each
failed, so each case is reached: on `reg_p_crash`, row 1 at a region
change (a part synced, a kill before the change's header, the writer
open; 10 states) and with a log `Index` (a kill or power loss while the
`Index` naming a new part is being synced, the writer open; 16 states);
row 2 up to the writer open (13 states); row 3, adopted (15 states) and
not, up to the writer open (a power loss drops the failed `Index`; 15
states); row 4 with a log `Index`, adopted (17 states); on
`reg_p_faults`, row 2's live retry of a failed `Index` that names a
part (15 states). Row 2's completion of
the change at another position after the writer open passed on
`reg_p_crash` (960,374 distinct states with the ghosts, depth 31),
while the same ghost without the row's condition (any change a writer
open with a change in progress completes) failed in 12 states.

### Does the design hold?

**For parts, yes, at the bounds run.** No config with the rules of
§R3.1, §R6.4, §R7.1, §R7.2 and §R7.4 fails, and each rule is needed at
these bounds. Without it, the model fails as follows:

- keeping a part only while the newest `Index` names it fails
  `PunchSafe` (§R7.1's "any `Index` in the base's log");
- not syncing a part before its `Index` fails `WriterReopens`;
- not holding a failed `Index`'s parts fails `WriterReopens` (§R7.2), for
  a region change's `Index` and, alone, for a close's;
- leaving the dead marks out fails `NoRevived` (§R3.1);
- leaving parts out of the writer open's keep set fails `PunchSafe`
  (§R6.4).

No rule of the design was refuted, so no rule change is proposed.

One point the text leaves implicit: §R7.1 makes a part live while an
`Index` names it, so a part written and synced and not yet named is
live by no rule. The design's writer writes nothing else between a
part's sync and the `Index` (or header) that follows, and the part lies
in the open cold region, which is never freed, so nothing frees it in
between. The model's writer may do other cold-region work in between.
If the cold region then closes (`CloseCold`, or a failed `Blobs` sync),
the model's writer stops naming that part and writes its entries again;
a writer that named it anyway would have to keep its region. §R7.4's
rule for a failed part write ("the writer writes the parts again, into
a new cold region") reads the same way.

What these configs do not cover:

- A reader with faults or a crash at parts' bounds (a reader
  configuration with a kill, failed syncs and five records grew past 1.4
  million states in four minutes with its queue still growing, so it was
  not run to the end).
- A refresh over an `Index` with a dead mark: `reg_p_refresh` (five
  records) has none. A scratch run of `reg_p_refresh` with an invariant
  that no `Index` record has a dead mark passed (11,194,518 distinct
  states, depth 251, as `reg_p_refresh` itself).
- A reader that meets a freed part anywhere but `reg_p_base`:
  `reg_p_refresh`, `reg_p_drop` and `reg_p_clean_open` never free the
  region of a part that an `Index` names. At three header writes (the
  first is the file's own), the cold region's header and one region
  change use them all; a part an `Index` names stops being live only at
  a region change whose `Index` no longer names it, and freeing its
  region takes a tombstone, a fourth header. So the open's branch where a part is
  gone from its slot (start again, or fail at step 4) is taken only in
  `reg_p_base` (in round 8, at four positions, in 30 states); `reg_p_base_gone` reaches it (`NoOpenPartGone`,
  31 states).
- A writer open that reads an `Index` with dead marks in `reg_p_close`:
  a scratch run of `reg_p_close` with an invariant that no enabled
  writer open has such an `Index` in its base's log passed (15,356
  distinct states). `reg_p_close_crash` at seven records does reach one
  (the same scratch invariant failed in 19 states): two items, the
  change into 1, a part of both in cold region 2, one item dropped, a
  log `Index` naming the part with the dropped item's mark set, its sync
  pending, a kill, and a writer open whose base log holds that `Index`.
- Published views (`Pub`): no config with parts has a published reader.
- An open or a refresh that skips the part reads: not caught, as the
  README says (the catalog comes from the `rec` table, and step 6
  catches any header change).
- Sources' metadata parts (`what` 0); the size rules (T, the 1 MiB part,
  the rewrite threshold); `ENOSPC`.
- The interleavings behind `NoRevived`: it compares the catalog computed
  from each `Index`'s inline entries, parts and dead marks with `full`,
  so it tests that formula, not the order in which an open or refresh
  reads them.
- Row 2's writer open, and row 3's when the `Index` is not adopted,
  completing the change at another position while the parts' cold
  region is in place: the base, the in-progress position and that
  region use all three positions, and a writer open frees nothing
  until the change completes (see §R12's rows above). Round 8 covers
  both with `reg_p_np4`.
- A retry that names a part written after its change's failure. After a
  failed `Index` the model's writer writes no part (see `IdxSame`
  above). After a failed header it can, which §R6.3 does not do. With
  three positions the base, the held position and the part's cold
  region use them all, so the retry has a position to take only once
  that cold region is closed and freed, and it then does not name the
  part. Round 8's model no longer writes such a part (`w.hf`).
- Row 5's open, and the freeing of the old part's region: `reg_p_clean`
  has no reader and no writer open, and once the new `Index` is durable
  it has no header write left for the tombstone.
  A writer open whose base's log names a rewritten part, with the old
  copy still present, is not reached on `reg_p_crash`, `reg_p_close` or
  `reg_p_close_crash` either. Round 8 covers both
  (`reg_p_rewrite_open`, `reg_p_rewrite_read`).

## Round 8 (2026-12-30): the `Index` hold for inline references

Round 7 left the model's freeing rule apart from the reader's ("Inline
items: which of §R6.4's and §R7.1's rules", above): an open resolves
every reference of every `Index` in the base's log (§R5 step 4), and
§R7.2's *`Index` hold* keeps every region such an `Index` names, inline
or through a part, the live writer included, until a region change
whose new `Index` no longer names it. Round 7's model resolved only the
final catalog's references and every `Index`'s parts, and its live
writer freed by the catalog. This round models the hold behind a new
option, `IdxHold`. `spec/tla/README.md`, "Inline items: the `Index`
hold", describes it; in short:

- Readers and the writer open resolve the catalog of every `Index` in
  the log (`TIdxRefs`: inline entries, and the entries of its parts
  whose dead mark is clear; a dead entry is not a reference, §R3.1) as
  well as the final catalog's references, in `TStaticOpen`, `OLog` and
  `OMeta`. A mismatch takes step 5's path, as for the final catalog.
- `w.li`, round 7's keep set of the writer open, is now the live
  writer's too: `Switch` sets it to the regions the new `Index` names,
  and a log `Index` or a close's `Index` adds what it names once its sync
  returns. `Free` already excluded `w.li`.
- `NamedDurably` (so `PunchSafe`) counts the same references. In round
  7, `NamedDurably`'s clause for parts sat inside its quantifier over
  the catalog, so round 7's `PunchSafe` counted a part only while the
  catalog was not empty; this round moves it out.
- `HoldKept`, a new invariant: while the writer is live, every region
  that an `Index` names (an entry or a part) is in use, for each `Index`
  in the file under the header it was written under that is the base's
  (in its log, or one whose sync failed) or a change's not yet excluded.
- `w.hf`: the live writer writes no part after a failed header attempt
  until the change completes; a writer open clears it (below).

Every run has 4 TLC workers, one run at a time, on a machine shared
with other builds, so times are run stats only. For a counterexample
the number is the trace's length in states, as `expected.txt`'s
comments give it; TLC's depth at the violation can be one more (17
states and depth 18 for `reg_p_log_reach`).

### Behind an option, on for parts only

`IdxHold` is on in every `reg_p_*` config and off in every earlier one.
With it off (and `Parts` off, as in every earlier config), the new
record fields are constant (`w.hf`, `g.oh`, `g.oseq`, `g.odur`) and no
action changes, so those configs have the states they had:
`reg_base` (1,126,446 distinct states, depth 104) and `reg_crash`
(2,995,473, 113) re-ran on this model to the counts `expected.txt`
gives. No other non-parts config was re-run. Turning the hold on in
every config would mean re-running about 140 configs, some of them at
the 90-minute cap. The parts configs check the hold for inline
references as well: they have items stated inline only, and the
mutations `MutNoIdxHold` and `MutOpenNoIdxHold` fail on traces with no
part at all. With `MutNoIdxHold`, 14 of the 15 passing parts configs
fail `PunchSafe` (scratch runs, one per config); the fifteenth,
`reg_p_refresh`, does not test the hold (below).
The cost is that the earlier configs' passes are evidence about the
rules of their rounds, not about §R7.2's hold, and that the hold is not
checked with what only earlier configs turn on. Off in every parts
config and on in some earlier one: lost markers (`Markers`), failed or
lazy punches (`PunchFail`, with `TailSure`, and `PunchLazy`), published
views (`Pub`), the cap on held positions (`CapN`), `HSBound`, and a
retry at an earlier attempt's held position (`MoveBack`, an experiment
and a mutation). No parts config has two readers, a reader with two
operations after its open (`MaxOps = 2`), the liveness check
(`OpsEnd`), or two crashes with two writer opens. Nor does any combine
a reader with a crash, a writer open, a close, failed syncs or dropped
pages; cleaning (`Clean`) with a crash, a writer open, failed syncs,
dropped pages or a reader's operation after its open (a refresh, a
second open or a blob read); or `IdxSame` with a reader or dropped
pages. The other options that differ are earlier rounds' rules or
reads, replaced since (`OpenPunchEarly`, `HoldToHeader`, `PresentFirst`
and `FixIPHdr`, which `FixIPHdr2` replaces, on; `Tomb`, `MixedRead`,
`RetryIdx`, `RetryMove`, a `Fix` option or a probe option off), or
mutations. Bounds differ as well: some earlier configs have `K = 4`, up
to 11 records (`MaxRec`) or up to 10 header writes (`MaxHdr`).
(A comparison of every parts config's constants with every other
Regions config's, and of the pairs of these features in passing
configs.)

### The configs

| config | reader | bounds | result | distinct states | depth | round 7 |
|---|---|---|---|---|---|---|
| `reg_p_base` | opens | 4 positions, K 2, 6 records, 5 headers | pass | 47,182,868 | 178 | 34,727,510, 152 (3 positions, 6 headers) |
| `reg_p_refresh` | opens, then 1 op | K 3, 5 records, 3 headers | pass | 11,247,632 | 251 | 11,194,518, 251 |
| `reg_p_drop` | opens | K 3, 7 records, 3 headers | pass | 10,850,080 | 171 | 10,728,465, 171 |
| `reg_p_clean_open` | opens | K 3, 7 records, 3 headers, cleaning | pass | 80,071,786 | 171 | 78,543,232, 171 |
| `reg_p_faults` | none | K 2, 6 records, 6 headers, failed syncs, dropped pages | pass | 679,205 | 30 | 741,393, 30 |
| `reg_p_faults_crash` | none | as `reg_p_faults`, a kill or power loss, a writer open | pass | 8,109,239 | 33 | 6,422,108, 33 |
| `reg_p_crash` | none | K 2, 6 records, 6 headers, a kill or power loss, failed syncs, a writer open | pass | 1,081,406 | 31 | 938,447, 31 |
| `reg_p_crash_idxsame` | none | as `reg_p_crash`, with `IdxSame` | pass | 381,366 | 28 | 336,398, 28 |
| `reg_p_close` | none | K 3, 8 records, 6 headers, a close, a writer open | pass | 13,976 | 29 | 15,356, 29 |
| `reg_p_close_crash` | none | K 3, 7 records, 4 headers, a close, a kill or power loss, failed syncs, a writer open | pass | 548,681 | 30 | 485,771, 30 |
| `reg_p_clean` | none | K 3, 8 records, 5 headers, cleaning | pass | 180,400 | 28 | 204,153, 28 |
| `reg_p_np4` | none | 4 positions, K 2, 5 records, 5 headers, a kill or power loss, failed syncs, a writer open; also `NoLateCold` | pass | 501,357 | 27 | new |
| `reg_p_rewrite_open` | none | 5 positions, K 2, 7 records, 6 headers, a kill, a writer open | pass | 190,715 | 32 | new |
| `reg_p_rewrite_read` | opens once, after the 7th record (`ShapeRewrite`) | 5 positions, K 2, 7 records, 6 headers | pass | 3,286,330 | 206 | new |
| `reg_p_log` | none | 2 positions, K 5, 7 records, 3 headers, cleaning | pass | 8,382 | 19 | new |

Every config has three positions unless the table says otherwise. The
passing configs check `HoldKept` as well as round 7's invariants; the
mutations do not, so each of round 7's mutations reports the invariant
it reported in round 7.

**`reg_p_faults` now checks the hold of a failed `Index`.** Round 7
said it reaches that hold (`reg_p_faults_reach`) but does not check it:
with no reader and no writer open, only `PunchSafe` saw parts, and
`MutNoPartHold` passed there. With `HoldKept` among its invariants,
`MutNoPartHold` on `reg_p_faults`'s bounds fails `HoldKept` (a scratch
run, trace of 15 states).

**`reg_p_base` at four positions.** At round 7's bounds (three
positions, six record and six header writes) `reg_p_base` passed
(20,819,552 distinct states, depth 152), but its two witnesses,
`reg_p_base_reach` (`NoPartFreed`) and `reg_p_base_gone`
(`NoOpenPartGone`), passed too, at the same counts: with the hold, no
part's region is ever freed there. The reason is in the model's
`Switch`: `w.lp` (the parts the base's log names) and `w.li` (the
regions its `Index` records name) are reset only when a region change
completes. After the change whose `Index` names the part, the region of
the part's item is in `w.li` (the item is named through the part) and
the part is in `w.lp`, so `Free` keeps its cold region; with the base
they fill the three
positions, so no change can start and neither region is ever freed.
Round 7's trace freed region 0 before the next change, which the hold
forbids. At four positions, six records and five headers (the file's
own header, the cold region's, two changes and the part region's
tombstone) both witnesses are reached: `reg_p_base_reach` in 23 states
and `reg_p_base_gone` in 30.

**A log `Index` and a close's `Index` adding to the hold.** With both
additions removed (`w.li` left as it was when a log `Index`'s or a
close's sync returns), `reg_p_close`, `reg_p_clean`,
`reg_p_rewrite_open`, `reg_p_faults`, `reg_p_np4`, `reg_p_close_crash`,
`reg_p_crash_idxsame`, `reg_p_crash` and `reg_p_faults_crash`
(8,109,239 distinct states) passed with unchanged counts (scratch
runs). On the bounds of `reg_p_base`, `reg_p_drop`,
`reg_p_clean_open`, `reg_p_refresh` and `reg_p_rewrite_read` without
their reader (`reg_p_rewrite_read` also without its shape constraint),
`WriterReopens`, `Durable`, `PunchSafe` and `HoldKept` passed with both
additions removed (scratch runs: 1,845, 1,044, 7,538, 252 and 14,035
distinct states). So no other config of the round checks either
addition on the writer's side; the reader configs were not run with
their reader and the additions removed. `reg_p_log` checks the log case: `reg_p_clean`'s
kind of run (cleaning, no reader, no writer open) at two positions,
five slots a region, seven records and three headers. Its witness,
`reg_p_log_reach` (`NoLogHoldBinds`), reaches a region kept by a log
`Index`'s addition alone, and `MutNoLogHold` (a log `Index` adds
nothing) fails `PunchSafe` there. The close's addition has no effect
in this model, so no config checks it: `Free` needs the writer idle (or
syncing), and after a close whose sync returned the writer's next step
is a writer open, which computes `w.li` again, or a power loss. A run of
`reg_p_close_crash` with the close's addition removed passed with its
count unchanged (548,681 distinct states, depth 30).

**`reg_p_refresh` does not test the hold.** With `MutNoIdxHold` and no
reader (`Readers = {}`), its bounds pass `PunchSafe` and `HoldKept`
(252 distinct states, a scratch run); with its reader it
passes every invariant it checks, `PunchSafe` and `HoldKept` included,
at the count it has without the mutation (11,247,632 distinct states,
depth 251, a scratch run).

### The mutations and witnesses

| mutation | config | on the bounds of | fails | depth |
|---|---|---|---|---|
| `MutNoIdxHold` | `reg_p_mut_noidxhold` | `reg_p_crash` | `PunchSafe` | 11 |
| `MutOpenNoIdxHold` | `reg_p_mut_opennoidxhold` | `reg_p_crash` | `PunchSafe` | 12 |
| `MutNoLogHold` | `reg_p_mut_nologhold` | `reg_p_log` | `PunchSafe` | 18 |
| `MutNoHfGuard` | `reg_p_mut_nohf` | `reg_p_np4` | `NoLateCold` | 15 |

Round 7's mutations, re-run on this round's model, fail the invariants
they failed in round 7:
`reg_p_mut_newest` (`PunchSafe`, 22), `reg_p_mut_nosync`
(`WriterReopens`, 13), `reg_p_mut_nohold` (`WriterReopens`, 17),
`reg_p_mut_nohold_faults` (`WriterReopens`, 17),
`reg_p_mut_noclosehold` (`WriterReopens`, 21), `reg_p_mut_nodead`
(`NoRevived`, 35), `reg_p_mut_keepnoparts` (`PunchSafe`, 15). So do
round 7's witnesses, `reg_p_base_*` (above) aside: `reg_p_refresh_reach`
(`NoRefreshPart`, 29), `reg_p_drop_reach` (`NoDeadDrop`, 18),
`reg_p_clean_open_reach` and `reg_p_clean_reach` (`NoDeadMove`, 18
each), `reg_p_faults_reach` and `reg_p_faults_crash_reach`
(`NoHoldBinds`, 14 each), `reg_p_crash_reach` (`NoAdopt`, 15),
`reg_p_close_reach` (`NoOpenKeepsPart`, 19), `reg_p_close_crash_reach`
(`NoAdopt`, 12), `reg_p_close_crash_parts` (`NoCloseParts`, 16),
`reg_p_crash_idxsame_reach` (`NoSameRetry`, 14), `reg_p_clean_rewrite`
(`NoRewrite`, 26). Three of these traces are one state longer than in
round 7: `reg_p_mut_newest` (21 to 22), `reg_p_refresh_reach` (28 to
29) and `reg_p_close_reach` (18 to 19).

New witnesses, each expected to fail: `reg_p_crash_hold`
(`NoHoldRelease`, 16), `reg_p_crash_failinline` (`NoFailInline`, 14),
`reg_p_np4_redo` (`NoOpenRedoParts`, 17), `reg_p_np4_redo_failed`
(`NoOpenRedoFailed`, 20), `reg_p_rewrite_open_reach`
(`NoRewriteOpenFree`, 29), `reg_p_rewrite_read_reach`
(`NoRewriteReadFree`, 45), `reg_p_log_reach` (`NoLogHoldBinds`, 17).

### What the traces show

Record ids are in the order written, record 1 being the file's first
`Index`; "region 1" is position 1. Each trace told here is one run's:
with several workers, another run can show a different trace of the
same length.

- `reg_p_mut_noidxhold` (11, `PunchSafe`): an item (record 2) in region
  0; the change into 1, whose `Index` (3) states it inline; the item
  dropped (4), synced. Nothing live is left in region 0, and the live
  writer, keeping no region for `Index` 3's references, writes region
  0's tombstone while the durable log's `Index` 3 still names it.
- `reg_p_mut_opennoidxhold` (12, `PunchSafe`): the same to the drop's
  write; a kill before the drop's sync returns; the writer open syncs
  the log (so the drop is durable) and, keeping only its `Index`
  records' parts' entries, writes region 0's tombstone.
- `reg_p_crash_hold` (16): the same to the drop; region 0 is kept,
  though nothing in it is live, because `Index` 3 names it; the change
  into 2, whose `Index` (5) names nothing; once that change completes,
  region 0's tombstone. This is the witness that a region with nothing
  live is kept for an earlier `Index` and freed after the next change.
- `reg_p_crash_failinline` (14): an item in region 0; the change into 1,
  whose `Index` 3 states it inline, with that `Index`'s sync pending; a
  kill; the writer open finds `Index` 3 (still in the page cache) and
  takes the change as complete; a change into
  2, its header synced, its `Index` (4, stating the item inline) fails
  its sync; the writer is idle with that `Index` in the file naming
  region 0, neither its own region nor the base.
- `reg_p_np4_redo` (17): an item in region 0; a cold region at 1 and a
  part of the item (3), synced; the change into 2, its header written;
  a kill, after which the header is still in the file (the page cache
  keeps it). The writer open finds the change in progress and completes it
  at position 3, its `Index` (4) stating the item inline. No durable
  `Index` names part 3.
- `reg_p_np4_redo_failed` (20): the same to the header, which is
  synced; the change's `Index` (4), naming part 3, fails its sync; a
  power loss drops it; the writer open finds the change in progress
  with no `Index`, and completes it at position 3 (`Index` 5, stating
  the item inline).
- `reg_p_rewrite_open_reach` (29): an item in region 0; the change into
  1 (`Index` 3, inline); a cold region at 2 and a part of the item (4);
  a log `Index` (5) naming it; a cold region at 3 and a rewrite of the
  part (6); the change into 4, whose `Index` (7) names part 6; a kill;
  the writer open reads that durable log and writes region 2's
  tombstone, freeing the old part's region.
- `reg_p_rewrite_read_reach` (45): a cold region at 1; an item in
  region 0; a part of it (3) in region 1; the change into 2, whose
  `Index` (4) names it; the first cold region closed; a second cold
  region at 3 (its header written before the log `Index`); a log
  `Index` (5) in region 2 naming part 3 again; a rewrite of the part
  (6) in region 3; the change into 4, whose `Index` (7) names part 6.
  The reader starts its open; region 1's tombstone is written (its sync
  still pending through the open). The reader reads the five headers:
  region 1's is a mixed read of the tombstone's write (`-6` in its
  vector, a header that does not check), the others as written. It
  picks region 4, reads its log and part 6, and completes step 6 with a
  view holding part 6 while region 1 holds a tombstone.
- `reg_p_log_reach` (17): an item (2) in region 0; a cold region at 1;
  a part of the item (3) there, synced; a copy of the item's bytes (4)
  in region 1 and the move (5) that relocates it there; a log `Index`
  (6) in region 0 that names no part (the part's one entry moved, so
  the part is left out) and states the item inline at region 1; the
  item dropped (7); the cold region closed. Region 1 now holds nothing
  live, is not the base or a cold region, and is kept only because
  log `Index` 6 named it.
- `reg_p_mut_nologhold` (18): the same; then the live writer, whose
  hold lacks log `Index` 6's references, writes region 1's tombstone
  while that durable `Index` still names it.
- `reg_p_mut_nohf` (15): an item in region 0; the change into 1, whose
  header's sync fails (the position is held, `RetryMove`); the file
  grows, and a cold region at 2 (header 3) and a part (3) there are
  written and synced, which the guard forbids; the retry at position 3
  (header 4), synced; its `Index` (4) names part 3, written after the
  failed header attempt.
- `reg_p_base_reach` (23): an item in region 0; a cold region at 1 and
  a part of it, synced; the change into 2, whose `Index` names the
  part; the item dropped; the change into 3, whose `Index` names no
  part; region 1's tombstone, synced, and the rest of region 1
  punched, with no writer open (`NoPartFreed` needs the part gone from
  its slot).
- `reg_p_base_gone` (30): the same to the change into 2, whose
  `Index` names the part, with that `Index`'s sync pending. The reader
  opens: it reads a length of three, so its vector covers three
  regions, and reads their headers while the `Index`'s sync returns. It
  picks region 2, reads its log, and is to read the part. The item is
  dropped (synced); the file grows a fourth region, after the open read
  the log; the change into 3, whose `Index` names no part; region 1's
  tombstone, synced, and the rest of region 1 punched. The open's next
  part read finds the part gone from its slot, while its vector still
  holds region 1's old header (the cold region's); the file's header
  for region 1 is by then the tombstone.

### Does a failed `Index` need an inline hold of its own?

No, at these bounds. `HoldKept` checks every `Index` in the file under
the header it was written under that is the base's or a change's not
yet excluded, a failed one included, and every passing parts config
passes it. `reg_p_crash_failinline` shows the case is reached: a
failed change `Index` naming inline a region that is neither its own
nor the base, with the writer idle. The reason it holds: until the
change that excludes a failed `Index` completes, the writer commits
nothing, so the catalog the failed `Index` states is the writer's
catalog, which `Free` keeps. A failed `Index`'s parts keep their hold
(`w.held`, §R7.2, round 7).

### A header retry and parts

With `RetryMove`, a failed header sync leaves `w.n = -1`, and round 7's
writer could then write a part before the retry. §R6.3 sends a header
retry to step 2, past the parts, so the model now follows it:
`ChangeSyncBad` sets `w.hf` (with `Parts` only) and `PartWrite` needs
it clear; `Switch` and a writer open clear it. A writer open that
completes a change in progress may still write parts before its header,
as §R12 allows. The wider behaviour was not kept: it lets the model's
writer do what the design's does not, and a pass over it would say
nothing more about the design.

The invariant first used to show the need (no `Index` written while a
header position is held names a part) fails with the guard too: a
retry may name a part written before the failed header. The one that
separates the two models is `NoLateCold`: before any writer open, a
change's `Index` being synced names no part in a cold region whose
header was written after one of that change's failed header attempts
(a header at a held position with a `seq` above the base's). A writer
open is left out because it may write parts before completing a change.
`reg_p_np4` checks it and passes at its earlier count (501,357,
depth 27); `MutNoHfGuard`, the model without the guard, fails it in 15
states (`reg_p_mut_nohf`). It covers a part in a cold region opened
after the failed attempt, not one written after it into a cold region
already open. Without the guard, `reg_p_faults` (685,023 distinct
states), `reg_p_crash` (1,087,931) and `reg_p_np4` (510,942, without
`NoLateCold`) pass their other invariants, and `reg_p_crash_idxsame`
(385,665), `reg_p_close_crash` (549,082) and `reg_p_faults_crash`
(8,208,986) pass `WriterReopens`, `Durable`, `PunchSafe` and
`HoldKept` (scratch runs). No other passing parts config has failed
syncs, so none can reach a failed header. So `NoLateCold` on
`reg_p_np4` is the only check of the guard.

### §R12's rows about parts, again

Round 7's list ("§R12's rows about parts", above) said that two
completions and one row's open were not covered. This round covers
them:

- Row 2, "region change: parts and header synced, the new `Index` not",
  with the writer open completing the change at another position:
  `reg_p_np4`, reached by `reg_p_np4_redo`. In that trace the header's
  sync has not returned at the kill; the header is in the file because
  the page cache outlives a kill, which is the same state for the
  writer open. Every round 7 config has
  three positions, which the base, the in-progress position and the
  parts' cold region fill.
- Row 3, the change's `Index` naming new parts failing its sync, not
  adopted, the writer open completing the change at another position:
  `reg_p_np4`, reached by `reg_p_np4_redo_failed`.
- Row 5, "a part rewritten, the new `Index` durable, the old part's
  region not yet freed", with the next open and the free: a writer
  open, `reg_p_rewrite_open`, reached by `reg_p_rewrite_open_reach`; a
  reader's open, `reg_p_rewrite_read`, reached by
  `reg_p_rewrite_read_reach`. `reg_p_clean` still reaches only the
  state.

### Does the design hold?

**Yes, at the bounds run.** Every config in the table above, each with
the hold, passes, and the hold is needed at these bounds for the live
writer, a log `Index`'s addition included, and for a writer open (the
three mutations of the hold). No rule of the design was refuted, so no
rule change is proposed.

What this round does not cover:

- The hold in the non-parts configs (`IdxHold` off; above), and with
  the options and shapes no parts config has (above).
- The hold with a refresh: `reg_p_refresh`, the only parts config with
  one, does not test the hold (above).
- A close's `Index` adding to the hold: it has no effect in this model
  (above), so no config checks it.
- §R7.2's condition that a region holding a blob or a part still to
  name is not freed (a `Blobs` record synced for a `MoveBlobs` not yet
  committed, or a part synced for an `Index` not yet written), now in
  main's text, for blobs and for parts alike. The live writer closes a
  cold region when the sync of its header, of a `Blobs` record or part
  in it, or of a `MoveBlobs` naming it fails, or by `CloseCold` (with
  `Parts`). Each way it gives up the copies no `MoveBlobs` names yet and
  the pending part (`Unpend`), whose entries stay inline or in the part
  it was to replace. So a blob or part still to name is always in the
  open cold region, which `Free` keeps, and the condition never decides
  a free. With `IdxSame`, a retry can name again a part whose cold
  region has closed; the failed `Index` had named it, so `w.held` keeps
  that region.
- A reader with faults or a crash at parts' bounds; published views
  with parts; sources' metadata parts, the size rules and `ENOSPC`
  (as round 7).
- A refresh that meets a freed reference of a superseded `Index`: a
  refresh checks the final catalog's references and the parts it has
  not read, as before.

## Round 9 (2026-12-31): the region writer's file calls against `Regions.tla`

This round pairs each file call of the region writer, and each read of
the region readers, with the `Regions.tla` action it implements, and
settles the one pairing earlier rounds deferred: the left region's tail
punch, which the model takes inside `Switch` and the writer issues after
a later full sync.

### The table

The table describes the code and the model as they stood on 2026-12-31:
main after the region writer started writing `Index` parts (#179), the
model gained the `Index` hold (#180), and a writer open started zeroing
the header block of a position the file holds in part (#181), with this
round's `TailLate` added to the model. Both are still changing (a fix to `high_seq` at a
writer open, then the cleaner are next), so the rows name functions and
actions, not lines. The writer is `src/archive/v6/writer/regions.rs`
("regions.rs" below) and `src/archive/v6/writer/regions/parts.rs`
("w/parts.rs"); the readers are `src/archive/v6/region.rs`,
`region/open.rs` and `region/parts.rs` ("r/parts.rs"), with the parts of
§R5 and §R8.2 that live in `src/archive/v6/log.rs` and
`src/archive/store/mod.rs`.

Each row has one of four statuses:

- `matches`: the code and the model take the same step.
- `reordered`: the same step, in another place or grouping.
- `model only`: a model action with no code.
- `code only`: a code rule that writes, syncs, punches, frees or decides
  one of those, with no model action.

The model's writes never fail (only syncs, punches and, under
`PageDrop`, the pages a failed sync covered do), and every model sync is
§7's full sync. Both recur in the reasons below.

#### Writer: each `sys::` call

On 2026-12-31 (the writer writing parts and zeroing a header block held
in part at a writer open, before the `high_seq` fix at a writer open),
`grep -c 'sys::'` gives 21 lines in regions.rs and 6 in w/parts.rs; one
of each is the `use`, which leaves 20 and 5 lines with a call, 25 in
all. A line with two calls (`write_at(...)
.and_then(|()| sync(...))`) is split over two lines in the source, so
each call is one line and one row: W1 to W25.

| # | function | call | `Regions.tla` action | status | reason |
|---|---|---|---|---|---|
| W1 | `region_block_size` | `block_size` | none | `code only` | A query for the store's space report; it changes nothing. The model has no bytes or blocks. |
| W2 | `head_write` | `write_at` of the record | `WriteRec` (from `region_commit`: `AddItem`, `DropItem`, `CarryItem`), `LogIndex` (from `write_index_in_region`), `Close` (from `region_close`) | `matches` | One record at the log's end in the head region. A failed write is treated as a failed sync (`leave_after_failure`); the model's writes do not fail. `Close` writes the `Index` and `Closed` in one step; the code writes them in two `head_write` calls (row S20). |
| W3 | `head_write` | `sync` (`Full` or `Commit`) | `CommitSyncOK`/`CommitSyncBad`, `LogSync`, `CloseSync` | `reordered` | The zeros ahead (W4) come between the record's write and its sync; the model has no zeros. A `Commit` sync is not §7's full sync, which every model sync is. An explicit full sync (W8) comes before a free in `free_unkept_cold` and `free_after_full_sync`; `free_held` writes its tombstones with no full sync before them, after only the change's `Commit` syncs. |
| W4 | `zeros_ahead` | `write_zeros` | none | `code only` | §R7.5's zeros ahead of the log. A failure is not an error. The model has no zeros; a slot past the log holds 0 or an old record. |
| W5 | `region_write_marker` | `write_at` of a marker | `Marker` | `matches` | No sync of its own. A failed write leaves the region (`leave_after_failure`); the model's writes do not fail. |
| W6 | `run_punches` | `block_size` | none | `code only` | Rounds each punch to whole blocks. The model punches whole slots. |
| W7 | `run_punches` | `punch` | the tail cut in `Switch` (`TailPunch` with `TailLate`); the rest punch of `TombSync`; none for the close's punch of the zeros ahead | `reordered` (tail), `matches` (free), `code only` (close) | Issued only after §7's full sync returned (`after_full_sync_if`), never with `enospc`. The tail punch: §R7.3 below. The rest punch of a freed region: `TombSync`'s punch after its sync. The close's punch of the zeros ahead of `Closed` (§R7.5) has no model action: the model has no zeros. A failed punch is counted (`punch_failed`), as `PunchFail` leaves the slots. |
| W8 | `full_sync` | `sync(Full)` | `TombSync` (from `free_positions`); none from `free_unkept_cold`, `free_after_full_sync`, `region_sync_if_due` and `region_close` after a close at open | `matches` (tombstones), `code only` (the rest) | In `free_positions` it is the tombstones' sync. The full sync before a free (`free_unkept_cold`, `free_after_full_sync`) makes the commits that removed the regions' items durable; in the model every commit sync is full, so `Free`'s "acknowledged" is already durable. The cadence's sync (`region_sync_if_due`) and the close's when nothing is written have no model action for the same reason. A failure runs `file_sync_failed` (row S4). |
| W9 | `change_at` | `grow_to` | `Grow` (first disjunct) | `matches` | Growth before the header (§R7.3), at the change's position past the end. The model's `Grow` is its own step, enabled when the change has no free position; the code grows in the same call. A failed growth undoes the change's memory (row S6); the model's growth does not fail. |
| W10 | `change_at` | `write_at` of the head header | `StartChange` | `matches` | `StartChange` writes the header slot and moves to `hsync`. `HdrWrite` is the header write of `MutHdrAfterIndex` (the `Index` first), not the code's: it has no code (row M5). |
| W11 | `change_at` | `sync(Commit)` of the header | `HSyncOK`, `ChangeSyncBad` | `matches` | A failure holds the position and retries the change elsewhere from step 2 (`Pending::Header`, `parts_done: true`): `RetryMove`'s branch of `ChangeSyncBad` with `w.hf`. |
| W12 | `write_change_index` | `write_at` of the change's `Index` | `IdxWrite`; `IdxRetry` (from `retry_index`) | `matches` | The retry writes the same record from memory (`Pending::Index` keeps it): `IdxRetry` with `IdxSame`. |
| W13 | `write_change_index` | `write_zeros` in the new region | none | `code only` | §R7.5's zeros ahead in the new region, between the `Index`'s write and its sync. A failure is not an error. |
| W14 | `write_change_index` | `sync(Commit)` of the `Index` | `ISyncOK`, `ChangeSyncBad` | `reordered` | `ISyncOK` does the sync and `Switch` in one step, the tail cut included. The code completes the change after the sync returns (`complete_change`, row S9) and issues the tail punch after a later full sync (§R7.3 below). A failure: `ChangeSyncBad` with `w.hok` (`Pending::Index`), the parts it names held (`note_index`, row S7). |
| W15 | `free_positions` | `write_at` of a tombstone | `Free(p)` with `Tomb` | `reordered` | The code writes the tombstones of every position it frees, then one full sync (W8), then the punches; `Free` and `TombSync` take one position at a time. Paired for a position a change held and then released (`free_held`), a writer open's deferred frees (`free_held`, `free_after_full_sync`), and a closed cold region nothing keeps (`free_unkept_cold`). `Free` of a left head region that a commit emptied has no code (row M1). A failed tombstone write leaves the region free and unpunched. |
| W16 | `adopt_regions` | `sync_dir` (unix) | none | `code only` | A create killed between its rename and its directory sync (FORMAT-v6 §9). The model has no directory. |
| W17 | `rewrite_tail` | `write_at` of the base's tail | `Reopen` (`d1`, `rew`) | `matches` (no change in progress), `reordered` (a change in progress) | §R6.4 step 2: the base's log written again from the markers before its last record with operations, `Index` or `Closed`. Merged into `Reopen`'s one step. With a change in progress `adopt_regions` does not call `rewrite_tail` (it completes the change instead), while `Reopen` still writes the base's log again. |
| W18 | `rewrite_tail` | `sync(Commit)` | `Reopen` (`dcells' = d1`, `synced'`) | `matches` (no change in progress), `reordered` (a change in progress) | Merged into `Reopen`'s step; a failure fails the open. With a change in progress the code does not sync here; `Reopen` still syncs the rewritten log, and the code's next sync is of the cold region's header it opens for the parts it writes first (W23), or, with no part to write, of the change's header (W11): `adopt_regions` starts with no cold region open. When the file holds a position in part, the zeros' sync (W25) comes before either, right after the directory sync, and before the tail's rewrite when there is one; it does not come between the rewrite and its sync. |
| W19 | `write_parts_into` | `write_at` of a part | `PartWrite(q)` | `reordered` (one new part, holding what `PartWrite` writes), `code only` (any other) | The code writes every part a plan needs, then one sync (W20). `PartWrite(0)` holds every entry no part holds, and `PartWrite(q)` the live entries of `q`; the code's part holds the oldest inline entries of one source, up to a size, or a source's metadata, and the rest stays inline. `PartWrite` needs `w.pq = 0`, which an `Index`'s sync restores by naming the part, or `Unpend` by giving it up: an `Index` that names two or more parts no earlier `Index` named has no model behaviour. |
| W20 | `write_parts_into` | `sync(Commit)` of the parts | `PartSync` | `reordered` (one new part, holding what `PartWrite` writes), `code only` (any other) | One sync for the batch (W19). When the batch opens a cold region part way, that header's sync (W23) already covers the parts written before it. A failure closes the cold region and gives up the attempt's parts (`cold_failed`), as `PartSync`'s failure does; it also runs `file_sync_failed` (row S4). |
| W21 | `open_cold` | `grow_to` | `Grow` (second disjunct) | `matches` | A cold region at the growth position. `write_parts_into` sets `cold = None` before it calls `open_cold`, so a failure closes nothing and does not count toward the cap (`cold_failed` counts only when it closes an open cold region); the model's growth does not fail. |
| W22 | `open_cold` | `write_at` of a cold header | `OpenCold` | `matches` | `OpenCold` had no code before parts; it has now. The position is the lowest free one (`Rule::LowestFree`), as `Min(FreePos)`. |
| W23 | `open_cold` | `sync(Commit)` of the cold header | `ColdSyncOK`, `ColdSyncBad` | `matches` | The code's failure also holds the position until the next change completes and counts toward the cap (row S15); `ColdSyncBad` does neither. |
| W24 | `clear_partial_header`, from `adopt_regions` | `write_at` of zeros over the part of the last position's header block the file holds, when the file holds that position in part | none | `code only` | §R6.4, "A position held in part": a growth whose length change was lost while its header block landed leaves a header the vector does not hold, whose `seq` a later header could reissue. The model has no position the file holds in part: `Grow` adds a whole position, and its growth does not fail. It does not run when the file holds every position whole. The zeros are written whatever the block reads. A failure fails the open. |
| W25 | `clear_partial_header` | `sync(Full)` of the zeros | none | `code only` | As W24. It comes right after the directory sync (W16) and before every other write of the open (W17, the parts, the change). It is a direct `sys::sync`, not through `after_full_sync_if` (S26), so it runs no queued punch (there are none at an open) and does not set `last_full_sync`. A failure fails the open. |

The create's calls are in `src/archive/v6/writer.rs` (`create_in`: the
image, growth to region 0's end, a full sync, the rename and its
directory sync), not in these two files. They are the model's `Init`, a
file whose region 0 holds its header and `Index`, synced: `matches`.

#### Writer: state changes and rules

| # | function | change | `Regions.tla` action | status | reason |
|---|---|---|---|---|---|
| S1 | `region_commit` | catalog tried and reverted before anything is written; applied (`try_commit`) before the write and reverted if the write or sync fails; `end`, `synced_end`, `synced_number`, `next_number`, `marker_due`, live counters and the writer's parts (`parts_on_commit`) after the sync returns | `CommitSyncOK` (`k`, `good`, `num`, `gnum`, `cat`, `mark`) | `reordered` | The catalog is tried and reverted, then applied before the write and reverted if the write or sync fails; the other fields change after the sync returns. `CommitSyncOK` changes them all after the sync. |
| S2 | `region_commit`, `leave_after_failure` | a failed write or sync: catalog reverted, `Pending::Leave { abandoned: true }`, the cap counted | `CommitSyncBad` (`w.ab`, `w.fl`) | `matches` | `NeedChange == w.ab \/ w.k > K`, and `WriteRec`, `Marker`, `Close` and `LogIndex` need `~NeedChange`. The mutation `StayAfterFailure` (`DENDRO_REGION_MUTATION`) returns before `pending` is set, so the next commit is written in the same region: a `WriteRec` the model does not enable, which breaks `WriteRec`'s `~NeedChange` guard (an unconditional rule). |
| S3 | `region_write_marker` | a failed marker write leaves the region | none | `code only` | The model's writes do not fail. |
| S4 | `file_sync_failed`, `region_sync_if_due` | a failed sync of a part, a cold header or a full sync leaves the head region when it holds bytes written since its last synced record (an owed marker); `region_sync_if_due` leaves it after any failed full sync | none | `code only` | `PartSync`'s, `ColdSyncBad`'s and `TombSync`'s failures leave `w.ab` as it was. The model's writer may go on in the region, since its forward read steps over one lost marker (`TFwd`); the code may not. The region change the code then makes has no model step unless the region is full: `StartChange` needs `NeedChange`. |
| S5 | `change_at` | `high_seq`, `in_use`, `ends`, `space` set before growth and the header write; `high_head_seq` and `free` after growth, before the header write | `StartChange` (`w.high`, `w.use`, `w.n`, `w.nh`), `ChangeSyncBad` | `reordered` | The model updates `w` in the step that writes the header. The code sets its memory first, because the `Index` it encodes before the header names the new region. A failed growth, a failed `stat` or an oversized `Index` takes all of the first group back, the seq included (`undo(self, false)`). A failed header write or sync takes back `in_use`, `ends` and `space`, keeps the seq, `high_head_seq` and `free`, and holds the position (`undo(self, true)`), as `ChangeSyncBad` keeps `w.high`. |
| S6 | `change_at`, `prepare_parts` | an `Index` too large for an empty region, or a failed growth: nothing written, the change stays owed | none | `code only` | No write. The model has no sizes and its growth does not fail (`ENOSPC` is not modelled). |
| S7 | `write_change_index`, `write_index_in_region` | `note_index` before the `Index` write: its parts and references are held until a change completes, whether the write and sync return or not (§R7.2) | `ChangeSyncBad` and `LogSync`'s failure (`HoldParts`), `Switch`'s and `LogSync`'s `w.li` (`IdxHold`), `CloseSync`'s `LiAdd` and `HoldParts` | `reordered` | The code holds from the write; the model adds a failed `Index`'s parts at its failure and a synced one's references when its sync returns. A failed `Index`'s inline references are held in the code (`index_named`); in the model `w.cat` keeps them until the change that excludes it completes (round 8, "Does a failed `Index` need an inline hold of its own?"). |
| S8 | `write_change_index` | a failed `Index` write or sync: `Pending::Index` | `ChangeSyncBad` with `w.hok` | `matches` | `RetryIdx`: the next attempt writes the `Index` alone (W12). |
| S9 | `complete_change` | the new region is the base: `head`, `index_file`, `zeros_to`, `synced_end`, `pending` cleared, `reset_index_hold`, the tail punch queued in `punches`, then `free_held` and `free_unkept_cold` | `Switch` (from `ISyncOK`) | `reordered` | The tail punch is queued, not issued (§R7.3 below). With `TailLate` the model queues it too (`w.tq`) and the pairing is `matches`. The frees that follow are `Free` steps the model takes later, at any idle state. |
| S10 | `free_held` | frees the positions the change held and the writer open's deferred frees | `Free(p)` of `w.held` (`FixFailedHold`), and of `Reopen`'s held set | `matches` | The tombstones are one batch (W15). |
| S11 | `free_unkept_cold` | frees closed cold regions nothing keeps, after a full sync; nothing while a change is owed or in progress | `Free(p)` of a cold region (`w.lp`, `w.li` kept) | `matches` | `Free` needs the region outside the catalog's regions, `w.lp`'s, `w.li` and `w.held`, and not the base, the change's or the open cold region; a pending part is always in the open cold region. The code also keeps the writer's parts, whose region can be closed (S18). |
| S12 | `free_positions` | after the full sync: `free` marked punched; after a failed one: the rest punches dropped, the region free and unpunched | `TombSync` | `matches` | |
| S13 | `leave_after_failure`, `count_failure`, `stopped_error` | the cap: `stopped` | `Fl1`, `CapStop` | `matches` (the cap), `code only` (a stopped writer's full sync, punches and close) | `region_commit`, `region_write_index` and `region_change` return the stopped error. `region_sync_if_due` does not check it, so a stopped writer can still run a full sync and issue queued punches, and `region_settle` returns `Ok` when nothing is pending; a close writes its `Index` and `Closed` unless a change is owed. The model's stopped writer takes no step. |
| S14 | `region_change`, `take_position` | `Pending::Leave`: lowest free (`Rule::LowestFree`); `Pending::Header`: lowest free whose block is a tombstone or does not check (`Rule::NotChecking`); `Pending::Index`: the `Index` alone; parts first unless `parts_done` | `NewPos` (`ChangePos`, `HdrFree`, `HdrMoved`), `IdxRetry`, `PartWrite` before `StartChange` (`w.n = -1`), `w.hf` | `matches` | `MoveBack = "none"`: `take_position` never takes a held position. |
| S15 | `cold_failed`, `cold_header_failed` | a cold region closed after a failure counts toward the cap; a failed cold header holds its position until the next change completes | `ColdSyncBad`, `PartSync`'s failure | `code only` | `ColdSyncBad` closes the cold region but neither counts it nor holds the position; `Free` may take that position at once. The code's rule is stricter: every behaviour of the code here is one of the model's. |
| S16 | `take_position` | under `enospc`, prefer an unpunched free position | none | `code only` | `ENOSPC` is not modelled. |
| S17 | `prepare_parts`, `plan`, `write_parts` | the rewrite rule's plan; a failed attempt gives up its parts and puts each cold region's `end` back | `IdxRec`'s `pt` and `dead`; `PartWrite(q)`; `PartSync`'s failure | `matches` (a part whose every entry is dead; a part replaced by one holding exactly its live entries, in another cold region), `code only` (any other part dropped) | An `Index` of the model leaves out a part with no live entry, and `w.pt` is then the parts it names. `PartWrite(q)` writes exactly the live entries of `q`, and only when `q` is not in the open cold region. The code drops a part with live entries, which go back inline; new parts then take the oldest inline entries of one source, so one can hold entries of several old parts, lie in the same open cold region, or not be written at all. Sizes, the threshold and "half or more dead" are not modelled (README). |
| S18 | `write_parts_into` | a part that does not fit closes the cold region (`cold = None`) and opens another; the parts already written in it are kept | `CloseCold`, then `OpenCold` | `matches` (every part in the closed region is one an `Index` whose sync returned has named), `code only` (it holds a part no `Index` names yet) | With no part still to name (`w.pq = 0`) `CloseCold` only closes the region. With one, `CloseCold` gives it up (`Unpend`). The code keeps the parts written in the region it closes, and the next `Index` names them (test `a_closed_cold_region_with_unnamed_parts_is_kept`). §R7.2's condition on a part still to name therefore decides a free in the code (`free_unkept_cold` keeps the writer's parts) and never in the model. |
| S19 | `write_index_in_region` | an `Index` in the head region (a request's, or a close's), the owed marker first, a change instead when one is owed, the parts cost is over (`parts_cost_over`), or it does not fit | `Marker`, `LogIndex`, `LogSync`; `StartChange` | `matches` (with parts), `code only` (without parts; a change for the parts cost) | The model's `LogIndex` needs `w.pt # {}`, an `Index` that names parts. The code also writes one that names none; the model has no action for it. It restates the catalog, and holds what it names (`index_named`) until the next change completes, which the model does not show once a later commit drops an item. A change made because the parts cost is over has no model step: `StartChange` needs `NeedChange`. `parts_cost_over` reads `len_now` for the limit a reader sets from the file's length. |
| S20 | `region_close` | the owed change, then an `Index` unless the log already ends in one (`write_index_in_region`, its own `Commit` sync), then `Closed` (`head_write`, `Full`), then the punch of the zeros ahead | `Close`, `CloseSync` | `reordered` | `Close` writes both records and syncs once; the code syncs the `Index` before writing `Closed`, so a reader can see the `Index` alone. When the `Index` names parts that state is a `LogIndex` whose sync returned; when it names none, it has no model state (S19). The code writes no `Index` when the log already ends in one (`index_ends_log`), while `Close` always writes both. If `Closed` does not fit after the `Index`, a region change comes first and `Closed` follows its `Index`. A close with nothing written since a clean open runs only a full sync (W8). |
| S21 | `adopt_regions` | §R5 under the lock; the newest `Index` read again for `high_seq` and the ends; with no change in progress `rewrite_tail`, with one held (`Pending::Header`, `parts_done: false`) and completed at another position, else `Pending::Leave` unless the log ends in `Closed`; `adopt_parts`; `index_names` (every `Index` in the base's log, inline and through parts); `region_frames`'s reads of the regions the catalog names, for the live counters; the orphans freed after a full sync, or deferred while a change is owed | `Reopen` | `matches`, `code only` (the next change's `prev_end` and `first_number` after a trailing marker) | `Reopen`'s `li` is `IdxRefs` of every `Index` in the base's log when `Parts` is on (not `IdxHold`, which governs the live writer's `LiAdd`), which is `index_names`: `Parts` covers the writer open's keep set the journal once listed as uncovered. `high_seq`: the code takes the vector's highest and the newest `Index`'s section; `Reopen` takes every `Index` in the log (`HighSeq`). The two agree because each later `Index` in one log was written with a `high_seq` at least the earlier ones'. The model lets `Free` take an orphan at any idle state; the code frees after the change completes, a subset. With an unclean end, `Reopen` sets `good` and `gnum` to the log's end, markers included; the code's `synced_end` and `synced_number` stop at the last record with operations, `Index` or `Closed`. After a trailing marker the next header's `prev_end` and `first_number` are lower than the ones `StartChange` writes from that state; a live writer's owed marker gives the same shape (`FixPrevEnd`, `Marker`). |
| S22 | `region_settle` | a change owed after a failure is made before an empty commit reports success | `StartChange` (enabled by `NeedChange`) | `matches` | |
| S23 | `parts_on_commit` | a commit's `SetIdentity` stops naming its source's metadata part: the part leaves the writer's parts | none | `code only` | It writes nothing, but decides what the next `Index` names and what `free_unkept_cold` keeps (the writer's parts). The model has no metadata parts; a part leaves `w.pt` there only when `PartWrite(q)` replaces it, when an `Index` leaves it out because no entry of it is live, or when its cold region closes before an `Index` names it (`Unpend`). |
| S24 | `region_commit` | a commit that does not fit an empty region beside the next `Index` as planned, or beside the change's `Index`, is refused | none | `code only` | Nothing is written, unless the refusal comes after a change it made (S25). The model has no sizes. |
| S25 | `region_commit` | a record that does not fit the head region with a marker after it: `region_change` first | `StartChange` (enabled by `NeedChange`'s `w.k > K`) | `matches` | The model's region is full at `K` records; the code's when the bytes do not fit. |
| S26 | `after_full_sync_if`, from `region_commit`, `full_sync` and `region_close` | after a full sync: `last_full_sync` set, `unsynced` cleared, the queued punches run (`run_punches`); after a commit's `Commit` sync: `unsynced` set | none | `code only` | These choose the next commit's sync (`Full` once `DURABLE_INTERVAL` has passed since the last full sync, else `Commit`) and whether `region_sync_if_due` runs a full sync. Every model sync is §7's full sync, so the model has no such choice. Running the punches here is §R7.3's order (W7, and the tail punch below). Syncs of a header, an `Index` (a change's, or one in the head region), parts, the rewritten tail, the zeros or a cleaning operation's `Blobs` records (W11, W14, W3's for an `Index`, W20, W23, W18, W25, and the sync in `write_blobs`) do not pass through it (`write_blobs` came with the cleaning operations, after this table). |

#### Model actions with no code, and environment steps

| # | `Regions.tla` action | status | reason |
|---|---|---|---|
| M1 | `Free(p)` of a left head region a commit emptied | `model only` | No code frees a left head region today; it stays in use until a writer open finds it unnamed. |
| M2 | `MoveItem`, `CopyBlob`, and their `ColdSyncOK` (`bsync`), `ColdSyncBad` (`bsync`) | `model only` | Cleaning's `Blobs` copies and `MoveBlobs` are not built in the region writer. `CarryItem` is a `WriteRec` of a `CarryRows` commit, which `region_commit` writes like any commit. |
| M3 | `StartRetry` (`MutRetrySameMem`) | `model only` | A mutation's action. |
| M4 | `OpenReadBack` (`MutOpenReadBack`) | `model only` | A mutation's action. |
| M5 | `HdrWrite` (`MutHdrAfterIndex`) | `model only` | A mutation's action: the header after the `Index`. |
| M6 | `Kill`, `Power`, `Evict` | `matches` | Not writer code: the simulation's kill, power loss and eviction of a page a failed sync dropped (its fault injection). |

The `ENOSPC` move of an `Index` (§R7.6: a failed `Index` under
`ENOSPC` moves to an unpunched free region with a new header) is not a
model action: `ENOSPC` is not modelled (README). The code does not move
either; it retries the `Index` in place (`Pending::Index`). It is a
format rule with neither model nor code, not a `model only` row.

#### Readers

The readers read through `ReadAt`, not `sys::`. Each row is a read the
code makes that a `ReaderStep` disjunct covers.

| # | function (file) | read | `ReaderStep` disjunct | status | reason |
|---|---|---|---|---|---|
| R1 | `Vector::read` (region.rs), from `read_vector` (open.rs) | `len_now` | `StartOp` (an open), then `OLen` | `matches` | §R5 step 2's length. |
| R2 | `Vector::read`, `read_slot` (region.rs) | each header block | `OHdr` | `matches` | One position a step in the model. |
| R3 | `open_capped` (open.rs) | `read_vector` again after the attempt | `OS6Len`, `OS6` | `matches` | §R5 step 6. An error defers to this read and the two-attempt rule (`FixErrReread`). |
| R4 | `attempt` (open.rs) | `len_now` (`file_len`) | none | `code only` | Bounds the search's budget; the model's search is one step with no size. |
| R5 | `attempt`, `index_checks` (open.rs) | the newest head's `Index` | `OPick` (`IndexOK`) | `matches` | |
| R6 | `region_holds_a_record` (log.rs), from `attempt` | the rest of the newest head region | `OSrch` | `matches` | The model reads the search in one step. |
| R7 | `attempt`, `index_checks` again | the `Index` after the search found a record | `OReIdx` | `matches` | Restart if it checks now, else an error. |
| R8 | `attempt` (open.rs) | the base's `Index` number against `first_number` | `OPick`, `OSrch` (`IndexOK`'s `num = fn`) | `matches` | |
| R9 | `region_log` (log.rs), from `attempt` | forward record reads of the base's log, a lost marker stepped over | `OLog` | `matches` | One record (or a lost marker and a record) a step. |
| R10 | `region_log` (log.rs), `parts::load`/`resolve` (r/parts.rs) | the parts of every `Index` in the log, after the log is walked: the last `Index`'s merged, the earlier ones' checked | `OMeta`'s parts branch | `matches` | The model too reads every part after the log. |
| R11 | `region_log` (log.rs) | the references of the final catalog and of every `Index` in the log against the vector | `OMeta`'s items branch | `matches` | With `IdxHold`, `TIdxRefs`. |
| R12 | `parts::load` (r/parts.rs), a body the cache holds | `read_exact_at(&mut [], ..)` | `OMeta`'s parts branch (an open); none (a refresh) | `matches` (an open), `code only` (a refresh) | A zero-length read. In an open `check_headers` is off: the region is looked up in the attempt's vector and nothing is read. In a refresh it is followed by a read of the region's header, for a part the view has read already; `NewParts` leaves those out. The model has no cache. |
| R13 | `Mapped::read_exact_at` (region.rs) with `check_headers`; `blob_at` (store/mod.rs) | the bytes, then `read_region_header`; on a CRC mismatch `blob_at` opens the file afresh and reads again | `BBlob`, `BHdr` | `matches` | §R8.3. `MutNoBlobHdr` drops the header read. `blob_at`'s fresh open gives `Evicted` when the fresh catalog no longer locates the blob there. |
| R14 | `refresh_region_view` (store/mod.rs) | `read_region_header` of the view's head | `StartOp` (a refresh), then `FHdr` | `matches` | §R8.2 step 1. |
| R15 | `refresh_region_view`, `read_tail` | the view's last record's tail | `FFwd`'s slot check | `matches` | |
| R16 | `refresh_region_view`, `read_framed`, `after_lost_marker` | forward reads from the view's end, to `prev_end` for a view of a change in progress | `FFwd` | `matches` | |
| R17 | `refresh_region_view`, `parts::resolve` with `check_headers` | the parts each new `Index` names, each followed by its region's header | `FPres` (`NewParts`, `PartOK`) | `reordered` | The code reads them in step 2, before the probe; the model in the presenting step, after it. |
| R18 | `probe` (store/mod.rs) | `len_now`, then each header, a block that does not check and differs from the vector read again up to `PROBE_RE_READS` (3) times | `FLen`, `FProbe`, `FLen2` | `matches` | `Probe5`/`Probe6`: one pass, no second length read; `ReReads = 3`. |
| R19 | `probe_moved` (store/mod.rs) | none (the probe's vector) | `FEval` (`above`, the bound, `goneA`, `goneB`) | `matches` | |
| R20 | `in_progress_moved` (store/mod.rs) | the in-progress change's `Index`, then its header | `FIpIdx`, `FIpHdr` | `matches` | `FixIPHdr2`. |
| R21 | `tail_still_checks` (store/mod.rs) | the view's last record and every record step 2 found, in one read | `FEval`'s `gone` ("tail") | `matches` | |
| R22 | `refresh_region_view` | a new record that names a region the view's vector lacks | `FPres` (`miss`: the header read and added, §R8.3) | `model only` | The code opens the view again instead of extending the vector. |
| R23 | `refresh_region_view`, `read_ref` | the final commit's blobs (§R2.4) | none | `code only` | The model's records are whole: a commit's blobs check with it. |
| R24 | `region_held_back`, `open_region_view` (store/mod.rs) | a synced view leaves out a final commit with operations: `region_held_back` reads the next record; `open_region_view` frames the last commit again and runs a second, capped open (`open_capped`) with its own vector reads, which can return `Evicted` | `OpenDone`, `NewIds` (`Pub`) | `reordered` (an open that leaves it out), `matches` (a refresh that leaves it out), `code only` (the commit kept because the record after it checks by then) | `OpenDone` and `NewIds` cut the list in one step with no read, whenever the forward read found nothing after the commit. The code reads the record after the commit later (in a refresh, after the probe): if it checks by then, the view ends at the commit, without that record. To leave the commit out, an open opens again with the log cut at its start. A refresh also keeps the commit when a later head header its probe read names a `prev_end` at or after it. |
| R25 | `not_behind` (store/mod.rs) | the fresh open against the held view | none | `code only` | A file copied in place; the model has one file. |
| R26 | `rebuild_live` (log.rs), from `region_log` | the meta of each record the log's last `Index` lists in `LiveRecords`, after the log is walked and the parts are read | `OMeta`'s items branch | `matches` | One that does not check is an error of the attempt, which defers to the second vector read and the two-attempt rule (R3). The model checks every item of the final catalog that lies in a head region; the code re-reads only the records `LiveRecords` lists. |
| R27 | `blobs_check` (log.rs), from `region_log` | every blob of the log's final commit (§2.4) | none | `code only` | The model's records are whole, as R23. |
| R28 | `refresh_region_view` (store/mod.rs) | `len_now` for the parts budget | none | `code only` | Bounds the parts read in step 2, as R4 bounds the open's search; the model has no sizes. |
| R29 | `read_header` (log.rs), from `open_seeded` | `len_now`, the magic and the file's `Header` record | none | `code only` | Written at create and not changed after. The model has no file header. |
| R30 | `build` (log.rs), from `region_log` | each record from the log's last `Index` on, read again after the walk | none | `code only` | A record that reads differently is an error of the attempt, which defers to the second vector read (R3). `OLog` reads each record once. |

Counts: 25 call rows (W1 to W25), 26 state rows (S1 to S26), 6 model
rows (M1 to M6), 30 reader rows (R1 to R30), 87 in all. A row with more
than one status (W7, W8, W17, W18, W19, W20, S13, S17, S18, S19, S21,
R12, R24) counts once under each: `matches` 48, `reordered` 15, `code
only` 33, `model only` 6.

Corrected 2026-12-31: rows S18, S26, W24 and R24, and S4 and S17 in
"What this round finds".

### Calls the simulation can split, and reorderings

Model actions the code splits across calls between which the
simulation can run another task, a kill or a power loss:

- `ISyncOK`: the `Index` sync (W14) and `Switch`'s memory update
  (`complete_change`) are one step in the model; in the code
  `complete_change` follows the sync's return, then `free_held`'s
  tombstones and full sync, then `free_unkept_cold`. A kill between
  them leaves a completed change whose held positions are not freed: a
  writer open frees them (`Reopen`'s orphans).
- `Switch`'s tail cut, split from the change by `TailLate` (§R7.3 below).
- `Close`: two records with two syncs (S20).
- `Free` and `TombSync`: the code writes several tombstones, syncs once
  and punches each region (W15, W8, W7).
- `PartWrite` and `PartSync`: several parts, one sync (W19, W20).
- `StartChange`: the code sets its memory, grows (W9), writes the header
  (W10), in three calls; a kill between the growth and the header is
  §R12's "growth before the header" row, which `Grow` as a step of its
  own covers.
- `Reopen`: the reads of §R5, the directory sync (W16), the tail's
  rewrite and sync when no change is in progress (W17, W18), and the
  parts' reads. The change and the frees that follow, before the open
  returns, are the model's own later steps. A kill between them leaves
  a writer that never returned; the next open starts over.
  `Reopen`'s sync of the base's tail is atomic in the model; in the code a
  power loss can come between the rewrite and its sync, which leaves
  what a power loss just before the open could have left. The zeroing
  of a header block held in part (W24, W25), when it runs, comes between
  the directory sync and the rewrite.

Reorderings: the tail punch (W7, W14, S9); the zeros ahead between a
record's write and its sync (W3, W4, W13); the catalog applied before a
commit's write (S1); the change's memory before its header (S5); the
`Index` hold from the write (S7); the batches of tombstones and parts
(W15, W19, W20); the close's two syncs (S20); a writer open with a
change in progress, which does not write the base's tail again (W17,
W18); and on the reader's side the refresh's parts read before the
probe (R17), and the capped second open that leaves out an unsynced
commit (R24).

### The rule switches

Each switch of `Regions.tla` on 2026-12-31 and the code site that
implements its rule (the mutations, `Mut*`, are not listed; the fault
switches `PowerLoss`, `SyncFail`, `PageDrop`, `PunchFail`, `PunchLazy`,
`MixedRead` are the simulation's faults, not rules):

- `FixFailedHold`: `free_unkept_cold` returns while a change is owed or
  in progress, and the held positions are freed only in
  `complete_change` (`free_held`).
- `FixErrReread`: `open_capped` reads the vector again after a failed
  attempt, restarts if it moved, and reports an error only when two
  attempts read the same vector and met the same error.
- `FixRefreshProbe`: `refresh_region_view` runs the probe (step 3)
  after every forward read, whatever step 2 found.
- `FixPrevEnd`: `fresh_prev` takes `synced_end`, the end of the last
  record whose sync returned (mutation `PrevEndPastMarker`).
- `FixDropGone`: `tail_still_checks` (the refresh's tail re-read); a
  blob read is `blob_at`, which opens the file afresh on a CRC mismatch
  (`read_failed`'s `Evicted` for a region read whose header changed is
  §R8.3's rule, not this one); the open's restart on a gone record is
  `open_capped`'s vector comparison, and with an unchanged vector its
  same-error-twice rule.
- `FixIPHdr`: no code site; `FixIPHdr2` replaced it.
- `FixIPHdr2`: `in_progress_moved` reads the in-progress `Index`, then
  that position's header.
- `Probe5`: `probe` (one length read, one pass) and `probe_moved`'s
  `head_seq` test.
- `Probe6`: `probe`'s re-reads (`PROBE_RE_READS`), `probe_moved`'s gone
  checks (a) and (b), and the probe's vector kept by the view.
- `ProbeOff`: `{"own"}` in the configs; with `Probe5` its other pieces are
  off, which is `probe`'s single pass.
- `PresentFirst`: off; `refresh_region_view` opens again before it
  presents. No code site for it on.
- `MarkerDrop`: no code site under `Probe5`, where the model does not use
  it; a view of a change in progress stops at `prev_end` (`bounded`).
- `RetryIdx`: `Pending::Index` and `retry_index`; `adopt_regions` holds
  an in-progress position and completes the change at another.
- `IdxSame`: `retry_index` writes the same record from memory.
- `RetryMove`: `change_at`'s failure holds the position and sets
  `Pending::Header`; `take_position(Rule::NotChecking)` takes another.
- `MoveBack`: `"none"`; `take_position` never takes a held position.
- `HSBound`: `Bound::of` (open.rs) and `probe_moved`'s bound test.
- `CapN`: `count_failure` and `stopped` (mutation `NoCap`).
- `Tomb`: `free_positions` (tombstones, one full sync, punches of the
  rest).
- `Parts`: w/parts.rs (`prepare_parts`, `write_parts`, `open_cold`),
  the writer open's `index_names` (`Reopen`'s `li`, S21), and r/parts.rs.
- `IdxHold`: the writer's `note_index` and `reset_index_hold`; the
  reader's `region_log`, which resolves every
  `Index` in the log.
- `TailSure`: no code site; the writer's punch can fail
  (`punch_failed`) and nothing overwrites the tail.
- `OpenPunchEarly`, `HoldToHeader`: round 1's unsafe rules; no code site.
- `Markers`, `Closes`, `Clean`: `sync_markers`, `region_close`; `Clean`
  has none (M2).
- `TailLate`: `complete_change` queues the punch in `punches`;
  `run_punches`, from `after_full_sync_if`, issues it.
- `Restarts`: `RESTARTS` (8) in open.rs, the bound of `open_capped`'s
  attempts and of `open_region_view`'s loop.
- `ReReads`: `PROBE_RE_READS` (3) in store/mod.rs.
- `Pub`: a view opened with `synced` (`open_region_view`, and
  `region_held_back` in the refresh), which leaves out a final commit
  whose sync is not known to have returned.

### §R7.3: the tail punch

§R7.3: "Every punch follows §7's full sync of what was written before
it (§R7.2, §R6.3 step 4, §R6.5), never precedes it." The code follows
it: `complete_change` queues the left region's tail (from its
`prev_end` to the region's end) in `punches`, and `run_punches` issues
it from `after_full_sync_if`, after a full sync returns. Two cases:

- Immediate: `complete_change` ends with `free_held`. When the change
  held positions, or a writer open deferred frees, `free_held` calls
  `free_positions`, which writes the tombstones and calls `full_sync`;
  its `run_punches` issues the tail punch inside `complete_change`.
  This needs at least one tombstone write to return (with none,
  `free_positions` returns before the sync) and the full sync to
  return (on failure the tail punch stays queued; only the rest punches
  of the regions just tombstoned are dropped). Under `enospc`
  `run_punches` drops every queued punch. `complete_change` then calls
  `free_unkept_cold`, whose full sync, before its tombstones, issues
  the tail punch too when it has a closed cold region nothing keeps to
  free and the sync returns. So the punch is issued inside
  `complete_change` when it frees held positions, deferred frees or
  cold regions nothing keeps.
- Later: with none of those to free, the punch waits for the next full
  sync:
  the next commit whose sync is `Full` (after `DURABLE_INTERVAL`), the
  cadence's sync, a free's, or the close's. More commits into the new
  head, reader steps and another region change can come first. A kill
  loses the queue.

No existing action or config covered this. `ISyncOK` does the `Index`
sync and `Switch` in one step, and `Switch` cuts the tail in it (the
comment on `TailSure` says so). `PunchLazy` makes a punch durable late;
it does not issue it late. `PunchFail`'s branch of `Switch` leaves the
tail for good, which is the case where the late punch never comes, not
one where the tail goes away later. So this round adds it to the model
as its own writer action:

- `TailLate`: `Switch` no longer cuts the tail; it queues
  `<<position, prev_end, left header>>` in `w.tq`.
- `TailPunch(t)`: enabled at any idle (or closed) writer state while the
  position still holds the left header, before the position is reused;
  it cuts the slots from `prev_end` on, or under `PunchFail` fails.
  `Free(p)` drops the entry for `p`; `Kill`, `Power` and `Reopen` lose
  the queue (`Reopen` builds `w` afresh). `PunchLazy` leaves the cut out
  of `dcells` as for any punch.
- `TailBad`: a late punch that removes a slot the durable log's catalog
  (or, with `IdxHold`, any `Index` in it) names, or the durable base,
  sets `punchBad` (`PunchSafe`).

The model has no full-sync notion apart from its syncs, which are all
full, so `TailPunch` may come at any idle state after `Switch`, the one
straight after it included. That is earlier than or as early as the
code's punch in both cases: the immediate case is `Switch`, then `Free`
and `TombSync` of the held positions, then `TailPunch`; the later case
is `TailPunch` after any number of steps. `TailLate` and `TailSure`
exclude each other (`ASSUME`): a late punch is what `TailSure` rules
out. One exception: a writer stopped at the cap can still issue a queued
punch from `region_sync_if_due`'s full sync (S13), while the model's
stopped writer (`CapStop`, `pc = "down"`) takes no step, `TailPunch`
included. `CapN` is 0 in every late config, so no writer stops there and
the results stand.

In `reg_late_base` and `reg_late_base_punchfail` no commit fails and
there are no markers, so the tail is always empty and `TailPunch`
removes nothing; the other three reach a tail with records.
`reg_late_code` checks a late punch against a reader under the code's
rules: `reg_late_base` with `Tomb`, `Probe5`, `FixIPHdr2`, `MixedRead`,
`Probe6`, `RetryIdx`, `RetryMove`, `IdxSame` and `SyncFail`, `K = 2`,
`MaxRec = 4`, `MaxHdr = 4`, and the invariant `ViewsCurrent` besides
the usual ones. `reg_late_code_reach` is its witness `NoTailCut`: an
idle (or closed) writer whose queued tail punch, its position still
holding the left header, would remove a record.

Results, 4 workers, `TLC_HEAP=12g`, one run at a time on the shared
machine (times are run stats only):

| config | base config | result | distinct states | depth | time | `TailLate` off |
|---|---|---|---|---|---|---|
| `reg_late_base` | `reg_base` (the fixed default) | pass | 1,662,389 | 105 | 57 s | 1,126,446, 104 (re-run, unchanged) |
| `reg_late_base_punchfail` | `reg_base_punchfail` | pass | 1,930,725 | 105 | 1 min 25 s | 1,394,782, 104 (re-run, unchanged) |
| `reg_late_lazy_crash` | `reg_lazy_crash` | pass | 5,891,795 | 114 | 22 min 28 s | 3,492,614, 113 (as recorded; the re-run was stopped) |
| `reg_late_faults` | `reg_faults` (failed commits and markers past `prev_end`, so the tail holds records) | pass | 33,795,142 | 124 | 32 min 19 s | 16,586,297, 124 (as recorded) |
| `reg_late_p_crash` | `reg_p_crash` (parts, tombstones, retries, the `Index` hold) | pass | 1,742,987 | 31 | 5 min 12 s | 1,081,406, 31 (re-run, unchanged) |
| `reg_late_reach` | `reg_faults` | `NoLateTail` (witness) | | 11 states | 1 s | |
| `reg_late_code` | `reg_late_base` with the code's rules (above) | pass | 25,064,388 | 231 | 25 min 58 s | |
| `reg_late_code_reach` | `reg_late_code` | `NoTailCut` (witness) | varies (160, 155) | 9 | under 1 s | |

The machine's load average reached about 300 during these runs.
`reg_late_code_reach`'s state count varies from run to run (160 in one,
155 in another): with 4 workers TLC stops at the first counterexample a
worker finds, and the workers' interleaving decides how many states the
others have added by then.

`reg_late_reach` is the witness `NoLateTail`: a reader's operation in
progress while a commit sits in the new head and the queued tail punch
has a record to remove. TLC reaches it in 11 states: a commit whose
sync fails in region 0, a change to region 1 whose header sync makes
that commit durable, a commit in region 1, and a reader starting an
open with the tail punch of region 0 still queued.

The later punch is safe against the model's invariants at these
bounds. One hazard for code to come: `punches` keys a tail punch by its
byte range, not by the region's `seq`. No code frees a left head region
today (M1), so the range always belongs to the region it was queued
for. Code that frees one (M1) must drop or issue its tail punch first:
`free_positions` keeps a queued tail punch when the full sync fails
(it drops only the rest punches), while the region is free and
`take_position` can give it to the next change or cold region, whose
records the stale punch would then remove. The model's `Free` drops
the entry, so it does not show this.

### What this round finds

- Most `code only` rules have no model action because the model leaves
  out what they act on (zeros, bytes, sizes, `ENOSPC`, the directory, a
  failed write, a position the file holds in part, the file header, the
  choice between a full and a commit sync), or because the code is
  stricter than the model (S15). Not all: in some the code takes steps
  the model does not allow, so the model checks nothing of them. The
  code keeps the parts written in a cold region it closes, which
  `CloseCold` gives up when one is still to name, so §R7.2's condition
  on a part still to name decides a free in the code and never in the
  model (S18). A region change after a failed sync of a part, a cold
  header or a full sync while a marker is owed, or after any failed full
  sync of `region_sync_if_due` (S4), an `Index` that
  names two or more new parts or a part that is not what `PartWrite`
  writes (W19, W20), a part with live entries dropped, unless one new
  part holding exactly those entries replaces it in another cold region
  (S17), an `Index`
  in the head region that names no parts and a change made for the parts
  cost (S19), a metadata part dropped on `SetIdentity` (S23), a stopped
  writer that still runs a full sync, issues queued punches and closes
  (S13), the next change's `prev_end` and `first_number` after a writer
  open that found a trailing marker (S21), and a synced view that keeps
  a final commit because the record after it checks by the time it is
  read (R24) have no model behaviour either.
- Rows the earlier entries did not record: S4 and S15 (the code's rules
  for a failed sync outside the head and for a failed cold region), the
  rules just listed (S13, S17, S18, S19, S21, S23, W19, W20, R24), the
  zeroing of a header block held in part at a writer open (W24, W25),
  the sync choice (S26), the refresh's zero-length read of a cached part
  (R12), the file header's read (R29) and the re-read of the log from
  its last `Index` (R30), the refresh opening again where §R8.3 and
  `FPres` extend the vector (R22), and the tail-punch hazard above.
- `Parts`, not `IdxHold`, covers the writer open's keep set for the
  regions an `Index` in the base's log names: `Reopen`'s `li` is every
  such `Index`'s references when `Parts` is on (S21). `IdxHold` decides
  the live writer's hold (`LiAdd`).
- `StayAfterFailure` is one writer mutation that breaks an
  unconditional rule of the model: `WriteRec`'s `~NeedChange` (S2).
  `FirstHeaderGrows` breaks `NewPos`'s lowest-free rule, and
  `ColdStaysOpenAfterFailure` breaks `PartSync`'s `w.c = -1` after a
  failed sync.

## Results

TLC 1.8.0 on a shared 16-core machine, `TLC_HEAP=24g` (run.sh's default),
4 workers, one run at a time; the machine's load average from other work
ranged from about 6 to 60 during these runs, so times are run stats only.
Bounds are those of `spec/tla/README.md`'s base (3 positions, 3 record
slots a region, 6 record writes, 3 header writes, one reader, one
operation after the first open, eight restarts) with each config's
overrides in `spec/tla/tools/gen.py`. Round 2's model (2026-12-18): every
fix on, the hold until the `Index` sync, the writer open's punches after
it completes a change, the tail punch able to fail under `PunchFail`,
`MarkerDrop` on, the own-header check off. Round 1's numbers are in this
file's history.

Run to the end:

| config | overrides | result | distinct states | depth (4 workers) | time |
|---|---|---|---|---|---|
| `reg_base` | | pass | 1,126,446 | 104 | 39 s |
| `reg_base_punchfail` | `PunchFail` | pass | 1,394,782 | 104 | 44 s |
| `reg_crash` | one crash, one open, `PowerLoss`, `Markers` | pass | 2,995,473 | 113 | 1 min 49 s |
| `reg_lazy_crash` | as `reg_crash`, `PunchLazy` | pass | 3,492,614 | 113 | 2 min 5 s |
| `reg_close` | `Closes`, one open, 7 records | pass | 3,705,968 | 114 | 1 min 0 s |
| `reg_faults` | `SyncFail`, `PageDrop`, `Markers`, synced view | pass | 16,586,297 | 124 | 4 min 20 s |
| `reg_faults_plain` | as `reg_faults`, plain view | pass | 24,242,142 | 125 | 9 min 40 s |
| `reg_clean` | `Clean` | pass | 13,871,059 | 110 | 5 min 8 s |
| `reg_clean_punchfail` | `Clean`, `PunchFail` | pass | 16,672,146 | 110 | 7 min 13 s |
| `reg_hold_torn` | `Clean`, `SyncFail`, `PowerLoss`, one crash, one open, 5 records, 4 headers, no readers | pass | 169,896 | 22 | 21 s |
| `reg_hold_open` | as `reg_hold_torn`, two crashes, two opens | pass | 662,935 | 24 | 1 min 51 s |
| `reg_lazy_hold_open` | as `reg_hold_open`, `PunchLazy` | pass | 1,413,101 | 24 | 4 min 8 s |
| `reg_hold_open_punchfail` | as `reg_hold_open`, `PunchFail` (round 3) | pass | 1,426,795 | 24 | 3 min 45 s |
| `reg_live` | `FairSpec`, `OpsEnd`; 2 positions, 5 records, `SyncFail`, synced view | pass | 862,796 | 87 | 1 min 37 s |
| `reg_live_nofair` | as `reg_live` without fairness | `OpsEnd` (19-state trace) | 28,746 | 21 | 3 s |
| `reg_shape_twohop` | `reg_twohop` (7 records, 4 headers, `SyncFail`, `PunchFail`) under `ShapeTwoHop` | pass | 5,445,272 | 133 | 1 min 53 s |
| `reg_alt_onepass_shape` | as `reg_shape_twohop`, `TailSure`, one pass, no length or header re-read | pass | 2,965,817 | 130 | 53 s |
| `reg_alt_onepass_faults` | `reg_faults_plain`, `PunchFail`, `TailSure`, the same probe | pass | 31,309,286 | 124 | 11 min 16 s |
| `reg_shape_nononce` | `reg_reissue` under `ShapeNoNonce` | pass | 21,871,337 | 113 | 56 min 30 s |
| `reg_shape_hdrafterindex` | `reg_clean`, `PunchFail`, `SyncFail`, 9 records, 4 headers, under `ShapeHdrAfterIndex` | pass | 67,652,528 | 118 | 35 min 10 s |

Stopped at the 75-minute limit with no violation (depth reached, distinct
states, queued); their "pass" in `expected.txt` is the expectation, not a
result:

| config | overrides | depth (4 workers) | distinct | queued |
|---|---|---|---|---|
| `reg_crash_faults` | one crash, one open, `PowerLoss`, `SyncFail`, `PageDrop` | 34 | 38,770,100 | 7,363,987 |
| `reg_clean_faults` | `Clean`, `SyncFail`, `PunchFail` | 41 | 135,330,570 | 12,204,632 |
| `reg_clean_crash` | `Clean`, one crash, one open, `PowerLoss` | 42 | 39,250,517 | 3,293,975 |

Run in round 3 on its final model (they have `Tomb` and `Probe5` off, so
round 3's changes leave them as round 2 had them), 4 workers, one at a
time, while other runs shared the machine:

| config | overrides | depth (4 workers) | distinct | queued |
|---|---|---|---|---|
| `reg_readers` | two readers (one plain, one synced view), 2 positions, 5 records | 51 | 69,995,788 | 6,190,569 |
| `reg_clean_reopen` | `Clean`, 4 slots, 7 records, one kill (no power loss), one writer open | 38 | 71,886,440 | 12,056,185 |
| `reg_reissue` | 2 positions, 5 records, 4 headers, two kills, two writer opens, `Clean`, `SyncFail`, `PageDrop` | 30 | 66,721,907 | 14,913,251 |

Round 3 also re-ran every failing config above with `NoHidden` among its
invariants: each fails the same invariant as before.

As-is, probe and mutation configs (each one switch from a passing config):

| config | violated | trace (states) | distinct | time |
|---|---|---|---|---|
| `reg_asis_failed_move` | `PunchSafe` | 14 | 35,119 | 1 s |
| `reg_asis_hold_hdr` | `WriterReopens` | 19 | 137,444 | 26 s |
| `reg_asis_open_punch` | `WriterReopens` | 17 | 201,038 | 33 s |
| `reg_asis_refresh_lag` | `ViewsSound` | 26 | 50,598 | 2 s |
| `reg_asis_refresh_excluded` | `ViewsNoExcluded` | 19 | 133,046 | 4 s |
| `reg_asis_err` | `NoCorrupt` | 15 | 7,987 | 0 s |
| `reg_asis_drop` | `NoCorrupt` | 17 | 47,279 | 1 s |
| `reg_asis_prevend` | `NoCorrupt` | 29 | 860,415 | 21 s |
| `reg_probe_onepass` | `ViewsSound` | 42 | 600,606 | 18 s |
| `reg_probe_nolen2` | `ViewsSound` | 37 | 298,035 | 9 s |
| `reg_probe_noidxhdr` | `ViewsSound` | 46 | 960,508 | 32 s |
| `reg_probe_notail` | `ViewsSound` | 30 | 1,570,965 | 39 s |
| `reg_r3_present_first` | `ViewsSound` | 33 | 214,085 | 9 s |
| `reg_r3_present_first_nonempty` (round 3) | `ViewsSound` | 33 | 254,800 | 7 s |
| `reg_mut_noseed` | `NoCorrupt` | 35 | 281,077 | 17 s |
| `reg_mut_nononce` | `NoCorrupt` | 34 | 2,470,130 | 3 min 40 s |
| `reg_mut_hdrafterindex` | `NoCorrupt` | 38 | 6,173,908 | 4 min 47 s |
| `reg_mut_noblobhdr` | `NoCorrupt` | 23 | 33,518 | 1 s |
| `reg_mut_nometareread` | `NoCorrupt` | 18 | 5,391 | 1 s |
| `reg_mut_nostep6` | `ViewsSound` | 21 | 108,798 | 4 s |
| `reg_mut_earlyfree` | `PunchSafe` | 14 | 864 | 0 s |

Traces from TLC with several workers can differ between runs in which of
several equally short behaviours they show; seven of round 1's traces
changed that way, or by the model's new steps, when regenerated.

`reg_base`'s depth (corrected in round 3): the depth TLC prints is not a
property of the state space alone; with several workers it depends on
the worker count, and can differ between runs. Round 2's model with
`Restarts` = 3 (round 1's limit) on `reg_base`, rerun in round 3: depth
94 with 1 worker, 95 with 3 and 95 with 4, 1,089,860 distinct states
each time. So the review's 95 was right for its worker count, and round
2's "not reproduced" was wrong. With `Restarts` = 8, `reg_base` gives
104 with 1 worker and with 4. Every depth in this entry and in
`expected.txt` is with 4 workers unless a worker count is given.

Round 3's configs (`tools/gen.py`'s `RTOMB` and `RTOMB_FAIL`): the same
machine and settings, 4 workers, but several runs at once with a load
average of 50 to 330 from other work, so times are run stats only.
Every tombstone config has `Tomb`, `Probe5` and `FixIPHdr` on unless
its name says `asis`. Run to the end:

| config | overrides | result | distinct states | depth (4 workers) | time |
|---|---|---|---|---|---|
| `reg_tomb_base` | | pass | 1,160,514 | 105 | 79 s |
| `reg_tomb_clean` | `Clean` | pass | 17,484,410 | 127 | 41 min 55 s |
| `reg_tomb_f1` | 4 positions, 2 slots, 11 records, 10 headers, `SyncFail`, `PunchFail`, `ShapeF1` | pass | 12,828,667 | 162 | 27 min 28 s |
| `reg_tomb_lag` | 4 positions, 2 slots, 7 records, 7 headers, `PunchFail`, `ShapeLag` | pass | 107,549 | 108 | 6 s |
| `reg_tomb_nolen2` | `reg_shape_twohop`'s bounds, 6 headers, `ShapeTwoHop` | pass | 40,436,985 | 141 | 51 min 44 s |
| `reg_tomb_ip` | `MaxOps` 2, 5 headers, `SyncFail`, `ShapeIP` | pass | 17,441,379 | 136 | 31 min 0 s |
| `reg_tomb_step6` | 4 positions, `Clean`, opens only, 6 headers | pass | 4,931,770 | 135 | 14 min 53 s |
| `reg_tomb_crash` | as `reg_crash` | pass | 5,828,182 | 114 | 7 min 10 s |
| `reg_tomb_hold_open` | as `reg_hold_open` | pass | 9,318,933 | 27 | 67 min 12 s |
| `reg_tomb_clean_drop` | `Clean`, `SyncFail`, `PageDrop`, `ShapePF` | pass | 62,152 | 60 | 6 s |
| `reg_tomb_mut_nohs` | `Clean`, 6 headers, `MutNoHeadSeq` | pass | 17,489,119 | 127 | 16 min 11 s |

Stopped by hand with no violation (depth reached, distinct, queued, time):
`reg_tomb_faults` (`SyncFail`, `PageDrop`, `PunchFail`, 5 records, 5
headers) 30, 19,427,632, 4,323,814, about 58 min; `reg_tomb_reissue`
(`reg_reissue` on tombstones, every invariant but `ViewsSound`) 32,
17,329,262, 3,288,208, 70 min. Their "pass" in `expected.txt` is the
expectation. Two more, added late and stopped to give the
machine to the long runs below: `reg_tomb_ipdrop` (`reg_tomb_reissue`'s bounds, checking
`ViewsSound`, under `ShapeIPAny`) 37, 6,842,396, 907,401, 43 min; and
the mutation `reg_tomb_mut_seq` (the same under `MutSeqNoTomb`) 33,
3,330,820, 673,340, 27 min.

Failing as expected:

| config | violated | trace (states) | distinct | depth | time |
|---|---|---|---|---|---|
| `reg_f1_twopass` | `ViewsNoExcluded` | 70 | 153,696 | 70 | 13 s |
| `reg_f1_onepass` | `ViewsNoExcluded` | 56 | 16,119 | 56 | 2 s |
| `reg_lag_tailsure` | `ViewsSound` | 46 | 5,862 | 47 | 2 s |
| `reg_tomb_f1_nohs` | `ViewsNoExcluded` | 57 | 59,914 | 58 | 6 s |
| `reg_tomb_lag_nohs` | `ViewsSound` | 47 | 18,438 | 48 | 2 s |
| `reg_tomb_ip_noidx` | `ViewsCurrent` | 28 | 22,580 | 30 | 2 s |
| `reg_tomb_mut_nostep6` | `ViewsSound` | 22 | 121,591 | 22 | 8 s |
| `reg_tomb_mut_punchfirst` | `NoCorrupt` | 34 | 52,492 | 34 | 10 s |
| `reg_tomb_asis_iphdr` | `ViewsCurrent` | 39 | 1,753,665 | 39 | 5 min 22 s |
| `reg_tomb_asis_drophdr` | `ViewsSound` | 27 | 4,874,494 | 27 | 26 min 45 s |
| `reg_tomb_asis_iphdr_live` (round 4) | `ViewsSound` | 41 | 11,501 | 45 | 0 s |

Added in round 4: `reg_tomb_iphdr_live` (no crash, 7 records,
`ShapeIP`, with `FixIPHdr`) passes, 58,946 distinct states, depth 92.

`ViewsSound` no longer counts `ViewsCurrent`'s "behind": a review of
this round found that it did, so `reg_tomb_ip_noidx` and
`reg_tomb_asis_iphdr` were reported as `ViewsSound` though the view
each keeps is a log the file had during the refresh. Both were re-run
after the change; the passing configs are unaffected (the state space is
the same, and every config that checks `ViewsSound` also checks
`ViewsCurrent`).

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
  `reg_base_punchfail`; as a punch a power loss partly undoes:
  `reg_lazy_crash`, `reg_lazy_hold_open`;
- `Blobs` synced, `MoveBlobs` not durable; `MoveBlobs` durable, victim not
  punched: `reg_clean_crash`, `reg_clean_reopen`;
- the `MoveBlobs` sync fails, the change header's sync makes it durable,
  the `Index` sync fails, the retried header is torn: `reg_hold_torn`
  (and `reg_asis_hold_hdr` with round 1's hold);
- the same with a kill after the change header and the writer open's
  retried header torn: `reg_hold_open` (not a row of round 4's table);
- the `MoveBlobs` sync fails and the writer is killed before it leaves
  the region: `reg_clean_crash`, `reg_hold_open`;
- a sync fails, then a power loss before the next header: `reg_crash_faults`;
- a sync fails, the writer changes region: `reg_faults`;
- killed after a failed sync whose pages were dropped: `reg_crash_faults`.

On tombstones (round 3):

- a tombstone written, its sync failed and its page dropped:
  `reg_tomb_faults`, `reg_tomb_reissue` (each to the depth it reached),
  `reg_tomb_clean_drop`;
- killed, or a power loss, after a tombstone is written and before its
  sync: `reg_tomb_crash`, `reg_tomb_hold_open`;
- the tombstone synced and the rest not punched: as a punch that fails
  (`PunchFail` in `reg_tomb_f1`, `reg_tomb_lag`, `reg_tomb_faults`); the
  model punches in the step that syncs the tombstone, so a kill between
  the two is that case;
- a `seq` issued again after a dropped and evicted header:
  `reg_tomb_reissue` (to its depth), `reg_tomb_asis_drophdr`.

Not expressible in the model: `ENOSPC` while extending or reusing (no
full volume). Round 4's rows about `Index` parts are covered with
`Parts` (round 7, "§R12's rows about parts"; round 8, "§R12's rows
about parts, again", for the completions at another position and the
open after a rewrite).

## Draft changes

Round 1's five changes (to the draft of 2026-12-17) were:

1. §R7.4 and §R7.2: a region a failed commit names is held until the
   region change that excludes the commit has completed (finding 1; round
   1 said until its header was synced, which is unsafe).
2. §R8.2 and Choice 5: after every forward read, two header passes with
   the length between them and a later head's header read again after its
   `Index` (finding 2; round 1 also had the own header checked, which no
   counterexample needs).
3. §R5 steps 3 and 4: errors defer to the two-attempt rule of "Errors and
   the header vector", re-reading the headers first (finding 3).
4. §R8.3 and §R5 step 4: a record that no longer checks with nothing
   after it in an unchanged head region is gone (`Evicted`, or restart),
   not damage; §R8.2: after the probe, read again the tail from the view's
   last record through what step 2 found, and open again if it changed
   (finding 4).
5. §R2.2 and §R6.3: `prev_end` is the end of the last record whose sync
   returned; drop §R6.4 step 1's marker rewrite (finding 5).

Round 4 of the draft adopted all five. Against round 4, round 2 of this
entry finds:

1. §R6.4, writer open: say that the punches wait until a change in
   progress has completed (its `Index` sync returned), and that if
   completing it fails, the regions stay held as §R7.2 holds them
   (`reg_asis_open_punch`). §R12 gains the row: the `MoveBlobs` sync
   fails, the writer is killed after its change header, and the open's
   retried header is torn.
2. §R8.2 and Choice 5: the second pass, the length re-read and the header
   re-read after a later `Index` are needed only when the left region's
   tail punch fails. Either keep them (round 4), or have the writer make
   sure the left region's records after `prev_end` no longer check when a
   change completes, and probe with one pass (half the reads). The
   paragraph after step 6 should say which failure each condition needs;
   "one pass misses a writer that moves twice" holds only with a failed
   tail punch. Keeping round 4's probe is not an equal alternative: two
   passes narrow the window and do not close it, since the writer can
   defeat each pass with one free (the review's schedule above, and
   `reg_f1_twopass` in round 3). The draft's round 5 moved to tombstones
   instead, which round 3 of this entry checks.
3. §R8.2 step 4's own-header check: no counterexample; its stated reason
   (a region freed and reused after step 1) is not shown by the model.
4. §R8.2 step 5: "at the instant the probe's two passes agree on" is not
   so: two equal passes are no instant (a dropped header page evicted, or
   a cold region opened and punched, reads the same at both). The re-read
   holds because a dropped page once evicted does not come back: a record
   that still checks after the probe was there throughout the probe.
5. Round 1's other two findings, §R5 steps 3 and 4 reporting `Corrupt` at
   once (and step 3 with no head region), and §R8.3 reporting `Corrupt`
   on a CRC failure under an unchanged header, are resolved in round 4.

Against round 5 (tombstones), round 3 of this entry finds:

1. §R8.2 step 4, the in-progress `Index` check: read the in-progress
   position's header with its `Index`, and open again if it is no longer
   the in-progress header. Without it a change that completes and is
   freed after the pass read it defeats the check
   (`reg_tomb_asis_iphdr`, after a writer crash; `reg_tomb_asis_iphdr_live`,
   with a live writer, fails `ViewsSound`, added in round 4). The header
   must be read after the `Index`, not before. With it the refresh also opens again when an
   in-progress header's dropped page is evicted (`reg_tomb_asis_drophdr`)
   and, by the argument under "`head_seq` and `high_seq` across a writer
   crash" (not shown by a trace), when a reopened writer issues the
   in-progress header's `seq` again, a case the `head_seq` condition
   (strictly above `h`) misses.
2. §R8.3 and §R8.2: say that a `seq` issued again can make a head's
   `head_seq` equal a view's `h`, and that the check above is what
   catches it (argued, not shown).
3. With that check, no `ViewsSound` violation with dropped header pages
   turned up at the bounds reached (`reg_tomb_ipdrop`, `reg_tomb_faults`).
   The draft claims only `ViewsNoExcluded` there; it may be able to claim
   more, but these runs are bounded and two were stopped.
4. The design's account of `TailSure` without tombstones: the view left
   behind needs three positions and four header writes, not four
   positions (`reg_lag_tailsure`). Round 2's one-pass configs did not
   reach it because of their shape, not their header count:
   `reg_alt_onepass_shape` has four header writes, but `ShapeTwoHop`
   starts the refresh only while a change is in progress (corrected in
   round 4).
5. What the draft leaves open and the model chose: a free is a batch of
   one; tombstones are written only between commits; a failed tombstone
   sync does not move the writer out of its head region; the punch
   follows the tombstone's sync (`reg_tomb_mut_punchfirst` shows the
   order matters).
6. The own-header check stays unneeded: it is off in every round-3
   config.
7. §R8.2 defines `h` twice: "the highest `head_seq` in its header
   vector", and "`v` unless the view's open found a change in progress,
   then that header's `seq`". They differ when a tombstone carries the
   `seq` of a head header whose sync failed and whose page was then
   dropped and evicted: the writer frees a region after the failed
   header sync (the draft's `head_seq` counts every head header the
   writer wrote), and an open finds no change in progress but a
   tombstone with `head_seq` above `v`. With the first definition step 2
   has no in-progress header to stop at; with the second (the model's)
   every refresh opens again on that tombstone until the writer writes a
   newer head. The draft should say which, and whether a tombstone's
   `head_seq` counts a head header whose sync failed. (Found by reading
   the model, not by a trace.)

Against round 6 (mixed header reads, the byte comparison, the gone
checks) and round 7's fix for R1 as the task stated it, round 4 of this
entry finds:

1. §R2.8 and §R6.3: a change's retry writes a new header over the
   change's own header, which may be synced (its `Index` sync failed).
   §R2.8's "a header block is written only to a region that is not in
   use" does not hold for it. An open that reads the block mid-write
   takes the base as the newest head and presents a commit the synced
   header excludes (`reg_r6_retry_asis`, `ViewsNoExcluded`). A fix the
   model passes: a retry whose header is still at the position writes
   the same bytes again (same `seq`, same `nonce`), so no read of it is
   mixed (`reg_r6_retry`). The writer open's completion of a change in
   progress is the same case. Other fixes are possible; the draft should
   pick one and restate §R2.8's premise. (Round 5: that fix reads the
   page cache in the step that writes, which no writer can do; see
   round 5's list below.)
2. §R8.2 "A read that overlaps a write": the review's trace, with a free
   B before A, cannot occur under §R6.3's lowest-free rule (B's
   tombstone would carry `head_seq` above `h`). The hazard is real with
   the later head past the probe's length read, and the byte comparison
   closes it; the narrower rule does not (`reg_r6_mut_hdronly`). The
   draft's example should use that shape.
3. §R8.2 step 4, second bullet: (a) does the work. With round 7's
   re-read, neither (a) nor (b) ever decides a refresh at the bounds
   run; without it, (a) alone passes and (b) alone fails on an evicted
   in-progress header. No trace needs (b); the case it is for (the seq
   issued again at another position) needs `ENOSPC`'s retry elsewhere,
   which the model lacks. The draft can keep (b) as argued, or drop it
   if the argument for (a) and round 7's re-read covers that case.
4. Round 7's re-read: it must follow the `Index` read
   (`reg_r7_iphdr_first` fails); a mixed re-read opens again.
5. The open's `head_seq` bound (`HSBound`): round 4 showed only that a
   view carries one; round 5 shows it deciding refreshes, and what it
   needs (round 5 of this entry, "Draft changes" below).

Against round 8 (the retry rule and the writer open's other position),
round 5 of this entry finds:

1. §R6.3, a failed header write or sync: a new header at the same
   position can overwrite a synced header. A failed sync does not keep
   the header off the disk; a later sync that returns writes its page if
   the failed sync did not drop it, and the writer cannot tell which
   (`reg_r6_retry_r8`, `ViewsNoExcluded`: the tombstone's sync writes the
   header, and an open reads the retry's write mixed). The bullet "No
   commit is presented that a header synced before the read excludes.
   H(s) was not synced" does not hold when a later sync covered H(s). The
   model's fix (`RetryMove`): retry a header failure at another position,
   as round 8's writer open does, and hold the position left until a
   change completes. Then no header but a tombstone is written over a
   region in use, and §R2.8's premise holds. Cost: one region in use per
   failed header attempt, until a change completes; "repeated failures do
   not consume regions" then holds for `Index` failures only.
2. §R6.4 step 1, the writer open at another position: the model agrees
   with round 8's reason for rejecting the read-back
   (`MutOpenReadBack`, `reg_r6_orb_drop`, `PunchSafe`): the open's sync
   does not write a dropped page, and the read-back reads the cache.
3. The retry from memory (same `seq`, same nonce) fails as the review
   found (`reg_r6_hsb_mem`, `ViewsCurrent`, 41 states): round 8's "a header
   block is never written twice with the same `seq`" is needed by the
   bound.
4. §R8.1's bound: it decides refreshes (`BoundDecidesWitness`), and the
   position check is needed (`reg_r6_hsb_nopos`, `ViewsCurrent`, item
   16). A view drops its bound when the probe takes another value there
   (§R8.2 step 6), as the model now does.
5. Round 8's `Index` retry writes the same bytes, `high_seq` included;
   the model's retried `Index` carries the current `high_seq` by default.
   `IdxSame` is round 8's form, and the four `_idxsame` configs pass
   with it, so the stale value round 8 argues is harmless breaks nothing
   at those bounds (this item said "not checked" before `IdxSame` was
   run).

Against round 9 (the merged design, which adopts the moved retry),
round 6 of this entry finds:

1. §R6.3, "Why another position", says round 9 "gives up nothing"
   where round 8 gave up `ViewsSound`. That holds without dropped pages
   (`reg_r6_retry`). With dropped and evicted header pages it does not
   (`reg_r6_move2_sound`, `ViewsSound`, 34 states). Two failed header
   attempts at two positions can both fall inside an open, each read
   when it is not there, and the open presents a failed commit that one
   of them excluded at every instant. Neither header was durable, so
   `ViewsNoExcluded` holds, and the draft claims `ViewsSound` nowhere
   once header pages can be dropped. The sentence should say "without
   dropped pages", or "nothing the draft claims".
2. The position rule of §R6.3 and §R6.4 step 1 is now the model's
   (`ChangePos`). The model follows it except under `ENOSPC`, which it
   does not model.
3. "For the model" item 18: the retry moves twice
   (`SecondMoveWitness`). Its mutation fails `ViewsNoExcluded`
   (`reg_r6_move2_back`, 33 states), by `reg_r6_retry_r8`'s path.
   With the moved retry, `reg_r6_move2_r3` passes the draft's claims
   to the end, and `reg_r6_move2` passed them to depth 85 before it was
   stopped.
4. Item 19: the cap, as a small constant, passes at its bounds
   (`reg_r6_cap`), and its witness shows the writer stopping, a writer
   open completing the change and the held headers tombstoned. Freeing a
   held position before the change completes fails `ViewsNoExcluded`
   (`reg_r6_retry_freeheld`, `reg_r6_cap_freeheld`).
5. Item 20: a reissue at a third position is reached
   (`ReissueThirdWitness`). At `MaxHdr` = 5, neither run found a
   violation of the draft's claims to depth 49, with or without gone
   check (b) (`reg_r6_reissue3_h5`, `reg_r6_reissue3_h5_nogoneb`, both
   stopped at a cap). At three positions with dropped pages
   `ViewsSound` fails without a reissue, so it cannot isolate (b).
6. Item 17's third mutation fails `WriterReopens`
   (`reg_r6_hold_unnamed`, 18 states), the case §R6.4 step 1 describes.
