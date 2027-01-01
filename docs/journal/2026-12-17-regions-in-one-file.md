---
status: open
opened: 2026-12-17
updated: 2026-12-31
---

# v6 as fixed regions inside one file

## Changes in round 9

A fresh review accepted round 8 with fixes. It held up: the writer open
at another position, with its errseq argument; the `MoveBlobs` `Corrupt`
case; the `Index` retry from memory (the model's `IdxSame` passes); the
`ArchiveMut` not-`Sync` claim; and the §R12 rows. The model of this
layout ran its round 5 on round 8 (its own PR, journal section "Round
5"). It found nothing against tombstones, `head_seq`, the probe or the
bound, and one hole in §R6.3's retry, which the owner answered with
choice 13. The model's figures below are its own; none were re-run
here.

**B1 (blocking): a retry after a failed header sync wrote over a header
that could be durable.** Round 8 retried a failed header write or sync
at the same position, with a higher `seq`, on the ground that the header
H(s) was not synced. But the draft itself says that a later sync of
anything in the file can make a failed record durable (§R6.4, §R7.2),
and the same holds of a header. On Linux the header's write can
complete while its cache flush (`REQ_PREFLUSH`) fails, and the next
flush that succeeds makes it durable; on FreeBSD, illumos, and NFS on
some errors the page stays dirty after the error; and an errseq error
can be reported from another page. (From reading the sources, not
measured.) A reader cannot tell "its own sync returned" from "a later
sync covered it". The model's `reg_r6_retry_r8` fails
`ViewsNoExcluded` in a 30-state trace: header 3's own sync fails; a
later tombstone sync returns and writes header 3's page; the retry
writes header 5 over header 3; an open reads that block mixed at §R5
step 2 and step 6 and presents commit 4, which header 3 excludes.

**Owner's choice 13 (decided 2026-12-22): move the retry.** A header
write or sync failure retries at another position and holds the old one
until the change completes. Readers never see a commit that a header on
disk excludes, and the "dropped page" exception for header writes goes.
The cost is one region held per failed header attempt, with a cap. What
round 9 writes:

- **§R6.3, the retry.** A failed header write or sync retries from step
  2 at another position, taken by §R6.4 step 1's rule (the lowest the
  writer does not hold whose header block is a tombstone or does not
  check, else growth), with the next `seq` and a fresh nonce. An
  `Index` failure after the header's sync returned still retries from
  step 3 at the same position, writing the same `Index` from memory
  (round 8's rule, which held up). Failed parts are written again, and
  the change goes from step 2.
- **§R6.3, "Held positions".** A position a header attempt left behind,
  at a live retry, at a writer open, or at an `ENOSPC` move after an
  `Index` failure, is held until the change completes, then tombstoned
  and freed as §R7.3 frees any region. Every held position is freed that
  way. No `Index` was written under a failed header, so no catalog item
  names one. §R7.2 gains a bullet for held positions.
- **§R6.3, "The cap".** Held positions count with the regions left after
  failures toward §R6.4's limit, max(2, a quarter of the regions in
  use) within an hour; each failed attempt is also a dropped tick, so
  `MAX_CONSECUTIVE_DROPPED_TICKS` bounds them too. At either limit the
  writer stops with the last error, as on any failing disk, and the
  next writer open completes the change elsewhere and frees what was
  held. A held region costs its 4 KiB header block, and one region of
  the file's length when it came from growth. `Index` failures hold
  nothing. §R6.4's first paragraph and §R7.6 say the same; round 8's
  "repeated failures do not consume regions" now holds only for `Index`
  failures.
- **"What is left" is gone.** In its place, "Why another position" gives
  B1's trace and the model's result for the moved retry (`RetryMove`):
  `reg_r6_retry` passes every invariant, `ViewsSound` included
  (30,963,901 distinct states, depth 140; three positions, failed syncs,
  no dropped pages). The `FixRetrySame` discussion stays, as the reason
  no header is written twice with one `seq`.
- **§R2.8 and §R5 step 6** drop the exception "except over a header
  whose sync failed, where it gives the view a dropped and evicted page
  gives". It was false once a later sync made the header durable. Now
  no header is written over one of its own change, so every header
  write lands on a free block, and a mix is right to read as free. §R5
  step 6's "Why an equal vector" says a failed header's change completes,
  if at all, under a later header elsewhere.
- **§R12.** The row on a retried change's torn header now has the retry
  at another position: the first position holds the first header if a
  later sync made it durable, and the next writer open completes the
  change at a third. A new row covers B1's case. The `MoveBlobs` row
  with the retried header now has it at another position, which never
  takes the held cold region. The row on a change completed elsewhere
  covers every held position, not only `ENOSPC`'s. The writer-open row
  cites `reg_r6_hold_open` for the position rule.
- **Gone-check (b).** A moved retry that is torn, or whose page is
  dropped and evicted, lets its `seq` be issued again at a third
  position, which is the case check (b) is for, now without `ENOSPC`.
  The model's reissue configs have two positions, where a moved retry
  has nowhere to go (round 5's reissue set shrank to 2.4 million
  states for that reason), so they never reach it. Check (b) stays
  argued only (§R8.2, §R8.3), and "For the model" item 20 asks for a
  reissue config with three positions or more.
- **The bound's argument** (§R8.2, "A head that failed, and the bound")
  still holds, and now says why. Every header write still carries a
  `seq` above every one its writer knows: the moved retry takes the next
  `seq`, and a held position's next write is a tombstone with a higher
  one. No header is written twice with one `seq`. And a head synced
  before the probe began stays readable, now also when its own sync
  failed and a later sync covered it, since no retry writes over it.
  §R8.2's composition paragraph for the in-progress header's re-read
  says no retry writes at that block; only its tombstone does.

**M2: stale citations.**

- The depth-41 run is in the model's entry now: `reg_r6_hsb_mem`, a
  41-state trace (§R6.3, §R8.2; corrected in "Changes in round 8" in
  place).
- "The bound passes where it applies", with "a run with a kill and two
  refreshes stopped at depth 55", is withdrawn, as the model's round 5
  withdrew both. The bound decides refreshes in `reg_r6_hsb`
  (`BoundDecidesWitness`, a 37-state trace), which passes (21,258,464
  distinct states, depth 226), and passes with a kill and a writer open
  in `reg_r6_hsb_crash` (308,699,328 distinct states, depth 232).
- Item 16 has been run: `reg_r6_hsb_nopos` fails `ViewsCurrent` in a
  44-state trace, so the position check is needed. Corrected in place
  in "Changes in round 8" and "For the model".
- Item 17's prediction, "`ViewsNoExcluded` and `ViewsCurrent` hold",
  was refuted by `reg_r6_retry_r8`; `reg_r6_retry` passes under the
  moved retry. Recorded at item 17.
- The open's "sync, read back, decide" fails `PunchSafe`
  (`reg_r6_orb_drop`, a 12-state trace); §R6.4 step 1's "Why not at the
  same position" cites it.
- §R8.2's evidence list is restated on the model's round 5, with its
  figures. Two runs are cited for no more than they show:
  `reg_r6_hold_open` and `reg_r6_hold_open_r8` have no readers, so
  their reader invariants pass trivially (the draft cites them for the
  writer's side only); and at `reg_r6_retry`'s three positions the
  moved retry never moves twice, so a second move is listed as not yet
  checked.

**M3: a change stuck on a full volume** (§R7.6). A writer that took an
unpunched region under `ENOSPC` and died during the change leaves a
change in progress there. A writer open completes it only at another
position, and on a full volume every other position may need an
allocation (a punched region's `Index` blocks, growth), while a region
whose tombstone failed still has a header that checks. The open frees
nothing until the change completes. So the file stays stuck: every
commit fails with `ENOSPC`, the writer stops at its limits, and every
writer open does the same, until space is freed outside the file.
Readers are unaffected (the base to `prev_end` holds every acknowledged
commit). An operator sees `ENOSPC` on a full volume. Recovery is to free
space on the volume or grow it; the next retry or writer open then
completes the change, and nothing in the file needs repair. Round 8
said only that this "can cost more"; the draft now says the file stays
stuck. Completing in place would avoid it, and is not taken, for round
8's reason (a writer open cannot tell whether the in-progress header is
durable).

**For the model.** Item 16 is answered. Item 17 is answered but for its
third mutation, which stays. Items 18 to 20 are added: a second move at
four positions or more, the cap on held positions, and a reissue at a
third position for gone-check (b).

**The round-9 review** (a fresh adversarial review of the two round-9
commits) found nothing blocking: it built traces for repeated header
failures, a held header dropped and evicted, B1's late sync, a writer
open after a kill with held positions, an `ENOSPC` move after an `Index`
failure and a power loss at each step, and checked every model figure.
Its fixes, applied:

1. "Held positions" said no `Index` was written under a held position;
   that holds only for a failed header attempt. A position left after
   its header synced (an `ENOSPC` move, a writer open's in-progress
   position) may have an `Index`, whose parts §R7.2 holds.
2. The cap is stated once: each position a handle comes to hold counts
   once, when it becomes held; the dropped-tick limit (30 in today's
   `Writer`) bounds the positions one handle holds at once; the count is
   per handle, and a writer open's in-progress position is held but not
   counted, so held positions can accumulate across failing writer
   opens. §R6.4 and §R7.6 now say "positions held".
3. `ENOSPC`'s preference for an unpunched position is stated in §R6.4
   step 1's rule, and §R8.2's "§R6.3 takes the lowest free position"
   notes it.
4. A live writer's retry takes its position among its free set (§R7.2)
   as well as by the header blocks, so the open cold region, whose
   header page may have been dropped and evicted, is never taken.
5. M3: the claim about `space_stats` is withdrawn (what it reports for
   held positions is not defined); "a region whose tombstone failed"
   *may* still have a header that checks; recovery by the next commit's
   retry needs a writer that has not stopped; and each stuck writer open
   takes and holds one more region.
6. §R12's torn-header row no longer says a live writer retries after a
   tear; that follows a failed write or sync.
7. §R8.2's "no run has finished" with dropped pages is qualified: the
   model's round 5 finished `PageDrop` runs only under `ShapeHSB`, at
   two positions, or with no readers.
8. Failing configs are cited by trace length in states, as the model
   reports them (`reg_r6_retry_asis` 21, `reg_r6_reissue_asis` 38,
   `reg_r6_reissue_b` 40), not "depth".
9. Item 18's mutation is now one expected to fail (the second retry
   over a held header made durable); the one expected to pass is kept
   as an experiment.

Not covered by that review: how §R10's uploader ships and deletes the
objects of a held position's header.

**Grids.** No rule that affects sizes changed. Round 9 changes where a
retry after a failed header write or sync lands, and holds regions while
it waits; failures do not occur in the replay, so held regions never do
either. `regionmodel` and the grid scripts are unchanged, and the grids
were not re-run.

## Changes in round 8

A fresh review accepted round 7 with fixes. It checked R1 against a
tombstone whose sync fails and whose page is evicted, and the bound
against §R6.3's retry as written, and found nothing in either. The TLA+
model of this layout (its own PR) ran its round 4 with header reads that
are not atomic. It supports the tombstone design under round 6's and
7's rules, and it found one hole that is not in the tombstone design but
in §R6.3's retry (F1). The model's figures below are its own, from its
entry and its reviewer; none were re-run here.

**F1 (blocking). A retry wrote a new header over its change's own synced
header.** §R6.3 retried every failure "from step 2", with a new `seq` and
nonce at the same position, and §R6.4 step 1 completed a change in
progress the same way. When the header's sync had returned and the
`Index` failed, that wrote over a synced header, against §R2.8's "a
header block is written only to a region that is not in use". The model's
`reg_r6_retry_asis` fails `ViewsNoExcluded` at depth 21: a commit X
fails, a change starts with `prev_end` before it, H(s) syncs and its
`Index` sync fails; on the retry an open reads the block mid-write at
§R5 step 2 and step 6 and gets the same mix, which step 6 accepts and
§R2.8 reads as free; the open takes the base as newest and presents X.

The model's own fix, `FixRetrySame` (write the same header bytes again),
was not adopted. In the model it checks and writes in one step; a real
writer reads the block back or writes from memory, and the page can be
evicted in between. The model's reviewer built that version on a
scratch copy (`reg_r6_hsb`'s bounds, `ShapeHSB`, four header writes), and
it fails `ViewsCurrent` at depth 41; the run is in that review, not yet
in the model's entry (round 9: the model's round 5 has it, as
`reg_r6_hsb_mem`, a 41-state trace): H3's sync fails, region 0's tombstone
(`head_seq` 3) syncs, H3's page is evicted, a reader opens with bound 3,
the retry writes H3 again with `seq` 3, and the next refresh keeps the
bound, since 3 is not above it.

What round 8 writes (draft §R6.3, §R6.4 step 1):

- **A live writer** knows which sync failed. If the header's write or
  sync failed, it retries from step 2 with a higher `seq` and a fresh
  nonce, as before. If the header's sync returned and the `Index` failed,
  it retries from step 3: it writes the same `Index` bytes again from
  memory and syncs, and does not write the header block. Their catalog
  is still right, since no commit is written while a change is in
  progress and step 1's parts were synced before the header. Their
  `Regions` section can be stale, if the writer freed a region or opened
  a cold one meanwhile; the draft says why that is harmless (the list is
  not compared with the vector, and a low `high_seq` only lowers a
  bound the vector also gives). The rewrite dirties every page of the
  `Index`, so the next sync covers pages the failed one dropped; §R6.4's
  rule against writing again after a failure is about a head region the
  writer left, not a change in progress.
- **A writer open** does not know whether the in-progress header is
  durable, so it completes the change at another position, with the
  in-progress header's `prev_*`, the next `seq` and a fresh nonce. It
  then frees the in-progress position, as after `ENOSPC`. The position
  is the lowest whose header block is a tombstone or does not check, or
  growth: a region whose header checks is not taken before the change
  completes. The open's catalog runs only to `prev_end`, so the cold
  region of a failed `MoveBlobs` after it looks free; writing the new
  header there, then a power loss tearing it before the in-progress
  header reached the disk, would make the left region newest again with
  the `MoveBlobs` naming a region whose header no longer checks
  (`Corrupt`). The round-8 review found this; the first draft of round 8
  took "the one §R6.3 step 1 takes". This departs from the
  reviewer's proposal, "sync the file first; if the in-progress header
  still reads the same, continue from step 3". A sync does not write a
  page that was dropped after an earlier failed sync, and on Linux a
  descriptor opened after that failure was reported gets no error
  (`errseq_sample`, read from the source, not measured). So the header
  can read the same, the sync return, and the header still be only in
  the page cache. The change would then complete and take acknowledged
  commits under it, and an eviction would bring back the position's
  earlier value and lose them. That is the same reason the writer open
  already writes the base's unsynced tail again rather than only syncing
  it (§R6.4 step 2, §7's open-time rewrite). Writing the same bytes from
  what the open read is `FixRetrySame`, which fails above. Another
  position costs one more region until the tombstone, and needs the
  same allocation as before (a header block and the `Index`); only a
  writer open after an unclean end during a change pays it. On a full
  volume it can cost more: a change in an unpunched region taken under
  `ENOSPC` could complete in place with no allocation. If completing
  fails, the open still returns the writer, frees nothing, and each
  commit retries the change first.
- **The risk left** is a retry after a failed header sync, which writes
  over H(s) with a higher `seq`. A mixed read there makes a reader take
  the base as newest, perhaps with the failed commit X. When H(s)'s page
  was dropped, that is the view its eviction gives, which the draft
  already concedes. H(s) may instead be on disk, since a failed sync
  reports for the whole file; then only the mix gives that view, and the
  reader goes back to before H(s). Either way: H(s)'s change never
  completed and wrote no `Index`, X was reported failed (a plain view
  can present it, §12.1), no header whose sync returned excludes X, and
  a view holding H(s) as in progress opens again by step 4's second or
  third bullet. The model agrees: with `ViewsSound`
  checked, the round-7 rule fails earlier (depth 19) on exactly this, and
  its entry calls it the view a dropped and evicted page gives.
- **If the `Index` sync keeps failing,** each commit retries step 3 and
  fails, counted as dropped ticks, until the writer stops at the
  dropped-tick limit. No header is written, so no `seq` or region is
  spent; readers see a change in progress whose header is synced.
- **§R2.8 and §R5 step 6** keep "written only to a region not in use",
  which is now true but for a header whose sync failed, and point to the
  retry rule and its residual case. §R8.2's composition paragraph ("a
  retried header with a fresh nonce") now says that follows only a
  failed header write or sync.
- **The bound's argument, restated** (draft §R8.2, "A head that failed,
  and the bound"). It needs two facts, and both hold now. Every header
  write carries a `seq` above every one its writer knows (§R2.7): a
  header-failure retry takes the next `seq`, an `Index`-failure retry
  writes no header, and a writer open writes a new header elsewhere. No
  header is written again with its old `seq`, which is what broke the
  bound under `FixRetrySame`. And a synced header cannot be lost to an
  eviction, since its bytes are on disk; nothing writes over it but a
  later, higher value.
- **Other places that cited the old retry:** §R7.2's hold example (now
  a retried header torn after a failed header sync), §R10's example for
  keying objects by `(seq, nonce)` (now a power loss on macOS, where the
  per-commit sync is a barrier, losing a synced header after its ranges
  shipped), and six §R12 rows (a synced header with its `Index` not
  synced; a retried header torn; the two `MoveBlobs` rows; the two parts
  rows). The rows keep what they recover; their triggers follow the new
  rule. §R7.2's hold is kept to the `Index`'s sync: for a change's own
  `Index` that names parts it is needed, and for a failed `MoveBlobs`
  the header's sync would now do, but one rule serves both.

**Smaller items.**

1. **The model's round 4 is cited** (draft §R8.2, "The evidence,
   condition by condition", "The same re-read covers two more cases",
   the dropped-header paragraph, §R8.3). It reaches a reissued `seq` at
   the in-progress position (`reg_r6_reissue_reach`) and covers it with
   round 7's re-read alone (`reg_r6_reissue_ipre`) or with gone-check
   (a) alone (`reg_r6_reissue_a`), and with all three
   (`reg_r6_reissue`, 29,192,872 distinct states); it checks mixed reads
   with the byte-comparison re-read (`reg_r6_mixed`), §R5 step 6 with
   mixed reads (`reg_r6_mixed_step6`), round 7's re-read in its own steps
   (`reg_r7_iphdr_live` passes; the header read first,
   `reg_r7_iphdr_first`, fails `ViewsSound`), and the bound
   (`reg_r6_hsb`). Gone-check (b) is never decisive in any trace: alone
   it fails, and its case, a reissue at another position, needs
   `ENOSPC`'s retry, which the model lacks. It is kept on argument only,
   and the draft says so. With dropped header pages, three runs stopped
   at their caps with no violation (`reg_r6_drophdr` at depth 36,
   `reg_r6_ipdrop` at 54, `reg_tomb_faults` at 38); the draft claims
   only that, not `ViewsSound` with dropped header pages.
2. **The round-6 example for mixed reads** (§R8.2, "A read that
   overlaps a write") keeps the review's trace, and adds the model's
   finding that it cannot occur as drawn (B, freed after A's header,
   carries a tombstone with `head_seq` above `h`) and the shape that
   does reach the hazard: the later head beyond the probe's length read
   (`ShapeMix`; `reg_r6_mixed_asis` and `reg_r6_mut_hdronly` fail,
   `reg_r6_mixed` passes).
3. **§R2.8's third fact** now says that `ArchiveMut` itself is not
   `Sync`: the `Archive` it holds keeps its state in a `RefCell`
   (src/archive/store/mod.rs). That is stronger than the `Transaction`
   point, which stays.

**For the model.** Item 16 has not been run as a mutation; it stays.
(Round 9: the model's round 5 ran it, `reg_r6_hsb_nopos` fails
`ViewsCurrent`, so the position check is needed; and "passes where it
applies" was withdrawn there, see "Changes in round 9".)
Item 17 is added: round 8's retry rule and the writer open's completion
at another position, with the same-bytes rewrite from memory as a
mutation expected to fail `ViewsCurrent`.

**Grids.** No rule that affects sizes changed. Round 8 changes which
block a retry writes and where a writer open completes a change; neither
occurs in the replay, which has no failures. `regionmodel` and the grid
scripts are unchanged, and the grids were not re-run.

## Changes in round 7

A fresh review accepted round 6, with three minor findings. The TLA+
model of this layout (its own PR) ran its round 3 on the tombstone
design, and the review of that round accepted it with fixes. It
**supports the tombstone design**, under atomic header reads: one pass,
`head_seq` and the in-progress `Index` check each hold where it ran,
and each has a mutation that fails. It also found one hole in the probe
as written (R1). The model's figures below are its own, from its entry
and its review; none were re-run here.

**R1. The in-progress `Index` check could be defeated.** A live writer,
no crash: an open finds H2 in progress; H2's `Index` syncs and commit C
is synced in region 1; a refresh starts, and its probe reads the length
(two positions); the writer grows the file, writes H3 at position 2 and
completes that change; the probe reads position 1, still H2; the writer
frees region 1 (tombstone, sync, punch); the refresh reads H2's `Index`,
punched; it presents region 0's log without C, which was acknowledged
before the refresh began. That fails the model's `ViewsSound` (depth
45), and in the crash variant `ViewsCurrent` (`reg_tomb_asis_iphdr`).
Round 6's rules do not catch it: the probe took, at positions 0 and 1,
the headers the view holds, and no `seq` `v` or `h` with another nonce;
H3 lies beyond the one length read, so the byte-comparison re-read never
reaches it.
- Draft §R8.2 step 4, third bullet: read the in-progress header's
  `Index`, then that position's header **again, after** the `Index`;
  open again if the `Index` checks or the header is no longer the
  in-progress one. The new paragraph "The in-progress change" gives the
  trace, the argument (with the `Index` read at t1 and the header at t2,
  a change completed before the probe began shows as one or the other,
  because a free syncs its tombstone before it punches), and why the
  order matters: a header read before the `Index` lets the tombstone
  and the punch fall between the two reads. The model's fix
  (`FixIPHdr`) passes `reg_tomb_crash` and the live variant (58,946
  distinct states, depth 92); its review found the other order still
  fails.
- **With §R2.8:** the header read again is compared with a header that
  checks, by `seq` and `nonce`, not by bytes. A read that does not check
  is not that header, and opens again at once, with no re-read: a write
  there is a tombstone or a retried header with a fresh nonce (since
  round 8, only after a failed header write or sync), and its completed
  value would open again too. A mixed `Index` read does not
  check, so the header read decides; a read that overlaps the punch
  comes after the tombstone's sync.
- **What covers each case:** R1's trace, the third bullet only. The
  in-progress header dropped and evicted (`reg_tomb_asis_drophdr`):
  round 6's second bullet when the eviction precedes the probe's read
  of that position (the model's review found it covers the trace
  through depth 28), and the third bullet when it falls between that
  read and the re-read. A `seq` reissued with `head_seq` equal to `h`:
  the third bullet and round 6's second bullet, by argument only; no
  model run was seen to reach a reissue. (Corrected in round 8: the
  model's round 4 reaches one at the in-progress position and covers
  it; see "Changes in round 8".)
- **§R12 and the crash cases:** no row changes. R1 is a refresh's
  error, and what an open recovers is unchanged; the crash variant's
  writer open makes the same region change a live writer does. The
  draft's "Why one pass" now says what the third bullet adds to its
  `ViewsSound` claim when `h` is above `v`, which round 6 missed.

**R2. Why tombstones count toward the next `seq`** (draft §R2.7, with
pointers from §R3's `high_seq` and §R6.3 step 2). If a tombstone could
share a head's `seq`, step 4's second bullet (`v` with another nonce)
would open every refresh of a view on that head again: reopens, not
correctness. It also keeps "a position's value only increases" true of
`seq`s. The model does not show the rule is needed: `MutSeqNoTomb`
found nothing to depth 33, since its comparisons use the nonce. The
draft says so.

**R3. `head_seq` against the tombstone's own `seq`.** The model shows a
tombstone must count in the refresh's comparison (`MutNoHeadSeq` fails
on the hand trace and the lag shape). It does not show that `head_seq`
is needed over the tombstone's own `seq`: opening again on any `seq`
above `h` is equally safe. The draft (§R2.7) now states the claim it
makes for `head_seq`: fewer reopens, since a cold header or tombstone
written while the head stays put carries `head_seq` `v`, where its own
`seq` would open every refresh that overlaps cleaning or retention's
frees. That is not measured. `head_seq` is kept, as choice 5 decided;
it buys nothing else for correctness, which is the case for the owner
below.

**R4. `TailSure` without tombstones** fails at three positions and four
header writes (`reg_lag_tailsure`), not at four positions as rounds 5
and 6 said. Corrected in the draft's "`TailSure`, not adopted" and in
"Round 5: One pass, and `TailSure`" below; the item in "For the model"
is answered.

**R5. Confirmed.** The model's draft finding 7 (§R8.2 defined `h` twice)
was resolved in round 6: `h` is `v`, or the in-progress header's `seq`,
only. The own-header check (the probe's value at the view's head
position) has no counterexample in the model, which runs with it off.
The draft keeps it: it costs no read, since the probe reads that
position anyway, and round 6's argument for a `seq` issued again uses
it. "The evidence, condition by condition" in §R8.2 says so.

**Round 6's minor findings.**

1. **A file with no writer could make every refresh reopen.** A head
   header H(s) fails its sync; a cold header or tombstone X with
   `head_seq` s becomes durable; H's page is evicted; the writer stops.
   Every view has `h` = `v` below s, and every probe reopens. Adopted
   the fix proposed in review (draft §R8.1, §R8.2 step 4's first bullet and step 6,
   "A head that failed, and the bound"): an open whose vector holds a
   `head_seq` above `h` records the highest as the bound `b`, with the
   position and `(seq, nonce)` of one value X that carries it, and the
   first bullet compares with `b` while the probe takes X there. Why it
   is safe: H(b) never completed, or the view's `h` would be at least
   `b`; a writer that read or wrote X issues every later `seq` above
   `b`; a later writer that did not read X opened after X's page was
   evicted, so after the probe's read of X, and every head it writes is
   after the probe began. It does not reopen R1's hole: the third bullet
   compares the in-progress header by identity and never uses `b`.
   Cost: at most one reopen, then none while X stays.
2. **§R2.8's per-filesystem statements** now cite the kernel functions
   (Linux 6.x): `xfs_file_buffered_read` takes `XFS_IOLOCK_SHARED` and
   `xfs_file_buffered_write` `XFS_IOLOCK_EXCL`; ext4 reads through
   `filemap_read`, which copies an up-to-date folio without the inode or
   folio lock, while `ext4_buffered_write_iter` takes the inode lock and
   `generic_perform_write` the folio lock. They are marked as read from
   the kernel source, not measured; APFS's source is not public.
3. **§R2.8's third fact** now says that `ArchiveMut` gets one write at a
   time from `&mut self` (its `Transaction` only stages, and is not
   `Sync`) and one writing handle from the lock.

**For the model.** Items 13 to 16 below are added for its round 4:
mixed reads with the byte-comparison re-read, step 4's second bullet at
the head position and the reissued-`seq` half, round 7's re-read with a
mutation for the wrong order, and the bound.

**Grids.** No rule that affects sizes changed: the re-read and the bound
are a reader's, and R2 and R3 change reasons, not rules. `regionmodel`
and the grid scripts are unchanged, so the grids are unaffected and were
not re-run.

**A case for the owner (R3).** `head_seq` is part of choice 5. The model
shows that a refresh must count tombstones, not that it must count them
by `head_seq`: a rule on the tombstone's own `seq` (open again on any
`seq` above `h`) is as safe by the same argument and would drop a
field. What `head_seq` buys is fewer reopens while cold regions churn,
argued and not measured. The draft keeps it; the owner may prefer the
simpler field set at the cost of those reopens, which step 5's replay
could count.

## Changes in round 6

A fresh review of rounds 5 and 5b recorded reject, on one narrow point,
finding 1. It confirmed the rest: `src/` unchanged, `grid4.sh`
reproduced byte for byte, the figures (16.5 weeks, 1,629 × 4 KiB =
6.7 MB, 25 reads), the tombstone design, `head_seq` at a writer open,
and the one-pass argument on every other schedule it built. Details and
the traces are in "Round 6: mixed reads and a `seq` issued again".

1. **Blocking: a header read that overlaps the write it reads.** Round 5
   assumed that a read returns the durable value or a higher one. On
   ext4 a buffered read takes no lock against a buffered write of the
   same page, so a 4 KiB read can return a mix of old and new bytes.
   Round 5 took a mixed read as a free region, and so lost the evidence
   of a head change (the review's trace, D < B < A and V, is under
   "Round 6"). §R5 step 6 had the same hole: two mixed reads compared
   equal as "does not check".
   - Draft, new §R2.8: read atomicity is stated as a non-assumption,
     per filesystem: XFS serialises a buffered read against a buffered
     write; ext4 does not; APFS is not documented and is treated as
     ext4. §R2.8 also gives the three facts that bound a mixed read.
   - §R5 step 2: the vector records the bytes of a block that does not
     check (or a 128-bit hash). Step 6: two such blocks are equal only
     when their bytes are, with the argument for one mix read twice
     during one write.
   - §R8.2 step 3: a read that does not check and differs from the
     vector's bytes (zeros beyond its length) is read again, up to three
     times, else the view opens again. The second fact of "Why one
     pass" is restated for the values the probe takes, and the trace
     is answered there.
   - Choice: the review suggested reading again where the vector held a
     header that checks. That alone misses the trace when the vector
     held zeros or a torn block at A (a growth position, or a torn
     header, when the vector was read) and H2 was written since.
     Comparing bytes covers both cases, and it costs one 4 KiB compare,
     or a hash, per block that does not check.
2. **Step 4's second bullet once a `seq` is issued twice.** The view now
   records the in-progress header's position and nonce. Step 4 opens
   again when the probe's value at the view's head position or the
   in-progress header's position is not that header, or when the probe
   finds the `seq` `v` or `h` with another nonce. The review's path is
   under "Round 6". The third fact is restated for head headers whose
   sync returned, with the reason it fails for others. Found while
   answering this: round 5 also defined `h` as the highest `head_seq` in
   the vector, which can exceed the head headers' `seq`s when a later
   write outlives a dropped head header in the page cache. `h` is now
   `v` or the in-progress header's `seq` (§R8.2), and a value above it
   opens the view again until the writer's next head.
3. **§R2.7: "never returns to zeros once it has held a header" was
   false.** A retried header torn by a power loss reads as "does not
   check", and its `seq` can return with a new nonce. §R2.7 now lists
   the three ways a read can go back (a dropped page, a power loss, a
   mixed read) and why each is harmless to live views.
4. **§R5 step 2 recorded a tombstone as `(seq, nonce)`.** The vector
   entry is now `(seq, nonce, role, head_seq)` for a header or a
   tombstone. §R2.7 says the same.
5. **§R9 and the tombstone table disagreed.** One rule now, in both: for
   every header and tombstone that checks, its position, `file_uuid`, a
   `role` of at most 2, and `head_seq` equal to its own `seq` for a head
   header and below it for a cold header or a tombstone, at every depth.
6. **§R8.2 step 4's first bullet** no longer claims the view's own
   region freed when `h` is above `v`. The base's tombstone can carry
   `head_seq` = `h`. Step 1 and the second bullet catch it, and the
   bullet says so.
7. **F4's evidence.** Every `grid4.sh` run reports `part_rewrites 0
   part_deaths 0`, and those with several sources have `part_edits 0`.
   Neither rule fires in them, so their unchanged output says nothing
   about the prefix exemption. Round 5b's note understated this, and
   the round-5 bullet now says it plainly. `settle_parts` was checked
   against §R3.1 by reading. A cheap run that does exercise the rules
   was added: `grid5.sh` runs buffers of 1 and 3 days, whose `Index`
   forms parts. It runs each with the exemption and without it
   (`REGION_PART_NOPREFIX=1`, a new model option that restores round
   4's rule). With the exemption, every part dies whole (2 or 6 deaths)
   and none is rewritten, though cleaning edits parts outside their
   prefix. Without it, 2 to 9 parts are rewritten, and the `Index`
   bytes appended rise by 5.4% to 9.8%. The file's size changes by at
   most one region. Output: `model-results-5.txt`. "Round 6" has the
   table.
8. **§R2.2: a `role` above 2** is refused with `UnsupportedFeature`, at
   open or refresh, and by a writer, as §14.6 refuses a high-bit code.
- **For the model.** Mixed reads and a `seq` issued again are added to
  "For the model", items 11 and 12. The model's third round is running
  on them.
- **Grids.** `grid.sh` to `grid4.sh` reproduce their committed outputs
  byte for byte with the new option unset.

## Changes in round 5

A fresh review of round 4 recorded reject. The parts design, the hold
and every number held, and `grid.sh` to `grid4.sh` reproduced byte for
byte; the rejection was about the refresh's probe (draft §R8.2) and
choice 5. The owner then decided two things (2026-12-18): choice 5 on
ABA-proof headers (tombstones), and option (a) for a part's rewrite
under retention. The TLA+ model of the draft (its own PR) finished a
second round meanwhile; its results are cited here as provisional, not
yet reviewed. Details are in "Round 5: ABA-proof headers".

- **F1, blocking: ABA defeats the probe.** A position's header went
  header, zeros, header, zeros, so two reads of zeros could bracket a
  whole use, and a writer that frees a region during a pass hides from
  it. Answered by the owner's tombstones: freeing a region overwrites
  its header block with a tombstone carrying a fresh, higher `seq`, and
  punches the rest, so a position's header only ever increases. Draft:
  §R2.2 (`role` 2 and a new `head_seq` field in every header), new §R2.7
  (the tombstone's format, its `seq`, what readers do with it), §R3
  (`high_seq`), §R5 step 2 and step 6 and "Errors and the header vector"
  (equal vectors re-derived), §R6.3 (a header left by an `ENOSPC` retry
  is freed by tombstone), §R6.4 (the writer open frees by tombstone),
  §R7.3 (tombstone, full sync, punch of the rest; a failed tombstone
  leaves the region unpunched), §R7.5, §R7.6, §R8.2 (one pass, re-derived),
  §R8.3 (the next `seq` counts tombstones), §R9, §R10, and two §R12 rows
  for freeing in place of one. The hand traces are under "Round 5". One
  pass is enough on monotone headers, by an argument not yet
  model-checked, and choice 5 is re-costed at one read per region per
  refresh, half of round 4's.
- **F2, blocking: overstated model evidence.** "The TLA+ model requires
  two passes" is gone from choices row 5, the model's finding-2 row, the
  B5 row and §R8.2. §R8.2's "The evidence, condition by condition" now
  says which conditions of round 4's probe have a committed trace in the
  model's second round (the second pass, the length read again, a later
  head's header read again after its `Index`, the tail re-read), that
  the first three need a failed commit to survive the change, that the
  own-header check has none, and that on tombstones every condition is
  proposed, pending the model.
- **F3: victims that hold parts.** §R7.4: a victim's live count falls to
  0 at the next region change, not when its commits sync (step 6), and a
  region waiting for that change is not chosen again as a victim.
- **F4: retention against the rewrite.** The owner's (a) in §R3.1 (dead
  entries that form a prefix by `last_ts` do not count toward the
  half-dead rewrite, decided when an `Index` is written), in
  "Several-source buffers with compaction" below, and in `regionmodel`,
  which now decides at `Index` time, as the draft does, not at each edit.
  `grid4.sh` was re-run in round 5b (below); its output did not change.
- **F5:** §R7.4: "the failed part is never named; the region is freed by
  §R7.2 when its live count is 0", for a failed `Blobs` and a failed
  part alike.
- **F6:** the §R12 row "parts and header synced, the new `Index` not":
  the next writer builds its `Index` from the base and writes parts as it
  needs; the failed attempt's parts are dead bytes. §R6.4 drops "or in a
  change in progress" from what the writer open keeps.
- **F7:** a §R12 row for a region change whose `Index`, naming new
  parts, fails its sync, then a retried header torn; §R7.2 and §R6.3:
  the hold lasts until the retried change completes, at the same
  position or, after `ENOSPC`, at another.
- **F8:** the model is cited as "the TLA+ model (its own PR)" with its
  config names, not by file paths that may change before it merges.
- **F9:** under "The model with edits and metadata parts": 8 sources
  also fail at F = 1.25 (215.1 MB against 212.6).
- **F10:** §R3.1: a part's `entries` in the `Parts` section must equal
  its body's count, or the file is `Corrupt`.
- **F11:** §R9: `verify` checks the parts of every `Index` in the newest
  head region's log.
- **F12:** §R10: the uploader's floor names the record that frees a
  region whose last live items were parts (the next region change's
  `Index`); a cold region shipped in ranges is not shipped again whole.
- **From the model's second round:**
  1. §R6.4: a writer open frees nothing until the change in progress it
     completes has completed; if that fails, the regions stay held. A
     §R12 row for the case (`reg_asis_open_punch` fails without the
     wait, `reg_hold_open` passes).
  2. §R8.2: the second pass, the length read again and the header read
     again after a later `Index` need a failed commit that survives the
     change; with round 5's probe they go (above).
  3. §R8.2: the own-header check has no counterexample; it is now implied
     by the `head_seq` condition, and stated as unshown.
  4. §R8.2 step 5: the re-read holds because a dropped page, once
     evicted, does not come back, not because two equal passes make an
     instant.
  5. Round 1's two standing model findings, §R5 steps 3 and 4 reporting
     `Corrupt` at once and §R8.3's `Corrupt` under an unchanged header,
     were resolved in round 4 (the model's findings table, rows 3 and 4);
     no list in this entry carries them as open.
- **Choices.** Choice 5 is "every header, on ABA-proof headers
  (tombstones)". The part rewrite under retention is new row 12,
  decided (a). Choice 4 notes that a free region's header block stays
  allocated.
- **For the model.** What the model must add to check tombstones is
  listed under "Round 5", for its next round.
- **Grids re-run (round 5b).** The input recording was fetched and its
  SHA-256 checked. `grid4.sh` was re-run on the F4 model (rewrites decided
  when an `Index` is written, dead prefixes by `last_ts` exempt): its
  output equals round 4's `model-results-4.txt` byte for byte, so no
  figure in the entry or the draft changes, and no conclusion changes.
  That is no evidence for the exemption. Every `grid4.sh` run reports
  `part_rewrites 0 part_deaths 0`, and the several-source runs have
  `part_edits 0`. Neither the rewrite rule nor the exemption fires in
  them, so their output could not change. Round 6's `grid5.sh` runs
  buffers in which both fire ("Round 6"). `grid.sh`, `grid2.sh` and
  `grid3.sh` also reproduce their committed outputs byte for byte. The
  longest run took about 35 seconds.
- **Estimate.** Tombstones add 0.25 week to step 2 and 0.25 to step 5:
  about 16.5 weeks serial, not 16.

## Changes in round 4

The fresh review of round 3 accepted it. The owner then decided five
choices (2026-12-18), and the TLA+ model of the draft (its own PR)
reported five findings. Details are in "Round 4: parts, frozen entries and the
model's findings".

- **Decided.** Choice 11: `Index` parts named by reference, (a'). Choice
  1: one layout for every file, with it. Choices 2 and 3: 8 MiB regions
  by default, 16 MiB for linear recordings, F = 1.2. Choice 5: a refresh
  reads every region header; a hint record can come later as an
  optimisation. The choices table marks each as decided.
- **Draft, parts.** New §R3.1 (the `Parts` section `0x8b`, how an `Index`
  states a changed entry of an immutable part, the writer's rules); §R1,
  §R2.1 (the `AddSource` limit is now one source's metadata against half
  a region), §R2.6, §R4, §R5 step 4 and step 5, §R6.3 step 1, §R6.4,
  §R7.1 (part liveness), §R7.2 (the hold), §R7.4 step 5 and a failed
  part write, §R8.2 step 2, §R8.3, §R9, and five §R12 rows.
- **Draft, frozen entries.** An entry a part holds that was dropped since
  has its bit set in the part's `dead` bitmap in the `Index`; one replaced
  in place (`SegmentIndex`, `MoveBlobs`) has its bit set and its current
  value inline; metadata patches lie over a metadata part inline, with a
  list of removed keys; a part half dead is rewritten.
- **Draft, the hold** (§R7.2, with model finding 1): every region that a
  failed record names outside its own head region is held until the
  region change that excludes it has completed. That is a failed
  `MoveBlobs`'s cold region, as before, and now also the cold regions of
  a failed `Index`'s parts.
- **Draft, from the model.** §R5 step 3 covers a vector with no head
  region, and steps 3 to 5 defer every error to the two-attempt rule
  (finding 3). §R5 step 4, §R8.3 and §R8.2 step 5: a failed commit's
  dropped pages read as gone, not as damage (finding 4). §R8.2: the probe
  is two header passes with the length read between them, the view's own
  header checked, and a later head's header read again after its `Index`
  (finding 2). Finding 5 was already answered by round 2; §R2.2's field
  comment now says so. (Round 5 replaces the two passes: two equal
  passes do not show that nothing moved, and the probe is now one pass
  on ABA-proof headers.)
- **Draft, §R10.** The open cold region is shipped in ranges, each
  before the first commit or `Index` that names it. Without this, a
  restore could name blobs (a `MoveBlobs`, already in round 3) or parts
  that were never shipped.
- **Choice 5's cost doubles**: two header passes per refresh, about 50
  reads of 4 KiB at 4 hours at 8 MiB, and 3,258 (13.3 MB) for a 14-day
  linear recording at 8 MiB. Probing only every N refreshes is not
  sound, and is not recommended. (Round 5: one pass again, 25 and 1,629.)
- **Model.** Two options in `regionmodel.rs` (`REGION_PART_EDITS`,
  `REGION_META_PARTS`), `grid4.sh` and `model-results-4.txt`. Edits do
  not change the 14-day figures (1.20 times live; the `Index` 17.9% of
  appends at 8 MiB, 11.1% at 16 MiB). Several-source buffers with
  metadata parts: 4 sources at 8 MiB and F = 1.2 fall from 232.0 MB to
  202.7 MB at 4 hours, and 8 sources now run at 8 MiB (206.7 MB).
  Rounds 1 to 3 still reproduce byte for byte.
- **Estimate.** Parts cost about 2.75 weeks, not 2, and the model's
  findings add 0.25 to step 3: about 16 weeks serial, not 15.

## Changes in round 3

The fresh review of round 2 accepted its size work and protocol fixes,
and asked for one addition and three text fixes.

- **New: the long-recording `Index` limit** ("Round 3: the long-recording
  `Index` limit", and choice 11). A region file whose `Index` no longer
  fits a region can no longer be written. For one source that is about
  3 days at 8 MiB and about 6.5 days at 16 MiB, with the `Index` over
  half of every byte written from about 1.5 and 3.3 days. With five
  sources it is hours. Recommended fix: `Index` parts, named by
  reference from the `Index`. Choice 1 stays one layout only with it.
  Choice 2 keeps 8 MiB, and 16 MiB for linear recordings for cost.
  Round 2's "16 MiB for more than five sources" goes. The model numbers
  are in `model-results-3.txt`, from `grid3.sh`.
- **Draft §R10:** shipped objects are keyed by the region's
  `(seq, nonce)`, since a `seq` can be issued twice.
- **Draft §R6.4 step 3:** after an unclean end, `prev_end` is the end of
  the log's last commit or `Index`, never of a marker, as §R2.4 says.
- **Choice 1's linear figures** are round 2's (1.20 and 1.18 times live),
  and "Round 2: the result" names the ambiguity of the robustness rule at
  F = 1.15.
- **Corrected in place:** round 2's reason that 4 MiB cannot hold the
  24-hour recording.

The draft has no `Index` parts yet. They are written into it once the
owner decides choice 11. (Round 4 writes them, as §R3.1.)

## Changes since round 1

A second fresh-context review rejected round 1's size result and found
gaps in the protocol. Implementation of plan steps 1 to 3 has started
from the round-1 draft, so every change to a section those steps build on
is listed here.

- **The size result and choices 2, 3 and 5.** The model now counts the
  zeros ahead of the log that the draft's §R7.5 requires, and restates a
  stream's rows as FORMAT-v6 §3.2 requires. With the zeros, round 1's
  setting (16 MiB regions, F = 1.25) passes rule 2 by 2.6 MB at 15
  minutes and 3.1 MB at 4 hours, within C's noise, and fails at F = 1.3.
  By a robustness rule committed before the new sweep, the
  recommendation becomes **8 MiB regions and F = 1.2**: 49.9 MB at 15
  minutes (1.12 times C) and 197.4 MB at 4 hours (1.16 times C). With F
  off by 0.05, the margins are 5.0 MB at 15 minutes and 7.2 MB at 4
  hours, the second still inside C's noise. See "Round 2: the result",
  which also says what changed in the sweep after its rule was committed.
  Choice 5 becomes "read every header on every refresh".
- **Step 1, writer CPU:** no design change. Its acceptance gains
  allocation and `Catalog::clone` counts per commit ("Plan and estimate").
  The step merged as #151 while this round was written, with such counts
  ([A v6 commit copied the whole catalog](2026-12-17-commit-catalog-clone.md)).
- **Steps 2 and 3, `Regions.tla` and the format primitives and reader.**
  Changes in the draft:
  - §R2.1: the default `region_bytes` is 8 MiB; the `AddSource` limit is
    restated (about 5 sources of the recording's metadata at 8 MiB).
  - §R2.3, §R2.4, §R2.5, §R6.2 and §R6.3 step 2: `prev_end` is the end of
    the last commit (or `Index`) whose sync returned, never of a marker,
    and a non-newest head region's log ends exactly there, at a record
    that checks. A marker after it is outside the log, and the new
    region's `Index` takes its number. Before, a marker missing at
    `prev_end` read as `Corrupt`.
  - §R3 and §R8.3: `high_seq` follows the `Regions` list. §R8.3 had put it
    after `count`.
  - §R5 step 3: the search of a head region takes only records numbered
    above the header's `first_number`. That bounds a spurious `Corrupt`
    below 2^-45 per search, down from about 1 in 2,000.
  - §R5 step 6: eight restarts, not three, with the rate of header
    changes that sets it.
  - §R6.4: a writer open that completes a change rewrites nothing in the
    base. Its punch follows a full sync, and keeps a cold region that an
    adopted `MoveBlobs` names.
  - §R7.2: the cold region a failed `MoveBlobs` names is not freed until
    the region change that excludes the `MoveBlobs` has completed, its
    `Index` synced.
  - §R7.3 and §R7.6: APFS's `ENOSPC` after a write into the block before
    a hole, and which limit stops a writer on a full volume.
  - §R7.4: `CarryRows` restates every live row of the stream at or below
    `through_ts`, wherever the row is. §3.2 is unchanged. One stream's
    carry is never split; a victim whose carry cannot fit is not cleaned.
    A failed `MoveBlobs` holds its cold region.
  - §R7.5: the zeros ahead allocate the head region whole, at 16 MiB or
    less.
  - §R8.2: a refresh reads every region header after its forward read,
    every time. A marker past `prev_end` is dropped without opening
    again.
  - §R8.3: a `seq` can be issued twice, and the nonce covers it.
  - §R12: rows for a region change, a failed `MoveBlobs` and the torn
    retry.
- **The plan.** Step 5's acceptance is now the 1.25 times C rule,
  measured on the real writer by replay with the zeros counted. Step 7 is
  1.5 weeks. The serial sum is 13 weeks.
- **Corrected in place:**
  - the claim that C's figure includes zeros "that B does not keep";
  - the floor in the plateau test's reasoning;
  - the table of what carries over from the C work.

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
  reuse: it holds no allocated bytes. (Since round 5 the draft keeps the
  header block, holding a tombstone, allocated: 4 KiB per free region,
  which the model does not count.)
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

## Result of the gate, round 1

Round 1's model left out the zeros ahead of the log, and it restated only
a victim's own rows when cleaning. Both are corrected in "Round 2: the
result" below, which replaces this section's verdict on rule 2. The
figures here stand as what the round-1 model gives.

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

So, without the zeros ahead, B passed rule 2 at 16 MiB with a margin of
5% at 4 hours (201.6 against 212.6 MB). What the model leaves out goes
against B: no preallocation, no filesystem rounding and no failed syncs
([the earlier entry](2026-12-16-segments-versus-rebase.md), "What this
does not show").

**Corrected in round 2.** This paragraph said that C's measured figure
includes up to 8 MiB of zeros after its log "that B does not keep". B
keeps them too: the draft's §R7.5 writes zeros ahead of the log in the
head region, and at 16 MiB they fill the head region within two commits.
With them counted, the same setting is 53.0 MB at 15 minutes and 209.5 MB
at 4 hours (below).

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

**What changed after the rule was committed.** The review of this round
pointed out that the entry did not say this:

- The first run of `grid2.sh` stopped on an 8-source file at 16 MiB: a
  `CarryRows` record of 14.3 MB did not fit a region. The stream-wide
  carry then gained its split between streams. Against that first run,
  this changed 60 runs, all with the stream-wide carry at 24 MiB and
  above. It changed no one-source run at 16 MiB or less.
- F = 1.1 and 1.45 were added, so that every F the rule ranks has both
  neighbours. That was done after the one-source runs at F = 1.15 to 1.5
  had been produced and tabulated, and it changes the rule's pick (see
  "Round 2: the result"). So the recommendation uses the grid as
  committed.
- Added for the sensitivity sections only, deciding nothing: 6 MiB with
  2 sources, F = 1.1 to 1.3 for every several-source run, and the
  24-hour runs at 6 MiB. Also, 4 sources at 6 MiB were left out, because
  the model does not split a seal batch.

## Round 2: the result

The figures are from
[`model-results-2.txt`](2026-12-17-regions-in-one-file/model-results-2.txt),
tabulated by `tab2.sh`. Sizes are in MB, as means over the measured half.
C is 44.5 MB at 15 minutes and 170.1 MB at 4 hours, so the limit, 1.25
times C, is 55.6 and 212.6 MB. The rows that decide have 8 MiB of zeros
ahead and the stream-wide carry. Byte counts are by replay; nothing here
is a timing. Round 1's `grid.sh` output still reproduces byte for byte.

**The headline, restated.** Round 1's setting, 16 MiB at F = 1.25, with
the zeros counted:

- 15 minutes: 53.0 MB, 1.19 times C. Round 1 said 46.6 MB, 1.05 times.
- 4 hours: 209.5 MB, 1.23 times C. Round 1 said 201.6 MB.

The margins are 2.6 MB and 3.1 MB. At 15 minutes the zeros add 6.4 MB:
with three or four regions in use, the head region is a quarter of the
file, and it is allocated whole.

C's allocated bytes vary by about 2 MB between identical runs at 15
minutes. So at this setting B passes only within C's noise. At F = 1.3 it
fails at 4 hours (217.9 MB).

**Rules 1 and 2 at each size.** Allocated mean, 15 minutes / 4 hours, in
MB:

| size | F = 1.5 (rule 1) | F = 1.25 (rule 2) | rule 2's margin |
| --- | --- | --- | --- |
| 4 MiB | 59.8 / 249.9, NO-GO | 51.1 / 208.3, passes | 4.5 / 4.4 |
| 6 MiB | 59.8 / 247.6, NO-GO | 50.9 / 206.3, passes | 4.8 / 6.4 |
| 8 MiB | 59.6 / 246.3, NO-GO | 49.9 / 205.4, passes | 5.7 / 7.2 |
| 10 MiB | 61.1 / 250.5, NO-GO | 49.8 / 208.8, passes | 5.9 / 3.9 |
| 12 MiB | 60.8 / 251.0, NO-GO | 51.4 / 209.1, passes | 4.2 / 3.5 |
| 16 MiB | 59.6 / 251.0, NO-GO | 53.0 / 209.5, passes | 2.6 / 3.1 |
| 24 MiB | 57.5 / 249.9, NO-GO | 56.0 / 223.2, NO-GO | -0.4 / -10.5 |
| 32 MiB | 59.0 / 246.9, NO-GO | 59.8 / 254.0, NO-GO | -4.1 / -41.4 |

- Rule 1 is NO-GO at every size, at both retentions.
- Rule 2 passes at 4 to 16 MiB.
- No size passes rule 2 with a 4-hour margin above 7.6 MB. That figure is
  C's 15-minute noise, 4.5%, applied to C at 4 hours; C's own 4-hour
  noise was never measured.

**Worst margin over F ± 0.05.** This is the rule's measure of
robustness: the smallest margin over F - 0.05, F and F + 0.05, in MB,
15 minutes / 4 hours. The F = 1.15 column uses F = 1.1, which was added
after the rule:

| size | F = 1.15 | F = 1.2 | F = 1.25 | F = 1.3 |
| --- | --- | --- | --- | --- |
| 4 MiB | 5.6 / 6.3 | 4.5 / 4.4 | 3.3 / -4.1 | 1.1 / -12.4 |
| 6 MiB | 6.3 / 5.6 | 4.8 / 6.4 | 2.1 / -1.9 | 0.0 / -10.4 |
| 8 MiB | 5.0 / -3.0 | **5.0 / 7.2** | 1.7 / -1.4 | 1.7 / -9.5 |
| 10 MiB | 4.4 / -3.9 | 4.4 / 3.9 | 4.0 / -4.7 | 3.4 / -12.8 |
| 12 MiB | 5.7 / -13.6 | 4.2 / 0.8 | 4.2 / -5.2 | 0.3 / -13.4 |
| 16 MiB | 4.5 / -25.4 | 2.6 / -25.4 | 0.9 / -5.3 | 0.2 / -13.0 |

**The recommendation: 8 MiB and F = 1.2.** On the grid as committed with
the rule, this pair has the largest worst margin: 5.0 MB at 15 minutes
and 7.2 MB at 4 hours. Next come 6 MiB at F = 1.2 (4.8) and 4 MiB at
F = 1.2 (4.4).

F = 1.15 is where the rule, as committed, is ambiguous: its lower
neighbour, F = 1.1, was not in the grid. Read as needing both
neighbours, the rule cannot rank F = 1.15, and its pick is 8 MiB at
F = 1.2 (5.0 MB). Read as taking the neighbours the grid has, it ranks
6 MiB at F = 1.15 first (6.3 MB, over F = 1.15 and 1.2), then 4 MiB at
F = 1.15 (5.6 MB), then 8 MiB at F = 1.15 and at F = 1.2 (5.0 MB each).
This entry used the first reading. On either reading every contender is
within 1.3 MB of the others, below C's 2 MB noise at 15 minutes. So the
rule does not separate them, and the secondary counts below decide.

F = 1.1 was added later, after the one-source runs at 1.15 and above had
been produced ("What changed after the rule was committed", above). With
it, 6 MiB at F = 1.15 ranks first (worst margin 5.63 MB), then 4 MiB at
F = 1.15 (5.61), then 8 MiB at F = 1.2 (5.01). All three are within
0.6 MB of each other, below any noise, and the 4-against-6 difference is
0.012 MB. Because that addition was made with results in view, the
recommendation is the committed grid's pick. It is also ahead on every
secondary count:

- its 4-hour worst margin is 7.2 MB, against 5.6;
- its `Index` is 12% of its appends at 4 hours, against 16% at 6 MiB and
  24% at 4 MiB;
- a refresh reads 25 headers at 4 hours, against 32 at 6 MiB;
- a file of two sources passes at the same F (201.2 MB, against 208.5
  at 6 MiB and F = 1.15).

4 MiB is out on its own terms. With the draft's `Index` (72 bytes a
segment, "Round 3"), the 24-hour recording stops at 23.2 hours, where a
3.0 MB `Index` and the next commit no longer fit one region. With round
2's 64-byte `Index` it finishes, but in its last six hours the
`Index` is 60% of what it appends. (Corrected in round 3. This paragraph
said the `Index` was about 1.9 MB at 24 hours and that a region-start and
a cleaning's `Index` did not fit together. It is 2.8 MB, and the pair
never binds; see "Round 3".)

At the recommended point:

- allocated: 49.9 MB at 15 minutes (1.12 times C) and 197.4 MB at 4 hours
  (1.16 times C), margins of 5.7 and 15.2 MB;
- appended: 516.3 and 529.9 MB an hour (0.60 and 0.55 times C), of which
  `Index` is 41.6 and 63.9 (8% and 12%);
- copies: 1.04 blob copies per byte sealed at both retentions, at most 2
  of any blob, and at most 1 of any row;
- regions in use: 7 at 15 minutes and 25 at 4 hours, at most.

**Does B pass with a margin larger than C's noise?** At the recommended
point, yes: 5.7 MB at 15 minutes against C's 2 MB, and 15.2 MB at 4 hours
against 7.6 MB.

The rule also measures what happens if F is off by 0.05:

- at 15 minutes the margin stays above C's noise: 5.0 MB, at F = 1.15;
- at 4 hours it does not: 7.2 MB at F = 1.25, against 7.6.

No size and F in the sweep clears both.

So B passes rule 2 with room at the chosen point, and only within C's
noise at 4 hours once its sensitivity to F is counted. That is the
review's finding for 16 MiB, at a point with more room. Plan step 5 now
measures the real writer against the rule before steps 6 to 9 build on
it.

**Why the result moves in steps.** The file allocates whole regions, plus
the head region whole once its zeros are written. At 4 hours, 16 MiB runs
hold 13 to 15 regions, and one region is about 10% of C. Below some F, the
cleaner takes regions young enough to hold live rows, and copies blobs
that die soon after. At 16 MiB and F = 1.15 that gives 238.0 MB and 1.49
blob copies per byte sealed. Smaller regions shrink both steps: at 8 MiB,
one region is 4.9% of C at 4 hours.

**Sensitivity, deciding nothing:**

- *Without the zeros* (round 1's model): 8 MiB at F = 1.2 is 46.4 /
  196.9 MB, so the zeros cost it 3.5 MB at 15 minutes and 0.5 MB at 4
  hours. 16 MiB at F = 1.25 is 46.6 / 201.6.
- *2 MiB of zeros ahead instead of 8*, a writer constant: 16 MiB at
  F = 1.25 is 49.3 / 204.5, and 8 MiB at F = 1.2 is 48.4 / 197.4.
- *The carry.* The stream-wide carry adds no bytes in any one-source run:
  in this workload, a stream's live rows in a victim are always its
  oldest live rows. With 8 sources it carries 29 MB an hour of rows from
  outside the victim (16 MiB, F = 1.25, 4 hours), and the model counts
  them.
- *Several sources* (the `Index` k times larger, the same rows; 4-hour
  allocated mean, MB, F = 1.1 to 1.3):

  | file | 1.1 | 1.15 | 1.2 | 1.25 | 1.3 |
  | --- | ---: | ---: | ---: | ---: | ---: |
  | 2 sources, 6 MiB | 214.8 | 208.5 | 200.9 | 209.2 | 217.8 |
  | 2 sources, 8 MiB | 218.5 | 215.0 | 201.2 | 210.0 | 217.7 |
  | 4 sources, 8 MiB | 235.7 | 237.5 | 232.0 | 210.3 | 218.8 |
  | 4 sources, 16 MiB | 244.0 | 240.5 | 230.6 | 211.8 | 219.3 |
  | 8 sources, 16 MiB | 253.8 | 249.6 | 249.7 | 245.4 | 221.3 |

  The best F rises with the sources: 1.2 for two, 1.25 for four. Eight
  sources pass nowhere at 16 MiB. C was not measured with several
  sources, so the one-source limit is a reference only. F is a writer
  constant, so a writer can choose it from the `Index`'s share of a
  region without a format change. That is left open.
- *The linear recording* (rule 3, 24 hours):
  - 8 MiB at F = 1.2: 975.1 MB allocated for 815.1 MB live (1.20
    times), a length of 1,015.0 MB;
  - 16 MiB at F = 1.2: 965.2 MB (1.18 times), a length of 1,023.4 MB.

  Rule 3 passes at every size and F run. At 8 MiB, though, the recording
  appends 582.7 MB an hour, 119.3 of it `Index`, against 527.3 MB at
  16 MiB, and a refresh reads 121 region headers against 60. At 6 MiB it
  is 643.1 MB an hour and 156 headers. So a linear recording should be
  created with 16 MiB regions (choice 2).
- *Header changes* (a region header written or punched, each a change a
  reader's header vector sees): 128 an hour at 8 MiB, F = 1.2, 4 hours,
  against 61 at 16 MiB, F = 1.25. They come in bursts within one tick (draft §R5
  step 6).

## Round 3: the long-recording `Index` limit

A region file has a limit that today's layout does not have. A head
region starts with a full `Index`, no record spans two regions, and
`region_bytes` is fixed at create. The `Index` grows with every live
segment, so a file that keeps its segments, a linear recording, reaches
a point where its `Index` no longer fits a region. After that it cannot
be written (`RecordTooLarge`). Sources added over time reach the same
point sooner.

**How the `Index` grows.** The figures are from
[`grid3.sh`](2026-12-17-regions-in-one-file/grid3.sh)'s output,
[`model-results-3.txt`](2026-12-17-regions-in-one-file/model-results-3.txt).
They are byte counts by replay, at F = 1.2 with 8 MiB of zeros ahead and
the stream-wide carry. The model gains four options for this
(`regionmodel.rs`, "Options added in the third round"). Unset, they
change nothing: round 1's `grid.sh` and round 2's `grid2.sh` output
still reproduce byte for byte.

- The recording seals about 111 streams every 5 minutes: 32,059 live
  segments a day, all kept.
- The draft's `Index` is 0.72 MB of source metadata, plus 72 bytes per
  live segment (the fitted 64, plus the 8 bytes of `seq` that §R3 adds
  to the segment's data `ref`), plus the `Regions` section. It is 1.88 MB
  at 12 hours and 3.04 MB at 24 hours, and it grows 2.31 MB a day.
  Round 2's model, at 64 bytes, gives 2.78 MB at 24 hours and 2.05 MB a
  day.
- The round-3 brief estimated 1.9 MB at 24 hours and 1.2 MB a day. 1.9 MB
  is the `Index` at about 12 hours, and the same figure appeared in round
  2's text about 4 MiB regions (corrected in place above). The limits
  below are therefore about half the brief's.

**What binds.** The brief expected a head region to need room for two
`Index` records: its opening one and a cleaning's. That pair does not
bind. A cleaning writes an `Index` only for a head region that no later
`Index` covers (§R7.4 step 1). Every closed head region is covered by
its successor's opening `Index`, so the case hardly arises. If it does
and there is no room, the writer can change region, and the new opening
`Index` covers the victim. In the model, writing a cleaning's `Index`
that does not fit as the next region's opening one
(`REGION_INDEX_CHANGE`) changes nothing, to the tick, at either size.
What binds is one `Index` plus the next commit.
The model does not split a seal batch, and it groups carries into
commits of up to 4 MiB, so its largest commit is about 4.2 MB. It stops:

- at 8 MiB, at 2.72 days (a 7.0 MB `Index`, then a 4.2 MB commit);
- at 16 MiB, at 6.23 days (a 15.1 MB `Index`, then a 4.0 MB commit).

The writer splits commits (§R6.2), so for it the last point is where
the `Index` alone fills the region: 3.3 days at 8 MiB and 7.0 days at
16 MiB.

**The cost before that point.** It is in appends, not in space. The
allocated bytes stay at 1.19 to 1.20 times the live bytes up to the
stop, since the cleaner holds F. But a region's opening `Index` grows
while the region does not, so the `Index` takes a growing share of what
is written. Share of appended bytes, over six hours:

| size | 12 h | 1 day | 2 days | 3 days | 4 days | 6 days |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 8 MiB | 18% | 32% | 59% | stopped | | |
| 16 MiB | 11% | 17% | 29% | 42% | 56% | 85% |

At 8 MiB the recording appends 566 MB an hour at 12 hours, 677 at a day
and 1,136 at two days. Past half a region the `Index` is about half of
every byte written. That is the point §R2.1 already uses to refuse an
`AddSource`, so this entry calls it the practical limit.

**The limit in days.** One source is measured; 5 and 20 sources are
arithmetic from the same constants. Each added source is assumed to be
like the recording, with 0.72 MB of metadata and 32,059 segments a day.
The model's own several-source option scales the metadata only, which
would give longer times.

| sources | size | `Index` over half a region | `Index` alone no longer fits |
| --- | --- | ---: | ---: |
| 1 | 8 MiB | 1.5 days | 3.3 days (the model: 2.7) |
| 1 | 16 MiB | 3.3 days | 7.0 days (the model: 6.2) |
| 5 | 8 MiB | 1.2 hours | 10 hours |
| 5 | 16 MiB | 10 hours | 1.1 days |
| 20 | 8 MiB | refused at create: §R2.1 refuses the 6th source | refused |
| 20 | 16 MiB | refused at create: §R2.1 refuses the 12th source | refused |

- Rolling buffers are bounded by their retention, not by time. A
  source's `Index` is 0.72 MB plus 96 KB per hour of retention: 1.1 MB
  at 4 hours, 3.0 MB at 24 hours. A 24-hour buffer of two sources
  passes half of an 8 MiB region after about 14 hours.
- Sources added over time hit §R2.1's refusal. Under round 2's advice
  ("16 MiB for more than five sources"), a file created at 8 MiB with
  five sources refuses its sixth. Choosing the region size at create
  requires knowing the source count in advance.
- Today's layout has no such limit. Its `Index` grows the same way, but
  is written on a 16 MiB cadence and may be any size.

**The candidates.**

*(a) An `Index` split across several records, or a cleaning's `Index`
naming only what changed since the region's first.* Format change: a
continuation record kind, or a delta section. Neither removes the limit.
An open builds the whole catalog from the newest head region's log
(§R5), so every piece must still be in that region, and they fill it at
the same point. A delta `Index` shrinks only a cleaning's `Index`, and
that pair never binds. Reader cost: a merge of the pieces at open.
Effect on the size results: none, and none on the limit. Ruled out in
this form.

*(a') `Index` parts named by reference: the form of (a) that works.* The
`Index` keeps its fixed sections and names immutable parts, held in cold
regions like blobs, for its two large sections.

- **Format change.** An `Index` section `Parts` (code `0x8b`):
  `u32 count, count × (u8 what, u32 source_id, ref part)`. `what` 0 is a
  source's metadata, in the `Sources` entry's encoding. `what` 1 is a run
  of `Segments` entries, in the `Segments` section's encoding. A stream's
  entries in a part are older than all of its entries in later parts or
  inline. A part is the body of a `Blobs` record (§R2.6), synced before
  the `Index` that names it, and never changed. Its `ref` carries the
  region's `seq`, as a blob's does.
- **Writer.** Before writing an `Index` that would exceed T = the lesser
  of a quarter of a region and 2 MiB (a writer constant, not a format
  field), the writer moves its oldest `Segments` entries into parts of up
  to 1 MiB, then source metadata, largest first. A part must fit half a
  region, so `AddSource` is refused only when one source's metadata
  exceeds that (4 MiB at 8 MiB regions).
- **Space.** A part is live while the newest durable `Index` names it.
  Entries of dropped segments are dead. A part with no live entries is
  left out of the next `Index`. Cleaning copies a live part like a blob,
  and the next `Index` names the copy. Only an `Index` names parts, so no
  new operation is needed. The victim is held until that `Index` is
  durable, as §R7.2 holds a failed `MoveBlobs`'s cold region.
- **Reader cost.** An open reads the `Index`, then each part it names,
  checking each by its `ref`: the same catalog bytes as now, plus one
  read per part. A one-source recording has about 30 parts at 14 days. A
  refresh keeps parts by `(seq, offset)`, since they never change, and
  reads only parts it has not seen. So it reads less than without parts,
  with the `Index` itself at most 2 MiB. A part whose region holds
  another `seq` is gone, and the refresh opens again, as for a blob.
- **Effect on the size results.**
  - One-source buffers at 15 minutes and 4 hours: none. Their `Index`
    (1.1 MB) is below T, so no part is ever written. `grid3.sh`'s buffer
    runs are byte for byte the same with parts on and off.
  - Linear recordings, run 14 days: at 8 MiB, 1.20 times live
    allocated at the end, the `Index` 15 to 20% of appends (17.9% on
    average), 564 MB an hour. At 16 MiB, 10 to 12% and 522 MB an hour.
    Without parts, the same files stop at 2.7 and 6.2 days.
  - Several-source buffers: their `Index` falls from k times 1.1 MB to
    at most 2 MiB, so round 2's several-source rows should improve.
    That is not measured: the model can move `Segments` entries into
    parts, but not metadata.

  The model's parts are an approximation. Their bytes are counted as
  appended, allocated and live, but not placed in a region: 2.3 MB a
  day, a region or two a week. That is right only for a recording that
  drops nothing, which is the only kind it was run on.
- **Effect on the plan.** About 2 weeks:
  - step 2: part liveness and the hold in `Regions.tla`, 0.5;
  - step 3: the `Parts` section in open, refresh, `verify` and the fuzz
    targets, 0.5;
  - step 4: moving entries into parts, 0.5;
  - step 5: cleaning copies parts, and the gate adds a 4-day linear
    replay at 8 MiB that stays writable, reopens and verifies, its
    `Index` never above 2 MiB, 0.5.

  The serial sum becomes about 15 weeks. (Round 4: 2.75 weeks with
  frozen entries and the hold, and about 16 weeks; "Round 4", Cost.)

*(b) A region size chosen from the expected recording, or one that
grows.*

- *Chosen at create.* No format change: `region_bytes` is already per
  file, up to 1 GiB. The cost is an API that takes an expected duration
  and source count, about 0.5 week. It only moves the limit. A 30-day
  one-source recording has a 70 MB `Index`, so it needs 256 MiB regions
  under §R2.1's half-region rule. An open then reads up to 256 MiB of
  log forward (§R4), and the `Index` share still rises with the
  recording's length. It does not cover a recording of unknown length,
  such as `rezolus record` run until stopped, or sources that arrive
  later. Buffers' size results are unchanged.
- *Growing.* Regions of several sizes in one file. That changes §R2's
  position arithmetic, reuse lowest position first, punching, and
  `Regions.tla`: about 3 weeks or more, and the `Index` share still
  rises. Ruled out.

*(c) An accepted limit with a clear error.* No format change. The writer
refuses, with `RecordTooLarge` naming the `Index`, a commit whose
`Index` would exceed half a region: before the cost above climbs. One
source stops at 1.5 days at 8 MiB and 3.3 days at 16 MiB, five sources
at 1.2 and 10 hours. `rezolus record` would have to start a new file
before then. No reader cost, no effect on the size results, about 0.2
week. This makes the region layout worse than today's for linear
recordings longer than a day and a half, and for files of several
hosts.

**Recommendation: (a'), `Index` parts.** It is the only candidate that
removes the limit for linear recordings and for sources added over
time. It leaves the settled buffer results as they are, and it costs
about 2 weeks. It becomes choice 11.

**Choices 1 and 2 in its light.**

- *Choice 1, one layout:* still recommended, **on condition that choice
  11 is (a')**. With parts, a region file has no duration limit, and the
  linear recording's 1.20 times live holds at 14 days. Without parts,
  one layout would make every linear recording stop between 1.5 and 3.3
  days at the default size, where today's layout has no limit. Then
  choice 1 (b), linear recordings as today, or (c) with recordings
  split across files, would have to be weighed again.
- *Choice 2, region size:* the default stays **8 MiB**. 16 MiB stays
  recommended for linear recordings, for cost rather than for a limit.
  At 14 days, with parts, the `Index` is 11% of appends against 18%, and
  a refresh reads 807 region headers against 1,629 (3.3 MB against
  6.7 MB of header reads, under choice 5). The advice "16 MiB for more
  than five sources" goes, with §R2.1's refusal of the sixth source.
  Without parts, linear recordings would need a size chosen from the
  expected length, (b) above, and multi-source files a size chosen from
  the source count.

**The draft's `Index` and the buffer results** (sensitivity, deciding
nothing). Round 2's model used 64 bytes a segment and no `Regions`
section. With the draft's 72 bytes and the section, 8 MiB at F = 1.2 is
49.9 MB at 15 minutes and 197.8 MB at 4 hours (round 2: 49.9 and 197.4).
Its worst margin over F ± 0.05 is 4.5 MB and 6.3 MB (round 2: 5.0 and
7.2). The other sizes were not run again. Plan step 5 measures the real
writer, which writes the draft's `Index`.

## Round 4: parts, frozen entries and the model's findings

### The owner's decisions (2026-12-18)

- **Choice 11:** `Index` parts named by reference, (a'). Choice 1, one
  layout for every file, stands with it.
- **Choices 2 and 3:** 8 MiB regions by default, 16 MiB for linear
  recordings, cleaning target F = 1.2.
- **Choice 5:** a refresh reads every region header. A hint record can
  come later as an optimisation.

The draft's §R3.1 writes parts in, and the sections that read, keep or
free them refer to it ("Changes in round 4" lists them).

### Frozen entries

Round 3's sketch left a gap that its fresh review found. A part never
changes, but FORMAT-v6 has operations that change or remove an entry a
part may hold:

- `DropSegments`, from retention, `delete_segment` or a compaction that
  replaces its inputs;
- `SegmentIndex`, which replaces a segment's caller index;
- `MoveBlobs`, which changes where a segment's blobs live;
- `PatchMetadata` and `SetIdentity`, for a source whose metadata is in a
  part. `SetLabels`, `SetOrigin`, `SetComplete`, `SetHeartbeatInterval`
  and `Beat` change fields that the draft never puts in a part.

Between two `Index` records the log holds the change, and an open applies
it. The gap was the next `Index`: if it names the part and says nothing
more, an open of that `Index` brings back a dropped segment or an old
`ref`.

Three ways to close it were weighed:

- *Rewrite the part at every change.* No new section, but a part is up
  to 1 MiB, and changes are frequent. In the 14-day linear run, cleaning
  moves almost every blob once (0.96 blob bytes copied per byte
  sealed), and a buffer drops entries all the time. Each change would
  cost a part.
- *A per-stream watermark, "dropped through `seq`".* Small, and enough for
  retention, which drops the oldest entries first, and parts hold the
  oldest. It does not cover compaction (inputs in the middle of a
  stream), `SegmentIndex` or `MoveBlobs`.
- *Mark the part's dead entries in the `Index`, and restate a replaced
  entry inline* (chosen). Each part's entry in the `Parts` section
  carries a bitmap of dead ordinals, empty until the first change; a
  replaced entry's current value goes inline in `Segments`, and moves
  into a new part like any inline entry when the `Index` reaches T. A
  part half dead is rewritten from its live entries, so dead bytes stay
  at about half of the part bytes in use at most, and bitmaps cost 1 bit
  per entry. A bitmap and not a list of ordinals: a list of 4-byte
  ordinals is larger once more than 1 entry in 32 is dead, and a list
  has no bound short of the part's size.

Metadata is a single map, so its part gets an overlay instead: keys set
since the part was written go into the inline `metadata` map, which
wins, and keys removed go into the part's `removed` list. `SetIdentity`
drops the part. A metadata part is rewritten when its overlay exceeds
half the part.

The reader merges the parts' live entries with the inline ones by `seq`,
and treats a segment stated twice as damage. That gives `verify` a check
that the writer's override is complete.

**Liveness and the hold.** A part is live while an `Index` in the base
head region's log names it, not only the newest `Index`. An open reads
the base region's first `Index` and its parts before it reaches a later
`Index` in the region. So a part that a cleaning's `Index` stops naming is
still read by every open until the writer has left the region. A cold
region that held parts is therefore freed only after the next region
change (§R7.1, §R7.4 step 5). At the recording's rate that is under a
minute at 8 MiB.

The §R7.2 hold now covers every region a failed record names outside its
own head region. Before, it covered only the cold region of a failed
`MoveBlobs`; now it also covers the cold regions of a failed `Index`'s
parts. A failed `Index` is a region change's own (the change is retried
at the same position), a cleaning's or a close's.

**What does not move.** `Documents`, `CallerRuns` and `ClockOffsets`
also grow with a recording. Nothing here measures how fast. They stay
inline, and §R3.1 leaves `what` codes for them.

### The model with edits and metadata parts

Two options were added to `regionmodel.rs` ("Options added in the fourth
round"). Unset, they change nothing: rounds 1 to 3's `grid.sh`,
`grid2.sh` and `grid3.sh` output reproduces byte for byte. The runs are
in [`grid4.sh`](2026-12-17-regions-in-one-file/grid4.sh), whose output
is [`model-results-4.txt`](2026-12-17-regions-in-one-file/model-results-4.txt).
These are byte counts by replay, with the draft's `Index` (72-byte
entries and the `Regions` section), 8 MiB of zeros ahead and the
stream-wide carry.

- `REGION_PART_EDITS` tracks which segments each part holds. A segment
  of a part that cleaning moves or retention drops sets its bit. A moved
  one is restated inline. A part half dead is rewritten, and one wholly
  dead is dropped.
- `REGION_META_PARTS` moves a source's metadata (708,269 bytes for the
  recording) into a part of its own when the `Index` still exceeds T
  after the segment entries.

**The 14-day linear recording.** The figures do not change. Cleaning
edited 866 entries of parts at 8 MiB and 4,190 at 16 MiB over 14 days,
out of about 450,000. No part was rewritten. At the end the file is 1.20
times live at both sizes. The `Index` is 17.9% of appends at 8 MiB on
average (round 3: 17.9%) and 11.1% at 16 MiB (11.1%). Appends are 564
and 522 MB an hour. Cleaning still moves about 0.96 bytes of blob per
byte sealed, so fewer than 1% of moves touch a part. That suggests a
blob is moved while its entry is still inline: T keeps about 18,000
entries inline, about 14 hours of the recording's segments. This is
inferred, not measured. Round 3's 14-day figure stands.

**Several-source 4-hour buffers.** The `Index`'s metadata is k times
the recording's, and the rows are one source's, as in round 2. Allocated
mean, MB:

| sources, size | parts | F 1.15 | F 1.2 | F 1.25 | round 2, no parts (F 1.15 / 1.2 / 1.25) |
| --- | --- | ---: | ---: | ---: | --- |
| 2, 8 MiB | none written (the `Index`, 1.83 MB, is below T) | 215.1 | 201.3 | 209.6 | 215.0 / 201.2 / 210.0 |
| 4, 8 MiB | 2 metadata parts | 217.5 | **202.7** | 211.1 | 237.5 / 232.0 / 210.3 |
| 8, 8 MiB | 6 metadata parts | 215.8 | **206.7** | 215.1 | does not fit 8 MiB |
| 4, 16 MiB | 2 metadata parts | 239.3 | 225.8 | 213.4 | 240.5 / 230.6 / 211.8 |
| 8, 16 MiB | 6 metadata parts | 240.1 | 227.0 | 215.4 | 249.6 / 249.7 / 245.4 |

The `Index` stays at 1.83 to 1.91 MB. At the decided setting, 8 MiB and
F = 1.2, files of 4 and 8 sources are within 212.6 MB, the one-source
4-hour limit of rule 2, by 9.9 and 5.9 MB. Without parts, 4 sources were
19.4 MB over it, and 8 sources did not fit. With F off by 0.05 they
still fail at F = 1.15, as 2 sources do, and 8 sources also fail at
F = 1.25 (215.1 MB against 212.6). The several-source knee is
unchanged by parts. C was not measured with several sources, so the
limit is a reference only.

**Several-source buffers with compaction.** No model run is needed for
the files above. In them no segment entry ever goes into a part: once
metadata has moved, the `Index` is below T, so retention and compaction
never edit a part. That changes when the live segment entries alone
approach T. At about 400 KB of `Index` per source (5,376 entries at
72 bytes, plus about 13 KB of other sections), that happens from about
6 sources with their own rows at 4 hours. Retention then drops the oldest
entries, which are the ones parts hold, so a part dies from its old end.
Under the owner's rule of round 5 such dead entries, a prefix of the
part by `last_ts`, do not count toward the half-dead rewrite, and the
part is left until it dies whole (§R3.1). Compaction sets bits in the
middle and adds a merged entry inline; those dead entries do count, and
a part half dead by them is rewritten, decided when an `Index` is
written. The
model cannot run that cheaply. Its several-source option scales the
metadata and not the rows, and it has no compaction. So plan step 5
gains a replay of a buffer with 8 sources' rows and compaction on,
reopened and verified, its `Index` at most T. Its allocated bytes are
reported, and part rewrites are counted.

### The model's five findings

The model checked the draft as it stood partway through round 2. So
the draft already answered one finding, partly answered another, and
answered three not at all. The model's switch for each is named.

| # | finding (model switch) | already answered? | change in round 4 |
| --- | --- | --- | --- |
| 1 | §R7.4, §R7.2: after a failed `MoveBlobs`, or any failed commit, the regions it names must be held until the next change's header that excludes it is synced; a later sync, or a kill before the writer leaves, can make the failed commit durable (`FixFailedHold`) | In part. Round 2 holds a failed `MoveBlobs`'s cold region until the new head's `Index` sync returns. That is later than the model's header sync, and it is needed: with a torn retried header, the left region is the newest head again. In the model's trace, a later cold region's header sync makes the failed commit durable; under the draft the writer leaves the region before its next commit, but the hold does not depend on that. Not answered: other failed records that name other regions | §R7.2 holds every region a failed record names outside its own head region: a `MoveBlobs`'s cold region, and the cold regions of a failed `Index`'s parts (new with parts). §R6.4 says so where a failed write leaves the region. The hold ends when the `Index` sync returns, as round 2 had it |
| 2 | §R8.2, choice 5: a refresh is sound only with a probe after every forward read: length, every header, length again with any added positions, every header again; open again if the passes differ, the own header changed, a later head excludes what the view holds, or a later head's `Index` checks or its header changed on a second read after the `Index` (`FixRefreshProbe`). Round 5: the model's first round kept no trace for the second pass, the length or the later head's header, and had none for the own header; a one-pass switch passed `reg_base`, `reg_clean` and `reg_faults_plain`. Its second round has traces for the first three, each needing a failed commit to survive the change, and still none for the own header. "The model requires two passes" overstated it; round 5's probe is one pass on tombstones | In part. Round 2 already reads every header after every forward read, which answers the model's (a) and (b). Not answered: a second pass, the length, the view's own header in the probe, and the later head's header read again after its `Index` | §R8.2 rewritten as steps 1 to 6. Choice 5's cost doubled and re-stated. Probing every N refreshes, with or without a probe when records were found, is shown unsound and not recommended (below) |
| 3 | §R5 steps 3 and 4: an error reads the headers again, restarts if they changed, and reports only under the two-attempt rule; step 3 must say what it does with no head region (`FixErrReread`) | No. Steps 3 and 4 reported `Corrupt` at once, and step 3 took a head region for granted | §R5 steps 3 to 5 fail the attempt rather than report; "Errors and the header vector" makes every such failure re-read the headers and restart, and reports only when two attempts on the same vector fail the same way. A vector with no head region fails the attempt at step 3 |
| 4 | §R8.3, §R5 step 4, §R8.2: a record that no longer checks, with nothing after it that checks, in a head region whose header did not change, is a failed commit's dropped pages, not damage; a blob read reports `Evicted`, an open restarts, and a refresh re-reads its tail after the probe (`FixDropGone`) | No | §R8.3: such a record, past every `prev_end` that names its region, gives `Evicted`. It costs one case: damage to an acknowledged last commit that nothing follows yet also reads as `Evicted`. §R5 step 4 restarts. §R8.2 step 5 re-reads the tail. A §R12 row was added |
| 5 | §R2.2, §R6.3: `prev_end` is the end of the last record whose sync returned, never past an owed marker no sync covered; §R6.4 step 1's marker rewrite is then unnecessary (`FixPrevEnd`) | Yes, by round 2's fix (§R2.4, §R2.5, §R6.2, §R6.3 step 2, §R6.4 step 1). The model read §R6.2 as writing the owed marker before a change. Since round 2 it does not, and §R6.4 step 1 writes nothing in the base. Checked against §R2.4: a non-newest head region's log ends exactly at `prev_end`, at a record whose sync returned. Such a record's pages cannot be dropped, so its region's log is never shorter than `prev_end` | §R2.2's `prev_end` comment now states the rule |

**Probing every N refreshes.** The model's worker asked whether the
passes could run only every N refreshes, plus whenever the forward read
found records. That is not sound. A refresh that skips the probe after
finding nothing reports no change, while the writer may have left the
region and committed in the next one. Its view is then the log of an
instant before the refresh began, which is the model's
`reg_asis_refresh_lag`. It also skips the tail re-read, so a failed
commit whose pages were dropped stays in the view. Skipping the probe
when records were found is round 1's B5. Under a weaker contract, "the
log at some instant since the last probe", the scheme would be sound,
but that contract is new to every reader of a live file. The owner's
rule is soundness first, so the draft keeps the probe on every refresh
(§R8.2).

**Choice 5's cost, re-stated** (round 4; round 5 halves it again, see
"Round 5"). There are two passes of one 4 KiB read
per region on every refresh:

| file | 8 MiB | 16 MiB |
| --- | ---: | ---: |
| 4-hour buffer | 50 reads | 28 |
| 24-hour recording | 242 | 120 |
| 14-day recording | 3,258 (13.3 MB) | 1,614 (6.6 MB) |

The length is also read twice, and so is the header of each later head
whose `Index` is read. A reader on the writer's host reads all of these
from the page cache. At one refresh a second, a 14-day recording at
8 MiB costs about 13 MB a second of header reads. That is one more
reason for 16 MiB in linear recordings, and the case a hint record would
serve.

### Cost

Round 3 put parts at 2 weeks, 0.5 each in steps 2 to 5. Frozen entries,
the hold of a failed `Index` and part liveness over the base's log add:

- step 2: part liveness over the base's log, the hold of a failed
  `Index`'s parts, and an invariant that an open never brings back a
  dropped or replaced entry. 0.75 week, up from 0.5;
- step 3: the merge of bitmaps and overlays, its `Corrupt` cases in
  `verify` and the fuzz targets. 0.75, up from 0.5. Separately, the
  model's findings 2 to 4 (the two-pass probe, the tail re-read, errors
  deferred to two attempts, dropped pages) add 0.25 to step 3;
- step 4: tracking which entries are frozen, writing bits and inline
  replacements, the rewrite rule. 0.75, up from 0.5;
- step 5: cleaning rewrites parts; the gate's 4-day linear replay, and
  now also the several-source compaction replay above. 0.5, unchanged.

Parts cost 2.75 weeks, and the serial sum is about 16 weeks (13 + 2.75
+ 0.25). The 14-day figure is unchanged (above).

## Round 5: ABA-proof headers

### The owner's decisions (2026-12-18)

- **Choice 5:** make the per-position region headers ABA-proof. Freeing
  a region overwrites its header block with a tombstone carrying a
  fresh, higher `seq`, and punches the rest, instead of punching the
  header block. To be model-checked with at least 4 positions before
  the cost of choice 5 is fixed.
- **A part's rewrite under retention: option (a).** Dead ordinals that
  form a prefix by `last_ts` are exempt: a part dying from its old end
  is left until it dies whole. The half-dead rewrite applies only to
  dead entries outside such a prefix.

### Why: the probe's ABA

Round 4's probe read every region header twice and opened again if the
two passes differed. Its premise was that two equal reads of a position
mean the position did not change between them. With freed header blocks
punched, that is false. The round-4 review's trace, with positions
D < B < A, and V, the view's head region, read in position order:

1. A commit X in V fails its sync. The writer leaves V for A: A's header
   names V, with `prev_end` before X, and its change completes. X
   survives: §R6.3 step 4 punches V from the block after `prev_end`, and
   X starts in `prev_end`'s block. (In the model this takes a failed
   tail punch; in a file it is routine.)
2. The refresh's forward read in V finds X. Pass 1 reads D (an older
   header) and B (zeros: free).
3. The writer changes head into B (header H3, naming A), then cleans,
   frees and punches A.
4. Pass 1 reads A (zeros) and V (unchanged).
5. Pass 2 reads D (unchanged). The writer changes head into D (H4,
   naming B), then frees and punches B.
6. Pass 2 reads B (zeros), A (zeros) and V (unchanged).

The passes are equal; the view's own header and the length did not
change; no header the passes read names V. Step 5's re-read finds X
still there, and the refresh presents X, which the completed change
into A excluded before the refresh began: the model's
`ViewsNoExcluded`, ring finding B5 again.

Each pass is defeated by one free: the writer moves into a position the
pass has already read and frees one it has not yet read. So one pass
falls to one free, and k passes to k frees; adding passes only narrows
the window. The model's round 2 said as much ("two passes narrow the
window rather than close it") and its three positions could not reach
the trace, which needs four. §R5 step 6's comparison of two header
vectors at an open rested on the same premise: a region freed, reused
and freed again between the two reads read as zeros at both.

**The same schedule on tombstones.** Freeing A in step 3 writes a
tombstone at A whose `seq` is above H3's and whose `head_seq` is H3's
`seq`. Pass 1's read of A in step 4 returns it, its `head_seq` is above
the view's, and the refresh opens again. Had the writer reused A for a
cold region before the read, the cold header's `head_seq` would show
the same; that is why every header carries `head_seq`, and not only
head headers: without it, a cold header at A says nothing about a head
change. No second pass is needed (below).

### Tombstones

The draft's §R2.7 specifies them. In short:

| aspect | rule |
| --- | --- |
| format | a `Region` record in the region's first block, as a header, with `role` 2 and no head-only fields; `seq`, a fresh `nonce`, `position`, `file_uuid`, `head_seq` |
| `seq` | the next of the file's one counter, shared with headers, so above every header and tombstone before it (§R8.3: one more than the highest in the vector or in the newest `Index`'s `high_seq`) |
| `head_seq` | in every header and tombstone: the highest head header `seq` the writer had written; a head header's own `seq` |
| readers | a tombstone is a free region, as a header that does not check is; its `(seq, nonce)` is a value in the header vector |
| freeing (§R7.3) | tombstones for every region freed in a batch, one full sync, then a punch of each region's rest; the header block stays allocated |
| a failed tombstone | its region is not punched; it is free to the writer, and its old header may read again once the dropped page is evicted, over its old use's bytes |
| reuse | the free region with the lowest position (a tombstone, a header that does not check, or growth); the new header overwrites the tombstone |
| region change (§R6.3, §R6.4) | unchanged, except that a header left at a first position by an `ENOSPC` retry is freed by tombstone once the retry completes, and a writer open frees by tombstone, after completing any change in progress |
| cleaning (§R7.4) | a victim is freed by tombstone when its live count reaches 0 |
| replication, shipping (§R10) | the publisher is unchanged; tombstones are not shipped; a restored position that no object fills reads as zeros, which is free |
| `verify` (§R9) | for every header and tombstone that checks: its position, `file_uuid`, a `role` of at most 2, and `head_seq` equal to its own `seq` for a head header and below it otherwise; no `seq` held twice with one nonce (round 6: one rule with §R9) |

**Can a position's visible value go backwards?** Yes. Round 5 named one
way, given here. Round 6 adds two more: a power loss that tears a
write, and a read that overlaps a write (draft §R2.7 and §R2.8, and
"Round 6"). The one way round 5 named is a header or tombstone write
whose sync fails, whose page the kernel drops and later evicts. The
read then returns the durable value again, which is lower. What makes
this harmless:

- the durable value only increases, since every write is higher and the
  block is never punched; and a read never returns less than it, since
  the page cache holds the block's last write or nothing;
- a header whose sync failed belongs to a change that never completes;
  the writer retries it at the same position, overwriting the dropped
  page, or after `ENOSPC` at another (§R6.3);
- a tombstone whose sync failed hides only a free region, freed after a
  head change whose header was synced, and its region is not punched,
  so a view still holding its items reads them intact.

The probe's guarantee is stated against synced headers (draft §R8.2):
a refresh never presents a commit excluded, nor a view older than the
newest head, by a change whose header was synced before the probe
began. That holds with dropped pages. The stronger claim, that the view
is the log at the instant of the probe's length read, holds when no
header or tombstone page is dropped; with one dropped and evicted, the
refresh can present a commit that a retried change excludes once it
completes, which the draft already accepts for a probe that runs before
the excluding header is synced. A power loss can tear a header write;
no view outlives one, since the page cache it read from is gone.

### One pass, and `TailSure`

On monotone headers, one pass is enough (draft §R8.2, "Why one pass is
enough"): if a head header above the view's was synced before the probe,
its position returns it or a later value, and every later value carries
`head_seq` at least as high. The probe is the length, one header read
per position, the `Index` of a change in progress the view already
knows, and the tail re-read. Round 4's second pass, second length read,
re-read of a later head's header and own-header check go: the first
three were needed only because a pass could not trust what it read, and
the last is implied (a region is freed only after a later head change,
and its tombstone carries that head's `seq`). This is an argument, not a
model result; "For the model" below asks for the check.

The model's round 2 offered `TailSure` as another way to one pass. The
answer to whether tombstones and `TailSure` combine:

- **Tombstones alone:** one pass and the tail re-read. Cost: a layout
  change (`role` 2, `head_seq`), one 4 KiB write, one allocated block and
  a share of a batched full sync per freed region.
- **`TailSure` alone:** answers exclusion, but not a view left behind:
  the writer, already in a later region before the refresh began, moves
  into a position the pass has read and frees the one it has not, so a
  refresh reports nothing new after the writer moved on. Round 5 said
  this took four positions, by hand. The model's round 3 found it at
  three positions and four header writes (`reg_lag_tailsure` fails
  `ViewsSound`); its round 2 passed with three header writes. Cost: no
  layout change, but a write into a region the writer left after a
  failure, which §R6.4 otherwise forbids, overwriting the frames of
  `prev_end`'s block in place, and a writer that stops if that write
  fails.
- **Both:** the same one pass and tail re-read as tombstones alone;
  `TailSure` adds no soundness, only its costs. Not adopted.

### Choice 5's cost, re-stated

One pass of one 4 KiB read per region on every refresh, and one length
read:

| file | 8 MiB | 16 MiB |
| --- | ---: | ---: |
| 4-hour buffer | 25 reads | 14 |
| 24-hour recording | 121 | 60 |
| 14-day recording | 1,629 (6.7 MB) | 807 (3.3 MB) |

Half of round 4's figures, and round 2's estimate again. The counts are
the most regions in use at once, which lowest-first reuse makes the
file's length in regions (§R7.3); a refresh reads free positions below
it too. The writer pays a tombstone per freed region. Free regions keep
one 4 KiB block each allocated: at most one block per position the file
holds, 100 KiB for the 4-hour buffer at 8 MiB (25 positions), against
its 7.2 MB worst margin. The model does not count them; step 5's
replay, which measures allocated bytes, does.

### The part rewrite under retention

Round 4's rule rewrote a part once half its entries were dead. Under
retention, which drops a stream's oldest entries and so a part's oldest,
every part would be rewritten once half-way through its retention,
copying its younger half for nothing: the next retention steps kill
those entries anyway. Under the owner's (a), dead entries that form a
prefix of the part by `last_ts` do not count, and such a part is left
until it dies whole. The bitmap bound holds by part count: each named
part with a dead entry costs at most `ceil(entries / 8)` bytes of
bitmap. Dead bytes outside prefixes are still at most about half of the
part bytes in use. The draft's §R3.1 decides at each `Index`, and
`regionmodel` now does too (`settle_parts`, called before an `Index` is
written; round 4's model decided at each edit). Its grid4 results, re-run in
round 5b, are the same as round 4's. That shows nothing about the
exemption, since no `grid4.sh` run rewrites or drops a part. Round 6's
`grid5.sh` does ("Round 6").

### For the model

What the TLA+ model must add to check the tombstone design, for its
next round:

1. **Four positions or more,** with enough header writes (at least six)
   for the writer to change head twice and free a region during one
   probe, and a commit that survives the change in the left region (a
   failed tail punch, or a partial punch of `prev_end`'s block).
2. **Tombstones on free:** the header block written with a fresh `seq`
   and `head_seq`, never punched; the rest punched only after the
   tombstone's sync; a failed tombstone sync leaves the region unpunched.
3. **`PageDrop` of an unsynced header or tombstone write:** dropped on a
   failed sync, visible until evicted, then the durable value again.
4. **The round-5 probe:** one pass, one length read before it, the
   `head_seq` condition, the in-progress `Index` check, the tail
   re-read; check `ViewsSound` and `ViewsNoExcluded`. With `PageDrop`
   on headers, report which of the two holds.
5. **Regression under the old rule:** the hand trace above with punched
   header blocks, expected to fail `ViewsNoExcluded` with one pass and
   with two.
6. **§R5 step 6** on tombstones: two equal vectors at an open, with the
   writer freeing and reusing during it.
7. **Mutations:** tombstones without `head_seq` (a freed head's position
   reused by a cold region hides the move: expected `ViewsSound`); the
   rest punched before the tombstone's sync, with tombstone `PageDrop`
   (expected `NoCorrupt` on a blob read); the next `seq` ignoring
   tombstones; a second length read dropped is the design, so
   `reg_probe_nolen2`'s pattern becomes a passing regression.
8. **`TailSure` without tombstones at four positions,** to confirm or
   refute "a view left behind" above.
9. **An open that finds a change in progress,** and refreshes while it
   stays in progress, then completes (the in-progress `Index` check).
10. The model's own list for parts (its round 2, "Index parts").

`ENOSPC`'s retry at another position cannot be modelled (the model has
no full volume); the argument above covers it.

Added in round 6 ("Round 6"):

11. **Mixed reads.** A header-block read that overlaps a write of the
    block returns a mix that does not check (or, rarely, one that
    does). Model it as a read action that, during a write of the block,
    may return a value distinct from both, and carry the draft's rules:
    the vector records such a block by its bytes, so a mix equals only
    the same mix; the probe reads again up to three times and then
    opens again; the open compares by bytes. Check the round-6 trace
    (D < B < A, V) under round 5's rules (expected to fail
    `ViewsNoExcluded`) and under round 6's (expected to pass). Run a
    mutation that reads again only where the vector held a header that
    checks, with A a growth position when the vector is read (expected
    to fail). Also check §R5 step 6 with a mix read at both of its
    reads.
12. **A `seq` issued again.** `PageDrop` of a head header, then the
    writer killed, then the next writer's open, which issues the same
    `seq` with a new nonce at another position. Check the round-6 path
    under round 5's step 4 (expected to fail `ViewsSound`) and under
    round 6's (expected to pass). Also check a variant in which a cold
    header or tombstone written after the dropped head outlives it, the
    case behind round 6's definition of `h`, and a mutation that takes
    `h` as the highest `head_seq` in the vector.

Added in round 7, for the model's round 4 ("Changes in round 7"). Items
1 to 10 are answered by the model's round 3; 11 and 12 are open and
folded into 13 and 14.

13. **§R2.8's non-atomic reads.** A header read during a write of the
    block may return a torn or mixed block (old bytes, new bytes, or a
    value distinct from both that does not check). Carry the
    byte-comparison re-read of §R8.2 step 3 (up to three reads, then
    open again) and §R5 step 6's comparison by bytes. Check the round-6
    trace (D < B < A, V) and a mix read at both of step 6's reads.
    Mutation: read again only where the vector held a header that
    checks, with A a growth position when the vector is read (expected
    to fail `ViewsNoExcluded`).
14. **§R8.2 step 4's second bullet, both halves.** (a) The gone-check at
    the view's head position (the model has only the in-progress half,
    as `FixIPHdr`). (b) A header or tombstone with `seq` `v` or `h` and
    another nonce. Check them with a reissued `seq` (item 12's path),
    and report whether any config needs (a) at the head position.
15. **Round 7's re-read in its wording:** the in-progress header's
    `Index` read, then its position's header read again after it, as two
    reader steps the writer can interleave with; a read of the header
    that does not check opens again. Expected to pass `reg_tomb_crash`
    and R1's live variant. Mutation: the header read before the `Index`
    (expected to fail as `reg_tomb_asis_iphdr` does).
16. **The bound** (round 6's minor finding 1). A head header's sync
    fails, a later cold header or tombstone with its `head_seq` becomes
    durable, the head's page is evicted, and the writer stops (or is
    killed and reopened). Without the bound, a liveness check like
    `reg_live`'s should fail (every refresh reopens); with it, `ViewsSound` and
    `ViewsCurrent` should still hold, including when the bound's value
    is itself a dropped page evicted during a probe and a later writer
    reissues `seq`s at or below `b`. Mutation: the bound applied without
    its position check (expected to fail `ViewsCurrent`).

Added in round 8, for the model's round 5 ("Changes in round 8"). Items
13 to 15 are answered by the model's round 4, and the bound in item 16
passes where it applies; its mutation has not been run, so item 16
stays. (Round 9 corrects this: the model's round 5 withdrew "passes
where it applies", shows the bound deciding refreshes in `reg_r6_hsb`,
and ran the mutation, `reg_r6_hsb_nopos`, which fails `ViewsCurrent` in
a 44-state trace. Item 16 is answered.)

17. **Round 8's retry and the writer open's completion.** A live writer
    whose header's sync returned and whose `Index` write or sync failed
    writes the same `Index` again and syncs, and does not write the
    header block; one whose header's write or sync failed writes a new
    header at the same position with the next `seq` and a fresh nonce.
    A writer open that finds a change in progress writes its header at
    another position (the lowest free, or growth), with the in-progress
    header's `prev_*`, and frees the in-progress position after the
    change completes; it takes no region whose header checks before
    then. Check `reg_r6_retry_asis`'s bounds, `reg_r6_hsb`'s (`ShapeHSB`,
    with its own six header writes and with the four the reviewer's
    scratch run used), and `reg_hold_open`'s (a failed `MoveBlobs`, a
    kill, a writer open, a power loss), with `FixRetrySame` off and this
    rule on, with `MixedRead`, `SyncFail` and `PageDrop`, and a kill and
    a writer open. Expected: `ViewsNoExcluded` and `ViewsCurrent` hold;
    `ViewsSound` may fail only on a retry over a header whose sync
    failed, by the view a dropped and evicted page gives. (Refuted by the
    model's round 5: `reg_r6_retry_r8` fails `ViewsNoExcluded` in a
    30-state trace, through a header whose own sync failed and which a
    later tombstone sync made durable. With the moved retry,
    `reg_r6_retry` passes every invariant; see "Changes in round 9".)
    Mutation: the
    retry writes the same header bytes again from memory, as a separate
    step after the check, so an eviction can fall between (expected to
    fail `ViewsCurrent`, as the model's reviewer found at depth 41).
    Mutation: the writer open syncs and, if the header reads the same,
    completes from the `Index`, with the header's page dropped (expected
    to fail: acknowledged commits lost once the page is evicted).
    Mutation: the writer open takes the lowest region its catalog does
    not name, a held cold region included, on `reg_hold_open`'s bounds
    (expected to fail `NoCorrupt` or `WriterReopens`).

Added in round 9, for the model's round 6 ("Changes in round 9"). Item
16 is answered by the model's round 5 (`reg_r6_hsb_nopos` fails, and the
bound decides refreshes in `reg_r6_hsb`). Of item 17: the retry from
memory fails (`reg_r6_hsb_mem`); the open that syncs and reads back
fails `PunchSafe` (`reg_r6_orb_drop`); round 8's live retry fails
(`reg_r6_retry_r8`), and the moved retry, `RetryMove`, which round 9
adopts, passes (`reg_r6_retry`). The third mutation, a writer open
taking a held cold region, is not modelled, and stays. Two of round 5's
runs show less than their invariants suggest: `reg_r6_hold_open` and
`reg_r6_hold_open_r8` have no readers, so they check the writer's side
only; and at three positions the moved retry never moves twice.

18. **A second move.** The moved retry at four positions or more
    (`NP` ≥ 4), with `SyncFail` and `PageDrop` and enough header writes
    for a change to fail its header twice, so that the retry moves from
    a held position to another and the writer holds two. Readers on.
    Expected: every invariant holds, `ViewsSound` included. Mutation:
    the second retry takes the first held position while its header
    checks, durable by a later sync (expected to fail `ViewsNoExcluded`,
    by `reg_r6_retry_r8`'s path). Experiment, not a mutation: the second
    retry may take the first held position once its block reads a
    tombstone or does not check, after its page was dropped and evicted
    (expected to pass, since that header cannot become durable once its
    page is gone; if it passes, excluding held positions by memory is a
    simplification, not a need).
19. **The cap on held positions.** The writer stops once the positions
    left and held together exceed the limit (in the model, a small
    constant), leaving its held headers; then a writer open completes
    the change at another position and frees them. Expected: `NoCorrupt`,
    `WriterReopens` and `PunchSafe` hold, and the held positions are
    tombstoned once the change completes. Mutation: a held position
    freed before the change completes (expected to fail `ViewsNoExcluded`
    or `NoCorrupt`, by `reg_r6_retry_r8`'s path).
20. **A reissue at a third position,** for gone-check (b). A reissue
    config with three positions or more, where a moved retry or a
    writer open's completion lands at a position other than the dropped
    header's, and the next writer open issues that header's `seq` again
    there. Report whether gone-check (b) decides a refresh: with (b)
    off and (a) and round 7's re-read on, expected to fail `ViewsSound`
    if (b) is needed.

## Round 6: mixed reads and a `seq` issued again

No owner decision was needed this round. The draft's §R2.8 and §R8.2
carry the rules and their arguments; this section keeps the traces and
the new model runs.

### A read that overlaps the write it reads

Round 5's second fact was: "a read returns the durable value or a
higher one". It assumed that a read of a header block is atomic against
a write of it. Here is how each filesystem behaves:

- **XFS:** a buffered read holds the inode's I/O lock shared, and a
  buffered write holds it exclusive, so the read is atomic.
- **ext4:** a buffered read takes no lock against a buffered write of
  the same page, so a 4 KiB read can return a mix of old and new bytes.
- **APFS:** not documented; it is treated as ext4.

The review's trace, on round-5 rules, uses positions D < B < A, plus V,
the view's head region:

1. A commit X in V fails its sync and survives. H2 at A names V, is
   synced, and its change completes before the probe.
2. The probe reads D, then B, which is free.
3. The writer writes H3 at B, cleans A, and writes A's tombstone while
   the probe reads A. The read is mixed and does not check.
4. The probe reads V, which is unchanged.

No value read has `head_seq` above `h`, so the refresh presents X. A
change synced before the probe began excluded X, so this breaks
`ViewsNoExcluded`, the claim §R8.2 makes.

**The answer.** The draft no longer assumes read atomicity.

- In a live file, every write to a header block is a whole header or
  tombstone that checks. A block that does not check is therefore
  either bytes the view's vector already recorded (zeros at growth, or
  a block torn by a power loss before the view existed) or a mixed
  read.
- The vector now records such a block by its bytes.
- The probe reads again any block that does not check and differs from
  the recorded bytes, up to three times, and otherwise opens again.

In the trace, the read of A differs from whatever the vector held
there, so the probe reads A again. The tombstone carries H3's `seq` as
`head_seq`, and the refresh opens again.

The review suggested reading again only where the vector held a header
that checks. That misses the trace when A was a growth position, or
held a torn header, when the vector was read, with H2 written since.
Comparing bytes covers that case too.

§R5 step 6 compared two mixed reads as equal. It now compares by bytes.
Two equal mixes at one position were read during one write, and while
a write is in progress the single writer thread writes nothing else,
so the file held still between them.

### A `seq` issued again

The review's path, with no power loss:

1. Header H(s) at P fails its sync; its page is dropped but still
   visible.
2. A reader opens and finds a change in progress, so `h` = s.
3. The writer dies, and the page is evicted.
4. The next writer issues `s` again, with a new nonce, at another
   position L.
5. That writer completes the change and commits.

No value has `head_seq` above `h`. Round 5 looked for the completed
change only through "the header whose `seq` is h", at P, which never
reopens. So the view stays stale, which breaks `ViewsSound`.

The view now records the in-progress header's position and nonce. It
opens again when the probe's value at that position, or at the view's
head position, is not the recorded header, or when the probe finds `v`
or `h` with another nonce. A later writer issues a head `seq` at or
below `h` only if its open did not see that header. The header was
then evicted before the issue, and a probe that began after the issued
head was synced reads its position after the eviction.

While answering this, a second form of the same hazard turned up.
Round 5 defined `h` as the highest `head_seq` in the vector, and said
that equals `v` or the in-progress header's `seq`. It does not when a
cold header or tombstone written after a head header outlives it: the
head's page is dropped and evicted, and the later write is not. The
higher `h` then comes from a head that never became durable, and a
later writer can issue head `seq`s at or below it that no probe value
shows. `h` is now `v` or the in-progress header's `seq`. The cost is
that a value with a higher `head_seq` opens the view again at each
refresh until the writer's next head. That is the writer's retried
change, or the change a writer open makes at once after an unclean
end. The case needs a failed header sync, and it is listed for the
model (item 12).

The third fact of "Why one pass" is restated for head headers whose
sync returned. A later writer's open, which holds the lock and so reads
no mix, sees such a head's position at its value or later. Round 5
stated it for every head header, which a reissued `seq` contradicts.

### Part rewrites that fire (`grid5.sh`)

`grid4.sh` never rewrites or drops a part. Its one-source buffers stay
below the 2 MiB cap and form no part, and its linear recordings drop
nothing. A buffer of a day or more holds enough segments for parts
(14,563 entries each), so retention kills them from their old end, and
cleaning's moves edit them in the middle.

`grid5.sh` runs one-source buffers of 1 and 3 days. They run for twice
the window and are measured over the second half, at 8 and 16 MiB and
F = 1.2, with parts and edits on. Each runs with the draft's exemption
(`noprefix=0`) and with round 4's rule (`REGION_PART_NOPREFIX=1`, a new
model option). The output is
[`model-results-5.txt`](2026-12-17-regions-in-one-file/model-results-5.txt).

| buffer | S | rule | part edits | rewrites | deaths | `Index` MB/h | largest file |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 1 day | 8 MiB | exempt | 32,335 | 0 | 2 | 102.4 | 1,031.8 MB |
| 1 day | 8 MiB | round 4 | 17,737 | 2 | 0 | 112.3 | 1,031.8 MB |
| 1 day | 16 MiB | exempt | 32,394 | 0 | 2 | 59.2 | 1,040.2 MB |
| 1 day | 16 MiB | round 4 | 17,892 | 2 | 0 | 62.5 | 1,040.2 MB |
| 3 days | 8 MiB | exempt | 97,584 | 0 | 6 | 103.0 | 2,994.7 MB |
| 3 days | 8 MiB | round 4 | 60,805 | 8 | 0 | 112.2 | 2,986.3 MB |
| 3 days | 16 MiB | exempt | 98,099 | 0 | 6 | 59.5 | 2,986.3 MB |
| 3 days | 16 MiB | round 4 | 72,524 | 9 | 0 | 62.7 | 2,986.3 MB |

What this shows:

- **Under round 4's rule, retention rewrites every part.** Each part is
  rewritten once it is half dead, and none dies whole. The `Index` bytes
  appended per hour rise by 9.8% (1 day) and 8.9% (3 days) at 8 MiB,
  and by 5.7% and 5.4% at 16 MiB.
- **Under the exemption, no part is rewritten.** Every part dies whole,
  though cleaning's moves do mark entries dead outside the prefix. Those
  never reach half a part here.
- **Part edits are fewer under round 4's rule.** A rewritten part's live
  entries go back inline. The model freezes them again only while the
  `Index` is over the cap with a part's worth of unfrozen entries, so
  for a while their drops are not part edits.
- **The largest file is the same in three runs and one 8 MiB region
  larger with the exemption in the fourth** (3 days, 8 MiB). The
  exemption holds a part's dead prefix until the part dies whole, at
  most about 1 MB per part. The largest allocated bytes are equal or
  lower with the exemption: 2,866.8 MB against 2,867.9 MB (3 days,
  8 MiB) and 2,871.2 MB against 2,874.6 MB (3 days, 16 MiB). The model
  stops counting a rewritten or dropped part's bytes at once, where the
  draft holds them until the next region change.

What this does not show: compaction, and buffers of several sources'
rows, for which plan step 5's replay stays the test.

## The design, in one page

(Since 2026-12-29 a region that an `Index` in the base's log names is
not freed at once, even with nothing live: see "2026-12-29: an `Index`
in the base's log keeps the regions it names" below. The text here is
as it was.)

The format text is [FORMAT-v6-regions.md](../FORMAT-v6-regions.md), a
draft of the sections of FORMAT-v6 that change. In short:

- **Layout.** The magic and the header record fill the file's first 4 KiB
  block. After it come regions of `region_bytes` each (8 MiB by default,
  16 MiB recommended for linear recordings, fixed at create, stored in
  the header). Every 0.9.0 file sets bit 0 of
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
  nothing is rebased. A region with nothing live is freed: a tombstone
  with a fresh `seq` over its header block, then the rest punched; a
  closed region at most half live is cleaned (its live rows
  restated in the head by `CarryRows`, its live blobs copied to a cold
  region in `last_ts` order) while the regions in use exceed 1.2 times
  the live bytes. A freed region is reused, lowest position first. The
  file's length never shrinks.
- **`Index` parts.** An `Index` stays at most 2 MiB (a quarter of a region
  at 8 MiB). Older segment entries and large source metadata go into
  immutable parts in cold regions, named from the `Index`. A part's entry
  that is dropped or replaced later is marked dead in the `Index`, and a
  replaced one is restated inline. So a recording has no length limit,
  and a buffer of several sources keeps a small `Index`.
- **Readers** read every region header at open (one small read per
  region), take the head region with the highest `seq` whose `Index`
  checks, and read forward inside it. A blob read checks the region
  header after the blob. A refresh checks its own region's header, reads
  forward, then reads every region header once to see whether the writer
  moved (a header only ever increases, so one read of each position
  shows a head change, through `head_seq`, even after its region was
  freed), and reads its new records again before presenting them.

## Owner's choices

Each with a recommendation. The FORMAT draft marks the same choices where
they bear on the text. The owner decided choices 1, 2, 3, 5 and 11 on
2026-12-18, each as recommended, and after round 4's review made choice
5 ABA-proof (tombstones) and decided choice 12, and on 2026-12-22
decided choice 13; the others are still open.

| # | choice | options | recommendation |
| --- | --- | --- | --- |
| 1 | one layout for every file, or regions for rolling buffers only (round 3: conditional) | (a) one layout; (b) regions for buffers, linear recordings as today (C) | **Decided 2026-12-18: (a)**, with choice 11's (a'). The recommendation was **(a)**, below, **if choice 11 is (a')**. Without `Index` parts, a region file stops being writable when its `Index` fills a region (about 3 days for one source at 8 MiB), which today's layout does not; then (b) has to be weighed again ("Round 3") |
| 2 | region size (round 2: revised) | (a) fixed by the format; (b) per file, in the header, 4 MiB to 1 GiB | **Decided 2026-12-18: (b), 8 MiB by default, 16 MiB for linear recordings.** The recommendation was **(b)**, default **8 MiB**, and 16 MiB for linear recordings: with choice 11's parts this is for cost, not a limit (at 14 days the `Index` is 11% of appends against 18%, and a refresh reads 807 headers against 1,629). Round 2 also advised 16 MiB for files of more than five sources; with parts that advice goes, since metadata moves into parts (round 3). 8 MiB at F = 1.2 has the largest worst margin over F ± 0.05 on the grid as committed (5.0 MB at 15 minutes, 7.2 MB at 4 hours). 6 MiB at F = 1.15 leads by 0.6 MB once F = 1.1 is added, which happened after results were seen. 16 MiB, round 1's pick, passes rule 2 by 2.6 and 3.1 MB with the zeros counted, and fails at F = 1.3. 4 MiB cannot hold the 24-hour recording with the draft's `Index`: it stops at 23.2 hours (round 3 corrects round 2's reason). A linear recording at 8 MiB appends 10% more than at 16 MiB (its region-start `Index`), and has twice the headers for a refresh to read, at about the same allocation |
| 3 | cleaning target F (round 2: revised) | 1.1 to 1.5 swept; 1.5 is NO-GO by rule 1 | **Decided 2026-12-18: 1.2.** The recommendation was **1.2**, a writer constant, not a format field: the committed rule's pick at 8 MiB. Round 1's 1.25 gives 205.4 MB at 4 hours at 8 MiB (a 7.2 MB margin) and fails at 1.3. Files of four sources do better at 1.25, so the constant may later depend on the `Index`'s share of a region |
| 4 | free regions punched | (a) punched at once; (b) kept allocated for reuse | **(a)**: the gate passes only with (a); on `ENOSPC` the writer stops punching (§R7.6 of the draft). Round 5: all but the header block, which holds a tombstone (choice 5), so a free region keeps 4 KiB allocated |
| 5 | how a refresh learns that the writer left its region (round 2: revised; round 5: on ABA-proof headers) | (a) read every region header on every refresh, after the forward read; (b) a hint record at the end of the old head region; (c) a hint rewritten in a block of its own | **Decided 2026-12-18: every header, on ABA-proof headers (tombstones).** Freeing a region writes a tombstone with a fresh, higher `seq` over its header block and punches the rest, so a position's header only increases, and every header carries `head_seq` (draft §R2.7). The probe is one pass (draft §R8.2), argued; the model's round 3 supports it under atomic header reads, with round 7's re-read of a change in progress after its `Index`, and its round 4 checks round 6's and 7's rules: 25 reads at 4 hours at 8 MiB and 1,629 (6.7 MB) for a 14-day recording at 8 MiB. Round 4 had two passes, which the round-4 review showed defeated by the writer freeing a region during each pass ("Round 5"); the model's traces support round 4's extra conditions only under punched headers, with a failed commit that survives the change. A hint record ((b) or (c)) can come later as an optimisation. Probing every N refreshes is not sound ("Round 4"). The recommendation was **(a)**, the only option that answers ring finding B5. Round 1's version, reading the headers only when a refresh found nothing new, left B5 open: a commit whose sync failed, still in the page cache, was presented after the writer had excluded it. (b) is not written when the writer leaves after a failed sync, which is the B5 case. (c) is a layout change, with a block rewritten in place, and would have to be decided before 0.9.0. Cost: one 4 KiB read per region per refresh. That is 25 at 4 hours at 8 MiB (14 at 16 MiB), and 121 for the 24-hour recording at 8 MiB (60 at 16 MiB). This cost is one reason for 16 MiB in linear recordings |
| 6 | a row carried again and again | (a) no bound (as C); (b) the `Writer` seals a stream whose live rows have been carried twice | **(b)**: bounds a row's rewrites at 2 for `Writer`; `ArchiveMut` has no encoder, and stays unbounded, as in C |
| 7 | files from 0.9.0-alpha.1 to alpha.3 (C layout) | (a) refused with `UnsupportedFeature`, naming the prerelease layout; (b) converted on open, keeping today's C reader as a copy-forward source, as v5 is | **(a)**: the alphas were never on crates.io as current releases (alpha.1 and alpha.2 were published and are yanked; alpha.3 is a tag only), hindsight makes a new buffer at every start, and (b) keeps the whole C open path, §4.2 and its residual cases, in the tree for one release |
| 8 | §14.6 | amend as in the draft's §R11 | **amend**: bit 0 is defined, and a 0.9.0 reader refuses a file with bit 0 clear |
| 9 | order of the formal model and the code | (a) TLA+ region model before the writer's region change and the reader's open; (b) after | **(a)**: every protocol finding on the ring draft came from reading the protocol, not from code; the C protocol's model found eight findings after the code existed |
| 10 | documents | (a) kept forever, carried by cleaning (`CarryDocument`); (b) refused in a region file | **(a)**: linear recordings, which use documents for annotations, are region files under choice 1 (a) |
| 11 | the long-recording `Index` limit (round 3, new) | (a) an `Index` split into records, or a delta `Index`; (a') `Index` parts in cold regions, named by reference; (b) a region size chosen from the expected recording, or one that grows; (c) an accepted limit with a clear error | **Decided 2026-12-18: (a')**, written into the draft as §R3.1 with frozen entries stated by a `dead` bitmap and inline restatement ("Round 4"); about 2.75 weeks, so 16 weeks serial with round 4's other changes. The recommendation was **(a')**: the only option that removes the limit for linear recordings (about 3 days at 8 MiB for one source, 10 hours for five) and for sources added over time. Buffer results unchanged (no part below 2 MiB of `Index`). About 2 weeks, so 15 weeks serial. (a) does not remove the limit; (b) only moves it; (c) makes linear recordings worse than today's layout. See "Round 3" |
| 12 | a part's rewrite under retention (round 5, new) | (a) dead entries that form a prefix of the part by `last_ts` do not count toward the half-dead rewrite; (b) round 4's rule, every dead entry counts | **Decided 2026-12-18: (a)** (draft §R3.1). Under (b), retention, which kills a part from its old end, rewrites every part once it is half dead, copying entries that retention kills next. Under (a) such a part is left until it dies whole; dead bytes outside prefixes stay at about half of the part bytes, and bitmaps are bounded by the number of parts |
| 13 | where a region change is retried after its header's write or sync fails (round 9, new) | (a) at the same position, with the next `seq` (round 8); (b) at another position, holding the first until the change completes | **Decided 2026-12-22: (b)** (draft §R6.3). A header whose own sync failed can reach the disk through a later sync or cache flush, so (a) can write over a durable header, and a reader that reads the block mid-write can be shown a commit that header excludes (the model's `reg_r6_retry_r8`). Under (b) no header is written over one of its own change, and the "dropped page" exception for header writes goes. The cost: a region held per failed header attempt until the change completes, counted toward the writer's limit on regions left after failures ("Changes in round 9") |

### Choice 1: one layout, or regions for rolling buffers only

**One layout.** Every file is a region file: hindsight's buffers,
`rezolus record`'s recordings, conversions from v5, snapshots and copies.

- Code: the C space machinery goes: `space.rs` (punch accounting, carry
  trigger), the zeros-after-the-log rules in `writer.rs`, the rebase
  (`Superseded`, `generation` following, `<path>.dendro-rebase`), the
  length rules of §4.2 step 6 and §12.1. The open, refresh and blob read
  are rewritten once for regions. About 119 functions in `src/archive`,
  68 of them unit tests, have punch, rebase, zeros, carry, length,
  superseded, generation or `release_past` in their names, and so do 43
  test functions in `tests/`. Most are deleted rather than ported.
- Spec: FORMAT-v6 §2.4, §4.2, §4.3, §7 (the failed-sync rewrite inside a
  handle), §8.1 (truncation), §9, §10 whole, §11, §12.1, §12.3 to §12.5
  and §14.6 are replaced by the draft. §2.1 (the `ref`), §2.2 (the seed of
  `meta_crc`), §2.3 (two kinds, one header field) and §4.1 (the `Regions`
  section) change in part. §1, §3, §4.4, §5, §6, §8.2 to §8.4 and §13
  stay.
- Tests: about 50 integration tests in `tests/` assume punching, the carry
  or the rebase (the TLA+ and simulation inventory below); they are
  deleted or rewritten for regions. One verification stack, not two.
- Linear recordings: the 24-hour file ends at 1.20 times its live bytes
  allocated at 8 MiB and 1.18 times at 16 MiB (its length 1.25 and 1.26
  times; round 1 said 1.24 and 1.32 times), against C's apparent 22
  times. Longer recordings need choice 11's `Index` parts:
  without them, a one-source recording can no longer be written after
  about 3 days at 8 MiB and about 6.5 days at 16 MiB ("Round 3"). With
  them, 14 days at 8 MiB end at 1.20 times. No rebase at close is
  needed for any size, which removes the open question of a finished
  recording over 256 MiB live. Upload by region (below).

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

(Since 2026-12-29 a region that an `Index` in the base's log names is
not freed at once, even with nothing live: see "2026-12-29: an `Index`
in the base's log keeps the regions it names" below. The text here is
as it was.)

The rule is the gate's, at F = 1.2 (draft §R7.4, choice 3):

- A closed region (head or cold) with no live item is freed at once.
- While the bytes of regions in use exceed F times the live bytes, the
  writer cleans one closed region: the one with the fewest live bytes,
  oldest on a tie, and only if at most half its bytes are live. If none
  qualifies, it waits for retention to kill more.
- Cleaning a victim: its live WAL rows are restated in the head by
  `CarryRows`, together with every live row of the same streams at or
  below the newest of them, wherever those rows are. Under FORMAT-v6 §3.2,
  which is unchanged, a carry supersedes every earlier row of its stream
  at or below `through_ts` (`catalog.rs`, the `retain` in `CarryRows`'s
  apply). So a carry that restated only the victim's rows would drop the
  stream's older live rows in other regions. A later carry of those rows
  would then be refused, because its `through_ts` is below the previous
  carry's. Round 1 had this wrong in the draft and in the model. In
  round 2's sweep the extra rows cost nothing for one-source files, and
  29 MB an hour for an 8-source file; its live segment blobs (data and caller index) are copied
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
  are 33.7 MB of 529.9 MB an hour at 4 hours, 8 MiB, F = 1.2 (6.4%).
- *Allocated, worst case.* When no region qualifies, every closed region
  is more than half live, so the regions in use hold at most 2 times the
  live bytes plus the open head and cold regions. The bound is 2 times
  live plus 2 regions plus the head's zeros ahead (draft §R7.5), whatever
  F is; F decides where between live and that bound the file settles.
- *Rewrites of one blob.* Once per cleaning of the region holding it.
  Observed at most 2 in round 2's one-source runs, except 3 at 16 MiB
  and F = 1.1 (3 at 64 MiB in round 1); no structural
  bound below "once per pass of the cleaner". Blobs copied together leave
  retention together, so a cold region usually dies whole.
- *Rewrites of one row.* Once per cleaning of the region holding it.
  Observed at most 1 in every one-source run. The model does not
  implement choice 6, and with 8 sources at 16 MiB and F = 1.2 one row
  was carried 7 times. A row in a stream that
  never seals has no bound in C (every carry restates it) and none in
  this rule alone; choice 6 (b) bounds it at 2 for the `Writer` by sealing
  such a stream, as the ring draft's forced seal did. The bound per row
  belongs with the separate question of capping a row's rewrites in C;
  under B, choice 6 settles it for `Writer`.

**Sensitivity of F:** "Round 2: the result" gives it at every size from
4 to 32 MiB. Each size has a knee: below it the cleaner takes regions
young enough to hold live rows, and copies blobs that die soon after. The
knee is between F = 1.15 and 1.2 at 8 MiB: at 1.15 the 4-hour mean is
still 195.1 MB, but its maximum reaches 219.1 MB and blobs are copied 1.18
times per byte sealed, against 200.7 MB and 1.04 at 1.2. At 16 MiB it is
between the same two values (238.0 MB at 1.15, 207.3 at 1.2). Above
the knee, allocation rises by about 8 MB at 4 hours for each 0.05 of F.
The target is a writer constant, so it can be tuned after measurement
without a format change.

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

- allocated bytes level off at about F times live plus the head region
  whole: the zeros ahead (draft §R7.5) allocate the head region to its
  end within two commits, so the floor is about one region, whatever is
  live. They never exceed 2 times live plus 2 regions (above). Round 1
  said "plus the head region's written part", which left the zeros out;
- the length is the highest region ever used. It grows a region at a time
  until the regions in use stop growing, then stays. It levels off, but
  not by tick 100 unless the first 100 ticks fill every region the buffer
  will ever hold.

So the test as written passes under B only if the buffer's high-water
mark is reached within its first 100 ticks. At about 80 KiB a tick (24 MiB
over 300 ticks on alpha.3, inferred from the failure message, not
measured), an 8 MiB head region fills at about tick 100 (a 16 MiB one at
about tick 200), and the length goes on stepping up a region at a time
after tick 100, until the regions in use stop growing. So the test fails
as written. This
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
vector*: the `(seq, nonce)` of every region header or tombstone, or
"does not check". A region's bytes change only under a new header: the
writer frees a region by writing a tombstone over its header block, with
a higher `seq` (round 5; before, it punched the block, which then read as
zeros), and syncs a new header before it writes any record of the new
use. A position's value therefore only increases. So:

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
then read every header again. Any header changed: restart (at most eight
times, then `Evicted`; the draft's §R5 step 6 gives the rate of header
changes behind that limit). Same headers, same failure: report it.

**Refresh** (draft §R8.2): read the view's head region header (reused or
freed under the view: reopen); read forward from the view's last record
in that region, as today, comparing the last record's tail; then, whatever
the forward read found, probe: read the file's length and every region
header once. Reopen if any header or tombstone has a `head_seq` above the
view's: the writer has written a newer head, which covers a newer head
whose `Index` checks, one whose `prev_end` excludes a commit the view
holds, and the view's own region freed. Reopen too if the view's head
or change in progress is gone, or its `seq` appears with another nonce
(round 6). If the view's open found a change in progress, read its
`Index`, then its header again, and reopen if the `Index` checks or the
header changed (round 7). Last, read the new records again, and reopen
if one no longer checks (a failed commit's dropped pages). Round 4 had
two passes, a second length read, an own-header check and a re-read of
a later head's header; two equal passes proved nothing with punched
header blocks ("Round 5"), and on tombstones one pass is enough: the
model's round 3 supports it with atomic header reads, and its round 4
checks the rest ("Changes in round 7").

**A reader holding a reused region** gets `Evicted` and never wrong rows,
by two rules: a blob read checks the blob's CRC and then reads its
region's header, and the header must hold the view's `seq` and `nonce`;
and the writer makes a new use of a region visible only after the header
that announces it (tombstone and punch, then new header synced, then
records). A blob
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
| 4. Open reads live-record metas from regions it does not re-check | Open reads every header again after reading the metas, and a meta that does not check sends it to read that region's header first (restart if changed, `Corrupt` if not) (draft §R5 steps 4 and 6). Round 4, from the TLA+ model: an unchanged header fails the attempt rather than reporting, and only two attempts on the same vector failing the same way report `Corrupt`; a failed commit's dropped pages restart the open. |
| 5. A refresh presents a commit the durable state excluded | Round 1 claimed this was answered, but it was not: the refresh read the headers only when its forward read found nothing new. Suppose a commit's sync fails, its pages stay in the page cache, and the writer leaves the region with `prev_end` before it. A refresh then found the commit, skipped the headers, and presented it. Round 2: every refresh reads every region header after its forward read, and opens again when a newer head's `prev_end` excludes a record it holds (draft §R8.2 steps 3 and 4). Round 4: two passes and a tail re-read, after the TLA+ model's findings. Round 5: two passes are defeated by a free during each ("Round 5"); on tombstones one pass sees every head change whose header was synced before the probe, through `head_seq`, and the tail re-read stays (draft §R8.2). Round 7: a view that knows a change in progress reads its `Index`, then its header again, after the probe; the model's round 3 found the `Index` alone defeated, and supports the rest under atomic header reads. A refresh that reads the headers before the writer has synced the excluding header can still present the commit once, as a plain view presents a commit whose sync has not returned; the next refresh opens again. |
| 6. Intermittent errors and growth on `ENOSPC` | A failed write or sync leaves the head region (`prev_abandoned`), which costs the unwritten rest of the region in retention but not in allocated bytes: the writer punches the left region from its `prev_end` to its end, the zeros ahead included, once the new header is synced (draft §R6.3 step 4). The ring's bound is kept: more than max(2, a quarter of the regions in use) regions left after failures within one window stops the writer. On `ENOSPC`, the writer stops punching freed regions, so that a later reuse does not allocate, and fails commits as dropped ticks until the abandonment limit or the dropped-tick limit stops it (draft §R7.6). |
| 7. Wrong claims in the ring draft | Not carried: this design cites none of them. |
| 8. Operational cost of an orphaned buffer | An orphaned region file holds what it held when killed: F times its live bytes allocated, punched regions free. The ring's orphan was its full cap. Whether hindsight needs per-commit sync at all is the ring draft's Choice 21 and a separate question; B keeps per-commit sync. |

Other cases the task names:

- **Torn region headers.** A header has a 4 KiB block of its own, written
  before any record of the region's new use and synced on its own. Torn, it
  does not check, and the region is treated as free; if it was a head
  change in progress, the base region (named by the newest checking head's
  `prev_seq` chain) is still the log, read to its end.
- **Power loss mid-reuse.** The order is: the commits that make a region
  free are durable; a tombstone is written over its header block and
  synced; the rest is punched (best effort); the new header is
  written and synced; the head's `Index` is written and synced. A loss
  between any two leaves the old use's items unreachable (the durable
  catalog does not name them) and the new use either absent or a change in
  progress, which the next writer completes at another position (round
  8; the draft's §R6.4 step 1).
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
| Race 1: the forward read frames an `Index` after the newest one and reports `Corrupt` "a second index" | Two triggers. (a) The writer wrote the `Index` into the zeros after the log before moving the length, where the open's backward search had read zeros. (b) After a failed sync, the writer truncated the failed commit and wrote the next record, an `Index`, at the same offset with the same number. The branch's prose names both; its tests and model configurations exercise (a) only. The fix restarts the open: "a record after the index that is itself an `Index` restarts at step 2". It does not read past the later `Index`. | Both triggers are gone under B: there is no backward search, the head's `Index` is at a fixed place, and nothing is truncated inside a handle (§R6.4). What carries is a rule, not the code: a later `Index` inside a region is part of its log, and the forward read takes it (§R2.4). The branch's restart is not counted as an attempt on which the file changed. Its test of a file that does not change needs that: a record naming an index before the newest restarts every time, and must end in `Corrupt` at the limit. The branch that keeps the length found in TLA+ that, with the length kept, the restart must count as a change, or a reader racing three failed `Index` syncs ends in `Corrupt`. Round 1 of this entry said the fix "needs the restart counted as a changed attempt". That conflicts with the first branch's own test: the two branches disagree, and round 1's table did not say so. Under B the header vector settles it: a restart counts as a change only when the vector changed. |
| Race 2: the synced view's capped reopen reports `Corrupt` after a punch under the cap | Trigger: punching. Fix: map that `Corrupt` to `Evicted`. | The fix carries as a rule: a capped (synced) open that fails on a record whose region's header changed is `Evicted`. Region reuse is the new trigger. |
| Race 3: the equal-error rule keeps a `Corrupt` ("no record after the header leads back to an index") across two attempts whose length moved | The length as evidence. The branch has directed tests that fail on main before its fix, as its commit message says, among them `no_record_leading_to_an_index_under_two_attempts_on_a_moving_length_restarts`. Round 1 said there were none, following the brief. | The fix does not carry: the length is not evidence under B, and the header vector replaces it (above). The test's case, an error that stands although the file moved, is a mutation for `Regions.tla` (the equal-vector rule with the vector not compared). |
| Seed 4557: a file a dead writer left does not open ("no record after the header leads back to an index"), the same on main | Not traced: the simulation entry on the branch says "is not traced". Round 1's "plausibly a length that survived without the create's `Index`" is this entry's guess, not a finding. | Under B, create writes the header, region 0's header and its `Index`, syncs, then renames (FORMAT-v6 §9). The open does not search from the end, so this message cannot arise. But the mechanism is unknown, so the class (a dead writer's file and create durability) must be re-run in the simulation on the region layout before it is called closed. Checked after step 4 ("Follow-ups after step 4"): seed 4557 passes in the nine regions configurations, and of the 54,000 seeds of that sweep, 28,649 opened the file a killed or powered-off writer left and 2,073 had a kill or power loss before the writer's first operation, counted by harness counters, all with 0 failures. |
| The length never decreases within a writing handle; the paths by which a length returns | The length as evidence, and truncation. In the branch's seed 5761, the 14 shrinks of the length came from two places. Six were writer opens truncating the zeros back to the log. Eight were `release_past` (`src/archive/v6/sys.rs`), which grows the file by a byte and cuts it back, to free preallocated blocks past the end, at every writer open and close. Path (d) is a killed writer followed by a writer open that truncates back to a length a reader read, with a punch in between; the branch leaves it open. | Subsumed. Nothing truncates after open or at open (§R6.4). Nothing is preallocated past the end, since the zeros are written inside the head region, so `release_past` has nothing to do and goes. The length changes only by whole regions added at the end. What carries is the simulation's invariant that the length never shrinks, kept as an invariant of B. Path (d) does not arise: a writer open of a region file leaves the base region after an unclean end (draft §R6.4) and truncates nothing. |

The S3 shipping design (the 2026-12-15 entry) under B:

- **W1, the punch floor**, becomes a *reuse floor*: the writer must not
  free (punch or reuse) a region until the uploader has shipped the commit
  that made it free, and every commit before it. Until then the bucket's
  newest `Index` may still name the region's items. Which record that
  is, with the `Index` hold and for a head region that was left, is in
  "2026-12-29: an `Index` in the base's log keeps the regions it names"
  below (FORMAT-v6-regions §R10).
- **W2, a range safe to ship**, applies to the head region only, by the
  synced test above. Cold regions and closed head regions never change
  until freed, so the uploader ships each once, whole, after its last
  sync.
- **Objects are keyed by region `seq`, not by file offset**, with the
  region's position in the object's metadata. A region freed locally is
  deleted from the bucket once the commit freeing it has shipped. The
  bucket then mirrors the file's regions in use: restoring is placing each
  object at its position.
- Bytes uploaded for the 24-hour recording: the bytes appended, 527.3 MB
  an hour at 16 MiB and F = 1.2, about 12.7 GB (at 8 MiB, 582.7 MB an
  hour, about 14.0 GB, which is one more reason for 16 MiB in linear
  recordings), and no dense copy is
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
  was written under", reuse, tombstones and punches of free regions
  (round 5: at least four positions), cleaning as a
  catalog-level move, and the reader's open, refresh and blob read.
  `Rebase.tla` (221 lines) retires. Invariants carried, restated:
  `NoCorrupt`, `ViewsSound`, `Durable`, `WriterReopens`, `QuietOpen`,
  `OpsEnd`. `PunchSafe` becomes "no region a durable catalog names is
  punched or reused". Dropped: `ClosedHasZeroTail`, `ClosedIsLog`. New:
  "a blob read returns the item's bytes or `Evicted`" across reuse.
  Mutations to show each guard can fail: no seed, no nonce, header synced
  after the `Index`, no header re-read after a blob, no header re-read
  after the metas, freeing before the moving commit is durable. Round 2
  adds five:
  - a refresh that skips the header reads when its forward read found a
    record (ring finding B5);
  - freeing while a failed commit can still be adopted (the failed
    `MoveBlobs`);
  - a `CarryRows` that restates only the victim's rows;
  - a marker owed at `prev_end` (the trailing gap);
  - the equal-error rule applied without comparing the header vector
    (the C branch's race 3).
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
   Acceptance:
   - `cargo test` green;
   - a replay of the hindsight workload (the hindsight-carry probe)
     appends the same bytes as before;
   - a CPU measurement by counts, not timings. The same replay, with a
     counting global allocator in the probe and a test-only counter on
     `Catalog::clone`, reports per commit the clones, the allocations
     and the bytes allocated, at 15 minutes and at 4 hours of retention,
     for main and for the branch. The clones in the commit path go from
     main's count to 0, and the bytes allocated per commit at 4 hours
     fall by at least the catalog's size.

   1 week: the measurement is part of the step. Merged as #151, which
   removed `LogWriter::commit`'s copies and measured allocations per
   commit against the catalog's size with a counting allocator; the copy
   in `Transaction::new` remains, as that entry records.
2. **`Regions.tla` and its mutations.** Acceptance: every invariant holds
   on the small configurations; each mutation above gives a counterexample;
   `spec/tla/run.sh` and `expected.txt` updated. With parts (round 4):
   part liveness over the base's log, the hold of a failed `Index`'s
   parts, and an invariant that an open never brings back a dropped or
   replaced entry of a part. With tombstones (round 5): the items of
   "Round 5", "For the model". 1.5 weeks, plus 0.75 for parts and 0.25
   for tombstones. Step 3's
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
   flips the default. With parts: the `Parts` section, the merge of
   bitmaps and overlays and its `Corrupt` cases, in open, refresh,
   `verify` and the fuzz targets. The model's findings 2 to 4 (round 4)
   are in §R5 and §R8. 2 weeks, plus 0.75 for parts and 0.25 for the
   model's findings.

   Steps 3 to 6 land behind a writer option that selects the layout,
   default C, so `main` stays green and keeps writing alpha-layout files
   until step 7 makes regions the only layout and turns on the refusal.
4. **The writer.** Create, filling a head region, region change, zeros
   ahead inside the head region, a failed write or sync leaving the
   region, writer open; per-region live counters in place of `Space`.
   Acceptance:
   - `cargo test`;
   - the simulation's harness on regions: oracle checks 1 to 3, 5 and 6
     at 0 failures over the seed sweeps the simulation entry uses
     (`run-seeds.sh`), in every crash mode;
   - step 1's counters: allocations per commit at 4 hours within 10% of
     those at 15 minutes, now that no per-commit work grows with a
     stream's live rows.

   With parts: moving entries into parts, tracking frozen entries,
   writing `dead` bits and inline replacements, the rewrite rule. 2
   weeks, plus 0.75 for parts.
5. **Cleaning and free regions.** `CarryRows` restating, `Blobs`,
   `MoveBlobs`, `CarryCallerRows`, `CarryDocument`; freeing, punching,
   reuse; `ENOSPC`; choice 6's seal.

   **This step is the size gate on the real writer.** A probe replays the
   hindsight workload through the real writer: the same input, ticks and
   retention as `grid2.sh`, at 15 minutes and at 4 hours, at the chosen
   size and F. Every 60 ticks of row time (300 at 4 hours) it samples the
   file's allocated bytes, as `st_blocks` times 512 on ext4, on CI's
   Linux runner or an EC2 host. Byte counts by replay, not timings. The
   zeros ahead count, because they are allocated.

   Acceptance:
   - the 1.25 times C rule: an allocated mean of at most 55.6 MB at 15
     minutes and at most 212.6 MB at 4 hours;
   - `cargo test`, and the simulation sweeps at 0 with cleaning on.

   Also reported, as a check on the model and not as the gate: the real
   writer's figures against the model's at the same setting. A writer
   that reproduced round 1's model within 5% (201.6 times 1.05 is 211.7 MB,
   before the zeros) could already be over the limit, so model agreement
   alone cannot pass this step. If the gate fails, the levers are writer
   constants (F, the zeros ahead) and the default region size, and the
   result goes to the owner before step 6.

   With parts: cleaning rewrites parts. Two more replays, each reopened
   and verified, with the `Index` never above 2 MiB: a 4-day linear
   recording at 8 MiB that stays writable, and a 4-hour buffer with 8
   sources' rows and compaction on, its allocated bytes reported and its
   part rewrites counted (round 4: the model cannot run this one). With
   tombstones (round 5): freeing writes a tombstone, syncs, then punches
   the rest, and a failed tombstone leaves the region unpunched. 2
   weeks, plus 0.5 for parts and 0.25 for tombstones.
6. **Copies, conversion and the publisher.** `snapshot_into`,
   `copy_sources_into*`, v4/v5 conversion writing regions,
   `ArchivePublisher` on the new synced test; WIRE tests. Acceptance:
   `cargo test`, `tests/convert.rs`, the replication tests. 1 week.
7. **Removal.** Punch, carry trigger, rebase, `Superseded`, `generation`
   following, the length rules, and their tests; FORMAT-v6.md takes the
   draft's text. The removal covers about 119 functions in `src/archive`
   (68 of them unit tests) and 43 test functions in `tests/`. FORMAT-v6.md
   loses §2.4, §4.2, §10 and most of §12, which the draft replaces. The
   layout option of steps 3 to 6 goes, and regions become the only
   layout. Acceptance: `cargo test`, `cargo clippy`, docs build, and a
   test that a 0.9.0-alpha file is refused with `UnsupportedFeature`
   naming the prerelease layout. 1.5 weeks; round 1
   said 3 days.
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
   retentions, on ext4 and xfs, with the zeros ahead counted. This
   confirms step 5's gate in the lab. At the recommended setting, the
   model's 4-hour margin is 15.2 MB, or 7.2 MB with F off by 0.05, so this
   can fail. 1 week, then rezolus's check on an alpha.4 tag.

Sum: **about 16.5 weeks of serial work**: 13 weeks without parts (1 + 1.5
+ 2 + 2 + 2 + 1 + 1.5 + 1 + 1), 2.75 for choice 11's `Index` parts (0.75
in each of steps 2 to 4, 0.5 in step 5), 0.25 for the model's findings
in step 3, and 0.5 for round 5's tombstones (0.25 in each of steps 2 and
5; the one-pass probe is less reader code than two passes, not counted
as a saving). Round 4 said about 16; round 3 about 15, with parts at 0.5 a step.
Round 1 said 11.2 weeks, and under-counted three steps:

- step 1 had no CPU measurement;
- step 5 had no size gate on the real writer;
- step 7 was budgeted at 3 days for deleting about 160 functions and
  rewriting FORMAT-v6.

Steps 1 to 3 are already running in parallel. The calendar to 0.9.0
depends on that parallel pace, which is planned separately; this entry
gives only the serial figure. The earlier entry's 6 to 10 weeks did not
count the cleaner's own operations, the per-region accounting, or the
removal step.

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

## Review before the handoff, round 1

A fresh-context review of the draft, the entry and the model, run before
handing this design to the owner. It reproduced one model run exactly on
the recorded input, matched every figure quoted here against
`model-results.txt`, and confirmed from git that the NO-GO was committed
before the model and the model before its results. Its findings, most
severe first, and what was done:

| # | finding | answer |
| --- | --- | --- |
| 1 | Blocking: the open cold region could be freed and punched while cleaning still writes into it, losing moved blobs | §R7.2 excludes the open cold region; §R7.4 says what a failed `Blobs` or `MoveBlobs` does (cleaning stops, the cold region is closed and later freed) |
| 2 | Blocking: a writer open that completes a change in progress did not rewrite the base's tail, so an owed marker dropped by a failed header sync could leave a base that never opens after a power loss | §R6.4 step 1 rewrote the base's tail up to `prev_end` and synced before completing the change. Round 2 found that incomplete (a live writer's retried header never rewrote it, and a missing marker at `prev_end` read as `Corrupt`) and replaced it: no marker is owed at a region change, and `prev_end` is the end of the last synced record (§R2.4, §R6.3) |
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

## Review before the handoff, round 2

The second review's eleven findings are answered in
"Changes since round 1" and in the sections it names. A fresh-context
review of the revised draft (§R2.4 to §R8 and §R12), the size sections
and the model followed. It rebuilt the model, reproduced five runs of
`model-results-2.txt` and one of round 1's byte for byte, checked every
figure quoted from the sweep, the code references, and the commit order
of the rule and the results. Its findings, most severe first:

| # | finding | answer |
| --- | --- | --- |
| 1 | Blocking: §R7.2's hold on a failed `MoveBlobs`'s cold region ended when the leaving header was synced. If the new head's `Index` sync then fails and the retried header at that position is torn, the left region is the newest head again, its log includes the `MoveBlobs`, and the catalog names a punched region | §R7.2 holds the cold region until the region change has completed (the new `Index` synced); §R7.4 and a §R12 row say so |
| 2 | The marker rule contradicted the marker written after each sync: a marker is usually already in the region the writer leaves, and `prev_end` must not include it, since it has had no sync of its own | §R2.3, §R2.4, §R2.5 and §R6.3: `prev_end` ends at the last commit (or `Index`) whose sync returned; a marker after it is outside the log, and its number goes to the new `Index`; §R8.2 drops such a marker without opening again |
| 3 | The hold on frees after any failed commit worked against `ENOSPC` handling: no new region could become free to be left unpunched. On APFS the abandonment limit, not the dropped-tick limit, stops the writer first | the hold is narrowed to the cold region a failed `MoveBlobs` names, the only case where a failed commit names another region; §R7.6 says either limit stops the writer, and which one APFS reaches first |
| 4 | "Observed at most 1 [row rewrite] in every run of the grid" was false for several sources (7 with 8 sources at 16 MiB), and the model does not implement choice 6 | corrected under "Cleaning", and in "What this does not show" |
| 5 | One stream's carry cannot be split (a second carry supersedes the first's rows), which contradicts a commit cap, and a stream too large to carry makes its regions uncleanable | §R7.4: a stream's carry is one commit of its own, up to an empty region's room; a victim whose carry does not fit is not cleaned; the `Writer` seals the stream instead, and `ArchiveMut`'s such regions are outside §R7.5's bound |
| 6 | Eight restarts are below the bursts of an 8-source file at 16 MiB (12 to 16) | those bursts come with a cleaner that thrashes below the knee, where that file also fails the size rule; at F = 1.3 its largest burst is 3. §R5 step 6 says so |
| 7 | The sweep changed after a partial run (the carry split, F = 1.1 and 1.45 added with one-source results in view), and the entry did not say so. Without F = 1.1 the committed rule picks 8 MiB at F = 1.2 | disclosed under "Round 2: the sweep's rule". The recommendation is now the committed grid's pick, 8 MiB at F = 1.2; 6 MiB at F = 1.15 is reported as the pick with F = 1.1, 0.6 MB ahead |
| 8 | The 4-against-6 MiB difference is 0.012 MB, not 0.02 | corrected |
| 9 | Step 7's acceptance did not include the refusal of alpha files; `grid2.sh`'s comment blamed a 5.5 MB seal commit at 6 MiB without saying the model does not split seal batches | step 7 now tests the refusal; the comment says the model does not split a seal batch |

It confirmed as correct: the rule-1 and rule-2 tables and the worst-margin
table; the stream-wide carry against §3.2; the refresh's race argument;
the number bound in §R5 step 3, and that a failed commit's reissued
number cannot exceed a later `first_number` at the same position; and
the nonce covering both cases of `seq` reuse.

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
  says its model leaves out still applies (no preallocation, no
  filesystem rounding, no failed syncs), except the zeros ahead of the
  log, which round 2 counts. Round 1 estimated them as at most 8 MiB, "201.6
  to at most about 210 MB". Counted, they give 209.5 MB at 16 MiB, and
  6.4 MB at 15 minutes, which round 1 did not estimate. The draft
  punches each left region's tail (§R6.3 step 4); without that, closed
  head regions would keep about 0.16 MB each of unused tail (the 229
  head regions closed in the 4-hour, 16 MiB, F = 1.25 run held 3,805 MB
  written of 3,842 MB), about 2 MB more over the 13 or so in use.
- The model counts neither `MoveBlobs` commits (about 70 bytes per blob
  moved) nor the 8 bytes of `seq` each reference gains in an `Index`
  (about 43 KB per `Index` at 5,376 segments, 4% of it). The model's
  file header is a 4,096-byte record that dies, where the draft keeps it
  in the first block, outside every region. Each of these is small. With
  margins of 5.0 MB at 15 minutes and 7.2 MB at 4 hours once F may move
  by 0.05, they are why step 5 measures the real writer.
- C's noise at 4 hours was never measured. The 7.6 MB used here is the
  15-minute spread, 4.5%, applied to C's 4-hour figure.
- Files of several sources are modelled as the one-source workload with
  a larger `Index`, not as a measured workload. The model does not split
  a seal batch (draft §R6.2), which is why it cannot run 4 sources at
  6 MiB, and it does not implement choice 6's seal.
- `Blobs`, `MoveBlobs` and the region header's fields are not counted in
  bytes beyond the 4 KiB header block; the `MoveBlobs` commit is about
  70 bytes per blob, against 4 MiB `Blobs` records.
- The cleaning order is "fewest live bytes"; cost-benefit was not tried.
- The rezolus plateau test was not run against B; its expected behaviour
  is reasoned from its source and its failure message.
- The two branches with C fixes were read, not built or run.
- The schedule is an estimate by components, not from built work.
- Round 5's one-pass probe on tombstones rests on an argument (draft
  §R8.2), not on a model run: the model has not checked tombstones, four
  positions, or dropped header pages ("Round 5", "For the model").
- Round 5's change to the model's part rewrite was run only on one-source
  buffers of 1 and 3 days (`grid5.sh`). Those runs exercise retention's
  prefix and cleaning's moves, but not compaction, and not a buffer of
  several sources' rows; plan step 5's replay is still the test for
  those. `settle_parts` matches §R3.1 by reading, not by a test.
- Mixed reads of a header block (draft §R2.8) are argued, not measured.
  Nothing here shows how often ext4 returns one, nor that APFS does or
  does not.
- The model counts no tombstone blocks (one 4 KiB block per free
  position, at most 100 KiB for the 4-hour buffer at 8 MiB).
- The model's parts are still not placed in regions: their bytes count
  as appended, allocated and live, and a rewritten or dropped part stops
  counting at once, where the draft keeps it until the next region
  change. Cleaning never copies a part in the model. Metadata never
  changes there, so no metadata overlay or rewrite is modelled. Files
  of several sources still have one source's rows, and the model has no
  compaction (round 4, "Several-source buffers with compaction").

## Changes after merge

The final fresh review accepted the draft with five wording fixes. None
changes a rule.

1. §R6.3's dropped-tick bound now counts the `Writer`'s retry
   (`with_retries`): one dropped tick can be 4 header attempts, so the
   dropped-tick bound is 30 × 4, about 120 positions per handle, and it
   covers only the failures `health.dropped` counts (tick, caller-row,
   clock-offset, floor-read). The quarter limit is the bound in general,
   and stops the writer sooner with fewer than about 480 regions in use.
2. "Every held position is freed that way, and nothing else writes to it"
   is scoped to the live handle. A writer open holds nothing from a dead
   handle and may take a position whose retry header was torn or whose
   page was dropped; the draft says why that is safe. The §R12 row says
   "another position", not "a third".
3. A sentence in §R6.3 says which of the three position rules each case
   uses (lowest free, header tombstone or does not check, unpunched
   free) and why. The first header and the `ENOSPC` move both draw from
   the live writer's free set and may take an unpunched free region whose
   old header still checks; only the retry and the writer open use the
   tombstone-or-does-not-check test.
4. §R10 says how the uploader treats held positions: a header whose sync
   failed is never shipped; one left by an `ENOSPC` move after a failed
   `Index`, or a writer open's in-progress position, may have been; the
   completing `Index` is the deletion trigger and the existing floor
   applies (no tombstone of a held position until it has shipped); a
   stale held header in a restore is below the newest head.
5. The `IdxSame` figures are cited to `reg_r6_retry_idxsame`,
   `reg_r6_mixed_idxsame`, `reg_r6_hsb_idxsame` and
   `reg_r6_reissue_idxsame`; the bare `reg_r6_retry` is 30,963,901
   states, depth 140.

After the model's round 6 (#160) the draft's "not yet checked"
text was brought up to date. No rule changes.

6. §R6.3 says the moved retry gives up nothing "without dropped pages".
   With dropped and evicted header pages, an open can give up
   `ViewsSound` (`reg_r6_move2_sound`, 34 states); the draft does not
   claim it there; no run found a violation of `ViewsNoExcluded` or
   `ViewsCurrent` (`reg_r6_move2`, stopped at depth 85).
7. The four items listed as not yet checked are checked: the second
   move (`reg_r6_move2_r3` passes, `reg_r6_move2` to depth 85), the cap
   (`reg_r6_cap` passes; freeing a held position early fails
   `ViewsNoExcluded`), a reissue at a third position (no violation of
   the claims; both runs were stopped at a 90-minute cap at depth 49;
   whether check (b) is needed is still not shown), and item 17's
   third mutation (fails `WriterReopens`).

## Step 4: the region writer

### What was built

A writer of region files, behind a layout option. `archive::Layout`
(`Linear`, the default, or `Regions { region_bytes }`; `Layout::regions()`
is 8 MiB) is passed to `ArchiveMut::create_with_layout` and
`ArchiveMut::open_with_layout`. It is documented as unstable until step 7.
`ArchiveMut::create`, `open` and every existing caller still write the
linear layout. A linear writer refuses a region file and a region writer
refuses a linear file, each with `Error::UnsupportedFeature`
(`a_linear_writer_refuses_a_region_file_and_the_other_way_round`). The
background `Writer` has no layout option yet.

The code is `src/archive/v6/writer/regions.rs`; `LogWriter` in
`src/archive/v6/writer.rs` dispatches to it when it holds a region file.

- Create (§R6.1): the header with bit 0 and `region_bytes`, region 0's
  header (`seq` 1) and its `Index`, the length set to hold region 0 whole,
  a full sync, the rename, and the directory sync.
- Filling (§R6.2, §R7.5): each commit is written, its zeros ahead written
  inside the head region (8 MiB ahead, never past the region's end), and
  synced; the marker follows. Nothing is preallocated past the region and
  `release_past` is not called on a region file, so the file length never
  falls. A commit that does not fit in the rest of the region changes
  region first, without the owed marker.
- Region change (§R6.3): the header at a position chosen by the three
  rules, its sync, then the completing `Index` with `prev` naming the
  base's last synced commit, its zeros and its sync. A failed header write
  or sync holds the position and retries at another, chosen by the
  tombstone-or-does-not-check rule; a failed `Index` write or sync retries
  the same bytes at the same position. Held positions are tombstoned once
  the change completes. More than max(2, a quarter of the regions in use)
  counted failures in an hour stops the writer.
- A failed commit write or sync leaves the region (§R6.4): the next record
  goes to a new region whose `prev` has `abandoned` set and ends before
  the failed record. Nothing inside the handle is truncated.
- Writer open (§R6.4): the header vector and the base as the reader finds
  them; a change in progress is completed at another position, the
  in-progress one held; otherwise the base's unsynced tail is written
  again and synced, and an unclean end changes region with `abandoned`
  set, while a `Closed` end continues in the same region. Regions in use
  that neither the catalog nor any `Index` in the base's log names are
  freed (tombstone, sync, punch). The directory is synced before the open
  returns.
- Close (§R6.5): an `Index` if one is owed, `Closed` with a full sync, and
  the zeros ahead punched.
- Live counters (§R7.1, §R7.7): per record and per region, kept from the
  catalog's undo log (`Applied::pin_changes` in `catalog.rs`), so a commit
  costs in proportion to what it changed. They replace `Space` on a region
  file; the linear layout keeps `Space`. `space_stats` reports them in
  `SpaceStats::regions`.
  `segments_and_eviction_keep_the_live_counters_equal_to_a_rebuild`
  compares them with a rebuild from the catalog after every commit.

`Index` parts (§R3.1) are not built. The writer writes the `Index` whole.
An `Index` that does not fit in an empty region is refused with
`Error::Message` ("this build writes no Index parts"), as is a commit that
does not fit; `Error::RecordTooLarge`, which §R6.2 names, does not exist
yet. The reader still refuses a `Parts` section. What the writer does on
every attempt after the first refusal is in "Fixes after review" below.

### Not built in this step

Cleaning, and the freeing of left regions whose live count reaches zero:
the live writer frees only held positions; a writer open frees orphaned
regions. The `ENOSPC` move of a change's `Index` to another position
(§R7.6, "may") is not built: under `ENOSPC` the writer prefers an
unpunched free region for a header and otherwise fails the commit. Copies,
conversion and the publisher are unchanged.

### Directed tests

In `src/archive/store/region_writer_tests.rs`. Each was seen red under the
mutation named, set with `DENDRO_REGION_MUTATION=<name>` in a test build
(`Mutation` in `regions.rs`):

| test | rule | mutation that turns it red |
| --- | --- | --- |
| `a_first_header_takes_the_lowest_free_region` | §R6.3 lowest free | `FirstHeaderGrows` (takes a new position past the end) |
| `a_header_retry_skips_a_free_region_whose_header_checks` | §R6.3 tombstone or does not check | `RetryTakesChecking` (the retry takes the lowest free) |
| `under_enospc_a_first_header_prefers_an_unpunched_region` | §R6.3 unpunched free | `IgnoreUnpunched` |
| `a_failed_header_write_retries_at_another_position_and_frees_the_first` | §R12 header torn; header's own sync fails | `RetrySamePosition` |
| `a_failed_change_index_is_written_again_at_the_same_position` | §R12 header synced, `Index` not | `IndexRetryWritesHeader` |
| `repeated_header_failures_stop_the_writer_at_the_cap` | §R6.3 the cap | `NoCap` |
| `a_failed_commit_sync_leaves_the_region` | §R12 a sync fails, the writer changes region | `StayAfterFailure` |
| `a_writer_open_after_a_kill_changes_region_from_the_last_commit` | §R12 region change after a commit, marker written or not; killed after a failed sync | `PrevEndPastMarker` |
| `a_writer_open_completes_a_change_in_progress_elsewhere` | §R12 a change retried at a writer open | `OpenSamePosition` |
| `a_change_index_whose_sync_failed_and_whose_bytes_persist_is_the_base` | §R6.3 an `Index` whose sync failed and whose bytes persist | none (no rule to break; the open is the reader's) |
| `zeros_ahead_stay_inside_the_head_region` | §R7.5 | none |

The §R12 rows for growth before a header, a lost marker, and freeing
(tombstone written or synced, punch in progress) have no directed test;
the simulation produces them (below). The rows for cleaning and parts are
not produced by this writer.

### The simulation on regions

`SIM_LAYOUT=regions` makes `src/archive/v6/sim/harness.rs` create and
reopen with `Layout::Regions { region_bytes: 4 MiB }`; the default stays
linear. The rebase operation is skipped on a region file. Oracle check 4
(after a close with no fault, the file's length is its log's end) applies
only to the linear layout; on regions it is replaced by: no call shrinks
the file (`FsStats::shrinks` is 0 at the end of every run). `bounded_seeds_regions_{adversarial,
ext4_ordered,xfs}` run eight seeds each in `cargo test`.

The long run, with the library code of the commit that made the open
free nothing after a failed read (the commits after it change only
`space_stats` reporting and test-only items; a build of the final code
gives the same line for each of seeds 0..300, random, in-order,
adversarial), `strict` on, 4 MiB regions,
one shared 16-core machine, four shards per configuration, the nine
configurations one after another. Each failure class named below was
fixed before this run; the counts are of this run only.

| Run | Seeds | Failed |
| --- | --- | --- |
| random, in-order, adversarial | 0..10000 | 0 |
| random, in-order, ext4 | 0..10000 | 0 |
| random, in-order, xfs | 0..10000 | 0 |
| punch, in-order, adversarial | 0..5000 | 0 |
| punch, in-order, ext4 | 0..5000 | 0 |
| punch, in-order, xfs | 0..5000 | 0 |
| random, out of order, adversarial | 0..3000 | 0 |
| random, out of order, ext4 | 0..3000 | 0 |
| random, out of order, xfs | 0..3000 | 0 |

54,000 seeds, no failure of any oracle check (1 to 6, with check 4 as
above). Seed 4557 is in every range but the out-of-order ones and was
also run alone in all nine configurations: it passes in each. Of the
random runs, 3,157 of 10,000 per mode had a power loss, and in a sample
of seeds 0..99 (random, in-order, adversarial) every run changed region,
47 killed a writer and opened the file it left (the dead-writer check),
and 97 freed a region. (Corrected after review: an earlier version said
every run covers the create-durability case because every run starts
with a create. That is false: the case needs a kill or power loss before
the first writer operation, and the review counted 6 such runs in seeds
0..99. I did not recount them.)

Positive controls, the same binary with a mutation set: `PrevEndPastMarker`
fails 10 of 1,000 seeds (184, 282, 293, 383, 417, 507, 617, 649, 673,
823; random, in-order, adversarial, 0..1000; an earlier version said 12,
counting two harness lines for some seeds), with
`verify` reporting that a region's log does not end at its successor's
`prev_end`. `StayAfterFailure` fails 0 of 200 in-order and 0 of 1,000
out-of-order seeds: the simulation does not catch a writer that goes on
writing in a region after a failed sync, and only
`a_failed_commit_sync_leaves_the_region` does. I don't know whether the
simulated file system's fault model can produce the loss that leaving
the region guards against (§R6.4: a later sync returning success over
pages a failed sync dropped); this run does not show it.


The linear layout is unchanged in the simulation: random, in-order,
adversarial seeds 0..1000 give the same line per seed (steps, commits
acknowledged, crashes and file-system counts) on this branch and on main
at 9d54918, and the same five seeds fail on both with the same
violations (103, 249, 631, 770, 914; not traced here, and not changed
by this step). Two of them, 249 and 770, are an open that finds no file
("No such file or directory"), the message of the class this step fixed
for the region writer open (seed 102 below). Whether the mechanism is
the same is not traced; by reading the code, the linear writer open
syncs the directory only for a file a rebase made.

Three classes failed during the sweeps and were fixed before the counts
above; each was traced with `SIM_TRACE=1` and the writer's `REGIONS`
trace lines, not from the error string:

1. Seed 7 (random, adversarial, in-order): after a clean close and
   reopen, the writer open freed region `seq` 2, which the catalog no
   longer named, but the base's first `Index` (record 17) still named it.
   An open decodes every `Index` in the base's log, and the step 3 reader
   converts every reference in each through the header vector when it
   decodes it, so the open reported `Corrupt` ("a reference names seq 2
   ... no region at position 1 holds that seq"). §R5 step 5 checks only
   the catalog that results from reading the log to its end. The writer
   now keeps every region an `Index` in the base's log names, until the
   base changes. The alternative, a reader that checks references only
   in the final catalog, is a reader change and is not made here; see
   "Specification" below.
2. Seed 102: a create was killed at its directory sync, after the rename;
   the next writer opened the file and acknowledged commits, and a power
   loss then took back the rename, so the file did not exist. The writer
   open now syncs the directory before it returns.
3. Seeds 453 and 3301: an injected `EIO` on the read of the base's first
   `Index` during a writer open made the scan of the base's log skip it,
   and the open freed region 0, which that `Index` names. A read error
   while scanning the base's log now makes the open free nothing.

### Commit cost by allocation count

`docs/journal/2026-12-17-commit-catalog-clone/probe/src/bin/retention_cost.rs`:
one source, 112 streams, one 64-byte row per stream per second, a 1 KiB
segment per stream each minute, and `evict_before` past the retention,
warmed up for the retention plus two minutes. Median of 30 tick commits
and of 30 transactions that stage a tick and return `Err` (the
transaction's own cost, including its copy of the catalog). Allocation
counts include reallocations; bytes are the sizes requested.

| layout | retention | segments held | commit | transaction only | writer (difference) |
| --- | --- | --- | --- | --- | --- |
| regions | 15 min | 1,680 | 1,047 allocs, 630,342 B | 943, 527,922 B | 104, 102,420 B |
| regions | 4 h | 26,880 | 5,191, 4,397,406 B | 5,087, 4,294,706 B | 104, 102,700 B |
| linear | 15 min | 1,680 | 1,039, 866,702 B | 943, 527,922 B | 96, 338,780 B |
| linear | 4 h | 26,880 | 5,189, 6,468,318 B | 5,087, 4,294,706 B | 102, 2,173,612 B |

What the region writer adds to a commit is the same at 4 hours as at 15
minutes: 104 allocations, and 102,700 bytes against 102,420 (0.3% more).
The linear writer's bytes grow 6.4 times over the same range, from
`PinsBefore` and `on_commit` walking every pin of the touched streams.
The whole commit still grows with retention in both layouts, 1,047 to
5,191 allocations on regions, and all of that growth is in the
transaction-only column: the copy of the catalog that `Transaction::new`
makes, which step 1 left (see that entry's "Left"). So the acceptance
"allocations per commit at 4 hours within 10% of 15 minutes" holds for
the writer's part and not for the whole commit until that copy goes.

Run from the probe directory:

```sh
cargo build --release --bin retention_cost
for l in regions linear; do for r in 900 14400; do
    "$CARGO_TARGET_DIR/release/retention_cost" "$DIR" $l $r
done; done
```

### Specification

Two sentences were added to §R6.4 after review (see "Fixes after
review"); no other rule in `FORMAT-v6-regions.md` was changed. Points
found ambiguous or incomplete while building the writer:

- §R5 step 5 checks the references of the final catalog, but step 4
  decodes every `Index` in the base's log, and a reader that resolves
  each `Index`'s references as it decodes it fails on a region freed
  after that `Index`. §R7.2 says the writer frees a region only after the
  commits that removed its items are durable, which does not stop an
  earlier `Index` in the same base log from naming it. This writer keeps
  such regions until the base changes. §R6.4 now says so: a writer open
  frees no region an `Index` in the base's log names. No model
  configuration covers this: `Regions.tla` does not model the catalog
  inside an `Index`.
- §R6.1 says create follows §9 and renames; it did not say that a writer
  open of a file whose create may not have synced its directory must sync
  it. This writer does, always, and §R6.4 now says so. No model
  configuration covers it: `Regions.tla` has no directory. Whether the
  open should sync the directory of the symlink-resolved path, rather than
  of the path given, is not decided; the writer syncs the directory of the
  path given.
- §R6.2 names `Error::RecordTooLarge`; the crate has no such variant, and
  this writer returns `Error::Message`.
- After `Closed`, the writer continues in the same region and takes
  `Closed`'s end as the synced point for the next change's `prev_end`.
  §R6.5 implies this but does not say it.

### Fixes after review

A review of the step 4 writer found the cases below. Each fix has a
directed test in `src/archive/store/region_writer_tests.rs` (one in
`src/archive/convert/tests.rs`), seen red on the code before the fix or
under the mutation named.

| test | what it checks | red on |
| --- | --- | --- |
| `a_commit_that_does_not_fit_after_the_change_index_is_refused` | §R6.2: a commit checked against the head region again after a change, whose `Index` is of the catalog as of now; a retry when the head holds only its opening `Index` is refused with no further change, by the check against an empty region less the last `Index` (corrected after step 4: this row said the test checks the separate retry rule at an opening `Index`, which no state reached and which is removed; see "Follow-ups after step 4") | the code before the fix (the commit returned `Ok` and ended 529,048 bytes past its region) |
| `an_index_that_does_not_fit_an_empty_region_consumes_no_region` | §R6.3 without parts: the `Index` is encoded before the header; one that does not fit is refused with nothing written, on every attempt | the size check removed (the debug assertion in `head_write` fires: a record past the head region's end) |
| `a_record_pinned_twice_keeps_both_pins_after_a_reopen` | §R7.1: a record the catalog pins twice keeps both pins in the counters a writer open builds | the code before the fix (`Live::insert` reset the pins) |
| `a_region_writer_refuses_a_rebase` | a rebase of a region file is refused | the code before the fix (it wrote a linear file) |
| `space_stats_of_a_region_file_report_file_quantities` | `log_bytes` is a file offset, `block_size` is not 0 | the code before the fix |
| `close_with_a_change_owed_writes_nothing_in_the_left_region` | §R6.4: close changes region first when a change is owed | the code before the fix; also `StayAfterFailure` |
| `the_regions_section_records_where_each_left_region_ends` | §R3: `end` of a left head region is its successor's `prev_end`, at a change and after a writer open | the code before the fix (`end` 0) |
| `zeros_ahead_stop_at_the_end_of_a_small_head_region` | §R7.5 at 4 MiB regions, where "the rest of the region" binds | the clamp and the early return removed from `zeros_ahead` (the 32 MiB test, `zeros_ahead_stay_inside_the_head_region`, stays green under that mutation) |
| `zeros_that_fail_at_a_change_are_written_by_the_next_commit` | §R7.5: zeros that fail at a change are not counted as written | the old `zeros_to` expression |
| `layout_refusals_name_the_layout_to_open_with` | the layout refusals say which `Layout` to open with, not "a newer dendro reads it" | the code before the fix |
| `a_regions_writer_refuses_a_v5_file_and_leaves_it` | a v5 file with `Layout::Regions` is `UnsupportedFeature`, not `NotAnArchive` | the code before the fix |
| `a_writer_open_steps_over_a_lost_marker_before_an_empty_commit` | §R2.4, §R6.4 step 3: the walk back to the last commit with operations steps over one lost marker | the code before the fix (`Corrupt` on a file a reader opens); also `PrevEndPastMarker` |
| `a_writer_open_does_not_write_back_a_tail_that_changed_since_it_was_checked` | §R6.4 step 2: the tail is written again only if it still frames and checks, blobs included | the check removed |

The step 4 mutations, run again on the final code
(`DENDRO_REGION_MUTATION=<name>` on the test binary, filtered to
`region_writer_tests`; with no mutation all 26 pass):

| mutation | tests that fail |
| --- | --- |
| `RetrySamePosition` | `a_failed_header_write_retries_at_another_position_and_frees_the_first`, `a_header_retry_skips_a_free_region_whose_header_checks`, `repeated_header_failures_stop_the_writer_at_the_cap` |
| `RetryTakesChecking` | `a_header_retry_skips_a_free_region_whose_header_checks` |
| `FirstHeaderGrows` | `a_first_header_takes_the_lowest_free_region`, `a_header_retry_skips_a_free_region_whose_header_checks`, `under_enospc_a_first_header_prefers_an_unpunched_region` |
| `IgnoreUnpunched` | `under_enospc_a_first_header_prefers_an_unpunched_region` |
| `StayAfterFailure` | `a_failed_commit_sync_leaves_the_region`, `close_with_a_change_owed_writes_nothing_in_the_left_region` |
| `IndexRetryWritesHeader` | `a_failed_change_index_is_written_again_at_the_same_position` |
| `NoCap` | `repeated_header_failures_stop_the_writer_at_the_cap` |
| `OpenSamePosition` | `a_writer_open_completes_a_change_in_progress_elsewhere` |
| `PrevEndPastMarker` | `a_writer_open_after_a_kill_changes_region_from_the_last_commit`, `a_writer_open_steps_over_a_lost_marker_before_an_empty_commit` |

Limits the fixes set, without parts. An `Index` grows more slowly than
the log for every operation measured (per byte of log, 0.90 for sources
with 1 KiB of metadata, 0.63 for rows on new streams, 0.93 for 100 such
rows in one commit, 0.33 for empty segments), so the catalog fills a
region only up to a commit's size short of it, and the `Index` passes an
empty region only through the `Regions` section's entry per region in
use, which region changes add without log. Once a commit does not fit
the region after the `Index` its change would write, every commit of that
size is refused at once; smaller ones are written. Once the `Index` does
not fit an empty region, commits that fit the rest of the head region are
written, and every commit that needs a change, and close, are refused
with "the Index of N bytes does not fit an empty region"; nothing is
written for them, no position is taken, and the file reads to its last
record. A writer open of such a file returns a writer whose commits are
refused the same way. The commit refusal's text gave the path twice
(`commit_ops` adds it to an `Error::Message`); neither message includes it
now.

Two more writer-open fixes came from the review's plausible items. The
walk back from the end of the log to the last commit with operations
(`last_synced_point`) did not step over a lost marker, so a lost marker
followed by an empty commit made the writer open return `Corrupt` on a
file a reader opens. No `ArchiveMut` call writes an empty commit (it is a
settle there), so only a caller of `LogWriter::commit` with no operations
reaches it. And the rewrite of the base's tail read the bytes from the
file a second time and wrote them without checking them; it now writes
them only if they still frame and check, so a page evicted after a failed
writeback between the open's read and the rewrite fails the open instead
of leaving a change whose `prev_end` names bytes the disk does not hold.

`run-seeds.sh` now names the layout on each seed line, sends the build's
diagnostics to stderr, exits 3 when the seed lines are not one per seed,
and takes `SIM_BIN` to run a copied binary. The review saw a shared
target directory between two worktrees give a stale binary that ignored
`SIM_LAYOUT` and reported every seed ok: cargo names the test binary by a
hash of its metadata, not its source, so both checkouts wrote
`dendro-f5eb397adb83f197` in one place. The linear comparison was redone
with separate target directories: main at 9d54918 built in its own
worktree and target directory, the two binaries compared (they differ),
and random, in-order, adversarial seeds 0..1000 run on each. With the
elapsed time and the layout tag removed, the 1,000 seed lines are
identical, the 43 violation lines are identical, and the same five seeds
fail on both (103, 249, 631, 770, 914). The run prints each failing seed
twice, once among the seed lines and once under "failures:"; counting
`FAILED` lines therefore doubles the failures, which is how the
`PrevEndPastMarker` count above was first given as 12.

The sweep again, on the final code: the test binary built once and
copied (`SIM_BIN`), `SIM_LAYOUT=regions`, `strict` on, 4 MiB regions,
three shards per configuration on a shared, loaded machine.

| Run | Seeds | Failed |
| --- | --- | --- |
| random, in-order, adversarial | 0..10000 | 0 |
| random, in-order, ext4 | 0..10000 | 0 |
| random, in-order, xfs | 0..10000 | 0 |
| punch, in-order, adversarial | 0..5000 | 0 |
| punch, in-order, ext4 | 0..5000 | 0 |
| punch, in-order, xfs | 0..5000 | 0 |
| random, out of order, adversarial | 0..3000 | 0 |
| random, out of order, ext4 | 0..3000 | 0 |
| random, out of order, xfs | 0..3000 | 0 |

54,000 seeds, each with one seed line naming `layout=regions`, no
failure of any oracle check, and `shrinks: 0` in every line. Seed 4557,
run alone in all nine configurations, passes in each. The positive
control, `PrevEndPastMarker` on random, in-order, adversarial seeds
0..1000, fails 9 seeds (188, 293, 310, 383, 417, 507, 512, 544, 649), each
with `verify` reporting that a region's log does not end at its
successor's `prev_end` (invariant 5); the set differs from the earlier
run's because the writer's calls changed.

Specification changes, both in §R6.4 and both writer rules this step's
code already followed: a writer open syncs the file's directory before it
reports any commit durable; and the regions a writer open frees exclude
those an `Index` in the base's log names (a part, or any reference it
holds), not only the parts it names. No model configuration covers
either.

### Follow-ups after step 4

The second review of step 4 left five findings that did not block the
merge. Each is below with its test; every test was seen red on the code
before its fix or under the mutation named.

`last_index_len` after a writer open. A writer open that continued after
`Closed` left `last_index_len` at 0, so a commit that fit an empty region
but not an empty region less the `Index` passed the first size check,
made a region change (header and `Index` written), and was refused only
then; a commit larger than a region was reported as not fitting "after its
opening Index of 0 bytes". The open now takes the length of the newest
`Index` record it reads. Test:
`after_a_writer_open_a_commit_that_does_not_fit_with_the_index_writes_nothing`
(a 3.5 MiB commit after a 1 MiB source, 4 MiB regions); before the fix the
file grew from 4,198,400 to 8,392,704 bytes.

The refusal at an opening `Index` is removed. In `region_commit`, `fits`
at a head region holding only its opening `Index` is the same inequality
as the check against an empty region less `last_index_len`, whenever
`last_index_len` is that `Index`'s length. Every path to that state sets
it: create, `complete_change`, and now the writer open (whose state after
`Closed` is not an opening `Index` anyway: `index_ends_log` is `None`
there). No state reaches the branch, so there is no test that fails
without it. The row for
`a_commit_that_does_not_fit_after_the_change_index_is_refused` in "Fixes
after review" is corrected: the retry it checks is refused by the earlier
check.

Invariant 7 in the simulation. `src/archive/v6/sim/harness.rs` now
checks, after each writer open and before each close of a region file:
the live counters the writer kept equal `Live::of_catalog` over the
records in the file (lengths, pins and the document flag of every record,
not only the totals); the newest `Index` gives each left head region the
`prev_end` that any header naming it as `prev_seq` gives; and each left
head region the catalog names keeps the `end` the first checked `Index`
gave it (cleared at a power loss, which can take back a change). The
reads go through the writer's own file inside `sched::quiet`, which takes
no scheduling point and draws no fault, so a run's schedule is the same
with the check as without it; on a linear file the check returns before
any read. The seed line now also prints `region_checks`,
`dead_writer_opens` and `create_interrupted` (before `layout=`).

The restored counter bug (`Live::insert` resetting a record's pins) was
not caught at first: 0 of 200 in-order, 1,000 out-of-order and 1,000
punch seeds (random or punch, adversarial). Reading the workload explained
it: every tick wrote one row, so no record held two pins, and the bug only
changes the pins of a record reached twice. On a region file every fourth
tick now writes two rows in one commit; the linear workload is unchanged.
With that, the restored bug fails 956 of 1,000 random, in-order,
adversarial seeds and 510 of 1,000 punch, in-order, adversarial seeds, each
with "the live counters kept ... differ from a rebuild from the catalog";
the same build without the mutation fails 0 of each.

The first version of the check also failed unmutated seeds, and each was
traced with `SIM_TRACE=1` and the writer's `REGIONS` lines:

1. Seed 63 (punch, in-order, adversarial), a writer bug: an injected `EIO`
   on the writer open's second read of the newest `Index`, the one that
   reads its `Regions` section, was ignored. The open went on without the
   `end` of region seq 1, whose successor's header had been freed, and
   the next `Index` gave seq 1 the `end` 0. By reading the code, the same
   failure also skipped the section's `high_seq` and, after the first fix
   above, `last_index_len`. The open now returns the error, as the scan of
   the base's log does since seeds 453 and 3301. Test:
   `a_writer_open_whose_read_of_the_newest_index_fails_returns_the_error`
   in `src/archive/v6/sim/directed.rs`, with a new hook,
   `SimFs::fail_read`, that fails one read with `EIO`; red with the read
   error ignored (the open succeeded and the next `Index` gave seq 1 the
   `end` 0).
2. Seed 65 (punch), not a writer bug as the specification stands: a
   header attempt at position 3 (seq 15) failed with `ENOSPC` with its
   header in the file, the retry at position 5 completed the change, and
   the tombstones that would free position 3 failed with `EIO`. A later
   writer open found seq 15's header and listed it in the `Regions`
   section as a head region with `end` 0. It has no successor and no log,
   and §R3 defines `end` only through a successor's `prev_end`.
3. Seed 928 (punch), also not a writer bug: region seq 1, which the
   catalog no longer named, was freed, its tombstone failed, and its
   successor's header was freed. Nothing in the file then gives its
   `end`, and the next writer open's section gives 0.

The check that a left head region has a non-zero `end` was replaced by the
comparison across `Index` records above, restricted to regions the
catalog names, which is what readers read; that comparison still fails
seed 63 under the code before its fix. I don't know whether §R3 should
give a header attempt left behind, or an unnamed region whose freeing
failed, an `end` (its `HEADER_BLOCK` offset, say); no reader reads either.

`run-seeds.sh` counts only seed lines that end in the tag of the layout
asked for (`layout=${SIM_LAYOUT:-linear}`, with `:` after it on a failing
seed's line) and exits 3 when they are not one per seed. With stand-in
binaries printing ten seed lines: untagged, exit 3 ("0 seed lines tagged
layout=regions for 10 seeds"); tagged `linear` under `SIM_LAYOUT=regions`,
exit 3; tagged `regions`, exit 0; one tagged `FAILED` line among them,
exit 1. The script before the change exited 0 on the untagged binary.

`compact` on a region file: run in
`compact_on_a_region_file_merges_and_does_not_rebase`
(`tests/compaction.rs`). It merged 10 segments to 3 and returned `Ok`;
`rebases`, `rebases_skipped` and `last_rebase_skipped` stayed 0 and
`None` and the file did not shrink, because the refused rebase is not
counted (`count_skipped_rebase` finds no counts on a region writer). The
doc comment of `compact` said such a failure is counted in
`rebases_skipped`; it now says what happens on a region file.

The step 4 mutations, run again (`DENDRO_REGION_MUTATION=<name>`,
filtered to `region_writer_tests`; with no mutation all 27 pass): the
same tests fail under each as in the table in "Fixes after review".

The sweep, on the code of this section: the test binary built once and
copied (`SIM_BIN`), `SIM_LAYOUT=regions`, `strict` on, 4 MiB regions,
four shards per configuration, two or three configurations at a time on a
shared, loaded machine. The binary was built before the last commits,
which change formatting, feature gates, documentation and a test outside
the library's test binary.

| Run | Seeds | Failed | Seeds with a dead writer's file opened | Seeds with the create interrupted |
| --- | --- | --- | --- | --- |
| random, in-order, adversarial | 0..10000 | 0 | 5,559 | 369 |
| random, in-order, ext4 | 0..10000 | 0 | 5,561 | 369 |
| random, in-order, xfs | 0..10000 | 0 | 5,561 | 369 |
| punch, in-order, adversarial | 0..5000 | 0 | 2,275 | 212 |
| punch, in-order, ext4 | 0..5000 | 0 | 2,277 | 212 |
| punch, in-order, xfs | 0..5000 | 0 | 2,277 | 212 |
| random, out of order, adversarial | 0..3000 | 0 | 1,716 | 110 |
| random, out of order, ext4 | 0..3000 | 0 | 1,712 | 110 |
| random, out of order, xfs | 0..3000 | 0 | 1,711 | 110 |

54,000 seeds, each with one seed line tagged `layout=regions` and
`shrinks: 0`, no failure of any oracle check (1 to 7), and 362,780
invariant 7 checks. The two counts come from counters in the harness, per
seed line: `dead_writer_opens` counts the reader opens of the file a
writer left when a kill or a power loss ended it (the check whose message
seed 4557 gave), and `create_interrupted` is set when a kill or power loss
came before the writer's first operation, during the create or the
settle after it. In seeds 0..99 (random, in-order, adversarial) they give
51 and 6. The earlier sample gave 47 and 6; a build without the two-row
ticks gives 57 and 6, and I don't know how the 47 was counted. Seed 4557,
run alone in all nine configurations, passes in each. The positive
control, `PrevEndPastMarker` on random, in-order, adversarial seeds
0..1000, fails 12 seeds (188, 293, 323, 324, 417, 512, 566, 649, 656, 725,
819, 877), with `verify` or a strict open reporting that a region's log
does not end where its successor's `prev_end` says; invariant 7 reports
none of them: by reading the code, the writer records a left region's
`end` from the `prev_end` it writes in the successor's header, so
`PrevEndPastMarker` moves both together.

The linear layout in the simulation is unchanged by this section: random,
in-order, adversarial seeds 0..1000 on a binary of main at c47bd32 (built
from an export of that commit with its own target directory) and on this
section's binary give 1,048 identical seed and violation lines once the
elapsed time and the three new fields are removed, and the same five
seeds fail on both (103, 249, 631, 770, 914, as before).

## Step 3, with parts: the readers read `Index` parts

The plan's step 3 left the reader's share of choice 11 for later: "With
parts: the `Parts` section, the merge of bitmaps and overlays and its
`Corrupt` cases, in open, refresh, `verify` and the fuzz targets." This
section is that share. The writer's share (moving entries into parts,
frozen entries, the rewrite rule, a cold region in the writer) is still
step 4's.

### What was built

- `src/archive/v6/region/parts.rs`: the `Parts` section (`0x8b`) and the
  bodies it names (`what` 0, a metadata map; `what` 1, `Segments`
  entries), the merge into the catalog an `Index` states (§R3.1), a cache
  of the bodies read keyed by log address, `(seq, offset)`, and an
  encoder, `parts::split` with `index::encode_index_with_parts`, that
  states a catalog over a set of parts: an entry of a part that the
  catalog no longer holds, or holds with another value, gets its `dead`
  bit and stays inline at its current value; a key of a metadata part
  the catalog lacks goes into `removed`, and a key whose value differs
  goes inline.
- Open (§R5 step 4) reads the parts of every `Index` in the base's log,
  the ones a later `Index` replaces included, each once: a body is read,
  checked by its CRC and decoded; the newest `Index`'s parts are merged,
  and an earlier `Index`'s are checked without a merge. What this costs
  is charged to a parts budget of its own (below, "Second round").
  The first version charged only reads, and a review found that forty
  names of one cached 1.9 MiB body opened, with forty copies. The second
  version charged every name its body's length, and a review found that
  a valid file with 40 `Index` records naming one 1.9 MiB part failed.
- Refresh (§R8.2 step 2) reads only parts its view has not read, each
  followed by a read of its region's header (§R8.3), and keeps the bodies
  for the next refresh. A part that is gone, does not check or does not
  merge opens the view again, and the open decides what to report. The
  bodies read and the checks count against an open's budget for the
  file's length, and past it the view opens again. The open a refresh
  makes starts from the view's bodies (below, "Second round").
- `verify` runs the open (`open_capped`), so it makes the open's part
  checks at both depths. At `Depth::Full` it also checks that each part
  is the one blob of a `Blobs` record in a cold region.
- `ArchiveMut::open_with_layout(.., Layout::Regions { .. })` refuses a
  file whose open read any part, with `UnsupportedFeature`: the writer
  keeps no part's region live (§R7.1), so it would free a cold region
  that an `Index` in its base's log names.
- The test writer of region files (`region/testing.rs`) writes parts as
  `Blobs` records of one blob in a cold region and names them in every
  later `Index` through the encoder above; `RegionFixture` gains
  `move_segments_to_part`, `move_metadata_to_part`, `unname_part`,
  `add_source_with_metadata` and `patch_metadata`.
- Fuzz seeds `parts`, `parts-dead` and `parts-region-change` in
  `fuzz/seeds/regions/`.

### The damage cases and their tests

Each is `Corrupt` with a message naming the rule, tested in
`src/archive/v6/region/parts_tests.rs`:

| case | spec | test |
|---|---|---|
| a part's `entries` differ from its body's | §R3.1 | `entries_that_differ_from_the_body_are_corrupt` |
| a segment in two parts | §R3.1 | `a_segment_in_two_parts_is_corrupt` |
| a segment in a part with its bit clear and inline | §R3.1 | `a_segment_in_a_part_and_inline_is_corrupt` |
| a source with two metadata parts | §R3.1 | `a_source_with_two_metadata_parts_is_corrupt` |
| a part larger than half a region | §R2.1 | `a_part_larger_than_half_a_region_is_corrupt` |
| a part that does not match its CRC | §R5 step 4 | `a_part_that_fails_its_crc_is_corrupt` |
| a `dead_len` other than 0 or `ceil(entries / 8)` | §R3.1 | `a_dead_bitmap_of_another_length_is_corrupt` |
| an entry of a stream `Streams` does not define | §R3.1 | `an_entry_of_an_undefined_stream_is_corrupt` |
| a part of a source `Sources` does not hold | not named; see below | `a_part_of_an_unknown_source_is_corrupt` |
| a body out of order, or with bytes after it | §R3.1, §R9 "its encoding" | `a_part_body_out_of_order_or_with_trailing_bytes_is_corrupt` |
| a part inside its region's header block | §R2.2 | `a_part_inside_a_header_block_is_corrupt` |
| two `Parts` sections | as for `Regions` | `a_parts_section_twice_is_corrupt` |
| a part named only by an earlier `Index` of the log, damaged | §R5 step 4 | `a_damaged_part_of_an_earlier_index_is_corrupt` |
| a part whose region holds another `seq`, at open | §R3, §R5 step 5 | `a_part_whose_region_holds_another_seq_is_corrupt_at_open` |

A `what` other than 0 and 1 is `UnsupportedFeature`, not `Corrupt`
(§R3.1, "What does not move"): `an_unknown_what_is_an_unsupported_feature`.

A part whose region now holds another `seq` is gone (§R3). At open it is
step 5's mismatch: the reader restarts, and two attempts on the same
vector report `Corrupt`; the test checks one restart, then `Corrupt`, for
the region freed and for it reused. At refresh it is §R8.3's "the refresh
opens again": `a_refresh_over_a_part_whose_region_was_freed_opens_again`
(the writer moved on; the open succeeds) and
`a_refresh_over_a_part_in_a_freed_region_reports_the_opens_corrupt` (the
file names a freed region; the open's `Corrupt`), both in
`src/archive/store/region_tests.rs`.

`a_refresh_reads_only_the_parts_it_has_not_read` counts reads by the
length of each part's body: a refresh over an `Index` naming the view's
two parts reads neither, and one over an `Index` naming them and a third
reads the third once.

`verify` has no part check the open does not make: §R9's list (each
part's CRC, its encoding, its `entries` against its body, its `dead`
length, no segment stated twice) is the open's, over the same `Index`es,
since the open reads every `Index` of the log. `verify_finds_a_damaged_part`
damages a part after the handle opened and finds it at `Quick` and
`Full`.

`a_catalog_with_parts_equals_the_one_stated_inline` compares the catalog
of a file whose `Index` names a metadata part and a `Segments` part with
that of a file stating the same content inline;
`dead_bits_and_removed_keys_state_the_changes` does the same after drops,
a replacement, a new segment and a `PatchMetadata`, before the next
`Index`, after it (checking its `dead` bits and `removed`) and after a
region change. Its `Index`es are padded with a skipped section to the
inline twin's length, so later records lie at the same log addresses.

### Not built

- §R8.3's extension of a view's vector: a part in a region whose `seq`
  the view's vector does not hold fails to decode, and the refresh opens
  again, as it did before for any `Index` naming such a region. Correct,
  at the cost of an open each time the writer opens a cold region for
  parts; the open takes the parts the view has read from its cache
  (`a_refresh_over_a_part_in_a_cold_region_opened_after_the_view_opens_again`).
- The writer's share (above), and the writer's live counting of part
  regions (§R7.1).
- The model: `spec/tla/README.md` lists `Index` parts under "What is
  abstracted away" ("an `Index` carries its catalog whole") and the crash
  rows about parts as not covered, while step 2 of the plan lists part
  liveness and "an open never brings back a dropped or replaced entry of
  a part" for the model. No TLA+ check covers this reader.

### Second round

A review of the first round found that a valid file failed to open, that
the open a refresh makes read every part again, that `verify` accepted a
part that is not a `Blobs` record, and that a dead entry of an undefined
stream was accepted. The five open questions about the spec were
decided; the sentences are in FORMAT-v6-regions §R2.1, §R3.1 and §R9.

**The parts budget.** §R6.5 writes an `Index` at every clean close and
§R6.4 step 3 goes on in the same region, so one head log can hold many
`Index` records naming the same parts. Charging every name its body's
length made a 4 MiB-region file of 8,392,704 bytes with one 1.9 MiB
metadata part open with 34 `Index` records and fail with 40 (the
reviewer's probe). The open now charges, against a budget of its own
(8 times the file's length plus 1 MiB, the search budget's formula) with
its own error text:

- each body read, its length, once per open (the cache keeps it);
- the `Index` the catalog is built from, each part's body length per
  name, since the merge copies the body (one body named by forty sources
  is still refused: `a_body_named_many_times_counts_against_the_budget`);
- each earlier `Index`, which is checked and not merged
  (`parts::check`): 16 bytes per entry of each `Segments` part it names,
  and nothing for a metadata part.

The work left per earlier `Index`: the decode of its meta (charged by
the log's own search budget), and per part named a cache lookup and a
located read of no bytes; per metadata part, a source lookup; per
`Segments` part, a walk of its entries with a stream lookup and, for a
live entry, a lookup inline and an insert into a set of
`(source_id, stream_id, seq)`, which the 16 bytes an entry bound. The
`Parts` section's names are in the meta, so a hostile `Index` that names
a body many times pays 37 bytes of meta per name against at most 16 bytes
per entry of the body; the budget bounds the total.

`a_head_log_of_many_index_records_naming_one_part_opens` writes 120
`Index` records after the metadata part in that file, and it opens.

Bound at the journal's 14-day sizing (arithmetic, not measured): about
30 parts of 1 MiB, so P = 30 MiB of bodies and about 414,000 entries at
76 bytes (72 for the entry, 4 for its `stream_id`); a file of about
1,629 regions of 8 MiB, F = 12.7 GiB, and a parts budget of about
102 GiB. The open spends P on reads and P on the newest merge, and
6.3 MiB on each earlier `Index` naming every part. The budget admits
about 16,500 `Index` records in a head log. A head region of 8 MiB holds
fewer: about 160 when every part has a dead entry (the dead bitmaps alone
are up to 52 KB an `Index`); with none, the `Regions` section of about
34 KB bounds it at about 245. With metadata parts only, an earlier
`Index` costs the parts budget nothing, and the log's search budget is
the bound.

**The open a refresh makes.** Every region change made the refresh open
the view again with an empty part cache, about 30 MiB re-read per reader
per region change at 14 days. The cache now keeps, with each body, its
`len`, `crc`, `what` and the nonce of the region header it was read
under; `reopen_region_view` passes the view's cache to the open
(`log::open_seeded`, `open_capped`'s `seed`). An attempt takes a body only
while its vector holds the body's region with that `seq` and nonce, and
the vector is read again after the attempt (§R5 step 6), so the region
held that use throughout. After the open the cache holds only the bodies
its log's `Index` records named. A refresh that takes a body from the
cache first reads the body's region header through `Mapped` (a located
read of no bytes; `check_headers`). Tests (counting reads by each body's
length): `the_open_a_refresh_makes_takes_the_parts_the_view_has_read`
(a region change whose `Index` names the view's two parts: each body
read 0 more times) and
`the_open_a_refresh_makes_reads_again_a_part_whose_region_was_reused`
(the cold region's header written again with its `seq` and a new nonce,
the same bytes at the same addresses: each body read once).
`a_refresh_over_a_part_whose_region_was_freed_opens_again` now reads 0
bytes of the new part: the refresh checks the header of the cached part's
region first, finds it freed, and opens again.

**`verify` and a part that is not a `Blobs` record.** The open accepts as
a part any range whose CRC matches, as §R5 step 4 says. `verify` at
`Depth::Full` now collects the one blob of each `Blobs` record with
`count` 1 that its walk of the cold regions reaches, and reports a part
the open read that is not one of them.
`verify_finds_a_part_that_is_not_a_blobs_record` names a WAL row's
payload in the head region as a metadata part: it merges at open, `Quick`
reports nothing, and `Full` reports the part.

**Other fixes.** `parts::check` looks up an entry's stream before its
`dead` bit (`a_dead_entry_of_an_undefined_stream_is_corrupt`). New tests:
`the_same_entry_twice_in_one_part_is_corrupt` (bits clear and set),
`set_identity_un_names_a_metadata_part`,
`a_refresh_past_its_parts_budget_opens_again_and_reports_it`,
`a_parts_section_in_a_linear_file_is_refused` (`MustUnderstand(139)`),
`a_refresh_over_a_part_in_a_cold_region_opened_after_the_view_opens_again`
and `an_open_reads_a_part_two_index_records_name_once`.

### Third round

A review of the second round found that a part whose dead entry names a
segment in a freed region made every fresh open `Corrupt`, that the
parts budget still refused valid files with `Segments` parts at
thousands of `Index` records in one head log, and that `verify` checked
one part per address.

**Dead entries are not resolved.** A part is immutable, so after
ordinary retention (the segment dropped, its `dead` bit set in the next
`Index`, its region freed, §R7.2) the part still holds the old
`(seq, offset)`. The decode resolved every entry's data and caller-index
`ref` through the header vector, before the `dead` bits were looked at,
so a fresh open, `verify` and a writer open failed; a handle with the
part cached kept working. §R5 step 5 covers "every `(seq, offset)` the
resulting catalog names", and a dead entry is not in it. A body is now
decoded with its `ref`s as stored (`parts::Loaded`, `parts::Entry`):
`seq` and file offset. `parts::check` resolves the `ref`s of each entry
live in the `Index` being read, and `parts::merge` resolves them again
as it inserts; a mismatch is step 5's (open: restart, then `Corrupt` on
an equal vector; refresh: open again). The order check, the check of an
entry stated twice in one body and the stream lookup still apply to dead
entries. The cache keeps the unresolved body, so a body taken from it
and one read again give the same result under a later `Index` and a
later vector. Tests (`region/parts_tests.rs` unless named):

- `a_dead_entry_naming_a_freed_region_is_not_resolved`: segments 1 and 2
  in head region A, a region change, segment 3, all three moved to a
  part, 1 and 2 dropped, an `Index` with their `dead` bits, a region
  change, A freed; and the same with A's position reused by a later
  region change. A fresh open, `open_bytes`, and `verify` at `Quick`
  and `Full` all see segment 3 alone, with no problem.
- `a_dead_entry_whose_caller_index_names_a_freed_region_is_not_resolved`:
  the same where the dead entry's data lies in a region in use and its
  caller-index `ref` alone names A.
- `a_live_entry_naming_a_freed_region_is_corrupt_after_one_restart`: the
  converse, with one restart counted.
- `a_refresh_over_dead_entries_naming_a_freed_region_succeeds`
  (`store/region_tests.rs`): a view opened before the part was written,
  and one opened with the part read, each refreshed after A is freed.
- The fuzz seed `parts-dead-freed` in `fuzz/seeds/regions/`.

Resolving dead entries too (the mutation) turns the first, second and
fourth red, and the compact seed test (`a_compact_region_image_reads_as_the_file`).

An entry can be live in an earlier `Index` of the base's log and dead in
a later one. Each `Index` is checked with the entries live in it, so an
earlier `Index` naming a live entry in a freed region still fails the
open, as an earlier `Index` naming such a region inline already did: the
decode of every `Index` in the log resolves its inline `ref`s. Main's
writer keeps every region an `Index` in the base head region's log names
inline: `index_seqs` in `writer/regions.rs` decodes each of them, and the
writer open frees only regions neither the catalog nor those `Index`
records name. The writer frees regions nowhere else outside held
positions. §R6.4 states this hold for a writer open; §R7.1 and §R7.2,
the general rules for freeing, state it only for parts.

**Equal `Index` records are checked once.** The open's walk of the
earlier `Index` records (`region_log`) and the refresh's step 2 skip an
`Index` whose `index::parts_check_key` equals one already checked in
that open or refresh. In this round the key was the `Sources`,
`Streams`, `Segments` and `Parts` sections with their codes and
lengths, on the claim that open and close cycles that change no segment
write those sections byte-equal. That claim is wrong: `Streams` holds
each stream's live-row summary, `rows_from`, `wal_floor` and `carry`,
and `Sources` holds metadata, the heartbeat and `complete`, so one
appended row or one patched key gives a new key. The fourth round below
builds the key from what `parts::check` reads. The meta is still
decoded, so its inline `ref`s are still resolved, under the log's
search budget.

`a_head_log_of_thousands_of_index_records_naming_a_large_segments_part_opens`:
8 MiB regions, one commit of 12,000 one-byte segments, all moved to a
part, 4,461 `Index` records in one head log (written by the test
writer's `write_indexes`, which splits the catalog once and writes what
`write_index` writes; the test compares two of each): opens, with
12,000 segments, through `log::open` and `open_bytes`. Without the skip
it fails with the parts budget's error. `an_earlier_index_with_the_same_parts_and_other_segments_is_checked`:
an earlier `Index` with the same `Parts` section as the one before it
and an inline `Segments` section that states a segment the part states
live is `Corrupt`; a key without the `Segments` section turns it red.
`a_refresh_over_equal_index_records_checks_their_parts_once`
(`store/region_tests.rs`): a refresh over 1,000 equal `Index` records
naming a part of 12,000 entries does not open again; without the
refresh's skip it does. `a_body_named_many_times_counts_against_the_budget`
still passes. `a_head_log_of_many_index_records_naming_one_part_opens`
now writes a `PatchMetadata` of another key before each of its 120
`Index` records: with equal records skipped, it no longer turned red
when an earlier `Index` is merged rather than checked, and now does
again.

The limit that remains (arithmetic, not measured): each distinct earlier
`Index` costs 16 bytes per `Segments` entry it names. With 12,000
entries (P about 828 KB of bodies, read once and merged once) in a file
of two 8 MiB regions (F about 16.8 MB, a budget of 8F + 1 MiB, about
135 MB), about 700 distinct earlier `Index` records fit. With the
fourth round's key, a record is distinct when its source ids, stream
ids, inline segment keys or `Parts` entries differ from every record
checked before it (since the fifth round, the keys a metadata part's
entry lists as `removed` are not compared): a head log in which about
700 cycles each change the segment set (a segment sealed or dropped) or
the parts the check reads is refused, and one in which cycles only
append rows, patch metadata or remove keys of a metadata part is not. The error now says that the parts cost
more than the budget to read, check and merge; it no longer says the
`Parts` sections name more bytes than the file holds, which is false
when the cost is repeated checks.

**`verify` checks every distinct part `ref`.** `PartCache` is keyed by
address, so two `Parts` entries at one address with another length or
CRC gave `verify` one check. The cache now records each `ref` `load` is
asked for since the open's seed (`PartCache::refs`), and `verify` at
`Depth::Full` checks each. `verify_checks_each_part_named_at_one_address`
names one 113-byte body as a metadata part and its first 73 bytes, which
decode as a `Segments` body of one dead entry, as a `Segments` part; the
first is a `Blobs` record's one blob and the second is not, and
`verify` reports one problem; with the old `refs` it reports none.

**Tests for two rules without one.**
`load_charges_each_body_it_reads_before_reading_it` (a body read is
charged its length before the read; a cached body nothing; a refused
charge stops with the cache empty) is red when `load` does not charge.
`verify_finds_a_part_that_shares_its_blobs_record` (a part that is one
of two blobs of a `Blobs` record in a cold region opens, `Quick` reports
nothing and `Full` one problem) is red when `verify` takes every blob
of a record as a part's.

### Fourth round

A review of the third round found the skip's key too wide. Its probe:
8 MiB regions, one `Segments` part of 12,000 entries, and cycles that
each append one WAL row and write an `Index` were refused with the
parts budget's error at 700 cycles; cycles that each patch one metadata
key, the same at 1,000.

**The key holds what the check reads.** `parts::resolve` loads each
part named by its `ref` and `what`, charges by the body's length or its
entry count, and `parts::check` reads, of the decoded `IndexMeta`:

- each part's `source_id`, looked up among the catalog's sources;
- each entry's `(source_id, stream_id)`, looked up among the source's
  streams;
- each live entry's `(source_id, stream_id, seq)`, looked up among the
  stream's inline segments;
- each part's `edits`: `entries` against the body's count, and the
  `dead` bits; and its body `ref` (address, length, CRC) and `what`,
  through `load` and the cache.

`index::parts_check_key` now takes the decoded `IndexMeta` and writes,
each list prefixed by its `u32` count: the source ids; the
`(source_id, stream_id)` pairs; the inline `(source_id, stream_id,
seq)` keys; and the `Parts` section as `parts::encode_section` writes
it with log addresses (`what`, `source_id`, the body's address, length
and CRC, the `removed` keys or `entries` and the `dead` bitmap). The
`removed` keys were a mistake: no check reads them, and each removal
gave a new key (corrected in the fifth round, below). Every field has a
fixed width or a length prefix, so two states never encode alike. The inline `ref`s are not in it: the decode of every `Index`
resolves them. Each item of the key is no longer than the meta bytes it
comes from (a source is at least 28 bytes of meta, a stream 12, an
inline segment more than 16, a part's `ref` 24 against 16 in the key),
and the counts are covered by the `Archive` section, so a key is no
larger than its meta and building it is linear in the meta; the set of
keys is no larger than the metas of the log. The open (`region_log` in
`log.rs`) and the refresh (step 2 in `store/mod.rs`) both use it.

Tests (`region/parts_tests.rs` unless named), each red at the third
round's key:

- `a_head_log_of_index_records_each_after_an_appended_row_opens`: the
  12,000-entry part and 1,000 cycles, each a WAL row appended and the row
  before it retired (so 1,000 records fit one 8 MiB head log), then an
  `Index`; opens by `log::open` and `open_bytes` with every segment.
- `a_head_log_of_index_records_each_after_a_metadata_patch_opens`: the
  same with each cycle patching one metadata key.
- `a_refresh_over_index_records_each_after_an_appended_row_succeeds` and
  `a_refresh_over_index_records_each_after_a_metadata_patch_succeeds`
  (`store/region_tests.rs`): a view opened with the part read, the same
  1,000 cycles, then a refresh that succeeds.

At the third round's key the four fail with the parts budget's error.
Tests of each part of the key, each an earlier `Index` that differs from
a valid one before it in one respect, `Corrupt`, and red when that part
of the key is dropped (its count with it):

- `an_earlier_index_differing_only_in_a_parts_entry_count_is_checked`:
  the `Parts` entry states 6 entries over a body of 5 (`Parts`).
- `an_earlier_index_differing_only_by_a_missing_stream_is_checked`:
  `Streams` lacks stream 2, which the part holds entries of (the stream
  pairs).
- `an_earlier_index_differing_only_by_a_missing_source_is_checked`:
  `Sources` lacks source 2, which has a metadata part and no stream
  (the source ids).
- `an_earlier_index_with_the_same_parts_and_other_segments_is_checked`,
  from the third round (the inline segment keys).

`a_body_named_many_times_counts_against_the_budget` still passes.

**The budget in the spec.** §R3.1 "Reading" now says that a reader may
refuse, as `Corrupt`, a file whose parts cost more to read, check and
merge than a limit it sets from the file's length, and gives this
reader's: eight times the file's length plus 1 MiB.

**Not built.** As in the earlier rounds: the writer's share of parts.

### Fifth round

A review of the fourth round found one field in the key that no check
reads: the `removed` keys of a metadata part's edits. Only `parts::merge`
reads them. Its probe: 8 MiB regions, a `Segments` part of 12,000
entries, a metadata part of 1,000 keys, and 1,000 cycles in one head log,
each removing one key and writing an `Index`, was refused with the parts
budget's error.

**The key.** `index::parts_check_key` no longer copies the `Parts`
section through `parts::encode_section`; it writes each entry's `what`,
`source_id`, the body's log address, length and CRC and, for a
`Segments` part, `entries` and the `dead` bitmap. A part's `what` says
which fields follow its `ref`, so the key still decodes to one state.
What reads each field:

- the source ids: `parts::check`'s lookup of each part's source
  (`catalog.sources.get(&p.source_id)`);
- the `(source_id, stream_id)` pairs: `check`'s lookup of each entry's
  stream (`source.streams.get(&stream_id)`);
- the inline `(source_id, stream_id, seq)` keys: `check`'s rule that a
  segment is stated once (`st.segments.contains_key(&seq)`);
- `what`: `check`'s match of the edits against the body's kind, and
  `PartCache::get` and `Loaded::decode` in `load`;
- `source_id`: `check`'s source lookup;
- the body's address, length and CRC: `load`'s read
  (`read_vec_at(p.body.offset, p.body.len)`), its CRC check and
  `PartCache::get`; the length is also what `Use::cost` charges a merge;
- `entries`: `check`'s comparison with the body's count;
- the `dead` bitmap: `check`'s `p.dead(i)`.

Tests (`region/parts_tests.rs` unless named):

- `a_head_log_of_index_records_each_after_a_metadata_part_key_removal_opens`
  and `a_refresh_over_index_records_each_after_a_metadata_part_key_removal_succeeds`
  (`store/region_tests.rs`): the reviewer's probe by open and by
  refresh; both fail with the parts budget's error at the fourth round's
  key. The open also checks that the merge removed every key.
- `refreshes_over_cycles` now asserts that the refresh read no `Index`
  of the meta's length again, as
  `a_refresh_over_equal_index_records_checks_their_parts_once` does: past
  the budget a refresh opens the view again, and that open succeeds, so
  the cycle tests passed without the refresh's skip. With the skip
  removed from the refresh only, the three refresh cycle tests are red.
- `a_refresh_checks_each_index_it_finds_after_a_valid_one`
  (`store/region_tests.rs`): a refresh finds a valid `Index` and then one
  whose `Segments` part states 6 entries over a body of 1, and is
  `Corrupt`; red when the refresh skips every `Index` after the first.
- One test for each id, address and bitmap field of the key, and for a
  `Segments` part's `entries`, each an earlier `Index` that differs from
  the one checked before it only in that field, `Corrupt`, and red with
  that field alone dropped from the key:
  `an_earlier_index_differing_only_in_a_source_id_is_checked` (the
  source ids), `…_in_a_stream_source_id_…` and `…_in_a_stream_id_…`
  (the two ids of a `(source_id, stream_id)` pair),
  `…_in_an_inline_segment_source_id_…`,
  `…_in_an_inline_segment_stream_id_…` and
  `…_in_an_inline_segment_seq_…` (the three of an inline key),
  `…_in_a_part_source_id_…`, `…_in_a_part_crc_…`,
  `…_in_a_part_address_…`, `…_in_a_part_length_…`,
  `…_in_a_parts_entry_count_…` (6 entries stated over a body of 5) and
  `…_in_the_dead_bits_…` (the bitmap's bytes, at the same length). Each
  keeps the five counts below: the entry-count test changes a part's
  `entries`, which is not one of them, and its part's bitmap is empty
  at both values. So each is red with only its field dropped; without
  `entries`, `a_refresh_checks_each_index_it_finds_after_a_valid_one` is
  red too. These tests name one part each, so a key that kept only the
  first part of the list passed them all:
  `…_in_its_second_parts_crc_…` names two parts, the second's CRC
  changed, and is red when the key walks only the first part (its count
  kept). A part's `what`, and each of the five counts (sources,
  streams, inline segments, parts, and a `dead` bitmap's length)
  dropped alone, turn no test red. Without the count of parts the key
  is still unambiguous: the parts are its last list, and each entry's
  length follows from its own bytes (a `what`, a source id and a ref of
  fixed width, then, for a `Segments` part, `entries` and the bitmap
  after its length). Without a `what` or one of the other four counts
  the key is ambiguous only between two `Index` records whose other
  fields line up byte for byte, one with a field the other lacks, and
  no test builds such a pair.

**The budget in the spec.** §R3.1's sentence on this reader's budget
read as if a merged `Index` also paid 16 bytes per entry; it now says
the budget charges each body read its length, each part merged its
body's length, and, for an `Index` whose parts are checked without
merging, 16 bytes per `Segments` entry.

**Not built.** As in the earlier rounds: the writer's share of parts.

## 2026-12-29: an `Index` in the base's log keeps the regions it names

**The contradiction.** An open decodes every `Index` in the base head
region's log and resolves every reference in each, with their parts
(FORMAT-v6-regions §R5 step 4, which now says so); a freed region that
an earlier `Index` there names makes the open `Corrupt`. The spec
disagreed with itself about keeping such regions. §R6.4 (what a writer
open frees) kept a region "named by an `Index` in the base's log (a part
it names, or any reference it holds)". §R7.1 said so only for parts, and
its live-byte count drops an item when an operation removes it. §R7.2
let a region be freed once its live count was 0 and its other conditions
held, none of which covered a region an earlier `Index` still
references. §R7.4 step 6 said "a victim that held no part reaches 0 at
once", and it was then freed. §R5 step 5 said "a log read to its end
names no item in a freed region", which holds only if such regions are
kept. Cleaning makes the case common: the base's opening `Index` names
every item live at the last region change, and a victim is never the
base, so its items were written before that `Index` unless it is a cold
region written to since (the open cold region stays open across region
changes). (Cleaning's step 1 `Index` also names a head
victim's items, but step 1 writes one only when no `Index` after the
victim is durable, and the base's opening `Index` is.)

The writer of step 4 already followed §R6.4: `index_seqs` in
`src/archive/v6/writer/regions.rs` collects the regions every `Index`
in the base's log names (inline references and `LiveRecords`; that
writer writes no parts and refuses a file that has them), and a writer
open frees none of them. There is no cleaner yet.

**The decision (owner, 2026-12-29).** Tighten the spec: the writer
keeps every region that an `Index` in the base head region's log names,
for inline references as well as parts. The reader is not loosened.
§R7.2 now states it once as a condition for freeing, *the `Index`
hold*, and §R5 steps 4 and 5, §R6.3, §R6.4, §R7.1, §R7.4, §R9, §R10 and
§R12 refer to it. §R7.1 keeps the live-byte count apart from it: a
region can hold no live byte and still be kept. A dead entry of a part
is not a reference the `Index` holds, so §R3.1's sentence that a dead
entry's region may be freed stands.

Two consequences changed other text. §R10's shipping floor: the record
that frees a region is now the latest of those that apply: the commit
that removed its last live item; the opening `Index` of the region
change that ended the hold; and, for a head region, the opening `Index`
of the next head region. With the old floor, an uploader could delete a
region's objects while the newest shipped head's `Index` still named
it, and a restore from that point is `Corrupt`. The old floor also left
out a head region that was left: a commit that retires the head's last
live row ships, the writer changes to the next head, whose `Index` is
durable on the host but not shipped, the left head's objects are
deleted, and a host lost then leaves the bucket with no newest head. A
head whose commits were all `Beat` or `PatchMetadata` never held a live
item, so only the next head's `Index` frees it. A writer open with an
uploader also waits, for a region whose hold its own region change
ended, until that change's opening `Index` has shipped. §R5 step 5: a `MoveBlobs` in the base's
log can name a cold region that a later operation in the same log
emptied, which no `Index` names and §R7.2 frees, so step 5 now says the
claim for the catalog and for each `Index`, and that an open does not
resolve a `MoveBlobs`'s `to` when it applies it. A `MoveBlobs` is not
added to the hold: that is a wider rule than the decision.

**Not taken: loosen the reader.** A reader could resolve only the
references of the catalog it ends with, and skip or tolerate a freed
region named only by an earlier `Index`. That keeps the old §R7.4 (a
victim without parts freed at once) but gives up §R5 step 4's check of
every `Index` in the log, which is how an open finds a damaged earlier
`Index` or part, and it changes the readers that main already has.

**The cost.** A region that such an `Index` names is freed only after
a region change whose new `Index` no longer names it. Most cleaning
victims are such regions, so they stay allocated, in use, until then;
so do regions that retention empties. The figures for this design (the
1.18 times live bytes at 8 MiB and F = 1.2, the burst sizes behind §R5
step 6's restart limit of eight) come from `regionmodel.rs`, which
frees a region as soon as nothing in it is live. Under the hold, frees
collect and come together after a region change, so allocated bytes
and bursts can be larger. That is not measured.

**Open.** None of these is settled here. (Cleaning's loop, listed here
first, is settled in the 2026-12-30 section below.)

- *A victim the hold may never release.* Cleaning does not restate a
  stream's `rows_from` record (its newest `ResetStream`) or its `carry`
  record when that record holds no live row, and an `Index` names both
  (`catalog_seqs` in `src/archive/v6/writer/regions.rs`, and
  `space::all_pins` in `src/archive/v6/space.rs`). A victim that
  holds one is named by every later `Index` while the stream keeps it,
  so no region change ends the hold; §R7.1 also lists both records as
  live (wrong for `carry`: corrected in the 2026-12-30 section). §R7.4
  step 6 now says so and does not say what frees it.
- *A full volume.* A writer whose head is full, with no free region and
  growth failing, cannot start the region change that would end the
  hold, so the regions only the hold keeps are not freed (§R7.6, "A
  writer stuck by the `Index` hold"). Recovery is free space outside
  the file. A cleaning that needs a new cold region allocates before
  anything it cleans is freed.
- *Restart bursts and the size figures,* above: not measured under the
  hold.

## 2026-12-30: how cleaning's loop counts a region that waits

**The question.** §R7.4's loop cleans while the bytes of regions in use
exceed F times the live bytes, counting each region in use from its
start to the end of what is written in it. Under the `Index` hold
(2026-12-29, above) most victims, and the regions retention empties,
stay in use until the next region change. Counted whole, a victim does
not lower bytes in use when it is cleaned, so a pass goes on to clean
every region that is at most half live. Step 6 said a victim that held
parts counts "at its parts' bytes", and left a victim without parts
undecided.

**The decision (owner, 2026-12-30).** For the loop's test only, a
region that waits counts as already freed: at the bytes of its parts
that §R7.1 counts as live, and at nothing when it holds none.
`in_use_bytes` (§R7.7) and §R7.5's bound still count it whole, so the
space is not hidden. The cost accepted: the file can stay above F times
the live bytes, by up to what the waiting regions hold, until they are
freed: for a region the hold keeps, at the first region change whose
new `Index` does not name it.

The spec now defines *waits* once in §R7.4, for both the test and the
candidates. A closed region (one in use that is not the base, the region
of a change in progress or the open cold region) waits while this handle
has cleaned it in its current use, under its present `seq` (steps 2 to 5
done and their commits synced), or while its live-byte count is 0,
whatever made it so. The second covers a region retention emptied, one
emptied by a seal, carry or move, and a head region whose commits added
no live item. It also covers a region with a count of 0 that waits on
§R7.2's conditions other than the hold (the full sync, an uploader's
shipping); these too count at nothing, since the definition does not ask
what the region waits for. Cleaning them would move nothing.

"While", not "until it is freed": a region with a count of 0 can gain
live bytes. A cold region can fill and close before the `MoveBlobs` or
`Index` that names its blobs or parts is written, and a writer open can
adopt a failed `MoveBlobs`. Once named, such a region no longer waits by
its count. And "this handle": nothing on disk says that a region was
cleaned, and a writer open rebuilds the counts from the catalog. After
an open, a region an earlier handle cleaned waits only if its count is
0; otherwise it is treated like any other closed region, and is a
candidate again if the definition says so. Cleaning it again moves
nothing it need not: a victim that holds only a `rows_from` record, or
only old parts, has nothing for steps 2 to 5 to restate (step 5 writes
again only the parts the newest `Index` names). And "in its current
use": a region is a position, reused after it is freed (§R2.1, §R7.3).
Without the `seq`, a region that this handle cleaned, freed, used again
and closed would wait for ever and count at nothing. The new use's
header has a new `seq` (§R2.2), so the earlier cleaning no longer
applies.

Rejected for the definition: defining *waits* by a region's content (no
live item but parts the newest `Index` does not name, and records with
no live row). It survives a reopen, but needs per-record detail for
regions not being cleaned, which §R7.1 avoids.

What the spec changed with it:

- §R7.4: the loop's paragraph defines the candidates, *waits*, and the
  two sums the test compares. A region that step 2 leaves uncleaned
  (a stream whose carry does not fit an empty region) is not a
  candidate again in the same pass; without that, it still qualifies,
  still has the fewest live bytes, and the loop picks it for ever. A
  region that holds a blob or part the writer is still to name is not a
  candidate either: its live items are not all known, and step 5 could
  not tell which of its parts to write again.
- §R7.4 step 5 writes again only the parts the newest `Index` names.
  After a clean close and a reopen, a victim's old part is still named
  by the base's opening `Index` and counts as live, so the victim is a
  candidate again; writing that part's live entries again would state
  segments the newest `Index` already states, which §R3.1 makes
  `Corrupt`.
- §R7.4 step 6's last sentence, which said how a victim without parts
  counts "is not decided".
- §R7.5's bound is stated at the end of a cleaning pass that did not
  stop on a failure. Its closed regions are those that do not wait,
  that step 2 did not leave, and that hold nothing still to be named.
  A pass that ends with the test holding leaves them at most F times
  the live bytes (the test counts each of them whole); one that ends
  with no candidate leaves each more than half live, at most 2 times.
  So at most max(F, 2). Between passes they can hold more. Outside the
  count are also what a failed or withheld punch leaves allocated
  (§R7.3, §R7.6).
- §R7.7 says `in_use_bytes` counts a waiting region whole. The writer
  of step 4 does so for head regions: `region_stats` in
  `src/archive/v6/writer/regions.rs` sums, over every region it has not
  freed, the bytes from the region's start to the end of its log for a
  head region, and the header block for a cold region; the writer
  writes no cold region today.

**Corrections found on the way.**

- *A `carry` record is not live by itself.* §R7.1 listed `rows_from`
  and `carry` records as live items. FORMAT-v6 §8.1 and §10.4 say that
  `Streams.carry` does not keep its record live; the record is live
  while it holds a live row, like any record. The writer's counter
  agrees (`stream_pins` in `src/archive/v6/space.rs` leaves `carry`
  out). The `Index` hold does include it (`catalog_seqs` in
  `regions.rs`). So a victim that holds only a `carry` record with no
  live row has a count of 0 once its old parts are dropped, and waits
  by its count; one that holds a `rows_from` record keeps a count above
  0.
- *A cold region whose blobs or parts are not yet named.* §R7.2's
  conditions let such a region be freed: it can be closed with a count
  of 0, named by no `Index` and no failed record. Punching it would
  leave the `MoveBlobs` or `Index` that names it naming a punched
  region, which is `Corrupt`. §R7.2 now keeps a region that holds a
  blob or part the writer is still to name. The
  paragraphs on a failed `Blobs` or part write now refer to §R7.2's
  conditions rather than list two of them.
- *When a blob or part stops being still to name.* Nothing said so for
  a cleaning that stops part-way. If one `Blobs` record synced and the
  next failed, with no `MoveBlobs` written, the first record would keep
  its region for the life of the handle. If a victim holds two parts and
  the copy of the first synced while the second failed, the next pass
  writes the first again; were both copies named, a segment would be
  stated twice, which is `Corrupt` (§R3.1). §R7.4 now says that when a
  cleaning stops, what this cleaning of the victim synced is no longer
  still to name, unless a committed `MoveBlobs` names it; the same for
  the other parts of a failed attempt at an `Index`. Those copies are
  dead bytes, and a later cleaning or the next attempt writes what it
  needs again. The new parts of victims already cleaned are kept: the
  next `Index` names them, or drops them as §R3.1 says. A header or
  `Index` retry whose parts did not fail keeps its parts (§R6.3).
  §R7.2's condition refers to this. The condition is argued, not
  model-checked. `spec/tla/Regions.tla` keeps a part still to name
  (`w.pq`) only in the open cold region: when that region closes
  (`CloseCold`, or a failed cold sync or `MoveBlobs`), `Unpend` stops
  naming the part and names the part it replaced again, and copies no
  `MoveBlobs` names are given up. So no run has a closed region kept
  for a blob or part still to name.
- *What stops a cleaning.* The paragraph listed a failed `Blobs` write
  or sync and a failed `MoveBlobs` commit. A failed commit of step 2 or
  4, and a failed part of step 5, stop it as well; the victim then keeps
  what no synced commit moved and does not count as cleaned. Nor did the
  text say that the pass ends there. The victim is still the candidate
  with the fewest live bytes, so on a full volume the loop would have
  chosen it again and failed again, without end: no commit fails, so the
  dropped-tick limit does not count it. The pass now ends with the
  failure, and the next one starts after a later commit's sync.
- *Regions left allocated by a kill.* A writer killed after a
  tombstone's sync and before its punch leaves a free region allocated
  whole, and the next writer open does not punch it: it takes only
  headers that are not tombstones (§R6.4), and `writer/regions.rs`
  inserts every other position into the free set as already punched.
  The same holds for a left region's zeros when the writer is killed
  before §R6.3 step 4. §R7.5 lists this among what its count leaves
  out, with a failed punch and one withheld after `ENOSPC`.
- *Smaller.* Step 6 defines a victim's *old parts* once (every part it
  holds that §R7.1 counts as live, whether or not step 5 wrote it
  again). §R7.5 speaks of a waiting region that holds a `rows_from` or
  `carry` record, not a victim: any region with a count of 0 can hold a
  `carry` record with no live row. Two rows of §R12 refer to §R7.2's
  conditions rather than list two of them.

**A victim that holds a `rows_from` or `carry` record.** Step 6 says
such a victim may wait for many region changes, or never be freed. Under
the decision the loop counts it at nothing once its old parts are
dropped, while its region stays allocated whole. A `rows_from` record's
bytes count among the live bytes; a `carry` record's do not when it
holds no live row (the correction above). So the file can stay above F
times the live bytes by one region for each such victim, for as long as
its stream keeps the record; the same for a region with a count of 0
that holds a `carry` record with no live row. Such regions are at most
as many as those records, at most two per stream (FORMAT-v6 §4.1's
`Streams` holds an optional `rows_from` and an optional `carry`). What
frees such a victim is still open (the 2026-12-29 section's second
item).

**Not taken: end a pass with an early region change.** Changing the
head region when a pass ends would end the hold for the pass's victims
at once, once the new `Index` is durable. It gives up the rest of the
head region and writes an extra `Index` per pass.

**Not taken: count a waiting region whole.** The test would then not
fall when a victim is cleaned, and a pass would clean every region that
is at most half live, moving live bytes it need not move.

**Not measured.** None of the three has been measured. The size figures
(1.18 times the live bytes at 8 MiB and F = 1.2) come from
`regionmodel.rs`, which frees a region as soon as nothing in it is live,
so they include no region that waits, under any of the three.

**Open.**

- A cold region whose live items are only parts with every entry dead
  still counts them as live (§R7.1: a part counts whole while an `Index`
  in the base's log names it), so its live-byte count is not 0 and it
  does not wait by the definition, though it waits for the region change
  whose `Index` no longer names those parts (§R3.1). The test counts it
  whole, its dead `Blobs` records included; if at most half of it is
  live, it is a candidate while the test fails, and cleaning it (which
  writes no part again, step 5) makes it wait. One reading of "a region
  retention emptied" counts it at its parts' bytes; the spec's
  definition counts it whole.

## Step 4, with parts: the writer writes `Index` parts

**What was built.** The region writer (`src/archive/v6/writer/regions.rs`
and its submodule `regions/parts.rs`) now moves entries out of an
`Index` whose inline size would exceed T = min(`region_bytes`/4, 2 MiB)
(FORMAT-v6-regions §R3.1):

- *Where parts go.* One open cold region at a time (§R2.6). Its header,
  `Role::Cold` with `head_seq` the newest head region's, is synced before
  any record in it. Each part is a `Blobs` record of its own with
  `count` 1, and the whole record must fit half a region. A cold region
  that cannot take the next record is closed and another opened.
- *What moves.* Before each `Index` (a region change's opening `Index`,
  an in-region `Index`, the close's), `plan` adds parts until the
  inline size plus a 64-byte margin is at most T or nothing more can
  move. Segments first: the source of the oldest inline entry by
  `last_ts`, its entries oldest first, up to 1 MiB of entry bytes per
  part (a writer constant). Then metadata, largest first, for a source
  whose metadata is not in a part. The parts are synced before the
  `Index` that names them; at a region change, before the new header.
- *Frozen entries.* `split` (in `src/archive/v6/region/parts.rs`)
  computes, per §R3.1's table, each part's `dead` bits (dropped,
  replaced, merged by a compaction), the inline replacements, the
  metadata overlay with `removed` keys. After `SetIdentity` the
  source's metadata part is no longer named. Labels, origin, `complete`
  and the heartbeat fields are never in a part.
- *The rewrite rule.* A part all dead is not named again. A `Segments`
  part with dead entries outside its dead prefix at least half its
  entries, or a metadata part with its removed and overlaid bytes more
  than half its body, is dropped, and its live entries return inline,
  to move again only if the `Index` would still exceed T. A segment
  stated twice (inline and in a part, or in two parts) is `Corrupt` at
  open, so a part's entries are inline only once it is dropped.
- *Keeping regions.* The owner decision of 2026-12-29: every region an
  `Index` in the base region's log names, by an inline reference or a
  part, stays in use until the next region change. `index_names`
  (replacing `index_seqs`) reads every `Index` of the base's log and
  counts the regions of its parts and of their live entries. The live
  counters (§R7.1) count each named part's record whole
  (`Live::set_parts`). Parts synced but not yet named keep their cold
  region, open or closed, until the `Index` is written or the parts are
  given up (§R7.2's new condition). A part write or sync that fails
  gives up that attempt's parts: the cold region is closed and its
  parts are dead bytes; the next attempt writes what it needs again. A
  failed `Index` keeps its parts for the retry, and after a failed
  header the retry (§R6.3 step 2) writes no new part.
- *Freeing.* `free_unkept_cold` frees, after a full sync, the closed
  cold regions that nothing above keeps: when a region change
  completes, and when a cold region closes. Head regions are still not
  freed while the writer runs.
- *Writer open.* A file whose `Index` names parts is adopted: the
  writer reads the newest `Index`'s parts and holds them, and drops the
  metadata part of a source with a `SetIdentity` after that `Index`.
  The refusal and its test `a_writer_refuses_a_file_with_parts` are
  gone. A failed read of the base's `Index` records fails the open:
  without them the writer cannot tell which regions to keep (seen in
  simulation seeds 3 and 10, where the live counters missed a part's
  record after an injected `EIO`).
- *Room.* A commit is refused when it does not fit an empty region
  beside the next `Index`. When the last `Index` written does not leave
  room, the next one is planned with its parts moved, and its length is
  used instead (`room_empty` in `region_commit`).

**Directed tests.** `src/archive/store/region_parts_tests.rs` (20 tests,
through `ArchiveMut` and its `LogWriter`, T and the part size set small
by a thread-local), and `src/archive/v6/sim/directed_parts.rs` (6 tests
on the simulated filesystem, each followed by power losses and a full
verify, with T = 6 KiB and 1 KiB parts):

| Case | Test |
|---|---|
| Moving entries; acceptance at default T, 66,001 segments | `an_index_over_t_moves_segments_into_parts`, `a_recording_whose_index_outgrows_a_region_stays_writable` |
| Same catalog as without parts after each reopen | `the_catalog_after_each_reopen_is_that_of_a_file_without_parts` |
| Frozen rows 1 to 6 | `a_dropped_segment_of_a_part_has_its_dead_bit_set`, `a_replaced_segment_of_a_part_is_dead_there_and_inline`, `a_compactions_merged_segment_goes_inline_and_its_inputs_die`, `patched_metadata_of_a_part_is_an_overlay_and_removed_keys`, `set_identity_stops_naming_the_metadata_part`, `labels_origin_complete_and_beats_leave_the_parts_alone` |
| Rewrite with and without a dead prefix | `a_part_dying_from_its_old_end_is_named_until_it_dies_whole`, `a_part_half_dead_inside_is_rewritten` |
| §R12: parts synced, `Index` not durable | `parts_synced_before_an_index_that_never_lands`; sim `parts_synced_whose_index_never_landed_then_a_power_loss` |
| §R12: in-region `Index` naming parts fails and persists | `an_index_naming_parts_that_failed_and_persisted_keeps_them`; sim `an_index_naming_parts_failed_persisted_then_a_kill_and_a_power_loss` |
| §R12: change, parts and header synced, `Index` not | `a_change_whose_index_did_not_land_leaves_its_parts_dead`; sim `a_writer_open_completes_a_change_beside_the_parts_region_then_a_power_loss` (not in the model) |
| §R12: change, failed `Index` persisted | `a_change_whose_failed_index_landed_keeps_its_parts`; sim `a_change_whose_failed_index_persisted_then_a_kill_and_a_power_loss` |
| §R12: part rewritten, old region not yet freed | `a_rewritten_parts_region_is_kept_until_the_next_region_change`; sim `an_open_of_a_file_whose_parts_were_just_rewritten` (not in the model) |
| §R12: segment of a part dropped after the newest `Index` | `a_segment_of_a_part_dropped_after_the_newest_index`; sim `a_segment_of_a_part_dropped_after_the_newest_index_then_a_power_loss` |
| A writer open keeps a region only an earlier `Index` names (inline) | `a_writer_open_keeps_a_region_only_an_earlier_index_names` |
| A closed cold region with unnamed parts is kept | `a_closed_cold_region_with_unnamed_parts_is_kept` |
| A commit near the limit | `a_commit_that_fits_beside_the_next_index_is_taken` |

**Mutations.** Each is a variant of `Mutation` in `regions.rs`, set by
`DENDRO_REGION_MUTATION=<variant>` on the test binary. What each was
seen to fail:

| Mutation | What it breaks | Red |
|---|---|---|
| `IndexSeqsIgnoreParts` | `index_names` leaves out the parts' regions and their live entries' | most part tests, the four §R12 fault tests and all six sim cases (the reader's "no region at position 1 holds that seq") |
| `OpenKeepsCatalogOnly` | a writer open keeps only what the newest catalog names | `a_writer_open_keeps_a_region_only_an_earlier_index_names`, the §R12 tests, all six sim cases |
| `UnnamedPartsFree` | a closed cold region with unnamed parts is freed | `a_closed_cold_region_with_unnamed_parts_is_kept` (it panics in a destructor, which aborts the test process); no sim case and no seed of 0..200 |
| `FreeDroppedPartAtOnce` | a dropped part's region is freed before the region change | `a_rewritten_parts_region_is_kept_until_the_next_region_change`, sim `an_open_of_a_file_whose_parts_were_just_rewritten` |
| `PartsNotSynced` | parts are written but not synced | sim `parts_are_durable_before_the_index_that_names_them` (second round, below). No store test, since a real filesystem does not lose unsynced writes. No seed of 0..200 at the second round's final code commit; the first round's count, seed 105 alone, was wrong (the review found 0..200 passing and 505 and 598 failing) |
| `NoDeadBits` | no `dead` bits and no `removed` keys | rows 1 to 4, the dropped-after-newest-`Index` tests, the catalog-equality test, 24 of seeds 0..200 at the second round's final code commit (the first round's 26 was wrong: the review counted 25) |
| `NoDeadPrefix` | the rewrite rule counts the dead prefix | `a_part_dying_from_its_old_end_is_named_until_it_dies_whole` |
| `NoRewrite` | no part is ever dropped | both rewrite tests |
| `IdentityKeepsPart` | `SetIdentity` keeps naming the metadata part | `set_identity_stops_naming_the_metadata_part` |
| `SourceOpsDropPart` | labels, origin, `complete` and beats drop the metadata part | `labels_origin_complete_and_beats_leave_the_parts_alone` |
| `OpenDropsParts` | a writer open holds no part | five store tests, four sim cases |
| `RoomFromNewestIndex` | the room of an empty region uses the last `Index` only | `a_commit_that_fits_beside_the_next_index_is_taken` |

**The simulation.** For the regions layout the writer task sets T = 400
bytes, 200-byte parts and 4 KiB cold regions (`SIM_PARTS` in
`src/archive/v6/sim/harness.rs`). The regions mix gains `DeleteSegment`
in place of `Rebase` (which a region writer refuses), so that parts die
and are rewritten; the linear mix is unchanged. Each seed line prints
`parts=[written, rewritten, died, cold regions freed]`. The live
counters' check (invariant 7) compares against a rebuild that counts
part records.

`SIM_IN_ORDER=1 SIM_LAYOUT=regions run-seeds.sh adversarial 0 1000 4`
exits 0: all 1000 seeds pass. Of them, 984 wrote a part, 49 rewrote one
(the rewrite rule dropped a part with live entries), 791 stopped naming
a part all of whose entries had died, and 573 freed a cold region. The
linear sweep over the same range, with `SIM_IN_ORDER=1`, fails only on
seeds 180 and 697, as before this work.

**A fix outside parts: the tail a writer open writes again.** The first
regions sweep failed on seed 809 alone: verify found the log of a head
region ending 1208 bytes before the `prev_end` its successor named. A
commit was synced and its marker written after it; the next commit's
sync failed and dropped both writes; the writer was killed. The writer
open wrote the base's tail again (§R6.4 step 2) from the last commit,
not from the marker before it, so the power loss that followed lost the
marker, and the log stopped there. §R6.4 step 2 says to write every
record after the last commit with operations that a record follows, the
marker included; the linear writer already does
(`a_marker_before_a_record_whose_sync_failed_survives_the_next_writers_open`).
`last_synced_point` in `writer/regions.rs` now starts the tail at the
first of the markers just before the last record, stopping at the
region's first record. Test:
`a_marker_before_a_region_record_whose_sync_failed_survives_the_next_writers_open`
in `src/archive/v6/sim/directed.rs`, red under the mutation
`TailFromLastRecord` (verify: `LostSyncMarker`); seed 809 under the
same mutation fails with its original violation. Without the mutation
the seed takes another schedule (the walk back adds reads), so its pass
alone shows nothing.

**Decisions on the first round's open questions** (after the first
review):

- *How much moves.* Kept: whole parts of up to 1 MiB of entry bytes, so
  an `Index` can end well under T, and entries that return inline when
  their part is rewritten move again only if the `Index` would still
  exceed T.
- *Order at a writer open.* Kept: a writer open that completes a change
  in progress writes its parts before it takes the change's position, so
  that the cold region cannot take that position. A crash between them
  leaves parts named by nothing, freed by the next open.
- *The margin.* Kept. `plan` keeps 64 bytes (`INDEX_SLACK`) under T.
  `index_len` returns the whole record's length, framing included; the
  margin is for what a region change's `Index` holds beyond the one
  measured with the base as the head: the `Regions` entries of the new
  head region and of a cold region opened after planning.
- *Head regions while the writer runs.* Right for this change: only
  cold regions are freed while the writer runs; a head region whose
  count reaches 0 waits for a writer open. Freeing them belongs to
  cleaning (plan step 5).

§R7.7's note above that "the writer writes no cold region today" no
longer holds: `region_stats` counts a cold region to the end of what is
written in it.

### Second round: the review's findings

A review of the first round's code reproduced five defects, each with a
scenario test of its own. They are fixed as follows.

- *A file nothing could open.* An open charges each `Index` of the
  base's log for checking its parts (16 bytes per `Segments` entry),
  and each part body for reading and merging, against eight times the
  file's length plus 1 MiB (§R3.1, "Reading"). The writer wrote an
  in-region `Index` whatever that cost: a small inline `Index` over
  large parts, rewritten at each open-commit-close cycle, made the file
  `Corrupt` for every open after 177 cycles at 4 MiB regions and 214 at
  8 MiB, in the review's runs. The writer now keeps the cost as the
  reader charges it (`Regions::parts_cost_with`: each part record named
  by an `Index` of the log counted twice, once read and once merged, its
  whole record standing for its body, plus each `Index`'s check through
  the reader's `CHECK_ENTRY_BYTES`), reads it from the base's log at a writer open
  (`index_names` sums `Use::Check.cost` over the log's `Index` records),
  and changes region before an in-region `Index` would take it past
  half the reader's limit (`log::search_budget`). The rule is in §R3.1's
  "The writer" list. A region change's own `Index` is not checked
  against it: its log holds only it, and its parts lie in the file, so
  its cost is at most about two and a half times the file's length
  (derived from the encodings, not measured).
- *A lost marker after a failed parts sync.* `region_write_index`
  returned the error of a failed parts sync and stayed in the head
  region, whose owed marker, written and not synced, the failed sync may
  have dropped; the next commit went after it, and after a power loss
  `verify` reported `LostSyncMarker`. Every sync of the file whose
  failure the writer survives now goes through `file_sync_failed`, which
  leaves the head region (§R6.4) when it holds bytes past its last
  record whose sync returned. That covers the parts' sync, a cold
  region's header sync, and `full_sync` (the sync before
  `free_unkept_cold`'s frees and `free_positions`' punches, and a writer
  open's). The others, read and not changed: a region change's header
  and `Index` syncs already leave the region (a change is in progress);
  `rewrite_tail` at open fails the open; `region_sync_if_due` already
  left. A writer open whose full sync fails before its frees now defers
  them to the next completed change (`free_after_full_sync`) instead of
  freeing: a tombstone must follow the durable commits that removed the
  region's items (§R7.2, §R7.3). This last change was read, not shown to
  fail.
- *Cold-region failures and the cap.* A failed cold header held its
  position and a failed part closed the cold region, and neither
  counted toward §R6.3's cap: 12 failed attempts used 12 regions. A cold
  region is opened the same way as a head region (§R6.3, last
  paragraph), so a failed cold header's position now counts once, when
  it becomes held, and a cold region closed after a failed part write or
  sync counts as a region left after a failure (and in
  `regions_abandoned`). Past the limit the writer stops with the last
  error, as `change_at` does.
- *Small maps grew the `Index`.* `next_part` moved any non-empty
  metadata map, though a `Parts` entry (33 bytes) can take more than the
  map: 2,000 sources with about 1,980 bytes of labels each, at 4 MiB
  regions, refused a source and rows with parts that they took without.
  `plan` now takes a new part only when the `Index` naming it is
  shorter, passing over a source whose part does not shorten it, and
  `next_part` offers no map whose bytes inline are no more than its
  `Parts` entry. A `Segments` part of one entry always shortens the
  `Index`: a segment's inline entry is longer than its `Parts` entry
  (60 one-entry parts: 2,632 bytes against 6,728 without parts). The
  rule is in §R3.1's "The writer" list. `prepare_parts` also refuses an
  `Index` that as planned (plus the margin) does not fit an empty region
  beside a marker, before any part is written; `change_at` still
  measures the record itself.
- *Two failure rules without a test.* A failed part gives up the other
  parts of its attempt, and closes the open cold region. With either
  broken the suite and the sweep passed. A directed simulation case now
  fails each sync of an `Index`'s attempt in turn, writes the `Index`
  again and cuts the power.

**Tests and mutations added in the second round.** Each test was seen to
fail under the mutation named:

| Test | Mutation | What it showed |
|---|---|---|
| `indexes_over_large_parts_change_region_before_the_readers_parts_limit` | `IgnorePartsBudget` | the reader's `Corrupt` ("the parts the Index records of the log name cost more than 8 times the file's length plus 1048576 bytes") after 300 `Index` records; with the rule the change comes after 83 |
| `a_writer_open_reads_the_parts_cost_from_the_base_log` | `OpenForgetsPartsCost` | the change after 125 `Index` records with an open halfway, against 83 without |
| sim `a_failed_parts_sync_leaves_the_head_region_with_its_owed_marker` | `StayAfterFileSync` | `LostSyncMarker` |
| sim `a_failed_full_sync_before_a_free_leaves_the_head_region` | `StayAfterFileSync` | `LostSyncMarker`; but no sync it failed was a full sync (the third round's review: with `full_sync`'s call of `file_sync_failed` removed, every lib test passed). The third round replaced it |
| `cold_region_failures_count_toward_the_cap` | `ColdFailuresUncounted` | 12 regions used by 12 failed attempts; with the rule at most 3, then the writer stops |
| sim `a_failed_part_gives_up_its_attempt_and_closes_the_cold_region` | `KeepAttemptPartsAfterFailure`, `ColdStaysOpenAfterFailure` | `Corrupt` at open (a part's CRC), and `verify`'s "not the one blob of a Blobs record" |
| `a_map_smaller_than_its_parts_entry_stays_inline`, `a_file_without_parts_takes_rows_after_an_open_with_parts` | `MoveWhateverTheSize` | a row refused beside the next `Index`; an `Index` larger than an empty region |
| `a_metadata_part_patched_over_half_is_written_again` | `NoMetadataRewrite` | the part named again |
| `segments_move_oldest_source_first` | `NewestSourceFirst` | the newer source's parts first |
| `metadata_moves_largest_first` | `SmallestMetadataFirst` | the smaller map first |
| `a_writer_open_keeps_the_regions_of_a_parts_live_entries` | `IndexSeqsIgnorePartEntries` | the reader's `Corrupt` ("holds segment 0 of stream 1 live, and a reference names seq 1 ... no region at position 0 holds that seq") |
| `a_part_whose_record_is_over_half_a_region_is_not_written` | `PartFitsBodyOnly` | the writer's assertion that a part's record fits half a region |
| sim `parts_are_durable_before_the_index_that_names_them` | `PartsNotSynced` | `Corrupt` at open (a part's CRC): the power fails before the `Index`'s sync and its sectors land while a part's do not |

`a_one_entry_part_is_taken_only_when_it_shortens_the_index` passes under
`MoveWhateverTheSize` too, for the reason above; it is kept as a check
of the bound, not as a test of the rule.

**The first round's mutation table, measured again.** The fixes change
what a seed does, so the seed counts of the table above were measured
again at the second round's final code, with `DENDRO_REGION_MUTATION=<name>` on the sweep's
binary, `SIM_IN_ORDER=1 SIM_LAYOUT=regions run-seeds.sh adversarial 0
200 4`: `PartsNotSynced` fails no seed of 0..200, and `NoDeadBits` fails
24 (seeds 10, 17, 25, 27, 28, 47, 56, 67, 83, 86, 92, 95, 96, 102, 107,
114, 119, 124, 131, 134, 172, 179, 187 and 191; most with invariant 2/3,
a reader taking a state the writer never attempted). The table's rows
say so.

**The sweeps at the second round's final code.**
`SIM_IN_ORDER=1 SIM_LAYOUT=regions run-seeds.sh adversarial 0 1000 4`
exits 0: all 1000 seeds pass. Of them, 973 wrote a part, 36 rewrote one,
794 stopped naming a part all of whose entries had died, and 551 freed
a cold region. The linear sweep over the same range fails only on seeds
180 and 697.

**Open questions.** None left: the one this round recorded, on
`verify` and a torn part, is answered in the third round below. Its
premise was wrong: it said a writer open frees the region that holds
the torn part. When that region also holds parts an `Index` names, the
open keeps it, and `verify` reported the torn record for as long as the
region was kept.

### Third round: the second review's findings

A review of the second round's code found two blocking defects, each
reproduced twice, and eight smaller ones. The fixes, and the test each
was seen to fail without (the mutation is the change named, made by hand
and reverted; none is a `Mutation` variant):

- *One failed sync at a writer open could make the file unopenable.* A
  writer open whose full sync fails defers its frees to the next
  completed change (`deferred_frees`). Nothing took a position out of
  that list when it was freed another way, or noticed that it had been
  reused: a region change at the open freed an orphaned cold region,
  later commits reused its position, and the next completed change wrote
  a tombstone over it. Readers and writer opens then failed ("a
  reference names seq 6 ... no region at position 1 holds that seq"); a
  debug build could panic ("the head region is never freed"). Each
  deferred free now carries the `seq` of the header that was at the
  position, and a position is freed only while that header is still in
  use there. All three places that set `deferred_frees` at a writer open
  take the list from the same `orphans`, which now carries the `seq`s;
  `free_after_full_sync` checks them too. Test: sim
  `a_deferred_free_skips_a_position_freed_and_reused_since`, red with
  the check replaced by `true` (the panic "an index names only items of
  regions in use", in the writer's own close). The review's random fault
  test was kept as `random_faults_and_ends_with_parts`, ignored by
  default. It was not run with the fix reverted in this round; the
  fourth round found that it does not detect the defect, and removed it
  (below).
- *`verify` reported a torn part for good.* New parts go to the open cold
  region, which often holds parts an `Index` names already, and a power
  loss before their sync can tear one. `cold()` in
  `src/archive/store/verify/regions.rs` walked the region to its first
  record that did not check and reported a blob whose CRC failed. It now
  stops a cold region that the newest `Index`'s `Regions` section lists
  at the `end` that section gives (§R3): every record before it must
  check, and bytes after it are not checked (§R9). Nothing this build
  writes names a blob past that end: a part written after the `Index`
  is named by no `Index` that checks, and no commit names a blob in a
  cold region. A cold region the section does not list, opened after
  that `Index`, ends at its first record or blob that does not check,
  and that is not a problem: the one spec change of this round adds that
  sentence to §R9. The writer had a matching defect: a part whose sync
  failed moved its cold region's `end` forward in the writer's map, and
  the next `Index`'s `Regions` section gave that end, though a power
  loss could drop the part. `write_parts` now puts each region's end
  back where it was before the attempt. Tests: sim
  `a_torn_part_after_named_parts_is_not_a_problem` (four landings of a
  random power loss that tear a part, chosen from the generator's first
  49 by the old walk, which reports each; red with the walk restored),
  `damage_before_a_listed_cold_regions_end_is_reported` (red when a
  listed region stops at its first record that does not check, without
  a report), `damage_in_a_cold_region_no_index_lists_is_not_a_problem`
  (red when an unlisted region reports one), and sim
  `a_failed_part_does_not_move_its_cold_regions_end` (red without the
  roll back: "the Blobs records of cold region seq 2 stop checking 13600
  bytes in, before the end the newest Index lists, 20992 bytes in").
  `verify_full_finds_a_damaged_cold_blob` in `src/archive/v6/region/tests.rs`
  now writes an `Index` after the cold region, so that it is listed, and
  checks that the same damage in the region before it is listed is not
  reported.
- *An `Index` on request past the cap.* `region_write_index` did not
  check `stopped`: twelve requests with a failing cold header write held
  12 positions against a limit of 2. It now returns the stopped error
  first, as `region_commit` does. A close went through
  `region_write_index` too; it now calls the same code without the
  check, so a close of a stopped writer does what it did before: with no
  change owed it writes its `Index` and `Closed` (seen in the test
  below); with a change owed, `region_change` returns the stopped error,
  as before. Test: `index_requests_past_the_cap_hold_no_more_positions`,
  red without the check (12 positions held) and with the close through
  the checked path (the close returns the stopped error).
- *The `Index` after a failed full sync in `prepare_parts`.* The full
  sync before freeing a closed cold region that nothing keeps can fail
  with an owed marker unsynced in the head region; the writer then owes
  a change, and `region_write_index` went on to write the `Index` in the
  region being left. It now checks for a change owed after
  `prepare_parts` and makes it first. Test: sim
  `a_failed_full_sync_before_a_free_leaves_the_head_region_before_the_index`.
  It reaches the full sync: an earlier attempt failed its first part's
  write and then the full sync before freeing that empty region (with
  sync markers off, so the writer stays in the head region), and the
  next `Index`'s parts fill a 3 KiB cold region. Each sync of that
  `Index` fails in turn; with no failure the writer stays in the head
  region, a failed sync before the free returns an error, and the one
  that returns success after a region change is the full sync's. Red
  without the check (no such sync: the writer stays in the head region
  and writes the `Index` there), and red with `full_sync`'s call of
  `file_sync_failed` removed. A power loss after either left a file that
  `verify` found nothing in: this test shows the rule, not a lost
  record. It replaces `a_failed_full_sync_before_a_free_leaves_the_head_region`.
- *Rules no test noticed when broken.*
  - The share of the reader's limit: `PARTS_COST_SHARE` of 1 passed every
    test. `indexes_over_large_parts_change_region_before_the_readers_parts_limit`
    now opens the file after each of the in-region `Index` records from
    the 61st on and asserts that no open charged more than half its
    limit (a test-only counter in `log.rs`, `PARTS_CHARGED`), and the
    last more than a third. With a share of 1: "after 175 Index records,
    an open charged 0.990 of its limit".
  - A cold header failure counted once per held position: a header goes
    only to a position not held (`take_position` leaves held ones out),
    so the position is always new and the test of `held.insert` could
    not be told apart from `true`. It is a debug assertion now, and the
    failure always counts.
  - `regions_abandoned` for a cold region:
    `a_cold_region_closed_after_a_failed_part_counts_as_abandoned`, red
    without the increment in `cold_failed`.
  - The early refusal in `prepare_parts`:
    `an_index_too_large_with_its_parts_is_refused_before_any_part_is_written`,
    red without the check (the attempt made counted calls) and when the refusal
    sets no change owed. The commit checks keep operations from reaching
    a catalog whose `Index` with its parts does not fit: labels refused
    at the commit check, and 2,000,000 one-byte WAL rows never reached
    it. The test makes a source's labels larger than a region in the
    writer's catalog directly (`catalog_mut_for_test`).
  - The condition for leaving after a failed sync (`end_file() >
    synced_end`): sim
    `a_failed_parts_sync_with_nothing_unsynced_stays_in_the_head_region`,
    with sync markers off (`set_sync_markers_for_test`), red when the
    condition is `true`.
- *Counting toward the cap.* One failed cold header sync with an owed
  marker unsynced counts twice: once for the head region left
  (`file_sync_failed`), and once for the position held
  (`cold_header_failed`). No cold region is open then: a header is
  written only when none is.
- *Words.* `prepare_parts`' doc comment lists what an error can change.
  The CHANGELOG no longer says the file never becomes one an open
  refuses as `Corrupt`; it says an open does not refuse it for the cost
  of its parts, and that a failed sync leaves the head region when a
  record there is not yet synced. §R3.1 says a writer open reads the
  cost from the base's log.

**Counts measured again at the third round's final code.** These fixes
change what a seed and a directed case do, so the counts above were
measured again.

- `SIM_IN_ORDER=1 SIM_LAYOUT=regions run-seeds.sh adversarial 0 1000 4`
  exits 0: all 1000 seeds pass. Of them, 973 wrote a part, 37 rewrote
  one, 794 stopped naming a part all of whose entries had died, and 551
  freed a cold region (the second round: 973, 36, 794, 551). The linear
  sweep over the same range fails only on seeds 180 and 697.
- With `DENDRO_REGION_MUTATION` over seeds 0..200 (the same command,
  200 seeds): `NoDeadBits` fails 24 (seeds 10, 17, 25, 27, 28, 56, 67,
  83, 86, 87, 92, 95, 96, 102, 107, 114, 119, 124, 131, 134, 172, 179,
  187 and 191: seed 47 no longer fails, seed 87 now does), and
  `PartsNotSynced` fails none.
- `indexes_over_large_parts` changes region after 83 in-region `Index`
  records, with or without a writer open after 41 of them, and the
  largest share of its limit a reader's open charged over the 61st to
  the 83rd was 0.494.

**Left as it is.** `plan` encodes the whole `Index` once per part it
takes (2,002 encodings for 2,000 small maps); a later task.

### Fourth round: the third review's findings

A review of the third round's code found one blocking defect,
reproduced twice, and six smaller findings. Each mutation below was made
by hand and reverted; none is a `Mutation` variant.

- *`verify` at `Depth::Full` reported an undamaged file as `Corrupt`*
  after one power loss, or one failed sync, at a writer open: "the
  Regions section gives cold region seq 3 the end 0, outside the
  region". An `Index` attempt opened a cold region and synced its header
  and parts, then failed or lost power before its own sync. The next
  writer open put that region in use from the header vector; no `Index`
  had listed it, so the writer had no `end` for it, and
  `regions_section` wrote 0 in the `Index` of the open's region change.
  When the tombstone that frees the region did not last, or that
  `Index`'s sync failed, that `Index` was the newest and `verify`
  reported it. The writer open now reads, for each region in use that
  is neither the base nor a change in progress and has no `end` from a
  header's `prev_end` or the newest `Index`'s `Regions` section, where
  the records that check in it end (`records_end`), as `verify` walks a
  cold region: `Blobs` records numbered 0 whose blobs match their CRCs.
  A region that holds none ends at its header block, which §R3 now
  says. (Wrong, and replaced in the fifth round: what reads at the open
  can be pages a failed sync dropped, so the open now gives every such
  region its header block's end.) Tests: sim
  `a_power_loss_during_the_open_that_frees_an_unlisted_cold_region` (the
  power fails before each sync of the open in turn, keeping nothing, all
  or a random part of what was not synced, and `verify` runs before any
  later open) and
  `failed_syncs_at_the_open_that_frees_an_unlisted_cold_region` (one or
  two syncs of the open fail; `verify` after the open, a commit and the
  close). Both red with the read removed and the assertion below off.
  - *The class.* `regions_section` takes each `end` from `ends`, and
    gives the head region 0. The ways a region in use but the head could
    have no entry: a cold region gets one when its header is synced
    (`open_cold`), and `write_parts` only moves it or puts it back; a
    left head region gets its successor's `prev_end` when the change is
    made (`change_at`, which takes it back with the change); at a writer
    open, entries come from every header's `prev_end` and the newest
    `Index`'s section. What was left is a region in use at the open that
    the newest `Index` does not list and no header names as `prev`: a
    cold region opened after that `Index` (the defect above), and a left
    head region freed before that `Index` whose tombstone did not last
    while its successor's did (a tombstone write that failed, as
    `free_positions` takes the region out of `in_use` either way). Both
    now get the end of their records. No test reaches the second; for a
    head region, the end of the records that check can lie past the
    `prev_end` its lost successor gave, when records after the last
    synced one landed (see Open questions). (Corrected in the fifth
    round: both get their header block's end, so that reason no longer
    applies; still no test reaches the second case. The list also missed
    a third: the head header of an earlier failed attempt of a change, in
    progress or completed before its position was freed, which holds no
    records. Corrected 2026-12-31: this said only "of a change in
    progress".) `regions_section` now has a
    debug assertion that every region in use but the head has an `end`;
    `cargo test --all-features --no-fail-fast` passes with it (1055
    tests).
- *§R9 said of an unlisted cold region that nothing refers to it.*
  §R7.4 step 3 commits a `MoveBlobs` that can name a blob in a cold
  region opened after the newest `Index`. §R9 now says such an end is not
  a problem by itself, and that a blob there that a later commit names
  is checked as every blob a read can return is; the comment on
  `ColdEnd::Unlisted` says the same. These are the two spec changes of
  this round, with §R3's clause above.
- *`prev_abandoned` 0 after a failed sync made the writer leave.* In
  `region_change`, the arm with no change owed called `fresh_prev(false)`
  although `prepare_parts` can return success after a failed full sync
  that set a change owed with `abandoned`. The arm now takes the flag
  from the change owed. The arm of a change owed without `abandoned`
  read its flag before `prepare_parts`, and `leave_after_failure` did
  not change a change already owed: it now sets `abandoned` on such a
  change, and counts it as a region left after a failure, and the arm
  reads the flag after `prepare_parts`. Test: sim
  `prev_abandoned_after_a_failed_full_sync_in_a_change`, red with the
  first arm's flag `false`. No test reaches the second arm's case: a
  try that failed a part write and then a sync of the retry stopped the
  writer at the cap before a change completed. (Corrected in the fifth
  round: that holds only for a small file. With 12 or more regions in
  use the change completes; the fifth round tests it.)
- *`random_faults_and_ends_with_parts` did not detect its defect.* The
  review saw 400 seeds pass with both `seq` checks of the deferred frees
  removed, and the test ran no `verify` between an end and the next
  writer open and cut no power inside an open, so it missed the defect
  above too. It was rewritten with both (and cold caps of 3 KiB, 8 KiB,
  40 KiB or none), and passed seeds 1..=12 at this round's code. With
  the `seq` checks of `free_held` and `free_after_full_sync` both
  replaced by `true`, it ran about ten minutes (some 60 seeds from 1, in
  a debug build) without a failing seed before the run was stopped. A
  test that does not fail without the check it is kept for is removed:
  `a_deferred_free_skips_a_position_freed_and_reused_since` is the test
  of that check.
- *An end outside a cold region.* No test noticed when `verify`'s report
  was removed. `a_cold_regions_end_outside_it_is_reported` writes an
  `Index` that gives a cold region the end 0 (a test hook,
  `set_region_end_for_test`), and is red without the report.
- *Words.* The third round's entry said the panic came from a reader's
  open; the backtrace shows the writer's own close. A comment in
  `parts_are_durable_before_the_index_that_names_them` said `verify`
  reports a torn part in a cold region no `Index` lists until a writer
  open; it does not, and the test now runs `verify` there.
  `with_an_unkept_cold_region` lost a doc comment that described another
  setup. The doc of `ends` says it holds cold regions' ends too. The
  CHANGELOG said a part about half dead is written again; the writer
  names it no more and its live entries go back inline, into a new part
  only if the `Index` would still exceed T.

**Counts measured again at the fourth round's code.** The change to
`prev_abandoned` and to a change owed moves what a seed does.

- `SIM_IN_ORDER=1 SIM_LAYOUT=regions run-seeds.sh adversarial 0 1000 4`
  exits 0: all 1000 seeds pass. Of them, 972 wrote a part, 35 rewrote
  one, 791 stopped naming a part all of whose entries had died, and 549
  freed a cold region (the third round: 973, 37, 794, 551). The linear
  sweep over the same range fails only on seeds 180 and 697.

**Open questions.** (Settled in the fifth round: the open gives such a
region its header block's end, and §R3 says so.) §R3 gives a head region that is not the newest the
`end` "where its log ends (its successor's `prev_end`)". A writer open
that finds a left head region in use whose successor's header is a
tombstone, and that the newest `Index` does not list, cannot read that
`prev_end`. It gives the end of the records that check in the region.
One reading: that is where its log ends, and is right. The other: the
log ends at the `prev_end` the lost header gave, which can be shorter
when records after the last synced one landed; then the writer has no
right value, and §R3 would need to say what such a region's `end` is
(or the writer would leave it out of the section). The region is freed
by the same open, and `verify` reads a head region's end only from its
successor's header, so no reader or `verify` sees the value.

### Fifth round: the fourth review's finding

A review of the fourth round's code found one blocking defect,
reproduced, and that the `Leave` arm of a region change had no test.

- *`verify` at `Depth::Full` reported an undamaged file as `Corrupt`*:
  "the Blobs records of cold region seq 3 stop checking 4096 bytes in,
  before the end the newest Index lists". An `Index` attempt opened a
  cold region and synced its header; the sync of its parts failed, or
  the process was killed before it and the next writer open failed at
  its own first sync. The parts still read, from pages a failed sync
  had dropped or that no sync had written. The next writer open gave
  the region the end of the records that read (`records_end`), the
  `Index` of its region change listed that end, and the power failed
  before the region's tombstone was durable: that `Index` was the newest
  and the disk did not hold the parts. §R6.4 says why reading cannot
  tell: a sync does not write a page dropped after an earlier failed
  sync. The open now gives every region in use that the newest `Index`
  does not list and no later header names its header block's end
  (`records_end` is gone), and §R3 says so. An `end` too short is
  harmless: `verify` checks a cold region only up to its `end`, a blob
  the catalog names is checked through its reference, and `region_stats`
  counts the region as its header block until it is freed. The regions
  this covers are a cold region opened after the newest `Index`, the
  head header of an earlier failed attempt of a change, in progress or
  completed before its position was freed (corrected 2026-12-31: this
  said only "of a change in progress"), and a region freed before the
  newest `Index` whose tombstone did not last.
  Tests: sim `a_kill_after_a_failed_index_sync_then_a_power_loss_in_the_open`
  and `a_kill_in_an_index_then_a_failed_open_then_a_power_loss_in_the_next`,
  each red at the fourth round's code. Each asserts that it ran a
  minimum number of cases.
- *The other values a writer open writes.* None of the other values
  the open puts in a new `Index` or header comes from bytes that read
  but may not be on the disk. The base's log, which holds the newest
  `Index` with its `Regions` section, is durable up to the last point a
  sync that returned made so; with no change in progress the open writes
  the tail after that point again and syncs it before going on (§R6.4
  step 2, `rewrite_tail`), and a failed sync fails the open; with a
  change in progress a reader cuts the base's log at the in-progress
  header's `prev_end` (§R5 step 3), a synced point. The parts that
  `Index` names were synced before it. A header's `prev_end` was a
  synced point of its predecessor when the writer wrote it, whether or
  not that header is durable: a writer
  leaves a region after a failed sync with bytes unsynced in it, so a
  later sync there does not cover a dropped page. The `prev` of a change
  in progress is that header's, the same kind of value. `high_seq` and
  `head_seq` are maxima over the headers the open reads: one of those
  that is not durable makes them higher than needed, never lower.
  (Corrected in place: this said "over headers that read", as if every
  header that could read were counted. The open reads only positions
  the file holds whole (§R5 step 2). A header at a growth position whose
  block landed while the extension to the whole region was lost is not
  read, and its `seq` could be issued again; a later growth into that
  position whose own header was lost showed the old header again, and
  two positions held one `seq`. A writer open now zeroes such a header
  block and syncs before it issues any `seq`, §R6.4's "A position held
  in part"; sim `one_seq_in_use_at_two_positions`.)
- *The `Leave` arm.* Sim `the_leave_arm_after_a_failed_sync_in_the_retry`
  reaches it in a file with 12 or more regions in use, with no test hook
  owing the change: a call of a change fails before the new header, then
  a sync of the retry fails with records unsynced in the head region,
  and the next commit makes the change, whose header has
  `prev_abandoned` 1. Red with the upgrade in `leave_after_failure`
  reverted. The arm's comment said a failed sync in `prepare_parts` may
  set the flag. It may, on success: `prepare_parts` returns `Ok` after a
  failed full sync before a free of a closed cold region. When it
  returns the sync's error, the arm is left and the flag acts on the
  next attempt. The comment now says both. (Corrected 2026-12-31: not
  in this arm. A change is owed there, and `free_unkept_cold` returns
  before any sync when one is, so `prepare_parts` runs no full sync and
  on success the flag is as it was. Only a failed sync whose error it
  returns can set the flag, for the next attempt. The comment says
  that now.)
- *The random test that found the defect* is kept as the ignored
  `random_work_with_verify_after_every_end`: random commits, drops,
  `Index`es and ends, with failed calls and syncs and power losses
  inside an operation or a writer open, and a reader and `verify` after
  every end before any writer open. Its doc comment gives the command.
  It passes seeds 260..310 at this round's code and fails seeds 266 and
  283 with `records_end` put back. (Added 2026-12-31: the test has since
  changed what a seed does. With the same defect put back, seed 283
  alone fails in that range at the default 120 steps, and 283 and 292 at
  240.)

**Counts at this round's code.** `cargo test --all-features
--no-fail-fast` passes 1058 tests (14 ignored).
`SIM_IN_ORDER=1 SIM_LAYOUT=regions run-seeds.sh adversarial 0 1000 4`
exits 0: of the 1000 seeds, 973 wrote a part, 37 rewrote one, 794
stopped naming a part all of whose entries had died, and 551 freed a
cold region (the fourth round: 972, 35, 791, 549; the open's `end` moves
what a seed does). The linear sweep over the same range fails only on
seeds 180 and 697.

## 2026-12-31: a header at a position the file holds in part

Found in the fifth round's review, in `CrashMode::Adversarial`. The
simulation's xfs mode reaches it too, as the second review found: it
moves the length when a write lands whole, though the earlier length
change was cut. Its ext4 mode does not. A region change grows the file (`ftruncate` to the region's end), then
writes its header. The header's write extends the file by itself, to
the region's start plus 4,096 bytes, and a power loss can keep it and
lose the `ftruncate`. The file then holds the position in part. The
header vector holds only positions the file holds whole (§R5 step 2),
so the next writer open did not count the header's `seq` and issued it
again at a lower position. A later change into the growth position
whose length landed and whose header was lost showed the old header
again: two positions held one `seq`, and every open failed ("a
reference names seq 7 at offset 4203264, and no region at position 1
holds that seq").

**The rule.** A writer open now zeroes the header block of a last
position the file holds in part, whatever it reads, and syncs, before it
writes anything else or issues any `seq` (§R6.4, "A position held in
part"; `clear_partial_header`). The first version wrote the zeros only
when the block read as nonzero. The review before the handoff found
that after an earlier open's failed sync of the zeros, the page cache
reads zeros while the disk holds the header, and the next open in the
same boot skipped the write (sim
`a_header_held_in_part_survives_a_failed_sync_of_its_zeros`, red at that
version). §R6.4 says why that is
safe in every order of loss.

No test distinguishes the sync of the zeros: every later sync of the
file that returns covers them too, so a test sees the zeros durable by
the time anything it checks is. (Corrected 2026-12-31: that reason is
incomplete. With no change in progress, the open's rewrite of the tail
syncs before any `seq` is issued, and that sync covers the zeros; no
test has a power loss in an open that completes a change in progress
beside a position held in part.) It stays because the zeros must be
durable before the open issues a `seq` or writes a growth: without the
sync, a power loss before the next sync that returns may keep a later
header with a reissued `seq` and a length change over the position, and
lose the zeros, which is the state the rule exists to prevent. Two
other ways were weighed and not taken:

- *Count the header's `seq`* toward the next `seq` and leave the header,
  as the review suggested. That closes the reissue, but not every
  order: when no lower position is free, the open's own change takes
  the growth position, and if its header is lost after its length
  landed, the old header is the newest head, a change in progress, and
  the base is read only to its `prev_end`. A failed commit whose bytes
  persisted, which the open's step 2 wrote again and synced, and which a
  view may have presented, is then gone. Counting also needs the read
  to see the header, which a page cache holding an earlier open's
  dropped zeros does not show.
- *Cut the file* back to the position's start. The format never
  truncates (§R2.8 rests on it for the bytes beyond a vector's length),
  and zeros reach the same state with a data write.

**The second route, a block kept past the end.** The review's random
test reached the same state at seed 2039 by another way: a header write
torn by sectors, a sector kept past the end of the file and the length
change lost, then a later `ftruncate` that grew the file over it. The
simulator kept such a sector, so the header read again. That is the
simulator's error, not a file system's: POSIX requires the bytes
between the old end and the new to read as zeros after an extending
`ftruncate` or a write past the end. The simulator now zeroes bytes past
the length after a crash (`Image::zero_past_len`); test
`a_sector_kept_past_the_end_reads_as_zeros_once_the_file_grows`, red
without it. The writer's rule does not cover this route, since the
length does not reach the kept block, and does not need to. The
committed `random_work_with_verify_after_every_end` does not reach
either route at the code before this change: seeds 2000..2300 report 0
bad with both fixes taken out. (Corrected in place: this said seed 2039
of the review's run was not replayed. The second review replayed it,
and the replay was repeated for this entry, with the review's own
random test at 300 steps, which draws other operations than the
committed one. Seed 2039 fails without `zero_past_len`, at step 257, "a
reader fails", and passes with it, whether or not the open zeroes. Seed
2243 passes with both fixes, and fails without the open's zeroing:
"Regions not in ascending seq". Each run took out one fix; none took
out both.)

**Tests.** Sim `one_seq_in_use_at_two_positions` (the review's
reproduction, with `verify` at `Depth::Full` after the last power loss
and after a writer open) and
`a_header_held_in_part_survives_an_open_that_makes_no_change` (a writer
open between, whose power fails at the zeros' sync, keeping every
pending write or none), both red without `clear_partial_header`, at
`Archive::open`; and
`a_header_held_in_part_survives_a_failed_sync_of_its_zeros` (a writer
open between whose sync of the zeros fails, then the next open with no
power loss), red with the write skipped when the block reads as zeros.
The second review added two: `one_seq_in_use_at_two_positions_in_xfs_mode`
(the reproduction in the xfs mode), red without `clear_partial_header`
at `Archive::open`; and
`the_opens_own_change_into_a_position_held_in_part_keeps_what_a_reader_saw`
(with every lower position in use, the open's own change takes the
growth position, and the power fails after its length change and before
its header), in which a reader's 3 segments become 2 both without
`clear_partial_header` and with the call moved to the end of
`adopt_regions`; the other four tests pass with the call moved, so this
is the one that holds the zeros before the first `seq`. The shared
helper also asserts that each crash pick reached its state: after the
first power loss the file ends 4,096 bytes into a position whose block
is not all zeros (corrected 2026-12-31: this said "holds a header",
which the helper does not check), and after the last the length covers the position and
the change's header did not land.

**The journal's fifth round** said `high_seq` and `head_seq` were maxima
over the headers that read, so one not durable made them higher than
needed, never lower. That holds for the headers the open reads; it is
corrected in place above.

**Counts at this change's code.** `cargo test --all-features
--no-fail-fast` passes 1064 tests (14 ignored), and `cargo test
--no-default-features --features archive` 514 (2 ignored); the second
review's two tests added 2 to the first and none to the second, which
builds without the `write` feature they need. The second review changed no code outside
the simulator's tests, so the sweeps and random ranges below, run at
the first review's code, were not repeated.
`random_work_with_verify_after_every_end` reports 0 bad over seeds
400..700 and 2000..2300.
`SIM_IN_ORDER=1 SIM_LAYOUT=regions run-seeds.sh adversarial 0 1000 4`
exits 0: of the 1000 seeds, 977 wrote a part, 44 rewrote one, 799
stopped naming a part all of whose entries had died, and 581 freed a
cold region (the fifth round: 973, 37, 794, 551; the open's zeroing and the
simulator's zeros past the end change what a seed does). The linear sweep over the same
range fails only on seeds 180 and 697.

## Step 5a: the cleaning operations

**What was built.** The three operations a cleaning writes (FORMAT-v6-regions
§R7.8), `MoveBlobs` (0x90), `CarryCallerRows` (0x91) and `CarryDocument`
(0x92), through the codec, the catalog, the readers, `verify`, the region
writer's live counters and a crate-private writer call for each. Nothing
chooses what to clean yet: the calls are for the tests, the simulation and
a later step's loop.

- *Codec* (`src/archive/v6/ops.rs`). `encode_commit_in` and
  `decode_commit_in` take the region file's `Space`: a `MoveBlobs` `to`
  is stored as `(seq, file offset, len, crc)` and held as a log address
  (`Space::move_to_addr`). Without a space (a linear file) the decoder
  refuses each of the three as an unknown operation with the high bit set
  (`MustUnderstand`). Short and overlong bodies are `Malformed`.
- *Catalog* (`src/archive/v6/catalog.rs`). The rules §R7.8 now states:
  each damage case is `Corrupt`; a carry of a name with nothing live and
  nothing carried is a no-op. Three undo kinds (`SegmentBlobs`,
  `CallerWas`, `DocumentBody`) let `try_commit` revert them, and
  `pin_changes` moves each pin from the old record to the new one.
- *A `to` in a region freed since.* §R7.2 keeps a region for an `Index`
  that names it, not for a commit, so a `MoveBlobs` early in the log can
  name a cold region freed after the segment was dropped. Decoding
  accepts a `seq` no header holds; an open whose catalog still reads a
  segment from one is `Corrupt` (`log::moved_out_of_space`). A refresh
  that meets a `to` naming a `seq` its vector does not hold opens again,
  as it does for an `Index` (the spec's vector extension is still not
  built; §R8.3 now says so).
- *Documents are pins.* The writer's live counters counted a commit with
  a document as kept whole. A revision's body is now an item like the
  others (`live_on_commit(.., false)`), so a `CarryDocument` moves its
  pin and a record holding only a deletion revision holds nothing live,
  as the rebuild from the catalog already said.
- *The writer calls* (`src/archive/v6/writer/regions/clean.rs`).
  `move_blobs` reads and checks each blob, refuses a missing one or one
  that does not fit an empty cold region before writing anything, writes
  `Blobs` records of at most min(4 MiB, half a region, the cold cap) into
  the open cold region (opening one when needed), syncs, counts the
  records, and commits. The carries read the rows or body from the file
  and commit them.
- *Keeping the cold regions a move names.* Two cases. Blobs synced and
  not yet named: a `MoveBlobs` whose commit does not fit the head region
  changes region first, and that change's completion frees each cold
  region nothing keeps, with no change owed at that point. The writer
  keeps the cold regions it has written to for the call (`to_name`); test
  `a_move_whose_commit_changes_region_keeps_the_cold_regions_it_names`,
  red under `Mutation::UnnamedBlobsFree` (which the simulation's 1000
  seeds do not catch). A failed `MoveBlobs` commit: the first build kept
  a set of its cold regions until the change completed, but a failed
  commit always leaves a change owed (`leave_after_failure`),
  `free_unkept_cold` does nothing while one is owed, and the completion
  cleared the set before it freed, so the set never decided anything.
  Its mutation never failed a test, and it is gone; the directed test
  now makes a second move fail at its cold header sync while the change
  is owed, and is red with the owed-change guard removed. That it closes
  the cold region is held by `a_failed_move_commit_closes_its_cold_region`
  (second round, below).
- *The end a writer open gives a cold region.* A writer open gives a
  cold region the newest `Index` does not list its header block's end (2026-12-29's round). A `MoveBlobs` after
  that `Index` names blobs past that end, so the open's region change
  would write a `Regions` section that cuts them off, and `verify`
  would report the moved blobs past the region's end. The open now
  gives such a region the end of the last record the catalog names
  there, when that is further. Those records are on the disk: the
  open's log up to there is synced, and a `Blobs` record is synced
  before the `MoveBlobs` that names it is written. Sim test
  `a_move_into_an_unlisted_cold_region_then_a_power_loss_inside_the_open`
  power-fails before each of that open's syncs and checks `verify(Full)`
  before any later open; red under `Mutation::OpenColdEndAtHeader`.
- *Verify.* A blob a `MoveBlobs` names in a cold region whose `seq` is
  above the base's was reported "past the end of the log"; the check now
  skips cold regions (`verify/regions.rs`, `outside`). Found by
  `checks()` in the writer tests.

**Tests.** `src/archive/v6/ops.rs` (`regions` module: round trip as a
proptest, a linear file refuses each, malformed bodies, a `to` that does
not lie in a cold region), `src/archive/v6/catalog.rs` (14 tests of the
rules), `src/archive/store/region_clean_tests.rs` (12 tests through
`ArchiveMut` and its `LogWriter`: same bytes through `Archive::open`
and `Archive::open_bytes`, live counters equal a rebuild, reader
catalog equals the writer's, `verify(Full)` clean through both, reopen
gives the same catalog; data and caller index moved, a segment
of an `Index` part moved, caller rows and a document restated, a held
view reading the old copy until its region is freed and then
`Evicted`, a follower's stream the same with and without the
operations, a move into a region freed since, a byte changed in a
moved blob reported by `verify(Full)` through the segment's reference
and failing its read), and
`src/archive/v6/sim/directed_clean.rs` (4 tests on the simulated
filesystem: a failed move then a kill then a power loss inside the next
open, over each sync count, in one crash mode (`CrashMode::Adversarial`)
with none, all or a random part of the unsynced data kept; a kill between the `Blobs`
sync and the commit; a failed `MoveBlobs` commit holding its cold
region until the change completes; a move into an unlisted cold region
then a power loss inside the open).

**Mutations, each run against the test named and seen red.** Catalog:
a move of a missing segment skipped; `which` 2 taken as the index; a
move of a caller index a segment lacks taken as its data; length and CRC
unchecked; a move of the data that also moves the index, and the
reverse; a carried row above `through_ts` accepted; a carried row below
a clip accepted; earlier runs not clipped; a run of the carry's own
record clipped; a carry of nothing refused; a carry of a missing
document applied to the first; a carry of a deletion a no-op; a document
body of another length or CRC accepted; the last revision of a uuid
restated instead of the first; each of the three pin moves dropped.
Two mutations first stayed green: a carried row from a run of the same
record (accepted under `r.record <= record`), and the `IndexWas` fix-up
of a move after a `SegmentIndex` in one record; a test for each was
added and is red under it. Readers: the open's freed-region check
dropped, and decoding that refuses a `to` no header holds (both red in
`a_move_into_a_region_freed_since_is_damage_only_while_its_segment_lives`);
the refresh that does not reopen on a `to` outside its vector (red in
`a_view_from_before_a_move_reads_the_old_copy_until_its_region_is_freed`);
`verify` that does not skip cold regions in its past-the-log check (red
in four of the writer tests, `verify_finds_a_damaged_moved_blob` among
them).
Writer: `UnnamedBlobsFree`, `OpenColdEndAtHeader`, and frees while a
change is owed. A failed commit that leaves its cold region open was
listed here in the first round, but stayed green: the test's second
move failed its own sync, which closes the region anyway. The second
round's test holds it.

**Simulation.** The regions mix (`src/archive/v6/sim/harness.rs`) now
writes caller rows, documents and the three operations at random
targets, under the same failed syncs, kills and power losses; the oracle
reads documents and caller rows of region files, and the live-counter
check runs as before. One move in eight names a segment not held or a
caller index a segment lacks, which the writer refuses with nothing
written. The simulation's cold cap is 4 KiB, so a move picks blobs that
fit. The seed line gains `cleaning=[moves, caller carries, document
carries]`, the commits of each that returned, before `layout=`.

**Counts at this step's code** (rustc 1.101.0). `cargo test
--all-features --no-fail-fast` passes 1092 tests (14 ignored);
`cargo test --no-default-features --features archive` passes 531 (2
ignored). `SIM_IN_ORDER=1 SIM_LAYOUT=regions run-seeds.sh adversarial 0
1000 4` exits 0: of the 1000 seeds, 337 committed a `MoveBlobs` (467
commits), 292 a `CarryCallerRows` (348) and 127 a `CarryDocument` (148).
The linear sweep over the same range fails only on seeds 180 and 697.
`random_work_with_verify_after_every_end` passes seeds 1..301; of the
300, 250 committed a `MoveBlobs`, 234 a `CarryCallerRows` and 129 a
`CarryDocument`.

**A fuzz finding that predates this step.** `scripts/fuzz.sh 600
open_bytes open_path verify writer_open` found nothing in the first three
targets. `writer_open` stopped on an 11-byte input (`00 01 00 ca 00 00
18 f2 14 ff 18`): a mutated linear-layout file that a reader opens, and
that a reader refuses after a writer's open and drop ("the record at
offset 168, which the log or the newest index's LiveRecords names, does
not check"). The same program on the base commit of this step gives the
same error, so the step did not cause it; it is left for a task of its
own.

### Step 5a, second round

The review of the first round found two defects that block and one
smaller one; each test below was seen red before its fix and green
after, and red again with the fix in place under the mutation named.

- **A carry gave a damaged caller row a new CRC.** `carry_caller_rows`
  read each row from the file and restated it without checking it, so a
  row damaged on disk was committed under a fresh CRC and from then on
  read as sound; `verify` could not see it. `move_blobs` and
  `carry_document` already checked. The carry now refuses the row
  (`Corrupt`) before anything is committed. Test
  `a_carry_does_not_give_a_damaged_caller_row_a_new_crc`
  (`region_clean_tests.rs`); mutation `CarryTrustsRowCrc`.
- **A writer open could issue a `seq` that a `MoveBlobs` in the base's
  log names.** A segment moved to a cold region opened after the newest
  `Index`, then dropped; a failed `Blobs` write freed the region; the
  next header written at that position was torn by a power loss (§R2.7
  allows it). Neither the header vector nor the newest `Index` then
  shows the freed region's `seq`, so the open issued it again, to its
  new head at the same position. If that open stopped before its
  `Index`, every later open failed: "a moved blob names seq 2 at
  position 1, and that seq is a Head region at position 1". A writer
  open's `high_seq` is now at least the highest `seq` any `MoveBlobs` in
  the base's log names, collected in the walk `index_names` already
  makes of that log. It only skips numbers. With a change in progress
  the base is the older head region, whose log holds every commit.
  §R3, §R7.8 and §R8.3 state the rule. Test
  `a_torn_header_after_a_free_does_not_reissue_a_seq_the_log_names`
  (`sim/directed_parts/random_clean.rs`); mutation `OpenForgetsMovedSeq`.
- **A blob named twice in one `move_blobs`** left the earlier copy's
  record counted live: unread records were dropped from the counters
  only when the commit failed. They are now dropped either way. Test
  `a_blob_named_twice_in_one_move`; mutation `MoveKeepsUnreadCopies`.

Rules that no committed test held, each now with a directed test seen
red under a source change: a later carry with a lower `through_ts` must
not lower the clip (`a_later_caller_carry_with_a_lower_through_ts_keeps_the_clip`
in `catalog.rs`, red with `below_ts = Some(clip)`); the cold region's
`end` put back when a `Blobs` record's sync fails
(`a_failed_blobs_sync_leaves_the_cold_regions_end`, red with
`r.ends.extend(before)` removed; a failed write reaches it only when an
earlier record of the same move was written (corrected 2026-12-31: this
said a failed write does not reach the case, since `end` moves only
after a write returns, which is false for a move of two or more `Blobs`
records)); the blobs-to-name
hold cleared on that path (`a_failed_blobs_write_keeps_no_region_for_blobs_to_name`,
red with `r.to_name.clear()` removed); a failed `MoveBlobs` commit
closes its cold region (`a_failed_move_commit_closes_its_cold_region`,
the next move with no failure between goes to another region, red under
`MoveCommitKeepsCold`); and the refusal of a blob larger than an empty
cold region writes nothing
(`a_blob_larger_than_a_cold_region_is_refused_with_nothing_written`,
red with the check removed).

The reviewer's random test with readers is
`random_cleaning_with_readers` (ignored; seeds from `FROM` to `TO`, all
three crash modes), with two seeds in one mode in the gate. Its two long
crash sweeps (every call of a move and of the next region change failed,
a kill, a power loss before each call of the next open, three crash
modes) take about five minutes each in a debug build, and stay as
ignored tests; their reduced forms, one crash mode and a few calls, run
in the gate in seconds. A synced read after a lost marker can still
refuse the base's log as "not at the prev_end"; main has that defect
without these operations, and the random test counts it rather than
fails.

The choices made where the draft was silent, now stated in §R7.8 as
current behaviour: a `to` in a region no header holds is accepted at
decode and refused only when still read at the log's end; a carried
caller row is checked against the runs' bounds and clips, since a
reader holds no rows (hence the writer's CRC check above); a carry of a
name with nothing live and no row is a no-op; a `CarryDocument`
restates the first revision with its uuid; a reader opens again rather
than extend its vector on a `to` naming a region it does not hold; and
`CarryCallerRows` gets no lower bound, so a name's live rows at or
below `through_ts` must fit one commit, or the call is refused and the
region is not cleaned (§R7.4 step 4).

**Counts at the second round's code** (rustc 1.101.0). `cargo test
--all-features --no-fail-fast` passes 1114 tests (17 ignored);
`cargo test --no-default-features --features archive` passes 533 (2
ignored). `SIM_IN_ORDER=1 SIM_LAYOUT=regions run-seeds.sh adversarial 0
1000 4` exits 0: of the 1000 seeds, 368 committed a `MoveBlobs` (492
commits), 306 a `CarryCallerRows` (369) and 137 a `CarryDocument` (165);
989 wrote a part, 71 rewrote one, 839 stopped naming a part all of
whose entries had died, and 640 freed a cold region. The linear sweep
over the same range fails only on seeds 180 and 697.
`random_work_with_verify_after_every_end` passes seeds 301..601; of the
300, 249 committed a `MoveBlobs`, 228 a `CarryCallerRows` and 145 a
`CarryDocument`. `scripts/fuzz.sh 60 open_bytes open_path verify
writer_open` found nothing.
The ignored tests of `sim/directed_parts/random_clean.rs` pass in a
release build: `random_cleaning_with_readers` over seeds 1..301 in each
crash mode (17708 moves, 9202 caller carries and 5903 document carries
returned; 797 held views read as evicted; 11 synced reads met the
lost-marker defect above), and both full crash sweeps (13689 power
losses in the first, and 4914 runs with a failed move; corrected
2026-12-31: this said 4914 of the power losses came after a failed
move, but the count includes runs in which no power loss happened).

## Step 5b: the cleaner

**What was built.** The loop of FORMAT-v6-regions §R7.4, and the freeing
of head regions while the writer runs (§R7.2, §R7.3). Choice 6's seal and
size gate, and copies and conversion, are not part of this step.

- *The pass* (`src/archive/v6/writer/regions/cleaner.rs`). After each
  commit that returns, `region_commit` runs `clean_pass`, unless a change
  is owed, the writer has stopped, or a pass is already running (a pass's
  own commits do not start another). The loop's test is
  `in_use * 5 > live * 6` (F = 1.2, a writer constant), with the head and
  the open cold region counted at their written bytes and a closed region
  that waits counted at its live parts' bytes (2026-12-30's round). A
  candidate is a closed region that does not wait, is at most half live,
  holds nothing still to name, was in use when the pass began, was not
  left uncleaned earlier in the pass, and whose cleaning was not refused
  at its present live-byte count. The victim is the candidate with the
  fewest live bytes, the lowest `seq` on a tie. Its cleaning runs §R7.4's
  steps: the live rows as `CarryRows` commits of at most min(4 MiB, half a
  region), the segment blobs as `MoveBlobs` of at most that many 41-byte
  entries, the caller rows, the documents, and then the victim's `Index`
  parts, rewritten in the open cold region and named by the next `Index`.
- *Refusal and failure.* A step that returns `Error::Io`, or leaves a
  change owed or the writer stopped, ends the pass: the next commit's
  pass starts again from the loop's test. Any other error is a
  *refusal*: a `CarryCallerRows` whose rows do not fit one commit, a
  damaged row, caller row or document body (`Corrupt`), a later revision
  of a uuid (`CarryDocument` restates only the first). Nothing was lost:
  the operations check before they commit. The victim is left uncleaned
  in this pass, and is not chosen again while its live-byte count stays
  at the count it was refused at, so a refusal is not repeated every
  pass. `space_stats` counts those regions as `regions_uncleanable`.
  Corrected 2026-12-31: this did not say that a cleaning's failures
  counted toward the cap of §R6.3 and could stop a writer whose own
  commits succeed, nor that a read that failed (also `Error::Io`) ended
  every pass at the same victim, so one unreadable block stopped all
  cleaning. Both are fixed in the second round below.
- *The cap.* A pass cleans at most as many victims as regions were in
  use when it began, and stops there. The first version reasoned that a
  region the pass itself closes is more than half live, so cannot become
  a candidate. The 300-seed random test showed that false. With the
  simulation's 4 KiB cold cap, a cold region the pass's copies fill holds
  a 4 KiB header block and about 4 KiB of live copies, so it is half live
  with nothing dead in it, and the pass chased its own copies from region
  to region until the cap (seed 180, three victims). Only regions in use
  when the pass began are candidates now. The regions the pass closes
  are a term of their own in §R7.5's bound, and the next pass counts them
  like any other. Test `a_pass_does_not_chase_its_own_copies`; mutation
  `CandidateClosedInPass`.
- *Freeing head regions while running* (`free_unkept_cold` in
  `regions/parts.rs`). After a region change completes, and after a pass
  that cleaned a victim, the writer frees each closed region, head or
  cold, that no catalog reference, part, blob still to name, or `Index`
  in the base's log names. It runs a full sync first, then tombstones and
  punches as §R7.3 says. Before this step a left head region was freed
  only at the next writer open.
- *A queued tail punch at a reused position.* `complete_change` queues
  the left region's tail punch until the next full sync. If that region is
  freed and its position reused before the punch runs, the punch would
  zero the new region's log. `Regions::cancel_punches` drops a queued
  punch overlapping a position when it is freed or reused (a cold region
  opened, a header written). Test
  `a_queued_tail_punch_does_not_punch_a_reused_position`, with a full
  sync before a free failing first; mutation `QueuedPunchSurvivesReuse`.
- *`MoveBlobs` checks its commit fits before writing.* `check_move_fits`
  (`regions/clean.rs`) encodes the commit with each `to` at the width the
  real one has, and refuses one larger than an empty region less its
  header and `Index`, before any `Blobs` record is written. Test
  `a_move_whose_commit_does_not_fit_writes_nothing` (120,000 entries);
  mutation `MoveWritesBeforeFitCheck`.
- *`space_stats`* (§R7.7): `cleanings`, `bytes_cleaned`,
  `regions_waiting`, `regions_uncleanable`, and
  `regions_with_stream_records` (closed regions holding a stream's
  `rows_from` record, or its `carry` record with no live row, which
  cleaning does not restate, so they are never freed).

**Existing tests.** Eleven tests that name positions or count regions
failed with the cleaner on, because the cleaner or a head free moved
what they expected. Each was traced: five now keep left head regions
until the next open (`set_free_heads_for_test(false)`), and six turn the
cleaner off with the `no_cleaning()` guard.

**Tests.** `src/archive/store/region_cleaner_tests.rs`, 17 tests through
`ArchiveMut` and its `LogWriter`. Each checks the readers' answers
before and after, the live counters against a rebuild from the catalog,
a reopen giving the same catalog, and `verify(Full)`. They cover: a head
victim freed at the next change; one kept while the `Index` hold names
it; one kept while it holds a live item; a failed full sync before a
free; the queued punch; the move that does not fit; caller rows that do
not fit; a damaged row and a damaged document; a victim holding
`rows_from`; passes within their victim cap while streams are carried
again; a reader held across a pass, which keeps its answers or is
`Evicted`; a follower's stream, the same with cleaning on and off; a
cold victim with parts; the loop's test counting a waiting region at its
live parts; a pass not chasing its own copies; and
`each_failure_of_a_cleaning_ends_the_pass_and_the_next_pass_cleans_it`,
which fails each call in turn and asserts that failures were reached at
the rows, blobs (both the `Blobs` append and the `MoveBlobs` commit),
caller rows, documents and parts steps.
`src/archive/v6/sim/directed_cleaner.rs` runs the same failures on the
simulated filesystem, then a kill, then a power loss before each sync of
the next writer open in each crash mode, and runs `verify(Full)` before
any later open.

**Mutations** (`DENDRO_REGION_MUTATION`), each seen red in
`region_cleaner_tests`: `HeadsWaitForOpen`, `HeadIgnoresIndexHold`,
`QueuedPunchSurvivesReuse`, `MoveWritesBeforeFitCheck`,
`RefusedChosenAgain`, `RefusedRetriedEveryPass`,
`TestCountsWaitingWhole`, `CleanedDoesNotWait`,
`PassGoesOnAfterFailure`, `CandidateClosedInPass`.

**Simulation.** The cleaner is on in the simulation's region layout. The
seed line gains `clean=[cleaned, heads freed while running, passes ended
on a failure, refusals]`. `region_check_for_sim` reports a pass that
reaches its cap, and a pass whose §R7.5 bound fails, as violations. The
random test with readers (`random_cleaning_with_readers`) checks the
same after every commit, and fails if no seed cleaned.

**Counts at this step's code** (rustc 1.101.0; the sweeps ran at the
commit that made only regions in use at a pass's start candidates, and
the one after it changes only a type's name and a test helper's `cfg`).
`cargo test --all-features --no-fail-fast` passes 1133 tests (17
ignored); `cargo test --no-default-features --features archive` passes
533 (2 ignored). `SIM_IN_ORDER=1 SIM_LAYOUT=regions run-seeds.sh
adversarial 0 1000 4` exits 0: of the 1000 seeds, 848 cleaned a region,
895 freed a head region while the writer ran, 166 ended a pass on a
failure and 429 refused a cleaning. The linear sweep over the same range
fails only on seeds 180 and 697. `random_cleaning_with_readers` passes
seeds 1..301 in each crash mode (release build): 22251 cleanings, at
most 27 victims in one pass, no pass at its cap and no failed bound;
2480 held views read as evicted. `scripts/fuzz.sh 60 open_bytes
open_path verify writer_open` found nothing.

**Open questions.**

- §R7.2's uploader condition is not built: the region layout has no
  uploader yet, so no floor keeps a head region.
- A region holding a stream's `rows_from` record, or its `carry` record
  with no live row, is never freed (§R7.4 step 6 does not restate them).
  `regions_with_stream_records` counts them. A rule that restates them
  would need a catalog operation of its own.
- The refusal rule (not chosen again until the live-byte count changes)
  is the writer's choice. The spec states it, but the TLA+ model does not
  check it, nor the cap, nor the in-pass rule.
- A cold region that holds only parts whose entries have all died has
  live parts' bytes 0, so it waits and the loop's test counts it at 0.
  That follows the definition; no test isolates that case.

## Step 5b, second round: what a pass costs when it cannot do its work

A review of the first round found no lost item and no wrong byte, and
four defects that block it, each reproduced on the simulated file
system. Each fix below has a test in
`src/archive/store/region_cleaner_limits_tests.rs` and a mutation that
turns it red; the figures before a fix are the test's under that
mutation, unless the item says otherwise. Test hooks in `v6::io::test_io` (test builds only) count
the bytes this thread reads and writes, and fail reads or writes in a
file range, or writes past an offset with `ENOSPC`.

- **A cleaning's failures stopped a healthy writer.** `count_failure`
  counted them toward the cap, and `clean_pass` starts again after every
  commit. With every write to one cold position failing with `EIO`, 2 of
  300 commits succeeded (the writer stopped at the cap); on a volume
  where nothing past the file's end can be written the first round also
  stopped, and commits still failed after space was freed. The rule now: two counts, the cap's
  for everything but a cleaning, and one for the failures met while a
  pass runs (its frees at the end included), which never stops the
  writer. A failure goes to the count of what runs when it happens, so a
  change a cleaning's failure left owed, made by the caller's next
  commit, counts that commit's failures as the caller's. No pass starts
  while the cleaning count holds more than max(2, a quarter of the
  regions in use) within an hour; after a pass that ended on a failure,
  on a handle that has met `ENOSPC`, none starts until the base head
  region changes. Now 300 of 300 in both cases. Mutations
  `CleanFailuresShareCap`, `CleanPastCapRuns`, `CleanOnFullVolume`.
- **A large inline `Index` made every commit rewrite whole regions.** A
  head region opens with an `Index`, which is not live; when it is half a
  region or more, a full head region with nothing dead is "at most half
  live", and so is the region its rows move to. With 16,000 streams of
  100-byte names in 4 MiB regions (an `Index` of 2,181,288 bytes), 40
  commits of 100 bytes wrote 321,280,152 bytes. A candidate's live bytes must now also be at most half of
  its *room*: what an empty region of its role holds, less the header
  block and, for a head region, an `Index` as long as the newest. Now
  11,536 bytes. §R7.5's bound counts each region at what is written in
  it or its room, whichever is less: a region not a candidate at a pass's
  end has live bytes above half of one of them, so above half of the
  smaller, and the sum is below twice the live bytes. The simulation's
  check (`Regions::bound`) computes that same sum. Mutation
  `CandidateIgnoresRoom`.
- **One unreadable block stopped all cleaning.** `stop` took any
  `Error::Io` as a failed write, so every pass ended at the same victim:
  after 30 rounds of rows written and retired, 27 regions in use for
  130,496 live bytes, and no cleaning. A read
  that fails, with nothing of its call written, now leaves that victim
  until the base head region changes, and the pass goes on: at most 3
  regions in use, 26 cleanings, one region uncleanable. Mutation
  `UnreadEndsPass`.
- **A carry that could not fit was refused only after reading all its
  rows.** With one stream of 32 MiB live and a row of it in each of six
  victims, the first pass read 201,412,692 bytes; a name with 20 MiB of
  live caller rows, 83,924,920. `carry_groups` and `caller_rows_op` now
  compare the summed lengths with the room before reading a row: 0 bytes
  and 38,340 bytes. Mutation `CarryReadsBeforeFitCheck`. (Third round: the
  check was per stream, inside the loop that reads, so the streams before
  one that did not fit were still read; a name's check reads the framing
  and meta of its runs first.)
- **A cleaning left a region change owed when the next `Index` could not
  fit.** The commit that would shrink the catalog then failed, where with
  cleaning off it succeeded (seen at the first round's code). No pass cleans while the next `Index`, as
  planned, does not fit an empty region (`PassEnd::IndexTooLarge`), and a
  change a cleaning's call could not start with nothing written is not
  left owed. The plan runs once per victim, only after the loop's test
  holds and a candidate exists; a plan is one `Index` encoding plus one
  per part it considers. Mutation `CleanWhileIndexTooLarge`.
- **Step 4 made a commit for each caller name and document.** A victim
  with 4,000 of each made one caller's commit issue 24,003 file calls.
  Step 4 now groups its operations into commits of at most 4 MiB or half
  a region, as step 2 does: 9. A name or document that is refused or not
  read is left out of its group, the others are moved, and the victim is
  then left uncleaned. Mutation `CarryOneCommitEach`. (Third round: the
  limit ignored the `Index`, so a group of carries that each fit could
  be refused whole, and a refused group ended step 4 with `?`, skipping
  the documents after it.)
- **`carry_limit` had no test.** A victim with live rows of 30 streams,
  whose carries come to 4.5 MB, is cleaned over two commits; without the
  limit, one commit is refused and the victim left. Mutation
  `NoCarryLimit`.

The CHANGELOG no longer says a refused cleaning "leaves the region as it
was": earlier steps may have committed.

Two directed tests of `sim/directed_parts.rs` turn the cleaner off. Each
was traced with it on: a pass cleans a cold region of parts (seq 6), and
in the first that frees and reuses the position the test names; in the
second its syncs come before the one the test fails.

Two tests that came with main (`sim/directed_parts/open_rules.rs`)
assumed that left head regions wait for a writer open. Their fixture now
keeps them for the open (`set_free_heads_for_test(false)`), and the
check that a deferred free was made compares the region's `seq` as well
as its position, since a cleaning after the change reused position 0
for a cold region (traced).

The random cleaning test (`random_cleaning_with_readers`) now also
writes, retires and resets rows of two WAL streams, and reads them back
after every step, so its passes carry rows. Its first run failed on
seeds 40, 104 and 255 at step 1 with "synced after an end: contents
never written". The cause was in the test: the setup's last commit was
now the rows', a synced view may leave it out, and the run's history
knew only the model before the segment. The setup now writes its rows
before its segment, and the first history entry is the model before the
segment, rows included.

**Counts at this round's code** (rustc 1.101.0). `SIM_IN_ORDER=1
SIM_LAYOUT=regions run-seeds.sh adversarial 0 1000 4` exits 0: of the
1000 seeds, 845 cleaned a region, 898 freed a head region while the
writer ran, 159 ended a pass on a failure and 427 refused a cleaning.
The linear sweep over the same range fails only on seeds 180 and 697.
`random_cleaning_with_readers` passes seeds 1..301 in each crash mode
(release build): 21687 cleanings, at most 15 victims in one pass, no
pass at its cap and no failed bound; 2366 held views read as evicted.
`random_work_with_verify_after_every_end` passes seeds 301..401.


## Step 5b, third round: what a cleaning reads, holds and consumes

A review of the second round found no lost item, no wrong byte and no
region freed too early, and four defects in what a pass costs. Each fix
has a test in `src/archive/store/region_cleaner_cost_tests.rs` and a
mutation (`DENDRO_REGION_MUTATION`) that turns it red; each figure
before a fix is the review's fixture at the second round's code.

- **A failed marker did not stop a cleaning.** A commit writes its sync
  marker after its sync and drops the marker's error; the marker's
  failure leaves the head region and makes a change owed. The cleaning's
  next commit made the change and went on. With every marker after the
  first failing, one pass over one victim of twelve caller names left 12
  regions; now 1. A cleaning now stops before each call (a group's
  commit, a `MoveBlobs`, step 5's parts) when a change is owed. Mutation
  `FailedMarkerGoesOn`. One failure in a pass consumes at most two
  regions or positions: the open cold region or a held cold position,
  and the head region, which a failed sync or marker leaves. A pass whose
  failure left a change owed frees nothing; the frees at the end of
  another take at most the head region. A test fails each call of a pass
  in turn, its final frees included (seen reached), and finds at most 2,
  all in cleaning's count. §R7.4 said "at most a region or position for
  each of its victims", which a failed `Blobs` sync (cold region and
  head) already broke; it now says two a pass. Mutation
  `FinalFreesAreCallers`.
- **Carries that each fit were grouped into a commit that did not.**
  `carry_limit` was 4 MiB or half a region, and ignored the `Index`.
  Beside an `Index` of 2,724,336 bytes in a 4 MiB region, 20 carries of
  about 100 KiB were refused together, the victim was never cleaned, and
  each later 152-byte commit read 1,955,500 bytes. The limit is now also
  the room beside the newest `Index` and a marker, less 4 KiB of slack;
  the victim is cleaned in a few commits and the small commits read 0.
  A group that is refused is now committed one operation at a time, and
  an operation refused or not read goes to the victim's first stop
  instead of ending the step with `?`. Mutations `GroupIgnoresIndexRoom`,
  `RefusedGroupSkipsRest` (with a test limit that groups every carry).
- **A stream that could not fit was refused after the streams before it
  were read.** 60 streams of 180 KiB followed by one of 6.4 MiB cost
  10,879,660 bytes of reads at each 152-byte commit. Every stream's and
  name's size is now checked before step 2 reads a row, so a victim
  refused for size is refused with nothing written: 0 bytes. A damaged
  blob among 16 cost 1.2 to 1.5 MB at each segment drop, since any
  change of the live count allowed a retry. A refused victim is now
  chosen again only once both its live count and the base head region
  have changed: 0 bytes at each drop, one retry after the change.
  Mutations `FitCheckedWhileReading`, `RefusedRetriedOnCount`.
- **Step 4 read every name's rows before its first commit.** A victim
  with 40 names of 2.7 MiB read 110,613,240 bytes before the first carry
  was written. Steps 2 and 4 now read one operation at a time and commit
  a group before an operation that would take it past the limit, and
  when it reaches the limit; step 3 reads at most 4 MiB or half a region
  of blobs a `MoveBlobs` (one blob alone when larger). The same
  fixture now reads 2,782,568 bytes before the first carry, one name's
  2,764,800 bytes of rows and their framing; the test asserts under
  3 MiB. Mutation `GroupsBuiltFirst` (110,630,480 bytes under it).
- **A failed growth that is not `ENOSPC` never paused cleaning.** With
  growth failing (`EFBIG`, say), each 10-byte commit read 1,228,800
  bytes; a pass that met a failed growth now pauses cleaning as after
  `ENOSPC`, until the head region changes: 0. Mutation
  `GrowthFailureNoPause`.
- **Four mutations passed every cleaner test**; each now has one:
  `CleanPausedForGood` (cleaning never resumes after a failed pass on a
  full volume), `UnreadForGood` (a read that failed once leaves its
  region for good), `StopLeavesChangeOwed` (a change a cleaning could not
  start is left owed), `FinalFreesAreCallers` (above).

Spec text corrected with the code: §R7.4's candidate rule and refusal
paragraph (the retry rule, and the size checks before any row is read,
which for a name read the framing and meta of its runs), steps 2 to 4
(the group limit, one operation at a time, a refused group), the stop
on a failed marker, and the cap paragraph's figure; §R7.7's
`regions_uncleanable`.

**Fixtures that cleaning changed.** With the merge of the copies, one
copy test failed:
`copy_sources_into_that_meets_evicted_after_staging_drops_what_it_staged` saw no restart. Its setup's region change ran a
pass (`space_stats` showed one cleaning before the test's reader
opened) that moved the segment the test frees out of region 0, so the
free evicted nothing. Its writer now runs with cleaning off, and the
test asserts no cleaning before the reader opens; it restarts once
again. To find other tests that pass without reaching their case, a run
of every test with each cleaning logged by test name found cleaning
under the cleaner's own tests and these: in `copy_size_tests`, the two
random copy tests and
`a_copy_sizes_commits_beside_an_index_grown_by_clock_offsets`, where cleaning in the source does not change the
copy's `Index`, which is what that test sizes against; in `copy_tests`,
`copies_of_a_cleaned_file_hold_the_contents_of_the_uncleaned_one`,
which cleans on purpose; three tests of `tests/publish_synced.rs`,
whose case (a commit whose sync failed is never shipped) is checked
before the region change that cleans, and whose later check shows a
carry is not shipped again; and the writer threads of
`tests/replicate_resume.rs` and `tests/resume_kill.rs`, which compare
whole contents. No conversion test and no other copy or replication
test cleaned. The copy tests built on `old_regions` already ran with
cleaning off. A new test,
`copies_while_the_sources_writer_cleans_hold_its_contents`, has the source's writer clean while `snapshot_into` and
`copy_sources_into` read: six cleanings, a freed position reused, one
restart, and the writer's contents copied (red under
`HeadsWaitForOpen`).

**Counts at this round's code** (rustc 1.101.0). `cargo test
--all-features --no-fail-fast` passes 1214 tests (17 ignored); `cargo
test --no-default-features --features archive` passes 569 (2 ignored);
fmt, the four clippy runs, the docs and `check-wasm.sh` pass.
`SIM_IN_ORDER=1 SIM_LAYOUT=regions run-seeds.sh adversarial 0 1000 4`
exits 0: of the 1000 seeds, 841 cleaned a region, 893 freed a head
region while the writer ran, 168 ended a pass on a failure and 429
refused a cleaning. The linear sweep over the same range fails only on
seeds 180 and 697. `random_cleaning_with_readers` passes seeds 1..301
in each crash mode (release build): 21673 cleanings, at most 15 victims
in one pass, no pass at its cap and no failed bound; 2376 held views
read as evicted. `random_work_with_verify_after_every_end` passes seeds
1..301. `scripts/fuzz.sh 60 open_bytes open_path verify writer_open`
found nothing (39279, 27170, 28230 and 6198 runs). Each test this round
added was seen red under its mutation on this code.

## Step 5b, fourth round: reads that grew with the names, and the retry rule

A review of the third round found one cost defect, one retry rule that
kept a region for no reason, and mutations no test caught. Tests are in
`src/archive/store/region_cleaner_cost_tests.rs` unless named otherwise;
each names the mutation (`DENDRO_REGION_MUTATION`) that turns it red.

- **Cleaning many caller names read quadratically.** The fit check and
  step 4 each read the framing and meta of every record holding a name's
  runs, for that name alone. A cleaning groups thousands of names into
  one commit, so the next cleaning of that region read the same record
  twice per name. With 2,000 names of 60 characters and one 20-byte row
  each, in 4 MiB regions, one `prune_wal` that ran a cleaning read
  872,296,000 bytes (4,000 names: 3,488,592,000). The review's trial
  fix, a cache of the last 8 decoded records, misses every time when the
  names' rows lie in more than 8 records visited name by name, so it
  was not taken. Now `walk_caller_rows` (`regions/clean.rs`) walks, in
  file order, the records of many names' runs, each once, and hands each
  row's place to its name. The fit check walks the records of all the
  victim's names once, keeping a size per name; step 4 takes the names
  in batches whose sizes sum to at most the carry limit (one name alone
  when larger) and walks the records of each batch once. What it holds
  besides the group is the runs of the names (copied from the catalog),
  one record's meta and decoded operations at a time, and the places of
  one batch's rows, which the batch's sizes count at 24 bytes and the
  row's length each, so at most the carry limit; all of it is dropped
  when the cleaning returns. Figures (bytes read by the commit that runs
  the cleaning), before under `CallerRowsReadPerName` and after: 2,000
  names in one record, 808,296,000 and 444,128; 500 names each with a
  row in each of 20 records, 1,011,320,000 and 2,062,560; the public
  calls only (each row its own commit, then cleaned twice),
  872,296,000 and 476,128 at each cleaning after the first. Steps 2 and
  3's streams and step 4's documents do not read record meta: their
  rows' and bodies' places are in the catalog. 2,000 streams in one
  record and 2,000 document revisions, cleaned three times, read 46,000
  bytes a cleaning, the rows and bodies exactly.
- **A refused victim is held until the head region changes.** The third
  round held it until both its live count and the head region changed.
  A victim is at most half live, so what makes its carry too large is
  mostly rows in other regions; when retention removes those, the
  victim's own count does not change, and it was never tried again on
  that handle. With stream `big` holding 5 MiB in earlier regions and
  one row in the victim, the victim stayed in use through four region
  changes after `big`'s old rows were retired (the review saw twelve). A retry for each head region
  costs at most one cleaning's reads for each region's worth of writes.
  `a_refused_victim_is_tried_again_when_the_head_changes`, red under
  `RefusedHeldUntilCountChanges` (the old rule); `RefusedRetriedOnCount`
  keeps its meaning (a count change alone allows a retry) and its test.
- **Mutations no test caught**, now each with a test:
  `ChangeGrowthNotCounted` (the growth a carry's region change needs
  fails and is not counted: ten 10-byte commits after it read 7,864,320
  bytes; now 0), `GrowthFailedNeverReset` (a failed growth pauses
  cleaning after every later failed pass, seen with a later failure of a
  `Blobs` write, which keeps the head region), `FitCheckSkipsNames`
  (the other items of a victim are moved before its name is refused:
  3,360 bytes cleaned where 0 should be), `MoveChunkIgnoresBytes` (in
  16 MiB regions, a victim's 6 MiB of blobs read in one call before the
  first write of step 3), and the three places a cleaning checks that no
  change is owed: before a `MoveBlobs` (`MoveIgnoresOwed`, a second
  region left), before step 5 (`PartsIgnoreOwed`, the cleaning counts as
  complete though its `MoveBlobs` marker failed) and between the single
  retries of a refused group (`RetriesIgnoreOwed`). `ColdGrowthNotCounted`
  and `FitCheckSkipsStreams` were caught by existing tests.
  `NoCarrySlack` has no test: `carry_len` counts each row's meta
  exactly (24 or 32 bytes) and 64 bytes an operation against about 25
  and the name, so a group's estimate exceeds its encoded operations by
  some 30 bytes an operation, and a group the slack would have saved is
  refused with nothing written and committed one operation at a time.
  The review found that the `cancel_punches` calls in `change_at` and
  `open_cold`, each removed alone, changed nothing a test sees, since
  `free_positions` cancels too; they stay, as a guard for a position
  freed another way.

Spec text: §R7.4's refusal paragraph (what a refusal leaves: the
victim's other items are still moved, by the same step and the later
ones to step 4, and step 5 is not done; the retry rule; each record read
once), §R7.4's figure of two regions a pass (which failures end a pass;
a failure in the frees of a region change inside it does not, unless it
leaves the head region; the position held can be for a head region's
header), §R7.7's `regions_uncleanable`; in `src/archive/types.rs`, the
rustdoc of `Layout`, which said the region writer does not clean, and of
`regions_uncleanable`.

## Step 6: copies, conversion and the publisher

**What was built.** Plan step 6, from main with the writer's parts
(#179) merged.

- *The region writer in memory.* The writer's calls on the file
  (`write_at`, `sync`, `grow_to`, `write_zeros`, `punch`, the block
  size, a slot read) go through `Media`, so a region file can be built
  in a buffer. `LogWriter::create_in_memory_as` and `create_on_as` take
  a layout. This is what `serialize` of a region file needs.
- *Dense copies* (§R9). `snapshot_into` and `serialize` write the
  source's layout: a region file with its `region_bytes`, or a linear
  file as before (`dense.rs`, `layout_of`). Into a region file the copy
  writes rows and caller rows, then every segment in order of
  `last_ts`, then documents. Each commit is sized to the room the head
  region has when its first operation is pushed, or to an empty
  region's when that operation does not fit there
  (`LogWriter::region_room`, `region_batch_room`). Round 1 took an
  empty region less the larger of T and the newest `Index`, 64 bytes of
  `INDEX_SLACK` and 64 KiB of `ROOM_SLACK`; the second round below
  replaced that with the change's `Index` as planned.
  The writer itself writes the `Index` at each region start and before
  `Closed`, moving entries into parts when one would exceed T, so the
  copy only has to fill regions. Operation lengths come from
  `ops::op_lens`, which encodes an operation's meta without copying or
  checksumming its blobs.
- *Reading the source* (`copy_read.rs`). A copy of a region file reads
  the blobs it needs ahead of its writes, sorted by region `seq` and then
  log address, up to 256 MiB (`PREFETCH_BYTES`); the rest are read as
  the copy writes them. The read-ahead lives on the `Archive`, is taken
  by the copy's own blob reads (`read_blob`), and is emptied when the
  copy's `restarting` returns (since the second round; before, when the
  outermost `read_snapshot` returned) and when the view is opened again.
  `Archive::restarting` runs a copy in one view and, on `Evicted`, opens
  the file again and runs it again, three runs in all; inside a caller's
  `read_snapshot` it runs once, since opening again would move the
  caller's view. `snapshot_into`, `serialize` and `copy_sources_into*`
  use it. Before this step `copy_sources_into*` did not restart at all,
  though FORMAT-v6.md §11.3 said they did.
- *`copy_sources_into*`.* Every carried source's rows, caller rows and
  clock observations are staged first, then every segment in order of
  `last_ts` (a materialized tail segment among them), then the stream
  bounds, then the documents. Bounds after segments is only the order
  used: a segment staged below a bound recorded first is not refused,
  and moving the bounds first breaks no test. One order for both destination layouts, as
  FORMAT-v6.md §11.3 already stated for rows before segments.
- *Conversion.* `ArchiveMut::open_with_layout(path, Layout::Regions)`
  of a v4 or v5 file converts it in place to a region file, by the same
  steps as the linear conversion; only the copy's writer and the
  writer adopted at step 8 differ. The copy orders segments by
  `last_ts` into a region file and sizes commits as the dense copy does.
  The readers' conversions (`Archive::open`, `open_bytes`,
  `copy_forward`) still write linear copies.
- *The publisher* already read through `read_synced`, whose region view
  is §R8's synced view; nothing in it changed.
- *Testing on both layouts.* With `test-support`,
  `DENDRO_TEST_LAYOUT=regions` (or `regions:<MiB>`) makes
  `ArchiveMut::create` and `ArchiveMut::open`, and so `Writer` and
  `Subscriber`, write the regions layout. Each replication test file
  has a test that runs the file's binary again in a child with it set,
  the tests that write a commit over 8 MiB on 128 MiB regions, and
  checks the child writes region files (header bit 0).
  `tests/convert.rs` loops over both layouts in each test that opens a
  v4 or v5 file for writing; `convert-open` takes `--regions`.

**Public API.** Added: `ArchiveMut::create_with_layout_and_faults` and
`ArchiveMut::open_with_layout_and_faults`, both behind `test-support`.
Changed: `ArchiveMut::open_with_layout` with `Layout::Regions` converts
a v4 or v5 file where it refused one; `snapshot_into` and `serialize` of
a region file return a region file; `copy_sources_into*` restart on
`Evicted` and stage in the order above.

**Directed tests and the mutations each was seen red under.**

| test | mutation |
|---|---|
| `copy_tests::a_snapshot_of_a_region_file_is_a_dense_region_file_with_its_contents` | `layout_of` returns `Linear`; the copy not sorted by `last_ts` into a region file |
| `copy_tests::a_copy_restarts_when_a_region_it_reads_is_freed_and_reused` | read-ahead sorted newest `seq` first; `ATTEMPTS` 1 |
| `copy_tests::a_copy_that_meets_evicted_on_every_run_fails_after_three` | `ATTEMPTS` 1; `ATTEMPTS` 4 |
| `copy_tests::copy_sources_into_each_pair_of_layouts_carries_the_contents` | `copy_sources_into`'s segments not sorted by `last_ts` |
| `copy_tests::copy_sources_into_restarts_on_evicted` | `copy_sources` in `read_snapshot` in place of `restarting` |
| `tests/convert.rs` `an_in_place_conversion_interrupted_at_any_call_loses_nothing`, `archive_mut_open_of_a_repeated_source_uuid_keeps_later_ones_under_fresh_uuids` (regions runs) | `in_place` writes the linear layout whatever the writer's |
| `tests/publish_synced.rs` `an_unsynced_commit_of_a_region_file_is_not_published` | the publisher's `read_synced` calls replaced by `read_snapshot`; `read_synced`'s region view opened and refreshed with `synced` false |
| `convert::tests::a_regions_writer_converts_a_v5_file_in_place` | `ArchiveMut::open_with_layout` converts to the linear layout whatever its argument |
| `convert::tests::a_large_v5_file_converts_to_a_dense_region_file` | the conversion's segments not sorted by `last_ts` into a region file |
| `every_test_here_passes_on_region_files` (seen in `tests/publish_synced.rs`) | `DENDRO_TEST_LAYOUT` ignored, every create linear |

`tests/regions_open.rs` asserted that a copy of a region file is linear;
it is now `a_region_file_copies_to_a_region_file`, and checks that both
copies open for writing only with the source's layout.

The two restart tests free and reuse a region with a second handle,
`ArchiveMut` on the same file, from a hook the read-ahead calls after
each blob (`copy_read::set_after_read`): the region the first read came
from is freed (`free_for_test`, a tombstone and a punch) and the next
head region takes its position, so the second read in it is `Evicted`.
The every-run test frees one region per run, three regions in all, and
asserts two restarts and `Evicted`. The snapshot test's recording, with
T at 6 KiB, has three sources of 40 metadata keys and 240 segments of
48 KiB; its copies span at least three head regions, each `Index` is
at most T, and the newest names parts. `check_dense` also asserts each
head region but the last holds all but less than two segments and T of
its room.

The conversion crash test runs its fault sweep (every call of a
fault-free run failed in turn, once as a crash and once alone) for each
layout; the call count is measured per layout.

**Counts at this round's code.** `cargo test --all-features --no-fail-fast`:
1070 passed, 14 ignored, in 63 test targets; `cargo test
--no-default-features --features archive`: 519 passed, 2 ignored. The
regions sweep `SIM_IN_ORDER=1 SIM_LAYOUT=regions run-seeds.sh adversarial 0
1000 4` passes every seed; the linear sweep over the same range fails only
on seeds 180 and 697.

### Second round: the review's findings

The review reproduced two blocking findings; both are fixed, each with
tests that fail without the fix.

- *All rows of one stream or one name were one operation.* An operation
  is not split between commits, and a commit fits one region, so 1,000
  caller rows of 10 KiB under one name at 8 MiB regions failed in
  `snapshot_into`, `serialize` and a v5 conversion ("a commit of
  10264088 bytes does not fit a region"). Into a region file, a copy now
  starts a new row operation every 256 KiB of blobs, unless one row is
  larger (`ROW_OP_BYTES`, `RowOps` in `writer/regions.rs`, shared by
  `dense.rs` and `convert/mod.rs`). A linear copy still puts every row of
  a stream, or of a name, in one operation.
- *Commits were sized beside the newest `Index` plus 64 KiB.* The region
  change before a commit writes an `Index` of everything committed
  since, and when what is committed is entries that do not move into
  parts (documents, clock offsets), that `Index` grows by more than any
  fixed slack: at 4 MiB regions, 12,000 documents of 250 bytes then 30 of
  100 KiB, or 120,000 clock offsets before 12 segments of 300 KiB, failed
  ("does not fit a region of 4194304 bytes less the region change's
  Index of 1212336 bytes"). `region_batch_room` now sizes a commit whose
  first operation does not fit the head region from
  `plan(&catalog).len + INDEX_SLACK`, the measure `region_commit` uses,
  and `ROOM_SLACK` is gone. `plan` runs only for such a commit, which
  then changes region, so at most once more per region change than
  before; the change plans the same catalog again.

Also fixed or stated:

- A copy whose segment filled most of a region beside a small `Index`
  in the source, after which entries that stay inline grew the `Index`
  (a segment of 4 MiB less 100 KiB, then 20,000 clock offsets), is
  refused: the copy writes rows and offsets before segments. Not
  redesigned; stated on `snapshot_into`, `serialize` and in §R9, and
  tested as refused with no file left.
- `copy_sources_into*` say that into a region file the transaction must
  fit one region beside its `Index`, and is refused with nothing written
  otherwise; a test checks the destination's bytes are unchanged.
- The reason round 1 gave for staging stream bounds after segments, that
  a bound above them would refuse them, was false: a segment staged
  below a recorded bound is accepted, and bounds first breaks no test.
  It is only the order used.
- The rerun on region files (`tests/support/region_files.rs`) passed when
  the child ran only the probe test. It now lists the binary's tests
  (`--list`) and requires the child to pass or ignore every one it should
  run.
- The conversion crash sweep into regions ran 15 calls in one region. An
  in-crate sweep (`convert::tests::a_conversion_to_regions_with_changes_and_parts_interrupted_at_any_call_loses_nothing`)
  converts two sources of 30 segments of 150 KiB with T small: 36 calls,
  three head regions, and parts named by the newest `Index`, each asserted.
  Each crash and failure point leaves the v5 file or the copy with the
  file's contents, and the next open verifies at `Depth::Full`.
- The restart test met `Evicted` in the read-ahead, before anything was
  staged. A test now sets the read-ahead to 0 bytes
  (`copy_read::set_prefetch_limit`) and frees the region of the second
  source's segment from the encoder, while the first source's rows are
  staged.
- The read-ahead is released when the copy's `restarting` returns, on
  an error too. Before, up to 256 MiB stayed held until the caller's
  outermost `read_snapshot` ended. One constant, `PREFETCH_BYTES`, now
  serves both copies.
- `serialize` of a region file is whole regions, at least one: an empty
  file of 128 MiB regions serializes to 134,221,824 bytes. Stated on
  `serialize` and in FORMAT-v6 §11.2, which said both copies were exactly
  their log.
- A conversion now drops each stream's caller-index map after its last
  segment.
- "at most three times" in FORMAT-v6 §11.2, §11.3 and §R9 now reads
  "three runs in all".

**Directed tests of the second round and the mutations each was seen red
under.** Each mutation was run against the tests named, at this round's
code.

| test | mutation |
|---|---|
| `copy_size_tests::row_ops_split_only_into_a_region_file` | `RowOps::add` never splits |
| `copy_size_tests::live_rows_of_one_stream_over_a_region_are_copied` | `RowOps::add` never splits |
| `copy_size_tests::caller_rows_of_one_name_over_a_region_are_copied` | `RowOps::add` never splits |
| `convert::tests::rows_of_one_name_or_stream_over_a_region_convert_to_a_region_file` | `RowOps::add` never splits |
| `copy_size_tests::a_copy_sizes_commits_beside_an_index_grown_by_documents` | round 1's room (the larger of T and the newest `Index`, plus 64 bytes and 64 KiB); no `Index` in the room |
| `copy_size_tests::a_copy_sizes_commits_beside_an_index_grown_by_clock_offsets` | the same two |
| `copy_size_tests::random_sources_and_their_copies_hold_the_same_contents` | `RowOps::add` never splits; no `Index` in the room |
| `copy_size_tests::random_sources_written_with_failures_and_their_copies_agree` | `RowOps::add` never splits; no `Index` in the room |
| `copy_size_tests::copy_sources_into_a_region_file_over_a_region_is_refused_with_nothing_written` | `region_commit`'s check against the planned `Index` skipped (the change is written, then the commit refused) |
| `copy_size_tests::a_segment_that_fit_only_beside_a_small_index_is_not_copied` | the dense copy writes no clock offsets |
| `copy_size_tests::serialize_of_an_empty_region_file_is_one_region` | `layout_of` returns `Linear` |
| `copy_tests::copy_sources_into_that_meets_evicted_after_staging_drops_what_it_staged` | `tx.atomic` removed from `copy_sources` |
| `copy_tests::a_copy_inside_a_callers_snapshot_runs_once` | `restarting` restarts inside a caller's `read_snapshot` |
| `copy_tests::a_copy_releases_its_read_ahead_when_it_returns` | the release in `restarting` removed |
| `convert::tests::a_conversion_to_regions_with_changes_and_parts_interrupted_at_any_call_loses_nothing` | step 3's removal of stale copies skipped |
| `every_test_here_passes_on_region_files` (seen in `tests/follow_onto_v5.rs`) | the child runs only the probe test: "6 tests expected: 1 passed" |

The two random tests write 8 seeds each, of 40 to 160 random operations
(sources with metadata, segments up to most of a region, live rows,
caller rows, documents, deletions, clock offsets; the second with
injected write failures), with small parts on every other seed. Each
checks a snapshot of a reader, a snapshot of the writer and `serialize`
against the source, at `Depth::Full`, after writes to each copy, and a
copy of each copy.

**Counts at the second round's code**, rustc 1.101.0: `cargo test
--all-features --no-fail-fast`, 1085 passed, 14 ignored, in 63 test
targets; `cargo test --no-default-features --features archive`, 532
passed, 2 ignored. The regions sweep `SIM_IN_ORDER=1 SIM_LAYOUT=regions
run-seeds.sh adversarial 0 1000 4` passes every seed; the linear sweep
over the same range fails only on seeds 180 and 697. `scripts/fuzz.sh 60
open_bytes open_path verify writer_open` (nightly, as the script
defaults) found nothing.

### Third round: row meta, and tests for what survived

Main was merged in (the open's zeroing of a header held in part). Its
`clear_partial_header` wrote through `LogWriter::file()`, which this
branch removed; it writes and syncs through the writer's media now. The
five directed simulation tests main added pass, and fail with the call
removed from the open.

The review reproduced one blocking finding:

- *A row operation counted only its rows' blobs.* A row also takes meta
  in its operation, 24 bytes for a caller row (`ts`, blob reference) and
  36 for a live row (stream id, `ts`, `wall_offset`, blob reference), so
  many small or empty rows of one name or stream still made one
  operation larger than a region: 400,000 empty caller rows at 8 MiB
  regions failed in `snapshot_into`, `serialize` and a v5 conversion ("a
  commit of 9600088 bytes does not fit a region of 8388608 bytes"),
  which a linear copy writes. `RowOps::add` now counts each row as its
  blob and `ROW_META_BYTES`, 36, the most a row takes, so an operation
  is at most 256 KiB besides the operation's header and name, or one
  row. Round 2's "every 256 KiB of
  blobs" above is the old rule. The other ops a dense copy writes are
  sized by `op_lens`, meta included, one op at a time, so no other size
  was computed from blobs alone.

Also fixed or stated:

- The copy limit names a segment, document or row that filled most of a
  region, and a large metadata map among what grows the copy's `Index`
  (§R9, `snapshot_into`, the CHANGELOG).
- A v4 or v5 file with a blob over a region is refused by a region
  writer and left unchanged; a larger `region_bytes` converts it
  (`open_with_layout`, the CHANGELOG).
- `copy_sources_into*` say that the encoder and the spec's filters can
  be called again, in up to three runs; the CHANGELOG says each blob
  read ahead is released when the copy uses it, the rest when it returns.
- A copy of a linear source no longer collects its blob references,
  caller-row records included, for a read-ahead that reads none.
- A reopen no longer clears the read-ahead: `restarting` reopens only
  after its `read_snapshot` returned, which released it.
- `tests/resume_copy.rs` and `tests/resume_kill.rs` are rerun on region
  files. In `resume_copy`, a tick dropped after retries is reported in
  each layout's words ("dropped a write"; "the writer stopped after
  repeated failed writes"), and the test expects the one of the layout
  it runs on.

**Directed tests of the third round and the mutations each was seen red
under**, at this round's code.

| test | mutation |
|---|---|
| `copy_size_tests::empty_caller_rows_whose_meta_exceeds_a_region_are_copied` | `RowOps::add` counts blobs only |
| `copy_size_tests::one_byte_caller_rows_whose_meta_exceeds_a_region_are_copied` | the same |
| `copy_size_tests::one_byte_live_rows_whose_meta_exceeds_a_region_are_copied` | the same |
| `copy_size_tests::a_v5_file_of_empty_caller_rows_whose_meta_exceeds_a_region_converts` | the same |
| `copy_size_tests::row_ops_split_only_into_a_region_file` (an empty-row case added) | the same |
| `tests/regions_open.rs` `copies_of_empty_caller_rows_whose_meta_exceeds_a_region` | the same |
| `copy_size_tests::small_operations_fill_a_region_to_the_brim` | the marker left out of `region_room`; out of `region_batch_room`; `INDEX_SLACK` left out of `region_batch_room` |
| `copy_tests::a_copy_reads_every_blob_ahead_oldest_region_first` | the read-ahead not sorted; documents not read ahead |
| `copy_tests::the_read_ahead_answers_only_the_reference_it_read` | `take_prefetched` ignores the reference |
| `convert::tests::a_small_v5_file_converts_to_one_whole_region` | `create_on_as` does not extend the file to region 0 |
| `convert::tests::a_large_v5_file_converts_to_a_dense_region_file` (one commit in each head region added) | the conversion's batch sized to `region_room` |
| `convert::tests::a_v5_segment_over_a_region_is_refused_and_converts_at_a_larger_region` | the refused copy not removed |
| `writer::memory_media_tests::memory_media_zero_what_was_written` | in memory, `write_zeros` does not write zeros |
| `every_test_here_passes_on_region_files` in `tests/resume_copy.rs` | the test expects the linear message on both layouts |

The read-ahead test puts a document in the oldest region, the second
source's segment in the next, and the first source's segment, live row
and caller row in the newest, so the catalog's order is not the order of
`seq`. The region-0 test converts at 64 MiB regions: at 4 MiB or 16 MiB,
the conversion's commits write zeros ahead (§R7.5, 8 MiB each) to the
region's end, and the file is whole without the extension. Two of the
reviewer's mutations were tested at their own level, and their code
stays: `take_prefetched`'s reference check, and in-memory zeros, which
matter only for zeros over bytes written before, which a dense copy into
memory never writes. (This round said the reference check mattered only
for a damaged file. It matters on a sound one: an empty blob and the
blob after it have one offset, so the offset alone does not name a blob.
The fourth round below tests it on such a file.) The reopen's clear did nothing, and is
gone.

The new row-meta tests use a lighter check than `check_copies`: both
copies, their contents against the source's, `region_bytes`, and a
writer open, without `verify` or a copy of each copy, since a source of
200,000 rows makes those the bulk of the run.

**Counts at the third round's code**, rustc 1.101.0: `cargo test
--all-features --no-fail-fast`, 1104 passed, 14 ignored, in 63 test
targets; `cargo test --no-default-features --features archive`, 540
passed, 2 ignored. `SIM_IN_ORDER=1 SIM_LAYOUT=regions run-seeds.sh
adversarial 0 1000 4` exits 0: of the 1000 seeds, 977 wrote a part, 44
rewrote one, 799 stopped naming a part all of whose entries had died,
and 581 freed a cold region, as at main's code, since the writer did not
change. The linear sweep over the same range fails only on seeds 180 and
697. `scripts/fuzz.sh 60 open_bytes open_path verify writer_open`
(nightly, as the script defaults) found nothing.

**Not built.** Shipping to object storage (§R10 from its second
paragraph), and the cleaner. The background `Writer` still has no layout
option outside the test variable.

### Fourth round: main's cleaning operations, and rows beside a large `Index`

Main was merged in (Step 5a, the cleaning operations). `put_op` takes the
region file's space now; `op_lens` passes none, since a copy never writes
a `MoveBlobs`. The cleaning calls wrote through `LogWriter::file()`, which
this branch removed; they write and sync through the writer's media.
`copies_of_a_cleaned_file_hold_the_contents_of_the_uncleaned_one` copies a
file whose segments were moved to cold regions and whose caller rows and
documents were carried, three rounds of each with a region change
between: `snapshot_into`, `serialize`, and `copy_sources_into` into both
layouts hold the contents the file had before.

Two defects were found in the merged code:

- *A row operation was up to 256 KiB whatever room the head region had
  left.* So `snapshot_into`, `serialize` and a conversion refused rows
  that each fit, beside an `Index` grown near a region less 256 KiB:
  600 rows of 1,000 bytes after 250,000 clock offsets at 4 MiB regions
  gave, in `snapshot_into`, "a commit of 262192 bytes does not fit a
  region of 4194304 bytes less the next Index" for live rows, and "a
  commit of 259160 bytes …" for caller rows, as a v5 conversion of the
  same offsets and caller rows did; and caller rows under a name of 2 MiB less
  50 KiB, which the `Index` and the operation each hold, gave, in
  `snapshot_into`, "a commit
  of 2305112 bytes does not fit a region of 4194304 bytes less the
  region change's Index of 2046376 bytes". Both batchers (`dense.rs`,
  `convert/mod.rs`) now halve a live-row or caller-row operation of more
  than one row whose commit alone does not fit the room, and push each
  half again. Each half has fewer rows, so halving ends; an operation of
  one row is pushed as it is, and the writer refuses it as before, with
  no file left. The decision to halve rather than to document a limit:
  the rows each fit, and the source took them.
- *The read-ahead passed over the blob after an empty one.* It keeps one
  blob for each offset, and an empty blob has the offset of the blob
  after it, so when the empty one sorted first the other was not read
  ahead (its own read then read it). `prefetch` passes over empty
  blobs. For the same reason the reference check of `take_prefetched`
  matters on a sound file: an empty caller row and the segment after it
  in one commit have one offset. The third round said it mattered only
  for a damaged file; that text is corrected above and in
  `copy_tests.rs`.

Text corrected: which copies write rows in operations of at most
256 KiB (`snapshot_into`, `serialize`, a conversion; `copy_sources_into*`
stage a stream's or a name's rows as one operation), in the CHANGELOG and
§R9; that on a reader of a region file each run of `copy_sources_into*`
also calls the filters before it copies anything, for the read-ahead; that what a copy refuses is
one row, a caller row with its name, since several rows are split; the
doc of `Archive::prefetched`, which said a reopen empties it; and the
module doc of the region writer, which said cleaning was absent.

**Directed tests of the fourth round and what each was seen red under.**

| test | red under |
|---|---|
| `copy_tests::copies_of_a_cleaned_file_hold_the_contents_of_the_uncleaned_one` | a `CarryCallerRows` whose run the catalog does not add (red at "the source itself") |
| `copy_size_tests::small_live_rows_beside_a_large_index_are_copied` | the batchers without halving ("a commit of 262192 bytes does not fit …") |
| `copy_size_tests::small_caller_rows_beside_a_large_index_are_copied` | the same ("a commit of 259160 bytes …") |
| `copy_size_tests::caller_rows_under_a_long_name_are_copied` | the same ("a commit of 2305112 bytes …") |
| `copy_size_tests::a_v5_file_of_small_rows_beside_a_large_index_converts` | the conversion's batcher without halving ("a commit of 259160 bytes …") |
| `copy_size_tests::a_row_that_fit_only_beside_a_small_index_is_not_copied` | `snapshot_into` not removing its temporary file on an error |
| `copy_tests::the_read_ahead_holds_the_blob_after_an_empty_one` | `prefetch` without the empty-blob skip |
| `copy_tests::the_read_ahead_tells_an_empty_blob_from_the_blob_after_it` | `take_prefetched` ignores the reference |
| `copy_tests::a_copy_meets_a_freed_region_at_each_blob_it_reads` | `ATTEMPTS` of 1 ("changed under the read") |
| `convert::tests::a_conversion_to_regions_torn_or_on_a_dead_medium_at_any_call_loses_nothing` | step 3 removing no stale copy (61 files left, not 1) |

The last two cover a blob evicted after each of the seven blobs a copy
reads, with a read-ahead of one blob and of all, each of three regions
freed (more than ten restarts over the 42 cases); and an
in-place conversion that changes region and writes parts, crashed at
each call with the write torn after 1 or 100,000 bytes, and with the
medium failing from each call on. The conversion crash test that was
there (a crash with nothing written, and one failure, at each call) now
shares its body.

Main was merged in again (comments, spec sentences and simulation tests
of the region writer; no code this branch changed). §R3, §R6.2 to §R6.4
and §R9 were read against each other after the merge, and no sentence on
copies contradicts another. Each mutation in the table above was applied
alone to the merged code and turned its tests red with the message the
table gives.

**Counts at the fourth round's code, after the merge**, rustc 1.101.0:
`cargo test --all-features --no-fail-fast`, 1171 passed, 17 ignored, in
63 test targets, main's cleaning and rule tests among them; `cargo test
--no-default-features --features archive`, 567 passed, 2 ignored. The
four clippy sets, the docs build and `scripts/check-wasm.sh` are clean.
`SIM_IN_ORDER=1 SIM_LAYOUT=regions run-seeds.sh adversarial 0 1000 4`
exits 0: of the 1000 seeds, 368 committed a `MoveBlobs` (492 commits),
306 a `CarryCallerRows` (369) and 137 a `CarryDocument` (165); 989 wrote
a part, 71 rewrote one, 839 stopped naming a part all of whose entries
had died, and 640 freed a cold region, the counts of Step 5a's second
round, since the writer's calls did not change. The linear sweep over
the same range fails only on seeds 180 and 697. In a release build,
`random_work_with_verify_after_every_end` passes seeds 301..401 (90
seeds committed a `MoveBlobs`, 82 a `CarryCallerRows`, 54 a
`CarryDocument`), and `random_cleaning_with_readers` passes seeds 1..101
(5890 moves, 2996 caller carries and 1853 document carries returned;
244 held views read as evicted; 3 synced reads met the lost-marker
defect of Step 5a). `scripts/fuzz.sh 60 open_bytes open_path verify
writer_open` (nightly, as the script defaults) found nothing.

### Fifth round: sentences that overstated the code

A review of the fourth round found no data loss, wrong contents or
crash-safety hole, and no code changed in this round. It found these
sentences false or incomplete, now corrected:

- The CHANGELOG said a copy writes fewer rows in an operation "when the
  head region has less room". `push_region` halves an operation only
  when it fits neither the head region nor an empty region beside the
  planned `Index`; when only the head region is short, the writer
  changes region and the operation stays whole. It now says so.
- The CHANGELOG and §R9 counted each row of an operation of at most
  256 KiB with 36 bytes of meta, and left out the name a caller-row
  operation holds. Both now say the name is not counted.
- The rustdoc of `copy_sources_into` and `copy_sources_into_as_copies`,
  and the fourth round above, said the filters run twice in each run on
  a region source. The counts for one source with one stream were 1 and
  2 calls (source filter, stream filter) on a linear file, 2 and 3 on a
  reader of a region file, and 1 and 2 on a writing handle of a region
  file. They now say that a reader of a region file calls the filters
  once more in each run, to choose the blobs it reads ahead.
- §R9, the rustdoc of `snapshot_into` and the CHANGELOG gave one cause
  for a copy refused where its source was not. Each caller-row
  operation of the copy adds an entry to the `Index`, so many small
  caller rows can also be refused when the `Index` leaves a few KiB of
  a region: the review's case, 1,200 caller rows of 500 bytes written
  in one operation and the `Index` then grown, copies with 16 KiB of
  room left and is refused with 8 KiB.
- The doc of `region_batch_room` said the plan runs at most once per
  region change. It runs once for each commit whose first operation
  does not fit the head region, and once more for each time that
  operation is halved.

Two tests passed under a mutation and are tightened:

| test | red under | message |
|---|---|---|
| `small_caller_rows_beside_a_large_index_are_copied`, its rows now sharing a `ts` | `push_region` pushing the second half before the first | "the copy's contents differ" |
| `a_copy_reads_every_blob_ahead_oldest_region_first`, source a's segment now with a caller index, 6 reads | `copy_refs` not adding a segment's caller index | "every blob read ahead: [1, 2, 3, 3, 3]", left 5, right 6 |

Main had not moved since the fourth round's merge.

## 2026-12-31: a synced read after a lost marker before an unmarked last commit

Found by the random cleaning test, which let it pass: a synced read
after an end that failed with "not at the prev_end" was counted, not
failed, when `verify` reported a lost marker. The file is undamaged. Its
last commit was synced and has no marker after it, and the marker after
the commit before it was lost (§R2.4). A plain open steps over the lost
marker and reads everything, and `verify` at `Depth::Full` reports only
`LostSyncMarker`. A synced read failed:

    Corrupt: the log of region seq 1 ends at log address 0x100001328, not at the prev_end 0x100001368 its successor names

**The mechanism.** A synced view leaves out a last commit that nothing
shows to be synced (§R2.5), and opens again with the log cut at that
commit's start (`open_region_view`, `open_capped`). The cut log was read
with the check for a base region's `prev_end`: it had to end at the cut
exactly. The walk of the cut log reaches the commit before the lost
marker, finds nothing that checks at its end, and tries §2.4's
lost-marker rule, which needs the record 64 bytes on. That record is
the commit left out, at the cut, outside the log the walk reads. So the
log ends 64 bytes (0x40) before the cut, and the check refused it,
naming a successor the file did not have.

**The rule** (§R8.1, "A synced view's cut"). A cut log ends at the cut,
or 64 bytes before it when nothing checks in those bytes and the log's
last record and the record at the cut are the two sides of a lost
marker (`is_lost_marker`). `region_log` takes a `LogEnd`: `Open` for
the newest head region, `PrevEnd { successor }` for a base read to a
`prev_end`, which must end there exactly as before and whose error now
names the head region whose `prev_end` it is, and `Cut`, whose error
says where the cut was (`cut_after_lost_marker`).

**Where else a log is read to a bound.**

- A base region whose `prev_end` follows a lost marker: the record that
  ends at `prev_end` is a commit, an `Index` or a `Closed` whose sync
  returned (§R2.4, §R6.3), inside the bound. When it is a commit, the
  walk steps over a lost marker before it. A `Closed` follows an
  `Index`, not a marker, so no marker can be lost just before it. A
  marker just before an `Index` there cannot be lost by a power loss: a
  marker is lost only when the sync of the record after it has not
  returned (FORMAT-v6 §2.4, "A lost sync marker"), and that `Index`'s
  sync returned and covers the marker written before it. Not affected;
  `a_synced_read_to_a_prev_end_after_a_lost_marker`.
- `region_held_back` in a refresh pops the last commit from what the
  refresh found and never cuts a log. A refresh that opens again goes
  through `open_region_view` and was affected, as the test shows: a view
  whose last record was the lost marker finds its tail gone and opens
  again.
- The publisher opens through `read_synced`, the same path.
- `verify` of a held view caps at the view's end. When the view's last
  record is a marker, a commit is written after it and the marker is
  then lost, the cut log ends 64 bytes before the cut and the allowance
  applies. The open lists that marker with the lost markers it stepped
  over, so `verify` reports `LostSyncMarker` at the offset a fresh open
  reports, at either depth. Before the change it reported `Corrupt`.
  In a region file only `verify` reads that list from a capped open; a
  writer's open is never capped, and the linear writer's list comes
  from the linear open. The marker lies after the log's last record, so
  the forward read's list, built from gaps between records, cannot hold
  it too.
- The linear layout cuts the file (`Capped`) and `log::open` takes the
  log wherever it ends; not affected.

**Tests** (`store/synced_lost_marker_tests.rs`). Run against main's
`log.rs`, `region/open.rs` and `random_clean.rs`, with the tests of this
change, 7 of 11 fail:

| Test | On main |
|---|---|
| `a_synced_read_of_an_unmarked_commit_after_a_lost_marker` | `Corrupt` "not at the prev_end" |
| `a_synced_refresh_reaches_an_unmarked_commit_after_a_lost_marker` | the same |
| `a_publisher_opens_on_an_unmarked_commit_after_a_lost_marker` | the same |
| `a_cut_log_short_of_the_cut_without_a_lost_marker_is_corrupt` | its first capped open, of the undamaged file, the same |
| `verify_of_a_held_view_reports_its_last_marker_lost` | `verify` reports `Corrupt`, not `LostSyncMarker` |
| `a_damaged_commit_before_the_cut_is_not_dropped` | `Corrupt`, but the message names a `prev_end`, not the cut |
| `a_record_at_the_cut_that_is_not_after_a_lost_marker_is_corrupt` | the same |

The last two hold on main apart from the message; they guard the
allowance, each under a mutation below. Green on main and kept as
guards: a region change between the lost marker and the last commit, a
base read to a `prev_end` after a lost marker, the linear layout, and
`a_damaged_commit_before_a_prev_end_is_corrupt`. All 11 pass with the
fix.

**The allowance must be at the cut.** The first version of
`cut_after_lost_marker` took the log's end plus 64 bytes as the cut, so
it applied wherever the log stopped one marker before a record that
framed. A file `[C0][marker lost][C1, one blob byte damaged][marker
lost][C2, no marker]`: the view cuts at C2, C1 is the cut log's final
record and its blob check fails, so the log ends at C0, and C1, 64
bytes on, frames and is numbered two more. The synced read returned
segment 0 only and dropped the acknowledged C1 with no error. The check
now receives the cut and applies only when the log ends exactly 64
bytes before it.

Each guard was seen red under a mutation, one at a time:

| Mutation | Fails |
|---|---|
| the cut taken as the log's end plus 64 bytes | `a_damaged_commit_before_the_cut_is_not_dropped` (returns `Ok`) |
| `PrevEnd` accepting any end | `a_damaged_commit_before_a_prev_end_is_corrupt` (each of its four files opens) |
| `PrevEnd` read as `Cut` | the same test, by its message only |
| `is_lost_marker` ignored, any record that frames at the cut accepted | `a_record_at_the_cut_that_is_not_after_a_lost_marker_is_corrupt` (no problem) |
| the lost marker not listed | `verify_of_a_held_view_reports_its_last_marker_lost` |
| `Cut` checked as `PrevEnd` (main's check) | the 7 tests above |

`PrevEnd` read as `Cut` gives the same outcome as `PrevEnd` on every
file a writer makes, apart from the message: the allowance needs a
record that frames at the bound, 64 bytes after the log's end, and
`prev_end` is the end of a commit, an `Index` or, when the change is
the first work after a clean close, a `Closed`, never past a marker. A
commit with operations and an `Index` are longer than 64 bytes. A
`Closed` is 64 bytes, but follows only an `Index` (FORMAT-v6 §2.4), and
the allowance needs a commit with operations as the log's last record.
The record at the cut in the last guard is an `Index` the writer wrote
in the same region after the marker: it frames and is numbered two
more, but it names itself, not the `Index` of the commit before the
marker.

**The random test.** `random_clean.rs` no longer has the allowance; it
counts the synced reads whose cut log ended at a lost marker. Without
the fix, over seeds 1 to 300 of 150 steps in each crash mode, 11 runs
reached the allowance, 12 times: seeds 2, 78, 95, 118, 221 (twice) and
235 adversarial, 193 and 267 in xfs and ext4, 233 in xfs. With the fix
the same sweep has no bad run and counts 12 cuts at a lost marker in 11
runs; the default 120 steps count 11 in 10 runs.

After the allowance was confined to the cut, release builds:
`random_cleaning_with_readers` over seeds 1 to 300 of 150 steps in each
crash mode has no bad run and counts 12 cuts at a lost marker in 11
runs; `random_work_with_verify_after_every_end` over seeds 1 to 300 has
0 bad; the regions sweep of seeds 0 to 999, adversarial, exits 0 with
1000 seeds ok. No code of the linear layout changed, so the linear
sweep was not run again.
