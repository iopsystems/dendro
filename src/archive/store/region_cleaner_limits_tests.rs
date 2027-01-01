//! What a cleaning pass costs when it cannot do its work (FORMAT-v6-regions
//! §R7.4, §R7.5): a full volume, a position whose writes fail, a block
//! whose reads fail, an inline `Index` of half a region or more, carries
//! that cannot fit a commit, a next `Index` that does not fit, and victims
//! with many small items. Each test measures, on the simulated file system,
//! what the writer writes or reads, or whether the caller's commits still
//! succeed, and checks the file after.

use std::cell::Cell;
use std::sync::Arc;

use super::*;
use crate::archive::v6::io::test_io::{self, BAD_READS, BAD_WRITES, NOSPC_FROM, READ, WROTE};
use crate::archive::v6::sim::fs::{CrashMode, FullVolume, SimFs};

fn wrote() -> u64 {
    WROTE.with(Cell::get)
}

fn read() -> u64 {
    READ.with(Cell::get)
}

/// The hooks of [`test_io`] off when dropped, also when a test fails.
struct Hooks;

impl Drop for Hooks {
    fn drop(&mut self) {
        test_io::clear();
    }
}

fn hooks() -> Hooks {
    test_io::clear();
    Hooks
}

/// `T::new` on the simulated file system, with its cleaner on or off: no
/// real syncs. `T::checks` reads the file through the real file system, so
/// a test that needs it uses `T::new`.
fn tsim(clean: bool) -> (Arc<SimFs>, T) {
    let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
    let path = fs.path("c.dendro");
    let faults = Faults::none();
    let mut db = ArchiveMut::create_with_layout_faults(&path, layout(), faults.clone()).unwrap();
    let meta = SourceMeta {
        labels: [("n".to_string(), "a".to_string())].into_iter().collect(),
        metadata: Default::default(),
        clock_anchor_wall_ns: 0,
    };
    let id = db.insert_source(&meta).unwrap();
    let src = db.with_log_writer(|w| *w.catalog().sources.keys().next().unwrap());
    db.with_log_writer(|w| w.set_cleaning_here(clean));
    let t = T {
        _d: tempfile::tempdir().unwrap(),
        path,
        db: Some(db),
        faults,
        id,
        src,
    };
    (fs, t)
}

/// The file offset of log address `a`.
fn file_at(t: &T, a: u64) -> u64 {
    let p = t
        .in_use()
        .into_iter()
        .find(|(_, (s, _))| *s == seq_of(a))
        .unwrap()
        .0;
    crate::archive::v6::region::region_start(p, S) + crate::archive::v6::region::within(a)
}

fn row(stream: &str, ts: i64, n: usize) -> WalRow {
    WalRow {
        stream: stream.into(),
        ts,
        wall_offset: 0,
        row: vec![(ts % 251) as u8; n],
    }
}

/// `n` commits of one 1000-byte row of `y` from `ts`: how many succeeded
/// before the first that failed, and its error.
fn commits(t: &mut T, ts: i64, n: i64) -> (i64, Option<String>) {
    let id = t.id;
    for k in 0..n {
        if let Err(e) = t.db().insert_wal_rows(id, &[row("y", ts + k, 1000)]) {
            return (k, Some(e.to_string()));
        }
    }
    (n, None)
}

/// §R7.4, a cleaning's failures and the cap: on a volume where nothing past
/// the file's end can be written, every cleaning fails (its `MoveBlobs`
/// needs a cold region). The caller's commits go to the head region and
/// succeed; a cleaning's failures count apart and never stop the writer.
/// After the first pass that ends on a failure, no pass runs until the
/// head region changes.
#[test]
fn a_full_volume_fails_cleanings_but_never_the_callers_commits() {
    let _h = hooks();
    let mut t = T::new();
    t.w(|w| w.set_cleaning_here(false));
    victim_fixture(&mut t);
    let want = t.snap();
    let len = t.w(|w| w.end_file_for_test());
    let len = len.max(crate::archive::v6::region::region_start(t.head().0 + 1, S));
    t.w(|w| w.set_cleaning_here(true));
    NOSPC_FROM.with(|n| n.set(len));
    t.retire("x", i64::MAX);
    assert_eq!(
        t.w(|w| w.last_pass()).map(|p| p.0),
        Some(PassEnd::Failed),
        "the pass meets the full volume"
    );
    let passes = t.w(|w| w.clean_passes()).0;
    let head = t.head();
    let (ok, err) = commits(&mut t, 100, 300);
    assert_eq!(ok, 300, "the caller's commits succeed: {err:?}");
    if t.head() == head {
        assert_eq!(
            t.w(|w| w.clean_passes()).0,
            passes,
            "no pass until the head region changes"
        );
    }
    NOSPC_FROM.with(|n| n.set(u64::MAX));
    let (ok, err) = commits(&mut t, 1000, 20);
    assert_eq!(ok, 20, "{err:?}");
    let want = Snap {
        rows: t.snap().rows,
        ..want
    };
    t.checks(&want);
}

/// As above, with the pass on a full volume: no pass runs again while the
/// base head region is the same, so the passes do not take a region or a
/// position each.
#[test]
fn after_a_pass_fails_on_a_full_volume_none_runs_until_the_head_changes() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    victim_fixture(&mut t);
    let len = crate::archive::v6::region::region_start(t.head().0 + 1, S);
    t.w(|w| w.set_cleaning_here(true));
    NOSPC_FROM.with(|n| n.set(len));
    t.retire("x", i64::MAX);
    assert_eq!(t.w(|w| w.last_pass()).map(|p| p.0), Some(PassEnd::Failed));
    let head = t.head();
    let passes = t.w(|w| w.clean_passes()).0;
    let (ok, err) = commits(&mut t, 100, 20);
    assert_eq!(ok, 20, "{err:?}");
    assert_eq!(t.head(), head, "the commits stay in the head region");
    assert_eq!(
        t.w(|w| w.clean_passes()).0,
        passes,
        "no pass runs on the same head region after a failed pass on a full volume"
    );
    let abandoned = t.stats().regions_abandoned + t.stats().held_positions;
    assert!(abandoned <= 2, "{:?}", t.stats());
}

/// §R7.4, the cap: the body of the position a cleaning's cold region takes
/// fails every write with `EIO`. Each pass fails there, and its failures
/// count apart from the caller's: all 300 commits succeed, and after
/// cleaning's count passes the cap's limit no pass starts within the hour.
#[test]
fn a_position_that_fails_every_write_does_not_stop_the_writer() {
    let _h = hooks();
    let mut t = T::new();
    t.w(|w| w.set_cleaning_here(false));
    victim_fixture(&mut t);
    let want = t.snap();
    t.w(|w| w.set_cleaning_here(true));
    let p = crate::archive::v6::region::region_start(2, S);
    BAD_WRITES.with(|b| b.set((p + 4096, p + S)));
    t.retire("x", i64::MAX);
    let (ok, err) = commits(&mut t, 100, 300);
    assert_eq!(ok, 300, "the caller's commits succeed: {err:?}");
    let passes = t.w(|w| w.clean_passes()).0;
    let (ok, err) = commits(&mut t, 400, 20);
    assert_eq!(ok, 20, "{err:?}");
    assert_eq!(
        t.w(|w| w.clean_passes()).0,
        passes,
        "no pass starts while cleaning's failures are past the cap's limit"
    );
    BAD_WRITES.with(|b| b.set((0, 0)));
    let want = Snap {
        rows: t.snap().rows,
        ..want
    };
    t.checks(&want);
}

/// §R7.4 and §R7.5, a head region's room: 16,000 streams with 100-byte
/// names make an inline `Index` of more than half a region. A full head
/// region after it, with nothing dead, holds live bytes of less than half
/// of what is written in it, but more than half of its room, and is not a
/// candidate: 40 commits of 100 bytes write about what they commit, where
/// counting only what is written moved whole regions at each commit.
#[test]
fn a_large_inline_index_does_not_make_each_commit_rewrite_a_region() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    let id = t.id;
    for n in (0..16_000u32).step_by(500) {
        let rows: Vec<WalRow> = (n..n + 500)
            .map(|k| WalRow {
                stream: format!("{k:0>100}"),
                ts: 1,
                wall_offset: 0,
                row: vec![1; 4],
            })
            .collect();
        t.db().insert_wal_rows(id, &rows).unwrap();
    }
    for k in 0..80 {
        t.rows(&format!("w{k}"), [1], 64 << 10);
    }
    t.change();
    let index = t.w(|w| w.last_index_len_for_test());
    assert!(index * 2 > S, "the Index is half a region or more: {index}");
    t.w(|w| w.set_cleaning_here(true));
    let w0 = wrote();
    for c in 0..40 {
        t.db().insert_wal_rows(id, &[row("y", c, 100)]).unwrap();
    }
    let written = wrote() - w0;
    assert!(
        written < 1 << 20,
        "40 commits of 100 bytes wrote {written} bytes: {:?}",
        t.stats()
    );
    assert!(t.w(|w| w.clean_violation()).is_none());
    t.live_checks();
    verified(&t.path);
}

/// §R7.4, a read that fails: the body of a document in a victim cannot be
/// read, for ever. Its cleaning is left, and the pass goes on to others;
/// that victim is tried again once per region change. The regions in use
/// stay few while rows are written and retired, where a failed read that
/// ended every pass stopped all cleaning.
#[test]
fn an_unreadable_block_leaves_one_region_and_cleaning_goes_on() {
    let _h = hooks();
    let (_fs, mut t) = tsim(true);
    t.doc(0, "tiny");
    let body = t.w(|w| w.catalog().documents[0].content.as_ref().unwrap().1);
    let bad_seq = seq_of(body.offset);
    let at = file_at(&t, body.offset);
    BAD_READS.with(|b| b.borrow_mut().push((at, at + u64::from(body.len))));
    let mut ts = 0;
    let mut most = 0;
    for round in 0..30 {
        t.db()
            .put_document(
                KIND,
                &format!("r{round}"),
                "s",
                &format!("\"{}\"", "b".repeat(2000)),
            )
            .unwrap();
        for _ in 0..56 {
            ts += 1;
            t.rows("x", [ts], 64 << 10);
            t.retire("x", ts - 1);
        }
        most = most.max(t.stats().regions_in_use);
    }
    let st = t.stats();
    assert!(st.cleanings > 5, "cleaning goes on: {st:?}");
    assert!(
        most <= 6,
        "the regions in use stay few: at most {most}, {st:?}"
    );
    assert!(
        t.seq_in_use(bad_seq),
        "the region that cannot be read is kept"
    );
    assert_eq!(st.regions_uncleanable, 1, "{st:?}");
    BAD_READS.with(|b| b.borrow_mut().clear());
    t.live_checks();
    verified(&t.path);
}

/// The victims of [`carries_that_cannot_fit_are_refused_before_a_row_is_read`]:
/// a stream `big` with 32 MiB live, and six regions that each hold one row
/// of it among dead rows of `x`.
fn big_stream_victims(t: &mut T) {
    t.rows("big", 1..=16 * 32, 64 << 10);
    t.change();
    let mut x = 0;
    for k in 0..6 {
        t.rows("big", [100_000 + k], 100);
        for s in 0..4 {
            t.rows(&format!("s{s}"), [k + 1], 1000);
        }
        t.rows("x", x + 1..=x + 45, 64 << 10);
        x += 45;
        t.change();
    }
}

/// §R7.4 step 2 and §R7.8: a carry whose rows cannot fit one commit is
/// refused before any of them is read. Each victim holds a row of a stream
/// with 32 MiB live; the pass reads little, and so does a later commit
/// that changes a victim's live count.
#[test]
fn carries_that_cannot_fit_are_refused_before_a_row_is_read() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    big_stream_victims(&mut t);
    t.w(|w| w.set_cleaning_here(true));
    let r0 = read();
    t.retire("x", i64::MAX);
    let first = read() - r0;
    assert!(first < 8 << 20, "the first pass read {first} bytes");
    assert!(t.stats().regions_uncleanable >= 6, "{:?}", t.stats());
    for k in 0..4 {
        let r0 = read();
        t.retire("s0", k + 1);
        let n = read() - r0;
        assert!(n < 1 << 20, "commit {k} read {n} bytes");
    }
    t.live_checks();
    verified(&t.path);
}

/// The same for caller rows (§R7.4 step 4): a name with 20 MiB of live
/// rows, one of them in each victim, is refused before a row is read, and
/// before the victim's other items are moved.
///
/// Red under `FitCheckSkipsNames`.
#[test]
fn caller_rows_that_cannot_fit_are_refused_before_a_row_is_read() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    let id = t.id;
    for c in 0..20i64 {
        let rows: Vec<CallerRow> = (0..16)
            .map(|k| CallerRow {
                ts: c * 16 + k,
                blob: vec![7; 64 << 10],
            })
            .collect();
        t.db().insert_caller_rows(id, "c", &rows).unwrap();
    }
    t.change();
    let mut x = 0;
    for k in 0..4 {
        t.caller([10_000 + k], 50);
        t.rows("w", [k + 1], 1000);
        t.rows("x", x + 1..=x + 50, 64 << 10);
        x += 50;
        t.change();
    }
    t.w(|w| w.set_cleaning_here(true));
    let r0 = read();
    t.retire("x", i64::MAX);
    let first = read() - r0;
    assert!(first < 8 << 20, "the pass read {first} bytes");
    assert!(t.stats().regions_uncleanable >= 4, "{:?}", t.stats());
    // Refused before anything is written: the rows of `w` beside the
    // name's stay where they are.
    assert_eq!(t.stats().bytes_cleaned, 0, "{:?}", t.stats());
    t.live_checks();
    verified(&t.path);
}

/// §R7.4 step 4: a victim with 4,000 documents and 4,000 caller names is
/// cleaned in a few commits, not one each: the caller's commit that runs
/// the pass makes few file calls.
#[test]
fn many_small_carries_are_grouped_into_few_commits() {
    let (_fs, mut t) = tsim(false);
    let id = t.id;
    for c in (0..4000u32).step_by(50) {
        t.db()
            .transaction(|tx| {
                for k in c..c + 50 {
                    tx.put_document(KIND, &format!("doc{k}"), "s", "\"some body\"")?;
                    tx.insert_caller_rows(
                        id,
                        &format!("name{k}"),
                        &[CallerRow {
                            ts: 1,
                            blob: vec![1; 20],
                        }],
                    )?;
                }
                Ok(())
            })
            .unwrap();
    }
    t.rows("x", 1..=45, 64 << 10);
    let (_, victim) = t.head();
    t.change();
    t.w(|w| w.set_cleaning_here(true));
    let c0 = t.faults.count();
    t.retire("x", i64::MAX);
    let calls = t.faults.count() - c0;
    assert!(
        t.w(|w| w.cleaned_seqs()).contains(&victim),
        "{:?}",
        t.stats()
    );
    assert!(calls < 500, "one commit made {calls} file calls");
    t.live_checks();
    verified(&t.path);
}

/// §R7.4 step 2: a victim holding live rows of 30 streams, each of which
/// has 150 KiB live elsewhere, needs carries of 4.5 MB in all, more than
/// one commit can hold. They are grouped into commits of at most
/// `carry_limit`, and the victim is cleaned.
#[test]
fn carries_of_many_streams_are_split_over_commits() {
    let (_fs, mut t) = tsim(false);
    for s in 0..30 {
        t.rows(&format!("m{s}"), 1..=3, 50 << 10);
        if s == 14 {
            t.change();
        }
    }
    t.change();
    for s in 0..30 {
        t.rows(&format!("m{s}"), [10], 100);
    }
    t.rows("x", 1..=45, 64 << 10);
    let (_, victim) = t.head();
    t.change();
    let want = t.snap();
    t.w(|w| w.set_cleaning_here(true));
    t.retire("x", i64::MAX);
    assert!(
        t.w(|w| w.cleaned_seqs()).contains(&victim),
        "{:?} {:?}",
        t.stats(),
        t.w(|w| w.last_pass())
    );
    let live: Vec<_> = (0..30)
        .map(|s| {
            t.db.as_ref()
                .unwrap()
                .db
                .live_wal(t.id, &format!("m{s}"))
                .unwrap()
                .len()
        })
        .collect();
    assert!(live.iter().all(|&n| n == 4), "{live:?}");
    t.live_checks();
    assert_eq!(t.snap().docs, want.docs);
    verified(&t.path);
}

/// §R7.4, the end of a pass: when the next `Index`, as planned, does not
/// fit an empty region, no region change can complete until the catalog
/// shrinks, and a pass cleans nothing. The commit that shrinks the catalog
/// (here, labels of 1 MiB replaced) then succeeds, as it does with the
/// cleaner off.
#[test]
fn no_cleaning_while_the_next_index_does_not_fit() {
    let (_fs, mut t) = tsim(false);
    let id = t.id;
    // A metadata part of 1 MiB in a cold region that closes, with 2.4 MiB
    // of moved, then dropped, blobs beside it: a victim whose step 5 needs
    // the `Index` plan.
    let meta = SourceMeta {
        labels: [("n".to_string(), "b".to_string())].into_iter().collect(),
        metadata: [("m".to_string(), "z".repeat(1 << 20))]
            .into_iter()
            .collect(),
        clock_anchor_wall_ns: 0,
    };
    t.db().insert_source(&meta).unwrap();
    t.change();
    for q in [1u64, 2] {
        let m = SegmentMeta {
            rows: 1,
            first_ts: q as i64 * 10,
            last_ts: q as i64 * 10 + 1,
        };
        t.db()
            .insert_segment_with_index(id, "s", q, &m, &vec![1; 1200 << 10], None)
            .unwrap();
    }
    let (src, s) = (t.src, t.stream("s"));
    for q in [1u64, 2] {
        t.w(|w| w.move_blobs(&[(src, s, q, MOVE_DATA)])).unwrap();
    }
    t.w(|w| w.close_cold_for_test());
    // Labels of 1 MiB, which a later commit removes, and caller names,
    // whose `Index` entries are larger than their operations.
    let labels = |n: usize| -> BTreeMap<String, String> {
        [
            ("n".to_string(), "c".to_string()),
            ("big".to_string(), "l".repeat(n)),
        ]
        .into_iter()
        .collect()
    };
    let big = t
        .db()
        .insert_source(&SourceMeta {
            labels: labels(1 << 20),
            metadata: Default::default(),
            clock_anchor_wall_ns: 0,
        })
        .unwrap();
    let bsrc = t.w(|w| *w.catalog().sources.keys().next_back().unwrap());
    let mut k = 0u32;
    let mut batch = |t: &mut T, n: u32| {
        let ops: Vec<Op<Vec<u8>>> = (0..n)
            .map(|_| {
                k += 1;
                Op::CallerRows {
                    source_id: bsrc,
                    name: format!("{k:0>8}"),
                    rows: vec![(1, vec![])],
                }
            })
            .collect();
        t.w(|w| w.commit(&ops)).unwrap();
    };
    while t.w(|w| w.plan_len_for_test()) < 2 << 20 {
        batch(&mut t, 2000);
    }
    t.change();
    let used = |t: &T| {
        t.w(|w| w.end_file_for_test()) - crate::archive::v6::region::region_start(t.head().0, S)
    };
    while t.w(|w| w.plan_len_for_test()) + 200 < S && used(&t) + 300_000 < S {
        batch(&mut t, 500);
    }
    t.w(|w| w.set_cleaning_here(true));
    let op: Op<Vec<u8>> = Op::DropSegments {
        source_id: src,
        segments: vec![(s, 1), (s, 2)],
    };
    t.w(|w| w.commit(&[op])).unwrap();
    assert_eq!(
        t.stats().cleanings,
        0,
        "{:?} {:?}",
        t.w(|w| w.last_pass()),
        t.stats()
    );
    t.db()
        .update_source_labels(big, &labels(1))
        .unwrap_or_else(|e| panic!("the commit that shrinks the catalog: {e}"));
    t.db().insert_wal_rows(id, &[row("y", 1, 1000)]).unwrap();
    t.live_checks();
    verified(&t.path);
}

#[path = "region_cleaner_cost_tests.rs"]
mod cost;
