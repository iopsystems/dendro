//! What one cleaning and one pass cost (FORMAT-v6-regions §R7.4): the
//! regions a failure consumes, the size of a group of carries beside a
//! large `Index`, the reads a refused victim costs at later commits, what a
//! cleaning reads before its first commit, and the pauses after a failed
//! pass. Each test names the mutation (`DENDRO_REGION_MUTATION`) under
//! which it fails.

use super::*;
use crate::archive::v6::io::test_io::FAIL_LEN_AFTER_ONE;
use crate::archive::v6::ops::Op;
use crate::archive::v6::sim::fs::{CrashMode, FullVolume, SimFs};

/// `n` streams with 100-byte names, one row each: an inline `Index` of
/// about 136 bytes a stream, that no part can hold.
fn many_streams(t: &mut T, n: u32) {
    let id = t.id;
    for a in (0..n).step_by(500) {
        let rows: Vec<WalRow> = (a..a + 500)
            .map(|k| WalRow {
                stream: format!("{k:0>100}"),
                ts: 1,
                wall_offset: 0,
                row: vec![1; 4],
            })
            .collect();
        t.db().insert_wal_rows(id, &rows).unwrap();
    }
}

fn caller_row(t: &mut T, name: &str, ts: i64, len: usize) {
    let id = t.id;
    t.db()
        .insert_caller_rows(
            id,
            name,
            &[CallerRow {
                ts,
                blob: vec![3; len],
            }],
        )
        .unwrap();
}

fn retire_op(t: &T, stream: &str) -> Op<Vec<u8>> {
    Op::RetireRows {
        source_id: t.src,
        stream_id: t.stream(stream),
        through_ts: i64::MAX,
    }
}

/// §R7.4: every sync marker after the first fails while a pass cleans one
/// victim of twelve caller names, each its own commit. The first marker
/// that fails leaves the head region, and the cleaning stops before its
/// next call: one region left. Before the fix, each later carry made the
/// owed change and went on, and the pass left 12.
///
/// Red under `FailedMarkerGoesOn`.
#[test]
fn a_failed_marker_stops_the_cleaning_before_its_next_call() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    for s in 0..12 {
        caller_row(&mut t, &format!("c{s}"), 1, 1100 << 10);
        let b = 1000 + s as i64 * 100;
        t.rows("x", b..b + 12, 60 << 10);
    }
    t.change();
    for s in 0..12 {
        caller_row(&mut t, &format!("c{s}"), 9, 100);
    }
    t.rows("x", 100_000..100_040, 64 << 10);
    t.change();
    t.w(|w| w.set_cleaning_here(true));
    let before = t.stats().regions_abandoned;
    FAIL_LEN_AFTER_ONE.with(|f| f.set(crate::archive::v6::log::MARKER_LEN));
    t.retire("x", i64::MAX);
    FAIL_LEN_AFTER_ONE.with(|f| f.set(0));
    let st = t.stats();
    assert_eq!(
        t.w(|w| w.last_pass()).map(|p| p.0),
        Some(PassEnd::Failed),
        "{st:?}"
    );
    assert_eq!(st.regions_abandoned - before, 1, "{st:?}");
    t.rows("y", [1], 10);
    t.live_checks();
    verified(&t.path);
}

/// §R7.4: one failed write or sync in a pass, at each call the pass makes,
/// its final frees included, consumes at most two regions or positions
/// (the open cold region or a held position, and the head region), all in
/// cleaning's count and none in the cap's.
///
/// The case of a failure in the frees at the end of a pass is seen
/// (`in_frees`). Red under `FinalFreesAreCallers`.
#[test]
fn one_failure_in_a_pass_consumes_at_most_two_regions() {
    let (mut most, mut failed, mut in_frees) = (0, 0, 0);
    for k in 1..40 {
        let _h = hooks();
        let (_fs, mut t) = tsim(false);
        victim_fixture(&mut t);
        // An open cold region, so that a failed `Blobs` sync closes one, and
        // a second cold region, closed and unnamed by any `Index`, that
        // the pass's final frees free.
        let (src, s) = (t.src, t.stream("s"));
        t.segment(9);
        t.segment(10);
        t.w(|w| w.move_blobs(&[(src, s, 9, MOVE_DATA)])).unwrap();
        t.w(|w| w.close_cold_for_test());
        t.w(|w| w.move_blobs(&[(src, s, 10, MOVE_DATA)])).unwrap();
        let drop9: Op<Vec<u8>> = Op::DropSegments {
            source_id: src,
            segments: vec![(s, 9)],
        };
        t.w(|w| w.commit(&[drop9])).unwrap();
        t.w(|w| w.set_cleaning_here(true));
        let b = t.stats();
        let (caller0, clean0) = t.w(|w| w.failure_counts_for_test());
        let passes0 = t.w(|w| w.clean_passes()).0;
        t.fail_in(k);
        let op = retire_op(&t, "x");
        let r = t.w(|w| w.commit(&[op]));
        let fired = t.faults.fired();
        t.faults.set(None);
        let a = t.stats();
        let (caller1, clean1) = t.w(|w| w.failure_counts_for_test());
        let consumed =
            a.regions_abandoned + a.held_positions - b.regions_abandoned - b.held_positions;
        let pass = t.w(|w| w.last_pass());
        let ran = t.w(|w| w.clean_passes()).0 > passes0;
        if r.is_ok() && ran {
            assert!(
                clean1 - clean0 <= 2 && caller1 == caller0,
                "k {k}: caller {caller0}->{caller1}, cleaning {clean0}->{clean1}, {pass:?}"
            );
            most = most.max(consumed);
            failed += u64::from(matches!(pass, Some((PassEnd::Failed, ..))));
            if fired && !matches!(pass, Some((PassEnd::Failed, ..))) && clean1 > clean0 {
                in_frees += 1;
            }
        }
        t.rows("y", [1], 10);
        t.live_checks();
        if !fired {
            break;
        }
    }
    assert!(most <= 2, "one pass consumed {most}");
    assert!(failed >= 5, "passes that ended on a failure: {failed}");
    assert!(in_frees >= 1, "no failure was met in the pass's frees");
}

/// §R7.4 steps 2 and 4, and §R6.2: beside an inline `Index` of 2.7 MB in
/// a 4 MiB region, 20 stream carries of about 100 KiB each fit, and 20
/// together do not. A group is limited by the room beside the newest
/// `Index`, so the victim is cleaned in a few commits, and the small
/// commits after it read nothing. Before the fix the group was refused,
/// the victim was never cleaned, and each 152-byte commit read 1,955,500
/// bytes.
///
/// Red under `GroupIgnoresIndexRoom` (20 single commits after the refused
/// group) and, with `carry_limit_for_test`, under `RefusedGroupSkipsRest`
/// (below).
#[test]
fn carries_are_grouped_within_the_room_beside_a_large_index() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    many_streams(&mut t, 20_000);
    for s in 0..20 {
        t.rows(&format!("m{s}"), 1..=2, 50 << 10);
    }
    t.change();
    for s in 0..20 {
        t.rows(&format!("m{s}"), 10..=14, 100);
    }
    t.rows("x", 1..=16, 64 << 10);
    let (_, victim) = t.head();
    t.change();
    let index = t.w(|w| w.last_index_len_for_test());
    assert!(index > S / 2, "an Index of {index} bytes");
    t.w(|w| w.set_cleaning_here(true));
    let n0 = t.w(|w| w.next_number_for_test());
    t.retire("x", i64::MAX);
    let records = t.w(|w| w.next_number_for_test()) - n0;
    assert!(
        t.w(|w| w.cleaned_seqs()).contains(&victim),
        "{:?}",
        t.stats()
    );
    assert!(records <= 10, "{records} records for 20 carries");
    for k in 0..4 {
        let r0 = read();
        t.retire("m0", 10 + k);
        assert_eq!(read() - r0, 0, "a small commit read");
    }
    t.live_checks();
    verified(&t.path);
}

/// The same for caller names, with a document after them in the last
/// group: the document is restated too.
///
/// Red under `GroupIgnoresIndexRoom`.
#[test]
fn caller_carries_are_grouped_within_the_room_beside_a_large_index() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    many_streams(&mut t, 20_000);
    for s in 0..20 {
        caller_row(&mut t, &format!("c{s}"), 1, 100 << 10);
    }
    t.change();
    for s in 0..20 {
        caller_row(&mut t, &format!("c{s}"), 2, 100);
    }
    t.doc(0, "a document");
    t.rows("x", 1..=16, 64 << 10);
    let (_, victim) = t.head();
    t.change();
    t.w(|w| w.set_cleaning_here(true));
    let n0 = t.w(|w| w.next_number_for_test());
    t.retire("x", i64::MAX);
    let records = t.w(|w| w.next_number_for_test()) - n0;
    let doc = t.w(|w| seq_of(w.catalog().documents[0].content.as_ref().unwrap().1.offset));
    assert_ne!(doc, victim, "the document is restated");
    assert!(
        t.w(|w| w.cleaned_seqs()).contains(&victim),
        "{:?}",
        t.stats()
    );
    assert!(records <= 10, "{records} records for 21 carries");
    t.live_checks();
    verified(&t.path);
}

/// §R7.4 step 4: a group that is refused is tried one operation at a
/// time, so that carries that each fit are still restated. A test's limit
/// lets every carry into one group, which does not fit beside the
/// `Index`.
///
/// Red under `RefusedGroupSkipsRest`.
#[test]
fn a_refused_group_is_tried_one_operation_at_a_time() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    many_streams(&mut t, 20_000);
    for s in 0..20 {
        caller_row(&mut t, &format!("c{s}"), 1, 100 << 10);
    }
    t.change();
    for s in 0..20 {
        caller_row(&mut t, &format!("c{s}"), 2, 100);
    }
    t.rows("x", 1..=16, 64 << 10);
    let (_, victim) = t.head();
    t.change();
    t.w(|w| w.set_cleaning_here(true));
    t.w(|w| w.set_carry_limit_for_test(Some(u64::MAX)));
    t.retire("x", i64::MAX);
    assert!(
        t.w(|w| w.cleaned_seqs()).contains(&victim),
        "{:?}",
        t.stats()
    );
    t.live_checks();
    verified(&t.path);
}

/// §R7.4: 60 streams whose carries fit, then one of 6.4 MB that does not.
/// Every stream's size is checked before a row is read, so the pass that
/// refuses the victim reads no row, and the small commits after it read
/// nothing. Before the fix each 152-byte commit read 10,879,660 bytes.
///
/// Red under `FitCheckedWhileReading`.
#[test]
fn a_stream_that_cannot_fit_is_refused_before_any_row_is_read() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    for s in 0..60 {
        t.rows(&format!("m{s:02}"), 1..=3, 60 << 10);
    }
    t.rows("zbig", 1..=100, 64 << 10);
    t.change();
    for s in 0..60 {
        t.rows(&format!("m{s:02}"), [10, 11, 12, 13], 20);
    }
    t.rows("zbig", [100_000], 100);
    t.rows("x", 1..=40, 64 << 10);
    t.change();
    for k in 0..10 {
        t.rows("keep", [k], 2200 << 10);
        t.rows("x", 100 + k * 100..124 + k * 100, 64 << 10);
        t.change();
    }
    t.w(|w| w.set_cleaning_here(true));
    let r0 = read();
    t.retire("x", i64::MAX);
    let first = read() - r0;
    assert_eq!(t.stats().regions_uncleanable, 1, "{:?}", t.stats());
    assert!(first < 1 << 20, "the pass read {first} bytes");
    for k in 0..4 {
        let r0 = read();
        t.retire("m59", 10 + k);
        assert_eq!(read() - r0, 0, "a small commit read");
    }
    t.live_checks();
}

/// §R7.4: a victim refused after a large read (a blob that does not match
/// its CRC, after 15 that do) is not chosen again while the head region is
/// the same, though each segment drop changes its live count: the drops
/// read nothing. After the head region changes it is tried once more.
/// Before the fix each drop read 1.2 to 1.5 MB.
///
/// Red under `RefusedRetriedOnCount`.
#[test]
fn a_victim_refused_after_a_read_is_held_until_the_head_changes() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    let id = t.id;
    for q in 1..=16u64 {
        let m = SegmentMeta {
            rows: 1,
            first_ts: q as i64 * 10,
            last_ts: q as i64 * 10 + 1,
        };
        t.db()
            .insert_segment(id, "s", q, &m, &vec![1; 100 << 10])
            .unwrap();
    }
    t.rows("x", 1..=32, 64 << 10);
    let (_, seq) = t.head();
    let st = t.stream("s");
    let at = t.w(|w| {
        w.catalog().sources[&t.src].streams[&st].segments[&16]
            .data
            .offset
    });
    assert_eq!(seq_of(at), seq);
    let off = file_at(&t, at);
    t.w(|w| w.overwrite_for_test(off + 50, &[9]));
    t.change();
    t.w(|w| w.set_cleaning_here(true));
    t.retire("x", i64::MAX);
    assert_eq!(t.stats().regions_uncleanable, 1, "{:?}", t.stats());
    for q in 1..5u64 {
        let r0 = read();
        let op: Op<Vec<u8>> = Op::DropSegments {
            source_id: t.src,
            segments: vec![(st, q)],
        };
        t.w(|w| w.commit(&[op])).unwrap();
        assert_eq!(read() - r0, 0, "drop of segment {q} read");
    }
    assert_eq!(t.stats().regions_uncleanable, 1);
    t.change();
    let r0 = read();
    t.rows("y", [1], 10);
    assert!(read() - r0 > 0, "tried again after the head region changed");
    assert_eq!(t.stats().regions_uncleanable, 1, "and refused again");
    t.live_checks();
}

/// §R7.4 step 4: 40 caller names of 2.7 MiB each in a victim. A cleaning
/// reads one operation, commits its group when full, then reads the next:
/// before its first commit it has read one name's rows. The first carry's
/// write fails, so the reads measured are those before it: 2,782,568
/// bytes. Before the fix it read 110,613,240 bytes, every name, first
/// (110,630,480 under the mutation on the current code).
///
/// Red under `GroupsBuiltFirst`.
#[test]
fn a_cleaning_reads_one_operation_before_its_first_commit() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    for s in 0..40i64 {
        for c in 0..3i64 {
            caller_row(&mut t, &format!("c{s}"), c, 900 << 10);
            let b = 1000 + (s * 3 + c) * 10;
            t.rows("x", b..b + 10, 60 << 10);
        }
    }
    t.change();
    for s in 0..40 {
        caller_row(&mut t, &format!("c{s}"), 9, 100);
    }
    t.rows("x", 100_000..100_040, 64 << 10);
    t.change();
    t.w(|w| w.set_cleaning_here(true));
    let op = retire_op(&t, "x");
    // The retire's own commit and marker succeed, then the first carry's
    // write fails.
    t.fail_in(4);
    let r0 = read();
    t.w(|w| w.commit(&[op])).unwrap();
    t.faults.set(None);
    let got = read() - r0;
    let failure = t.w(|w| w.last_clean_failure());
    assert_eq!(
        failure.as_ref().map(|f| f.0),
        Some("caller rows"),
        "{failure:?}"
    );
    // One name's rows are 3 x 900 KiB, 2,764,800 bytes: 2,782,568 read.
    assert!(got < 3 << 20, "read {got} bytes before the first carry");
    t.rows("y", [1], 10);
    t.live_checks();
}

/// §R7.4: the file cannot grow, with an error that is not `ENOSPC` (a
/// file size limit, say). The pass that meets it ends on a failure, and
/// no pass runs again while the head region is the same: the small
/// commits after it read nothing. Before the fix each read 1,228,800
/// bytes.
///
/// Red under `GrowthFailureNoPause`.
#[test]
fn a_pass_that_ends_on_a_failed_growth_pauses_cleaning() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    for q in 1..=3u64 {
        let id = t.id;
        let m = SegmentMeta {
            rows: 1,
            first_ts: q as i64 * 10,
            last_ts: q as i64 * 10 + 1,
        };
        t.db()
            .insert_segment_with_index(id, "s", q, &m, &vec![1; 400 << 10], None)
            .unwrap();
    }
    t.rows("x", 1..=40, 64 << 10);
    t.change();
    t.w(|w| w.set_cleaning_here(true));
    t.faults.set_fail_resize(true);
    t.retire("x", i64::MAX);
    assert_eq!(t.w(|w| w.last_pass()).map(|p| p.0), Some(PassEnd::Failed));
    let passes = t.w(|w| w.clean_passes()).0;
    for k in 0..10 {
        let r0 = read();
        t.rows("y", [k], 10);
        assert_eq!(read() - r0, 0, "commit {k} read");
    }
    assert_eq!(t.w(|w| w.clean_passes()).0, passes);
    t.faults.set_fail_resize(false);
    t.change();
    t.rows("y", [100], 10);
    assert!(t.stats().cleanings >= 1, "{:?}", t.stats());
    t.live_checks();
}

/// §R7.4: after a pass that ended on a failure on a full volume, cleaning
/// pauses only until the head region changes; with space back, the next
/// pass cleans.
///
/// Red under `CleanPausedForGood`.
#[test]
fn cleaning_resumes_after_a_full_volume_once_the_head_changes() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    victim_fixture(&mut t);
    let len = crate::archive::v6::region::region_start(t.head().0 + 1, S);
    t.w(|w| w.set_cleaning_here(true));
    NOSPC_FROM.with(|n| n.set(len));
    t.retire("x", i64::MAX);
    assert_eq!(t.w(|w| w.last_pass()).map(|p| p.0), Some(PassEnd::Failed));
    test_io::clear();
    t.change();
    t.rows("y", [1], 10);
    assert!(t.stats().cleanings >= 1, "{:?}", t.stats());
    t.live_checks();
}

/// §R7.4: a read of a cleaning that failed leaves its victim until the
/// head region changes, not for good: with the block readable again, the
/// pass after the change cleans it.
///
/// Red under `UnreadForGood`.
#[test]
fn a_victim_whose_read_failed_is_tried_again_after_the_head_changes() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    let victim = victim_fixture(&mut t);
    let a = t.w(|w| w.catalog().documents[0].content.as_ref().unwrap().1);
    let at = file_at(&t, a.offset);
    t.w(|w| w.set_cleaning_here(true));
    BAD_READS.with(|b| b.borrow_mut().push((at, at + 1)));
    t.retire("x", i64::MAX);
    assert_eq!(t.stats().regions_uncleanable, 1);
    test_io::clear();
    t.rows("y", [1], 10);
    assert_eq!(
        t.stats().regions_uncleanable,
        1,
        "until the head region changes"
    );
    t.change();
    assert_eq!(t.stats().regions_uncleanable, 0);
    t.rows("y", [2], 10);
    assert!(
        t.w(|w| w.cleaned_seqs()).contains(&victim) || !t.seq_in_use(victim),
        "{:?}",
        t.stats()
    );
    t.live_checks();
}

/// §R7.4: a change that a cleaning's carry needs, and that cannot start
/// with nothing written because the file cannot grow, is not left owed:
/// the caller's next commit goes to the head region.
///
/// Red under `StopLeavesChangeOwed`.
#[test]
fn a_change_a_cleaning_could_not_start_is_not_owed() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    t.rows("w", 1..=12, 64 << 10);
    t.rows("x", 1..=45, 64 << 10);
    t.change();
    t.rows("v", 1..=54, 64 << 10);
    t.w(|w| w.set_cleaning_here(true));
    t.faults.set_fail_resize(true);
    t.retire("x", i64::MAX);
    assert_eq!(t.w(|w| w.last_pass()).map(|p| p.0), Some(PassEnd::Failed));
    assert_eq!(t.w(|w| w.pending_for_test()), "none");
    let head = t.head();
    t.rows("y", [1], 10);
    assert_eq!(
        t.head(),
        head,
        "the caller's commit stays in the head region"
    );
    t.faults.set_fail_resize(false);
    t.live_checks();
}

/// `commits` commits of one `CallerRows` operation for each of `names`
/// names of 60 characters, each with one row of `len` bytes at the
/// commit's index: the rows of many names in each record.
fn names_in_records(t: &T, names: u32, commits: i64, len: usize) {
    for c in 0..commits {
        let ops: Vec<Op<Vec<u8>>> = (0..names)
            .map(|k| Op::CallerRows {
                source_id: t.src,
                name: format!("{k:0>60}"),
                rows: vec![(c, vec![1; len])],
            })
            .collect();
        t.w(|w| w.commit(&ops)).unwrap();
    }
}

/// §R7.4 step 4: a victim holding the rows of 2,000 caller names in one
/// record. The fit check and the carries read that record's meta once
/// each for all the names, not once for each name.
///
/// Red under `CallerRowsReadPerName`.
#[test]
fn many_names_in_one_record_read_it_once_per_step() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    names_in_records(&t, 2000, 1, 20);
    t.rows("x", 1..=40, 64 << 10);
    t.change();
    t.rows("x", 50..=90, 64 << 10);
    t.w(|w| w.set_cleaning_here(true));
    let c0 = t.stats().cleanings;
    let r0 = read();
    t.retire("x", 40);
    let got = read() - r0;
    assert_eq!(t.stats().cleanings - c0, 1);
    // The record's meta is about 200 KB: 444,128 bytes read, where reading
    // it for each name read 808,296,000.
    assert!(got < 1 << 20, "read {got} bytes");
    t.rows("y", [1], 10);
    t.live_checks();
    verified(&t.path);
}

/// §R7.4 step 4: 500 caller names, each with a row in each of 20
/// records, more records than any small cache of decoded records would
/// keep. Each record's meta is read once by the fit check and once by
/// the carries.
///
/// Red under `CallerRowsReadPerName`.
#[test]
fn many_names_over_many_records_read_each_once_per_step() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    names_in_records(&t, 500, 20, 4);
    t.rows("x", 1..=30, 64 << 10);
    t.change();
    t.rows("x", 50..=90, 64 << 10);
    t.w(|w| w.set_cleaning_here(true));
    let c0 = t.stats().cleanings;
    let r0 = read();
    t.retire("x", 40);
    let got = read() - r0;
    assert_eq!(t.stats().cleanings - c0, 1);
    // The records' meta is about 1 MB: 2,062,560 bytes read, where reading
    // them for each name read 1,011,320,000.
    assert!(got < 4 << 20, "read {got} bytes");
    t.rows("y", [1], 10);
    t.live_checks();
    verified(&t.path);
}

/// §R7.4 step 4, through the public calls only: 2,000 caller names, each
/// row its own commit, cleaned once (which carries them together into a
/// few records) and then again, at each of three `prune_wal` calls.
///
/// Red under `CallerRowsReadPerName`.
#[test]
fn names_carried_together_are_cleaned_again_reading_each_record_once() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    for k in 0..2000 {
        caller_row(&mut t, &format!("{k:0>60}"), 1, 20);
    }
    t.rows("x", 1..=36, 64 << 10);
    t.change();
    t.w(|w| w.set_cleaning_here(true));
    let id = t.id;
    for z in 0..3 {
        let c0 = t.stats().cleanings;
        let r0 = read();
        t.db().prune_wal(id, "x", 1_000 * z + 50).unwrap();
        let got = read() - r0;
        assert_eq!(t.stats().cleanings - c0, 1);
        // 700,000 bytes, then 476,128 at each later cleaning, where reading
        // the records for each name read 872,296,000.
        assert!(got < 1 << 20, "prune {z}: read {got} bytes");
        t.rows("x", 1_000 * z + 100..1_000 * z + 145, 64 << 10);
        t.change();
    }
    t.live_checks();
    verified(&t.path);
}

/// §R7.4 steps 2 and 4: 2,000 streams whose rows one commit wrote, and
/// 2,000 document revisions, cleaned once (which carries the documents
/// together into a few records) and then again. A stream's carry and a
/// document's read only their rows and body, whose places the catalog
/// holds, and no record's meta.
#[test]
fn many_streams_and_documents_in_one_record_read_only_their_bytes() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    let id = t.id;
    let rows: Vec<WalRow> = (0..2000)
        .map(|k| WalRow {
            stream: format!("{k:0>60}"),
            ts: 1,
            wall_offset: 0,
            row: vec![1; 20],
        })
        .collect();
    t.db().insert_wal_rows(id, &rows).unwrap();
    for k in 0..2000 {
        t.db()
            .put_document(KIND, &format!("{k:0>60}"), "s", "\"b\"")
            .unwrap();
    }
    t.rows("x", 1..=36, 64 << 10);
    t.change();
    t.w(|w| w.set_cleaning_here(true));
    for z in 0..3 {
        let c0 = t.stats().cleanings;
        let r0 = read();
        t.retire("x", 1_000 * z + 50);
        let got = read() - r0;
        assert_eq!(t.stats().cleanings - c0, 1);
        // 2,000 rows of 20 bytes and 2,000 bodies of 3: 46,000 bytes.
        assert!(got < 64 << 10, "cleaning {z}: read {got} bytes");
        t.rows("x", 1_000 * z + 100..1_000 * z + 145, 64 << 10);
        t.change();
    }
    t.live_checks();
    verified(&t.path);
}

/// §R7.4: a victim refused because a carry does not fit, where the rows
/// that make it too large lie in other regions. Stream `big` has 5 MiB of
/// rows in earlier regions and one small row in the victim, so its carry
/// does not fit an empty region. Retention then removes those rows: the
/// victim's own live count does not change, and its carry is now one
/// row. After the head region changes it is chosen again and cleaned, and
/// freed at a later change.
///
/// Red under `RefusedHeldUntilCountChanges`.
#[test]
fn a_refused_victim_is_tried_again_when_the_head_changes() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    t.rows("big", 1..=80, 64 << 10);
    t.change();
    t.rows("big", [1000], 100);
    t.rows("x", 1..=45, 64 << 10);
    let (_, victim) = t.head();
    t.change();
    t.w(|w| w.set_cleaning_here(true));
    t.retire("x", i64::MAX);
    assert_eq!(t.stats().regions_uncleanable, 1, "{:?}", t.stats());
    let live = t.w(|w| w.region_live().of_seq(victim));
    t.retire("big", 79);
    assert_eq!(
        t.w(|w| w.region_live().of_seq(victim)),
        live,
        "the victim's live count is the same"
    );
    let c0 = t.stats().cleanings;
    for k in 0..4 {
        t.change();
        t.rows("y", k * 100..k * 100 + 20, 100);
        t.retire("y", k * 100 + 19);
    }
    assert!(t.stats().cleanings > c0, "{:?}", t.stats());
    assert!(!t.seq_in_use(victim), "the victim is freed");
    assert_eq!(t.stats().regions_uncleanable, 0, "{:?}", t.stats());
    t.rows("y", [100_000], 10);
    t.live_checks();
    verified(&t.path);
}

/// §R7.4: the growth of the file that a carry's region change needs
/// fails (with an error that is not `ENOSPC`). The pass ends on a
/// failure that met a failed growth, so no pass runs again while the
/// head region is the same: ten small commits after it read nothing.
/// Before the fix they read 7,864,320 bytes.
///
/// Red under `ChangeGrowthNotCounted`.
#[test]
fn a_failed_growth_for_a_region_change_pauses_cleaning() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    t.rows("w", 1..=12, 64 << 10);
    t.rows("x", 1..=45, 64 << 10);
    t.change();
    t.rows("v", 1..=54, 64 << 10);
    t.w(|w| w.set_cleaning_here(true));
    t.faults.set_fail_resize(true);
    t.retire("x", i64::MAX);
    assert_eq!(
        t.w(|w| w.last_pass()).map(|p| p.0),
        Some(PassEnd::Failed),
        "{:?}",
        t.w(|w| w.last_clean_failure())
    );
    let r0 = read();
    for k in 0..10 {
        t.rows("y", [k], 10);
    }
    let got = read() - r0;
    t.faults.set_fail_resize(false);
    assert_eq!(got, 0, "the small commits read");
    t.live_checks();
    verified(&t.path);
}

/// §R7.4: a failed growth pauses cleaning after the pass that met it
/// only. A victim holds segment blobs, which a cleaning moves to a cold
/// region. The first pass fails to grow the file for that region and
/// pauses cleaning until the head region changes. After the change,
/// growth works, and a later pass fails on a write in the cold region,
/// which leaves the head region in place: that pass does not pause
/// cleaning, so the next commit runs a pass again.
///
/// Red under `GrowthFailedNeverReset`.
#[test]
fn a_failed_growth_pauses_only_after_the_pass_that_met_it() {
    let fixture = || {
        let (fs, mut t) = tsim(false);
        let id = t.id;
        for q in 1..=12u64 {
            let m = SegmentMeta {
                rows: 1,
                first_ts: q as i64 * 10,
                last_ts: q as i64 * 10 + 1,
            };
            t.db()
                .insert_segment(id, "s", q, &m, &vec![q as u8; 64 << 10])
                .unwrap();
        }
        t.rows("x", 1..=45, 64 << 10);
        t.change();
        t.w(|w| w.set_cleaning_here(true));
        t.faults.set_fail_resize(true);
        t.retire("x", i64::MAX);
        t.faults.set_fail_resize(false);
        assert_eq!(t.w(|w| w.last_pass()).map(|p| p.0), Some(PassEnd::Failed));
        t.w(|w| w.set_cleaning_here(false));
        t.change();
        t.w(|w| w.set_cleaning_here(true));
        (fs, t)
    };
    let mut seen = false;
    for k in 1..20 {
        let _h = hooks();
        let (_fs, mut t) = fixture();
        let (head, passes) = (t.head(), t.w(|w| w.clean_passes().0));
        t.fail_in(k);
        let id = t.id;
        let _ = t.db().insert_wal_rows(id, &[row("y", 1, 10)]);
        t.faults.set(None);
        let failure = t.w(|w| w.last_clean_failure());
        let in_blobs = failure.as_ref().is_some_and(|f| f.0 == "blobs");
        if t.w(|w| w.clean_passes().0) != passes + 1 || !in_blobs || t.head() != head {
            continue;
        }
        seen = true;
        t.rows("y", [2], 10);
        assert_eq!(
            t.w(|w| w.clean_passes().0),
            passes + 2,
            "k {k}: no pass ran after {failure:?}"
        );
        t.live_checks();
        verified(&t.path);
        break;
    }
    assert!(seen, "no failure in step 3 that kept the head region");
}

/// §R7.4: a failed sync marker after a cleaning's step 2 commit leaves a
/// change owed, and the cleaning stops before step 3's `MoveBlobs`: one
/// region left. Made anyway, the `MoveBlobs` commit would make the
/// change, and its own failed marker leave a second.
///
/// Red under `MoveIgnoresOwed`.
#[test]
fn a_change_owed_stops_the_cleaning_before_its_move() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    victim_fixture(&mut t);
    t.w(|w| w.set_cleaning_here(true));
    let before = t.stats().regions_abandoned;
    FAIL_LEN_AFTER_ONE.with(|f| f.set(crate::archive::v6::log::MARKER_LEN));
    t.retire("x", i64::MAX);
    FAIL_LEN_AFTER_ONE.with(|f| f.set(0));
    let failure = t.w(|w| w.last_clean_failure());
    assert_eq!(failure.as_ref().map(|f| f.0), Some("blobs"), "{failure:?}");
    assert_eq!(t.stats().regions_abandoned - before, 1, "{:?}", t.stats());
    t.rows("y", [1], 10);
    t.live_checks();
    verified(&t.path);
}

/// §R7.4: a failed sync marker after a cleaning's `MoveBlobs` leaves a
/// change owed, and the cleaning stops before step 5 writes its victim's
/// parts again (the last step it reached is step 4's documents, which
/// this cold victim has none of). It is not complete. Made anyway, step 5
/// runs while the change is owed and the cleaning counts as complete.
///
/// Red under `PartsIgnoreOwed`.
#[test]
fn a_change_owed_stops_the_cleaning_before_its_parts() {
    let _p = super::super::small_parts();
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    super::super::parts_victim_fixture(&mut t);
    let before = t.stats();
    FAIL_LEN_AFTER_ONE.with(|f| f.set(crate::archive::v6::log::MARKER_LEN));
    t.rows("y", [1], 10);
    FAIL_LEN_AFTER_ONE.with(|f| f.set(0));
    let failure = t.w(|w| w.last_clean_failure());
    assert_eq!(
        failure.as_ref().map(|f| f.0),
        Some("documents"),
        "{failure:?}"
    );
    let after = t.stats();
    assert_eq!(after.cleanings, before.cleanings, "{after:?}");
    assert_eq!(after.regions_abandoned - before.regions_abandoned, 1);
    t.rows("y", [2], 10);
    t.live_checks();
    verified(&t.path);
}

/// §R7.4: a refused group of carries is tried one operation at a time,
/// and when the sync marker after one of those commits fails, the
/// cleaning stops before the next: one region left. Made anyway, each
/// single commit would make the owed change and leave another region.
///
/// Red under `RetriesIgnoreOwed`.
#[test]
fn a_change_owed_stops_the_single_retries_of_a_refused_group() {
    let _h = hooks();
    let (_fs, mut t) = tsim(false);
    many_streams(&mut t, 20_000);
    for s in 0..20 {
        caller_row(&mut t, &format!("c{s}"), 1, 100 << 10);
    }
    t.change();
    for s in 0..20 {
        caller_row(&mut t, &format!("c{s}"), 2, 100);
    }
    t.rows("x", 1..=16, 64 << 10);
    t.change();
    t.w(|w| w.set_cleaning_here(true));
    t.w(|w| w.set_carry_limit_for_test(Some(u64::MAX)));
    let before = t.stats().regions_abandoned;
    FAIL_LEN_AFTER_ONE.with(|f| f.set(crate::archive::v6::log::MARKER_LEN));
    t.retire("x", i64::MAX);
    FAIL_LEN_AFTER_ONE.with(|f| f.set(0));
    let failure = t.w(|w| w.last_clean_failure());
    assert_eq!(
        failure.as_ref().map(|f| f.0),
        Some("caller rows"),
        "{failure:?}"
    );
    assert_eq!(t.stats().regions_abandoned - before, 1, "{:?}", t.stats());
    t.rows("y", [1], 10);
    t.live_checks();
    verified(&t.path);
}

/// §R7.4 step 3, in 16 MiB regions: a victim with 6 MiB of segment blobs
/// moves them in `MoveBlobs` calls of at most 4 MiB of blobs each, so a
/// cleaning whose first write in step 3 fails has read at most 4 MiB of
/// blobs before it. In 4 MiB regions a victim at most half live holds
/// no more blobs than one call takes.
///
/// Red under `MoveChunkIgnoresBytes`.
#[test]
fn a_victims_blobs_are_moved_in_calls_of_at_most_4_mib() {
    let fixture = || {
        let fs = SimFs::new(CrashMode::Adversarial, FullVolume::Linux);
        let path = fs.path("c.dendro");
        let faults = Faults::none();
        let layout = Layout::Regions {
            region_bytes: 16 << 20,
        };
        let mut db = ArchiveMut::create_with_layout_faults(&path, layout, faults.clone()).unwrap();
        let meta = SourceMeta {
            labels: [("n".to_string(), "a".to_string())].into_iter().collect(),
            metadata: Default::default(),
            clock_anchor_wall_ns: 0,
        };
        let id = db.insert_source(&meta).unwrap();
        let src = db.with_log_writer(|w| *w.catalog().sources.keys().next().unwrap());
        db.with_log_writer(|w| w.set_cleaning_here(false));
        let mut t = T {
            _d: tempfile::tempdir().unwrap(),
            path,
            db: Some(db),
            faults,
            id,
            src,
        };
        for q in 1..=40u64 {
            let m = SegmentMeta {
                rows: 1,
                first_ts: q as i64 * 10,
                last_ts: q as i64 * 10 + 1,
            };
            t.db()
                .insert_segment(id, "s", q, &m, &vec![q as u8; 150 << 10])
                .unwrap();
        }
        t.rows("x", 1..=150, 64 << 10);
        t.change();
        t.w(|w| w.set_cleaning_here(true));
        (fs, t)
    };
    let mut seen = None;
    for k in 1..40 {
        let _h = hooks();
        let (_fs, t) = fixture();
        let op = retire_op(&t, "x");
        t.fail_in(k);
        let r0 = read();
        let _ = t.w(|w| w.commit(&[op]));
        let got = read() - r0;
        t.faults.set(None);
        if t.w(|w| w.last_clean_failure())
            .is_some_and(|f| f.0 == "blobs")
        {
            seen = Some(got);
            break;
        }
    }
    let got = seen.expect("a failure in step 3");
    assert!(got < (4 << 20) + (1 << 20), "read {got} bytes before it");
}
