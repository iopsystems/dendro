//! Copies of a region file and into one (FORMAT-v6-regions §R9):
//! `snapshot_into` and `serialize` of a source in either layout, the
//! source read oldest region `seq` first and the copy started again on
//! `Evicted`. Each test names the rule it checks; the mutations each was
//! seen to fail under are in the regions journal's step 6 section.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::copy_read::{set_after_read, take_restarts};
use super::*;
use crate::archive::types::CallerRow;
use crate::archive::v6::record::{read_frame, Kind};
use crate::archive::v6::region::{region_start, Role, Vector, HEADER_BLOCK};
use crate::archive::v6::writer::regions::set_part_limits;
use crate::archive::{Depth, Layout, SegmentMeta, SourceMeta, WalRow};

pub(crate) const S: u64 = 4 << 20;

pub(crate) fn regions() -> Layout {
    Layout::Regions { region_bytes: S }
}

/// T and the most entry bytes in one part for writers this thread makes,
/// small, so an `Index` of the recordings here needs parts; reset when
/// dropped.
pub(crate) struct SmallParts;

/// T while [`SmallParts`] is held.
pub(crate) const T: u64 = 6 << 10;

impl Drop for SmallParts {
    fn drop(&mut self) {
        set_part_limits(None);
    }
}

pub(crate) fn small_parts() -> SmallParts {
    set_part_limits(Some((T, 1 << 10)));
    SmallParts
}

/// Removes the read hook when dropped.
struct Hook;

impl Drop for Hook {
    fn drop(&mut self) {
        set_after_read(None);
    }
}

fn hook(f: impl FnMut(usize, usize, u64) + 'static) -> Hook {
    set_after_read(Some(Box::new(f)));
    take_restarts();
    Hook
}

fn meta(n: usize) -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), format!("s{n}"))]),
        metadata: (0..40)
            .map(|i| {
                (
                    format!("key{i:02}"),
                    format!("value {n} {i} {}", "x".repeat(40)),
                )
            })
            .collect(),
        clock_anchor_wall_ns: 1_700_000_000_000_000_000,
    }
}

fn wal(stream: &str, ts: i64) -> WalRow {
    WalRow {
        stream: stream.to_string(),
        ts,
        wall_offset: ts * 3,
        row: format!("{stream}:{ts}").into_bytes(),
    }
}

/// Bytes of one segment of the recording.
const SEGMENT: usize = 48 << 10;

/// A recording at `path` in `layout`: three sources with metadata, each
/// with two streams of 40 segments, every other one with a caller index,
/// written interleaved so that a region file fills several head regions;
/// live rows above the segments; caller rows; a clock offset, a stream
/// bound and a heartbeat; a finished source; and documents with a revision
/// and a deletion. Returns the writer, open.
pub(crate) fn record(path: &Path, layout: Layout) -> ArchiveMut {
    record_with(path, layout, SEGMENT, false)
}

/// [`record`] with segments of `segment` bytes, and, with `changes` on a
/// region file, a change of region after every tenth round of segments,
/// so that a small recording spans several head regions too.
pub(crate) fn record_with(
    path: &Path,
    layout: Layout,
    segment: usize,
    changes: bool,
) -> ArchiveMut {
    let mut db = ArchiveMut::create_with_layout(path, layout).unwrap();
    let ids: Vec<i64> = (0..3)
        .map(|n| db.insert_source(&meta(n)).unwrap())
        .collect();
    for seq in 0..40u64 {
        if changes && seq % 10 == 9 && layout != Layout::Linear {
            with_writer(&db, |w| w.force_region_change());
        }
        for (n, &id) in ids.iter().enumerate() {
            for (k, stream) in ["cpu", "net"].into_iter().enumerate() {
                let first = seq as i64 * 10 + k as i64 * 3;
                let data = vec![(seq as usize + n * 7 + k) as u8; segment];
                let index = format!("index {n} {stream} {seq}").into_bytes();
                db.insert_segment_with_index(
                    id,
                    stream,
                    seq,
                    &SegmentMeta {
                        rows: 2,
                        first_ts: first,
                        last_ts: first + 2,
                    },
                    &data,
                    (seq % 2 == 0).then_some(&index[..]),
                )
                .unwrap();
            }
        }
    }
    for (n, &id) in ids.iter().enumerate() {
        db.insert_wal_rows(id, &[wal("cpu", 1000), wal("cpu", 1001), wal("net", 1002)])
            .unwrap();
        db.insert_caller_rows(
            id,
            "events",
            &[
                CallerRow {
                    ts: 5,
                    blob: format!("e5 {n}").into_bytes(),
                },
                CallerRow {
                    ts: 5,
                    blob: format!("e5b {n}").into_bytes(),
                },
                CallerRow {
                    ts: 900,
                    blob: format!("e900 {n}").into_bytes(),
                },
            ],
        )
        .unwrap();
        db.transaction(|tx| {
            tx.insert_clock_offset(id, 30, 17 + n as i64)?;
            tx.record_stream_bound(id, "disk", 4000)?;
            tx.set_heartbeat(id, Some(7), Some(1_000_000_000))
        })
        .unwrap();
    }
    db.put_document("view", "main", "v/1", "{\"x\":1}").unwrap();
    db.put_document("view", "main", "v/1", "{\"x\":2}").unwrap();
    db.put_document("note", "n", "n/1", "[]").unwrap();
    db.delete_document("note", "n").unwrap();
    db.mark_complete(ids[2]).unwrap();
    db
}

/// A blob's length and CRC32C, read from the file and checked.
fn blob(db: &Archive, r: Ref) -> String {
    match db.read_blob(r).unwrap() {
        Ok(b) => format!("{}:{:08x}", b.len(), crc32c::crc32c(&b)),
        Err(Mismatch) => panic!("a blob at {:#x} does not match its CRC", r.offset),
    }
}

/// The view's catalog with every blob read: sources by `uuid`, streams by
/// name, without where each item lies, the file's identity, or the
/// numbering of sources and streams.
pub(crate) fn contents(db: &Archive) -> String {
    db.read_snapshot(|db| {
        let c = db.state.borrow().catalog().clone();
        let uuid: BTreeMap<u32, String> = c
            .sources
            .iter()
            .map(|(&id, s)| (id, s.uuid.clone()))
            .collect();
        let mut sources = BTreeMap::new();
        for (&sid, s) in &c.sources {
            let mut out = format!(
                "source {} {:?} {:?} {:?} {} {} {:?} {:?} offsets {:?}\n",
                s.uuid,
                s.origin,
                s.labels,
                s.metadata,
                s.clock_anchor_wall_ns,
                s.complete,
                s.heartbeat,
                s.heartbeat_interval_ns,
                s.clock_offsets
            );
            let streams: BTreeMap<&str, &Stream> = s
                .streams
                .values()
                .map(|st| (st.name.as_str(), st))
                .collect();
            for (name, st) in streams {
                out += &format!("  stream {name}\n");
                for (q, g) in &st.segments {
                    out += &format!(
                        "    seg {q} {} {} {} {} data {} index {:?}\n",
                        g.rows,
                        g.first_ts,
                        g.last_ts,
                        g.dropped_leading,
                        blob(db, g.data),
                        g.index.map(|r| blob(db, r))
                    );
                }
                for (ts, r) in &st.live {
                    out += &format!("    row {ts} {} {}\n", r.wall_offset, blob(db, r.row));
                }
            }
            for name in s.caller.keys() {
                out += &format!("  caller {name}\n");
                for (ts, r) in db.caller_rows_of(i64::from(sid), name, i64::MIN, i64::MAX)? {
                    out += &format!("    {ts} {}\n", blob(db, r));
                }
            }
            sources.insert(s.uuid.clone(), out);
        }
        let mut out: String = sources.into_values().collect();
        for ((sid, kind, name), ts) in &c.bounds {
            out += &format!("bound {} {kind} {name} {ts}\n", uuid[sid]);
        }
        for d in &c.documents {
            out += &format!(
                "document {} {} {} {} {:?} {:?}\n",
                d.uuid,
                d.kind,
                d.name,
                d.created_wall_ns,
                d.supersedes,
                d.content.as_ref().map(|(schema, r)| (schema, blob(db, *r)))
            );
        }
        Ok(out)
    })
    .unwrap()
}

pub(crate) fn region_bytes_of(path: &Path) -> Option<u64> {
    Archive::open(path)
        .unwrap()
        .state
        .borrow()
        .header()
        .region_bytes
}

fn vector(bytes: &[u8]) -> Vector {
    let (_, header, _) = log::read_header(bytes, "t").unwrap();
    Vector::read(bytes, header.region_bytes.unwrap(), &header.file_uuid)
        .unwrap()
        .unwrap()
}

/// The records of each head region's log in the region file `bytes`,
/// oldest `seq` first: each record's kind and length, read by framing from
/// the region's first record to the first span that does not frame.
pub(crate) fn head_logs(bytes: &[u8], region_bytes: u64) -> Vec<Vec<(u8, u64)>> {
    let mut heads: Vec<(u64, u32)> = vector(bytes)
        .headers()
        .filter(|h| h.role == Role::Head)
        .map(|h| (h.seq, h.position))
        .collect();
    heads.sort_unstable();
    heads
        .into_iter()
        .map(|(_, p)| {
            let start = region_start(p, region_bytes);
            let end = (start + region_bytes).min(bytes.len() as u64);
            let mut at = start + HEADER_BLOCK;
            let mut log = Vec::new();
            while let Some(f) = read_frame(bytes, at, end).unwrap() {
                log.push((f.head.kind, f.layout.record_len));
                at += f.layout.record_len;
            }
            log
        })
        .collect()
}

/// Everything §R9 asks of a dense copy of a region file at `path`: its
/// `region_bytes`; each head region starting with an `Index`, and the last
/// ending with an `Index` and `Closed`; no `Index` over T; parts named;
/// `verify(Full)` finds nothing; and a writer opens it.
pub(crate) fn check_dense(path: &Path) {
    assert_eq!(region_bytes_of(path), Some(S));
    let bytes = std::fs::read(path).unwrap();
    let logs = head_logs(&bytes, S);
    assert!(logs.len() >= 3, "{} head regions", logs.len());
    let index = Kind::Index as u8;
    for (i, log) in logs.iter().enumerate() {
        assert_eq!(
            log.first().map(|r| r.0),
            Some(index),
            "head {i} starts with an Index"
        );
        for &(kind, len) in log {
            if kind == index {
                assert!(len <= T, "head {i}: an Index of {len} bytes, T {T}");
            }
        }
    }
    let last = logs.last().unwrap();
    let n = last.len();
    assert!(n >= 2);
    assert_eq!(
        (last[n - 2].0, last[n - 1].0),
        (index, Kind::Closed as u8),
        "an Index before Closed"
    );
    // Every head region but the last is filled: what its log leaves of the
    // region is less than two segments and T.
    for (i, log) in logs[..logs.len() - 1].iter().enumerate() {
        let used: u64 = log.iter().map(|r| r.1).sum();
        assert!(
            used + 2 * SEGMENT as u64 + T > S - HEADER_BLOCK,
            "head {i} holds {used} bytes of {S}"
        );
    }
    let o = check_order(path);
    assert!(
        o.regions.unwrap().parts.refs().next().is_some(),
        "the newest Index names parts"
    );
    let db = Archive::open(path).unwrap();
    let rep = db.verify(Depth::Full).unwrap();
    assert!(rep.problems.is_empty(), "{:?}", rep.problems);
    drop(db);
    ArchiveMut::open_with_layout(path, regions()).unwrap();
}

/// The order of §R9 in the region file at `path`, written by one copy:
/// rows before segments, segments in order of `last_ts`, documents last.
/// Returns the file as an open reads it.
pub(crate) fn check_order(path: &Path) -> log::Opened {
    let f = std::fs::File::open(path).unwrap();
    let o = log::open(&f, "t").unwrap();
    // The order of §R9: rows before segments, segments in order of
    // `last_ts`, documents last. A dense copy's log addresses rise in the
    // order it wrote.
    let c = &o.catalog;
    let mut segments: Vec<(u64, i64)> = Vec::new();
    let mut rows = Vec::new();
    for s in c.sources.values() {
        for st in s.streams.values() {
            segments.extend(st.segments.values().map(|g| (g.data.offset, g.last_ts)));
            rows.extend(st.live.values().map(|r| r.row.offset));
        }
    }
    segments.sort_unstable();
    assert!(
        segments.windows(2).all(|w| w[0].1 <= w[1].1),
        "segments in order of last_ts"
    );
    let first_segment = segments.first().unwrap().0;
    let last_segment = segments.last().unwrap().0;
    assert!(rows.iter().all(|&r| r < first_segment), "rows first");
    let docs: Vec<u64> = c
        .documents
        .iter()
        .filter_map(|d| d.content.as_ref().map(|x| x.1.offset))
        .collect();
    assert!(
        !docs.is_empty() && docs.iter().all(|&d| d > last_segment),
        "documents last"
    );
    o
}

fn with_writer<T>(db: &ArchiveMut, f: impl FnOnce(&mut LogWriter) -> T) -> T {
    let mut state = db.db.state.borrow_mut();
    let State::Writer(w) = &mut *state else {
        unreachable!("an ArchiveMut holds a writer")
    };
    f(w)
}

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("src.dendro");
    (d, p)
}

/// §R9: `snapshot_into` and `serialize` of a region file, read while its
/// writer is open and after it closed, write a region file of the same
/// `region_bytes`, densely, with the source's catalog and blobs.
#[test]
fn a_snapshot_of_a_region_file_is_a_dense_region_file_with_its_contents() {
    let _p = small_parts();
    let (d, path) = tmp();
    let db = record(&path, regions());
    let src = Archive::open(&path).unwrap();
    let want = contents(&src);
    assert!(head_logs(&std::fs::read(&path).unwrap(), S).len() >= 3);

    // While the writer is open: from a reader, and from the writer.
    let a = d.path().join("a.dendro");
    src.snapshot_into(&a).unwrap();
    assert_eq!(contents(&Archive::open(&a).unwrap()), want);
    check_dense(&a);
    let b = d.path().join("b.dendro");
    db.snapshot_into(&b).unwrap();
    assert_eq!(contents(&Archive::open(&b).unwrap()), want);
    check_dense(&b);

    // `serialize`: the same, in memory.
    let image = src.serialize().unwrap();
    assert_eq!(contents(&Archive::open_bytes(image.clone()).unwrap()), want);
    let c = d.path().join("c.dendro");
    std::fs::write(&c, &image).unwrap();
    check_dense(&c);

    // After the close, and after a writer opened the copy and closed it.
    drop(db);
    let src = Archive::open(&path).unwrap();
    assert_eq!(contents(&src), want);
    let e = d.path().join("e.dendro");
    src.snapshot_into(&e).unwrap();
    check_dense(&e);
    assert_eq!(contents(&Archive::open(&e).unwrap()), want);
    assert_eq!(contents(&Archive::open(&a).unwrap()), want);
}

/// §R9 and §R7.4: a dense copy's writer does not clean, since its head
/// regions must fill in order. The source, written with its own cleaner
/// off, has 20,000 streams of one small row, so its `Index`, which is not
/// live, is large beside the live bytes: the loop's test holds in a copy
/// after its first region change. It also holds dead bytes from retired
/// rows. A snapshot from a reader and from the
/// writer, and `serialize`, run no cleaning pass (under the mutation
/// `CopiesClean` they run some), and read back the same rows.
#[test]
fn a_dense_copy_of_a_file_with_dead_bytes_runs_no_cleaning_pass() {
    use crate::archive::v6::writer::regions::PASSES_ON_THREAD;
    let (d, path) = tmp();
    let (db, id) = {
        let _c = crate::archive::v6::writer::regions::no_cleaning();
        let mut db = ArchiveMut::create_with_layout(&path, regions()).unwrap();
        let id = db.insert_source(&meta(0)).unwrap();
        for a in (0..20_000).step_by(500) {
            let rows: Vec<WalRow> = (a..a + 500)
                .map(|k| WalRow {
                    stream: format!("s{k:0>60}"),
                    ts: 1,
                    wall_offset: 0,
                    row: vec![1; 4],
                })
                .collect();
            db.insert_wal_rows(id, &rows).unwrap();
        }
        for k in 0..150 {
            db.insert_wal_rows(
                id,
                &[WalRow {
                    row: vec![2; 60 << 10],
                    ..wal("big", k)
                }],
            )
            .unwrap();
        }
        with_writer(&db, |w| {
            let source_id = *w.catalog().sources.keys().next().unwrap();
            let stream_id = w.catalog().sources[&source_id].stream_id("big").unwrap();
            let op = crate::archive::v6::ops::Op::<Vec<u8>>::RetireRows {
                source_id,
                stream_id,
                through_ts: 49,
            };
            w.commit(&[op]).unwrap();
        });
        (db, id)
    };
    let st = db.space_stats().unwrap().regions.unwrap();
    assert!(
        st.in_use_bytes > 2 * st.live_bytes,
        "the source holds dead bytes: {st:?}"
    );
    let read = |a: &Archive| -> Vec<Vec<(i64, Vec<u8>)>> {
        [
            "big".to_string(),
            format!("s{:0>60}", 0),
            format!("s{:0>60}", 19_999),
        ]
        .iter()
        .map(|n| {
            a.live_wal(id, n)
                .unwrap()
                .into_iter()
                .map(|r| (r.ts, r.row))
                .collect()
        })
        .collect()
    };
    let src = Archive::open(&path).unwrap();
    let want = read(&src);
    assert_eq!(want[0].len(), 100);
    let passes = || PASSES_ON_THREAD.with(std::cell::Cell::get);
    let before = passes();
    let a = d.path().join("a.dendro");
    src.snapshot_into(&a).unwrap();
    let b = d.path().join("b.dendro");
    db.snapshot_into(&b).unwrap();
    let image = src.serialize().unwrap();
    assert_eq!(passes(), before, "a dense copy ran a cleaning pass");
    for p in [&a, &b] {
        let c = Archive::open(p).unwrap();
        assert_eq!(read(&c), want);
        assert!(c.verify(Depth::Full).unwrap().problems.is_empty());
    }
    assert_eq!(read(&Archive::open_bytes(image).unwrap()), want);
}

/// §R9, "A source in the linear layout gives a linear file": a snapshot
/// of a linear file is linear, with the same contents.
#[test]
fn a_snapshot_of_a_linear_file_is_linear() {
    let (d, path) = tmp();
    let db = record(&path, Layout::Linear);
    let want = contents(&db);
    let a = d.path().join("a.dendro");
    db.snapshot_into(&a).unwrap();
    assert_eq!(region_bytes_of(&a), None);
    assert_eq!(contents(&Archive::open(&a).unwrap()), want);
    let image = db.serialize().unwrap();
    let r = Archive::open_bytes(image).unwrap();
    assert_eq!(r.state.borrow().header().region_bytes, None);
    assert_eq!(contents(&r), want);
}

/// A writer on `path` whose regions at positions 0 to `n - 1` each hold
/// two small segments of their own stream `o<k>`, and nothing else live,
/// and whose head, at position `n`, holds a live row. Its cleaner is off:
/// each such region is a candidate (§R7.4), and with the cleaner on the
/// writer cleaned one while the fixture was built (seen), moving the
/// blobs the tests free and reuse.
fn old_regions(path: &Path, n: u32) -> (ArchiveMut, i64) {
    let mut db = ArchiveMut::create_with_layout(path, regions()).unwrap();
    with_writer(&db, |w| w.set_cleaning_here(false));
    let id = db.insert_source(&meta(0)).unwrap();
    for k in 0..n {
        if k > 0 {
            with_writer(&db, |w| w.force_region_change());
            db.settle_for_test().unwrap();
        }
        for seq in 0..2u64 {
            db.insert_segment(
                id,
                &format!("o{k}"),
                seq,
                &SegmentMeta {
                    rows: 1,
                    first_ts: seq as i64 * 10,
                    last_ts: seq as i64 * 10 + 1,
                },
                format!("segment o{k} {seq}").as_bytes(),
            )
            .unwrap();
        }
        assert_eq!(with_writer(&db, |w| w.head_region()).0, k);
    }
    with_writer(&db, |w| w.force_region_change());
    db.insert_wal_rows(id, &[wal("cpu", 100)]).unwrap();
    assert_eq!(with_writer(&db, |w| w.head_region()).0, n);
    (db, id)
}

/// Retire stream `o<k>`'s segments, free its region (position `k`, §R7.3)
/// and reuse it: the next head region takes the lowest free position.
fn free_and_reuse(db: &mut ArchiveMut, id: i64, k: u32) {
    db.transaction(|tx| {
        for seq in 0..2 {
            tx.delete_segment(id, &format!("o{k}"), seq)?;
        }
        Ok(())
    })
    .unwrap();
    with_writer(db, |w| {
        w.free_for_test(&[k]);
        w.force_region_change();
    });
    db.insert_wal_rows(id, &[wal("cpu", 200 + i64::from(k))])
        .unwrap();
    assert_eq!(with_writer(db, |w| w.head_region()).0, k, "reused");
}

/// §R9: a copy reads the oldest region first; when the writer frees and
/// reuses that region during the copy, the read of its second blob is
/// `Evicted`, and the copy starts again on a new view and succeeds, with
/// the writer's contents as of then.
#[test]
fn a_copy_restarts_when_a_region_it_reads_is_freed_and_reused() {
    let (d, path) = tmp();
    let (db, id) = old_regions(&path, 1);
    let src = Archive::open(&path).unwrap();
    let db = std::rc::Rc::new(std::cell::RefCell::new(db));
    let w = db.clone();
    let reads = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let seen = reads.clone();
    let _h = hook(move |attempt, n, seq| {
        seen.borrow_mut().push((attempt, n, seq));
        if (attempt, n) == (0, 1) {
            free_and_reuse(&mut w.borrow_mut(), id, 0);
        }
    });
    let a = d.path().join("a.dendro");
    src.snapshot_into(&a).unwrap();
    assert_eq!(take_restarts(), 1, "one restart");
    let reads = reads.borrow().clone();
    assert!(reads.iter().any(|r| r.0 == 1), "a second run: {reads:?}");
    // Oldest `seq` first: the first run read region `seq` 1 (stream
    // `o0`) first, and every run read in order of `seq`.
    assert_eq!(reads[0], (0, 1, 1), "{reads:?}");
    for w in reads.windows(2) {
        if w[0].0 == w[1].0 {
            assert!(w[0].2 <= w[1].2, "{reads:?}");
        }
    }
    let now = contents(&Archive::open(&path).unwrap());
    assert!(!now.contains("stream o0\n    seg"), "{now}");
    assert_eq!(contents(&Archive::open(&a).unwrap()), now);

    // `serialize`, the same way.
    let (db2, id2) = old_regions(&d.path().join("s.dendro"), 1);
    let src = Archive::open(&d.path().join("s.dendro")).unwrap();
    let w = std::rc::Rc::new(std::cell::RefCell::new(db2));
    let w2 = w.clone();
    let _h = hook(move |attempt, n, _| {
        if (attempt, n) == (0, 1) {
            free_and_reuse(&mut w2.borrow_mut(), id2, 0);
        }
    });
    let image = src.serialize().unwrap();
    assert_eq!(take_restarts(), 1, "one restart");
    assert_eq!(
        contents(&Archive::open_bytes(image).unwrap()),
        contents(&Archive::open(&d.path().join("s.dendro")).unwrap())
    );
    drop(db);
}

/// §R9, "at most three times": a copy that meets `Evicted` on every run
/// fails with `Evicted` after the third, having started again twice, and
/// leaves no file.
#[test]
fn a_copy_that_meets_evicted_on_every_run_fails_after_three() {
    let (d, path) = tmp();
    let (db, id) = old_regions(&path, 3);
    let src = Archive::open(&path).unwrap();
    let w = std::rc::Rc::new(std::cell::RefCell::new(db));
    let w2 = w.clone();
    let _h = hook(move |attempt, n, _| {
        // Three regions to free: a fourth run would succeed.
        if n == 1 && attempt < 3 {
            free_and_reuse(&mut w2.borrow_mut(), id, attempt as u32);
        }
    });
    let a = d.path().join("a.dendro");
    let e = src.snapshot_into(&a).unwrap_err();
    assert!(matches!(e, Error::Evicted { .. }), "{e}");
    assert!(e.to_string().contains("changed under the read"), "{e}");
    assert_eq!(take_restarts(), 2, "two restarts, three runs");
    assert!(!a.exists());
    assert_eq!(
        std::fs::read_dir(d.path()).unwrap().count(),
        1,
        "no temporary file left"
    );
}

/// Seals nothing: a copy carries live rows as live rows.
struct Never;

impl crate::segment::SegmentEncoder for Never {
    fn encode(
        &self,
        _ctx: &crate::segment::EncodeContext<'_>,
        _rows: &[WalRow],
    ) -> crate::segment::EncodeResult {
        Ok(None)
    }
}

/// [`contents`] less what `copy_sources_into` adds or leaves out by
/// FORMAT.md §3.7 and FORMAT-v6.md §11.3, whatever the layouts: the stream
/// bounds it records at each carried stream's newest row, and streams that
/// hold nothing.
fn copied(c: &str) -> String {
    let lines: Vec<&str> = c.lines().collect();
    let mut out = String::new();
    for (i, l) in lines.iter().enumerate() {
        if l.starts_with("bound ") && l.split(' ').nth(2) == Some("0") {
            continue;
        }
        if l.starts_with("  stream ") && !lines.get(i + 1).is_some_and(|n| n.starts_with("    ")) {
            continue;
        }
        out += l;
        out += "\n";
    }
    out
}

fn layouts() -> [Layout; 2] {
    [Layout::Linear, regions()]
}

/// §R9 and FORMAT-v6.md §11.3: `copy_sources_into` and
/// `copy_sources_into_as_copies` for each pair of source and destination
/// layout give the same contents, the source's but for what a copy adds
/// ([`copied`]), before and after the destination is closed and opened
/// again; into a region file, in §R9's order, and the file verifies and
/// opens for writing.
#[test]
fn copy_sources_into_each_pair_of_layouts_carries_the_contents() {
    let d = tempfile::tempdir().unwrap();
    for (i, from) in layouts().into_iter().enumerate() {
        // Each source mints its own uuids, so the pairs from one source
        // are compared with each other.
        let mut reference: Option<String> = None;
        let path = d.path().join(format!("src{i}.dendro"));
        let w = record_with(&path, from, 4 << 10, true);
        let src = Archive::open(&path).unwrap();
        if from != Layout::Linear {
            let n = head_logs(&std::fs::read(&path).unwrap(), S).len();
            assert!(n >= 3, "the source spans {n} head regions");
        }
        let source = copied(&contents(&src));
        for (j, to) in layouts().into_iter().enumerate() {
            for as_copies in [false, true] {
                let dst = d.path().join(format!("dst{i}{j}{as_copies}.dendro"));
                let mut db = ArchiveMut::create_with_layout(&dst, to).unwrap();
                let spec = crate::rewrite::CopySpec::everything();
                let n = db
                    .transaction(|tx| {
                        if as_copies {
                            crate::rewrite::copy_sources_into_as_copies(&src, tx, &spec, &Never)
                        } else {
                            crate::rewrite::copy_sources_into(&src, tx, &spec, &Never)
                        }
                    })
                    .unwrap();
                assert_eq!(n, 3);
                let what = format!("{from:?} into {to:?}, as copies {as_copies}");
                let got = contents(&db);
                assert_eq!(copied(&got), source, "{what}");
                let want = reference.get_or_insert_with(|| got.clone()).clone();
                assert_eq!(got, want, "{what}: as the first pair");
                drop(db);
                assert_eq!(region_bytes_of(&dst), (to != Layout::Linear).then_some(S));
                assert_eq!(
                    contents(&Archive::open(&dst).unwrap()),
                    want,
                    "{what}, reopened"
                );
                if to != Layout::Linear {
                    check_order(&dst);
                }
                let rep = Archive::open(&dst).unwrap().verify(Depth::Full).unwrap();
                assert!(rep.problems.is_empty(), "{what}: {:?}", rep.problems);
                drop(ArchiveMut::open_with_layout(&dst, to).unwrap());
                assert_eq!(
                    contents(&Archive::open(&dst).unwrap()),
                    want,
                    "{what}, reopened"
                );
            }
        }
        drop(w);
    }
}

/// §R9: `copy_sources_into` from a region file whose writer frees and
/// reuses the oldest region during the copy stages nothing from the run
/// that met `Evicted`, starts again on a new view, and copies the
/// writer's contents as of then.
#[test]
fn copy_sources_into_restarts_on_evicted() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("src.dendro");
    let (db, id) = old_regions(&path, 1);
    let src = Archive::open(&path).unwrap();
    let w = std::rc::Rc::new(std::cell::RefCell::new(db));
    let w2 = w.clone();
    let _h = hook(move |attempt, n, _| {
        if (attempt, n) == (0, 1) {
            free_and_reuse(&mut w2.borrow_mut(), id, 0);
        }
    });
    let dst = d.path().join("dst.dendro");
    let mut out = ArchiveMut::create_with_layout(&dst, regions()).unwrap();
    out.transaction(|tx| {
        crate::rewrite::copy_sources_into(&src, tx, &crate::rewrite::CopySpec::everything(), &Never)
    })
    .unwrap();
    assert_eq!(take_restarts(), 1, "one restart");
    let now = contents(&Archive::open(&path).unwrap());
    assert!(!now.contains("stream o0\n    seg"), "{now}");
    assert_eq!(copied(&contents(&out)), copied(&now));
}

/// §R9 and §R7.4: copies from a file whose writer cleans while the copy
/// reads. After the copy's first blob read the writer turns its cleaner
/// on and changes region three times; each region of `old_regions` is a
/// candidate, so the passes move their segments to a cold region and the
/// changes free and reuse their positions. The copy reads what it needs
/// or meets `Evicted` and starts again; either way it holds the writer's
/// contents as of its last run.
///
/// Red under `HeadsWaitForOpen`.
#[test]
fn copies_while_the_sources_writer_cleans_hold_its_contents() {
    for dense in [false, true] {
        let (d, path) = tmp();
        let (db, id) = old_regions(&path, 3);
        let src = Archive::open(&path).unwrap();
        let w = std::rc::Rc::new(std::cell::RefCell::new(db));
        let w2 = w.clone();
        let _h = hook(move |attempt, n, _| {
            if (attempt, n) == (0, 1) {
                let mut db = w2.borrow_mut();
                with_writer(&db, |w| w.set_cleaning_here(true));
                for k in 0..3 {
                    with_writer(&db, |w| w.force_region_change());
                    db.insert_wal_rows(id, &[wal("cpu", 300 + k)]).unwrap();
                }
            }
        });
        let got = if dense {
            let a = d.path().join("a.dendro");
            src.snapshot_into(&a).unwrap();
            contents(&Archive::open(&a).unwrap())
        } else {
            let dst = d.path().join("dst.dendro");
            let mut out = ArchiveMut::create_with_layout(&dst, regions()).unwrap();
            out.transaction(|tx| {
                crate::rewrite::copy_sources_into(
                    &src,
                    tx,
                    &crate::rewrite::CopySpec::everything(),
                    &Never,
                )
            })
            .unwrap();
            copied(&contents(&out))
        };
        let restarts = take_restarts();
        let st = w.borrow_mut().space_stats().unwrap().regions.unwrap();
        assert!(
            st.cleanings >= 3,
            "the writer cleaned during the copy: {st:?}"
        );
        let head = with_writer(&w.borrow(), |w| w.head_region()).0;
        assert!(head < 3, "a cleaned region's position was reused: {head}");
        // The copy's second read met a region freed and reused (seen: six
        // cleanings, one restart, for each kind of copy).
        assert_eq!(restarts, 1, "dense {dense}: {st:?}");
        let now = contents(&Archive::open(&path).unwrap());
        let now = if dense { now } else { copied(&now) };
        assert_eq!(got, now);
    }
}

/// Seals nothing, and on its first call, which comes while the copy
/// stages the first source's live rows, frees and reuses the region that
/// holds the second source's segment.
struct FreesOnce {
    writer: std::cell::RefCell<Option<(ArchiveMut, i64)>>,
    calls: std::cell::Cell<usize>,
}

impl crate::segment::SegmentEncoder for FreesOnce {
    fn encode(
        &self,
        _ctx: &crate::segment::EncodeContext<'_>,
        _rows: &[WalRow],
    ) -> crate::segment::EncodeResult {
        self.calls.set(self.calls.get() + 1);
        if let Some((mut db, id)) = self.writer.borrow_mut().take() {
            db.transaction(|tx| tx.delete_segment(id, "o", 0)).unwrap();
            with_writer(&db, |w| {
                w.free_for_test(&[0]);
                w.force_region_change();
            });
            db.insert_wal_rows(id, &[wal("cpu", 200)]).unwrap();
        }
        Ok(None)
    }
}

/// §R9 and FORMAT-v6.md §11.3: `copy_sources_into` that meets `Evicted`
/// after it has staged part of the copy, with nothing read ahead, drops
/// what it staged, starts again on a new view, and copies the writer's
/// contents as of then.
#[test]
fn copy_sources_into_that_meets_evicted_after_staging_drops_what_it_staged() {
    struct Limit;
    impl Drop for Limit {
        fn drop(&mut self) {
            super::copy_read::set_prefetch_limit(None);
        }
    }
    super::copy_read::set_prefetch_limit(Some(0));
    let _l = Limit;
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("src.dendro");
    let mut db = ArchiveMut::create_with_layout(&path, regions()).unwrap();
    // Region 0 holds the segment the encoder frees: with the cleaner on, a
    // pass at the region change below moved it to the head (seen), and the
    // free then evicted nothing.
    with_writer(&db, |w| w.set_cleaning_here(false));
    let first = db.insert_source(&meta(0)).unwrap();
    let id = db.insert_source(&meta(1)).unwrap();
    let m = SegmentMeta {
        rows: 1,
        first_ts: 1,
        last_ts: 2,
    };
    db.insert_segment(id, "o", 0, &m, b"segment").unwrap();
    with_writer(&db, |w| w.force_region_change());
    db.insert_wal_rows(first, &[wal("cpu", 100)]).unwrap();
    // Nothing moved the segment out of region 0, which the encoder frees.
    assert_eq!(db.space_stats().unwrap().regions.unwrap().cleanings, 0);
    let src = Archive::open(&path).unwrap();
    take_restarts();
    let enc = FreesOnce {
        writer: std::cell::RefCell::new(Some((db, id))),
        calls: std::cell::Cell::new(0),
    };
    let mut out = ArchiveMut::create_with_layout(&d.path().join("dst.dendro"), regions()).unwrap();
    let n = out
        .transaction(|tx| {
            crate::rewrite::copy_sources_into(
                &src,
                tx,
                &crate::rewrite::CopySpec::everything(),
                &enc,
            )
        })
        .unwrap();
    assert_eq!(n, 2);
    assert_eq!(take_restarts(), 1, "one restart");
    assert!(enc.calls.get() >= 2, "{} encoder calls", enc.calls.get());
    let now = contents(&Archive::open(&path).unwrap());
    assert!(!now.contains("stream o\n    seg"), "{now}");
    assert_eq!(copied(&contents(&out)), copied(&now));
}

/// §R9: inside a caller's `read_snapshot` a copy that meets `Evicted`
/// runs once and returns it, and the caller's view does not move.
#[test]
fn a_copy_inside_a_callers_snapshot_runs_once() {
    let (d, path) = tmp();
    let (db, id) = old_regions(&path, 1);
    let src = Archive::open(&path).unwrap();
    let w = std::rc::Rc::new(std::cell::RefCell::new(db));
    let w2 = w.clone();
    let _h = hook(move |attempt, n, _| {
        if (attempt, n) == (0, 1) {
            free_and_reuse(&mut w2.borrow_mut(), id, 0);
        }
    });
    let e = src
        .read_snapshot(|s| {
            let e = s.snapshot_into(&d.path().join("a.dendro")).unwrap_err();
            assert_eq!(
                s.read_segment_meta(id, "o0").unwrap().len(),
                2,
                "the caller's view moved"
            );
            Ok(e)
        })
        .unwrap();
    assert!(matches!(e, Error::Evicted { .. }), "{e}");
    assert_eq!(take_restarts(), 0, "no restart");
}

/// §R9: a copy releases what it read ahead when it returns, on an error
/// too, inside a caller's `read_snapshot` as outside it.
#[test]
fn a_copy_releases_its_read_ahead_when_it_returns() {
    let (d, path) = tmp();
    let (db, _) = old_regions(&path, 2);
    drop(db);
    let src = Archive::open(&path).unwrap();
    let mut out = ArchiveMut::create_with_layout(&d.path().join("o.dendro"), regions()).unwrap();
    let copy = |out: &mut ArchiveMut, s: &Archive| {
        out.transaction(|tx| {
            crate::rewrite::copy_sources_into(
                s,
                tx,
                &crate::rewrite::CopySpec::everything(),
                &Never,
            )
        })
    };
    let read = std::rc::Rc::new(std::cell::Cell::new(0));
    let r2 = read.clone();
    let _h = hook(move |_, _, _| r2.set(r2.get() + 1));
    copy(&mut out, &src).unwrap();
    assert!(src.prefetched.borrow().is_empty());
    src.read_snapshot(|s| {
        let before = read.get();
        // The destination holds the sources now: refused after the read-ahead.
        copy(&mut out, s).unwrap_err();
        assert!(read.get() > before, "the copy read ahead");
        assert!(s.prefetched.borrow().is_empty(), "the read-ahead is held");
        s.snapshot_into(&d.path().join("a.dendro")).unwrap();
        assert!(s.prefetched.borrow().is_empty(), "the read-ahead is held");
        Ok(())
    })
    .unwrap();
}

/// §R9: a copy reads ahead every blob it needs, documents among them,
/// oldest region `seq` first whatever the catalog's order: the document is
/// in the oldest region, the second source's segment in the next, and the
/// first source's segment with its caller index, live row and caller row
/// in the newest.
#[test]
fn a_copy_reads_every_blob_ahead_oldest_region_first() {
    let (d, path) = tmp();
    let mut db = ArchiveMut::create_with_layout(&path, regions()).unwrap();
    // The regions hold what the test places in them: no cleaning moves it.
    with_writer(&db, |w| w.set_cleaning_here(false));
    let a = db.insert_source(&meta(0)).unwrap();
    let b = db.insert_source(&meta(1)).unwrap();
    let doc = format!("\"{}\"", "d".repeat(4096));
    db.put_document("view", "main", "v/1", &doc).unwrap();
    let seg = SegmentMeta {
        rows: 1,
        first_ts: 1,
        last_ts: 2,
    };
    with_writer(&db, |w| w.force_region_change());
    db.insert_segment(b, "cpu", 0, &seg, b"segment of b")
        .unwrap();
    with_writer(&db, |w| w.force_region_change());
    db.insert_segment_with_index(a, "cpu", 0, &seg, b"segment of a", Some(b"index of a"))
        .unwrap();
    db.insert_wal_rows(a, &[wal("cpu", 100)]).unwrap();
    let row = CallerRow {
        ts: 1,
        blob: b"caller row".to_vec(),
    };
    db.insert_caller_rows(a, "events", &[row]).unwrap();
    drop(db);
    let src = Archive::open(&path).unwrap();
    let reads = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let seen = reads.clone();
    let _h = hook(move |_, _, seq| seen.borrow_mut().push(seq));
    src.snapshot_into(&d.path().join("a.dendro")).unwrap();
    let reads = reads.borrow().clone();
    assert_eq!(reads.len(), 6, "every blob read ahead: {reads:?}");
    assert!(reads.windows(2).all(|w| w[0] <= w[1]), "{reads:?}");
    assert!(reads[0] < reads[1] && reads[1] < reads[2], "{reads:?}");
}

/// The read-ahead gives a blob's bytes only for the reference it read
/// them for: a reference at the same offset with another length is read
/// from the file and checked there. An empty blob and the blob after it
/// have one offset, so the offset alone does not name a blob.
#[test]
fn the_read_ahead_answers_only_the_reference_it_read() {
    let (_d, path) = tmp();
    let mut db = ArchiveMut::create_with_layout(&path, regions()).unwrap();
    let id = db.insert_source(&meta(0)).unwrap();
    let seg = SegmentMeta {
        rows: 1,
        first_ts: 1,
        last_ts: 2,
    };
    db.insert_segment(id, "cpu", 0, &seg, b"0123456789")
        .unwrap();
    drop(db);
    let src = Archive::open(&path).unwrap();
    let r = {
        let state = src.state.borrow();
        let s = state.catalog().sources.values().next().unwrap();
        s.streams.values().next().unwrap().segments[&0].data
    };
    src.read_snapshot(|s| {
        s.prefetch(vec![r])?;
        let other = Ref {
            len: r.len - 1,
            ..r
        };
        assert!(s.take_prefetched(other).is_none());
        assert_eq!(s.take_prefetched(r).as_deref(), Some(&b"0123456789"[..]));
        Ok(())
    })
    .unwrap();
}

/// Copies of a file that holds moved segment blobs, carried caller rows
/// and carried documents hold the contents of the file before those
/// operations: `snapshot_into`, `serialize`, and `copy_sources_into` for
/// both destination layouts.
#[test]
fn copies_of_a_cleaned_file_hold_the_contents_of_the_uncleaned_one() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("src.dendro");
    let w = record_with(&path, regions(), 4 << 10, true);
    let want = contents(&Archive::open(&path).unwrap());
    let c = with_writer(&w, |w| w.catalog().clone());
    with_writer(&w, |w| {
        for round in 0..3 {
            for (&sid, s) in &c.sources {
                for (&stid, st) in &s.streams {
                    let list: Vec<_> = st
                        .segments
                        .iter()
                        .filter(|(q, _)| **q % 3 != round)
                        .flat_map(|(&q, g)| {
                            let index = g.index.map(|_| (sid, stid, q, 1u8));
                            [Some((sid, stid, q, 0u8)), index].into_iter().flatten()
                        })
                        .collect();
                    w.move_blobs(&list).unwrap();
                }
                w.carry_caller_rows(sid, "events", if round == 0 { 5 } else { i64::MAX })
                    .unwrap();
            }
            for doc in &c.documents {
                if doc.content.is_some() {
                    w.carry_document(&doc.uuid).unwrap();
                }
            }
            if round < 2 {
                w.force_region_change();
            }
        }
    });
    let src = Archive::open(&path).unwrap();
    let colds = vector(&std::fs::read(&path).unwrap())
        .headers()
        .filter(|h| h.role == Role::Cold)
        .count();
    assert!(colds > 0, "no cold region: nothing moved");
    assert_eq!(contents(&src), want, "the source itself");
    let snap = d.path().join("snap.dendro");
    src.snapshot_into(&snap).unwrap();
    let ser = d.path().join("ser.dendro");
    std::fs::write(&ser, src.serialize().unwrap()).unwrap();
    for (what, p) in [("snapshot_into", &snap), ("serialize", &ser)] {
        let db = Archive::open(p).unwrap();
        assert_eq!(contents(&db), want, "{what}");
        let rep = db.verify(Depth::Full).unwrap();
        assert!(rep.problems.is_empty(), "{what}: {:?}", rep.problems);
        drop(ArchiveMut::open_with_layout(p, regions()).unwrap());
    }
    for (i, to) in layouts().into_iter().enumerate() {
        let dst = d.path().join(format!("dst{i}.dendro"));
        let mut db = ArchiveMut::create_with_layout(&dst, to).unwrap();
        db.transaction(|tx| {
            crate::rewrite::copy_sources_into(
                &src,
                tx,
                &crate::rewrite::CopySpec::everything(),
                &Never,
            )
        })
        .unwrap();
        drop(db);
        let db = Archive::open(&dst).unwrap();
        assert_eq!(copied(&contents(&db)), copied(&want), "{to:?}");
        assert!(db.verify(Depth::Full).unwrap().problems.is_empty());
    }
}

/// An empty blob has the offset of the blob after it. The read-ahead
/// passes over empty blobs, so ten caller rows of 50 bytes, each after an
/// empty one, are all read ahead.
#[test]
fn the_read_ahead_holds_the_blob_after_an_empty_one() {
    let (_d, path) = tmp();
    let mut db = ArchiveMut::create_with_layout(&path, regions()).unwrap();
    let id = db.insert_source(&meta(0)).unwrap();
    let rows: Vec<_> = (0..20)
        .map(|t| CallerRow {
            ts: t,
            blob: vec![t as u8; if t % 2 == 0 { 0 } else { 50 }],
        })
        .collect();
    db.insert_caller_rows(id, "events", &rows).unwrap();
    drop(db);
    let src = Archive::open(&path).unwrap();
    let refs = src.copy_refs(&|_, _| true, i64::MIN, i64::MAX).unwrap();
    assert_eq!(refs.iter().filter(|r| r.len == 0).count(), 10);
    src.read_snapshot(|s| {
        s.prefetch(refs.clone())?;
        let held = refs
            .iter()
            .filter(|r| r.len > 0 && s.take_prefetched(**r).is_some())
            .count();
        assert_eq!(held, 10, "blobs of 50 bytes held ahead");
        Ok(())
    })
    .unwrap();
}

/// An empty caller row and the segment after it in one commit have one
/// offset: the read-ahead's reference check keeps the segment's bytes
/// from reading as the empty row's, or the reverse, in a sound file.
#[test]
fn the_read_ahead_tells_an_empty_blob_from_the_blob_after_it() {
    let (d, path) = tmp();
    let mut db = ArchiveMut::create_with_layout(&path, regions()).unwrap();
    let id = db.insert_source(&meta(0)).unwrap();
    let seg = SegmentMeta {
        rows: 1,
        first_ts: 1,
        last_ts: 2,
    };
    db.transaction(|tx| {
        tx.insert_caller_rows(
            id,
            "events",
            &[CallerRow {
                ts: 1,
                blob: vec![],
            }],
        )?;
        tx.insert_segment(id, "cpu", 0, &seg, b"segment bytes")
    })
    .unwrap();
    drop(db);
    let src = Archive::open(&path).unwrap();
    let want = contents(&src);
    let snap = d.path().join("snap.dendro");
    src.snapshot_into(&snap).unwrap();
    assert_eq!(contents(&Archive::open(&snap).unwrap()), want);
    let ser = Archive::open_bytes(src.serialize().unwrap()).unwrap();
    assert_eq!(contents(&ser), want);
}

/// Each stream's name, segment count and live-row count, sorted.
fn streams_of(db: &Archive) -> Vec<(String, usize, usize)> {
    let c = db.state.borrow().catalog().clone();
    let mut out: Vec<_> = c
        .sources
        .values()
        .flat_map(|s| s.streams.values())
        .map(|s| (s.name.clone(), s.segments.len(), s.live.len()))
        .collect();
    out.sort();
    out
}

/// §R9: a writer drops the segments of one of three regions, frees the
/// region and reuses it after the `at`th blob a `snapshot_into` reads
/// ahead, for each blob, each region, and read-aheads of 60 bytes (one
/// blob at a time, read again in the copy's own reads) and of everything.
/// The copy either restarts and holds the file as it is after the change,
/// or never meets the freed region and holds the file as it was; it is
/// whole in both.
#[test]
fn a_copy_meets_a_freed_region_at_each_blob_it_reads() {
    use super::copy_read::set_prefetch_limit;
    let mut restarted = 0;
    for budget in [Some(60u64), None] {
        for at in 1..=7usize {
            for victim in 0..3u32 {
                let (d, path) = tmp();
                let mut db = ArchiveMut::create_with_layout(&path, regions()).unwrap();
                // Each region holds the stream the test frees: no
                // cleaning moves it.
                with_writer(&db, |w| w.set_cleaning_here(false));
                let id = db.insert_source(&meta(0)).unwrap();
                for k in 0..3u8 {
                    for q in 0..2u64 {
                        let m = SegmentMeta {
                            rows: 1,
                            first_ts: q as i64 * 5,
                            last_ts: q as i64 * 5 + 1,
                        };
                        db.insert_segment(id, &format!("o{k}"), q, &m, &[k; 40])
                            .unwrap();
                    }
                    with_writer(&db, |w| w.force_region_change());
                }
                db.insert_wal_rows(id, &[wal("cpu", 100)]).unwrap();
                let src = Archive::open(&path).unwrap();
                let mut held = Some(db);
                let _h = hook(move |_, n, _| {
                    if n < at {
                        return;
                    }
                    let Some(mut db) = held.take() else {
                        return;
                    };
                    let stream = format!("o{victim}");
                    db.transaction(|tx| {
                        tx.delete_segment(id, &stream, 0)?;
                        tx.delete_segment(id, &stream, 1)
                    })
                    .unwrap();
                    with_writer(&db, |w| {
                        w.free_for_test(&[victim]);
                        w.force_region_change();
                    });
                    db.insert_wal_rows(id, &[wal("cpu", 200)]).unwrap();
                });
                set_prefetch_limit(budget);
                let before = streams_of(&src);
                let a = d.path().join("a.dendro");
                let r = src.snapshot_into(&a);
                set_prefetch_limit(None);
                let case = format!("budget {budget:?}, blob {at}, region {victim}");
                r.unwrap_or_else(|e| panic!("{case}: {e}"));
                let n = take_restarts();
                restarted += n;
                let c = Archive::open(&a).unwrap();
                let p = c.verify(Depth::Full).unwrap().problems;
                assert!(p.is_empty(), "{case}: {p:?}");
                if n > 0 {
                    let now = contents(&Archive::open(&path).unwrap());
                    assert!(contents(&c) == now, "{case}: not the file after the change");
                } else {
                    assert_eq!(streams_of(&c), before, "{case}");
                }
            }
        }
    }
    assert!(restarted > 10, "{restarted} restarts");
}
