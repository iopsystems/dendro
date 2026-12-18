---
status: open
opened: 2026-12-17
updated: 2026-12-17
---

# A v6 commit copied the whole catalog

A profile of `rezolus record` on 0.9.0-alpha.3 (c7i.large, five alternating
runs per arm) measured 11.5% more CPU than on v5, about three quarters of
it in dendro's writer. `commit_tick` was 28% of samples, and in it
`Catalog::clone` was 9% and `Space::on_commit` 13 to 14%. This entry
measures what a commit allocates against the catalog's size, removes the
copies `LogWriter::commit` made, and records the copy that remains.
`Space::on_commit` is out of scope: the regions design (PR #150) replaces
`Space` with per-region counters.

## Where the copies were

A commit through `ArchiveMut::transaction` (the path the background
`Writer` takes for every tick) copied the whole `Catalog`, which holds
every source's labels and metadata and every stream's live rows and
segments:

1. `Transaction::new` (`src/archive/store/mutate.rs`) clones it to stage
   the closure's operations. Each `push` applies one operation to the copy,
   and the transaction's helpers read the copy.
2. `LogWriter::commit` (`src/archive/v6/writer.rs`) cloned it again and
   applied the commit to the clone, which it kept only if the append
   succeeded.
3. When the previous commit's sync marker was owed (its write had failed,
   or an index or carry had followed the commit), `LogWriter::commit` also
   applied the commit to a third clone, before the marker, so that a
   refused operation wrote nothing.

`Space::on_commit` took copy 2's predecessor as `before` and read from it
only the pins of the streams and caller-row names the commit touched.

## The change

`Catalog::try_commit` applies the operations in place and keeps an undo
step for each change: the key it inserted, the rows a retain removed, the
map a `SetIdentity` replaced (moved, not cloned), the previous value of a
scalar. On a refused operation it reverts the steps, newest first, and
returns the error `apply_commit` returns. On success the writer keeps the
steps until the append returns and reverts them if it fails.
`apply_commit`, which readers use, records nothing. Copy 3 is a
`try_commit` and an immediate `revert`. `on_commit` now takes
`PinsBefore`: the touched pins collected before the commit is applied.

A separate validator, a second pass over the operations that checks them
without changing anything, was not used. Validating operation *i* needs the
state operations *0..i* leave (an `AddSource` then a `DefineStream` of it,
a row then a `ResetStream` of its stream, a `Segment` raising the floor
under a later row), so the validator would restate §3.2's meaning beside
`apply`. The undo steps keep `apply` as the only place that meaning is
written.

Copy 1 stays. Staging in the writer's own catalog would let a read through
the handle during the closure (`transaction_reading`'s `evict`, the
documents code's `db()`) see staged operations whose blob offsets are
placeholders, and it moves about 110 uses of the staged copy onto a borrow
of the handle's state. That is a change of its own; see "Left".

## Measured

Allocation counts from [the probe](2026-12-17-commit-catalog-clone/probe)
(`commit_cost`), a counting global allocator around one call. One source
with 112 streams, metadata of about `metadata` bytes in keys of 16 bytes
and values of 112, a file archive, and one 64-byte row per stream per
tick, never sealed, so the catalog holds 112 live rows per tick written.
"Commit" is one `insert_wal_rows` of a tick: a transaction and its commit.
"Transaction only" stages the same rows and returns `Err`, so nothing is
written: copy 1 and the staging. Each figure is the median of 30 calls.
Allocation counts include reallocations; bytes are the sizes requested,
not what is held afterwards.

| metadata | live rows | commit before | commit after | transaction only |
| --- | --- | --- | --- | --- |
| 0 | 3,472 | 1,168 allocs, 0.60 MB | 702 allocs, 0.42 MB | 607 allocs, 0.22 MB |
| 0 | 36,960 | 12,153 allocs, 9.79 MB | 6,199 allocs, 7.05 MB | 6,095 allocs, 2.78 MB |
| 100 KiB | 3,472 | 4,634 allocs, 0.95 MB | 2,435 allocs, 0.60 MB | 2,340 allocs, 0.39 MB |
| 100 KiB | 36,960 | 15,619 allocs, 10.15 MB | 7,932 allocs, 7.23 MB | 7,828 allocs, 2.96 MB |
| 800 KiB | 3,472 | 28,898 allocs, 3.41 MB | 14,567 allocs, 1.83 MB | 14,472 allocs, 1.62 MB |
| 800 KiB | 36,960 | 39,883 allocs, 12.61 MB | 20,064 allocs, 8.46 MB | 19,960 allocs, 4.19 MB |

The transaction-only column is the same before and after; the change does
not touch it. Subtracting it from a commit gives what `LogWriter::commit`
and `on_commit` allocate:

- At 800 KiB of metadata and 36,960 live rows, 19,923 allocations and
  8.42 MB before, 104 allocations and 4.27 MB after. The copy was about
  19,800 allocations, one per metadata entry, live row and map node.
- What is left after is about 100 allocations whatever the catalog's
  size, plus bytes that grow with the touched streams' pins: the
  `PinsBefore` and `on_commit` vectors hold every live row and segment of
  each touched stream before and after, and the commit encodes its record.
  At 36,960 live rows that is 4.3 MB; at 3,472 it is 0.2 MB.
- Before the change a commit's allocations grew with metadata whether
  or not it touched the source's metadata: 1,168 to 28,898 at 3,472 live
  rows. After, the growth is all in the transaction's copy.

So at about 800 KB of metadata the copy `LogWriter::commit` made was half
of a tick commit's allocations, and copy 1, which remains, is the other
half. These are allocation counts on macOS, not CPU time, and they do not
say what share of `rezolus record`'s CPU the change saves.

## Byte identity

The hindsight replay of
[2026-12-14-hindsight-carry](2026-12-14-hindsight-carry.md) (`replay_carry`,
input SHA-256
`d7b8eb2331f70d922f20cbb67619bb39d8433fc210056f67e1e0ecbd7f71c299`) was
built against the base commit and against this change, each with the same
local patch: `random_bytes` returns a fixed sequence, `now_ns` a constant,
and the replay creates its writer with `create_beating_every` and an
interval of 2^40 seconds so no heartbeat lands on wall-clock timing. The
patch is not committed. With it, two runs of the base build gave the same
file.

- 15-minute retention (1,800 ticks): the two builds' files are identical,
  SHA-256 `2419d7b391e0409dc9375b722232fcd88a5def1c797e3c6d9aa42854ebd5149a`,
  413,027,456 log bytes, 381,878,272 bytes punched, in four runs of the
  base build and three of this change. The `allocated` figure that
  `space_stats` reports differed in one of the seven runs (45.9 MB
  against 37.6 MB at the end) with the same file and the same punched
  bytes; the other six gave 37.6 MB. It is the
  filesystem's block count, not the file's content.
- 4-hour retention (57,600 ticks, six rebases): the two builds' files are
  identical, SHA-256
  `d40118b8ec925a508232d42365b48b895f6a349ca41b659682166fbabf86b675`,
  2,049,007,584 log bytes, 1,889,251,328 bytes punched, one run of each.

## Tests

In `src/archive/v6/catalog.rs`:

- `every_refused_operation_leaves_the_catalog_as_it_was`: 38 refused
  operations, one for each error `apply` returns except the two below,
  each placed after a prefix of 25 operations, in the same commit, that
  makes every kind of change. `try_commit` must give `apply_commit`'s error and
  leave the catalog equal to the one before, where `apply_commit` on a
  copy is checked to have changed it. Six of the refused operations make
  a change of their own first: a row before a missing stream, a row
  before its duplicate, two carries whose retain and first row apply
  before a bad row, and a `DropSegments` and a `Beat` that fail at their
  second entry.
- `exhausted_ids_leave_the_catalog_as_it_was`: the two refusals that need
  an id at `u32::MAX`.
- `a_kept_commit_makes_every_kind_of_change_and_reverts_to_the_catalog_before`:
  the prefix applied by `try_commit` equals `apply_commit`'s result,
  records all 23 kinds of undo step (an exhaustive match counts them), and
  reverts to the catalog before.

- `try_commit_matches_a_copy_and_reverts`, a property test of 2,000
  commits of one to nine operations each, drawn from every kind over a
  few ids, names and timestamps so that one commit often touches a key
  twice (a metadata key set and then removed, a bound raised twice, a
  caller-row name added to and then cut). `try_commit` must give
  `apply_commit`'s result on a copy: on `Err`, the same error and the
  catalog unchanged; on `Ok`, the copy's catalog, and after `revert`
  the catalog before. In one sample of 2,000 commits, 413 succeeded (93 of
  them with four or more operations) and 880 failed after at least one
  operation had applied. An independent review proposed it, after
  finding that the directed tests did not exercise most interactions
  between operations on one key.

In `src/archive/v6/tests.rs`,
`a_commit_refused_while_a_marker_is_owed_writes_nothing`: with a marker
owed after a failed marker write, a refused commit writes nothing (not
the marker) and leaves the catalog; a commit whose append fails after the
marker is reverted; the next commit applies and open reads the same
catalog. `a_failed_append_is_not_in_the_log_and_the_next_one_is` already
covered a failed append.

Mutations, each run against these tests and seen red:

| mutation | red |
| --- | --- |
| `revert` does nothing | all three catalog tests |
| each of the 23 undo kinds not recorded, one at a time | `every_refused_operation_leaves_the_catalog_as_it_was`, run alone, for every kind; `a_kept_commit_...` for every kind tried (0, 3, 8, 20) |
| no `revert` after a failed append | the marker test, `a_failed_append_is_not_in_the_log_and_the_next_one_is`, `a_record_that_ends_at_a_length_left_earlier_does_not_release_a_punch` |
| no check before the owed marker | the marker test |
| the check before the owed marker not reverted | the marker test |
| a patch's metadata keys restored oldest first | the property test |
| a caller-row run undone by removing the name even when it was held | the property test |
| rows a retain removed put back by replacing the stream's live map | the property test |
| a raised bound undone by removing it | the property test |
| `revert` does nothing | the property test |

The first sweep of undo kinds found one gap: with `SegmentIndex`'s step
not recorded, only the count of kinds failed, since the prefix indexed a
segment the same commit had added and the segment's own undo removed it.
The prefix now indexes a segment the catalog held before, and then drops
it, so the index's undo has to run after the drop's.

## Left

- Copy 1, the transaction's staging copy. One way: stage in the writer's
  catalog with `try_commit` per `push`, keep the steps in the
  `Transaction`, and revert them all at `finish` and on drop, before
  `LogWriter::commit` applies the commit with its real offsets. Before
  that is safe, every read through the handle during a closure has to be
  shown not to read the catalog, or to be correct on staged state with
  placeholder blob offsets, and no helper may hold a borrow of the
  handle's state across a `push`.
- `PinsBefore` and `on_commit` still walk every live row and segment of
  each touched stream, twice, and sort the result. The regions design
  replaces this.

## Reproducing

From [the probe](2026-12-17-commit-catalog-clone/probe), with `DIR` an
empty external directory, for each library build:

```sh
(cd docs/journal/2026-12-17-commit-catalog-clone/probe &&
    cargo build --release --bin commit_cost)
for md in 0 102400 819200; do for live in 1 300; do
    "$CARGO_TARGET_DIR/release/commit_cost" "$DIR" $md 112 $live 30
done; done
```

The `live rows` column is `112 * (live + 30)`.
