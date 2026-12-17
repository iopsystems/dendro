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
