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
4 hours (1.38 times C), and at F = 1.5, 285.2 MB, the earlier entry's
282.7 plus the headers and region-start indexes.

F = 1.1 (sensitivity) is no better than 1.25 at 16 MiB (225.7 MB at
4 hours, half again the copying), as for A in the earlier entry; F = 2 is
1.9 times C. Neither decides anything.
