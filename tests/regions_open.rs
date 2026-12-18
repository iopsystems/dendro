//! The reader of region files (FORMAT-v6-regions §R5, §R8) on the states
//! the crash table (§R12) leaves on disk, one test per row a reader sees.
//! The files come from the test-only region writer, `RegionFixture`, and
//! each state is made by stopping it between two steps or by editing its
//! image as a torn write, a lost page or a punch would.
#![cfg(feature = "test-support")]

use dendro::archive::{Archive, ArchiveMut, Depth, RegionFixture};
use dendro::Error;

const S: u64 = 4 << 20;
const SOURCE: u32 = 1;
const STREAM: u32 = 1;

/// A file with one source and stream "s", and rows `1..=n`, each committed
/// with its marker.
fn with_rows(n: i64) -> RegionFixture {
    let mut f = RegionFixture::create(S);
    assert_eq!(f.add_source("source"), SOURCE);
    assert_eq!(f.define_stream(SOURCE, "s"), STREAM);
    for ts in 1..=n {
        f.wal_row(SOURCE, STREAM, ts, &row(ts));
    }
    f
}

fn row(ts: i64) -> Vec<u8> {
    format!("row {ts}").into_bytes()
}

/// The live rows' timestamps, after checking each row's bytes.
fn rows(db: &Archive) -> Vec<i64> {
    db.live_wal(i64::from(SOURCE), "s")
        .unwrap()
        .into_iter()
        .map(|r| {
            assert_eq!(r.row, row(r.ts));
            r.ts
        })
        .collect()
}

fn open(f: &RegionFixture) -> Archive {
    Archive::open_bytes(f.bytes().to_vec()).unwrap()
}

fn open_err(f: &RegionFixture) -> Error {
    Archive::open_bytes(f.bytes().to_vec()).unwrap_err()
}

/// Flip a byte of the image.
fn flip(f: &mut RegionFixture, at: u64) {
    f.bytes_mut()[at as usize] ^= 0x40;
}

/// Zero `len` bytes of the image from `at`: pages a power loss dropped,
/// or a punch.
fn zero(f: &mut RegionFixture, at: u64, len: u64) {
    f.bytes_mut()[at as usize..(at + len) as usize].fill(0);
}

fn quick_problems(db: &Archive) -> Vec<String> {
    db.verify(Depth::Quick)
        .unwrap()
        .problems
        .iter()
        .map(|p| format!("{p:?}"))
        .collect()
}

fn full_problems(db: &Archive) -> Vec<String> {
    db.verify(Depth::Full)
        .unwrap()
        .problems
        .iter()
        .map(|p| format!("{p:?}"))
        .collect()
}

// --- What a file holds when nothing failed. ---

#[test]
fn rows_across_region_changes_read_back_and_verify() {
    let mut f = with_rows(2);
    f.change_region();
    f.wal_row(SOURCE, STREAM, 3, &row(3));
    f.change_region();
    f.wal_row(SOURCE, STREAM, 4, &row(4));
    f.close();
    let db = open(&f);
    assert_eq!(rows(&db), vec![1, 2, 3, 4]);
    assert!(quick_problems(&db).is_empty(), "{:?}", quick_problems(&db));
    assert!(full_problems(&db).is_empty(), "{:?}", full_problems(&db));
}

#[test]
fn an_index_inside_a_region_is_part_of_its_log() {
    let mut f = with_rows(2);
    f.index();
    f.wal_row(SOURCE, STREAM, 3, &row(3));
    let db = open(&f);
    assert_eq!(rows(&db), vec![1, 2, 3]);
    assert!(full_problems(&db).is_empty(), "{:?}", full_problems(&db));
}

#[test]
fn a_segment_in_an_earlier_region_reads_back() {
    let mut f = with_rows(0);
    f.segment(SOURCE, STREAM, 1, 10, 1, 10, b"segment bytes");
    f.change_region();
    f.wal_row(SOURCE, STREAM, 11, &row(11));
    let db = open(&f);
    assert_eq!(
        db.read_segment_bytes(i64::from(SOURCE), "s", 1).unwrap(),
        Some(b"segment bytes".to_vec())
    );
    assert_eq!(rows(&db), vec![11]);
}

/// A copy of a region file, by `serialize` and `snapshot_into`, is a file
/// of the layout this build writes, with the same rows.
#[test]
fn a_region_file_copies_to_a_linear_file() {
    // The segment holds rows older than the live ones, as a seal leaves it.
    let mut f = with_rows(0);
    f.segment(SOURCE, STREAM, 1, 10, -10, 0, b"segment bytes");
    for ts in 1..=2 {
        f.wal_row(SOURCE, STREAM, ts, &row(ts));
    }
    f.change_region();
    f.wal_row(SOURCE, STREAM, 13, &row(13));
    let db = open(&f);
    let copy = Archive::open_bytes(db.serialize().unwrap()).unwrap();
    assert_eq!(rows(&copy), vec![1, 2, 13]);
    assert_eq!(
        copy.read_segment_bytes(i64::from(SOURCE), "s", 1).unwrap(),
        Some(b"segment bytes".to_vec())
    );
    // The copy is not a region file, so a writer opens it.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("copy.dendro");
    db.snapshot_into(&path).unwrap();
    ArchiveMut::open(&path).unwrap();
}

// --- §R12, row by row. ---

/// A commit's write or sync in progress: the commit whole, torn, or
/// absent. Open reads the log to the last record that checks, and every
/// acknowledged commit is before it.
#[test]
fn a_torn_last_commit_ends_the_log_before_it() {
    let mut f = with_rows(2);
    let at = f.wal_row_unsynced(SOURCE, STREAM, 3, &row(3));
    // Whole: a plain open takes it, as in a linear file (§12.1).
    assert_eq!(rows(&open(&f)), vec![1, 2, 3]);
    // Torn in its meta, in its body, and absent (its pages dropped).
    for cut in [41, 120, 0] {
        let mut g = f.clone();
        let end = g.log_end();
        if cut == 0 {
            zero(&mut g, at, end - at);
        } else {
            zero(&mut g, at + cut, end - at - cut);
        }
        assert_eq!(rows(&open(&g)), vec![1, 2], "cut at {cut}");
    }
}

/// A marker lost before the next commit: commit, a 64-byte span that does
/// not check, commit. The lost-marker rule reads past the span.
#[test]
fn a_lost_marker_between_two_commits_is_stepped_over() {
    let mut f = with_rows(2);
    f.wal_row_unsynced(SOURCE, STREAM, 3, &row(3));
    let marker = f.marker();
    f.wal_row(SOURCE, STREAM, 4, &row(4));
    flip(&mut f, marker + 50);
    let db = open(&f);
    assert_eq!(rows(&db), vec![1, 2, 3, 4]);
    assert!(
        quick_problems(&db)
            .iter()
            .all(|p| p.starts_with("LostSyncMarker")),
        "{:?}",
        quick_problems(&db)
    );
}

/// Bytes of an earlier use cannot pass for a marker or a record: they do
/// not check under the region's seed. A region freed with its punch
/// failed keeps its old records; reused, its log ends at the new use's
/// last record.
#[test]
fn an_earlier_use_of_a_region_is_not_read() {
    let mut f = with_rows(0);
    // Region 0 holds rows 1 to 40 and no more once they are retired.
    for ts in 1..=40 {
        f.wal_row(SOURCE, STREAM, ts, &row(ts));
    }
    f.retire_rows(SOURCE, STREAM, 40);
    assert_eq!(f.change_region(), 1);
    f.wal_row(SOURCE, STREAM, 41, &row(41));
    f.free_unpunched(0);
    // The next change takes position 0 again, over the old records.
    assert_eq!(f.change_region(), 0);
    f.wal_row(SOURCE, STREAM, 42, &row(42));
    let db = open(&f);
    assert_eq!(rows(&db), vec![41, 42]);
    assert!(full_problems(&db).is_empty(), "{:?}", full_problems(&db));
}

/// Growth: the file extended and the new region's header not yet
/// written. The region is free.
#[test]
fn a_region_added_without_its_header_is_free() {
    let mut f = with_rows(2);
    let len = f.bytes().len();
    f.bytes_mut().resize(len + S as usize, 0x77);
    assert_eq!(rows(&open(&f)), vec![1, 2]);
    // Part of a region: the length holds no whole one more.
    let mut g = with_rows(2);
    let len = g.bytes().len();
    g.bytes_mut().resize(len + (S / 2) as usize, 0);
    assert_eq!(rows(&open(&g)), vec![1, 2]);
}

/// Region change, the header's write torn. The base is still the newest
/// head, and nothing acknowledged is lost.
#[test]
fn a_torn_region_header_leaves_the_base_newest() {
    let mut f = with_rows(2);
    let p = f.begin_change(false);
    let start = f.region_start(p);
    flip(&mut f, start + 60);
    assert_eq!(rows(&open(&f)), vec![1, 2]);
    // Zeros where the header was not written at all.
    let mut g = with_rows(2);
    let p = g.begin_change(false);
    let start = g.region_start(p);
    zero(&mut g, start, 4096);
    assert_eq!(rows(&open(&g)), vec![1, 2]);
}

/// Region change, the header synced and the `Index` not: a change in
/// progress. The base is read to the `prev_end` the header names.
#[test]
fn a_change_in_progress_reads_the_base_to_its_prev_end() {
    let mut f = with_rows(2);
    let p = f.begin_change(false);
    assert_eq!(rows(&open(&f)), vec![1, 2]);
    // Torn bytes of the `Index` after the header.
    let index_at = f.region_start(p) + 4096;
    f.bytes_mut()[index_at as usize..index_at as usize + 200].fill(0x11);
    let db = open(&f);
    assert_eq!(rows(&db), vec![1, 2]);
    assert!(quick_problems(&db).is_empty(), "{:?}", quick_problems(&db));
}

/// A change in progress whose header names a `prev_end` before the end of
/// the base's log: the records after it are not taken, though they check.
#[test]
fn a_change_after_a_failed_commit_excludes_it() {
    let mut f = with_rows(2);
    f.wal_row_failed(SOURCE, STREAM, 3, &row(3));
    // Before the writer leaves, a plain open takes the commit: a commit
    // reported failed can still become durable (§R8.2).
    assert_eq!(rows(&open(&f)), vec![1, 2, 3]);
    let mut in_progress = f.clone();
    in_progress.begin_change(true);
    assert_eq!(rows(&open(&in_progress)), vec![1, 2]);
    // The change done: the left region is read to `prev_end`.
    f.change_region();
    f.wal_row(SOURCE, STREAM, 4, &row(4));
    let db = open(&f);
    assert_eq!(rows(&db), vec![1, 2, 4]);
    assert!(full_problems(&db).is_empty(), "{:?}", full_problems(&db));
}

/// A retried change's header torn after the first attempt's `Index` sync
/// failed: the next writer reuses the `seq` with a new nonce, and the old
/// `Index` does not check under the new header. Here the retry's header
/// is whole and its `Index` not yet written, over the first attempt's
/// `Index`: the open must not take that `Index`.
#[test]
fn a_first_attempts_index_does_not_check_under_the_retry() {
    let f = with_rows(2);
    let mut first = f.clone();
    let p = first.begin_change(false);
    first.finish_change();
    let mut retry = f.clone();
    retry.begin_change(false);
    // The retry at the same position: the next seq and a fresh nonce.
    assert_eq!(retry.begin_change(false), p);
    let index_at = (retry.region_start(p) + 4096) as usize;
    let first_index = first.bytes()[index_at..index_at + 4096].to_vec();
    retry.bytes_mut()[index_at..index_at + 4096].copy_from_slice(&first_index);
    assert_eq!(rows(&open(&retry)), vec![1, 2]);
    // The first attempt's own file reads its `Index`.
    assert_eq!(rows(&open(&first)), vec![1, 2]);
}

/// Freeing: the punch in progress, the region partly punched with its
/// header zeros or still the old one. The durable catalog does not name
/// it, so it is not read either way.
#[test]
fn a_region_partly_punched_is_not_read() {
    let mut f = with_rows(0);
    for ts in 1..=5 {
        f.wal_row(SOURCE, STREAM, ts, &row(ts));
    }
    f.retire_rows(SOURCE, STREAM, 5);
    f.change_region();
    f.wal_row(SOURCE, STREAM, 6, &row(6));
    f.change_region();
    f.wal_row(SOURCE, STREAM, 7, &row(7));
    f.free_unpunched(0);
    let start = f.region_start(0);
    // The header still the old one, the records behind it punched.
    let mut header_kept = f.clone();
    zero(&mut header_kept, start + 4096, S - 4096);
    assert_eq!(rows(&open(&header_kept)), vec![6, 7]);
    // The header punched, the records not yet.
    let mut header_gone = f.clone();
    zero(&mut header_gone, start, 4096);
    assert_eq!(rows(&open(&header_gone)), vec![6, 7]);
}

/// Cleaning: `Blobs` written and synced, `MoveBlobs` not durable. A cold
/// region no catalog names is free.
#[test]
fn a_cold_region_no_catalog_names_is_free() {
    let mut f = with_rows(2);
    f.cold_region(&[b"moved blob", b"another"]);
    f.wal_row(SOURCE, STREAM, 3, &row(3));
    let db = open(&f);
    assert_eq!(rows(&db), vec![1, 2, 3]);
    assert!(full_problems(&db).is_empty(), "{:?}", full_problems(&db));
}

/// A sync fails, then a power loss before the next header is synced: the
/// left region is still the newest head, possibly missing bytes after its
/// last synced commit, and its log ends at the first record that does not
/// check.
#[test]
fn a_failed_sync_then_a_power_loss_keeps_the_acknowledged_commits() {
    let mut f = with_rows(2);
    let at = f.wal_row_failed(SOURCE, STREAM, 3, &row(3));
    let end = f.log_end();
    // The failed commit's pages: some reached the disk, some did not.
    zero(&mut f, at + 2048.min(end - at - 8), 8);
    assert_eq!(rows(&open(&f)), vec![1, 2]);
}

/// `ENOSPC` while extending: the change or the commit not written, and the
/// file as after a failed commit. A file extended by less than a region
/// reads as before.
#[test]
fn a_full_volume_while_extending_leaves_the_file_readable() {
    let mut f = with_rows(2);
    f.wal_row_failed(SOURCE, STREAM, 3, &row(3));
    let len = f.bytes().len();
    f.bytes_mut().resize(len + 8192, 0);
    // The failed commit checks, and a plain open takes it (§R8.2).
    assert_eq!(rows(&open(&f)), vec![1, 2, 3]);
    // The next change, into the growth position, leaves it out.
    f.change_region();
    assert_eq!(rows(&open(&f)), vec![1, 2]);
}

// --- Errors the header vector decides (§R5). ---

/// A live record whose meta does not check, in a file whose regions did
/// not change, is damage: `Corrupt`, not `Evicted`.
#[test]
fn a_damaged_live_record_in_an_earlier_region_is_corrupt() {
    let mut f = with_rows(0);
    let at = f.wal_row(SOURCE, STREAM, 1, &row(1));
    f.change_region();
    f.wal_row(SOURCE, STREAM, 2, &row(2));
    flip(&mut f, at + 44);
    assert!(matches!(open_err(&f), Error::Corrupt { .. }));
}

/// A head region's `Index` that does not check, with records after it
/// that do: damage, not a change in progress.
#[test]
fn a_damaged_index_with_records_after_it_is_corrupt() {
    let mut f = with_rows(2);
    f.change_region();
    f.wal_row(SOURCE, STREAM, 3, &row(3));
    let index_at = f.first_index();
    flip(&mut f, index_at + 44);
    assert!(matches!(open_err(&f), Error::Corrupt { .. }));
}

/// A change in progress whose `prev_end` falls inside a record of the
/// base, not at a record's end: damage.
#[test]
fn a_prev_end_inside_a_record_is_corrupt() {
    let mut f = with_rows(2);
    let at = f.wal_row_failed(SOURCE, STREAM, 3, &row(3));
    f.begin_change_ending_at(at + 8);
    assert!(matches!(open_err(&f), Error::Corrupt { .. }));
}

// --- Readers of a file a writer changes (§R8). ---

fn on_disk(f: &RegionFixture) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    std::fs::write(&path, f.bytes()).unwrap();
    (dir, path)
}

fn rewrite(path: &std::path::Path, f: &RegionFixture) {
    // In place, as a writer writes: the reader's descriptor sees it.
    use std::io::{Seek, SeekFrom, Write};
    let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(f.bytes()).unwrap();
}

#[test]
fn a_refresh_takes_new_commits_and_region_changes() {
    let mut f = with_rows(2);
    let (_dir, path) = on_disk(&f);
    let db = Archive::open(&path).unwrap();
    assert_eq!(rows(&db), vec![1, 2]);
    f.wal_row(SOURCE, STREAM, 3, &row(3));
    rewrite(&path, &f);
    assert_eq!(rows(&db), vec![1, 2, 3]);
    // A change in progress keeps the view.
    let mut changing = f.clone();
    changing.begin_change(false);
    rewrite(&path, &changing);
    assert_eq!(rows(&db), vec![1, 2, 3]);
    // Done, and a commit in the new region.
    f.change_region();
    f.wal_row(SOURCE, STREAM, 4, &row(4));
    rewrite(&path, &f);
    assert_eq!(rows(&db), vec![1, 2, 3, 4]);
}

/// A refresh that presented a commit the writer then excluded by leaving
/// the region (§R8.2 step 4) drops it once the new header is written.
#[test]
fn a_refresh_drops_a_commit_past_the_prev_end() {
    let mut f = with_rows(2);
    let (_dir, path) = on_disk(&f);
    let db = Archive::open(&path).unwrap();
    f.wal_row_failed(SOURCE, STREAM, 3, &row(3));
    rewrite(&path, &f);
    assert_eq!(rows(&db), vec![1, 2, 3]);
    f.begin_change(true);
    rewrite(&path, &f);
    assert_eq!(rows(&db), vec![1, 2]);
}

/// A reader whose view names a region freed and reused under it reads
/// `Evicted`, never the new use's bytes (§R8.3), even when the bytes at
/// the blob's range are the same and its CRC matches: the region's header
/// must hold the view's `seq` and `nonce`.
#[test]
fn a_blob_in_a_reused_region_is_evicted() {
    let mut f = with_rows(0);
    // Rows first, so the segment lies past where the next use's log ends.
    for ts in 1..=2000 {
        f.wal_row(SOURCE, STREAM, ts, &row(ts));
    }
    f.retire_rows(SOURCE, STREAM, 2000);
    let seg_at = f.segment(SOURCE, STREAM, 1, 10, 1, 10, b"segment one");
    let seg_end = f.log_end();
    let old = f.bytes()[seg_at as usize..seg_end as usize].to_vec();
    f.change_region();
    f.wal_row(SOURCE, STREAM, 2001, &row(2001));
    let (_dir, path) = on_disk(&f);
    let db = Archive::open(&path).unwrap();
    f.drop_segment(SOURCE, STREAM, 1);
    f.change_region();
    f.free(0);
    assert_eq!(f.change_region(), 0);
    assert!(f.log_end() < seg_at);
    // The old segment's bytes, at the same offsets, in the new use.
    f.bytes_mut()[seg_at as usize..seg_end as usize].copy_from_slice(&old);
    // The view is held across the writer's change, as inside one read.
    let got = db.read_snapshot(|db| {
        rewrite(&path, &f);
        db.read_segment_bytes(i64::from(SOURCE), "s", 1)
    });
    assert!(matches!(got, Err(Error::Evicted { .. })), "{got:?}");
    // Refreshed, the segment is gone.
    assert_eq!(
        db.read_segment_bytes(i64::from(SOURCE), "s", 1).unwrap(),
        None
    );
}

/// The writers of this build write only the linear layout, and refuse a
/// region file.
#[test]
fn a_writer_refuses_a_region_file() {
    let f = with_rows(1);
    let (_dir, path) = on_disk(&f);
    assert!(matches!(
        ArchiveMut::open(&path).unwrap_err(),
        Error::UnsupportedFeature { .. }
    ));
}
