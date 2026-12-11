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
seven findings, 2, 3, 4 and 6 involve a punch or the zeros ahead of the log
([simulation entry](2026-12-09-deterministic-io-simulation.md)), and so do
the model's findings 1 to 4 and 6
([model-checking entry](2026-12-09-model-checking-the-v6-protocol.md)).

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
  per long table (metriken-storage `src/writer.rs`, module comment). No
  file in rezolus states the count on a typical host. The dendro journal's
  9.6-hour rezolus archive had 49
  ([segment index entry](2026-10-19-segment-index-table.md)); I used 49.
- Source metadata sizes, from the rezolus archives in `site/viewer/data`,
  read with `sqlite3` on copies: 95 to 22,229 bytes for single-host
  captures, 77,980 for a multi-node one. Those files hold one stream each
  (an older layout), so they give metadata sizes only.
- Seal policy: `SealPolicy::default()` with `max_rows` from
  `[general] segment_rows`, default 900 (`src/hindsight/mod.rs`, where the
  writer config is built). The default's `max_age` is 300 s, so at a 1 s
  interval a segment is sealed by age after about 300 rows; the comment in
  `src/hindsight/mod.rs` that 900 rows is "a segment per ~15 minutes"
  describes `max_rows` alone. Gate 2's S2 found the oldest live tick
  record at most 300 s behind the newest in I2, consistent with sealing by
  age.
- Retention: `evict_before(newest row stamp - 15 min)` after every tick,
  measured from the newest row, not from now (`src/hindsight/buffer.rs`,
  the `newest_ts` field's comment; metriken-recorder `recorder.rs`). It
  force-seals streams whose open segment started before the cutoff
  (metriken-storage `src/writer.rs`, `evict_before`).
- Dumps: `copy_sources_into_as_copies` inside `read_snapshot` into a new
  file (`src/dendro_copy.rs`, `src/hindsight/buffer.rs` `dump`), also used by
  the viewer's `live_copy`.
- The buffer lives in a private temporary directory created at start and
  removed at a clean exit (`src/hindsight/mod.rs`, the staging directory).
- No byte cap exists in hindsight's configuration.

## Measurements

`tests/ring_sizes.rs`, run with
`cargo test --release --test ring_sizes -- --nocapture` on an Apple M4 Max
(APFS). Byte counts only. The test builds a rezolus-shaped buffer with
`ArchiveMut` (one source, 49 streams, 2,550-byte rows each tick, a
70,000-byte segment per stream every 300 ticks, staggered, a clock
observation per seal, eviction at the newest row minus 900 s), closes it,
and frames every record in the file. Its only assertion is that the framed
records and the bytes between them add up to the file, so that the counts
cover the whole file.

The row and segment sizes are inputs, chosen so that the append rate
matches Gate 2's I2 (about 490 MB an hour appended, 41 MB of it live). The
run's log grew 139,298 bytes a tick, 501 MB an hour.

| what | bytes |
|---|---|
| tick commit, 49 rows of 2,550 bytes | 126,800 |
| seal commit, one 70,000-byte segment | 70,160 |
| sync marker | 64 |
| eviction commit | 112 |
| `Index`, 15-minute window: 147 segments, 299 live records | 39,968 |
| of which `Sources` / `Streams` / `Segments` / `LiveRecords` / `ClockOffsets` | 22,368 / 3,710 / 8,977 / 2,402 / 2,370 |
| catalog only (no references), 22,229 bytes of metadata, as a record | 25,832 |
| catalog only, 77,980 bytes of metadata | 81,584 |

FORMAT-v6-ring §12 derives the ring's numbers from these: about 138 KB
written a second, 124.5 MB per 15-minute window, a 16 MiB slot filling in
about 121 s, and a file of 9 slots (151 MB) for hindsight's defaults.

## Findings from the design work

1. **A ring keeps every tick record for the whole window.** A linear file
   punches tick records once their rows are sealed, so its allocated size
   tracks live bytes: 26 to 88 MB in I3. A ring retains whole slots, so it
   holds every byte written in the window: about 151 MB at hindsight's
   defaults, and about 12 GB at a 24-hour window, where the live bytes are
   about 1 GB. Ticks are about 92% of the bytes written. The ring's disk use
   is predictable (the cap, or the window times the write rate), but it is
   larger than the linear file's allocated size by the ratio of bytes
   written to bytes live. Splitting the slots into a tick class, reused as
   soon as its rows are sealed, and a segment class, reused by the window,
   would bring a 24-hour ring near live bytes plus a few tick slots; it
   costs a second open slot and a merge of two slots' records by number at
   open. Not proposed in the draft.
2. **A slot cannot be read without other slots while rows are live.** Rows
   stay live up to `max_age` (300 s), about 38 MB of ticks at hindsight's
   rate, so they lie in the last two or three 16 MiB slots. Carrying them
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
   plus 300 s old (1,450 s at the defaults, against hindsight's 900 s). The
   ring never keeps less than the window unless the cap forces it.
6. **Reuse drops more than segments and rows.** A linear `Index` names
   document bodies, caller-row runs, `ResetStream` and carry records by
   offset, and compares records by offset. In a ring offsets do not order
   records, so the draft compares `(seq, offset)`; the slot change's
   `Index` records bounds for what reuse removes and drops old clock
   observations; and document bodies, which a linear file keeps forever,
   would vanish with their slot. The draft recommends refusing documents in
   a ring until a caller needs them (Choice 8); hindsight writes none.

## Review of the draft

A fresh reviewer, told to break the draft, found nine problems; each was
confirmed against the text and fixed in the draft:

- A writer open after `Closed` continued without writing the close's
  unsynced tail again, so a failed full sync at close followed by new
  commits and a power loss lost those commits. The open now writes the
  unsynced tail again in every case, as main does (FORMAT-v6-ring §5.4).
- A seal forced by the cap had nowhere durable to go: the current slot was
  full, and the slot it was meant to free loses its live rows once its new
  header is synced. The writer now seals those streams early, into a
  reserved last eighth of the current slot (§4.1).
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

## Decisions in the draft

The draft has 20 choices for the owner, each with a recommendation. One
decision is this entry's own: the ring is a separate file rather than a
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
request.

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

## Open questions

- The stream count on a typical host today. 49 is from a 9.6-hour archive
  of an earlier rezolus; the `Index` and catalog sizes scale with it
  (`Streams` 68 to 76 bytes a stream measured, `Segments` about 57 bytes
  a segment).
- The real tick and segment sizes of hindsight's current agent; the
  measurement uses sizes chosen to match I2's rates.
- Whether WIRE.md's subscriber resume handles a segment that disappears
  between two frames. The same question exists for linear retention.
- Whether the tick-class split of finding 1 is worth its cost for windows
  of hours.

## Next

The owner decides each choice. The implementation work is not filed yet;
it follows the verification plan in FORMAT-v6-ring §11.
