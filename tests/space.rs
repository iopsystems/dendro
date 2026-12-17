//! Space on a v6 archive (FORMAT-v6.md §10): preallocation and punching
//! bound the allocated bytes, live rows of a stream that never seals are
//! carried forward, a rebase interrupted anywhere leaves a valid archive,
//! and readers and publishers keep their guarantees across punches and a
//! rebase.

// The fault hook, which is behind `test-support`.
#![cfg(feature = "test-support")]

use std::collections::BTreeMap;
use std::path::Path;

use dendro::archive::{Archive, ArchiveMut, Faults, SegmentMeta, SourceMeta, WalRow};
use dendro::replicate::{ArchivePublisher, Frame};
use dendro::Error;

fn meta() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

fn row(stream: &str, ts: i64, len: usize) -> WalRow {
    WalRow {
        stream: stream.to_string(),
        ts,
        wall_offset: 0,
        row: vec![ts as u8; len],
    }
}

/// Bytes allocated to the file at `path`.
fn allocated(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).unwrap().blocks() * 512
}

/// The names in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// A segment of `len` bytes, all `fill`, covering `[first, last]`.
fn segment(first: i64, last: i64) -> SegmentMeta {
    SegmentMeta {
        rows: (last - first + 1) as u64,
        first_ts: first,
        last_ts: last,
    }
}

/// Gate 1 row F4: one source, a 64 MiB seal, then the eviction of that
/// segment and an `Index`. Allocated bytes after the index are at most the
/// value before the seal plus one preallocation chunk (16 MiB) and two
/// filesystem blocks, and the directory holds the archive alone while
/// writing, after a crash and after a reopen. The crash is the fault hook's:
/// every call from it on fails, as after a kill. A real SIGKILL is the
/// crash probe's (Gate 1).
#[test]
fn a_64_mib_seal_evicted_gives_its_blocks_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f4.dendro");
    let only = vec!["f4.dendro".to_string()];
    let faults = Faults::new();
    let mut db = ArchiveMut::create_with_faults(&path, &faults).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row("s", 1, 64)]).unwrap();
    let block = db.space_stats().unwrap().block_size;
    let before = allocated(&path);
    assert_eq!(names(dir.path()), only);

    let big = vec![7u8; 64 << 20];
    db.insert_segment(id, "s", 1, &segment(1, 1), &big).unwrap();
    assert!(allocated(&path) >= 64 << 20, "the seal is on disk");
    assert_eq!(names(dir.path()), only);

    db.evict_before(id, 2).unwrap();
    // §4.3 writes an index once 4 MiB are punchable, and §10.3 punches
    // after it; `reclaim` writes one if that has not happened.
    db.reclaim().unwrap();
    let after = allocated(&path);
    let bound = before + (16 << 20) + 2 * block;
    assert!(
        after <= bound,
        "allocated {after} after the eviction's index, above {before} + 16 MiB + 2 blocks"
    );
    let st = db.space_stats().unwrap();
    assert!(st.punched_bytes >= 63 << 20, "{st:?}");
    assert_eq!(st.punches_refused, 0);
    assert_eq!(names(dir.path()), only);

    // A crash: nothing after it reaches the file, and nothing is left
    // beside it.
    faults.crash_in(1, None);
    let _ = db.insert_wal_rows(id, &[row("s", 3, 64)]);
    drop(db);
    assert_eq!(names(dir.path()), only);

    let db = ArchiveMut::open(&path).unwrap();
    assert_eq!(names(dir.path()), only);
    assert!(db.read_segment_meta(id, "s").unwrap().is_empty());
    drop(db);
    assert!(allocated(&path) <= bound, "a reopen and close stay bounded");
    assert_eq!(names(dir.path()), only);
    let r = Archive::open(&path).unwrap();
    assert!(r.verify(dendro::archive::Depth::Full).unwrap().is_sound());
}

/// §10.2, §10.3: tick records an index lists in `LiveRecords` wait for the
/// next index after their rows die, and that index's punch frees them. Here
/// eight 2 MiB ticks pass §4.3's 16 MiB bound, so an index lists them; the
/// seal that retires their rows makes 16 MiB punchable, which brings the
/// next index (§4.3's 4 MiB) and its punch, in the seal's own call.
#[test]
fn records_listed_by_an_index_are_punched_after_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    for ts in 1..=8i64 {
        db.insert_wal_rows(id, &[row("s", ts, 2 << 20)]).unwrap();
    }
    let st = db.space_stats().unwrap();
    assert!(st.wal_record_bytes >= 16 << 20, "{st:?}");
    let before = allocated(&path);
    db.insert_segment(id, "s", 1, &segment(1, 8), b"seg")
        .unwrap();
    let st = db.space_stats().unwrap();
    assert!(st.punched_bytes >= 15 << 20, "{st:?}");
    assert_eq!(st.wal_record_bytes, 0);
    assert!(
        st.awaiting_index_bytes + st.punchable_bytes < 1 << 20,
        "{st:?}"
    );
    assert!(
        allocated(&path) + (15 << 20) <= before,
        "{before} -> {}",
        allocated(&path)
    );
}

/// §10.4: a stream that never seals, beside one that seals every ten
/// ticks, would keep every tick record alive. The writer carries the live
/// rows forward once the records holding only live rows pass 8 MiB and 1.5
/// times what a carry of every live row writes. After every tick those
/// records are within that bound plus one tick commit, allocated bytes stay
/// under 40 MiB while about 200 MiB are written, and every row of both
/// streams still reads.
#[test]
fn a_stream_that_never_seals_does_not_keep_every_tick_alive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("carry.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    const ROW: usize = 64 << 10;
    const TICKS: i64 = 3200;
    /// What a `CarryRows` writes per row and per stream besides the rows'
    /// bytes (§3.2).
    const PER_ROW: u64 = 32;
    const PER_STREAM: u64 = 25;
    let mut peak = 0;
    for ts in 1..=TICKS {
        db.insert_wal_rows(id, &[row("never", ts, 16), row("sealed", ts, ROW)])
            .unwrap();
        if ts % 10 == 0 {
            // The segment's bytes are small: the test is about the tick
            // records, not the sealed data.
            db.insert_segment(id, "sealed", (ts / 10) as u64, &segment(ts - 9, ts), b"seg")
                .unwrap();
        }
        peak = peak.max(allocated(&path));
        // "never" holds every tick's row; "sealed" the rows since its
        // last seal.
        let sealed = (ts % 10) as u64;
        let carried = ts as u64 * (16 + PER_ROW)
            + sealed * (ROW as u64 + PER_ROW)
            + PER_STREAM * if sealed > 0 { 2 } else { 1 };
        let bound = (8u64 << 20).max(carried * 3 / 2) + (ROW as u64 + (4 << 10));
        let st = db.space_stats().unwrap();
        assert!(
            st.wal_record_bytes <= bound,
            "at tick {ts}, {} bytes of tick records for {carried} bytes to carry",
            st.wal_record_bytes
        );
    }
    let written = db.archive_bytes().unwrap();
    assert!(written > 200 << 20, "{written} bytes written");
    // Up to 8 MiB of tick records, up to 8 MiB of zeros the writer keeps
    // ahead of its log (§10.1), up to 4 MiB awaiting an index (§4.3), dead
    // runs under 1 MiB not yet punched (§10.3), and the blocks the small
    // live seal commits keep. The margin above that covers xfs's
    // speculative preallocation past the end of the file, which counts in
    // st_blocks until it is trimmed.
    assert!(
        peak < 48 << 20,
        "allocated peaked at {peak} while {written} bytes were written"
    );
    let never: Vec<i64> = db
        .live_wal(id, "never")
        .unwrap()
        .iter()
        .map(|r| r.ts)
        .collect();
    assert_eq!(never, (1..=TICKS).collect::<Vec<_>>());
    drop(db);
    let r = Archive::open(&path).unwrap();
    let rows = r.live_wal(id, "never").unwrap();
    assert_eq!(rows.len(), TICKS as usize);
    assert!(rows.iter().all(|w| w.row == vec![w.ts as u8; 16]));
    assert_eq!(r.read_segment_meta(id, "sealed").unwrap().len(), 320);
    assert!(r.verify(dendro::archive::Depth::Full).unwrap().is_sound());
}

/// The control for the carry: the same workload with both streams sealing
/// never carries, and is bounded by the seals alone.
#[test]
fn streams_that_all_seal_need_no_carry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sealed.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    for ts in 1..=600i64 {
        db.insert_wal_rows(id, &[row("a", ts, 16), row("b", ts, 64 << 10)])
            .unwrap();
        if ts % 10 == 0 {
            for s in ["a", "b"] {
                db.insert_segment(id, s, (ts / 10) as u64, &segment(ts - 9, ts), b"seg")
                    .unwrap();
            }
        }
    }
    let st = db.space_stats().unwrap();
    assert!(st.wal_record_bytes < 1 << 20, "{st:?}");
}

/// A hindsight-shaped buffer (FORMAT-v6.md §10.4): every stream writes a
/// row each tick and seals every 50 ticks, the streams' seals spread over
/// those 50 ticks, and retention keeps 200 ticks. Every row is sealed
/// within 50 ticks and the live bytes stay far below 64 MiB, yet without a
/// carry each tick record lives until the stream sealed longest ago seals
/// again, so the tick records hold about twice the live rows. With the
/// carry, they stay within 1.5x of what carrying those rows writes, plus
/// the one commit after which the test is checked.
#[test]
fn a_hindsight_buffer_carries_rows_from_mostly_dead_tick_records() {
    const STREAMS: i64 = 20;
    // Large enough that the tick records pass §10.4's 8 MiB floor.
    const ROW: usize = 16 << 10;
    const SEAL_EVERY: i64 = 50;
    const WINDOW: i64 = 200;
    const TICKS: i64 = 600;
    /// What a `CarryRows` writes per row besides its bytes (§3.2).
    const PER_ROW: u64 = 32;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hindsight.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    let name = |s: i64| format!("s{s:02}");
    // Each stream's oldest unsealed tick, and its next segment number.
    let mut unsealed: Vec<Option<i64>> = vec![None; STREAMS as usize];
    let mut seq = vec![0u64; STREAMS as usize];
    for ts in 1..=TICKS {
        let rows: Vec<WalRow> = (0..STREAMS).map(|s| row(&name(s), ts, ROW)).collect();
        db.insert_wal_rows(id, &rows).unwrap();
        for s in 0..STREAMS {
            unsealed[s as usize].get_or_insert(ts);
            // Stream s seals at ts = s * 50 / 20 + 1, then every 50.
            if (ts - 1 - s * SEAL_EVERY / STREAMS).rem_euclid(SEAL_EVERY) == 0 {
                let first = unsealed[s as usize].take().unwrap();
                seq[s as usize] += 1;
                db.insert_segment(id, &name(s), seq[s as usize], &segment(first, ts), b"seg")
                    .unwrap();
            }
        }
        if ts > WINDOW {
            db.evict_before(id, ts - WINDOW).unwrap();
        }
        if ts <= SEAL_EVERY {
            continue;
        }
        let live_rows: u64 = unsealed
            .iter()
            .flatten()
            .map(|&first| (ts - first + 1) as u64)
            .sum();
        let carried = live_rows * (ROW as u64 + PER_ROW);
        let st = db.space_stats().unwrap();
        let records = st.wal_record_bytes;
        // The rest of the live bytes: the header, the index, the segment
        // and eviction commits, and no carry whose rows have all died.
        let rest = st.live_bytes - records;
        assert!(
            rest < 256 << 10,
            "at tick {ts}, {rest} live bytes besides tick records"
        );
        // A tick record is a little over 20 rows of 16 KiB.
        let bound = (8u64 << 20).max(carried * 3 / 2) + (336 << 10);
        assert!(
            records <= bound,
            "at tick {ts}, {records} bytes of tick records hold {live_rows} live rows \
             ({carried} bytes to carry)"
        );
    }
    for s in 0..STREAMS {
        let want: Vec<i64> = unsealed[s as usize].map_or(vec![], |f| (f..=TICKS).collect());
        let got: Vec<i64> = db
            .live_wal(id, &name(s))
            .unwrap()
            .iter()
            .map(|r| r.ts)
            .collect();
        assert_eq!(got, want, "stream {s}");
    }
    drop(db);
    let r = Archive::open(&path).unwrap();
    for s in 0..STREAMS {
        let want: Vec<i64> = unsealed[s as usize].map_or(vec![], |f| (f..=TICKS).collect());
        let rows = r.live_wal(id, &name(s)).unwrap();
        assert_eq!(rows.iter().map(|w| w.ts).collect::<Vec<_>>(), want);
        assert!(rows.iter().all(|w| w.row == vec![w.ts as u8; ROW]));
    }
    assert!(r.verify(dendro::archive::Depth::Full).unwrap().is_sound());
}

/// §10.4 counts only the records that hold live rows and nothing else. A
/// record that also holds a segment stays live after its rows are carried,
/// so carrying its rows frees nothing. Each tick here is one transaction
/// with a 64 KiB row of `s`, which seals every 50 ticks, and a 512 KiB
/// segment of `t`, which retention keeps for 100 ticks. Every record holding
/// a live row of `s` also holds a live segment, so no carry is due and the
/// log is the tick commits plus a few indexes. Counting those records made
/// every tick carry `s`'s rows and wrote about 2.2 times as many bytes.
#[test]
fn rows_in_records_that_also_hold_a_segment_are_not_carried() {
    const ROW: usize = 64 << 10;
    const SEG: usize = 512 << 10;
    const SEAL_EVERY: i64 = 50;
    const WINDOW: i64 = 100;
    const TICKS: i64 = 400;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mixed.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    let blob = vec![7u8; SEG];
    let mut first_unsealed = 1;
    for ts in 1..=TICKS {
        db.transaction(|tx| {
            tx.insert_wal_rows(id, &[row("s", ts, ROW)])?;
            tx.insert_segment(id, "t", ts as u64, &segment(ts, ts), &blob)?;
            if ts % SEAL_EVERY == 0 {
                tx.insert_segment(
                    id,
                    "s",
                    (ts / SEAL_EVERY) as u64,
                    &segment(first_unsealed, ts),
                    b"seg",
                )?;
            }
            Ok(())
        })
        .unwrap();
        if ts % SEAL_EVERY == 0 {
            first_unsealed = ts + 1;
        }
        if ts > WINDOW {
            db.evict_before(id, ts - WINDOW).unwrap();
        }
    }
    let st = db.space_stats().unwrap();
    // The tick commits are 576 KiB each plus framing; 5% covers the
    // framing, the seals, the evictions and the indexes.
    let ticks = TICKS as u64 * (ROW + SEG) as u64;
    assert!(
        st.log_bytes < ticks + ticks / 20,
        "{} bytes appended for {ticks} bytes of tick commits: {st:?}",
        st.log_bytes
    );
    let live: Vec<i64> = db.live_wal(id, "s").unwrap().iter().map(|r| r.ts).collect();
    assert_eq!(live, (first_unsealed..=TICKS).collect::<Vec<_>>());
    drop(db);
    let r = Archive::open(&path).unwrap();
    let rows = r.live_wal(id, "s").unwrap();
    assert_eq!(rows.len(), (TICKS - first_unsealed + 1) as usize);
    assert!(rows.iter().all(|w| w.row == vec![w.ts as u8; ROW]));
    assert!(r.verify(dendro::archive::Depth::Full).unwrap().is_sound());
}

/// What a rebase test checks the archive against.
struct Expected {
    id: i64,
    live: Vec<i64>,
    segments: Vec<u64>,
    lineage: [u8; 16],
}

/// A finished archive with punched records: 40 ticks sealed every 5, the
/// first six segments evicted, ticks 41 and 42 live, every source complete.
/// The handle is returned open: dropping it rebases (§10.6).
fn open_fixture(path: &Path) -> (ArchiveMut, Expected) {
    let mut db = ArchiveMut::create(path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    for ts in 1..=40i64 {
        db.insert_wal_rows(id, &[row("s", ts, 8 << 10)]).unwrap();
        if ts % 5 == 0 {
            let seg = vec![ts as u8; 256 << 10];
            db.insert_segment(id, "s", (ts / 5) as u64, &segment(ts - 4, ts), &seg)
                .unwrap();
        }
    }
    db.evict_before(id, 31).unwrap();
    db.insert_wal_rows(id, &[row("s", 41, 100), row("s", 42, 100)])
        .unwrap();
    db.mark_complete(id).unwrap();
    db.reclaim().unwrap();
    let lineage = db.lineage_uuid();
    let e = Expected {
        id,
        live: vec![41, 42],
        segments: vec![7, 8],
        lineage,
    };
    (db, e)
}

/// [`open_fixture`], left with its holes: the handle is forgotten rather
/// than dropped, so it neither closes nor rebases, as after a kill. Its
/// descriptor and lock stay with the test process; the tests copy the file.
fn rebase_fixture(path: &Path) -> Expected {
    let (db, e) = open_fixture(path);
    let st = db.space_stats().unwrap();
    assert!(
        // The log's length: the rebase at close compares with it, not with
        // the zeros the writer keeps after the log (FORMAT-v6.md §10.1).
        st.punched_bytes * 4 >= st.log_bytes,
        "the fixture has holes: {st:?}"
    );
    std::mem::forget(db);
    e
}

/// Check the archive at `path` holds what `e` says, opened fresh.
fn check(path: &Path, e: &Expected) {
    let r = Archive::open(path).unwrap();
    let live: Vec<i64> = r
        .live_wal(e.id, "s")
        .unwrap()
        .iter()
        .map(|w| w.ts)
        .collect();
    assert_eq!(live, e.live);
    let segs: Vec<u64> = r
        .read_segment_meta(e.id, "s")
        .unwrap()
        .iter()
        .map(|(seq, _)| *seq)
        .collect();
    assert_eq!(segs, e.segments);
    for seq in &e.segments {
        let bytes = r.read_segment_bytes(e.id, "s", *seq).unwrap().unwrap();
        assert_eq!(bytes, vec![(*seq * 5) as u8; 256 << 10]);
    }
    assert_eq!(r.lineage_uuid(), e.lineage);
    assert!(r.verify(dendro::archive::Depth::Full).unwrap().is_sound());
}

/// §10.6: a rebase crashed at every write, sync, rename and directory sync
/// leaves `<path>` a valid archive with the same content and lineage: the
/// old file until the rename, the new one after. The next writer removes a
/// stale `<path>.dendro-rebase`. Once the crash point is past the rebase's
/// last call, the rebase finishes and the file is new.
#[test]
fn a_rebase_crashed_at_every_call_leaves_a_valid_archive() {
    let dir = tempfile::tempdir().unwrap();
    let template = dir.path().join("template.dendro");
    let e = rebase_fixture(&template);
    let old_uuid = Archive::open(&template).unwrap().file_uuid();
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("r.dendro");
    let mut finished = false;
    let mut renamed_at = None;
    for k in 1..200u64 {
        let _ = std::fs::remove_file(&path);
        std::fs::copy(&template, &path).unwrap();
        let faults = Faults::new();
        let mut db = ArchiveMut::open_with_faults(&path, &faults).unwrap();
        faults.crash_in(k, None);
        let result = db.rebase();
        let fired = faults.fired();
        drop(db);
        if !fired {
            result.unwrap();
            finished = true;
            check(&path, &e);
            assert_ne!(Archive::open(&path).unwrap().file_uuid(), old_uuid);
            break;
        }
        check(&path, &e);
        let replaced = Archive::open(&path).unwrap().file_uuid() != old_uuid;
        if replaced && renamed_at.is_none() {
            renamed_at = Some(k);
        }
        // The next writer's open removes what the killed rebase left
        // (§8.1), before its own close may rebase again.
        let next = ArchiveMut::open(&path).unwrap();
        let only = vec!["r.dendro".to_string()];
        assert_eq!(names(work.path()), only, "open after k={k}");
        drop(next);
        assert_eq!(names(work.path()), only, "close after k={k}");
        check(&path, &e);
    }
    assert!(finished, "the rebase never ran to the end");
    assert!(
        renamed_at.is_some(),
        "no crash point fell after the rename (the directory sync, the old file's \
         Superseded record)"
    );
}

/// A rebase whose call fails (not a crash) reports the error, leaves the
/// archive as it was with no temporary file, and the handle keeps writing.
#[test]
fn a_rebase_that_fails_leaves_the_handle_writing() {
    let dir = tempfile::tempdir().unwrap();
    let template = dir.path().join("template.dendro");
    let e = rebase_fixture(&template);
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("r.dendro");
    for k in 1..6u64 {
        let _ = std::fs::remove_file(&path);
        std::fs::copy(&template, &path).unwrap();
        let faults = Faults::new();
        let mut db = ArchiveMut::open_with_faults(&path, &faults).unwrap();
        faults.fail_in(k);
        assert!(db.rebase().is_err(), "k={k}");
        assert_eq!(names(work.path()), vec!["r.dendro".to_string()]);
        db.insert_wal_rows(e.id, &[row("s", 43, 10)]).unwrap();
        drop(db);
        let mut want = Expected {
            live: vec![41, 42, 43],
            ..clone(&e)
        };
        want.segments = e.segments.clone();
        check(&path, &want);
    }
}

fn clone(e: &Expected) -> Expected {
    Expected {
        id: e.id,
        live: e.live.clone(),
        segments: e.segments.clone(),
        lineage: e.lineage,
    }
}

/// §10.6 at close: a finished archive whose punched bytes are a quarter of
/// its size is rebased when the handle drops. The result is dense: its
/// apparent size is close to its allocated size.
#[test]
fn a_finished_archive_with_holes_is_rebased_at_close() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.dendro");
    let (db, e) = open_fixture(&path);
    let before = std::fs::metadata(&path).unwrap().len();
    drop(db);
    let after = std::fs::metadata(&path).unwrap().len();
    assert!(after * 2 < before, "{before} -> {after}");
    check(&path, &e);
    assert!(Archive::open(&path).unwrap().file_uuid() != [0; 16]);
    assert_eq!(names(dir.path()), vec!["c.dendro".to_string()]);
    assert!(allocated(&path) <= after + 2 * 4096 + (1 << 20));
}

/// Expect `Ok(bytes)` equal to `want`, or `Evicted`; anything else fails.
fn view_answer_or_evicted(got: dendro::Result<Option<Vec<u8>>>, want: &[u8]) -> bool {
    match got {
        Ok(Some(b)) => {
            assert_eq!(b, want, "a read returned bytes that are not its view's");
            false
        }
        Ok(None) => panic!("the view holds the segment"),
        Err(Error::Evicted { .. }) => true,
        Err(e) => panic!("a read across a punch must be its view's answer or Evicted: {e}"),
    }
}

/// §12.1, §12.3: a reader holding a view inside `read_snapshot` while the
/// writer evicts and punches, then rebases, gets its view's bytes or
/// `Evicted` for every segment, never `Corrupt` and never other bytes.
/// Afterwards it follows the rebase to the new file.
#[test]
fn a_reader_holding_a_view_across_punches_and_a_rebase_gets_its_answer_or_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    let seg = |seq: u64| vec![seq as u8; 256 << 10];
    for seq in 1..=8u64 {
        let ts = seq as i64;
        db.insert_wal_rows(id, &[row("s", ts, 8)]).unwrap();
        db.insert_segment(id, "s", seq, &segment(ts, ts), &seg(seq))
            .unwrap();
    }
    let reader = Archive::open(&path).unwrap();
    let mut evicted = 0;
    reader
        .read_snapshot(|r| {
            assert_eq!(r.read_segment_meta(id, "s")?.len(), 8);
            db.evict_before(id, 5).unwrap();
            db.reclaim().unwrap();
            for seq in 1..=8 {
                if view_answer_or_evicted(r.read_segment_bytes(id, "s", seq), &seg(seq)) {
                    evicted += 1;
                }
            }
            db.insert_wal_rows(id, &[row("s", 9, 8)]).unwrap();
            db.rebase().unwrap();
            for seq in 1..=8 {
                view_answer_or_evicted(r.read_segment_bytes(id, "s", seq), &seg(seq));
            }
            assert_eq!(r.read_segment_meta(id, "s")?.len(), 8, "the view is fixed");
            Ok(())
        })
        .unwrap();
    assert!(
        evicted >= 4,
        "the punched segments read as Evicted: {evicted}"
    );
    // Outside the snapshot the reader refreshes, meets `Superseded` and
    // reopens the path.
    let segs: Vec<u64> = reader
        .read_segment_meta(id, "s")
        .unwrap()
        .iter()
        .map(|(s, _)| *s)
        .collect();
    assert_eq!(segs, vec![5, 6, 7, 8]);
    assert_eq!(reader.file_uuid(), db.file_uuid());
    for seq in 5..=8 {
        assert_eq!(
            reader.read_segment_bytes(id, "s", seq).unwrap().unwrap(),
            seg(seq)
        );
    }
    let live: Vec<i64> = reader
        .live_wal(id, "s")
        .unwrap()
        .iter()
        .map(|w| w.ts)
        .collect();
    assert_eq!(live, vec![9]);
}

/// `verify` on a reader whose view the writer punched under (FORMAT-v6.md
/// §12.3): `Evicted` inside `read_snapshot`, whose view cannot move, and no
/// problem outside it, where the reader refreshes past the punch.
#[test]
fn verify_on_a_view_punched_under_is_evicted_not_damaged() {
    use dendro::archive::Depth;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    for seq in 1..=8u64 {
        let ts = seq as i64;
        db.insert_wal_rows(id, &[row("s", ts, 8)]).unwrap();
        db.insert_segment(id, "s", seq, &segment(ts, ts), &vec![seq as u8; 256 << 10])
            .unwrap();
    }
    let reader = Archive::open(&path).unwrap();
    for depth in [Depth::Quick, Depth::Full] {
        assert!(reader.verify(depth).unwrap().problems.is_empty());
    }
    reader
        .read_snapshot(|r| {
            db.evict_before(id, 5).unwrap();
            assert!(db.reclaim().unwrap() > 0, "the eviction punched nothing");
            for depth in [Depth::Quick, Depth::Full] {
                match r.verify(depth) {
                    Err(Error::Evicted { .. }) => {}
                    other => panic!("verify({depth:?}) under a punch: {other:?}"),
                }
            }
            Ok(())
        })
        .unwrap();
    for depth in [Depth::Quick, Depth::Full] {
        let report = reader.verify(depth).unwrap();
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        assert_eq!(report.segments, 4);
    }
}

fn shipped(frames: &[Frame]) -> Vec<i64> {
    frames
        .iter()
        .flat_map(|f| match f {
            Frame::Rows { rows, .. } => rows.iter().map(|r| r.ts).collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// §12.1, §13: a publisher reading while the writer punches and then
/// rebases ships only commits whose sync returned success. A commit whose
/// sync and truncate both failed stays in the old file, visible to the
/// reader, until the rebase's `Superseded` append removes it; it is never
/// framed, before the rebase or after the publisher follows it.
#[test]
fn a_publisher_across_punches_and_a_rebase_ships_only_synced_commits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.dendro");
    let faults = Faults::new();
    let mut db = ArchiveMut::create_with_faults(&path, &faults).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    let reader = Archive::open(&path).unwrap();
    let (mut publisher, opening) = ArchivePublisher::catching_up(&reader, 0).unwrap();
    let mut sent = shipped(&opening);
    for ts in 1..=4i64 {
        db.insert_wal_rows(id, &[row("s", ts, 64 << 10)]).unwrap();
    }
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    // Seal ticks 1 to 4 into a large segment and evict it: the tick
    // records and the segment's record are punched.
    db.insert_segment(id, "s", 1, &segment(1, 4), &vec![1u8; 2 << 20])
        .unwrap();
    db.evict_before(id, 5).unwrap();
    db.reclaim().unwrap();
    assert!(db.space_stats().unwrap().punched_bytes > 2 << 20);
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    db.insert_wal_rows(id, &[row("s", 5, 64)]).unwrap();
    // A commit whose write landed and whose sync and truncate failed.
    faults.fail_from_in(2);
    assert!(db.insert_wal_rows(id, &[row("s", 6, 64)]).is_err());
    faults.clear();
    let mine: Vec<i64> = db.live_wal(id, "s").unwrap().iter().map(|w| w.ts).collect();
    assert_eq!(mine, vec![5], "the writer took only the synced commit");
    let seen: Vec<i64> = reader
        .live_wal(id, "s")
        .unwrap()
        .iter()
        .map(|w| w.ts)
        .collect();
    assert_eq!(seen, vec![5, 6], "a reader sees the failed commit");
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    db.rebase().unwrap();
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    db.insert_wal_rows(id, &[row("s", 7, 64)]).unwrap();
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    assert_eq!(sent, vec![1, 2, 3, 4, 5, 7]);
    assert_eq!(reader.file_uuid(), db.file_uuid(), "the reader followed");
}

/// §12.5: `verify(Full)`, which steps over punched ranges, still reports a
/// damaged record between two whole ones: a range that does not frame and
/// holds no punched block. Here the damaged record is a dead `AddSource`
/// before the newest index, which no open reads, so `Depth::Quick` passes.
#[test]
fn verify_full_reports_a_damaged_dead_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("d.dendro");
    {
        let mut db = ArchiveMut::create(&path).unwrap();
        let id = db.insert_source(&meta()).unwrap();
        db.insert_wal_rows(id, &[row("s", 1, 64)]).unwrap();
    }
    let mut bytes = std::fs::read(&path).unwrap();
    let sync = 0x5244_4e44u32.to_le_bytes();
    let records: Vec<usize> = (8..bytes.len() - 4)
        .step_by(8)
        .filter(|&i| bytes[i..i + 4] == sync)
        .collect();
    // The header, create's index, then the `AddSource` commit.
    let add_source = records[2];
    bytes[add_source + 44] ^= 0xff;
    std::fs::write(&path, &bytes).unwrap();
    let r = Archive::open(&path).unwrap();
    assert!(r.verify(dendro::archive::Depth::Quick).unwrap().is_sound());
    let report = r.verify(dendro::archive::Depth::Full).unwrap();
    assert!(!report.is_sound(), "{report:?}");
}

/// §12.5: a range that does not frame passes `verify(Full)` only when every
/// whole block in it is a hole or zeros. Here a dead 8 MiB segment record,
/// left unpunched by a writer killed before its punch, has its sync word
/// and one 4096-byte page zeroed: one zero page does not make the rest of
/// its blocks punched.
#[test]
fn verify_full_reports_a_damaged_record_holding_one_zero_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("z.dendro");
    let faults = Faults::new();
    let mut db = ArchiveMut::create_with_faults(&path, &faults).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row("s", 1, 64)]).unwrap();
    db.insert_segment(id, "s", 1, &segment(1, 1), &vec![3u8; 8 << 20])
        .unwrap();
    // As in the test below: the index lands, and the writer dies at its
    // sync, before the punch.
    faults.crash_in(5, None);
    let _ = db.evict_before(id, 2);
    assert!(faults.fired());
    drop(db);
    let mut bytes = std::fs::read(&path).unwrap();
    let page = (0..bytes.len() / 4096)
        .map(|p| p * 4096)
        .find(|&at| bytes[at..at + 4096].iter().all(|&b| b == 3))
        .expect("a page of the segment");
    let sync = 0x5244_4e44u32.to_le_bytes();
    let record = (8..page)
        .step_by(8)
        .rev()
        .find(|&i| bytes[i..i + 4] == sync)
        .unwrap();
    bytes[record] ^= 0xff;
    bytes[page + 4096..page + 8192].fill(0);
    std::fs::write(&path, &bytes).unwrap();
    let r = Archive::open(&path).unwrap();
    assert!(r.verify(dendro::archive::Depth::Quick).unwrap().is_sound());
    let report = r.verify(dendro::archive::Depth::Full).unwrap();
    assert!(!report.is_sound(), "{report:?}");
}

/// §8.1: a writer killed after an index made records dead and before it
/// punched them leaves them allocated; the next writer's open punches them.
#[test]
fn the_next_writer_punches_what_a_killed_writer_left_dead() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("k.dendro");
    let faults = Faults::new();
    let mut db = ArchiveMut::create_with_faults(&path, &faults).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row("s", 1, 64)]).unwrap();
    db.insert_segment(id, "s", 1, &segment(1, 1), &vec![3u8; 8 << 20])
        .unwrap();
    // The eviction's write (1) and sync (2) succeed, then its sync
    // marker's write (3, FORMAT-v6.md §2.4); the index §4.3 then writes
    // (4) lands, and the process dies at its sync (5), before the punch
    // that follows it.
    faults.crash_in(5, None);
    let _ = db.evict_before(id, 2);
    assert!(faults.fired());
    drop(db);
    let before = allocated(&path);
    let db = ArchiveMut::open(&path).unwrap();
    let st = db.space_stats().unwrap();
    assert!(st.punched_bytes >= 7 << 20, "{st:?}");
    assert!(
        allocated(&path) + (7 << 20) <= before,
        "{before} -> {}",
        allocated(&path)
    );
    assert!(db.read_segment_meta(id, "s").unwrap().is_empty());
}

/// §8.1: a writer that opens a file a killed writer preallocated releases
/// the blocks past the end of file, so killed sessions do not each leave a
/// 16 MiB chunk allocated. The file has a 32 MiB hole first, so its
/// allocated size stays far below its length whatever is preallocated.
#[test]
fn killed_writers_do_not_accumulate_preallocation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.dendro");
    let id = {
        let mut db = ArchiveMut::create(&path).unwrap();
        let id = db.insert_source(&meta()).unwrap();
        db.insert_wal_rows(id, &[row("t", 1, 8)]).unwrap();
        db.insert_segment(id, "t", 1, &segment(1, 1), &vec![9u8; 32 << 20])
            .unwrap();
        db.evict_before(id, 2).unwrap();
        db.reclaim().unwrap();
        assert!(db.space_stats().unwrap().punched_bytes >= 31 << 20);
        id
    };
    let mut sizes = Vec::new();
    for ts in 1..=5 {
        let faults = Faults::new();
        let mut db = ArchiveMut::open_with_faults(&path, &faults).unwrap();
        db.insert_wal_rows(id, &[row("s", ts, 64)]).unwrap();
        // The next call dies, so the drop writes nothing and the
        // preallocation stays as a kill leaves it.
        faults.crash_in(1, None);
        let _ = db.insert_wal_rows(id, &[row("s", ts + 100, 64)]);
        assert!(faults.fired());
        drop(db);
        sizes.push(allocated(&path));
    }
    assert!(
        sizes.iter().all(|&s| s <= sizes[0] + (1 << 20)),
        "allocated after each killed session: {sizes:?}"
    );
}

/// §10.6: a rebase through a symlink replaces the archive the link names
/// and leaves the link in place; a file with a second hard link is not
/// rebased.
#[cfg(unix)]
#[test]
fn a_rebase_replaces_the_target_of_a_symlink_and_refuses_a_hard_link() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.dendro");
    let link = dir.path().join("link.dendro");
    let (db, e) = open_fixture(&real);
    drop(db);
    std::os::unix::fs::symlink(&real, &link).unwrap();
    {
        let mut db = ArchiveMut::open(&link).unwrap();
        db.rebase().unwrap();
        assert_eq!(db.space_stats().unwrap().rebases, 1);
    }
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    check(&real, &e);
    check(&link, &e);
    drop(ArchiveMut::open(&real).unwrap());

    let other = dir.path().join("other.dendro");
    std::fs::hard_link(&real, &other).unwrap();
    let mut db = ArchiveMut::open(&real).unwrap();
    let before = db.file_uuid();
    match db.rebase() {
        Err(Error::Message(m)) => assert!(m.contains("hard links"), "{m}"),
        other => panic!("rebase of a hard-linked file: {other:?}"),
    }
    assert_eq!(db.file_uuid(), before);
}

/// §12.1: a reader that reaches `Superseded` takes the file at the path only
/// when it is of the same lineage. An archive created at the path after the
/// rebased one was renamed away leaves the reader on the old file.
#[test]
fn a_reader_does_not_follow_a_rebase_to_another_archive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row("s", 1, 8)]).unwrap();
    let lineage = db.lineage_uuid();
    let reader = Archive::open(&path).unwrap();
    db.rebase().unwrap();
    drop(db);
    std::fs::rename(&path, dir.path().join("rotated.dendro")).unwrap();
    let mut other = ArchiveMut::create(&path).unwrap();
    let other_id = other.insert_source(&meta()).unwrap();
    other.insert_wal_rows(other_id, &[row("t", 7, 8)]).unwrap();
    drop(other);
    reader.refresh().unwrap();
    assert_eq!(reader.lineage_uuid(), lineage);
    let live: Vec<i64> = reader
        .live_wal(id, "s")
        .unwrap()
        .iter()
        .map(|w| w.ts)
        .collect();
    assert_eq!(live, vec![1]);
}

/// §10.6: a rebase refuses a path that no longer names the file the handle
/// writes. Here the symlink the writer opened is pointed at another
/// archive; the rebase fails and both archives are left as they were.
#[cfg(unix)]
#[test]
fn a_rebase_refuses_a_symlink_retargeted_to_another_archive() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.dendro");
    let b = dir.path().join("b.dendro");
    let link = dir.path().join("current.dendro");
    let (db, e) = open_fixture(&a);
    drop(db);
    let b_lineage = {
        let mut db = ArchiveMut::create(&b).unwrap();
        db.insert_source(&meta()).unwrap();
        db.lineage_uuid()
    };
    std::os::unix::fs::symlink(&a, &link).unwrap();
    let mut db = ArchiveMut::open(&link).unwrap();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&b, &link).unwrap();
    match db.rebase() {
        Err(Error::Message(m)) => assert!(m.contains("no longer names"), "{m}"),
        other => panic!("rebase through a retargeted link: {other:?}"),
    }
    drop(db);
    assert_eq!(Archive::open(&b).unwrap().lineage_uuid(), b_lineage);
    check(&a, &e);
    drop(ArchiveMut::open(&a).unwrap());
}

/// §8.1: a writer opened through a symlink removes a stale rebase file named
/// after the archive the link resolves to, where a rebase creates it.
#[cfg(unix)]
#[test]
fn a_writer_opened_through_a_symlink_removes_a_stale_rebase_file() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.dendro");
    let link = dir.path().join("link.dendro");
    drop(ArchiveMut::create(&real).unwrap());
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let stale = dir.path().join("real.dendro.dendro-rebase");
    std::fs::write(&stale, b"left by a killed rebase").unwrap();
    let db = ArchiveMut::open(&link).unwrap();
    assert!(!stale.exists());
    drop(db);
}

/// §12.1: a reader that reaches `Superseded` and finds at the path a file of
/// its lineage whose log does not open gets the error, and takes the file
/// once it opens. Here the path first holds only the new file's magic and
/// header record.
#[test]
fn a_reader_reports_a_successor_that_does_not_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("h.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row("s", 1, 8)]).unwrap();
    let reader = Archive::open(&path).unwrap();
    db.rebase().unwrap();
    drop(db);
    let whole = std::fs::read(&path).unwrap();
    // The magic and the header record: everything before the second
    // record's sync word.
    let sync = 0x5244_4e44u32.to_le_bytes();
    let second = (16..whole.len() - 4)
        .step_by(8)
        .find(|&i| whole[i..i + 4] == sync)
        .unwrap();
    let cut = dir.path().join("cut");
    std::fs::write(&cut, &whole[..second]).unwrap();
    std::fs::rename(&cut, &path).unwrap();
    assert!(reader.refresh().is_err(), "a successor that does not open");
    let full = dir.path().join("full");
    std::fs::write(&full, &whole).unwrap();
    std::fs::rename(&full, &path).unwrap();
    reader.refresh().unwrap();
    let live: Vec<i64> = reader
        .live_wal(id, "s")
        .unwrap()
        .iter()
        .map(|w| w.ts)
        .collect();
    assert_eq!(live, vec![1]);
}

/// A writer with one source, rows 1 to 4 punched under an evicted segment,
/// and row 5 live; a reader and a publisher on it that have shipped
/// everything so far.
struct Following {
    db: ArchiveMut,
    faults: Faults,
    id: i64,
    reader: Archive,
    /// A reader no publisher reads through, so it moves only by `refresh`.
    plain: Archive,
    publisher: ArchivePublisher,
    sent: Vec<i64>,
}

fn following(path: &Path) -> Following {
    let faults = Faults::new();
    let mut db = ArchiveMut::create_with_faults(path, &faults).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    let plain = Archive::open(path).unwrap();
    let reader = Archive::open(path).unwrap();
    let (mut publisher, opening) = ArchivePublisher::catching_up(&reader, 0).unwrap();
    let mut sent = shipped(&opening);
    for ts in 1..=4i64 {
        db.insert_wal_rows(id, &[row("s", ts, 64 << 10)]).unwrap();
    }
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    db.insert_segment(id, "s", 1, &segment(1, 4), &vec![1u8; 2 << 20])
        .unwrap();
    db.evict_before(id, 5).unwrap();
    db.insert_wal_rows(id, &[row("s", 5, 64)]).unwrap();
    db.reclaim().unwrap();
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    assert_eq!(sent, vec![1, 2, 3, 4, 5]);
    Following {
        db,
        faults,
        id,
        reader,
        plain,
        publisher,
        sent,
    }
}

/// The reader's live rows, after the publisher ships what is next. The
/// plain reader, read first and through `refresh` alone, must hold the
/// same rows and file.
fn caught_up(f: &mut Following) -> Vec<i64> {
    let rows = |r: &Archive| -> Vec<i64> {
        r.live_wal(f.id, "s")
            .unwrap()
            .iter()
            .map(|w| w.ts)
            .collect()
    };
    let plain = rows(&f.plain);
    f.sent
        .extend(shipped(&f.publisher.next(&f.reader).unwrap()));
    let seen = rows(&f.reader);
    assert_eq!(plain, seen, "the plain reader's rows");
    assert_eq!(
        f.plain.file_uuid(),
        f.reader.file_uuid(),
        "the plain reader's file"
    );
    seen
}

/// §10.6, §12.1: a rebase whose call fails after its rename (the directory
/// sync, or the old file's `Superseded` append) leaves the writer in the
/// new file and the old file without `Superseded`. A reader and a
/// publisher still on the old file follow the path to the new file, see
/// the commits made after the rebase, and ship each row once.
#[test]
fn readers_follow_a_rebase_whose_superseded_record_failed() {
    let mut dir_sync_failed = 0;
    let mut after_rename = 0;
    for k in 1..200u64 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.dendro");
        let mut f = following(&path);
        let old_uuid = f.db.file_uuid();
        f.faults.fail_in(k);
        let result = f.db.rebase();
        if !f.faults.fired() {
            result.unwrap();
            break;
        }
        f.faults.clear();
        if f.db.file_uuid() == old_uuid {
            assert!(result.is_err(), "k={k}");
            continue;
        }
        after_rename += 1;
        assert_ne!(
            Archive::open(&path).unwrap().file_uuid(),
            old_uuid,
            "k={k}: the path holds the new file"
        );
        if result.is_err() {
            // The directory sync failed: the next append syncs the
            // directory again (its third call, after the write and the
            // sync), and fails while that fails.
            dir_sync_failed += 1;
            for _ in 0..2 {
                f.faults.fail_in(3);
                assert!(
                    f.db.insert_wal_rows(f.id, &[row("s", 99, 64)]).is_err(),
                    "k={k}"
                );
            }
            f.faults.clear();
        }
        f.db.insert_wal_rows(f.id, &[row("s", 6, 64)]).unwrap();
        assert_eq!(caught_up(&mut f), vec![5, 6], "k={k}");
        assert_eq!(f.sent, vec![1, 2, 3, 4, 5, 6], "k={k}");
        assert_eq!(f.reader.file_uuid(), f.db.file_uuid(), "k={k}");
        f.db.insert_wal_rows(f.id, &[row("s", 7, 64)]).unwrap();
        assert_eq!(caught_up(&mut f), vec![5, 6, 7], "k={k}");
        assert_eq!(f.sent, vec![1, 2, 3, 4, 5, 6, 7], "k={k}");
    }
    // The directory sync, and the `Superseded` write and its sync.
    assert!(
        after_rename >= 3,
        "{after_rename} failures fell after the rename"
    );
    assert_eq!(dir_sync_failed, 1);
}

/// §10.6, §12.1: a writer killed after the rename and before the old
/// file's `Superseded` record. The next writer opens the new file; a reader
/// and a publisher still on the old file follow the path to it.
#[test]
fn readers_follow_a_rebase_killed_before_its_superseded_record() {
    let mut after_rename = 0;
    for k in 1..200u64 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.dendro");
        let mut f = following(&path);
        let old_uuid = f.db.file_uuid();
        f.faults.crash_in(k, None);
        let result = f.db.rebase();
        if !f.faults.fired() {
            result.unwrap();
            break;
        }
        if Archive::open(&path).unwrap().file_uuid() == old_uuid {
            continue;
        }
        after_rename += 1;
        // The killed writer's descriptors and locks go with it.
        let Following {
            db,
            id,
            reader,
            plain,
            publisher,
            sent,
            ..
        } = f;
        drop(db);
        let mut next = ArchiveMut::open(&path).unwrap();
        next.insert_wal_rows(id, &[row("s", 6, 64)]).unwrap();
        let mut f = Following {
            db: next,
            faults: Faults::new(),
            id,
            reader,
            plain,
            publisher,
            sent,
        };
        assert_eq!(caught_up(&mut f), vec![5, 6], "k={k}");
        assert_eq!(f.reader.file_uuid(), f.db.file_uuid(), "k={k}");
        assert_eq!(f.sent, vec![1, 2, 3, 4, 5, 6], "k={k}");
    }
    assert!(
        after_rename >= 2,
        "{after_rename} crashes fell after the rename"
    );
}

/// §10.6: a rebase at close that passes its deadline is abandoned. The
/// archive is the old file with its content, no temporary file remains,
/// and the next close with the default limits rebases it, which shows the
/// rebase was due.
#[test]
fn a_rebase_at_close_past_its_deadline_leaves_the_archive_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("d.dendro");
    let (mut db, e) = open_fixture(&path);
    let old = db.file_uuid();
    db.set_rebase_at_close_limits(std::time::Duration::ZERO, u64::MAX);
    drop(db);
    assert_eq!(Archive::open(&path).unwrap().file_uuid(), old);
    assert_eq!(names(dir.path()), vec!["d.dendro".to_string()]);
    check(&path, &e);
    drop(ArchiveMut::open(&path).unwrap());
    assert_ne!(Archive::open(&path).unwrap().file_uuid(), old);
    check(&path, &e);
}

/// §10.6: an archive with more live bytes than the rebase at close copies
/// is not rebased at close, at this close or the next, and no temporary
/// file is made. An archive with exactly the limit is rebased.
#[test]
fn an_archive_larger_than_the_rebase_at_close_limit_is_not_rebased_at_close() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("l.dendro");
    let (mut db, e) = open_fixture(&path);
    let old = db.file_uuid();
    let live = db.space_stats().unwrap().live_bytes;
    db.set_rebase_at_close_limits(std::time::Duration::from_secs(5), live - 1);
    drop(db);
    for _ in 0..2 {
        assert_eq!(Archive::open(&path).unwrap().file_uuid(), old);
        assert_eq!(names(dir.path()), vec!["l.dendro".to_string()]);
        let mut db = ArchiveMut::open(&path).unwrap();
        db.set_rebase_at_close_limits(std::time::Duration::from_secs(5), live - 1);
        drop(db);
    }
    assert_eq!(Archive::open(&path).unwrap().file_uuid(), old);
    check(&path, &e);
    // The limit compares `live_bytes`: at exactly that limit, the close
    // rebases.
    let mut db = ArchiveMut::open(&path).unwrap();
    let live = db.space_stats().unwrap().live_bytes;
    db.set_rebase_at_close_limits(std::time::Duration::from_secs(5), live);
    drop(db);
    assert_ne!(Archive::open(&path).unwrap().file_uuid(), old);
    check(&path, &e);
}

/// §10.1: a failed append's cleanup zeros the bytes after the log in place
/// and keeps the length, so the preallocated chunk stays, and the next
/// append commits inside it.
#[test]
fn an_append_after_a_failed_one_commits_inside_the_kept_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.dendro");
    let faults = Faults::new();
    let mut db = ArchiveMut::create_with_faults(&path, &faults).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row("s", 1, 64)]).unwrap();
    assert!(allocated(&path) >= 8 << 20, "a chunk is preallocated");
    let before = std::fs::metadata(&path).unwrap().len();
    // The write lands, its sync fails, and the cleanup after it runs.
    faults.fail_in(2);
    assert!(db.insert_wal_rows(id, &[row("s", 2, 64)]).is_err());
    let size = std::fs::metadata(&path).unwrap().len();
    assert_eq!(size, before, "the cleanup kept the length");
    assert!(allocated(&path) >= 8 << 20, "the cleanup kept the chunk");
    db.insert_wal_rows(id, &[row("s", 3, 64)]).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
    assert!(
        allocated(&path) >= 8 << 20,
        "allocated {} for a file of {size} bytes",
        allocated(&path)
    );
}

/// §12.1: an older copy of the reader's own file renamed over the path has
/// the same `file_uuid` and no `rebased_from`, so it is not a successor. A
/// reader and a publisher stay on their file rather than move back to the
/// copy, so neither loses a row it already returned nor ships the copy's rows.
/// Once a writer rebases the copy, its generation is one more than the
/// reader's and the reader follows it: the limit §12.1 states.
#[test]
fn readers_do_not_follow_an_older_copy_restored_over_the_path() {
    restored_copy(false);
}

/// The same after a rebase whose `Superseded` record is in the reader's
/// file: the restored copy has generation 0, no larger than the reader's.
/// A reader opened after the rebase holds generation 1, and stays on its
/// file when the copy (generation 0) is restored and when it is rebased
/// (generation 1, with a later wall clock).
#[test]
fn readers_do_not_follow_an_older_copy_restored_after_a_rebase() {
    restored_copy(true);
}

fn restored_copy(rebase_first: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let copy = dir.path().join("copy.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row("s", 1, 64), row("s", 2, 64)])
        .unwrap();
    std::fs::copy(&path, &copy).unwrap();
    db.insert_wal_rows(id, &[row("s", 3, 64), row("s", 4, 64)])
        .unwrap();
    let reader = Archive::open(&path).unwrap();
    let plain = Archive::open(&path).unwrap();
    let (mut publisher, opening) = ArchivePublisher::catching_up(&reader, 0).unwrap();
    let mut sent = shipped(&opening);
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    assert_eq!(sent, vec![1, 2, 3, 4]);
    let held = reader.file_uuid();
    let late = if rebase_first {
        db.rebase().unwrap();
        let late = Archive::open(&path).unwrap();
        let uuid = late.file_uuid();
        Some((late, uuid))
    } else {
        None
    };
    drop(db);
    std::fs::rename(&copy, &path).unwrap();
    let mut db = ArchiveMut::open(&path).unwrap();
    db.insert_wal_rows(id, &[row("s", 3, 64), row("s", 6, 64)])
        .unwrap();
    let rows =
        |r: &Archive| -> Vec<i64> { r.live_wal(id, "s").unwrap().iter().map(|w| w.ts).collect() };
    if let Some((late, uuid)) = &late {
        assert_eq!(rows(late), vec![1, 2, 3, 4]);
        assert_eq!(late.file_uuid(), *uuid);
    }
    assert_eq!(rows(&plain), vec![1, 2, 3, 4]);
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    assert_eq!(sent, vec![1, 2, 3, 4]);
    assert_eq!(rows(&reader), vec![1, 2, 3, 4]);
    assert_eq!(reader.file_uuid(), held);
    assert_eq!(plain.file_uuid(), held);
    // A writer rebases the restored copy: the new file has the copy's
    // generation plus one, and a later wall clock than any file before it.
    // `reader` and `plain` hold the file the copy was taken from, at the
    // copy's generation, so they follow the copy's rebase into the copy's
    // history (the limit in §12.1). `late`, opened after the rebase, holds
    // the copy's generation plus one too, and stays on its file.
    std::thread::sleep(std::time::Duration::from_millis(5));
    db.rebase().unwrap();
    let rebased = db.file_uuid();
    assert_eq!(rows(&plain), vec![1, 2, 3, 6]);
    assert_eq!(plain.file_uuid(), rebased);
    assert_eq!(rows(&reader), vec![1, 2, 3, 6]);
    assert_eq!(reader.file_uuid(), rebased);
    if let Some((late, late_uuid)) = late {
        assert_eq!(rows(&late), vec![1, 2, 3, 4]);
        assert_eq!(late.file_uuid(), late_uuid);
    }
}

/// §12.1: `cp backup.dendro a.dendro` onto an existing path truncates and
/// rewrites the file a reader holds, so the path still names that file
/// and no successor check runs. A copy whose `file_uuid` or `generation`
/// differs from the held file's is another file: the reader's refresh, its
/// reads and a publisher on it return `Evicted` rather than read the
/// copy's log, and an open of the path reads the copy.
#[test]
fn a_reader_is_evicted_when_another_file_is_copied_into_its_file() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let copy = dir.path().join("copy.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row("s", 1, 64), row("s", 2, 64)])
        .unwrap();
    std::fs::copy(&path, &copy).unwrap();
    db.insert_wal_rows(id, &[row("s", 3, 64), row("s", 4, 64)])
        .unwrap();
    db.rebase().unwrap();
    drop(db);
    let rows =
        |r: &Archive| -> Vec<i64> { r.live_wal(id, "s").unwrap().iter().map(|w| w.ts).collect() };
    let reader = Archive::open(&path).unwrap();
    let (mut publisher, opening) = ArchivePublisher::catching_up(&reader, 0).unwrap();
    let mut sent = shipped(&opening);
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    assert_eq!(sent, vec![1, 2, 3, 4]);
    assert_eq!(rows(&reader), vec![1, 2, 3, 4]);
    // A reader with no synced view yet: its first publisher builds one.
    let unpublished = Archive::open(&path).unwrap();
    // A reader whose `serialize` retries an `Evicted` read after opening
    // its file again.
    let serializing = Archive::open(&path).unwrap();
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        let ino = || std::fs::metadata(&path).unwrap().ino();
        (ino(), ino)
    };
    let backup = std::fs::read(&copy).unwrap();
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    f.write_all(&backup).unwrap();
    drop(f);
    #[cfg(unix)]
    assert_eq!((ino.1)(), ino.0, "the copy went into the same file");
    let evicted = |r: dendro::Result<()>| matches!(r, Err(Error::Evicted { .. }));
    match reader.refresh() {
        Err(e @ Error::Evicted { .. }) => assert!(e.is_retryable()),
        other => panic!("the refresh must return Evicted: {other:?}"),
    }
    assert!(evicted(reader.live_wal(id, "s").map(|_| ())));
    assert!(evicted(publisher.next(&reader).map(|_| ())));
    assert!(evicted(
        ArchivePublisher::catching_up(&unpublished, 0).map(|_| ())
    ));
    assert!(evicted(serializing.serialize().map(|_| ())));
    assert_eq!(rows(&Archive::open(&path).unwrap()), vec![1, 2]);
}

/// FORMAT-v6.md §7, §10.6: in a directory this process may not read, a
/// directory sync cannot open the directory. The rebase, the appends after
/// it and the next writer's open still succeed. Skipped as root, which
/// reads any directory.
#[cfg(unix)]
#[test]
fn a_rebase_in_a_directory_without_read_permission_keeps_the_archive_writable() {
    use std::os::unix::fs::PermissionsExt;
    let outer = tempfile::tempdir().unwrap();
    let dir = outer.path().join("d");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("a.dendro");
    let (db, e) = open_fixture(&path);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o311)).unwrap();
    if std::fs::read_dir(&dir).is_ok() {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let mut db = db;
    let old = db.file_uuid();
    let result = db.rebase();
    let after = db.insert_wal_rows(e.id, &[row("s", 43, 10)]);
    drop(db);
    let reopened =
        ArchiveMut::open(&path).map(|mut db| db.insert_wal_rows(e.id, &[row("s", 44, 10)]));
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    result.unwrap();
    after.unwrap();
    reopened.unwrap().unwrap();
    assert_ne!(Archive::open(&path).unwrap().file_uuid(), old);
    let want = Expected {
        live: vec![41, 42, 43, 44],
        ..clone(&e)
    };
    check(&path, &want);
}

/// §12.1: a reader and a publisher that miss several rebases in a row,
/// each with its `Superseded` record, move to the writer's file at their
/// next read and ship each row once.
#[test]
fn readers_follow_a_chain_of_rebases_they_missed() {
    for n in 1..=4i64 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.dendro");
        let mut db = ArchiveMut::create(&path).unwrap();
        let id = db.insert_source(&meta()).unwrap();
        db.insert_wal_rows(id, &[row("s", 1, 64)]).unwrap();
        let reader = Archive::open(&path).unwrap();
        let plain = Archive::open(&path).unwrap();
        let (mut publisher, opening) = ArchivePublisher::catching_up(&reader, 0).unwrap();
        let mut sent = shipped(&opening);
        sent.extend(shipped(&publisher.next(&reader).unwrap()));
        let mut mid = None;
        for ts in 2..=n + 1 {
            db.rebase().unwrap();
            db.insert_wal_rows(id, &[row("s", ts, 64)]).unwrap();
            // A reader that holds a file from the middle of the chain, at a
            // generation between the first reader's and the writer's.
            if ts == 2 {
                mid = Some(Archive::open(&path).unwrap());
            }
        }
        let want: Vec<i64> = (1..=n + 1).collect();
        let rows = |r: &Archive| -> Vec<i64> {
            r.live_wal(id, "s").unwrap().iter().map(|w| w.ts).collect()
        };
        assert_eq!(rows(&plain), want, "n={n}");
        assert_eq!(plain.file_uuid(), db.file_uuid(), "n={n}");
        sent.extend(shipped(&publisher.next(&reader).unwrap()));
        assert_eq!(sent, want, "n={n}");
        assert_eq!(reader.file_uuid(), db.file_uuid(), "n={n}");
        let mid = mid.unwrap();
        assert_eq!(rows(&mid), want, "n={n}");
        assert_eq!(mid.file_uuid(), db.file_uuid(), "n={n}");
    }
}

/// §12.1: a copy of an earlier rebased file of the archive, restored over
/// the path, has the same lineage and a `rebased_from` but was written
/// before the reader's file. The reader stays on its file.
#[test]
fn readers_do_not_follow_an_earlier_rebased_copy_restored_over_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e.dendro");
    let copy = dir.path().join("copy.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row("s", 1, 64)]).unwrap();
    db.rebase().unwrap();
    std::fs::copy(&path, &copy).unwrap();
    // Header times are wall-clock nanoseconds; make the next rebase's
    // later on any clock resolution.
    std::thread::sleep(std::time::Duration::from_millis(5));
    db.insert_wal_rows(id, &[row("s", 2, 64)]).unwrap();
    db.rebase().unwrap();
    db.insert_wal_rows(id, &[row("s", 3, 64)]).unwrap();
    let reader = Archive::open(&path).unwrap();
    let held = reader.file_uuid();
    let rows =
        |r: &Archive| -> Vec<i64> { r.live_wal(id, "s").unwrap().iter().map(|w| w.ts).collect() };
    assert_eq!(rows(&reader), vec![1, 2, 3]);
    drop(db);
    std::fs::rename(&copy, &path).unwrap();
    assert_eq!(rows(&reader), vec![1, 2, 3]);
    assert_eq!(reader.file_uuid(), held);
    // A writer opens the restored copy (generation 1) and rebases it. The
    // new file has generation 2, the reader's, and a later wall clock than
    // the reader's file: the reader still stays on its file.
    let mut db = ArchiveMut::open(&path).unwrap();
    db.insert_wal_rows(id, &[row("s", 7, 64)]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    db.rebase().unwrap();
    assert_ne!(db.file_uuid(), held);
    assert_eq!(rows(&reader), vec![1, 2, 3]);
    assert_eq!(reader.file_uuid(), held);
}

/// §12.1: a chain of rebases run with the wall clock stepped back behind
/// the one that wrote the reader's file. Neither rebase's file is newer by
/// the clock, and the second does not name the reader's file in
/// `rebased_from`. The reader and a publisher still follow the chain, by
/// generation.
#[test]
fn readers_follow_a_chain_of_rebases_run_with_the_clock_stepped_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("b.dendro");
    let faults = Faults::new();
    let mut db = ArchiveMut::create_with_faults(&path, &faults).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row("s", 1, 64)]).unwrap();
    let reader = Archive::open(&path).unwrap();
    let plain = Archive::open(&path).unwrap();
    let (mut publisher, opening) = ArchivePublisher::catching_up(&reader, 0).unwrap();
    let mut sent = shipped(&opening);
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;
    let hour = 3_600_000_000_000i64;
    for (ts, wall) in [(2, now - 2 * hour), (3, now - hour)] {
        faults.set_wall_clock_ns(Some(wall));
        db.rebase().unwrap();
        db.insert_wal_rows(id, &[row("s", ts, 64)]).unwrap();
    }
    let rows =
        |r: &Archive| -> Vec<i64> { r.live_wal(id, "s").unwrap().iter().map(|w| w.ts).collect() };
    assert_eq!(rows(&plain), vec![1, 2, 3]);
    assert_eq!(plain.file_uuid(), db.file_uuid());
    sent.extend(shipped(&publisher.next(&reader).unwrap()));
    assert_eq!(sent, vec![1, 2, 3]);
    assert_eq!(reader.file_uuid(), db.file_uuid());
}

/// FORMAT-v6.md §10.1: a writing handle keeps the file longer than its log,
/// so commits inside the zeros it wrote leave `st_size` where it is, and
/// `space_stats` reports both lengths. The close keeps the length too, with
/// zeros after the log (§4.4).
#[test]
fn commits_inside_the_zeros_ahead_of_the_log_keep_the_apparent_size() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row("s", 1, 64)]).unwrap();
    let first = db.space_stats().unwrap();
    assert!(first.apparent_bytes > first.log_bytes, "{first:?}");
    for ts in 2..100 {
        db.insert_wal_rows(id, &[row("s", ts, 64)]).unwrap();
    }
    let st = db.space_stats().unwrap();
    assert!(st.log_bytes > first.log_bytes);
    assert_eq!(st.apparent_bytes, first.apparent_bytes);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), st.apparent_bytes);
    drop(db);
    assert!(std::fs::metadata(&path).unwrap().len() >= st.apparent_bytes);
    let b = std::fs::read(&path).unwrap();
    let log_end = b.len() - b.iter().rev().take_while(|&&x| x == 0).count();
    assert!(
        log_end as u64 > st.log_bytes,
        "the close appended to the log"
    );
    assert!((log_end as u64) < st.apparent_bytes, "zeros follow the log");
}

/// FORMAT-v6.md §10.6 step 2: a rebase's copy writes segments in order of
/// `last_ts` in commits of at most 4 MiB, so as retention advances through
/// a rebased rolling buffer the copy's commits die in the order they were
/// written. 16 streams of 48 segments of 64 KiB (48 MiB), each stream's
/// segments staggered against the others'. At every cutoff the live bytes
/// that are not live segments stay within one copy commit (4 MiB) plus
/// 256 KiB for the header, index and metadata records, which measure
/// 44,784 bytes once every segment is dropped. With the segments in
/// stream order in one commit of up to 64 MiB, that commit stays live until
/// its newest segment is dropped, and the bytes it holds for dropped
/// segments grow to most of the 48 MiB.
#[test]
fn a_rebased_buffer_frees_the_copy_commits_in_time_order() {
    const STREAMS: i64 = 16;
    const PER_STREAM: i64 = 48;
    const SEG: usize = 64 << 10;
    const ROUND: i64 = 160;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    // Stream `i`'s segment `j` covers [j*ROUND + i*10, j*ROUND + i*10 + 9].
    let last_ts = |i: i64, j: i64| j * ROUND + i * 10 + 9;
    for j in 0..PER_STREAM {
        for i in 0..STREAMS {
            db.insert_segment(
                id,
                &format!("s{i:02}"),
                j as u64,
                &segment(last_ts(i, j) - 9, last_ts(i, j)),
                &vec![j as u8; SEG],
            )
            .unwrap();
        }
    }
    db.rebase().unwrap();
    assert_eq!(db.space_stats().unwrap().rebases, 1);
    let bound = (4u64 << 20) + (256 << 10);
    let mut worst = 0;
    for cutoff in (0..=PER_STREAM * ROUND).step_by(ROUND as usize / 4) {
        db.evict_before(id, cutoff).unwrap();
        let live_segments = (0..STREAMS)
            .flat_map(|i| (0..PER_STREAM).map(move |j| last_ts(i, j)))
            .filter(|&t| t >= cutoff)
            .count() as u64
            * SEG as u64;
        let st = db.space_stats().unwrap();
        let rest = st.live_bytes - live_segments;
        worst = worst.max(rest);
        assert!(
            rest <= bound,
            "cutoff {cutoff}: {rest} live bytes are not live segments \
             ({live_segments} are), over {bound}: {st:?}"
        );
    }
    assert!(worst > 0);
}
