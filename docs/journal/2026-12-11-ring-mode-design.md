---
status: open
opened: 2026-12-11
updated: 2026-12-11
---

# A ring mode for v6 files

## Goal

Design a second layout for a v6 file, a ring of fixed-size slots reused
oldest first, for rolling buffers such as rezolus hindsight. Retention is by
row time with a byte cap. The ring never punches, never kills records for
retention and never rebases. The deliverable is a draft for the owner,
[FORMAT-v6-ring.md](../FORMAT-v6-ring.md), with each open decision in a
"Choice N (open)" block. Nothing is implemented.

Code citations are at main's fb567ff. rezolus citations are paths in the
rezolus repository at the checkout read on 2026-12-11, which depends on
dendro 0.8.3 through metriken-recorder 0.17.0 and metriken-storage 0.15.1.

## Why

A linear v6 file bounds a rolling buffer's disk use through punching and a
rebase while writing (FORMAT-v6 §10). Gate 2's I3 run of hindsight measured
the result: allocated size between 26 and 88 MB, apparent size reaching
1 GiB before each rebase, three rebases in 4 hours, and a growth statistic
that moved with the rebase cycle more than with the data
([container entry](2026-11-18-single-file-log-container.md), "S3 (I3)").
Disk use depends on seal timing, index cadence, punch granularity and
whether the filesystem punches at all. The simulation and the TLA+ model
found most of their faults on that path: of the deterministic simulation's
seven findings, 2, 4 and 6 involve a punch or the zeros ahead of the log
([simulation entry](2026-12-09-deterministic-io-simulation.md)), and so do
the model's findings 1 to 4 and 6
([model-checking entry](2026-12-09-model-checking-the-v6-protocol.md)).
The simulation's finding 3 involves neither: an open's forward read meets
an `Index` the writer appended after the open's search. Corrected
2026-12-11: round 1 of this entry counted finding 3 with the punch
findings.

A design with one file per slot was ruled out before this entry: rezolus's
viewer, MCP tools and `recording metadata` open the hindsight buffer as
one ordinary archive, live (rezolus `src/hindsight/buffer.rs`, header
comment). Off-the-shelf stores were ruled out by the lead from memory,
not checked here (see "Ruled out").

## What hindsight writes

Read from rezolus and its dependencies, not measured:

- One source per buffer. Labels: `host`. Metadata: producer name, component
  and version, the agent's `/systeminfo` and `/metrics/descriptions` JSON
  bodies as strings, and the recorder's session entries
  (`src/recorder/agent_probe.rs`, metriken-recorder `recorder.rs`,
  `add_source`). No documents, caller rows or bounds.
- Streams: one per acquisition group, plus an `<table>/occupants` stream
  per long table (metriken-storage `src/writer.rs`, module comment). Round
  1 used 49, from the dendro journal's 9.6-hour rezolus archive. The
  recording measured in round 2 ("Hindsight's bytes") has 112.
- Source metadata sizes: round 1 took 95 to 77,980 bytes from the rezolus
  archives in `site/viewer/data`, an older layout. The recording measured
  in round 2 has 708,161 bytes, 99% of it in four keys:
  `metriken.layer.producer` 339,808, `dashboard` 150,815,
  `metriken.layer.recorder` 146,111, `descriptions` 69,938.
- Seal policy: `SealPolicy::default()` with `max_rows` from
  `[general] segment_rows`, default 900 (`src/hindsight/mod.rs`, where the
  writer config is built). The default's `max_age` is 300 s, so at a 1 s
  interval a segment is sealed by age after about 300 rows; the comment in
  `src/hindsight/mod.rs` that 900 rows is "a segment per ~15 minutes"
  describes `max_rows` alone. Gate 2's S2 found the oldest live tick
  record at most 300 s behind the newest in I2, consistent with sealing by
  age.
- Retention: `evict_before(newest row stamp - 15 min)` after every tick,
  measured from the newest row, not from now: metriken-recorder 0.17.0,
  `recorder.rs` lines 1586 to 1621 (`commit`, after `maybe_seal`). It
  force-seals streams whose open segment started before the cutoff
  (metriken-storage `src/writer.rs`, `evict_before`). Corrected
  2026-12-11: round 1 cited rezolus's `HindsightBuffer`
  (`src/hindsight/buffer.rs`), which has the same rule but is
  `#[cfg(test)]`; production goes through metriken-recorder.
- Dumps: `copy_sources_into_as_copies` inside `read_snapshot` into a new
  file (`src/dendro_copy.rs`, `src/hindsight/buffer.rs` `dump`), also used by
  the viewer's `live_copy`.
- The buffer lives in a private temporary directory created at every
  start (`src/hindsight/mod.rs` line 202, `TempDir::new_in`) and removed
  after the capture hindsight makes on SIGTERM or SIGINT. hindsight never
  opens an existing buffer for writing; a buffer left by SIGKILL or a
  power loss stays at full size in `buffer_dir` and nothing reopens it.
- No byte cap exists in hindsight's configuration.
- No released rezolus writes v6: the newest tag (v6.0.0-alpha.201) and
  rezolus main depend on dendro 0.8.3, whose hindsight buffers are SQLite
  (v5) files. Gate 2 built rezolus against v6 with `[patch.crates-io]`.

## Hindsight's bytes

Round 1 measured a buffer whose row and segment sizes were chosen to match
Gate 2's I2 (`rezolus record`, about 490 MB an hour). Round 2 replaced
them with hindsight's own figures. Byte counts only; nothing here is a
timing.

From Gate 2's I3 runs of `rezolus hindsight` (SystemsLab, the iop
instance, experiments 01a25856-e834-7179-e553-4384c3357992,
01a25856-e900-7193-7cb6-edf6dc421def, 01a25856-e9cb-71ed-1f0f-c0361800ac46
and 01a25856-ea91-71bb-cf97-4159516cc8de; the `RESULT` lines of each job
log, read with `systemslab logs`, no new experiments):

| what | value |
|---|---|
| live tick record, mean per run (`row_record_bytes` / `row_records`) | 107,985 / 108,868 / 101,537 / 110,245 bytes |
| segment, mean per run (`blob_bytes` / `blobs`) | 30,312 / 30,843 / 30,507 / 30,183 bytes |
| live segments at 15 minutes | 377 to 387 at the largest sample |
| `Index` (`index_len`) | 734,456 to 750,968 bytes |
| appended, between samples with no rebase | 1,017 / 1,076 / 1,056 / 1,122 MB an hour (run means) |
| allocated, every sample | 24,416,256 to 88,956,928 bytes |
| live bytes, at most | 64.0 to 75.4 MB per run, about 45 MB in steady state |

From the 4-hour v5 recording that Gate 2 made as I4's input (experiment
01a25837-6993-7149-76bd-1a3a9f8767d4, its `i4src` artifact, converted on
open by this branch's library), with the probe in
[`2026-12-11-ring-mode-design/probe`](2026-12-11-ring-mode-design/probe):
`catalog` gives one source with 708,161 bytes of metadata (13 keys) and
112 streams, 5,505 segments and 141,085,607 segment bytes; `rows` decodes
an hour of its parquet segments into rows (below, under the compact tick).
The recording is a `rezolus record` of the same agent and load as I3, not
a hindsight buffer, so it gives the catalog's shape and the rows' values,
not hindsight's rates.

`tests/ring_sizes.rs` now uses these inputs: 112 streams, 708,161 bytes
of metadata, 920-byte rows (a 107,152-byte tick commit), a 34,750-byte
segment per stream every 300 ticks (46.7 MB an hour, I3's rate, in fewer
and larger segments than I3's), eviction at 900 s. Its `Index` is 745,328
bytes, inside I3's range, and 708,300 of it is the `Sources` section. The
catalog alone as a record is 716,136 bytes. Seal commit 34,912 bytes;
marker 64; eviction commit 112. `ArchiveMut` grew the log 502 MB an hour.

Why linear appends twice what a ring would. Ticks, segments and small
commits are about 434 MB an hour; I3 appended 1,017 to 1,122. The probe's
`replay_writer` runs the same shape through the `Writer`: in the second
half of 1,800 ticks, the tick calls appended 99.9 MB, the seals 8.2 MB, and
the retention passes 366.8 MB, 493 of the 900 passes appending more than
600 kB. The cause is `reclaim_if_fragmented` (`src/writer.rs`), which the
`Writer` runs after each retention pass: it writes an `Index` whenever any
whole block is punchable, and with 708 KB of metadata each `Index` is
about 745 KB. A run with a temporary print in the v6 writer's append (not
committed) counted 407 `Index` records of 743,954 bytes on average in those
900 ticks: 302.8 MB of the 395 MB appended. The replay runs ticks back to
back; I3, at one tick a second, appended about one `Index` every 4 s
(inferred from its rate less ticks and segments, not counted). I do not
know why the replay's rate per tick is higher than I3's.

The compact tick. The probe's `rows` reads the recording's rows for one
hour (after skipping the first) and sums, per tick, the bytes of four
encodings of every stream's row:

| encoding | bytes per tick |
|---|---|
| parquet segments (what sealing produces) | 10,774 |
| msgpack-like: each value a msgpack integer, one head byte per cell | 174,734 |
| zigzag varints | 118,514 |
| varints, zstd level 3 per tick | 26,925 |
| varints, zstd level 3 per row | 99,101 |
| varints of the difference from the stream's previous row | 104,321 |
| differences, zstd level 3 per tick | 16,654 |
| differences, zstd level 3 per row | 50,972 |

The msgpack-like estimate is 1.63 times the 107,200 bytes I3 measured, so
it does not reproduce metriken-model's row encoding (`WalCell` and the long
rows in `metriken-model` 0.3.0 `src/wal.rs`); the compact figures are
upper ends. Compression per row gains little; per tick commit it gains a
factor of 4 to 6. So the compact tick is a dendro change (the `WalRows`
payload of a commit compressed as one frame), not a row-encoding change in
metriken-model.

## Findings from the design work

1. **A ring keeps every tick record for the whole window.** A linear file
   punches tick records once their rows are sealed, so its allocated size
   tracks live bytes: 24 to 89 MB in I3. A single-class ring retains whole
   slots, so it holds every byte written in the window. Corrected
   2026-12-11 with hindsight's bytes: 134 MB at the 15-minute default
   (round 1 said 151 MB from I2's rate), 487 MB at 1 hour and about
   10.9 GB at 24 hours, against linear's 80 to 124 MB and about 1.2 GB.
   It is not linear's 1 GB an hour times the window: most of that is
   `Index` records the `Writer` writes after each retention pass (finding
   7), which a ring does not write. Ticks are 89% of a ring's bytes. Round
   2 made this Choice 0, with a NO-GO written first (2 times linear's I3
   peak at the default window), a two-class ring sketched, and a compact
   tick estimated (FORMAT-v6-ring §1.1).
2. **A slot cannot be read without other slots while rows are live.** Rows
   stay live up to `max_age` (300 s), about 32 MB of ticks at hindsight's
   rate, so they lie in the last three or four 16 MiB slots. Carrying them
   into each new slot would cost more than a slot holds. The draft keeps
   live rows where they were written and never reuses a slot that holds one
   (Choice 7), and restates the rest of the catalog in a full `Index` at
   each slot start (Choice 6).
3. **The synced test of FORMAT-v6 §2.4 does not hold in a ring.** A linear
   reader takes a commit as synced when the 4 bytes after it are not zero,
   which rests on the writer keeping zeros after its log. In a ring the
   bytes after the log belong to an earlier generation and are not zero. The
   draft's test is that the next record checks under the slot's `seq`
   (FORMAT-v6-ring §2.5).
4. **Finding 7 (a) is not closed by leaving the slot.** A killed writer's
   last commit may have had its sync fail, leaving clean pages that never
   reach the disk. The next writer's catalog includes that commit, and its
   blobs and live rows are read from those pages, so the open still has to
   write them again before it relies on them, as main does. The
   ring adds one thing: the open writes the bytes it checked against their
   CRCs, so pages the kernel evicted between the open's framing and its read
   back are detected rather than written back (FORMAT-v6-ring §5.4).
   Finding 7 (b), within one writer, is closed by leaving the slot: the
   marker the failed sync dropped is outside the left slot's recorded end
   (`prev_end`), and nothing after it is read.
5. **Retention by slot keeps more than the window by row time.** A segment
   written into a slot holds rows up to `max_age` older than the slot, so
   the oldest retained row is up to the window plus about two fill times
   plus 300 s old (about 1,470 s at the defaults, against hindsight's 900 s). The
   ring never keeps less than the window unless the cap forces it.
6. **Reuse drops more than segments and rows.** A linear `Index` names
   document bodies, caller-row runs, `ResetStream` and carry records by
   offset, and compares records by offset. In a ring offsets do not order
   records, so the draft compares `(seq, offset)`; the slot change's
   `Index` records bounds for what reuse removes and drops old clock
   observations; and document bodies, which a linear file keeps forever,
   would vanish with their slot. The draft recommends refusing documents in
   a ring until a caller needs them (Choice 8); hindsight writes none.

7. **Linear writes most of a rolling buffer's bytes as `Index` records.**
   See "Hindsight's bytes": the `Writer`'s reclaim after each retention
   pass writes an `Index` whenever any whole block is punchable, and
   hindsight's 708 KB of metadata makes each `Index` about 745 KB. I3
   appended 1,017 to 1,122 MB an hour for about 434 MB of ticks, segments
   and small commits. This is a linear-mode problem whatever happens to the
   ring; FORMAT-v6-ring §10 suggests requiring a punch run of 1 MiB before
   that `Index`.
8. **The source's metadata is 95% of every `Index`.** 708,161 of 745,328
   bytes. A ring restates it at every slot start, 4.4% of a 16 MiB slot,
   so Choice 6 B (restating the catalog without references) saves little
   at short windows. Smaller metadata is a rezolus question.
9. **A `seq` can be used twice at one position.** A retried slot change
   whose header write is torn leaves the next writer to reuse the first
   attempt's `seq` at a position that still holds that attempt's `Index`.
   The draft now seeds the record check with a random nonce from each
   header write as well (Choice 5).
10. **hindsight needs no per-commit durability.** It starts a new buffer
    at every start and never reopens an old one, so a power loss costs it
    nothing a sync would have saved, and a SIGKILL loses nothing written.
    The draft adds Choice 21: a ring created without per-commit sync, which
    removes the sync failure path, the rewrite at open and Choice 14 for
    hindsight.
11. **A forced seal needs somewhere durable to go.** When the cap is reached
    and the oldest slot holds a live row, the seals must be synced before
    that slot's header changes. After a failure the current slot cannot
    take them, so the draft grows one slot past the cap; when that growth
    fails too, the live rows are dropped as retention drops rows, with
    `Bounds`, and counted (FORMAT-v6-ring §4.1 step 3).

## Review of the draft, round 1

A fresh reviewer, told to break the draft, found nine problems; each was
confirmed against the text and fixed in the draft:

- A writer open after `Closed` continued without writing the close's
  unsynced tail again, so a failed full sync at close followed by new
  commits and a power loss lost those commits. The open now writes the
  unsynced tail again in every case, as main does (FORMAT-v6-ring §5.4).
- A seal forced by the cap had nowhere durable to go: the current slot was
  full, and the slot it was meant to free loses its live rows once its new
  header is synced. The writer now seals those streams early, into a
  reserved last eighth of the current slot (§4.1). Superseded in round 2:
  that reserve shrank every slot and was too small for a full seal.
- A failed `Index` sync followed by a second slot change could leave
  `prev_seq` naming a slot with no `Index`, and a retry used a new
  position. A change now completes at its own position with the same
  `prev_*` fields, so `prev_seq` always names a slot whose `Index` synced,
  and at most one change is in progress (§4.2, §6.1).
- A reader that opened during a change in progress probed the wrong
  positions on every later refresh. Refresh now probes the in-progress
  position too and opens again on any higher `seq` with an `Index` (§6.2).
- Document bodies were dropped with their slot (Choice 8, added before the
  review as well).
- A torn reuse header lost its position for good; the writer now takes
  that position first (§4.1 step 0).
- The SystemsLab plan sealed on wall time: `max_age` is an `Instant`, so at
  20 ticks a second `max_rows` would seal first. The plan now sets
  `max_age` to 15 s (§11.4).
- Choice 13 described the linear log as writing without zeros; it writes
  8 MiB of zeros ahead (FORMAT-v6 §10.1), and the recommendation is now that
  mechanism. Arithmetic in Choices 2 and 3 was corrected.
- The open now writes again the markers before the last commit, as main
  does, rather than leaving them to the lost-marker rule.

## Round 2: the lead's review findings

A second design review of round 1 returned "revise first". Each finding
and what the draft does now:

- An open that found a record after an `Index` still being written
  reported `Corrupt`. It now reads the `Index` again and restarts if it
  checks (§6.1 step 3). The claim that the simulation's finding 3 has no
  mechanism in a ring was wrong, and §9 now says where the ring has the
  same race. A forward read accepts a later `Index` in a slot (§2.4); main's
  linear `build` rejects one.
- A forced seal after a failure or an unclean end had nowhere durable to
  go. It now goes into one slot past the cap, reported; if that growth
  fails, the oldest slot's live rows are dropped with `Bounds` and counted.
  The reserve is computed only when the case is predicted, from the
  streams' last segment sizes, and no slot is shrunk (§4.1 step 3). A full
  seal of hindsight's 112 streams is about 3.4 MB.
- A torn retry header could make the next writer reuse a `seq` (finding 9
  above): the seed now includes a random nonce, and Choice 5 has the CRC
  argument that two `seq`s below 2^32 never collide.
- Open read live records' metas from slots whose headers it had read
  before a possible reuse: a meta that fails now makes it re-read that
  slot's header and restart if it changed (§6.1 step 4).
- Refresh could present a commit that the writer's new header had already
  excluded: it now probes on every refresh, after the forward read, and
  cuts the records at the new header's `prev_end` (§6.2). A view header
  that does not check means a reuse is being written: open again.
- Intermittent errors: each left slot grows the file or shortens the
  window; the writer now stops after leaving more than max(2, a quarter of
  the retained slots) within one window (§5.3). A failed zeros piece does
  not fail its commit, and `ENOSPC` caps the ring at its current size
  (§4.6).
- Wrong claims, corrected: no released rezolus writes v6 (Choice 20); the
  incremental rebase's line count includes a 1,144-line bench
  `Cargo.lock` and about 620 lines of journal and bench files (Choice 20);
  the simulation's finding 3 involves no punch or zeros (above); Choice 3
  B gives 128 MiB, not 256 MiB, for a 12 GB cap (Choice 6); the retention
  rule is metriken-recorder's, not the test-only `HindsightBuffer`
  (§4.1); a dump copies segments and live rows, not ticks (§7.2).
- Operations: hindsight never reopens a buffer, so the writer open serves
  only other callers, and an orphaned ring is full size (§5.4). hindsight
  needs no per-commit durability (Choice 21).
- Tick retention: Choice 0, from hindsight's measured bytes, with the
  NO-GO committed before the numbers (ed0ec14).

## Review of the draft, round 2

A fresh reviewer, told to break §1.1, §4 to §6 and §8 of the revised
draft, returned 14 findings and recomputed Choice 0. Dispositions:

1. The `ENOSPC` self-cap could leave a ring of one slot, which then
   reused the slot it was leaving. Fixed: the self-cap has a floor of 4
   slots, below which the writer stops; a change never reuses the slot it
   leaves (§4.6).
2. A base slot whose log was only its `Index`, after that `Index`'s sync
   failed and the writer was killed, was used as a base without being
   written again. Fixed: the open writes that `Index` again and syncs it
   (§5.4 step 2).
3. The slot past the cap could repeat (a kill between its `Index` and its
   seals, or a seal that always fails), growing the file without limit.
   Fixed: the file holds at most the cap plus one slot, after which the
   live rows are dropped and counted; abandonments are counted across
   writer opens from the retained headers (§4.1 step 3, §5.3).
4. The slot past the cap had no zeros written ahead, and §4.6 then sent
   the change back to a reuse, possibly inside the window. Fixed: a growth
   writes whatever zeros are missing at the change; below the cap a
   growth is never replaced by a reuse (§4.1 step 3, §4.6).
5. Refresh cut only the records it found in the same call, so a commit
   presented earlier stayed in the view. Fixed: a view that holds any
   record past a newer header's `prev_end` opens again (§6.2 step 4).
6. Open read live-record metas in a slot being reused and reported
   `Corrupt`. Fixed: open drops items in changed slots before reading
   metas (§6.1 step 4).
7. Open restarted on a damaged retained header forever and returned
   `Evicted`. Fixed: two attempts that read the same headers and fail at
   the same place report `Corrupt` (§6.1).
8. The writer open could change slot twice after completing a change.
   Fixed: step 3 runs only when step 1 did not (§5.4).
9. Limits replaced at a writer open were lost if it closed before a slot
   change. Fixed: such an open writes an `Index` at once, and a forward
   read takes the limits from a later `Index` (§2.4, Choice 9). Also
   stated which of FORMAT-v6 §12.1's rules a ring's forward read drops
   (§6.2).
10. An `ArchiveMut` caller's seal after `RingFull` could meet `RingFull`
    itself. Fixed: a commit that frees the oldest slot may use the slot
    past the cap (Choice 7).
11. A non-durable ring never learns of writeback errors, and its writer
    open and synced view were unspecified. Fixed: it keeps the 10 s full
    sync, which stops the writer on failure; its writer open and synced
    view are refused; readers can see `Corrupt` or `Evicted` for up to
    10 s after such an error (Choice 21).
12. A commit excluded by a header can come back if that header is lost
    and a writer open rewrites the slot's last commit. Disputed as a
    defect, text corrected: a failed sync never promised the bytes are
    absent, in a linear file either; the draft now says the caller was
    told the commit failed, not that it is absent (§6.2).
13. Choice 0 arithmetic: (a) + (c) at 24 h is 56 slots of 64 MiB,
    3,758 MB, not 118 of 32 MiB; (b) needs a slot size per class, now in
    the sketch (one size for both gives about 1,577 MB at 24 h); 64 MiB
    tick slots cost 67 MB more, not 101; the 24-hour tick-slot `Index`
    writes are 115 MB an hour, 30% of the ticks; linear at 24 h is 1,162
    to 1,206 MB. Fixed. No NO-GO verdict changed.
14. Slips: the replay's 493 is passes over 600 kB, the record count was
    407; the 757 KB `Index` is the derived ring `Index`, now said; 1 GiB is
    8 times the plateau, not 7; "two-candidate" was "three-candidate";
    1 GB an hour gives 285 to 319 MB by the slot method, not 270. Fixed.

The reviewer checked and found correct: the rates and plateaus of
Choice 0 other than item 13, the thresholds of about 22 minutes and about
2 hours, the Choice 3 table, Choice 5's CRC argument, the
`tests/ring_sizes.rs` figures, and the code references in `src/writer.rs`.
It did not check the rezolus and metriken citations, which are outside
this repository; I checked them (`TempDir::new_in` at
`src/hindsight/mod.rs` line 202 in rezolus main, and metriken-recorder
0.17.0 `recorder.rs` lines 1586 to 1621).

## Decisions in the draft

The draft has 22 choices for the owner (0 to 21), each with a
recommendation. One decision is this entry's own: the ring is a separate file rather than a
section of FORMAT-v6.md, because it replaces how open finds the log, how
records are checked, the failure path and all of §10, and inlined it would
put a branch for the ring into each of those sections. FORMAT-v6.md gets
four short amendments on adoption (FORMAT-v6-ring §13).

The recommendation on linear mode (Choice 20): keep main's rebase while
writing for now, do not merge the incremental rebase, and decide on
removing main's trigger once hindsight runs on a ring. The incremental
rebase was built for recordings over 256 MiB live, whose cost without it
is apparent size (about 12 GB for a 24-hour recording at I2's rate,
extrapolated), not allocated size, and a dense copy is available on
request. Round 2 adds that main's trigger also stops for a linear
hindsight buffer whose lookback passes about 5 hours (256 MiB live), and
that the trigger can be removed only once every lookback hindsight allows
is on a ring.

The recommendation on tick retention (Choice 0): the single-class ring for
hindsight's default window, which passes the NO-GO (134 MB against 178),
and a compact tick commit as a separate change; a two-class ring only if
lookbacks above about 2 hours are in use or linear's rebase while writing
is to go. On durability (Choice 21): build the non-durable ring first,
since hindsight never reopens a buffer.

## Ruled out

- One file per slot: hindsight's buffer must open as one archive (above).
- Off-the-shelf stores, by the lead from memory, not checked here: redb
  (exclusive lock), DuckDB (one writer or many readers), RocksDB, fjall and
  sled (a directory per database), LMDB (a `-lock` file readers must write,
  fragmentation with large values, pages pinned by long reads, a C
  dependency, no browser).
- Carrying live rows into each new slot (Choice 7 B): more bytes than a
  16 MiB slot at hindsight's rate.
- Sealing every stream at each slot change (Choice 7 C): 2.5 times the
  segments; rezolus measured a 2 MiB segment cap inflating its archive from
  302.0 to 750.3 MiB (rezolus journal 2026-08-13, recorder resource
  footprint).
- A slot header in the record stream without its own block: a torn record
  write could then damage it.
- A reserve of the last eighth of every slot for forced seals (round 1):
  it shrank every slot and held 2 MiB of a 16 MiB slot, less than a full
  seal of 112 streams (about 3.4 MB).
- Carrying live rows instead of sealing them when the cap forces a reuse:
  the carry has the same problem of where to go durably, and is larger
  (about 32 MB of ticks hold the 300 s of live rows).
- Seeding the record check with `seq` alone: a torn retry header lets a
  `seq` be used twice at one position (finding 9).
- Compressing each WAL row on its own as the compact tick: 99,101 bytes a
  tick against 26,925 when the whole commit is compressed.

## Open questions

- The stream count and metadata size on other hosts. 112 streams and
  708,161 bytes are one EC2 host under Gate 2's load; the `Index` scales
  with both.
- Why the `Writer` replay writes an `Index` on about every second retention
  pass while I3 wrote one about every 4 s (finding 7).
- Metriken-model's WAL row encoding: the probe's msgpack-like estimate is
  1.63 times the bytes I3 measured, so the compact-tick ratios are
  estimates against my model of the rows, not against metriken-model's.
- How hindsight's lookback is configured in practice, which decides
  whether Choice 0's two-class ring is needed.
- Whether WIRE.md's subscriber resume handles a segment that disappears
  between two frames. The same question exists for linear retention.

## Next

The owner decides each choice. The implementation work is not filed yet;
it follows the verification plan in FORMAT-v6-ring §11.
