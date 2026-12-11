# Ring mode for v6 files (draft)

Status: a draft for the owner, not adopted and not implemented. Each
decision the owner has to make is a block marked "Choice N (open):" with
the options, their costs and a recommendation. Everything else marked
"this draft" is a choice made here with its reason, which the owner may
overturn. The reasoning and the measurements behind it are in
[the ring-mode journal entry](journal/2026-12-11-ring-mode-design.md).

Section numbers without a file name are this file's. "FORMAT-v6 §N" is
[FORMAT-v6.md](FORMAT-v6.md) as of main at fb567ff.

Why a separate file (this draft): a ring changes how open finds the log
(FORMAT-v6 §2.4, §4.2), how records are checked (§2.2), what the writer does
after a failure (§7), and drops all of space management (§10). Written into
FORMAT-v6.md, each of those sections would need a "for a ring" branch, and a
reader of the linear format would have to step over them. This file states
only what differs from FORMAT-v6 and points there for the rest. When the
owner adopts it, FORMAT-v6 §2.1 (the header's `mode` field), §14.6 (the
framing rule) and §15 get the short amendments listed in §13 below, and
this file stays separate, as FORMAT-v6.md stays separate from FORMAT.md.

## 1. What a ring is

A v6 file has a mode, fixed at create and recorded in the header:

- linear (mode 0): FORMAT-v6 as written.
- ring (mode 1): the file is the magic and the header in the first block,
  then slots of one fixed size. Each slot holds a slot header, an `Index`
  and records. The writer fills one slot at a time. When the slot is full,
  it moves to another: it reuses the slot with the lowest sequence number
  when that slot's data is older than the retention window or when growing
  would pass the byte cap; otherwise it appends a new slot.

What does not change: the data model (FORMAT-v6 §1), record framing
(FORMAT-v6 §2.2) except the checksum's seed (§2.3), record kinds and
operations (FORMAT-v6 §2.3, §3), index sections (FORMAT-v6 §4.1) with one
added section and a longer reference (§3), liveness (FORMAT-v6 §5), the
writer lock (FORMAT-v6 §8.1, without the truncation), durability per commit
(FORMAT-v6 §7, without the failed-sync rewrite inside a handle), sync markers
and the lost-marker rule (FORMAT-v6 §2.4, applied inside a slot), and the
read API (FORMAT-v6 §12.2).

What a ring never does: punch, kill records for retention, rebase, write
zeros ahead of its log, or truncate. Retention is the reuse of a whole slot.

Terms:

- slot position `p`: slot `p` occupies file bytes `[B + p × S, B + (p + 1) × S)`,
  where `B` is the ring base (4096) and `S` is `slot_bytes`.
- slot sequence number `seq`: a `u64` written in the slot header when the
  writer starts writing the slot. Each slot change uses one more than the
  highest `seq` in the file. A slot position holds a different `seq` each
  time it is reused.
- the newest slot: the slot whose header checks and has the highest `seq`.
- retained slots: the slots the newest slot's `Index` lists (§3.2).

### 1.1 Tick retention

**Choice 0 (open): how a ring keeps tick records.**

The NO-GO below was written before the numbers in this section were
computed.

NO-GO: do not ship a single-class ring (every slot holds every kind of
record, reused by the window) as hindsight's buffer if its plateau
allocated size at hindsight's default window of 15 minutes exceeds 2 times
the linear buffer's peak allocated size in Gate 2's I3 run (88,956,928
bytes, the largest sample over the four runs), that is above 178 MB. For
windows of 1 hour and 24 hours, do not recommend any ring shape whose
allocated size there exceeds 2 times linear's allocated size at the same
window.

Why 2: linear's allocated size already moved by a factor of 3.6 within one
I3 run (24,416,256 to 88,956,928 bytes, xfs set 5), with the rebase cycle
and the 16 MiB preallocation chunk. A ring at up to 2 times linear's peak
is inside the range a hindsight user of linear sees today. Above that, the
ring's size is a steady cost on every host that runs hindsight, for the
whole run, not a peak.

Inputs. Where each comes from is in the journal entry, "Hindsight's bytes".

| input | value | source |
|---|---|---|
| tick commit | 107,200 bytes a second | measured: I3, live tick record bytes over live tick records, 101,537 to 110,245 per run (mean 107,159); `tests/ring_sizes.rs` frames 107,152 |
| segments | 46.9 MB an hour | measured: I3, about 1,532 segments an hour (383 live per 15 minutes) of 30,461 bytes on average, plus commit framing |
| markers and evictions | 240 bytes a second | measured locally: 64-byte markers, 112-byte eviction commits (§12) |
| `Index` | 745,328 bytes at 15 minutes | measured: `tests/ring_sizes.rs`; I3 held 734,456 to 750,968. 708,161 bytes of it are the source's metadata |
| `Index` at 1 h and 24 h | 854 KB and 3.85 MB | derived: about 85 bytes per retained segment (61 measured in `Segments`, 8 of `seq`, a clock observation) |
| linear buffer appended | 1,017 to 1,122 MB an hour | measured: I3, apparent growth between samples without a rebase |
| linear buffer allocated, 15 min | 24,416,256 to 88,956,928 bytes | measured: I3, every sample of the four runs |
| compact tick | 26,925 bytes a second (16,654 with deltas) | derived: a real 4-hour rezolus recording's rows, see (c) |

A ring writes 433.7 MB an hour at these inputs: ticks 385.9, segments
46.9, markers and evictions 0.9. Linear writes more than twice that. The
difference is `Index` records: the `Writer` writes an `Index` after each
retention pass that leaves a whole block punchable (`reclaim_if_fragmented`,
`src/writer.rs`), which hindsight runs every second. A replay of
hindsight's shape through the `Writer` appended more than 600 kB (an
`Index`) in 493 of 900 retention passes, and a count of records in another
run of it found 407 `Index` records in 900 ticks. A ring writes an `Index`
only at each slot start, so linear's append rate does not carry over: a
15-minute single-class ring is 134 MB, not the 285 to 319 MB that 1,017 to
1,122 MB an hour would give by the same method.

How the sizes are computed (derived, not measured as a ring, which does not
exist): a slot holds `slot_bytes` less 4,096 for its header and less its
`Index`; it fills in that over the rate; a class kept for a span `W` holds
floor(`W` / fill time) + 2 slots (the slots inside the span, the one that
straddles its start, and the one being written). Slot sizes are Choice 3 B's,
from a cap 15% above the plateau. A ring's apparent size equals its
allocated size (plus up to 8 MiB of zeros during growth, Choice 13).
Linear's 1 h and 24 h sizes are its live bytes (300 s of ticks, the window's
segments, the `Index`) plus up to the 44 MB above live that I3's peak
showed.

The options:

- (a) Single class (§2 to §9 as written): every slot holds ticks,
  segments and catalog commits, and is reused by the window.
- (b) Two classes: tick slots hold tick commits and are reused once every
  row in them is sealed; segment slots hold every other commit and are
  reused by the window. Sketch below.
- (c) A compact tick commit, for linear and either ring: the `WalRows`
  operation's payload compressed as one zstd frame per commit. From the
  rows of a real 4-hour rezolus recording (the probe's `rows`, decoded from
  its parquet segments, first hour skipped, one hour measured): values as
  zigzag varints compressed per tick commit, 26,925 bytes a tick; with each
  value as its difference from the stream's previous row, 16,654.
  Compressed row by row instead, 99,101 and 50,972: the gain needs the whole
  commit as the compression unit, so it is a dendro body encoding, not a
  change to metriken-model's row encoding. The probe's own msgpack-like
  estimate of the uncompressed rows is 174,734 bytes a tick against 107,200
  measured, so it overstates the rows and the compact figures are the upper
  end; scaled by the ratio they would be 16,500 and 10,200. The tables use
  26,925. Deltas make each row depend on the stream's previous row, which a
  reader of the live tail would then need; not assumed below.
- (d) Linear as on main.

Allocated bytes (MB). Apparent equals allocated for (a), (b) and their (c)
variants.

| window | (a) | (b) | (a) + (c) | (b) + (c) | (d) linear | (d) + (c) | NO-GO limit |
|---|---|---|---|---|---|---|---|
| 15 min | 134 (8 × 16 MiB) | 101 (4 tick + 2 segment × 16 MiB) | 67 (4 × 16 MiB) | 67 | 24 to 89, measured | about 24 less | 178 |
| 1 h | 487 (29 × 16 MiB) | 134 (4 + 4 × 16 MiB) | 185 (11 × 16 MiB) | 101 | 80 to 124 | about 24 less | 248 |
| 24 h | 10,872 (81 × 128 MiB) | 1,409 (4 × 16 + 20 × 64 MiB) | 3,758 (56 × 64 MiB) | 1,376 | 1,162 to 1,206 | about 24 less | 2,412 |

Linear's apparent size (d):

- 15 min, measured: a cycle from 21.8 MB to 1.02 GB, rebased when it passes
  1 GiB, about once an hour.
- 1 h, derived: the same cycle up to max(1 GiB, 16 × live) = about 1.28 GB.
- 24 h, derived: unbounded. Live bytes pass the rebase's 256 MiB limit
  (FORMAT-v6 §10.6) at a window of about 5 hours, the rebase while writing
  stops, and apparent size grows at the append rate, at least 1.07 GB an
  hour, for the life of the process. Allocated stays near live.

Against the NO-GO: (a) passes at 15 minutes (1.5 times linear's peak) and
fails at 1 hour and 24 hours. (a) passes up to a window of about 22
minutes, and (a) + (c) up to about 2 hours (computed in 1-minute steps). (b) and (b) + (c) pass at
every window computed.

Sketch of (b), so its cost can be judged:

- Two open slots. The slot header gains `u8 class` (0 ticks, 1 segments);
  `seq` stays one counter over both classes. Each class has its own
  `slot_bytes` in the file header (the 24-hour figures use 16 MiB tick
  slots and 64 MiB segment slots; with one size for both, 16 MiB, (b) at
  24 h would be 94 slots, about 1,577 MB). A commit with only `WalRows`
  (and `CallerRows`) goes to the tick slot; every other commit to the
  segment slot. Each slot change writes a full `Index`, as in (a). Commit
  `number`s stay one sequence across both slots.
- Durability order. Each commit's sync returns before the next commit is
  written, as today, so the durable commits are always a prefix of the
  number sequence, whichever slot each is in.
- Open merges two logs. It takes the newest `Index` in either class's
  newest slot, reads forward from it in that slot and in the other class's
  newest slot from the first record numbered after that `Index`, and at
  each step takes whichever head holds the next number. It stops when
  neither does. The lost-marker rule and §6.1's checks apply per slot.
  Refresh does the same from the view's last number, and probes each
  class's candidate positions (Choice 16), up to five.
- Reuse by seal state. A tick slot is reusable when every row in it is
  sealed or evicted: its newest row timestamp is at or below every stream's
  watermark that has rows in it. Rows are sealed within `max_age` (300 s),
  so tick slots cover about 300 s plus two fill times. A segment slot is
  reused by the window, as in (a). The `Slots` section gains the class.
  The cap case (Choice 7) applies to tick slots only.
- The tick slot's `Index` restatement is the cost that grows with the
  window: at 24 h a 3.85 MB `Index` every 120 s is about 115 MB an hour
  written, 30% of the ticks' bytes. 64 MiB tick slots cut it to about
  23 MB an hour; the tick class is then 2 slots of 64 MiB instead of 4 of
  16 MiB (+67 MB).
- What the TLA+ model needs: a class per position and two write heads;
  commits routed by kind; open and refresh merging by number; reuse of a
  tick position conditioned on a durable seal covering it. Properties as
  §11.1, with `Durable` stated as a prefix of the number sequence across
  both heads. Mutations that must fail: reuse a tick slot whose covering
  seal is written but not synced; merge without the next-number check (so
  a record past a gap in the other slot is applied); refresh that probes
  only one class. The state space grows with the second head and the
  positions it needs (at least 2 tick and 2 segment positions).
- Code: a second write head and its failure path in the writer, a routed
  append, the two-way merge in open, refresh and `verify`, and the class in
  §4.1's choice. None of this replaces anything in (a); it is added.

Recommendation: (a) for the first version, for hindsight's default window,
and (c) as a separate change that helps linear and the ring. Evidence: (a)
passes the NO-GO at the default (134 MB against a limit of 178); it is the
smallest protocol, and (b) adds a second head, a merge at open and refresh,
and a reuse rule tied to seal state, each needing model and simulation work.
(c) is a body encoding of one operation, and makes (a) pass up to about 2
hours. A hindsight with a longer lookback stays on a linear buffer until
(b) is built. Build (b) if hindsight lookbacks above 2 hours are in use, or
if the owner wants linear's rebase while writing removed (Choice 20 C),
which needs every rolling buffer on a ring.

## 2. Layout

```
file   := magic header-record pad-to-B slot*
slot   := slot-header pad-to-4096 index-record record* (bytes of earlier generations or zeros)
```

### 2.1 The header

The `Header` record (FORMAT-v6 §2.3) is unchanged except:

- the `u16` after `format_version`, reserved and zero in a linear file, is
  `mode`: 0 linear, 1 ring. It is at file bytes 50 and 51, so `sniff` reads
  it from the first 64 bytes.
- a ring header has three fields after `created_by`: `u64 slot_bytes`,
  `u64 ring_base` (4096 in this version), and `u8 durable` (Choice 21).

The header is written once, at create, and never rewritten. It must end
before `ring_base`; the bytes between it and `ring_base` are zeros.

**Choice 1 (open): how an older build refuses a ring.**

A ring file changes how records are checked (§2.3). A build that reads it
as linear would find no record that checks and report `Corrupt`, which is
the wrong error. FORMAT-v6 §14.6 makes a framing change version 7.

- A. `format_version` 7 for ring files; linear files stay 6.
  - For: FORMAT-v6 §14.6 as written; every v6 build refuses it at open step
    1 with `UnsupportedSchema { found: 7 }`.
  - Against: a ring is not a later version of linear, and the number 7 is
    then spent on a mode. A later real version 7 needs another number.
    `sniff` reports `Stamped { version: 7 }` for a file this build writes
    today, which every caller that compares versions has to learn
    (metriken-storage's `is_archive` accepts any `Stamped`, so it is not one
    of them).
- B. `format_version` 6, and the header's reserved `u16` becomes `mode`
  (this draft's layout).
  - For: every v6 build that has shipped refuses a non-zero value there
    with `UnsupportedFeature` ("a non-zero reserved field in the header")
    before it reads anything after the header: the check is in
    `read_header` (`src/archive/v6/log.rs`) in 0.9.0-alpha.1, 0.9.0-alpha.2
    and main. A mode is an enumeration, so a third mode later is one more
    value. `sniff` keeps returning `Stamped { version: 6 }`, which
    metriken-storage's `is_archive` accepts.
  - Against: the older builds' message names a reserved field, not a ring.
    FORMAT-v6 §14.6 needs an amendment: a header field that every 6.0
    reader refuses before it reads past the header may change the framing
    after it.
- C. `format_version` 6 and a `Header` head `flags` bit.
  - For: refused by the same builds with `UnsupportedFeature` ("header
    flags 0x1"), checked just before the reserved field.
  - Against: a bit, not a value. Head flags are defined per record; using
    one on the header alone for a file-wide property mixes the two.

Recommendation: B. Evidence: the refusal is already in every shipped v6
reader, so no release has to happen first; the error is
`UnsupportedFeature`, which is the error FORMAT-v6 §2.3 defines for content a
build does not implement; and linear files keep the version they have.

### 2.2 Slots and the slot header

A slot starts with a slot header: a record framed as FORMAT-v6 §2.2, kind
`Slot` (6), `number` 0, `index_offset` 0, no body, followed by zeros to the
slot's first 4096 bytes. Its `meta_crc` is computed as in a linear file, with no seed.
Meta:

```
u64    seq             this slot's sequence number, at least 1
u64    nonce           random, chosen afresh at every write of a slot header, including a retry (§2.3)
u32    position        p; must equal (offset - ring_base) / slot_bytes
fileid file_uuid       must equal the header's
u64    prev_seq        the seq of the base slot (§4.2): the last slot whose Index sync returned; 0 for the first slot
u64    prev_end        file offset where the base slot's log ends (§2.4); 0 for the first slot
u8     prev_abandoned  1 when the writer left the previous slot after a failed write or sync, or after an unclean end (§5.4)
u64    first_number    the `number` of the Index that follows this header
```

The header has a whole 4 KiB block (this draft). Its write never shares a
block with a record, so a torn write of a record cannot damage it, and the
slot's records start block-aligned.

A slot header that does not check, or names another `file_uuid` or
position, makes its slot empty: no reader takes anything from it.

**Choice 2 (open): slot size fixed by the format, or chosen per file.**

- A. One size for every ring file, set by the format (for example 16 MiB).
  - For: no parameter to choose or validate.
  - Against: a 15-minute buffer and a 24-hour one need different sizes.
    The `Index` restated at each slot start is 745 KB at a 15-minute
    window and about 3.85 MB at a 24-hour one (§1.1, §12): 4.5% and 23% of
    a 16 MiB slot. At 15 minutes a 256 MiB slot would be 37 minutes of
    data, more than twice the window.
- B. Chosen at create (`RingPolicy::slot_bytes`, §4.4), stored in the
  header, never changed. A multiple of 1 MiB, from 4 MiB to 1 GiB.
  - For: each file sizes its slots for its window and rate.
  - Against: a field to validate, and a file cannot change it later except
    by copying into a new ring.

Recommendation: B. Evidence: the per-slot `Index` measured 745,328 bytes
at hindsight's defaults, 708,161 of them the source's metadata, and grows
by about 85 bytes per retained segment (§12). A slot small enough for a
15-minute ring to pass Choice 0's NO-GO (16 or 32 MiB) spends 4.5% or 2.3%
of itself on the `Index`; at 24 hours the same 16 MiB slot would spend 23%.

**Choice 3 (open): the default slot size.**

- A. 16 MiB.
- B. Derived from the byte cap: `max_bytes / 64`, rounded down to a power of
  two, clamped to 16 MiB to 256 MiB.
- C. Derived from the window and a measured rate. The writer does not know
  the rate at create.

What the size trades, at hindsight's defaults (1 s interval, 112 streams,
about 120.5 KB a second written, a 757 KB `Index`: the measured 745,328
bytes plus 8 bytes of `seq` per reference and the `Slots` section, as in
§1.1; §12):

| slot | fill time | slots for a 15-minute window | file | Index per slot | open reads |
|---|---|---|---|---|---|
| 4 MiB | 29 s | 33 | 138 MB | 18% | 33 headers |
| 16 MiB | 133 s | 8 | 134 MB | 4.5% | 8 headers |
| 32 MiB | 272 s | 5 | 168 MB | 2.3% | 5 headers |
| 64 MiB | 551 s | 3 | 201 MB | 1.1% | 3 headers |

- Retention granularity: the ring keeps the slots written in the last
  window and up to one fill time more, so 16 MiB keeps 15 to 17 minutes of
  writes and 64 MiB 15 to 24. By row timestamp the span is longer, since a
  segment holds rows up to `max_age` older than the slot it is written into
  (§11.4, prediction 2).
- The largest record must fit (Choice 4). At hindsight's defaults the
  largest is a tick, 107,152 bytes; a segment can reach `max_bytes`
  (8 MiB, approximate) and was 35.6 MB in one rezolus 5.22.0 per-thread
  table (rezolus journal 2026-09-25, dendro archive layout).
- A slot holding a live row cannot be reused (Choice 7). Rows stay live up
  to `max_age`, 300 s, which is about 32 MB of ticks. A slot of 16 MiB
  fills in 133 s, so the oldest slot of an 8-slot ring holds data 800 to
  930 s old and no live row.

Recommendation: B. It gives 16 MiB for any cap below 2 GiB, 128 MiB for a
12 GB cap (a 24-hour single-class ring at this rate needs about 10.9 GB;
the `Index` is then about 2.9% of a slot), and 256 MiB for a cap of 16 GiB
or more. Hindsight has no byte cap today, so its switch to a ring adds
one; a cap of 1 GiB, 8 times the 15-minute plateau, gives 16 MiB slots.
Evidence: the table above (16 MiB is the size at which the 15-minute file
is smallest), and the `Index` growth in §12.

**Choice 4 (open): a record larger than a slot.**

A record never spans two slots. The space for records in a slot is
`slot_bytes` less 4096 for the header and less the slot's `Index`.

- A. Refuse it: the call fails with a new `Error::RecordTooLarge`.
  - For: simple.
  - Against: in the `Writer`, a seal that fails leaves the stream's rows
    live, the next seal fails the same way, and the stream pins its slots
    (Choice 7).
- B. Split a large blob across records.
  - For: any segment fits.
  - Against: a `Segment` operation names one `blob`; a split needs a new
    operation, and every reader, copy and verify needs to join the parts.
- C. A run of consecutive slots for one record.
  - Against: slots stop being one size, reuse needs a run of free
    positions, and the reader's next-slot prediction (Choice 16) no longer
    has three candidates.
- D. In the `Writer`, re-encode the stream's rows as two segments of half
  the rows each, repeating until each fits; a seal batch that does not fit
  the rest of the slot moves to a new slot, and one that does not fit an
  empty slot is written as several commits, each holding whole segments.
  Refuse (A) only a tick or a single-row segment that does not fit, and a
  segment `ArchiveMut::insert_segment` is given as bytes.

Recommendation: D. Evidence: the `Writer` holds the encoder and already
splits a backlog by rows (`SourceWriter::seal_capped`); a seal batch is one
commit for convenience, not for a rule of the format (each `Segment`
operation is valid alone, FORMAT-v6 §3.2); at a 16 MiB slot only a segment
above about 16.0 MB is split, which rezolus's 8 MiB `max_bytes` makes rare.
`seal_capped` gives up its split and seals one segment when the encoder
drops rows at the edges (its doc comment, `src/writer.rs`); D needs the
same fall back stated: such a seal fails with `RecordTooLarge`, is counted
as a deferred seal (FORMAT-v6 §15, audit finding 9) and retried at the next
policy check, and the stream's rows stay live and pin their slots
(Choice 7).

### 2.3 Records in a slot

Every record in a slot is framed as FORMAT-v6 §2.2. One thing changes: the
slot header's `seq` and `nonce` seed `meta_crc`. `meta_crc` is CRC32C over
the 8 bytes of `seq` and the 8 bytes of `nonce` (each little-endian)
followed by head and meta; the tail's copy holds the same value. Blob CRCs
are not seeded. "Checks under the slot" below means checks under this
seed.

A record written into the slot under an earlier header therefore does not
check under the current one (Choice 5 gives the argument). The bytes of
earlier generations after the end of a slot's log need no truncation or
zeros: the forward read stops at the first record that does not check
under the slot.

Record `number`s run across slots: the first record of a slot (its
`Index`) is numbered one more than the last record of the previous slot's
log. `index_offset` names the newest `Index` in the same slot.

**Choice 5 (open): how the sequence number enters each record's check.**

A `seq` can be used twice at one position. A slot change whose `Index`
sync fails is retried at the same position with `seq` one more (§4.2). If
the retry's header write is torn by a power loss, the position's header
does not check, the highest `seq` that does is two below the torn one, and
the next writer takes that position again (§4.1 step 0) with `seq` one
more than that highest: the `seq` of the first attempt, whose `Index` is
still in the slot's bytes and checks under that `seq` alone. A reader that
reads the new header before the new `Index` is written would take the old
`Index` as current. The nonce closes this.

- A0. Seed `meta_crc` with `seq` alone (round 1 of this draft).
  - Against: the reuse above.
- A. Seed `meta_crc` with `seq` and the header's `nonce` (this draft).
  - For: no new bytes; a stale record fails the same check a damaged one
    does, so no reader can accept one by forgetting a comparison.
  - Against: checking a record needs its slot's `seq`, which is at a
    computable offset (the slot's start), so a tool that frames records
    must read the slot header first.
- B. Store `seq` in the head (the low 32 bits in the reserved `u32` at
  head offset 28), and leave `meta_crc` as FORMAT-v6 computes it.
  - For: a record checks without its slot header.
  - Against: a stale record still checks, and only a comparison with the
    slot header excludes it; a reader that skips the comparison reads a
    record of an earlier generation as current. 32 bits of `seq` wrap
    after 2^32 slot changes (at one a minute, 8,000 years).
- C. Both.
  - Against: costs B's head field for no gain over A.

Recommendation: A. Evidence: every reader of a ring must read the slot
header anyway to find the newest slot (§6.1), and the failure A guards
against (a stale record read as current) is silent, while A's cost is one
read the reader already makes.

Why a stale record fails. CRC32C is affine over GF(2): for two seeds `x`
and `y` of the same length and any bytes `m`, CRC(`x`‖`m`) xor CRC(`y`‖`m`)
is the CRC's linear part applied to (`x` xor `y`) followed by zeros, which
is zero only when the generator polynomial (degree 32) divides the
polynomial of `x` xor `y`. Two seeds that differ only in `seq`, with both
`seq`s below 2^32, differ only within 32 consecutive bits, and no
polynomial of degree below 32 is divisible by one of degree 32: a record
written under one such seed never checks under the other. (At one slot
change a second, 2^32 changes take 136 years.) When the nonces differ, the
difference spans more than 32 bits and a stale record checks with
probability 2^-32 for each frame a read examines; to be taken it must also
frame at the end of the log with the next `number`.

### 2.4 A slot's log and its end

A slot's log is its `Index` and the records after it, read forward, each
checking under the slot with consecutive numbers, applying FORMAT-v6
§2.4's lost-marker rule at a span that does not check.

- A slot other than the newest ends at `prev_end` of the slot whose
  `prev_seq` names it. The forward read stops there exactly; a record that
  would cross it, or a gap before it that the lost-marker rule does not
  accept, is damage (`Corrupt`).
- The newest slot ends at the first span that does not check, or at the
  slot's end. Its final record's blobs are checked before the record is
  used, as FORMAT-v6 §2.4 requires for the final record of a linear log.
- An `Index` after the slot's first is part of the log: a forward read
  accepts it and continues past it, taking from it only the ring's limits
  in its `Slots` section (`window`, `max_bytes`), which a writer open may
  have changed (Choice 9); everything else in it the read has already
  built. A slot holds one when a clean close wrote an `Index` and
  `Closed` and a later writer continued in the same slot (§5.4 step 3).
  This differs from a linear forward read, which rejects an `Index` after
  the newest as `Corrupt` ("a second index", `build` in
  `src/archive/v6/log.rs`): there the search should have started from it,
  so meeting it means the search raced the writer (the simulation's
  finding 3). In a ring the search does not choose the `Index`: open always
  starts at the slot's first.

`prev_end` is the end of the last record the writer counts as durable in
that slot (§5.3, §5.4). It never includes a record the writer could not
sync, and it does not need to include sync markers after the last commit
with operations: those carry no state.

### 2.5 Synced records

FORMAT-v6 §2.4 takes a commit as synced when the 4 bytes after it are not
zero. In a ring the bytes after the log are an earlier generation's, not
zeros, so the test changes: a commit with operations is synced when the
next record after it checks under the slot and is numbered one
more, or when the slot is not the newest and the commit ends at or before
its `prev_end`. The rest of FORMAT-v6 §2.4, "Synced records", holds inside
a slot: a writer writes a marker after each commit's sync returns, and
writes nothing but the owed marker directly after a commit with operations.

## 3. What each slot restates

The first record after the slot header is an `Index` (FORMAT-v6 §4.1): the
whole catalog as of that point, including the segments, live records and
caller runs held in older retained slots. Open and refresh read the newest
slot's `Index` and the records after it, as a linear open reads the newest
index and the records after it.

### 3.1 References into other slots

A `ref` (FORMAT-v6 §2.1) in a ring `Index` is followed by `u64 seq`, the
sequence number of the slot that holds the referenced range. Record offsets
in `LiveRecords`, `CallerRuns`, `Streams.carry` and `rows_from` are followed
by the `seq` the same way. An item whose slot holds another `seq` now is
gone: retention dropped it when it reused the slot. Open drops such items
from the catalog it builds (§6.1). No `DropSegments` record is written for
retention.

Offsets do not order records in a ring. Wherever FORMAT-v6 compares two
records by offset (a row's record against its stream's `rows_from`,
`LiveRecords` in ascending order, `CallerRuns` in file order), a ring
compares `(seq, offset)`, which is log order.

The `Index` a slot change writes is the catalog after the reuse: the
writer leaves out the reused slot's items, records in `Bounds` each stream's
and caller-row name's newest row among them, as FORMAT-v6 §5.2 requires of
any commit that removes one, and drops clock observations below the oldest
retained row, keeping the newest one at or below it (as hindsight's
eviction does today with `DropClockOffsets`). Documents are Choice 8.

### 3.2 The `Slots` section

A ring `Index` has one more section, `Slots` (code `0x8a`, high bit set so
that a build without ring support refuses it; it never sees one, since it
refuses the header first). It lists every retained slot in `seq` order:

```
u32 count, count × (u32 position, u64 seq, i64 oldest_ts, i64 newest_ts, u64 end)
```

The growth position is one past the highest position the section names.

`oldest_ts` and `newest_ts` are the oldest and newest row timestamps of
rows and segments written into the slot (a segment counts its `first_ts`
and `last_ts`); both are `i64::MIN` for a slot that holds none. `end` is the
slot's `prev_end` for a slot that is not the newest, and 0 for the newest.
The section also holds the ring's current limits, which a writer open may
change (Choice 9): `i64 window, u64 max_bytes`.

### 3.3 Cadence

A ring writes an `Index` at each slot start and before `Closed` at a clean
close (FORMAT-v6 §4.4). It writes none on FORMAT-v6 §4.3's cadence and
none after a retention pass: the forward read after the slot's first
`Index` is bounded by the slot. A later `Index` in the slot is read past
(§2.4).

**Choice 6 (open): what each slot restates.**

The proposal asked that "a slot can be read without any other slot". Live
rows make that impossible at hindsight's rates with any slot size short of
about 64 MiB: a row stays live up to 300 s, which is about 32 MB of tick
records (§12), so live rows are spread over the last three or four 16 MiB
slots. Choice 7 covers how they are kept. This choice is about the rest of
the catalog.

- A. A full `Index` at each slot start, with references into older slots
  (this draft, §3).
  - For: open and refresh are a linear open's: N slot-header reads, then
    one `Index` and the records after it in one slot, then the metas of the
    live records. Measured `Index` at hindsight's defaults: 745,328 bytes,
    4.4% of a 16 MiB slot.
  - Against: the `Index` grows with the retained segments, about 85 bytes
    each (61 measured in `Segments`, 8 for the `seq`, a clock
    observation): about 3.85 MB at a 24-hour window, for which Choice 3 B
    gives 128 MiB slots, 2.9%. Damage to the newest slot's
    `Index` makes the open fail with `Corrupt` (§6.1), as damage to a linear
    file's newest index does.
- B. Each slot starts with the catalog without references (sources,
  streams, clock observations, bounds, documents) and ends with an `Index`
  of its own segments, written when the writer leaves it.
  - For: the restated part does not grow with the window: 716,136 bytes
    measured as a record with hindsight's 708,161 bytes of source metadata
    and 112 streams. A damaged slot loses only its own segments.
  - Against: open reads every retained slot's end `Index`, N reads where A
    reads one, plus a forward read of every slot without one (the newest,
    and any the writer left after a failure or a kill). Refresh must merge
    the segments of each new slot into the view and drop those of each
    reused one, a second path beside the linear rebuild from an index.
    Live rows still reference older slots, so B's slot is not readable
    alone either.

Recommendation: A. Evidence: at hindsight's defaults the source's metadata
is 95% of the `Index` (708,161 of 745,328 bytes), so B restates almost as
much as A at 15 minutes (716 KB against 745 KB) and saves the segment
references only at long windows (3.1 MB of 3.85 MB at 24 hours); A reuses
the linear open and refresh, which the simulation and the TLA+ model
already cover; and B's main benefit, a slot readable alone, does not hold
for live rows. The cost that matters is the metadata: 4.4% of every
16 MiB slot. Restating it by reference to an older slot would make the
catalog depend on that slot, so this draft restates it. Making the
metadata smaller is a rezolus question: in the recording measured, the
keys `metriken.layer.producer` (339,808 bytes), `dashboard` (150,815),
`metriken.layer.recorder` (146,111) and `descriptions` (69,938) are 99%
of it.

## 4. Growth, reuse and retention

### 4.1 Choosing the next slot

When the writer moves on (the slot is full, §5.2, or it leaves it after a
failure or an unclean end, §5.3, §5.4), it takes:

0. the position of a slot change in progress, if there is one (§4.2): a
   change whose `Index` sync has not returned is completed at the same
   position, never moved;
1. the retained slot with the lowest `seq`, if that slot holds no live row
   (Choice 7) and either its `newest_ts` is below the ring's newest row
   timestamp minus `window`, or one more slot would make the file longer
   than `max_bytes`;
2. otherwise, if one more slot fits under `max_bytes`, a new position at
   the end of the file;
3. otherwise (the cap is reached and the oldest slot holds a live row),
   the oldest slot, after its live rows have been sealed by a durable
   commit somewhere else. Syncing its new header first would drop rows of
   acknowledged commits. Where the seals go:
   - Into the current slot, ahead of the change. The writer predicts this
     case: at each commit, if the cap is reached and the oldest retained
     slot holds a live row, it computes R, the bytes of sealing every
     stream with a live row there (for each, its last segment's size plus
     a quarter, or its live rows' bytes if it has no segment yet). When
     the current slot's free space falls to R plus the largest tick
     commit so far, it seals those streams then. Nothing is reserved when
     this case is not predicted, and no slot is shrunk by a reserve. At
     hindsight's inputs a seal of all 112 streams is about 3.4 MB (I3's
     30,461 bytes a segment), 20% of a 16 MiB slot; normally the oldest
     slot holds no live row (Choice 7) and R is 0.
   - Into one slot past the cap, when the seals cannot go into the current
     slot: R is more than half a slot; the seals did not fit after all
     (the encoder's output is not known in advance); or the writer is
     leaving the current slot after a failure or an unclean end (§5.3,
     §5.4), so nothing more may be written there. The writer takes the
     growth position, though the file then passes `max_bytes` by one
     slot, writes that position's zeros at the change (Choice 13 A's
     pause, since no piece was written ahead for a change that was not
     predicted to be a growth), writes the seals after that slot's
     `Index`, and syncs them; the next change reuses the oldest slot, whose
     rows are then sealed. The file keeps the extra slot (Choice 12).
     `RingStats` reports `over_cap_slots`. This happens at most once per
     file: the file never holds more than the cap plus one slot, so once
     it holds the extra slot, the next case 3 that cannot seal into the
     current slot takes the next branch. A kill between the extra slot's
     `Index` and its seals, followed by a writer open, therefore does not
     grow the file again.
   - Nowhere, when that growth fails (`ENOSPC` or `EFBIG`, §4.6), or the
     file already holds the cap plus one slot. The writer
     reuses the oldest slot and its live rows are lost as retention loses
     rows: the new `Index` records each stream's newest lost row in
     `Bounds` (§3.1), and `RingStats` counts `rows_dropped_at_cap`. This is
     the one case in which a ring drops a row it acknowledged before the
     window has passed it. It needs the cap, a live row in the oldest
     slot, and either a full filesystem or a second such event after the
     extra slot. A stream whose seal keeps failing (Choice 4 D's
     `RecordTooLarge` fall back) keeps its rows live and reaches it at
     every change once the cap binds; its rows are then dropped and
     counted at each reuse, as any retention drops rows.

   Carrying the live rows into the new slot instead (a `CarryRows` commit)
   does not help: the carry must be durable before the oldest slot's
   header changes, so it has the seals' problem of where to go, and it is
   larger than the seals (about 32 MB of ticks hold the 300 s of live rows,
   Choice 7 B).

So the next slot is always one of three positions: the position of a
change in progress, the oldest retained slot, or the growth position
(§3.2). Readers use that (Choice 16).

The window is measured from the newest row timestamp the ring holds, not
from the clock, as hindsight's `evict_before` cutoff is today
(metriken-recorder 0.17.0, `recorder.rs` lines 1586 to 1621: the cutoff is
each source's newest stamp less the retention, applied after `maybe_seal`;
rezolus's `HindsightBuffer` in `src/hindsight/buffer.rs`, which round 1
cited, has the same rule but is compiled for tests only). A slot is reused
only when every row and segment in it is older than the window, so the ring
never holds less than the window unless the cap forces a reuse.

The file grows to its high-water mark, at most `max_bytes` rounded down to
whole slots, and does not shrink by itself (Choice 12).

### 4.2 Slot change

The base slot is the last slot whose `Index` sync returned. A slot change
is in progress from its header write until its `Index` sync returns.

1. Growth only: make sure the new position's bytes are written zeros
   (Choice 13).
2. Write the slot header with `seq` one more than the highest in the file,
   and `prev_seq`, `prev_end` and `prev_abandoned` describing the base
   slot. Sync. From this sync on, records of the position's earlier
   generation fail their check (§2.3).
3. Write the `Index` (§3), then sync. The new slot is now the base.
4. Write commits as in a linear log.

If step 2's or step 3's write or sync fails, the change is retried at the
next commit at the same position, from step 2, with the same `prev_*`
fields and a `seq` one more again. No commit is written until the change
completes. So at most one slot in the file is a change in progress, and it
is always the slot with the highest `seq`.

The header's sync comes before any record of the new generation, so a power
loss cannot keep a new record under an old header. A reader that read a
blob of the old generation and then reads the header sees the new `seq`
(§6.3).

### 4.3 Live rows

**Choice 7 (open): live rows when their slot is the next to reuse.**

A tick's rows stay live until their stream seals past them (FORMAT-v6
§5.1); `SealPolicy::default`'s `max_age` of 300 s bounds that for a caller
that checks the policy every tick. At hindsight's rate 300 s of ticks is
about 32 MB (§1.1).

- A. Pin: a slot that holds a live row is not reused. When the cap forces
  its reuse, the `Writer` first seals every stream that has a live row in
  it (as `evict_before` force-seals in metriken-storage today), into the
  current slot ahead of the change, or into one slot past the cap when
  that is not possible (§4.1 step 3), then reuses it. An `ArchiveMut`
  has no encoder: a commit that would need that reuse fails with a new
  `Error::RingFull` naming the streams, and the caller seals or discards.
  A commit that seals or discards every live row in the oldest slot is
  then written into the current slot if it fits, and otherwise into §4.1
  step 3's one slot past the cap, under the same limits, so the caller's
  remedy cannot meet `RingFull` itself.
  - For: no extra bytes in steady state: with a window longer than
    `max_age` plus one slot's fill time, the oldest slot holds no live row
    (at hindsight's defaults the oldest of 8 slots holds data 800 to 930 s
    old).
  - Against: a cap that holds less than `max_age` of ticks seals early and
    often; `RingPolicy` refuses a cap below 4 slots, and `space_stats`
    counts forced seals.
- B. Carry: at each slot change, a `CarryRows` commit restates every live
  row in the new slot.
  - Against: up to 32 MB per slot change at hindsight's rate, more than a
    16 MiB slot holds, and more than doubles the bytes written.
- C. Seal every stream at each slot change.
  - Against: segments of one fill time (133 s at 16 MiB) instead of 300 s,
    2.3 times as many; rezolus measured smaller segments inflating its
    archive (2 MiB segments gave about 750 MiB against about 300 MiB at
    8 MiB, rezolus journal 2026-08-13, recorder resource footprint).

Recommendation: A. Evidence: the measured tick rate and `max_age` put live
rows in the newest three or four slots, never the oldest, at the default
window and slot size; B and C cost bytes on every slot change to cover a
case that only a cap set below the window's needs produces.

**Choice 8 (open): documents in a ring.**

A linear file keeps every document revision forever (FORMAT-v6 §10.2), and
an `Index` names each revision's body by reference. In a ring the body is
in the slot the `PutDocument` was written to, and that slot is reused.

- A. Carry: before reusing a slot, the writer writes into the new slot,
  after its `Index`, a commit restating the body of each current revision
  held in the reused slot (a new operation naming the revision by `uuid`).
  Superseded revisions are dropped with the slot.
  - Against: a new operation, a rule that a revision's id survives the
    restatement, and a caller's documents cost their bytes once per cycle
    of the ring.
- B. Inline: each slot's `Index` holds the current revisions' bodies, not
  references.
  - Against: a large document costs its size in every slot.
- C. Retain documents by the window, like rows: a revision whose slot is
  reused is gone.
  - Against: changes what a document is; a reader that relied on
    "documents are append-only, kept forever" (FORMAT-v6 §5.2) loses them.
- D. Refuse: `put_document`, `put_document_if_current` and
  `delete_document` on a ring return `UnsupportedFeature`.
  - For: nothing to design until a caller needs it.
  - Against: a caller that writes documents cannot use a ring.

Recommendation: D for the first version, and A when a caller needs
documents in a ring. Evidence: neither hindsight nor the crates it writes
through call `put_document` (rezolus `src/hindsight/`, metriken-recorder
0.17.0 and metriken-storage 0.15.1); rezolus's annotations act on
recordings, which stay linear. Caller rows need no choice: they are
time-keyed and are dropped with their slot, as rows are.

### 4.4 The retention API

**Choice 9 (open): the retention API.**

```rust
pub struct RingPolicy {
    /// Keep at least this span of rows, in the unit of the rows'
    /// timestamps, measured back from the newest row.
    pub window: i64,
    /// The file does not grow past this many bytes, except by the one
    /// slot of §4.1 step 3; when it would, the oldest slot is reused
    /// whatever its age.
    pub max_bytes: u64,
    /// `None`: Choice 3's default.
    pub slot_bytes: Option<u64>,
    /// Sync each commit (Choice 21). Stored in the header.
    pub durable: bool,
}

Writer::create_ring(path, encoder, RingPolicy) -> Result<Writer>
ArchiveMut::create_ring(path, RingPolicy) -> Result<ArchiveMut>
Writer::open(path, encoder)                      // keeps the stored limits
Writer::open_ring_with(path, encoder, RingLimits) // replaces window and max_bytes
```

Sub-choices, each with its recommendation:

- The unit of `window`. A: row-timestamp units, an `i64`, as
  `evict_before(cutoff_ts)` and `SealPolicy::align` take, since dendro does
  not fix a unit. B: `Duration`, read as nanoseconds. Recommend A: B is
  wrong for a caller whose timestamps are not nanoseconds, and dendro has
  no way to tell.
- Where the limits live. A: all three in the header, fixed at create. B:
  `slot_bytes` in the header, `window` and `max_bytes` in each slot's
  `Index` (§3.2), replaceable at a writer open. Recommend B: hindsight's
  configuration can change between runs of the same file, and a lower
  `max_bytes` than the file's length takes effect as the oldest slots come
  up for reuse (the file does not shrink, Choice 12). A writer open that
  replaces the limits writes an `Index` at once, in the same slot, and
  syncs it, so the new limits hold before any later commit and a forward
  read takes them from it (§2.4).
- Validation. `max_bytes` at least 4 slots plus the ring base; `window`
  above zero. Refused at create with `Error::InvalidRingPolicy`.
- `evict_before` and its variants on a ring. A: they work as on a linear
  file, as catalog operations (a `DropSegments` commit), and the bytes stay
  until the slot is reused. B: refused. Recommend A, so a caller that calls
  them every tick (metriken-storage does) keeps working. rezolus then
  stops calling them on a ring, because the ring's window does the same
  work without a commit per tick.

Recommendation: the struct and calls above, with the sub-choices as
recommended.

**Choice 10 (open): how a caller learns the retained span and the bytes in
use.**

- A. `SpaceStats` (FORMAT-v6 §10.7) gains `ring: Option<RingStats>` for a
  writer, and `Archive::ring_stats()` returns the same from a reader's
  view:

  ```
  slot_bytes, slots_in_file, slots_retained,
  file_bytes (the high-water mark), retained_bytes (slots_retained × slot_bytes),
  oldest_ts, newest_ts (the retained span, from the Slots section),
  window, max_bytes,
  window_shortfall: bool (the cap forced a reuse of a slot newer than the window),
  over_cap_slots (§4.1 step 3), effective_max_bytes (§4.6),
  forced_seals, rows_dropped_at_cap, abandoned_slots, zeros_failed,
  slot_changes   (writer only)
  ```
- B. Only `space_stats` on the writer.
  - Against: hindsight's `/status`, the MCP tools and `recording metadata`
    open the buffer as readers (rezolus `src/hindsight/buffer.rs`,
    `summarize_dendro`), so a writer-only call does not reach them.

Recommendation: A. Evidence: the readers that report on hindsight's buffer
are readers.

**Choice 11 (open): one slot's data spans more than the window.**

At a slow rate a slot can take longer to fill than the window: at a 10 s
interval, if bytes scale with ticks, a 16 MiB slot fills in about 1,210 s,
longer than 900 s.

- A. Accept it: the ring keeps between the window and the window plus one
  slot's fill time. Reported by `oldest_ts` in `RingStats`.
  - For: the ring never keeps less than the window, which is the property
    a reader depends on; disk is bounded by the cap either way.
- B. Also change slot when the current slot's oldest row is older than a
  quarter of the window, so the ring keeps at most 1.25 windows.
  - Against: each slot is a whole `slot_bytes` on disk however little it
    holds, so a slow ring takes at least 5 slots (80 MiB at 16 MiB) to keep
    a few MB; and a second trigger for a slot change.

Recommendation: A. Evidence: keeping more than the window costs a reader
nothing; B costs disk at exactly the rates where there is little data to
keep.

### 4.5 Shrinking

**Choice 12 (open): whether a ring gives back space when the rate drops.**

- A. Never: the file stays at its high-water mark until it is deleted.
  - For: no free-slot state in the format, and the next slot stays one of
    three positions (Choice 16). Hindsight creates a new buffer in a private
    temporary directory at each start and removes it at a clean exit
    (rezolus `src/hindsight/mod.rs`, the staging directory; `docs/usage.md`),
    so a high-water mark lasts one process.
- B. Truncate expired slots at the end of the file: when every slot from
  some position to the end is expired, and the ring holds more slots than
  the last window needed plus one, cut them off.
  - Against: positions become free, so the next slot is no longer one of
    three; readers must handle a slot position that vanished (a short read);
    expired slots sit at the end only by chance, since reuse goes in `seq`
    order.
- C. Punch expired slots (`FALLOC_FL_PUNCH_HOLE`).
  - Against: brings back punching, which the ring exists to remove, and a
    later reuse writes into holes. Gate 2 measured extending writes and
    writes into allocated, unwritten extents at about 1.8 to 2.2 times an
    overwrite on xfs and ext4 (FORMAT-v6 §10.1); writes into holes were not
    measured, and I expect the same cost, since they also allocate.
- D. Only on request: a call that copies the retained slots into a new,
  smaller ring and renames it over the path, as a rebase does.
  - Against: a rebase, which the ring exists to avoid; `snapshot_into`
    already gives a dense linear copy.

Recommendation: A. Evidence: the cap bounds the high-water mark; the
hindsight file lives for one process; B and C each add a state or a
mechanism that the simulation found faults in on the linear path (punching)
or that breaks the three-candidate rule.

### 4.6 Growth

**Choice 13 (open): how a new slot's bytes are allocated.**

- A. At the slot change, write zeros over the whole new position, then the
  header.
  - For: one rule; the zeros and the header share one sync.
  - Against: a pause of `slot_bytes` of writes at each growth change:
    16 MiB at Gate 2's 125 to 220 MB/s is 75 to 135 ms (computed).
- B. FORMAT-v6 §10.1's zeros ahead of the log, applied to positions: when
  the next change will be a growth, a commit that ends within 8 MiB of the
  end of the zeros written so far also writes the next 8 MiB of zeros past
  them, before its sync (this draft).
  - For: the code exists for linear files; each piece costs one sync that
    commits a change of size, once per 8 MiB, as in a linear file; no pause
    larger than one piece.
  - Against: during growth, one commit in every 8 MiB pays an extending
    sync, as every linear commit that crosses its zeros does.
- C. No zeros: records extend the file until the ring is full.
  - Against: every commit's sync commits a change of size until the ring
    is full, which Gate 2 measured at about 2.2 and 1.8 times an overwrite
    on ext4 and xfs (FORMAT-v6 §10.1); that is why linear files write zeros
    ahead.
- D. `fallocate` each position.
  - Against: Gate 2 measured writes into allocated, unwritten extents at
    the same cost as extending (FORMAT-v6 §10.1).

With A or B, once the ring is full every write is an overwrite of written
blocks: no change of size, no allocation and no unwritten-extent
conversion in any sync, and no `ENOSPC` except on a copy-on-write
filesystem.

Recommendation: B. Evidence: Gate 2's `i1sync` measurement, which chose
the same mechanism for linear files (FORMAT-v6 §10.1); B bounds the pause
at one 8 MiB piece where A pays a whole slot.

Failures during growth (this draft, for any of A to D):

- A zeros piece is written after the commit's record and before its sync.
  If the zeros write fails, the commit does not fail: the writer counts
  it (`zeros_failed` in `RingStats`) and the next commit that ends within
  8 MiB of the zeros tries the piece again. The commit's sync covers the
  record whatever happened to the zeros. A failed sync is §5.3's case.
- A growth slot change needs the whole position written as zeros (step 1
  of §4.2). If the pieces written ahead do not cover it, the change writes
  the rest at the change, a pause of up to one slot of writes. Below the
  cap a growth is never replaced by a reuse, since that would keep less
  than the window without the cap forcing it (§4.1).
- When a zeros write fails with `ENOSPC` or `EFBIG`, the ring caps itself
  at its current size: the writer takes as its cap the whole slots the
  file holds, reports it as `effective_max_bytes` in `RingStats`, and
  stops writing zeros. The bytes of the partial position stay in the file;
  readers read whole positions only (§6.1 step 2). A later writer open
  starts again from the configured cap.
- The self-cap has the same floor as `RingPolicy` (Choice 9): 4 slots.
  A file that holds fewer whole slots when growth fails cannot keep a
  base slot, the slot being written and the live rows apart, and a reuse
  could take the slot being left, which a change in progress names as its
  base. The writer then stops with the `ENOSPC` error instead of reusing,
  and the file stays readable as it is. A change never reuses the slot it
  is leaving.

## 5. The writer

### 5.1 Lock and create

The writer lock is FORMAT-v6 §8.1's. Create is FORMAT-v6 §9's, writing the
magic, the header, zeros to `ring_base`, slot 0 (zeros, slot header with
`seq` 1, `Index`), and syncing before the rename.

### 5.2 Filling a slot

Each commit is written and synced as in a linear log, followed by its sync
marker. Before a commit that would not fit in the rest of the slot, the
writer writes the owed marker if any and changes slot (§4.2). The commit
then goes into the new slot. The rules of Choice 4 apply to a commit that
does not fit an empty slot.

### 5.3 A failed write or sync

After a write or sync of a record fails, the writer does not truncate, write
again, or sync again in the slot. It leaves the slot:

- `prev_end` is the end of the last commit with operations whose sync
  returned success (or the slot's `Index`, if none). Markers after it and
  the failed record are outside the log.
- `prev_abandoned` is 1.
- The failed commit is reported failed, as today (FORMAT-v6 §7, dropped
  ticks).
- The next commit changes slot first (§4.2). If the slot change fails, it
  is retried on the next commit at the same position, so repeated failures
  do not consume slots, and the dropped-tick limit
  (`MAX_CONSECUTIVE_DROPPED_TICKS`) stops the writer as it does today.
- If that change is §4.1's case 3 (the cap is reached and the oldest slot
  holds a live row), the seals cannot go into the slot being left, so they
  go into one slot past the cap (§4.1 step 3).

Intermittent errors. Failures that are not consecutive (a failed sync
every few seconds, say) pass the dropped-tick limit, and each one leaves a
slot part filled. Below the cap each left slot grows the file by a slot
sooner than the data needs; at the cap each shortens the retained span by
the part of the left slot that was not filled. The bound (this draft): if
the writer leaves more than max(2, a quarter of the retained slots) slots
after failures within one window of row time, it stops with the last
error, as the dropped-tick limit stops it. The count includes slots that
earlier writers left: a writer open counts the retained headers with
`prev_abandoned` 1 whose slot was written within the last window, so a
crash loop does not reset it. So failures cost at most about a quarter of
the window, plus one slot, before the writer stops, and the file never
passes the cap by more than §4.1 step 3's one slot. `RingStats` counts
`abandoned_slots`.

This replaces, for a ring, FORMAT-v6 §2.4's truncate of a failed append and
§7's in-memory rewrite of unsynced bytes after a failed sync.

### 5.4 Writer open

Who reaches this path. hindsight creates a new temporary directory for its
buffer at every start (rezolus `src/hindsight/mod.rs`, the
`TempDir::new_in` call at line 202) and removes it after the capture it
makes on SIGTERM or SIGINT. It never opens an existing buffer for writing.
A buffer it leaves behind belongs to a process killed with SIGKILL or a
host that lost power. That buffer stays in `buffer_dir` at its full size,
the ring's high-water mark (up to the cap: 134 MB at the default window),
until something removes it, and nothing reopens it. So the writer open
below serves callers other than hindsight, and no caller is known yet.
Choice 21 asks whether a first version needs it.

A writer opening a ring reads it as a reader does (§6.1), then:

1. If a slot change is in progress (§6.1), it completes it at the same
   position (§4.2, from step 2, with the in-progress header's `prev_*`
   fields). The base slot's log ends at `prev_end`, every byte of which a
   sync covered, so nothing is written again.
2. Otherwise it writes again the base slot's unsynced tail: every record
   after the last commit with operations that a record follows (a marker,
   so its sync returned), through the end of the log; and, when no record
   follows the last commit with operations, that commit too. That is the
   tail main rewrites (FORMAT-v6 §7, "A failed sync"): the last commit and
   the markers before it after a kill, or the marker, `Index` and `Closed`
   after a clean close whose full sync failed. The open writes the bytes it
   read and checked (meta and every blob CRC), at the same offsets, and
   syncs. A commit in the tail is the simulation's finding 7 (a): its sync
   may have failed in the previous writer, leaving clean pages that are not
   on disk. When no record follows the base slot's `Index`, the `Index` is
   the tail: the previous writer's `Index` sync may have failed before it
   was killed, and its pages may be clean and not on disk. The open writes
   the `Index` again from the bytes it checked and syncs it before the
   slot serves as a base, which keeps §4.2's rule that `prev_seq` names a
   slot whose `Index` synced.
3. Only when step 1 did not run: if the base slot's last record is
   `Closed`, it continues after it in the same slot. Otherwise the
   previous writer ended uncleanly, and it changes slot with `prev_end` at
   the end of the log and `prev_abandoned` 1 (Choice 14). After step 1 the
   writer continues in the slot it completed. If that change is §4.1's case 3, the seals go into one
   slot past the cap (§4.1 step 3): nothing more is written in the left
   slot.

**Choice 14 (open): writer open after an unclean end.**

- A. Change slot, as above.
  - For: no record is ever written after bytes the handle did not write
    itself: the bytes after the killed writer's last record (a torn record,
    an earlier generation's) are never followed by a new record, and the
    left slot gets an exact `prev_end`.
  - Against: up to one slot of retention per unclean restart; with the cap
    binding, a crash loop reuses the oldest slots faster.
- B. Write zeros from the end of the log to the end of the slot, sync, and
  continue in the slot.
  - For: no slot used.
  - Against: up to `slot_bytes` of writes at open (16 MiB, predicted 75 to
    135 ms on gp3 at Gate 2's 125 to 220 MB/s), and the slot's end is found
    by reading, not recorded.
- C. Continue at the end of the log, as a linear writer does after
  truncation, with no zeros.
  - Against: a new record can then be followed by a killed writer's torn
    bytes; after a power loss that loses the new record's marker, those
    bytes are read by the lost-marker rule if they frame, the case
    FORMAT-v6 §2.4 calls "a forged record after a lost head". With the seed
    (§2.3) they must also carry this slot's `seq` to frame, so the case
    needs a caller blob holding a copy of this file's records.

Recommendation: A. Evidence: unclean ends are rare in a running system and
each costs at most one slot's fill time of retention (133 s at hindsight's
defaults); A leaves no state in which a slot's end is inferred from bytes
the current writer did not write.

**Choice 21 (open): whether a ring syncs each commit.**

hindsight does not need a commit to survive a power loss. A process killed
with SIGKILL loses nothing it wrote with `write`: the pages are in the page
cache, and other processes read them. Only a power loss or a kernel crash
loses unsynced writes, and after either hindsight starts a new buffer and
never reopens the old one (§5.4). Readers of the live buffer (the viewer,
the MCP tools, `recording metadata`, a dump) read through the page cache,
so they depend on the order in which writes become visible, which a local
filesystem gives in program order without any sync, not on durability.

- A. Every ring syncs each commit (§5.2 to §5.4 as written).
- B. A ring is created durable or not (`RingPolicy::durable`, stored in
  the header). A ring that is not durable writes in the same order and
  never syncs a commit or a slot change. It keeps FORMAT-v6 §7's periodic
  full sync (every 10 s, `CHECKPOINT_INTERVAL` in `src/writer.rs`) and the
  full sync at close; a failure of either stops the writer with that
  error, because without per-commit syncs it is the only way a writeback
  error reaches the writer.
  - What B removes for such a ring: the sync after each commit and its
    failure path (§5.3 handles failed writes only); the rewrite of the
    last commit at open (§5.4 step 2) and the simulation's finding 7,
    which are about failed syncs; and Choice 14, since a writer open of a
    non-durable ring is refused whatever its last record (a new
    `Error::RingNotDurable`; readers still open it). The synced view of
    §2.5 has no meaning without per-commit syncs, so a non-durable ring
    refuses it, and `ArchivePublisher` (Choice 19) serves durable rings
    only. The `fdatasync` per
    commit leaves the tick path; it is part of Gate 2's W1 v6 tick medians
    of 9.4 to 10.7 ms on ext4 and xfs, and I have not measured how large a
    part.
  - What B keeps: the seeded checks, the header written before the new
    generation's records, `prev_end`, the probes of refresh, the blob read
    before the header read, the forced seals of §4.1 step 3 (they protect
    rows from the cap, not from a power loss). Each orders writes as
    readers see them.
  - Against: after a power loss a non-durable ring can hold any subset of
    its writes; an open then finds a prefix, or a reference whose bytes did
    not reach the disk and reports `Corrupt`. Since nothing reopens it for
    writing and hindsight discards it, that is acceptable for hindsight
    and not for a caller that keeps its ring across restarts.
  - Against: a writeback error marks the failed pages clean, and once the
    kernel evicts them a live reader reads the disk's older bytes: for
    example a reused slot's old header under records of the new
    generation. The seeded checks turn that into `Corrupt` or `Evicted`,
    never another generation's bytes, but readers can see it for up to
    10 s, until the periodic full sync fails and stops the writer.
- C. Rings are never durable.
  - Against: a ring could then not be a durable store for any caller.

Recommendation: B, and build the non-durable ring first. Evidence: the
only planned caller, hindsight, never reopens a buffer (rezolus
`src/hindsight/mod.rs`); the parts B removes for it (per-commit sync,
§5.3's sync path, §5.4, Choice 14) are where round 1's review and this
round's found most of the protocol's problems; and the durable path stays
specified here for when a caller needs it.

### 5.5 Close

A clean close writes the owed marker, an `Index` and `Closed` in the
current slot (or changes slot first if they do not fit), syncs with the
full sync of FORMAT-v6 §7, and truncates nothing. It never rebases.

**Choice 15 (open): rebase of a ring.**

- A. `ArchiveMut::rebase` and `rewrite::compact`'s rebase request are
  refused on a ring (`UnsupportedFeature`); `snapshot_into` gives a dense
  linear copy.
- B. `rebase` writes a linear file over the path, changing the file's mode.
  - Against: a writer reopening the path for a ring gets a linear file;
    hindsight's own path would change mode under it.
- C. A ring-to-ring compaction.
  - Against: a rebase under another name.

Recommendation: A. Evidence: proposal item 8; `snapshot_into` (FORMAT-v6
§11.2) already gives the linear copy, and hindsight's dumps use
`copy_sources_into_as_copies` into a new file (rezolus
`src/dendro_copy.rs`).

## 6. Readers

### 6.1 Open

1. Read the magic and the header (FORMAT-v6 §4.2 step 1, and the `mode`).
2. Read the slot header at every position the file's length holds whole
   (`(len - ring_base) / slot_bytes`, rounded down). A position whose header
   does not check is empty.
3. Take the slot with the highest `seq`. If its `Index` checks, it is the
   base slot. If not, either a slot change was in progress (a power loss or
   a kill between §4.2's two syncs, or a failed `Index` sync), or the
   `Index` is damaged. The writer writes nothing after the `Index` before
   the `Index`'s sync returns, so the open searches the rest of the slot
   for an 8-aligned record that checks under the slot. If it finds one,
   it reads the `Index` again: the writer may have finished writing it,
   synced it and appended records while the search ran. If the `Index`
   now checks, restart at step 2. If it still does not, the `Index` is
   damaged and the open fails with `Corrupt`, as a linear open reports an
   undecodable newest index (FORMAT-v6 §4.2 step 3). The search costs a
   read of one slot, in this case only. If it finds none, the slot is a
   change in progress, and the base slot is the slot its `prev_seq`
   names, whose log ends at its `prev_end`. That slot's `Index` must
   check; otherwise `Corrupt`.
4. Read the base slot's `Index`, apply step 5's checks to its `Slots`
   section, and drop every item whose slot step 2 found holding another
   `seq` or a header that does not check (§3.1), including the slot of a
   change in progress. Then read the log (§2.4), and the metas of the
   records `LiveRecords` still names, as FORMAT-v6 §4.2 step 5 does. Those
   records can be in any retained slot, whose headers step 2 read before
   the writer may have reused one. When a live record's meta does not
   check, read its slot's header again: if the header's `seq` or `nonce`
   changed, or it no longer checks, restart at step 2; otherwise the
   record is damaged and the open fails with `Corrupt`.
5. Check the `Slots` section against the headers read in step 2. A listed
   slot whose header holds the listed `seq` is retained. The position of a
   change in progress loses the items the section lists there, and must be
   the listed slot with the lowest `seq` or the growth position. The
   lowest-`seq` listed slot may also hold a header that does not check: a
   power loss tore the header of a change in progress whose `prev_*` and
   `seq` were not kept; its items are dropped, and the writer takes that
   position next (§4.1 step 0). Any other listed slot whose header differs:
   a reader restarts at step 2 (the writer moved on during the open); a
   writer, which holds the lock, reports `Corrupt`.
6. Read the base slot's header again, and the in-progress slot's if any.
   If either changed, restart. After three restarts, fail with `Evicted`.

A restart is for a writer that moved during the open. When two
consecutive attempts read the same headers at every position (`seq`,
`nonce`, or a header that does not check) and fail at the same step on
the same record, nothing moved, and the open reports `Corrupt` instead of
restarting: a damaged retained header or a damaged live record in an
unchanging file is damage, not eviction. This is FORMAT-v6 §4.2's rule
for a length that did not change, applied to the headers.

An open reads N slot headers (one small read each), one `Index`, the newest
slot's records, and the live records' metas. No backward search, no length
comparison, no zeros to step over. FORMAT-v6 §4.2's "Errors and the length",
step 6, and its residual cases do not apply: a ring never punches, and its
length changes only at growth.

### 6.2 Views and refresh

A view is FORMAT-v6 §12.1's: a catalog as of one record. In a ring it also
holds the retained slots' positions and `seq`s from the `Slots` section.

`refresh`:

1. Read the view's slot header. If its `seq` or `nonce` changed, the slot
   was reused under the view; if it does not check, a reuse of it is being
   written. In both cases open again (§6.1).
2. Read forward from the view's last record in its slot, as FORMAT-v6
   §12.1 does, comparing the last record's tail as it does.
3. On every refresh, whether or not step 2 found records, read the slot
   headers at the positions the writer can move to next (§4.1): the view's
   change in progress if it has one, the lowest-`seq` retained slot, and
   the growth position. These reads come after step 2's.
4. If a probed header that checks has a `seq` above the view's and names
   the view's slot as `prev_seq`, the writer has left the view's slot and
   its log ends at that header's `prev_end`. If the view, including what
   step 2 found and what earlier refreshes presented, holds any record
   past `prev_end`, open again (§6.1), which reads the view's slot to
   `prev_end` when the new slot's `Index` does not check yet. Those
   records are commits the writer did not count as durable (a failed
   sync, §5.3) or markers.
5. Present the records that remain. Then, if a probed header with a
   higher `seq` has an `Index` that checks, open again (§6.1). A header
   with a higher `seq` whose `Index` does not check yet is a change in
   progress: keep the view, and probe that position on the next refresh
   too. A header that does not check is a write in progress: keep the
   view.

A plain view can still present a commit whose sync has not returned, and
that sync can fail after the refresh. That is a linear file's behavior too
(FORMAT-v6 §12.1); the synced view of §2.5 is for a caller that must not
see one. What step 4 adds is that once the writer has written the header
that excludes a commit, no refresh after it presents it or keeps it,
because the probes are read after the forward read. A failed sync does
not promise that the bytes are absent from the disk, in a linear file
either: if that header is later lost (its retry's write torn) and a
writer open rewrites the slot's last commit (§5.4 step 2), the excluded
commit is in the log again. The caller was told it failed; it was never
told it is absent.

What FORMAT-v6 §12.1's forward read does that a ring's does not: a ring
has no length rule and no punch, so the rebuild on a changed length and
the punch checks do not apply; an `Index` met in the forward read is read
past (§2.4), not a reason to rebuild.

The writer moves to one of these positions from the view's base, and each
later move starts from a slot newer than the view, which itself is reused
only after the view's slot (reuse goes in `seq` order, and step 1 sees
that). So a reader that has missed any number of moves finds the first at
one of the probed positions. Each refresh costs at least four small
reads: the view's header, the tail, and two or three candidate headers.

`ArchivePublisher`'s synced view uses §2.5's test.

**Choice 16 (open): how refresh finds the writer's next slot.**

- A. Probe the candidate positions (step 3 above).
  - For: four or five small reads per refresh, whatever the ring's size.
  - Against: depends on §4.1 keeping the next slot one of three positions;
    Choice 12 B or Choice 4 C would break it.
- B. Read every slot header at each refresh that finds no new record.
  - For: no rule about the writer's choice.
  - Against: N reads per idle refresh, 9 at hindsight's defaults and about
    50 to 100 at a 24-hour window.
- C. A hint at a fixed offset in the file's first block, rewritten by the
  writer at each slot change, naming the newest slot.
  - Against: a write in place of a value that must stay valid across a
    torn write, with a fall back to B when it is torn or stale.

Recommendation: A. Evidence: §4.1 already makes the next slot one of three,
and the other choices recommended here keep it so.

### 6.3 Reading a blob

A read of a blob in a retained slot reads the range, checks its CRC, and
then reads the slot's header:

- the `seq` and `nonce` are the view's: the bytes are the item's, or, when the CRC
  failed, FORMAT-v6 §12.3's re-check decides between `Evicted` and
  `Corrupt`;
- the `seq` or `nonce` changed, or the header does not check (a reuse whose header
  write is in progress): `Evicted`, whatever the CRC said.

The header is read after the blob because the writer syncs a new header
before it writes any record of the new generation (§4.2): if the blob read
returned new-generation bytes, the header read after it returns the new
`seq`. On a network filesystem this order of visibility is not guaranteed,
as FORMAT-v6 §8.3 says of punches; such a reader may need the re-check
there.

**Choice 17 (open): how a blob read tells a reused slot.**

- A. Read the slot header after the blob (above).
  - For: exact; blobs keep unseeded CRCs, so a copy keeps copying them
    verbatim (FORMAT-v6 §11.3).
  - Against: one more small read per blob read (or per slot per read
    call, when a call reads several blobs of one slot).
- B. Seed blob CRCs with `seq` too, and read the header only after a
  failure.
  - Against: a copy into another file must compute new CRCs (or combine
    them), breaking the verbatim copy; after a failure the header read is
    needed anyway to tell eviction from damage.
- C. Trust a CRC that checks; on failure, FORMAT-v6 §12.3's fresh open.
  - Against: a blob of another generation that matches the CRC by chance
    (1 in 2^32 per read of reused bytes) is returned as the item's; reuse
    makes reads of reused bytes routine for a view older than a slot
    change, where in a linear file they follow only a failed append.

Recommendation: A. Evidence: segment reads are tens of KB (30,461 bytes on
average in I3, §1.1), so a small header read adds little, and A is
the only option that never returns another generation's bytes.

### 6.4 `Evicted`

FORMAT-v6 §12.3 holds, with the slot `seq` as the eviction test. In a
linear file a read is evicted only by a punch after retention or a failed
append; in a ring every slot change evicts the reused slot's items under
any view older than it. At hindsight's defaults that is every 133 s, and
only views that still name the oldest slot are affected.

## 7. Copies, verify, `open_bytes` and replication

### 7.1 A plain copy

A copy of a closed ring with `cp` is a valid ring. A copy of a live ring
can hold slots from different moments: each record checks against its own
slot's header, so the copy opens to some state, but a slot reused during
the copy may hold the new header and old records or the reverse, and those
items read as `Evicted`. Use `snapshot_into`.

### 7.2 `snapshot_into` and `copy_sources_into_as_copies`

Unchanged in what they produce: a ring's view is a catalog of FORMAT-v6
§1's model (sources, each stream one chain of segments in `seq` order and a
live tail), so the copy writes the same linear file it writes from a
linear archive: mode 0, the rebase layout, one source per source, each
stream one chain of segments. Two differences in how they read:

- They read segments in the order of their slots' `seq`, oldest first,
  then the live rows. The oldest slot is the next to be reused, so reading
  it first shortens the time its items are exposed to `Evicted`. FORMAT-v6
  §11.3 copies live rows first because a seal and an index can punch tick
  records within seconds; in a ring a tick record is reused only with its
  slot, after the window.
- On `Evicted` they refresh and start again, at most three times, as
  today. A dump copies the window's segments and the live rows, not the
  tick records: at I3's rates about 11.7 MB of segments (383 of 30,461
  bytes) and up to 300 s of live rows (at most 32 MB as tick records,
  less as rows), with the 708 KB of metadata; I3's linear buffer held
  about 45 MB live. It has 133 s between slot changes in which to finish.

### 7.3 `verify`

- `Depth::Quick`: FORMAT-v6 §12.5's checks on the newest slot's log from
  its `Index`, every blob a read can return (each with the slot `seq`
  check of §6.3), and the `Slots` section against the slot headers.
- `Depth::Full`: also every retained slot's log from its `Index` to its
  recorded end (§2.4): framing, the seeded check, consecutive numbers, and
  lost markers reported as FORMAT-v6 §12.5 reports them; the chain of
  `prev_seq` from the newest slot through every retained slot; each header's
  `position` and `file_uuid`. Bytes after a slot's end are an earlier
  generation's and are not checked; damage there cannot be told from them.
  Slots that are not retained are reported as free with their `seq`.

### 7.4 `open_bytes` and wasm32

**Choice 18 (open): whether `open_bytes` reads a ring image.**

- A. Yes: §6.1 runs over the byte slice, as FORMAT-v6 §4.2 does today.
  - For: the reader is written against `ReadAt`, which `open_bytes`
    already uses, so a ring image costs no separate code; a user who
    uploads a copy of a closed hindsight buffer can open it.
  - Against: a test target and fuzz corpus for ring images in wasm32.
- B. No: `open_bytes` refuses a ring (`UnsupportedFeature`); the browser
  reads dumps only.
  - For: rezolus's viewer already reads dumps (`live_copy` and `dump`, in
    rezolus `src/viewer/actions.rs` and `src/hindsight/buffer.rs`).
  - Against: a refusal path to test instead of a reading one, for the same
    parser.

Recommendation: A. Evidence: the code is shared, so A adds tests, not a
reader.

### 7.5 The replication stream

**Choice 19 (open): whether a ring serves `ArchivePublisher`.**

- A. Yes, through the read API and the synced view of §2.5, as any archive
  does (FORMAT-v6 §13), for a durable ring (Choice 21).
- B. No.

Recommendation: A. Evidence: the publisher reads through the `Archive` API
(FORMAT-v6 §13), which a ring serves unchanged. A subscriber that falls
behind the oldest slot meets items gone to retention, as it does on a linear
file with `evict_before`. I have not checked WIRE.md's resume path against
a segment that disappears between two frames; that question exists for
linear retention today and is not new with the ring.

## 8. Crash cases

What open recovers in each case. "Acknowledged" means the commit's sync
returned success to its caller.

| when | on disk after a power loss or kill | open recovers |
|---|---|---|
| filling, a commit's write or sync in progress | the commit whole, torn, or absent | the log to the last record that checks (§2.4); the commit only if whole, as in a linear file. Every acknowledged commit is before it |
| filling, a marker lost before the next commit (FORMAT-v6 §2.4) | commit C, a span of 64 bytes that does not check, commit R | the lost-marker rule reads past the span. Bytes of an earlier generation cannot satisfy the rule: they do not check under the slot |
| growth, zeros of the new position in progress | the file longer, a partial position | the partial position is not read (step 2 reads whole positions); the slot is still the previous one. The next growth writes the zeros again |
| growth, header written, not synced | a header that checks, or not | if not: as above. If it checks but no `Index` follows: a change in progress (§6.1 step 3); the base slot is the previous one, read to `prev_end`; the next writer completes the change at that position |
| reuse, header write torn | the oldest slot's header does not check | its items are dropped as evicted (§6.1 step 5), and the next writer takes that position first (§4.1 step 0), so no position is lost. Nothing acknowledged is lost: the writer was about to reuse it |
| reuse, header synced, `Index` not (power loss, kill, or a failed `Index` sync followed by either) | the new header, old or torn records after it | a change in progress: the base slot's `Index` and log to `prev_end`; the reused slot's old items are gone, as the writer decided. A retried change (§4.2) keeps the same `prev_*`, so `prev_seq` always names a slot whose `Index` synced |
| reuse, `Index` synced | the new slot and its `Index` | the new slot is the newest |
| a retried change's header torn, after the first attempt's `Index` sync failed | the position's header does not check; the first attempt's `Index` in its bytes | the next writer takes the position with the first attempt's `seq` again (Choice 5) and a new `nonce`; the old `Index` does not check under the new header, so a reader racing the new `Index` write sees a change in progress, not the old `Index` |
| the cap is reached, the oldest slot holds a live row, and the writer leaves its slot after a failure or an unclean end | the oldest slot unchanged; possibly one slot past the cap, with or without its seals | the oldest slot's header is not written until the seals in the slot past the cap are synced (§4.1 step 3), so its live rows are either still live in it or sealed. A power loss before the seals are synced leaves a change in progress or a slot past the cap whose log ends before them |
| a ring created without per-commit sync (Choice 21 B), power loss | any subset of the writes since the last full sync | a prefix of the log, or `Corrupt` where a reference's bytes did not reach the disk; a writer open is refused. hindsight never reopens such a buffer (§5.4) |
| a sync fails, then a power loss before the next slot's header is synced | the left slot, possibly missing bytes after its last synced commit | the left slot is still the newest; its log ends at the first record that does not check. Every acknowledged commit precedes the failed one and was synced before it |
| a sync fails, the writer changes slot | the new header with `prev_end` before the failed record | the left slot is read to `prev_end`; the failed record, any marker after the last synced commit, and dropped pages after it are outside the log (finding 7 (b), §9) |
| the writer is killed after a commit's write, before its sync returns, and its sync failed (finding 7 (a)) | the commit's pages possibly clean and not on disk | the next writer's open writes the commit's checked bytes again and syncs before changing slot (§5.4); if the kernel had evicted them before the open read them, they do not check and the log ends before the commit, which was never acknowledged |
| the next writer's open is killed during that rewrite | the commit partly rewritten | identical bytes over identical bytes, so the commit is whole if it was whole on disk; otherwise it ends the log, and it was never acknowledged |

## 9. How the ring meets what main has

- **Sync markers, the lost-marker rule and the owed-marker guard** (#128,
  FORMAT-v6 §2.4): all three hold inside a slot unchanged. Across slots,
  nothing is written adjacent to a commit in another slot, and `prev_end`
  fixes the left slot's end, so a commit at the end of a left slot needs no
  marker; the writer writes an owed marker before a slot change when it can
  and leaves it out of `prev_end` otherwise. The synced test changes (§2.5).
- **The rewrite after a failed sync** (#125, finding 7): within a handle,
  replaced by leaving the slot (§5.3), which closes finding 7 (b): the
  dropped marker is outside `prev_end`, and nothing after it is used. At
  open, the rewrite of the last commit stays (§5.4), which closes finding
  7 (a) as main does, and adds a check main lacks: the bytes written again
  are the bytes the open checked against their CRCs, so pages the kernel
  evicted between the framing and the read back are detected, not written
  back. The markers before the last commit are written again too, as main
  does: a failed sync of the last commit can drop their pages as well, and
  although the lost-marker rule would read past them after a power loss,
  `verify` would then report them.
- **A failed write's truncate before the idle sync** (#127): no truncate in
  a ring; a failed write leaves the slot.
- **An open whose re-read record was replaced** (#126): a record is never
  replaced in a slot's log, since a failure leaves the slot instead of
  truncating and writing at the same offset. A re-read record differs only
  when its slot was reused, which the slot header's `seq` shows (§6.1 step
  5, §6.2 step 1).
- **`Evicted`** (FORMAT-v6 §12.3): §6.3, §6.4.
- **Views and `refresh`**: §6.2.
- **`snapshot_into`, `copy_sources_into_as_copies`**: §7.2.
- **`verify`**: §7.3.
- **`open_bytes`, wasm32**: §7.4.
- **The replication stream** (FORMAT-v6 §13): §7.5.
- **`path_refused` and following by path**: a ring is never renamed over
  (no rebase), so a reader on a ring never moves files; the device and
  inode comparison of FORMAT-v6 §12.1 still reports a file replaced by
  something else.
- **The simulation's findings 2, 4 and 6 and the model's findings 1 to 4
  and 6**, each a `Corrupt` or a stale view from a reader racing a punch,
  an index written into the zeros, a truncate, or a length that returns:
  a ring has no punch, no zeros ahead of its log once it is full, no
  truncate and no length rule, so none of their mechanisms exists.
- **The simulation's finding 3**, an open whose forward read meets an
  `Index` the writer appended after the open's search: no punch or zeros
  is involved, and the ring has the same race in two places. A reader can
  search a slot whose `Index` is being written while the writer finishes
  it and appends records; §6.1 step 3 reads the `Index` again before it
  reports `Corrupt`, and restarts if it now checks. A forward read can
  also meet the `Index` a clean close writes before `Closed`; §2.4 accepts
  a later `Index` in a slot. A ring writes no `Index` part way through a
  slot otherwise (§3.3).
- **The simulation's finding 5** (a create whose directory sync failed) is
  about create and applies to a ring unchanged.

## 10. Linear mode

**Choice 20 (open): whether linear mode keeps the rebase while writing,
and whether the incremental rebase is merged.**

Background. Main rebases while writing when the apparent size passes
max(1 GiB, 16 × live) with at most 256 MiB live, or when punching is
refused (FORMAT-v6 §10.6). The branch with the incremental rebase (at
80edba2, based on 2fee54f, so behind main by every change from #117 on)
adds 3,876 lines and removes 273 across 19 files. Of those changed lines,
1,144 are a bench's `Cargo.lock` and about 620 are the journal entry, the
bench's source and its SystemsLab spec. The library changes are about
1,340 lines (787 in `src/archive/store/dense.rs`, 443 in `space.rs`, the
rest in the writer, fault hooks and types), the tests 789, and FORMAT-v6
185. It copies in 64 MiB steps between messages, drops
the 256 MiB limit, and triggers at max(1 GiB, 2 × live). Its SystemsLab
runs on ext4 and xfs (45 minutes, 682 MB live at the end) measured steps of
139 to 1,021 ms (medians 139 to 547 ms), final steps of 641 to 647 ms, and apparent size 1.26 times
live at close.

What each serves, from Gate 2:

- A recording (`rezolus record`, I2) grows about 490 MB an hour appended
  and 41 MB live. Its apparent size was about 12 times live at 4 hours, so
  main's trigger (16 times) never fired, and by linear extrapolation a
  24-hour recording ends at about 12 GB apparent for about 1 GB live
  (FORMAT-v6 §10.6 and the container entry's W3). Allocated size stays near
  live, because dead records are punched (S1, S2 passed).
- A rolling buffer (hindsight, I3) fired main's trigger three times in 4
  hours, copying 20 to 36 MB in 78 to 170 ms each.
- A rolling buffer with a lookback of more than about 5 hours passes
  256 MiB live; main's trigger then stops and its apparent size grows at
  the append rate, at least 1.07 GB an hour, for the life of the process
  (§1.1, derived).

No released rezolus writes v6: released rezolus depends on dendro 0.8.3,
and its hindsight buffers are SQLite (v5) files. So no hindsight buffer in
use depends on main's trigger today; one would if rezolus adopted linear
v6 before a ring ships.

With hindsight's default lookback on a ring (Choice 0), main's trigger
serves hindsight buffers whose lookback the ring does not cover (above
about 22 minutes without Choice 0's (c), about 2 hours with it), linear
files with retention that another caller drives with `evict_before`, and
linear files on filesystems that refuse punching. The incremental rebase
serves recordings with more than 256 MiB live, which it keeps at about 2
times live apparent while writing, and would bound the apparent size of
a linear buffer with a long lookback.

- A. Keep main's rebase while writing, and merge the incremental rebase.
  - For: a 24-hour recording stays near 2 GB apparent while recording and
    1.26 times live at close (measured on the branch at 45 minutes).
  - Against: the most complex part of v6, which the owner does not want to
    depend on; pauses of up to about 1 s per step while recording, as
    measured; the branch must be rebased onto main's changes since 2fee54f.
- B. Keep main's rebase while writing; do not merge the incremental rebase.
  - For: no new code; main's trigger still bounds linear rolling buffers
    under 256 MiB live and the no-punch case.
  - Against: a recording above 256 MiB live (about 6.5 hours at I2's rate)
    keeps its holes: about 12 GB apparent and 1 GB allocated after 24 hours,
    by extrapolation. A linear hindsight buffer with a lookback above about
    5 hours grows in apparent size without bound while its process runs. A non-sparse copy or upload moves the apparent size
    unless the recording is first copied dense (`snapshot_into`,
    `recording upgrade`). The rebase at close stays limited to 256 MiB live
    and 5 s.
- C. Remove the rebase while writing from linear mode too; keep the rebase
  at close and on request.
  - For: no writer-thread pause in linear mode; recordings are rebased at
    close when they fit the limit, and on request otherwise.
  - Against: a linear file with caller-driven retention on a filesystem
    without punching grows without bound; a linear rolling buffer's apparent
    size grows without bound (allocated stays bounded by punching). The
    rebase code itself stays, for close and on request, so less is removed
    than the trigger count suggests: the triggers, the retry backoff and
    their tests.

Recommendation: B now, and C as a separate decision once hindsight runs on
a ring in a rezolus release, every lookback it allows is on a ring
(Choice 0 (b), or a limit on the lookback), and no other linear rolling
buffer is known. Evidence: the incremental rebase was built for recordings
over 256 MiB live (its journal entry's goal), whose cost without it is
apparent size, not disk use (allocated stays near live, Gate 2 S1 and S2);
the dense file is available on request; and dropping main's trigger while
hindsight's lookbacks above the ring's range are linear would leave those
buffers with unbounded apparent size from about 22 minutes of lookback
instead of about 5 hours.

Separately from this choice, linear mode writes most of a rolling buffer's
bytes as `Index` records: the `Writer` writes one after every retention
pass that leaves any whole block punchable (`reclaim_if_fragmented`,
`src/writer.rs`), and hindsight retains every second. In I3, 1,017 to
1,122 MB an hour were appended for about 434 MB of ticks, segments and
small commits (§1.1). Requiring the punch run of FORMAT-v6 §10.3 (1 MiB)
before that `Index` would bring the append rate near `ArchiveMut`'s
cadence, which wrote 502 MB an hour in `tests/ring_sizes.rs` (derived;
not measured through the `Writer`). It lowers the bytes written and the
rate at which apparent size grows, not allocated size.

What dropping the incremental rebase costs, stated for the owner: a
recording over about 6.5 hours (at I2's rate) finishes sparse, with
apparent size about 12 times live (extrapolated); uploads and non-sparse
copies of it move the apparent size; rezolus would run `snapshot_into` (or
`recording upgrade`) after a long recording when it needs a dense file.
Measured on an M4 Max, a rebase of 1 GiB live took 376 to 425 ms
(FORMAT-v6 §10.6); on gp3 at Gate 2's 172 to 221 MB/s about 5 to 6 s
(computed, not measured).

## 11. Verification plan

None of this has been run; the plan is what the implementation tasks
(listed in the journal entry) would carry.

### 11.1 TLA+

A `Ring.tla` module beside `spec/tla/V6.tla`, reusing its reader and fault
actions: 3 or 4 slot positions of 3 cells each; actions append, fill, slot
change (growth or reuse, header write, header sync, `Index`), failed write
and failed sync (leave the slot), kill, power loss (keeping, per position,
the synced image or the current one, and a torn header), writer open
(rewrite of the last commit, slot change), reader open, refresh and blob
read with stale views. Properties: `NoCorrupt` and `ViewsSound` as in
V6.tla; `Durable` over acknowledged commits whose items the writer has not
evicted by reuse; `EvictedOnlyAfterReuse` (a read returns `Evicted` only
when its slot's `seq` changed after the view was taken); `RetainsWindow`
(a slot is reused only under §4.1's conditions); `WriterReopens`.
Mutations that must each give a counterexample: no header sync before the
`Index`; blob read checking the header before the blob; an unseeded
`meta_crc`; a seed without the `nonce` (with a torn retry header); a
writer that continues in the slot after a failed sync; an open that does
not rewrite the last commit; reuse of a slot with a live row; a forced
seal written after the oldest slot's new header; an open that reports
`Corrupt` without reading the `Index` again (§6.1 step 3); an open that
does not re-read a live record's slot header (§6.1 step 4); a refresh that
probes only when the forward read found nothing (§6.2). For Choice 21 B, a
second configuration without sync actions, whose properties are
`NoCorrupt` and `ViewsSound` for live readers only.

### 11.2 The simulation harness

`src/archive/v6/sim/` run on ring files: a ring profile with 64 KiB slots
so that a run of a few hundred commits reuses slots many times, and
`SIM_RING=1` beside `SIM_PUNCH` and `SIM_IN_ORDER`. The oracle gains the
window: every item newer than the window (by row timestamp) and not dropped
by the caller is readable or the read is `Evicted` only after its slot's
reuse. The bounded seed tests, the exhaustive interleavings and power
losses, and a long run at the same counts as the linear one (10,000 random
in-order, 5,000 ring-profile, 3,000 out-of-order per mode), with the
mutations of §11.1 applied by `mutate.py`, each caught by a directed test.

### 11.3 Fuzzing

The open and frame targets with ring images: slot headers with arbitrary
`seq`, position and `prev_end`, seeded records, `Slots` sections naming
positions past the file; the `sim` target with the ring profile. The
invariant is the same as today's: no panic, and no record or blob returned
that does not check.

### 11.4 SystemsLab, on ext4 and xfs

A bench driving the `Writer` with the inputs of §12 (112 streams of
920-byte rows, a 34,750-byte segment per stream every 300 rows, staggered,
708,161 bytes of source metadata) at 20 ticks a second of wall time, with
row timestamps one second apart, for 45 minutes: 54,000 ticks, 15 hours of
row time, 60 windows of 15 minutes. Retention is by row timestamp, so the
compressed wall time does not switch it off; the 10 s full sync fires on
wall time, as in production. `SealPolicy::max_age` is measured on the wall
clock (`Instant`, `src/seal.rs`), so the bench sets it to 15 s, which is
300 ticks at 20 a second; left at 300 s, `max_rows` (900) would seal first,
segments would hold 900 rows, and live rows would reach back about 900 s of
row time, close to the oldest slot. Window 900 s, cap 1 GiB, 16 MiB slots.
If the owner takes Choice 21 B, two arms: durable and not. Same hosts and
filesystems as Gate 2 (`ec2-c7i-xlarge`, a fresh ext4 or xfs on a loop
device). Two sets per filesystem.

Predictions, written before any run:

1. File length: grows to 8 slots plus the ring base (134,221,824 bytes) in
   the first 15 to 18 minutes of row time, and never passes 9 slots
   (150,999,040 bytes). Allocated equals apparent within one block.
   Refuted by any sample above 9 slots, or by growth after the first 20
   minutes of row time.
2. Retained span (`RingStats`, `newest_ts - oldest_ts`): at least 900 s
   at every sample after the first 900 s of row time, and at most about
   1,470 s (the window, two fill times, and `max_age`, since a segment
   written into a slot holds rows up to 300 s older than the slot). Refuted
   by any sample under 900 s, or by a row newer than the window that a read
   does not return.
3. Slot changes: about every 133 s of row time (6.7 s of wall time at 20
   ticks a second). The longest tick delay at a reuse slot change: two
   `fdatasync`s and about 760 KB of writes (the header block and a
   757 KB `Index`), under 30 ms. Refuted by any reuse slot change over
   50 ms.
4. Growth slot changes (the first 8): with the 8 MiB pieces of Choice 13
   B, no tick delayed more than a linear writer's tick that crosses its
   zeros (one 8 MiB write and an extending sync). Without the pieces (an
   arm with Choice 13 A): about 16 MiB of zeros, 75 to 135 ms at 125 to
   220 MB/s. Refuted by a growth change over 250 ms in that arm.
5. Tick latency between slot changes: no worse than the linear writer's at
   the same load (Gate 2's W1 tick median and p99), since every write is an
   overwrite. Refuted by a median more than the A-vs-A floor above linear.
6. No punch, no rebase, no truncate in a syscall count over the run.
7. Bytes written: about 434 MB an hour of row time for the ring, against
   linear's 1,017 to 1,122 MB in I3 (§1.1). Refuted by a ring rate above
   500 MB an hour.

The noise floor is the A-vs-A difference of two runs of the same arm; a
prediction that depends on a difference is judged against it.

## 12. Measured bytes

Byte counts only; no timing from this machine (an Apple M4 Max, APFS) is
used. Where each input comes from is also in the journal entry, "Hindsight's
bytes".

Measured in Gate 2's I3 run of `rezolus hindsight` (SystemsLab, the iop
instance, four runs, `DENDRO_SPACE_STATS` lines read from the job logs):
live tick records of 101,537 to 110,245 bytes (mean per run); about 383
live segments per 15 minutes, 30,183 to 30,843 bytes on average per run;
an `Index` of 734,456 to 750,968 bytes; 1,017 to 1,122 MB an hour appended;
allocated size 24,416,256 to 88,956,928 bytes.

Measured from the 4-hour rezolus recording Gate 2 made as I4's input (the
probe's `catalog`): one source with 708,161 bytes of metadata, 112 streams,
5,505 segments, 141,085,607 segment bytes.

`tests/ring_sizes.rs` (`cargo test --release --test ring_sizes --
--nocapture`) builds a buffer of that shape with `ArchiveMut`: 112 streams,
920-byte rows each tick, a 34,750-byte segment per stream every 300 ticks,
staggered, a clock observation per seal, eviction at the newest row minus
900 s. From a 1,500-tick run:

| record | bytes |
|---|---|
| tick commit (112 rows of 920 bytes) | 107,152 |
| seal commit, one 34,750-byte segment and a clock observation | 34,912 (meta 99) |
| sync marker | 64 |
| eviction commit | 112 |
| `Header` | 144 |
| `Closed` | 64 |

The log grew 167,359,080 bytes over the last 1,200 ticks: 139,466 a tick,
502 MB an hour. `ArchiveMut` writes no `Index` after a retention pass; the
`Writer` does (§10), which is why I3 appended about twice this.

`Index` at close (336 segments retained, 299 live records): 745,328 bytes.
Sections: `Archive` 42, `Sources` 708,300, `Streams` 8,586, `Segments`
20,506 (61 bytes a segment), `LiveRecords` 2,402, `ClockOffsets` 5,394,
`CallerRuns`, `Bounds` and `Documents` 10 each. The catalog alone (the part
Choice 6 B restates) as a record: 716,136 bytes.

Through the `Writer` (the probe's `replay_writer`, 1,800 ticks of the same
shape with each stream's segment size from the recording): in the second
half, 900 tick calls appended 99,907,280 bytes, 333 seals 8,172,872, and
900 retention passes 366,787,568, of which 493 passes appended more than
600 kB each (an `Index`). The ticks run back to back, faster than real
time; I3, at one tick a second, appended about one `Index` every 4 s
(inferred from its rate less ticks and segments).

Derived for a ring (not measured as a ring, which does not exist): §1.1.

## 13. Amendments to FORMAT-v6.md on adoption

- §2.3 `Header` meta: the `u16` after `format_version` is `mode`
  (this file, §2.1), and a ring header's three fields after `created_by`.
- §10 and §15: the linear `Writer`'s `Index` after each retention pass
  (§10 of this file), if the owner takes that change.
- §2.3 record kinds: kind 6, `Slot`, in ring files only.
- §4.1: section `0x8a`, `Slots`, in ring files only.
- §14.6: a header field that every 6.0 reader refuses at open step 1 may
  change the framing of the records after the header.
- §15: the ring's tests, once the implementation names them.
