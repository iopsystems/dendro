---
status: open
opened: 2026-12-17
updated: 2026-12-17
---

# v6 as fixed regions inside one file

## Question

The owner has chosen option B of [segments or the
rebase](2026-12-16-segments-versus-rebase.md) for 0.9.0: the archive stays
one file in every state, divided into fixed regions, and a region is
reused once nothing in it is live. That entry found B NO-GO at every
setting tried, because a freed region below the highest one in use stays
allocated: its model did not punch free regions. This entry first closes
that gap, then designs B far enough to implement it.

The first question is the gate: with each freed region punched while it
waits for reuse, with region headers and the `Index` each region starts
with counted, and with the file never shrinking from the top, does B pass
the 1.25 times C rule at 15 minutes and at 4 hours? If it does not, the
design stops there and the result goes back to the owner.

## NO-GO, written before the numbers

Committed before the model change below was written or run.

**What is new against the earlier entry's B.** The same workload, the
same model of records and liveness (`segmodel.rs` of that entry), and the
same cleaning rule (a region with no live record is freed at once; while
the bytes in use exceed F times the live bytes, the closed region with
the fewest live bytes, at most half live, is cleaned into the head and
into cold regions). Changed:

- A freed region is punched whole, header included, while it waits for
  reuse: it holds no allocated bytes.
- Every region starts with a 4,096-byte header. Allocated bytes count it.
- Every head region (a region records are appended to) starts with a full
  `Index`, as the ring draft's slots do, so that open reads one `Index`
  in the newest region. A region larger than 16 MiB also gets one every
  16 MiB inside it, to keep §4.3's bound on the forward read. Cold
  regions hold copied segment blobs only, named from commits in the head,
  and start with no `Index`.
- The file's length never shrinks: apparent size is the highest region
  ever used. Allocated size is what the verdict uses: the regions in use,
  each its header plus the bytes written into it.
- A copy record into a cold region is at most 4 MiB or half a region,
  whichever is less, so that it fits a 4 MiB region.

**The rule.** C's figures are the earlier entry's measured ones: an
allocated mean of 44.5 MB at 15 minutes and 170.1 MB at 4 hours. So
1.25 times C is 55.6 MB and 212.6 MB. Region sizes tried: 4, 16 and
64 MiB. The verdict takes the best of the three at each retention.

1. **Under the earlier entry's committed cleaning target, F = 1.5, B is
   NO-GO** if its allocated mean is above 1.25 times C at 15 minutes or
   at 4 hours, or if it appends more than 1.5 times C's bytes per hour.
   I expect this to fail at 4 hours, before running anything: A at
   F = 1.5 was 239.0 MB at its best, and a punched B holds what A holds
   plus headers and region-start indexes.
2. **Under the target this design proposes, F = 1.25, the same
   thresholds apply.** This target is chosen with the earlier entry's
   F = 1.25 results for A in view (201.2 MB at 4 hours, 44.3 at 15
   minutes, at 16 MiB), so it is not a blind choice; it is the setting the
   earlier entry committed as sensitivity, not one tuned here. If B fails
   rule 2 at the best of the three sizes, at either retention, B is NO-GO
   as designed and this entry goes back to the owner with that result
   before anything else.
3. **The linear criterion stays:** for the 24-hour linear recording, B's
   allocated size at the end is more than 2 times its live bytes.

F = 1.1 and F = 2 are reported as sensitivity and decide nothing.

## Result of the gate

Model: [`regionmodel.rs`](2026-12-17-regions-in-one-file/probe/src/bin/regionmodel.rs),
run by [`grid.sh`](2026-12-17-regions-in-one-file/grid.sh) on the same
input (SHA-256 `d7b8eb2331f70d922f20cbb67619bb39d8433fc210056f67e1e0ecbd7f71c299`),
raw output in [`model-results.txt`](2026-12-17-regions-in-one-file/model-results.txt),
tabulated by [`tab.sh`](2026-12-17-regions-in-one-file/tab.sh). Byte counts
by replay; nothing here is a timing. Sizes in MB (10^6 bytes), means over
the measured half with the maximum in brackets; appended in MB per hour of
row time. C is the earlier entry's measured run.

| retention | C allocated | 1.25 x C | B, 4 MiB | B, 16 MiB | B, 64 MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| 15 min, F = 1.5 | 44.5 | 55.6 | 58.2 [66.5] | **51.4** [64.6] | 55.7 [82.1] |
| 15 min, F = 1.25 | 44.5 | 55.6 | 49.2 [55.7] | **46.6** [56.3] | 55.7 [82.1] |
| 4 h, F = 1.5 | 170.1 | 212.6 | 248.3 [250.3] | 243.2 [251.4] | **238.8** [280.7] |
| 4 h, F = 1.25 | 170.1 | 212.6 | 206.7 [208.7] | **201.6** [209.5] | 223.8 [279.3] |

Bytes appended at the best size, against C's 866.2 (15 minutes) and
970.7 (4 hours) MB an hour:

| run | appended | of which `Index` | copies (rows, blobs) | 
| --- | ---: | ---: | ---: |
| 15 min, 16 MiB, F = 1.25 | 513.3 (0.59 x C) | 32.7 | 15.8, 32.5 |
| 4 h, 16 MiB, F = 1.25 | 507.2 (0.52 x C) | 42.1 | 0.1, 32.8 |
| 4 h, 4 MiB, F = 1.25 | 615.3 (0.63 x C) | 150.0 | 0.0, 33.0 |
| 4 h, 64 MiB, F = 1.5 | 644.1 (0.66 x C) | 38.6 | 118.3, 54.9 |

**Rule 1, F = 1.5: NO-GO, as predicted.** At 4 hours the best size,
64 MiB, allocates 238.8 MB, 1.40 times C. At 15 minutes it passes
(51.4 MB at 16 MiB, 1.16 times). Punching makes B what A was at this
target: 243.2 MB at 16 MiB, A's own figure to the tenth.

Rule 1's NO-GO stands, for B at F = 1.5. The design goes ahead under
rule 2, which the NO-GO section committed as the rule that decides whether
this entry goes back to the owner before anything else.

**Rule 2, F = 1.25, the target this design proposes: passes.** At
16 MiB, 46.6 MB at 15 minutes (1.05 times C) and 201.6 MB at 4 hours
(1.19 times C), appending 0.59 and 0.52 times C's bytes. 4 MiB also
passes (49.2 and 206.7 MB) but appends 0.63 to 0.65 times C's bytes, a
fifth of them `Index` records, since a region-start `Index` of 0.75 to
1.07 MB is 18 to 26% of a 4 MiB region. 64 MiB fails at 4 hours
(223.8 MB): with three to five regions in use, cleaning one is a large
step, and live rows hold the young ones (a third of row bytes carried).

**Rule 3, linear: passes.** At the end of 24 hours, at 16 MiB, B
allocates 1,008.6 MB for 815.0 MB live (1.24 times) at F = 1.25, and
1,210.7 MB (1.49 times) at F = 1.5. Its length is 1,073.7 and 1,291.8 MB.

So B with free regions punched passes the gate at the target this design
proposes, at 16 MiB, with a margin of 5% at 4 hours (201.6 against 212.6
MB). What the model leaves out goes against B (no preallocation, no
filesystem rounding, no failed syncs; [the earlier
entry](2026-12-16-segments-versus-rebase.md), "What this does not show"),
and C's measured figure includes up to 8 MiB of zeros after its log that B
does not keep. The margin is thin enough that implementation must be
measured against it again (plan step 9, below).

The punch is the whole difference from the earlier entry's B: without it,
the same 16 MiB run at F = 1.25 leaves the file at its length, 234.9 MB at
4 hours (1.38 times C). At F = 1.5 its length is 285.2 MB against the
earlier entry's 282.7 with the same 17 regions: the earlier model counted
the top region only as far as written, this one counts it whole, since the
file does not shrink.

F = 1.1 (sensitivity) is no better than 1.25 at 16 MiB (225.7 MB at
4 hours, half again the copying), as for A in the earlier entry; F = 2 is
1.9 times C. Neither decides anything.

## Round 2: the sweep's rule, written before it ran

A second review rejected the gate's result above, because the model left
out the zeros ahead of the log that the draft's §R7.5 requires, and
because cleaning restated only the victim's rows, which FORMAT-v6 §3.2
does not allow (a carry supersedes every earlier row of its stream at or
below `through_ts`). The model gains both as options (`regionmodel.rs`,
"Options added in the design's second round"); unset, it is the first
round's byte for byte. Its sweep is
[`grid2.sh`](2026-12-17-regions-in-one-file/grid2.sh), tabulated by
[`tab2.sh`](2026-12-17-regions-in-one-file/tab2.sh). This rule is
committed with them, before the sweep ran. The reviewer's own sweep at
8, 16 and 32 MiB, with the zeros and the first round's carry, was seen
before it was written; the model reproduces that sweep's four 4-hour
points at 8 and 16 MiB and F 1.2 and 1.25 exactly.

- **What decides:** the rows with 8 MiB of zeros ahead and the stream-wide
  carry, which are the draft as written. Rows without zeros, with 2 MiB of
  zeros, or with the victim-only carry are sensitivity.
- **Rules 1 and 2 stand as written** (1.25 times C, 55.6 MB at 15 minutes
  and 212.6 MB at 4 hours; rule 1 at F = 1.5, rule 2 at F = 1.25). Each
  size is reported against both.
- **Choosing a size and F by robustness:** a pair passes when both
  retentions are within 1.25 times C. Its *worst margin* is the smallest
  margin (1.25 times C less the allocated mean, in MB) over F - 0.05, F and
  F + 0.05 and over both retentions. The recommendation is the pair with
  the largest worst margin among those appending at most 0.7 times C's
  bytes at 4 hours.
- **Noise:** a margin counts as larger than C's noise only if it exceeds
  2 MB at 15 minutes (C's measured spread between identical runs) and
  7.6 MB at 4 hours (the same 4.5% of C; C's 4-hour spread was never
  measured). If no pair clears both, the entry says that B passes only
  within C's noise.

## The design, in one page

The format text is [FORMAT-v6-regions.md](../FORMAT-v6-regions.md), a
draft of the sections of FORMAT-v6 that change. In short:

- **Layout.** The magic and the header record fill the file's first 4 KiB
  block. After it come regions of `region_bytes` each (16 MiB by default,
  fixed at create, stored in the header). Every 0.9.0 file sets bit 0 of
  the header's reserved feature field (FORMAT-v6 §14.6), so every
  0.9.0-alpha build refuses it with `UnsupportedFeature` before reading
  past the header.
- **Two roles of region.** A *head* region holds the log: a region header,
  a full `Index`, then commits, as a linear log does today. A *cold*
  region holds segment blobs that cleaning copied, in `Blobs` records,
  named from commits in the head. One sequence number orders every region
  header in the file.
- **Each region starts with a header in a block of its own:** `seq`, a
  random `nonce`, its position, its role, the file's id, and, for a head
  region, the previous head region's `seq` and the end of its log. Every
  record's `meta_crc` is seeded with its region's `seq` and `nonce`, so a
  record of an earlier use of the region never checks under the current
  one. That replaces every rule of §2.4 that rests on zeros after the log.
- **References carry the region's `seq`.** A `ref` and every record offset
  in an `Index` name `(seq, offset)`. An item whose region now holds
  another `seq` is gone; reading it gives `Evicted`, never other bytes.
- **Space.** No record is punched, nothing is carried by §10.4's rule, and
  nothing is rebased. A region with nothing live is freed and punched
  whole; a closed region at most half live is cleaned (its live rows
  restated in the head by `CarryRows`, its live blobs copied to a cold
  region in `last_ts` order) while the regions in use exceed 1.25 times
  the live bytes. A freed region is reused, lowest position first. The
  file's length never shrinks.
- **Readers** read every region header at open (one small read per
  region), take the head region with the highest `seq` whose `Index`
  checks, and read forward inside it. A blob read checks the region
  header after the blob. A refresh checks its own region's header, reads
  forward, and, when it finds nothing new, reads every region header to
  see whether the writer moved.

## Owner's choices

Each with a recommendation. The FORMAT draft marks the same choices where
they bear on the text.

| # | choice | options | recommendation |
| --- | --- | --- | --- |
| 1 | one layout for every file, or regions for rolling buffers only | (a) one layout; (b) regions for buffers, linear recordings as today (C) | **(a)**, below |
| 2 | region size | (a) fixed by the format; (b) per file, in the header, default 16 MiB, 4 MiB to 1 GiB | **(b)**, default 16 MiB: the only size that passed the gate with half C's bytes appended; 4 MiB passes but a fifth of its appends are `Index` records |
| 3 | cleaning target F | 1.25 (this design's gate); 1.5 (the carry's factor, NO-GO by rule 1) | **1.25**, a writer constant, not a format field |
| 4 | free regions punched | (a) punched at once; (b) kept allocated for reuse | **(a)**: the gate passes only with (a); on `ENOSPC` the writer stops punching (§R7.6 of the draft) |
| 5 | how refresh finds the writer's new head region | (a) read every region header when a refresh finds nothing new; (b) a hint record at the end of the old head region; (c) a hint rewritten in the first block | **(a)** for 0.9.0: N small reads only on an idle refresh, 13.4 mean at 4 hours and 16 MiB, at most 63 for the 24-hour recording at F = 1.25; (b) can come later as an optimisation with no format change beyond a new operation |
| 6 | a row carried again and again | (a) no bound (as C); (b) the `Writer` seals a stream whose live rows have been carried twice | **(b)**: bounds a row's rewrites at 2 for `Writer`; `ArchiveMut` has no encoder, and stays unbounded, as in C |
| 7 | files from 0.9.0-alpha.1 to alpha.3 (C layout) | (a) refused with `UnsupportedFeature`, naming the prerelease layout; (b) converted on open, keeping today's C reader as a copy-forward source, as v5 is | **(a)**: the alphas were never on crates.io as current releases (alpha.1 and alpha.2 were published and are yanked; alpha.3 is a tag only), hindsight makes a new buffer at every start, and (b) keeps the whole C open path, §4.2 and its residual cases, in the tree for one release |
| 8 | §14.6 | amend as in the draft's §R11 | **amend**: bit 0 is defined, and a 0.9.0 reader refuses a file with bit 0 clear |
| 9 | order of the formal model and the code | (a) TLA+ region model before the writer's region change and the reader's open; (b) after | **(a)**: every protocol finding on the ring draft came from reading the protocol, not from code; the C protocol's model found eight findings after the code existed |
| 10 | documents | (a) kept forever, carried by cleaning (`CarryDocument`); (b) refused in a region file | **(a)**: linear recordings, which use documents for annotations, are region files under choice 1 (a) |

### Choice 1: one layout, or regions for rolling buffers only

**One layout.** Every file is a region file: hindsight's buffers,
`rezolus record`'s recordings, conversions from v5, snapshots and copies.

- Code: the C space machinery goes: `space.rs` (punch accounting, carry
  trigger), the zeros-after-the-log rules in `writer.rs`, the rebase
  (`Superseded`, `generation` following, `<path>.dendro-rebase`), the
  length rules of §4.2 step 6 and §12.1. The open, refresh and blob read
  are rewritten once for regions. About 100 functions in `src/archive`
  have punch, rebase, zeros, carry or the length rule in their names; most
  are deleted rather than ported.
- Spec: FORMAT-v6 §2.4, §4.2, §4.3, §7 (the failed-sync rewrite inside a
  handle), §8.1 (truncation), §9, §10 whole, §11, §12.1, §12.3 to §12.5
  and §14.6 are replaced by the draft. §2.1 (the `ref`), §2.2 (the seed of
  `meta_crc`), §2.3 (two kinds, one header field) and §4.1 (the `Regions`
  section) change in part. §1, §3, §4.4, §5, §6, §8.2 to §8.4 and §13
  stay.
- Tests: about 50 integration tests in `tests/` assume punching, the carry
  or the rebase (the TLA+ and simulation inventory below); they are
  deleted or rewritten for regions. One verification stack, not two.
- Linear recordings: the 24-hour file ends at 1.24 times its live bytes
  allocated (1.32 times its length), against C's apparent 22 times; no
  rebase at close is needed for any size, which removes the open question
  of a finished recording over 256 MiB live. Upload by region (below).

**Regions for rolling buffers only.** Linear recordings stay C.

- Code: all of C stays, and B is added beside it: two writers (append and
  punch, region and clean), two opens, two refreshes, two synced tests, and
  a mode switch in every path that touches either.
- Spec: FORMAT-v6 stays as it is, plus a region document of about the
  draft's size, and §14.6's bit marks the mode.
- Tests: C's whole stack (TLA+ `V6.tla` with its open findings 4 and 8
  and path (d) of the length rule, the simulation, crash replay) stays,
  and B's is added.
- Linear recordings keep C's problems: W1 (punch floor) and W2 for S3,
  27.7 times the dense copy uploaded at 24 hours with the carry on, the
  apparent size, and the rebase at close above 256 MiB live.

Recommendation: **one layout.** The second option costs more on every axis
the task names: it keeps both stacks, and it keeps the C protocol's open
findings, which B removes by construction (no truncate, no punch inside a
region's life, no length rule). Its one advantage, that linear recordings
keep a protocol that has passed crash replay and Gate 2, is real; the plan
answers it by running the same crash replay and gates on the region
layout before 0.9.0.

## Cleaning

The rule is the gate's, at F = 1.25 (draft §R7.4):

- A closed region (head or cold) with no live item is freed at once.
- While the bytes of regions in use exceed F times the live bytes, the
  writer cleans one closed region: the one with the fewest live bytes,
  oldest on a tie, and only if at most half its bytes are live. If none
  qualifies, it waits for retention to kill more.
- Cleaning a victim: its live WAL rows are restated in the head by
  `CarryRows`; its live segment blobs (data and caller index) are copied
  verbatim into the open cold region in `last_ts` order, in `Blobs`
  records of at most 4 MiB, then synced, then named by one `MoveBlobs`
  commit in the head; its live caller rows and current document revisions
  are restated by `CarryCallerRows` and `CarryDocument`. When the commits
  are durable, the victim has nothing live and is freed.

**Bounds.**

- *Bytes copied, overall.* Only regions at most half live are cleaned, so
  each byte copied frees at least one byte: bytes copied are at most the
  bytes appended (write amplification at most 2, the log-structured file
  system bound for a victim utilisation of one half). Measured: copies
  are 32.8 MB of 507.2 MB an hour at 4 hours, 16 MiB, F = 1.25 (6.5%).
- *Allocated, worst case.* When no region qualifies, every closed region
  is more than half live, so the regions in use hold at most 2 times the
  live bytes plus the open head and cold regions. The bound is 2 times
  live plus 2 regions plus the head's zeros ahead (draft §R7.5), whatever
  F is; F decides where between live and that bound the file settles.
- *Rewrites of one blob.* Once per cleaning of the region holding it.
  Observed at most 2 at 16 MiB and F = 1.25 (3 at 64 MiB); no structural
  bound below "once per pass of the cleaner". Blobs copied together leave
  retention together, so a cold region usually dies whole.
- *Rewrites of one row.* Once per cleaning of the region holding it.
  Observed at most 1 in every run of the grid. A row in a stream that
  never seals has no bound in C (every carry restates it) and none in
  this rule alone; choice 6 (b) bounds it at 2 for the `Writer` by sealing
  such a stream, as the ring draft's forced seal did. The bound per row
  belongs with the separate question of capping a row's rewrites in C;
  under B, choice 6 settles it for `Writer`.

**Sensitivity of F** (grid, 16 MiB): 1.1 gives 225.7 MB at 4 hours and
1.49 blob copies per byte born; 1.25 gives 201.6 and 1.01; 1.5 gives 243.2
and 1.00; 2 gives 326.0 and 0.96. Below 1.25 the cleaner takes regions
young enough to hold live rows and copies blobs that die soon after. The
target is a writer constant, so it can be tuned after measurement without
a format change.

**What replaces `Space`'s per-commit work and the catalog clone.**
rezolus's check on 0.9.0-alpha.3 (5 alternating runs per arm on
c7i.large, not reviewed here) put 13 to 14% of the recorder's samples in
`Space::on_commit` and 9% in `Catalog::clone`.

- `Space::on_commit` (`src/archive/v6/space.rs`) lists every pin of every
  stream a commit touches, from the catalogs before and after the commit,
  sorts both lists and merges them, so its cost grows with the live rows of
  each touched stream, not with the commit. It serves the per-record
  liveness that punching, the carry trigger and the rebase need. Under B
  none of those exists. What remains is a live-byte counter per region,
  updated by the items a commit adds and removes: an appended record adds
  its bytes to its region; `RetireRows`, `DropSegments`, a seal and a
  cleaning subtract the bytes of the items they remove, which `apply`
  already knows. The cost is proportional to the commit. Per-record detail
  is needed only for a victim, found by walking the catalog's references
  into that one region when it is cleaned.
- `Catalog::clone` (`src/archive/v6/writer.rs`, in the commit path) is a
  rollback copy: `apply_commit` can fail part way, and the clone keeps a
  refused commit from changing the catalog; the old catalog is then kept
  as `before` only for `on_commit`'s diff, and a second clone checks a
  commit before an owed marker. With deltas, `before` is not needed; the
  rollback can be an undo log, or `apply_commit` can validate before it
  mutates. That is a writer change with no format change, and it is
  independent of the layout; it can land before the region work.

**rezolus's plateau test.** `a_dendro_buffer_plateaus_across_many_evict_cycles`
(rezolus `src/hindsight/buffer.rs`) asserts that the largest page count
seen over ticks 100 to 400 is at most the largest seen over ticks 0 to 100.
On v6 its `pages` is the file's length in 4 KiB pages, not allocated
blocks. Its failure on alpha.3 (4,097 pages, 16 MiB plus 4 KiB, over ticks
0 to 100; 10,241 over 100 to 400) is the length growing in C. Under B:

- allocated bytes level off at about F times live plus the head region's
  written part, and never exceed 2 times live plus 2 regions plus the
  zeros ahead (above);
- the length is the highest region ever used. It grows a region at a time
  until the regions in use stop growing, then stays. It levels off, but
  not by tick 100 unless the first 100 ticks fill every region the buffer
  will ever hold.

So the test as written passes under B only if the buffer's high-water
mark is reached within its first 100 ticks. At about 80 KiB a tick (24 MiB
over 300 ticks on alpha.3, inferred from the failure message, not
measured), a 16 MiB head region fills at about tick 200, so the length
steps to 2 regions after the warm-up and the test fails as written. This
is the test measuring the wrong quantity, not a leak: it should compare
allocated bytes, or compare the later cycles with each other (the peak
over ticks 200 to 300 against 300 to 400). That is a rezolus change; dendro
should expose allocated bytes to a reader (`space_stats` on a reader
handle) so the test can measure them. Not run: rezolus does not build
against a region layout yet.

## Readers

Draft §R5 (open) and §R8 (views, refresh, blob reads).

**What replaces "length unchanged means file unchanged".** In C a reader
infers that nothing after its view changed from the file's length (§4.2
step 6, §12.1). Under B the length changes only when a region is added at
the end, and bytes change without it. The replacement is the *header
vector*: the `(seq, nonce)` of every region header, or "does not check".
A region's bytes change only under a new header: the writer punches a
freed region (its header then reads as zeros, which does not check) and
syncs a new header before it writes any record of the new use. So:

- a reader whose header vector is unchanged between two reads knows that
  no region was reused or freed between them, and the equal-error rule of
  §4.2 becomes "two attempts that read the same header vector and fail at
  the same step on the same record report the error";
- inside one region's life the log only grows, never truncated or
  rewritten: a failed write or sync makes the writer leave the region
  (below), so there is no record rewritten at an offset and no length
  that returns. The rule that the length never decreases within a writing handle, and
  the paths by which a length returns, do not arise.

**Open** (draft §R5): read the header; read every region header; take the
head region with the highest `seq`; if its `Index` does not check, search
it (a change in progress or a damaged `Index`, the ring draft's step 3);
read its `Index` and the records after it to the end of the region's log;
read the metas of the live records the `Index` names, in other regions;
then read every header again. Any header changed: restart (at most three
times, then `Evicted`). Same headers, same failure: report it.

**Refresh** (draft §R8.2): read the view's head region header (reused or
punched under the view: reopen); read forward from the view's last record
in that region, as today, comparing the last record's tail; if nothing
new, read every region header, and if a head region with a higher `seq`
names the view's region as its previous one, check the view against that
header's `prev_end` (the ring draft's step 4) and reopen.

**A reader holding a reused region** gets `Evicted` and never wrong rows,
by two rules: a blob read checks the blob's CRC and then reads its
region's header, and the header must hold the view's `seq` and `nonce`;
and the writer makes a new use of a region visible only after the header
that announces it (punch, then new header synced, then records). A blob
read that returned new bytes is followed by a header read that returns the
new `seq`. A record of a previous use cannot be framed as a current one
because its `meta_crc` is seeded with the old `seq` and `nonce` (the ring
draft's CRC argument: two seeds differing only in a `seq` below 2^32 can
never give the same CRC; with differing nonces the chance is 2^-32 per
frame examined). Local filesystems make writes visible in program order;
on a network filesystem that is not guaranteed (FORMAT-v6 §8.3), as today.

**Synced reads** (draft §R2.5): a commit with operations is synced when
the next record after it checks under its region and is numbered one more,
or when its region is not the newest head and the commit ends at or before
the `prev_end` the next head names. The 4-bytes-not-zero test goes.

**WIRE replication** (FORMAT-v6 §13): the publisher serves the read API
through the synced view, so it inherits both rules above, and the protocol
does not change. A subscriber behind a region that is reused meets items
gone to retention, as it does with `evict_before` today.

## Crash and failure

Draft §R6 and the crash table in §R12. The protocol findings on the ring
draft, each answered for B:

| ring finding | under B |
| --- | --- |
| 1. A reader racing the `Index` write at a region change | The open's search of a head region whose `Index` does not check reads the `Index` again before reporting `Corrupt`, and restarts if it now checks (draft §R5 step 3). The forward read accepts a later `Index` inside the region (a mid-region `Index`, a cleaning's, a close's): it is part of the log and is read past. |
| 2. A forced seal after a failure or an unclean end | Does not arise: B has no byte cap, so it never reuses a region that holds a live row. A region is reused only once free, and it is free only once the commits that moved or retired its live items are durable. Choice 6's seal is a policy of the `Writer` on a healthy path, and after a failure it simply waits for the next region change. |
| 3. A `seq` reused after a torn retry header | Answered as the ring draft's round 2 did: `meta_crc` is seeded with `seq` and a fresh `nonce`, chosen at every header write, retries included. |
| 4. Open reads live-record metas from regions it does not re-check | Open reads every header again after reading the metas, and a meta that does not check sends it to read that region's header first (restart if changed, `Corrupt` if not) (draft §R5 steps 4 and 6). |
| 5. A refresh presents a commit the durable state excluded | The refresh reads the candidate headers after its forward read, and drops back to `prev_end` when a newer head names its region (draft §R8.2 step 4). |
| 6. Intermittent errors and growth on `ENOSPC` | A failed write or sync leaves the head region (`prev_abandoned`), which costs the unwritten rest of the region in retention but not in allocated bytes: the writer punches the left region from its `prev_end` to its end, the zeros ahead included, once the new header is synced (draft §R6.3 step 4). The ring's bound is kept: more than max(2, a quarter of the regions in use) regions left after failures within one window stops the writer. On `ENOSPC`, the writer stops punching freed regions, so that a later reuse does not allocate, and fails commits as dropped ticks until the dropped-tick limit stops it (draft §R7.6). |
| 7. Wrong claims in the ring draft | Not carried: this design cites none of them. |
| 8. Operational cost of an orphaned buffer | An orphaned region file holds what it held when killed: F times its live bytes allocated, punched regions free. The ring's orphan was its full cap. Whether hindsight needs per-commit sync at all is the ring draft's Choice 21 and a separate question; B keeps per-commit sync. |

Other cases the task names:

- **Torn region headers.** A header has a 4 KiB block of its own, written
  before any record of the region's new use and synced on its own. Torn, it
  does not check, and the region is treated as free; if it was a head
  change in progress, the base region (named by the newest checking head's
  `prev_seq` chain) is still the log, read to its end.
- **Power loss mid-reuse.** The order is: the commits that make a region
  free are durable; the region is punched (best effort); the new header is
  written and synced; the head's `Index` is written and synced. A loss
  between any two leaves the old use's items unreachable (the durable
  catalog does not name them) and the new use either absent or a change in
  progress, which the next writer completes at the same position.
- **Cold regions.** A cold region's header and blobs are synced before
  the `MoveBlobs` commit that names them is written. A loss before that
  commit is durable leaves a cold region no catalog names: it is free, and
  the blobs' old copies are still live where they were.
- **A failed write or sync** leaves the head region, as the ring draft's
  §5.3 does, instead of truncating and rewriting: the previous head's
  `prev_end` excludes the failed record, so no reader takes it, and the
  failed pages need no rewrite within the handle. The next writer's open
  still rewrites the base region's unsynced tail before it continues (the
  simulation's finding 7 (a)), from bytes it has checked.

## What carries over from the C work

From the review of the two branches held unmerged (not run here):

| fix | depends on | under B |
| --- | --- | --- |
| Race 1: an `Index` written into the zeros under the open's search gives `Corrupt` "a second index" | trigger: zeros after the log; fix: restart the open | The trigger is gone (no search from the end; the head's `Index` is at a fixed place). The fix's form carries: a forward read that meets a later `Index` inside the region reads past it. The branch's fix also needs the restart counted as a changed attempt, as the length branch found in TLA+; under B the header vector decides that. |
| Race 2: the synced view's capped reopen reports `Corrupt` after a punch under the cap | trigger: punching; fix: map that `Corrupt` to `Evicted` | The fix carries as a rule: a capped (synced) open that fails on a record whose region's header changed is `Evicted`. Region reuse is the new trigger. |
| Race 3: the equal-error rule keeps a `Corrupt` across a moved length | the length as evidence | Does not carry: the length is not evidence under B. The header vector replaces it (above). |
| Seed 4557: a file a dead writer left does not open ("no record after the header leads back to an index"), the same on main | untraced; plausibly a length that survived without the create's `Index` | Under B, create writes the header, region 0's header and its `Index`, syncs, then renames (FORMAT-v6 §9). The open does not search from the end, so this message cannot arise, but the class (create durability) must be re-run in the simulation on the region layout before it is called closed. |
| Length never decreases within a writing handle; the length-return paths | the length as evidence; truncation | Subsumed: no truncation after open, and the length is not evidence. What carries: the simulation's invariant that the length never shrinks, kept as an invariant of B, and the analysis of path (d) (a writer open that truncates), which B answers by never truncating at open either: a writer open of a region file leaves the base region and changes region after an unclean end (draft §R6.4). |

The S3 shipping design (the 2026-12-15 entry) under B:

- **W1, the punch floor**, becomes a *reuse floor*: the writer must not
  free (punch or reuse) a region until the uploader has shipped the commit
  that made it free, and every commit before it. Until then the bucket's
  newest `Index` may still name the region's items.
- **W2, a range safe to ship**, applies to the head region only, by the
  synced test above. Cold regions and closed head regions never change
  until freed, so the uploader ships each once, whole, after its last
  sync.
- **Objects are keyed by region `seq`, not by file offset**, with the
  region's position in the object's metadata. A region freed locally is
  deleted from the bucket once the commit freeing it has shipped. The
  bucket then mirrors the file's regions in use: restoring is placing each
  object at its position.
- Bytes uploaded for the 24-hour recording: the bytes appended, 526.7 MB
  an hour at 16 MiB and F = 1.25, about 12.6 GB, and no dense copy is
  needed at close (the bucket is the file). C uploads 22.2 GB with the carry
  on (the earlier entry).

## The formal model and the simulation

The inventory (from `spec/tla/`, `src/archive/v6/sim/` and `tests/`):

- **TLA+.** `V6.tla` (1,347 lines) models one file of cells with a length,
  zeros after the log, record punches and the backward search, and its 37
  configurations are generated by `tools/gen.py` (five more, hand-written,
  belong to `Rebase.tla`). It is replaced by a
  region model, `Regions.tla`: cells grouped into regions with headers,
  a seeded check modelled as "a record checks only under the header it
  was written under", reuse, punch of free regions, cleaning as a
  catalog-level move, and the reader's open, refresh and blob read.
  `Rebase.tla` (221 lines) retires. Invariants carried, restated:
  `NoCorrupt`, `ViewsSound`, `Durable`, `WriterReopens`, `QuietOpen`,
  `OpsEnd`. `PunchSafe` becomes "no region a durable catalog names is
  punched or reused". Dropped: `ClosedHasZeroTail`, `ClosedIsLog`. New:
  "a blob read returns the item's bytes or `Evicted`" across reuse.
  Mutations to show each guard can fail: no seed, no nonce, header synced
  after the `Index`, no header re-read after a blob, no header re-read
  after the metas, freeing before the moving commit is durable.
- **Simulation** (`src/archive/v6/sim`, about 4,950 lines). `sched.rs`
  survives unchanged. `fs.rs` (1,731) mostly survives: it already models
  4 KiB blocks, holes, punches, three crash modes and sector tears; the
  length-return counter goes. `harness.rs` (1,282) keeps oracle checks
  1 to 3, 5 and 6, drops the closed-length check and the rebase operation,
  and gains cleaning and region reuse in its workload. `directed.rs` (802)
  is mostly replaced by directed cases for the crash table (draft §R12).
- **Crash replay** (dm-log-writes on ext4 and xfs) carries over almost
  whole; its rebase workload is replaced by a cleaning-and-reuse one. It
  cannot tear a write inside one bio, which matters more now that reused
  regions overwrite in place.
- **Fuzzing**: `open_bytes`, `open_path` and `verify` take raw bytes and
  survive; `mutate` and `writer_open` survive with new seeds; `sim`
  follows the harness. The seed sessions in `fuzz/src/lib.rs` (which
  include rebases) and its "zeroed run of blocks" mutation are regenerated
  for regions.
- **Tests**: about 50 integration tests (`space.rs`, `rebase_while_writing.rs`,
  `path_refused.rs`, parts of `ship_chunks.rs`, `compaction.rs` and five
  others) and about 100 unit-test functions name punch, rebase, zeros,
  carry or the length rule. Most are deleted; the crash cases they cover
  are re-expressed as region cases.

**Order.** The TLA+ model comes first, before the writer's region change
and the reader's open are written (choice 9), because the protocol is
where the ring draft's 23 review findings and the C model's eight findings
were. The simulation's oracle follows the format primitives and runs
against each step of the writer as it lands. Crash replay runs last, on
the finished writer, before the size measurement.

## Plan and estimate

Each step is a pull request with its own review. Commands are those the
repository uses today; new test names are given where the step adds them.

1. **Writer CPU, layout-independent** (no format change). Replace the
   catalog clone in the commit path with validation before mutation, and
   keep `before` only where `on_commit` still needs it.
   Acceptance: `cargo test` green; a replay of the hindsight workload
   appends the same bytes as before (the hindsight-carry probe). 3 days.
2. **`Regions.tla` and its mutations.** Acceptance: every invariant holds
   on the small configurations; each mutation above gives a counterexample;
   `spec/tla/run.sh` and `expected.txt` updated. 1.5 weeks. Step 3's
   primitives (header, region header, seeded check, `ref`) may be written
   alongside it, but no open, refresh or writer change merges before it.
3. **Format primitives and the reader.** Header bit 0 and `region_bytes`;
   region headers; the seeded check; `ref` with `seq`; the `Regions`
   section; open, refresh, blob read, synced test, `verify`; `open_bytes`.
   Files written by a test-only region writer. Acceptance: `cargo test`;
   new tests for each crash-table row that a reader sees
   (`tests/regions_open.rs`); the fuzz targets `open_bytes`, `open_path`
   and `verify` run 10 minutes each without a finding
   (`cargo +nightly fuzz run open_bytes -- -max_total_time=600`); a
   0.9.0-alpha file is refused with `UnsupportedFeature` once step 7
   flips the default. 2 weeks.

   Steps 3 to 6 land behind a writer option that selects the layout,
   default C, so `main` stays green and keeps writing alpha-layout files
   until step 7 makes regions the only layout and turns on the refusal.
4. **The writer.** Create, filling a head region, region change, zeros
   ahead inside the head region, a failed write or sync leaving the
   region, writer open; per-region live counters in place of `Space`.
   Acceptance: `cargo test`; the simulation's harness on regions, oracle
   checks 1 to 3, 5 and 6 at 0 failures over the seed sweeps the
   simulation entry uses (`run-seeds.sh`) in every crash mode. 2 weeks.
5. **Cleaning and free regions.** `CarryRows` restating, `Blobs`,
   `MoveBlobs`, `CarryCallerRows`, `CarryDocument`; freeing, punching,
   reuse; `ENOSPC`; choice 6's seal. Acceptance: `cargo test`; the region
   model's replay (this entry's `grid.sh`) re-run against the real writer
   through a probe reproduces the model's 16 MiB, F = 1.25 figures within
   5%; simulation sweeps at 0 with cleaning on. 1.5 weeks.
6. **Copies, conversion and the publisher.** `snapshot_into`,
   `copy_sources_into*`, v4/v5 conversion writing regions,
   `ArchivePublisher` on the new synced test; WIRE tests. Acceptance:
   `cargo test`, `tests/convert.rs`, the replication tests. 1 week.
7. **Removal.** Punch, carry trigger, rebase, `Superseded`, `generation`
   following, the length rules, and their tests; FORMAT-v6.md takes the
   draft's text. Acceptance: `cargo test`, `cargo clippy`, docs build. 3 days.
8. **Crash replay on ext4 and xfs** on SystemsLab, every workload with a
   positive control, by the crash-replay entry's harness
   (`docs/journal/2026-12-09-crash-replay/submit.sh`, its `replayprobe`
   with a cleaning-and-reuse workload in place of the rebase one).
   Acceptance: every acknowledged tick present at every replay point
   before and after recovery. 1 week.
9. **Size and cost on SystemsLab.** Hindsight at 15 minutes and 4 hours,
   the region build against alpha.3 (C) and v5, by the hindsight entry's
   harness (`docs/journal/2026-12-11-hindsight-v5-v6/build.sh`, `run.sh`
   and `run.toml`, results through its `analyze.py`). Acceptance: the 1.25 times C rule of this entry at both
   retentions, on ext4 and xfs, with the zeros ahead counted. The model's
   margin at 4 hours is 5%, so this can fail; if it does, the cleaning
   target and the zeros-ahead piece are the levers, both writer
   constants. 1 week, then rezolus's check on an alpha.4 tag.

Sum: about 11 weeks of serial work (0.6 + 1.5 + 2 + 2 + 1.5 + 1 + 0.6 +
1 + 1). Step 1 runs beside anything, part of step 3 beside step 2, and
step 8's SystemsLab runs beside step 9's setup, so **about 10 weeks to
0.9.0 (range 9 to 12)** from the owner's decisions. The earlier entry's 6 to 10 weeks did not count the
cleaner's own ops, the per-region accounting, or the removal step.

**Alpha users' files.** Under choice 7 (a), a 0.9.0 build refuses a file
written by 0.9.0-alpha.1 to alpha.3 with `UnsupportedFeature`, naming the
prerelease layout: such a file has bit 0 of the header's feature field
clear and `format_version` 6. An alpha build refuses a 0.9.0 file the same
way, by §14.6 as merged. Nothing converts between them: no build
writes v5 from v6, so an alpha recording that must be kept stays readable
only by an alpha build. Whether anyone keeps such recordings is unchecked;
the alphas were not current releases on crates.io (alpha.1 and alpha.2
were published and are yanked; alpha.3 is a tag).
Choice 7 (b) is the alternative if the owner knows of recordings worth
keeping.

## Review before the handoff

A fresh-context review of the draft, the entry and the model, run before
handing this design to the owner. It reproduced one model run exactly on
the recorded input, matched every figure quoted here against
`model-results.txt`, and confirmed from git that the NO-GO was committed
before the model and the model before its results. Its findings, most
severe first, and what was done:

| # | finding | answer |
| --- | --- | --- |
| 1 | Blocking: the open cold region could be freed and punched while cleaning still writes into it, losing moved blobs | §R7.2 excludes the open cold region; §R7.4 says what a failed `Blobs` or `MoveBlobs` does (cleaning stops, the cold region is closed and later freed) |
| 2 | Blocking: a writer open that completes a change in progress did not rewrite the base's tail, so an owed marker dropped by a failed header sync could leave a base that never opens after a power loss | §R6.4 step 1 rewrites the base's tail up to `prev_end` and syncs before completing the change |
| 3 | Records larger than a region (documents, large segments, an `Index` with many sources) were unspecified | §R2.1 states the limit, `RecordTooLarge`, the region size a copy or conversion chooses from its largest record, and the `AddSource` limit |
| 4 | A view's header vector did not hold the nonce of a region created after its open, so a blob read either reported spurious `Evicted` or skipped the nonce | §R8.3: the vector is extended when a reference names a new `seq`; `high_seq` in `Regions`; the nonce covers the remaining reuse |
| 5 | A static mismatch at open step 5 gave a retryable `Evicted` for damage | §R5 step 5 applies the equal-vector rule and reports `Corrupt` |
| 6 | The zeros ahead and closed regions' tails stay allocated; the bound and the estimate left them out | §R6.3 step 4 punches a left region's tail; §R7.5 restates the bound; "What this does not show" gives the tails' size had they been kept |
| 7 | The mid-region `Index` was justified by a forward-read bound that open does not use | dropped; §R4 states that the forward read is bounded by the region |
| 8 | §R6.3's retry at the same position conflicted with §R7.6's move on `ENOSPC` | §R6.3 allows the move on `ENOSPC` only, and says what the stale header is |
| 9 | The plan could not keep `main` green between steps 3 and 7; TLA+ ran beside the reader's open; the sum was wrong; steps 8 and 9 had no command | a layout option until step 7; no open or writer change merges before the model; 11 weeks serial, 10 (9 to 12) with overlap; harness paths for steps 8 and 9 |
| 10 | The reuse floor for shipping was missing from §R7.2; writer open punched regardless; the head region seemed shipped twice | §R7.2 lists the floor; writer open with an uploader punches nothing until it catches up; head ranges are the region's objects |
| 11 | Rule 1 says "B is NO-GO"; say plainly it applies at F = 1.5 only | said, under the result |
| 12 | The model cleaned several victims per commit where the draft allowed one; `MoveBlobs` and `seq` bytes not counted | the draft now cleans until the target holds, as the model does; the uncounted bytes are sized in "What this does not show" |
| 13 | 285.2 against 282.7 was attributed to headers and indexes; it is the top region counted whole | corrected |
| 14 | §2.2, §2.3 and §4.1 were said to stay; 37 configurations, not 40; three fuzz targets missing | corrected |
| 15 | The ring draft, the two branches and rezolus's profile are not in the repository | "Sources outside the repository" below |
| 16 | A commit reported failed can still become durable, as §2.4 says of C | stated in §R8.2 |
| 17 | A punch could reach the disk before the commit that freed the region on a platform whose per-commit sync is a barrier; overwrites allocate on copy-on-write filesystems | §R7.2 requires §7's full sync before freeing; §R7.6 notes copy-on-write |
| 18 | Hygiene: clean; a synthetic host label inherited from the earlier model | left as it is: it is the earlier model's label, already public |

## Sources outside the repository

Some of what this entry relies on is not in anything merged, so a reader
of this repository cannot check it here:

- A ring-mode draft of 2026-12-11 for hindsight buffers, reviewed three
  times and not merged. What this design takes from it is restated in the
  FORMAT draft (its header in a block of its own, the seeded check with a
  nonce, `prev_seq` and `prev_end`, the open's search, the refresh's
  check after the forward read, leaving a slot after a failure). Its
  review findings are restated in the "Crash and failure" table above,
  each with its answer.
- Two branches with fixes to the C layout's readers and to the length
  rule, held unmerged pending this design. They were read, not run; the
  table in "What carries over" states each fix's mechanism.
- rezolus's check of 0.9.0-alpha.3 (CPU, memory and the profile quoted
  under "Cleaning") was reported by rezolus's maintainers and not
  reproduced here.

## What this does not show

- B is a model, extended from the earlier entry's. Everything that entry
  says its model leaves out still applies: no preallocation, no zeros
  ahead of the log, no filesystem rounding, no failed syncs. The zeros
  ahead inside the head region (up to 8 MiB, as C keeps) would add up to
  8 MiB to B's allocated figure, which C's measured figure includes; at
  4 hours that is 201.6 to at most about 210 MB against 212.6. The draft
  punches each left region's tail (§R6.3 step 4); without that, closed
  head regions would keep about 0.16 MB each of unused tail (the 229
  head regions closed in the 4-hour, 16 MiB, F = 1.25 run held 3,805 MB
  written of 3,842 MB), about 2 MB more over the 13 or so in use.
- The model counts neither `MoveBlobs` commits (about 70 bytes per blob
  moved) nor the 8 bytes of `seq` each reference gains in an `Index`
  (about 43 KB per `Index` at 5,376 segments, 4% of it). The model's
  file header is a 4,096-byte record that dies, where the draft keeps it
  in the first block, outside every region. Each of these is small; with
  a 5% margin they are why step 9 measures again.
- `Blobs`, `MoveBlobs` and the region header's fields are not counted in
  bytes beyond the 4 KiB header block; the `MoveBlobs` commit is about
  70 bytes per blob, against 4 MiB `Blobs` records.
- The cleaning order is "fewest live bytes"; cost-benefit was not tried.
- The rezolus plateau test was not run against B; its expected behaviour
  is reasoned from its source and its failure message.
- The two branches with C fixes were read, not built or run.
- The schedule is an estimate by components, not from built work.
