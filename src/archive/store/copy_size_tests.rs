//! Copies of region files whose content strains a region (FORMAT-v6-regions
//! §R9): rows of one stream or one name over a region, an `Index` grown by
//! entries that cannot move into parts, and a seeded random comparison of
//! a source with its copies. The mutations each was seen to fail under are
//! in the regions journal's step 6 section.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::copy_tests::{contents, region_bytes_of, S};
use super::*;
use crate::archive::types::CallerRow;
use crate::archive::v6::writer::regions::{set_part_limits, RowOps, ROW_META_BYTES, ROW_OP_BYTES};
use crate::archive::{Depth, Faults, Layout, SegmentMeta, SourceMeta, WalRow};

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("src.dendro");
    (d, p)
}

fn rg(n: u64) -> Layout {
    Layout::Regions { region_bytes: n }
}

fn meta(n: usize, keys: usize, vlen: usize) -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), format!("s{n}"))]),
        metadata: (0..keys)
            .map(|i| (format!("k{i:04}"), "v".repeat(vlen)))
            .collect(),
        clock_anchor_wall_ns: 0,
    }
}

fn wal(stream: &str, ts: i64, n: usize) -> WalRow {
    WalRow {
        stream: stream.into(),
        ts,
        wall_offset: 0,
        row: vec![ts as u8; n],
    }
}

/// `copy`, a copy of the region file at `src` whose regions are `n`
/// bytes: a region file of `n`-byte regions with the source's contents,
/// that `verify` at `Depth::Full` accepts, that opens for writing and
/// takes a write, and whose own copy has its contents.
fn check_copy(src: &Archive, copy: &Path, n: u64) {
    let want = contents(src);
    let c = Archive::open(copy).unwrap();
    assert!(contents(&c) == want, "the copy's contents differ");
    let p = c.verify(Depth::Full).unwrap().problems;
    assert!(p.is_empty(), "{p:?}");
    assert_eq!(region_bytes_of(copy), Some(n));
    drop(c);
    let mut w = ArchiveMut::open_with_layout(copy, rg(n)).unwrap();
    let id = w.insert_source(&meta(99, 1, 1)).unwrap();
    w.insert_wal_rows(id, &[wal("z", 1, 10)]).unwrap();
    drop(w);
    let c = Archive::open(copy).unwrap();
    let p = c.verify(Depth::Full).unwrap().problems;
    assert!(p.is_empty(), "after a write: {p:?}");
    let again = PathBuf::from(format!("{}.again", copy.display()));
    c.snapshot_into(&again).unwrap();
    assert!(contents(&Archive::open(&again).unwrap()) == contents(&c));
}

/// `snapshot_into` and `serialize` of the region file at `path`, each
/// checked by [`check_copy`].
fn check_copies(path: &Path, n: u64) {
    let src = Archive::open(path).unwrap();
    let p = src.verify(Depth::Full).unwrap().problems;
    assert!(p.is_empty(), "the source: {p:?}");
    let a = path.with_extension("snapshot");
    src.snapshot_into(&a).unwrap();
    check_copy(&src, &a, n);
    let b = path.with_extension("serialized");
    std::fs::write(&b, src.serialize().unwrap()).unwrap();
    check_copy(&src, &b, n);
}

/// Into a region file, rows are grouped into operations of at most
/// [`ROW_OP_BYTES`], each row counted with [`ROW_META_BYTES`], unless one
/// row is larger; into a linear file, all in one, as before region files.
#[test]
fn row_ops_split_only_into_a_region_file() {
    let sizes = [100 << 10, 100 << 10, 100 << 10, 600 << 10, 1, 1];
    let groups = |regions| {
        let mut ops = RowOps::new(regions);
        let mut out: Vec<(Vec<usize>, usize)> = Vec::new();
        for (i, &n) in sizes.iter().enumerate() {
            out.extend(ops.add(i, n));
        }
        out.extend(ops.finish());
        out
    };
    assert_eq!(groups(false), [((0..6).collect(), sizes.iter().sum())]);
    let g = groups(true);
    assert_eq!(
        g.iter().map(|x| x.0.clone()).collect::<Vec<_>>(),
        [vec![0, 1], vec![2], vec![3], vec![4, 5]]
    );
    assert!(g
        .iter()
        .all(|(r, n)| r.len() == 1 || n + r.len() * ROW_META_BYTES <= ROW_OP_BYTES));
    // Empty rows: the meta alone ends an operation.
    let mut ops = RowOps::new(true);
    let per_op = ROW_OP_BYTES / ROW_META_BYTES;
    let full: Vec<_> = (0..per_op + 1).filter_map(|i| ops.add(i, 0)).collect();
    assert_eq!(full.len(), 1);
    assert_eq!(full[0].0.len(), per_op);
}

/// §R9: live rows of one stream that together exceed a region are copied,
/// in operations that each fit one.
#[test]
fn live_rows_of_one_stream_over_a_region_are_copied() {
    let (_d, path) = tmp();
    let mut db = ArchiveMut::create_with_layout(&path, rg(S)).unwrap();
    let id = db.insert_source(&meta(0, 1, 1)).unwrap();
    for i in 0..10 {
        db.insert_wal_rows(id, &[wal("cpu", i, 512 << 10)]).unwrap();
    }
    drop(db);
    check_copies(&path, S);
}

/// §R9: caller rows of one name that together exceed a region are
/// copied: 1,000 rows of 10 KiB at the default 8 MiB regions.
#[test]
fn caller_rows_of_one_name_over_a_region_are_copied() {
    let (_d, path) = tmp();
    let mut db = ArchiveMut::create_with_layout(&path, Layout::regions()).unwrap();
    let id = db.insert_source(&meta(0, 1, 1)).unwrap();
    for i in 0..1000 {
        let row = CallerRow {
            ts: i,
            blob: vec![i as u8; 10 << 10],
        };
        db.insert_caller_rows(id, "events", &[row]).unwrap();
    }
    drop(db);
    check_copies(&path, 8 << 20);
}

/// §R9: a commit that starts a region is sized beside the change's
/// `Index` as planned, not the newest one: 12,000 documents of 250 bytes,
/// which stay inline, then 30 of 100 KiB, at 4 MiB regions.
#[test]
fn a_copy_sizes_commits_beside_an_index_grown_by_documents() {
    for (n, body) in [(12_000usize, 250usize), (16_000, 150)] {
        let (_d, path) = tmp();
        let mut db = ArchiveMut::create_with_layout(&path, rg(S)).unwrap();
        for c in 0..n / 500 {
            db.transaction(|tx| {
                for i in 0..500 {
                    let doc = format!("\"{}\"", "x".repeat(body));
                    tx.put_document("view", &format!("doc{c}-{i}"), "v/1", &doc)?;
                }
                Ok(())
            })
            .unwrap();
        }
        for i in 0..30 {
            let doc = format!("\"{}\"", "y".repeat(100 << 10));
            db.put_document("view", &format!("big{i}"), "v/1", &doc)
                .unwrap();
        }
        drop(db);
        check_copies(&path, S);
    }
}

/// §R9: the same, with the `Index` grown by 120,000 clock offsets copied
/// before 12 segments of 300 KiB.
#[test]
fn a_copy_sizes_commits_beside_an_index_grown_by_clock_offsets() {
    let (_d, path) = tmp();
    let mut db = ArchiveMut::create_with_layout(&path, rg(S)).unwrap();
    let id = db.insert_source(&meta(0, 1, 1)).unwrap();
    for seq in 0..12u64 {
        let m = SegmentMeta {
            rows: 1,
            first_ts: seq as i64 * 10 + 1,
            last_ts: seq as i64 * 10 + 2,
        };
        db.insert_segment(id, "cpu", seq, &m, &vec![7u8; 300 << 10])
            .unwrap();
    }
    for c in 0..120i64 {
        db.transaction(|tx| {
            for i in 0..1000 {
                tx.insert_clock_offset(id, c * 1000 + i, i)?;
            }
            Ok(())
        })
        .unwrap();
    }
    drop(db);
    check_copies(&path, S);
}

/// A xorshift generator.
struct Rng(u64);

impl Rng {
    fn below(&mut self, m: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % m
    }
}

/// A region file at `path` written by `seed`'s random operations: sources
/// with metadata, segments up to most of a region (some with a caller
/// index), live rows, caller rows, documents, deletions and clock
/// offsets, with injected write failures when `faulty`. Operations the
/// writer refuses are left out. Returns the writer, open.
fn random_source(path: &Path, seed: u64, faulty: bool) -> ArchiveMut {
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let faults = Faults::new();
    let mut db = ArchiveMut::create_with_layout_and_faults(path, rg(S), &faults).unwrap();
    let mut ids = Vec::new();
    // Per source and stream: the next free `ts` and segment `seq`.
    let mut next: BTreeMap<(i64, u64), (i64, u64)> = BTreeMap::new();
    let mut segments: Vec<(i64, u64, u64)> = Vec::new();
    let mut caller_ts = 0i64;
    for step in 0..40 + r.below(120) {
        if ids.is_empty() || r.below(25) == 0 {
            let keys = r.below(60) as usize;
            if let Ok(id) = db.insert_source(&meta(ids.len(), keys, 200)) {
                ids.push(id);
            }
            continue;
        }
        let id = ids[r.below(ids.len() as u64) as usize];
        let st = r.below(3);
        let name = format!("st{st}");
        if faulty && r.below(12) == 0 {
            faults.fail_in(1 + r.below(6));
        }
        let e = next.entry((id, st)).or_insert((0, 0));
        let size = match r.below(10) {
            0 => (S - S / 4 - (200 << 10) - r.below(1 << 20)) as usize,
            1..=3 => r.below(600 << 10) as usize,
            _ => r.below(20 << 10) as usize,
        };
        let _ = match r.below(12) {
            0..=4 => {
                let m = SegmentMeta {
                    rows: 1,
                    first_ts: e.0 + 1,
                    last_ts: e.0 + 3,
                };
                let seq = e.1;
                let index = (r.below(2) == 0).then_some(&b"ix"[..]);
                let bytes = vec![step as u8; size + 1];
                let x = db.insert_segment_with_index(id, &name, seq, &m, &bytes, index);
                if x.is_ok() {
                    e.0 += 5;
                    e.1 += 1;
                    segments.push((id, st, seq));
                }
                x.map(drop)
            }
            5..=7 => {
                let k = 1 + r.below(8) as i64;
                let rows: Vec<_> = (0..k)
                    .map(|i| wal(&name, e.0 + 1 + i, size / k as usize))
                    .collect();
                let x = db.insert_wal_rows(id, &rows).map(drop);
                if x.is_ok() {
                    e.0 += k + 1;
                }
                x
            }
            8 => {
                caller_ts += 1;
                let row = CallerRow {
                    ts: caller_ts,
                    blob: vec![3; size],
                };
                db.insert_caller_rows(id, "ev", &[row]).map(drop)
            }
            9 => {
                let doc = format!("\"{}\"", "z".repeat(size.min(700 << 10)));
                db.put_document("v", &format!("d{}", r.below(5)), "v/1", &doc)
                    .map(drop)
            }
            10 if !segments.is_empty() => {
                let k = r.below(segments.len() as u64) as usize;
                let (i, s, q) = segments.swap_remove(k);
                db.transaction(|tx| tx.delete_segment(i, &format!("st{s}"), q))
                    .map(drop)
            }
            10 => Ok(()),
            _ => {
                caller_ts += 1;
                let n = r.below(500) as i64;
                db.transaction(|tx| {
                    for i in 0..n {
                        tx.insert_clock_offset(id, caller_ts * 1000 + i, i)?;
                    }
                    Ok(())
                })
            }
        };
        faults.clear();
    }
    db
}

/// §R9, against a random source: `snapshot_into` of a reader and of the
/// writer and `serialize` give copies with the source's contents that
/// `verify` at `Depth::Full` accepts; each copy opens for writing and
/// takes writes; and a copy of each copy has its contents. Every other
/// seed runs with small parts, so the copies' `Index`es need parts.
fn random_copies(faulty: bool, seeds: std::ops::Range<u64>) {
    for seed in seeds {
        let small = seed % 2 == 0;
        set_part_limits(small.then_some((8 << 10, 1 << 10)));
        let (d, path) = tmp();
        let db = random_source(&path, seed, faulty);
        let src = Archive::open(&path).unwrap();
        for k in 0..3 {
            let a = d.path().join(format!("a{k}"));
            let want = match k {
                0 => {
                    src.snapshot_into(&a).unwrap();
                    contents(&src)
                }
                1 => {
                    db.snapshot_into(&a).unwrap();
                    contents(&db)
                }
                _ => {
                    std::fs::write(&a, src.serialize().unwrap()).unwrap();
                    contents(&src)
                }
            };
            let c = Archive::open(&a).unwrap();
            assert!(contents(&c) == want, "seed {seed} copy {k}: contents");
            let p = c.verify(Depth::Full).unwrap().problems;
            assert!(p.is_empty(), "seed {seed} copy {k}: {p:?}");
            drop(c);
            let mut w = ArchiveMut::open_with_layout(&a, rg(S)).unwrap();
            let id = w.insert_source(&meta(77, 3, 3)).unwrap();
            for t in 0..10 {
                w.insert_wal_rows(id, &[wal("q", t, 600 << 10)]).unwrap();
            }
            drop(w);
            let c = Archive::open(&a).unwrap();
            let p = c.verify(Depth::Full).unwrap().problems;
            assert!(p.is_empty(), "seed {seed} copy {k} after writes: {p:?}");
            let b = d.path().join(format!("b{k}"));
            c.snapshot_into(&b).unwrap();
            let b = Archive::open(&b).unwrap();
            assert!(contents(&b) == contents(&c), "seed {seed} copy {k} again");
            let p = b.verify(Depth::Full).unwrap().problems;
            assert!(p.is_empty(), "seed {seed} copy {k} again: {p:?}");
        }
    }
    set_part_limits(None);
}

#[test]
fn random_sources_and_their_copies_hold_the_same_contents() {
    random_copies(false, 1..9);
}

#[test]
fn random_sources_written_with_failures_and_their_copies_agree() {
    random_copies(true, 101..109);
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

/// `copy_sources_into` into a region file is one commit, which must fit
/// one region: a copy of 6 MiB into 4 MiB regions is refused when it
/// commits, and leaves the destination's contents and bytes as they
/// were; the destination then takes writes and a smaller copy.
#[test]
fn copy_sources_into_a_region_file_over_a_region_is_refused_with_nothing_written() {
    let (d, path) = tmp();
    let mut db = ArchiveMut::create_with_layout(&path, rg(S)).unwrap();
    let id = db.insert_source(&meta(0, 1, 1)).unwrap();
    for seq in 0..12u64 {
        let m = SegmentMeta {
            rows: 1,
            first_ts: seq as i64 * 10 + 1,
            last_ts: seq as i64 * 10 + 2,
        };
        db.insert_segment(id, "cpu", seq, &m, &vec![7u8; 500 << 10])
            .unwrap();
    }
    drop(db);
    let src = Archive::open(&path).unwrap();
    let dst = d.path().join("dst.dendro");
    let mut out = ArchiveMut::create_with_layout(&dst, rg(S)).unwrap();
    let o = out.insert_source(&meta(5, 1, 1)).unwrap();
    out.insert_wal_rows(o, &[wal("a", 1, 10)]).unwrap();
    let before = contents(&out);
    let bytes = std::fs::read(&dst).unwrap();
    let everything = crate::rewrite::CopySpec::everything();
    let e = out
        .transaction(|tx| crate::rewrite::copy_sources_into(&src, tx, &everything, &Never))
        .unwrap_err();
    assert!(e.to_string().contains("does not fit a region"), "{e}");
    assert_eq!(contents(&out), before);
    assert!(std::fs::read(&dst).unwrap() == bytes, "bytes written");
    out.insert_wal_rows(o, &[wal("a", 2, 10)]).unwrap();
    let spec = crate::rewrite::CopySpec {
        start: 0,
        end: 30,
        ..crate::rewrite::CopySpec::everything()
    };
    let n = out
        .transaction(|tx| crate::rewrite::copy_sources_into(&src, tx, &spec, &Never))
        .unwrap();
    assert_eq!(n, 1);
    drop(out);
    let p = Archive::open(&dst)
        .unwrap()
        .verify(Depth::Full)
        .unwrap()
        .problems;
    assert!(p.is_empty(), "{p:?}");
}

/// The limit §R9 states: a segment of nearly a region, written beside a
/// small `Index`, cannot be copied once 20,000 clock offsets, which stay
/// inline and are copied before segments, have grown the `Index`. The
/// copy is refused and writes no file.
#[test]
fn a_segment_that_fit_only_beside_a_small_index_is_not_copied() {
    let (d, path) = tmp();
    let mut db = ArchiveMut::create_with_layout(&path, rg(S)).unwrap();
    let id = db.insert_source(&meta(0, 1, 1)).unwrap();
    let m = SegmentMeta {
        rows: 1,
        first_ts: 1,
        last_ts: 2,
    };
    db.insert_segment(id, "cpu", 0, &m, &vec![7u8; S as usize - (100 << 10)])
        .unwrap();
    for c in 0..20i64 {
        db.transaction(|tx| {
            for i in 0..1000 {
                tx.insert_clock_offset(id, c * 1000 + i, i)?;
            }
            Ok(())
        })
        .unwrap();
    }
    drop(db);
    let src = Archive::open(&path).unwrap();
    assert!(src.verify(Depth::Full).unwrap().problems.is_empty());
    let a = d.path().join("a.dendro");
    let e = src.snapshot_into(&a).unwrap_err();
    assert!(e.to_string().contains("does not fit a region"), "{e}");
    assert!(!a.exists());
    let e = src.serialize().unwrap_err();
    assert!(e.to_string().contains("does not fit a region"), "{e}");
}

/// `serialize` of a region file is whole regions: an empty file of 128 MiB
/// regions serializes to the first region's offset and one region.
#[test]
fn serialize_of_an_empty_region_file_is_one_region() {
    let (_d, path) = tmp();
    let db = ArchiveMut::create_with_layout(&path, rg(128 << 20)).unwrap();
    assert_eq!(db.serialize().unwrap().len(), 134_221_824);
}

/// `snapshot_into` and `serialize` of the region file at `path`, each a
/// region file of `n`-byte regions with the source's contents that opens
/// for writing: [`check_copies`] less its `verify` and second copy, for
/// sources of many rows.
fn check_row_copies(path: &Path, n: u64) {
    let src = Archive::open(path).unwrap();
    let want = contents(&src);
    let a = path.with_extension("snapshot");
    src.snapshot_into(&a).unwrap();
    let b = path.with_extension("serialized");
    std::fs::write(&b, src.serialize().unwrap()).unwrap();
    for c in [a, b] {
        assert_eq!(region_bytes_of(&c), Some(n));
        assert!(contents(&Archive::open(&c).unwrap()) == want);
        drop(ArchiveMut::open_with_layout(&c, rg(n)).unwrap());
    }
}

/// A region file of `n`-byte regions at `path` with `rows` caller rows of
/// one name, each of `blob` bytes, committed 1,000 at a time.
fn caller_rows_file(path: &Path, n: u64, rows: usize, blob: usize) {
    let mut db = ArchiveMut::create_with_layout(path, rg(n)).unwrap();
    let id = db.insert_source(&meta(0, 1, 1)).unwrap();
    for c in 0..rows.div_ceil(1000) {
        let r: Vec<_> = (c * 1000..rows.min(c * 1000 + 1000))
            .map(|i| CallerRow {
                ts: i as i64,
                blob: vec![7; blob],
            })
            .collect();
        db.insert_caller_rows(id, "events", &r).unwrap();
    }
}

/// §R9: a row operation counts each row's meta, not only its blob.
/// 200,000 empty caller rows of one name take 24 bytes each in their
/// operation, 4.8 MB, more than a 4 MiB region; they are copied.
#[test]
fn empty_caller_rows_whose_meta_exceeds_a_region_are_copied() {
    let (_d, path) = tmp();
    caller_rows_file(&path, S, 200_000, 0);
    check_row_copies(&path, S);
}

/// The same with one-byte caller rows, 25 bytes each in their operation.
#[test]
fn one_byte_caller_rows_whose_meta_exceeds_a_region_are_copied() {
    let (_d, path) = tmp();
    caller_rows_file(&path, S, 180_000, 1);
    check_row_copies(&path, S);
}

/// The same with one-byte live rows of one stream: 37 bytes each in their
/// operation, 4.4 MB for 120,000, at 4 MiB regions.
#[test]
fn one_byte_live_rows_whose_meta_exceeds_a_region_are_copied() {
    let (_d, path) = tmp();
    let mut db = ArchiveMut::create_with_layout(&path, rg(S)).unwrap();
    let id = db.insert_source(&meta(0, 1, 1)).unwrap();
    for c in 0..120 {
        let r: Vec<_> = (0..1000).map(|i| wal("cpu", c * 1000 + i, 1)).collect();
        db.insert_wal_rows(id, &r).unwrap();
    }
    drop(db);
    check_row_copies(&path, S);
}

/// Conversion counts row meta as copies do: a v5 file with 200,000 empty
/// caller rows of one name converts to 4 MiB regions with its rows.
#[cfg(feature = "read-v5")]
#[test]
fn a_v5_file_of_empty_caller_rows_whose_meta_exceeds_a_region_converts() {
    let (_d, path) = tmp();
    let id = {
        let mut db = crate::archive::sqlite::ArchiveMut::create(&path).unwrap();
        let id = db.insert_source(&meta(0, 1, 1)).unwrap();
        for c in 0..200 {
            let r: Vec<_> = (0..1000)
                .map(|i| CallerRow {
                    ts: c * 1000 + i,
                    blob: vec![],
                })
                .collect();
            db.insert_caller_rows(id, "events", &r).unwrap();
        }
        id
    };
    drop(ArchiveMut::open_with_layout(&path, rg(S)).unwrap());
    assert_eq!(region_bytes_of(&path), Some(S));
    let db = Archive::open(&path).unwrap();
    let rows = db
        .read_caller_rows(id, "events", i64::MIN, i64::MAX)
        .unwrap();
    assert_eq!(rows.len(), 200_000);
    assert!(db.verify(Depth::Full).unwrap().problems.is_empty());
}

/// 245,000 clock offsets, 25 bytes of meta each, committed 1,000 at a
/// time: the copy's commits fill a region to within one operation, so its
/// room must leave out the marker and, for a batch, the slack for the new
/// region's `Index` entry.
#[test]
fn small_operations_fill_a_region_to_the_brim() {
    let (_d, path) = tmp();
    let mut db = ArchiveMut::create_with_layout(&path, rg(S)).unwrap();
    let id = db.insert_source(&meta(0, 1, 1)).unwrap();
    for c in 0..245i64 {
        db.transaction(|tx| {
            for i in 0..1000 {
                tx.insert_clock_offset(id, c * 1000 + i, i)?;
            }
            Ok(())
        })
        .unwrap();
    }
    drop(db);
    check_row_copies(&path, S);
}

/// `n` clock offsets of the source `id`, committed 1,000 at a time. They
/// stay inline in the `Index`, and a copy writes them before any row.
fn clock_offsets(db: &mut ArchiveMut, id: i64, n: i64) {
    for c in 0..n / 1000 {
        db.transaction(|tx| {
            for i in 0..1000 {
                tx.insert_clock_offset(id, c * 1000 + i, i)?;
            }
            Ok(())
        })
        .unwrap();
    }
}

/// A region file of 4 MiB regions at `path` with 250,000 clock offsets,
/// which grow the `Index` to nearly 4 MiB less 256 KiB, then 600 rows of
/// 1 KiB, each in its own commit: live rows of one stream, or caller rows
/// of one name.
fn small_rows_beside_a_large_index(path: &Path, live: bool) {
    let mut db = ArchiveMut::create_with_layout(path, rg(S)).unwrap();
    let id = db.insert_source(&meta(0, 1, 1)).unwrap();
    clock_offsets(&mut db, id, 250_000);
    for t in 0..600 {
        if live {
            db.insert_wal_rows(id, &[wal("cpu", t, 1000)]).unwrap();
        } else {
            // Rows share a `ts`, so the copy's order of the halves shows.
            let row = CallerRow {
                ts: t / 100,
                blob: vec![t as u8; 1000],
            };
            db.insert_caller_rows(id, "events", &[row]).unwrap();
        }
    }
}

/// §R9: the source took each row in its own commit; a copy whose row
/// operation of 256 KiB does not fit the room beside the `Index` writes
/// the rows in smaller operations. Live rows.
#[test]
fn small_live_rows_beside_a_large_index_are_copied() {
    let (_d, path) = tmp();
    small_rows_beside_a_large_index(&path, true);
    check_copies(&path, S);
}

/// The same with caller rows.
#[test]
fn small_caller_rows_beside_a_large_index_are_copied() {
    let (_d, path) = tmp();
    small_rows_beside_a_large_index(&path, false);
    check_copies(&path, S);
}

/// The limit §R9 states for rows: one live row of nearly a region,
/// written beside a small `Index`, cannot be copied once 20,000 clock
/// offsets have grown the `Index`, since one row is not split. The copy
/// is refused and leaves no file, not even its temporary one.
#[test]
fn a_row_that_fit_only_beside_a_small_index_is_not_copied() {
    let (d, path) = tmp();
    let mut db = ArchiveMut::create_with_layout(&path, rg(S)).unwrap();
    let id = db.insert_source(&meta(0, 1, 1)).unwrap();
    db.insert_wal_rows(id, &[wal("cpu", 1, S as usize - (200 << 10))])
        .unwrap();
    clock_offsets(&mut db, id, 20_000);
    drop(db);
    let src = Archive::open(&path).unwrap();
    assert!(src.verify(Depth::Full).unwrap().problems.is_empty());
    let a = d.path().join("a.dendro");
    let e = src.snapshot_into(&a).unwrap_err();
    assert!(e.to_string().contains("does not fit a region"), "{e}");
    let left: Vec<_> = std::fs::read_dir(d.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["src.dendro"], "the copy left a file");
    let e = src.serialize().unwrap_err();
    assert!(e.to_string().contains("does not fit a region"), "{e}");
}

/// §R9: caller rows under a name of nearly 2 MiB, which both the `Index`
/// and the rows' operation hold: the operation is written in parts small
/// enough for the room the `Index` leaves.
#[test]
fn caller_rows_under_a_long_name_are_copied() {
    let (_d, path) = tmp();
    let mut db = ArchiveMut::create_with_layout(&path, rg(S)).unwrap();
    let id = db.insert_source(&meta(0, 1, 1)).unwrap();
    let name = "n".repeat((2 << 20) - (50 << 10));
    for t in 0..600 {
        let row = CallerRow {
            ts: t,
            blob: vec![t as u8; 1000],
        };
        db.insert_caller_rows(id, &name, &[row]).unwrap();
    }
    drop(db);
    check_copies(&path, S);
}

/// Conversion writes rows as copies do: a v5 file with 600 caller rows of
/// 1 KiB after 250,000 clock offsets converts to 4 MiB regions with its
/// rows.
#[cfg(feature = "read-v5")]
#[test]
fn a_v5_file_of_small_rows_beside_a_large_index_converts() {
    let (_d, path) = tmp();
    let id = {
        let mut db = crate::archive::sqlite::ArchiveMut::create(&path).unwrap();
        let id = db.insert_source(&meta(0, 1, 1)).unwrap();
        for c in 0..250i64 {
            db.transaction(|tx| {
                for i in 0..1000 {
                    tx.insert_clock_offset(id, c * 1000 + i, i)?;
                }
                Ok(())
            })
            .unwrap();
        }
        let r: Vec<_> = (0..600)
            .map(|t| CallerRow {
                ts: t,
                blob: vec![t as u8; 1000],
            })
            .collect();
        db.insert_caller_rows(id, "events", &r).unwrap();
        id
    };
    drop(ArchiveMut::open_with_layout(&path, rg(S)).unwrap());
    assert_eq!(region_bytes_of(&path), Some(S));
    let db = Archive::open(&path).unwrap();
    let rows = db
        .read_caller_rows(id, "events", i64::MIN, i64::MAX)
        .unwrap();
    assert_eq!(rows.len(), 600);
    assert!(rows
        .iter()
        .enumerate()
        .all(|(t, r)| r.ts == t as i64 && r.blob == vec![t as u8; 1000]));
    assert!(db.verify(Depth::Full).unwrap().problems.is_empty());
}
