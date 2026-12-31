//! The region primitives and the open of a region file
//! (FORMAT-v6-regions), on files the test writer builds.

use super::testing::RegionFixture;
use super::*;
use crate::archive::Archive;
use crate::error::Error;

const S: u64 = MIN_REGION_BYTES;

fn rows(db: &Archive) -> Vec<(i64, Vec<u8>)> {
    db.live_wal(1, "s")
        .unwrap()
        .into_iter()
        .map(|r| (r.ts, r.row))
        .collect()
}

fn with_rows(n: i64) -> RegionFixture {
    let mut f = RegionFixture::create(S);
    let s = f.add_source("src");
    assert_eq!(s, 1);
    let st = f.define_stream(s, "s");
    assert_eq!(st, 1);
    for ts in 1..=n {
        f.wal_row(s, st, ts, &ts.to_le_bytes());
    }
    f
}

#[test]
fn a_new_region_file_opens_empty() {
    let f = RegionFixture::create(S);
    let db = Archive::open_bytes(f.bytes().to_vec()).unwrap();
    assert!(db.read_sources().unwrap().is_empty());
}

#[test]
fn rows_in_one_region_read_back() {
    let f = with_rows(3);
    let db = Archive::open_bytes(f.bytes().to_vec()).unwrap();
    assert_eq!(
        rows(&db),
        (1..=3)
            .map(|t: i64| (t, t.to_le_bytes().to_vec()))
            .collect::<Vec<_>>()
    );
}

#[test]
fn rows_across_region_changes_read_back() {
    let mut f = with_rows(2);
    f.change_region();
    f.wal_row(1, 1, 3, b"three");
    f.change_region();
    f.wal_row(1, 1, 4, b"four");
    let db = Archive::open_bytes(f.bytes().to_vec()).unwrap();
    let got: Vec<i64> = rows(&db).into_iter().map(|r| r.0).collect();
    assert_eq!(got, vec![1, 2, 3, 4]);
    assert_eq!(rows(&db)[2].1, b"three");
}

#[test]
fn a_header_round_trips() {
    let h = RegionHeader {
        seq: 7,
        nonce: 99,
        position: 3,
        file_uuid: [1; 16],
        role: Role::Head,
        head_seq: 7,
        prev: Some(Prev {
            seq: 6,
            end: 12345,
            abandoned: true,
            first_number: 40,
        }),
    };
    assert_eq!(RegionHeader::decode_meta(&h.encode_meta()).unwrap(), h);
    let cold = RegionHeader {
        role: Role::Cold,
        prev: None,
        ..h
    };
    assert_eq!(
        RegionHeader::decode_meta(&cold.encode_meta()).unwrap(),
        cold
    );
    let tomb = RegionHeader {
        role: Role::Tombstone,
        prev: None,
        seq: 9,
        ..h
    };
    assert_eq!(
        RegionHeader::decode_meta(&tomb.encode_meta()).unwrap(),
        tomb
    );
}

#[test]
fn a_file_with_no_head_region_is_corrupt() {
    let mut f = RegionFixture::create(S);
    let start = f.region_start(0) as usize;
    f.bytes_mut()[start + 10] ^= 1;
    let e = Archive::open_bytes(f.bytes().to_vec()).unwrap_err();
    assert!(matches!(e, Error::Corrupt { .. }), "{e:?}");
}

// --- The compact region images the fuzz targets take (fuzz/src/lib.rs,
// `region_pieces`): the tag, a byte for the region count, the file's first
// 256 bytes, then per region its first 256 bytes and its log from 4,096
// on, in parts of equal length. ---

const PIECE: usize = 256;

fn used_log(image: &[u8], p: usize) -> usize {
    let start = FIRST_REGION as usize + p * S as usize + HEADER_BLOCK as usize;
    let end = (FIRST_REGION as usize + (p + 1) * S as usize).min(image.len());
    let log = &image[start.min(end)..end];
    log.iter()
        .rposition(|&b| b != 0)
        .map_or(0, |i| (i + 1).next_multiple_of(8))
}

/// The compact form of a region image of 1 to 4 regions.
fn compact(image: &[u8]) -> Vec<u8> {
    let n = (image.len() - FIRST_REGION as usize) / S as usize;
    assert!((1..=4).contains(&n));
    let log = (0..n).map(|p| used_log(image, p)).max().unwrap();
    let mut out = b"RGNS".to_vec();
    out.push((n - 1) as u8);
    out.extend_from_slice(&image[..PIECE]);
    for p in 0..n {
        let start = FIRST_REGION as usize + p * S as usize;
        out.extend_from_slice(&image[start..start + PIECE]);
        let log_at = start + HEADER_BLOCK as usize;
        out.extend_from_slice(&image[log_at..log_at + log]);
    }
    out
}

/// The image a compact form stands for, as `fuzz/src/lib.rs` expands it.
fn expand(data: &[u8]) -> Vec<u8> {
    let rest = data.strip_prefix(b"RGNS").unwrap();
    let n = usize::from(rest[0] % 4) + 1;
    let rest = &rest[1..];
    let mut out = vec![0u8; FIRST_REGION as usize + n * S as usize];
    out[..PIECE].copy_from_slice(&rest[..PIECE]);
    let rest = &rest[PIECE..];
    let part = rest.len() / n;
    for p in 0..n {
        let bytes = &rest[p * part..(p + 1) * part];
        let start = FIRST_REGION as usize + p * S as usize;
        let (h, log) = bytes.split_at(bytes.len().min(PIECE));
        out[start..start + h.len()].copy_from_slice(h);
        let at = start + HEADER_BLOCK as usize;
        out[at..at + log.len()].copy_from_slice(log);
    }
    out
}

/// Region files for the fuzz targets' seeds, each small enough in compact
/// form for their 16 KiB input limit.
fn fuzz_seeds() -> Vec<(&'static str, RegionFixture)> {
    let mut out = Vec::new();
    let mut f = with_rows(5);
    f.close();
    out.push(("one-region-closed", f));
    let mut f = with_rows(3);
    f.change_region();
    f.wal_row(1, 1, 4, b"four");
    f.index();
    f.wal_row(1, 1, 5, b"five");
    out.push(("two-regions", f));
    let mut f = with_rows(2);
    f.segment(1, 1, 1, 4, 1, 4, b"segment");
    f.begin_change(false);
    out.push(("change-in-progress", f));
    let mut f = with_rows(2);
    f.wal_row_unsynced(1, 1, 3, b"three");
    let m = f.marker();
    f.wal_row(1, 1, 4, b"four");
    f.bytes_mut()[m as usize + 50] ^= 1;
    f.cold_region(&[b"cold blob"]);
    out.push(("lost-marker-and-cold", f));
    let mut f = with_rows(2);
    f.wal_row_failed(1, 1, 3, b"three");
    f.change_region();
    f.wal_row(1, 1, 4, b"four");
    f.retire_rows(1, 1, 2);
    f.change_region();
    out.push(("failed-commit-and-changes", f));
    // A tombstone at position 0, a held position, and a change retried at
    // another position, in progress.
    let mut f = with_rows(2);
    f.retire_rows(1, 1, 2);
    f.change_region();
    f.wal_row(1, 1, 3, b"three");
    f.change_region();
    f.free(0);
    f.begin_change(true);
    f.begin_change(true);
    out.push(("tombstone-and-held", f));
    // `Index` parts (§R3.1): a metadata part and a `Segments` part in a
    // cold region, named by an `Index`; then a dropped and a replaced
    // segment, a patched key, and an `Index` stating them with `dead`
    // bits and `removed`.
    let mut f = RegionFixture::create(S);
    let s = f.add_source_with_metadata("src", &[("a", "1"), ("b", "2")]);
    let st = f.define_stream(s, "s");
    for seq in 1..=3u64 {
        f.segment(s, st, seq, 1, seq as i64, seq as i64, b"seg");
    }
    f.wal_row(s, st, 10, b"row");
    f.move_segments_to_part(s);
    f.move_metadata_to_part(s);
    f.index();
    out.push(("parts", f.clone()));
    f.drop_segment(s, st, 1);
    f.drop_segment(s, st, 2);
    f.segment(s, st, 2, 2, 2, 2, b"seg again");
    f.patch_metadata(s, &[("c", "3")], &["a"]);
    f.index();
    f.wal_row(s, st, 11, b"row");
    out.push(("parts-dead", f.clone()));
    f.change_region();
    f.wal_row(s, st, 12, b"row");
    out.push(("parts-region-change", f));
    // A part whose dead entries name segments in a head region since
    // freed (§R7.2): segments 1 and 2 in region 0, a region change,
    // segment 3, all three moved to a part, 1 and 2 dropped, an `Index`
    // with their `dead` bits, a region change, and region 0 freed.
    let mut f = RegionFixture::create(S);
    let s = f.add_source("src");
    let st = f.define_stream(s, "s");
    f.segment(s, st, 1, 1, 1, 1, b"one");
    f.segment(s, st, 2, 1, 2, 2, b"two");
    let a = f.head_position();
    f.change_region();
    f.segment(s, st, 3, 1, 3, 3, b"three");
    f.move_segments_to_part(s);
    f.index();
    f.drop_segment(s, st, 1);
    f.drop_segment(s, st, 2);
    f.index();
    f.change_region();
    f.free(a);
    f.wal_row(s, st, 10, b"row");
    out.push(("parts-dead-freed", f));
    out
}

#[test]
fn a_compact_region_image_reads_as_the_file() {
    for (name, f) in fuzz_seeds() {
        let c = compact(f.bytes());
        assert!(c.len() <= 16384, "{name}: {} bytes", c.len());
        let full = Archive::open_bytes(f.bytes().to_vec()).unwrap();
        let back = Archive::open_bytes(expand(&c)).unwrap();
        assert_eq!(rows(&full), rows(&back), "{name}");
        assert_eq!(
            full.read_sources().unwrap(),
            back.read_sources().unwrap(),
            "{name}"
        );
    }
}

/// Write the compact seeds to `fuzz/seeds/regions/`. Run by hand after a
/// change to the region layout:
/// `cargo test --lib write_region_fuzz_seeds -- --ignored`.
#[test]
#[ignore]
fn write_region_fuzz_seeds() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/regions");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, f) in fuzz_seeds() {
        std::fs::write(dir.join(format!("{name}.bin")), compact(f.bytes())).unwrap();
    }
}

/// A file whose header gives a `region_bytes` the format does not allow
/// is damaged, though its regions are otherwise whole.
#[test]
fn a_region_size_out_of_range_is_corrupt() {
    for bad in [3 << 20, (5 << 20) + 4096] {
        let mut w = super::testing::RegionWriter::create(bad, [4; 16]);
        w.change_region(false);
        let e = Archive::open_bytes(w.bytes).unwrap_err();
        assert!(matches!(e, Error::Corrupt { .. }), "{bad}: {e:?}");
    }
    // The control: a size the format allows.
    let mut w = super::testing::RegionWriter::create(5 << 20, [4; 16]);
    w.change_region(false);
    Archive::open_bytes(w.bytes).unwrap();
}

/// Bit 0 set and no `region_bytes` after `created_by`: damage, not a
/// feature this build lacks.
#[test]
fn bit_0_without_region_bytes_is_corrupt() {
    use crate::archive::v6::record::{encode, HeaderMeta, Kind, MAGIC};
    let header = HeaderMeta {
        format_version: 6,
        file_uuid: [3; 16],
        rebased_from: None,
        lineage_uuid: [3; 16],
        generation: 0,
        created_wall_ns: 0,
        created_by: String::new(),
        region_bytes: None,
    };
    let mut meta = header.encode();
    meta[2] = 1;
    let mut b = MAGIC.to_vec();
    b.extend(encode(Kind::Header as u8, 0, 0, &meta, &[]));
    let e = Archive::open_bytes(b).unwrap_err();
    assert!(matches!(e, Error::Corrupt { .. }), "{e:?}");
}

/// A record written under one region's seed does not check under
/// another's (§R2.3): two `seq`s, or one `seq` with two nonces.
#[test]
fn a_record_checks_only_under_its_own_seed() {
    use crate::archive::v6::record::{encode_seeded, read_framed};
    struct Seeded<'a>(&'a [u8], u32);
    impl ReadAt for Seeded<'_> {
        fn len_now(&self) -> std::io::Result<u64> {
            Ok(self.0.len() as u64)
        }
        fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
            self.0.read_exact_at(buf, offset)
        }
        fn crc_seed(&self, _: u64) -> Option<u32> {
            Some(self.1)
        }
    }
    let rec = encode_seeded(Some(seed_crc(5, 77)), 2, 9, 0, b"meta", b"body");
    let len = rec.len() as u64;
    assert!(read_framed(&Seeded(&rec, seed_crc(5, 77)), 0, len)
        .unwrap()
        .is_some());
    for (seq, nonce) in [(6, 77), (5, 78), (1 << 31, 77)] {
        assert!(
            read_framed(&Seeded(&rec, seed_crc(seq, nonce)), 0, len)
                .unwrap()
                .is_none(),
            "{seq} {nonce}"
        );
    }
    // Unseeded, as a linear file's reader reads it.
    assert!(read_framed(&rec[..], 0, len).unwrap().is_none());
}

// --- The synced view (§R2.5). ---

fn synced(path: &std::path::Path) -> Vec<i64> {
    let db = Archive::open(path).unwrap();
    db.read_synced(|a| a.live_wal(1, "s"))
        .unwrap()
        .into_iter()
        .map(|r| r.ts)
        .collect()
}

fn write(dir: &tempfile::TempDir, f: &RegionFixture) -> std::path::PathBuf {
    let path = dir.path().join("a.dendro");
    std::fs::write(&path, f.bytes()).unwrap();
    path
}

/// A commit with operations is synced once the record after it checks
/// under its region and is numbered one more.
#[test]
fn a_commit_is_synced_once_its_marker_follows() {
    let dir = tempfile::tempdir().unwrap();
    let mut f = with_rows(2);
    f.wal_row_unsynced(1, 1, 3, b"3");
    assert_eq!(synced(&write(&dir, &f)), vec![1, 2]);
    f.marker();
    assert_eq!(synced(&write(&dir, &f)), vec![1, 2, 3]);
}

/// Bytes after the commit that are not its region's next record do not
/// make it synced: an earlier use's, or anything but zeros.
#[test]
fn bytes_after_a_commit_that_do_not_check_leave_it_unsynced() {
    let dir = tempfile::tempdir().unwrap();
    let mut f = with_rows(2);
    let at = f.wal_row_unsynced(1, 1, 3, b"3");
    let end = f.log_end();
    f.bytes_mut()[end as usize..end as usize + 64].fill(0x5a);
    let _ = at;
    assert_eq!(synced(&write(&dir, &f)), vec![1, 2]);
}

/// A commit with no marker after it, at the end of a region the writer
/// left with `prev_end` after it, is synced: the next head region names
/// it as part of the log.
#[test]
fn a_commit_before_the_prev_end_of_a_left_region_is_synced() {
    let dir = tempfile::tempdir().unwrap();
    let mut f = with_rows(2);
    f.wal_row_unsynced(1, 1, 3, b"3");
    // A change in progress: the base is read to its `prev_end`.
    f.begin_change(false);
    assert_eq!(synced(&write(&dir, &f)), vec![1, 2, 3]);
    // A reader that opened before the change, and refreshes after it.
    let mut g = with_rows(2);
    g.wal_row_unsynced(1, 1, 3, b"3");
    let path = write(&dir, &g);
    let db = Archive::open(&path).unwrap();
    let ts = |db: &Archive| -> Vec<i64> {
        db.read_synced(|a| a.live_wal(1, "s"))
            .unwrap()
            .into_iter()
            .map(|r| r.ts)
            .collect()
    };
    assert_eq!(ts(&db), vec![1, 2]);
    g.change_region();
    std::fs::write(&path, g.bytes()).unwrap();
    assert_eq!(ts(&db), vec![1, 2, 3]);
}

/// A commit whose sync failed, which the writer left the region before,
/// is in no synced view.
#[test]
fn a_failed_commit_the_writer_left_is_not_synced() {
    let dir = tempfile::tempdir().unwrap();
    let mut f = with_rows(2);
    f.wal_row_failed(1, 1, 3, b"3");
    assert_eq!(synced(&write(&dir, &f)), vec![1, 2]);
    f.change_region();
    f.wal_row(1, 1, 4, b"4");
    assert_eq!(synced(&write(&dir, &f)), vec![1, 2, 4]);
}

// --- Checks of the open, each seen red under a mutation. ---

/// A region header that names another position reads as free: here a
/// copy of region 0's header at position 1, which would otherwise make
/// two regions hold seq 1.
#[test]
fn a_header_naming_another_position_is_free() {
    let mut f = with_rows(2);
    let start = f.region_start(0) as usize;
    let block = f.bytes()[start..start + HEADER_BLOCK as usize].to_vec();
    let len = f.bytes().len();
    f.bytes_mut().resize(len + S as usize, 0);
    f.bytes_mut()[len..len + HEADER_BLOCK as usize].copy_from_slice(&block);
    assert_eq!(
        rows(&Archive::open_bytes(f.bytes().to_vec()).unwrap()).len(),
        2
    );
}

/// A region of another file, copied in whole at a free position of this
/// one, at the same position and with a higher seq, reads as free: its
/// header names the other file.
#[test]
fn a_region_of_another_file_is_free() {
    let mut other = super::testing::RegionWriter::create(S, [0x77; 16]);
    other.change_region(false);
    let p1 = other.region_start(1) as usize;
    let foreign = other.bytes[p1..p1 + S as usize].to_vec();
    let mut f = with_rows(2);
    assert_eq!(f.bytes().len(), p1);
    f.bytes_mut().extend_from_slice(&foreign);
    assert_eq!(
        rows(&Archive::open_bytes(f.bytes().to_vec()).unwrap()).len(),
        2
    );
}

/// An `Index` that names a live record by a seq and a file offset in a
/// region that does not hold that seq is damage (§R5 step 5).
#[test]
fn an_index_naming_a_seq_at_another_position_is_corrupt() {
    use crate::archive::v6::index::encode_index_in;
    use crate::archive::v6::record::{encode_seeded, Kind};
    let mut f = with_rows(1);
    f.change_region();
    let w = &f.w;
    let real = Vector::read(&w.bytes, S, &w.header.file_uuid)
        .unwrap()
        .unwrap();
    // A vector where seq 1 sits at position 2, not 0.
    let mut fake = real.clone();
    fake.slots.resize(3, Slot::Other(0));
    fake.slots[2] = Slot::Header(RegionHeader {
        position: 2,
        ..*fake.slots[0].header().unwrap()
    });
    fake.slots[0] = Slot::Other(0);
    let fake = Space::new(S, w.header.file_uuid, &fake);
    let head = *real.slots[1].header().unwrap();
    let meta = encode_index_in(
        &w.catalog,
        w.catalog.live_records(),
        addr(head.seq, HEADER_BLOCK),
        Some((
            &fake,
            &RegionsSection {
                regions: Vec::new(),
                high_seq: head.seq,
            },
        )),
    );
    let index_at = w.region_start(1) + HEADER_BLOCK;
    let rec = encode_seeded(
        Some(seed_crc(head.seq, head.nonce)),
        Kind::Index as u8,
        head.prev.unwrap().first_number,
        index_at,
        &meta,
        &[],
    );
    let end = (w.region_start(1) + S) as usize;
    let at = index_at as usize;
    f.bytes_mut()[at..end].fill(0);
    f.bytes_mut()[at..at + rec.len()].copy_from_slice(&rec);
    let e = Archive::open_bytes(f.bytes().to_vec()).unwrap_err();
    assert!(matches!(e, Error::Corrupt { .. }), "{e:?}");
}

/// A head region whose `Index` is numbered other than its header's
/// `first_number` is damage.
#[test]
fn an_index_numbered_other_than_first_number_is_corrupt() {
    let mut f = with_rows(1);
    f.change_region();
    let w = &f.w;
    let v = Vector::read(&w.bytes, S, &w.header.file_uuid)
        .unwrap()
        .unwrap();
    let mut h = *v.slots[1].header().unwrap();
    let mut prev = h.prev.unwrap();
    prev.first_number += 1;
    h.prev = Some(prev);
    let at = w.region_start(1) as usize;
    f.bytes_mut()[at..at + HEADER_BLOCK as usize].copy_from_slice(&h.encode_block());
    let e = Archive::open_bytes(f.bytes().to_vec()).unwrap_err();
    assert!(matches!(e, Error::Corrupt { .. }), "{e:?}");
}

/// The header record must end inside the file's first 4,096 bytes, even
/// when the region it runs into is free and a later one is the head.
#[test]
fn a_header_past_the_first_block_is_corrupt() {
    use crate::archive::v6::record::{encode, Kind};
    let mut f = RegionFixture::create(S);
    f.change_region();
    f.free(0);
    let s = f.add_source("src");
    let st = f.define_stream(s, "s");
    f.wal_row(s, st, 1, b"one");
    // The control: the file opens.
    assert_eq!(
        rows(&Archive::open_bytes(f.bytes().to_vec()).unwrap()).len(),
        1
    );
    let mut header = f.w.header.clone();
    header.created_by = "x".repeat(4096);
    let rec = encode(Kind::Header as u8, 0, 0, &header.encode(), &[]);
    let at = crate::archive::v6::record::HEADER_OFFSET as usize;
    f.bytes_mut()[at..at + rec.len()].copy_from_slice(&rec);
    let e = Archive::open_bytes(f.bytes().to_vec()).unwrap_err();
    assert!(matches!(e, Error::Corrupt { .. }), "{e:?}");
}

// --- `verify` of a region file (§R9). ---

fn problems(f: &RegionFixture, depth: crate::archive::Depth) -> Vec<String> {
    Archive::open_bytes(f.bytes().to_vec())
        .unwrap()
        .verify(depth)
        .unwrap()
        .problems
        .iter()
        .map(|p| format!("{p:?}"))
        .collect()
}

/// A damaged blob in a cold region the newest `Index` lists is found at
/// `Depth::Full` only: no read returns it. In a cold region no `Index`
/// lists, the first blob that does not check is the region's end, and is
/// not a problem (§R9).
#[test]
fn verify_full_finds_a_damaged_cold_blob() {
    use crate::archive::Depth;
    let mut f = with_rows(2);
    let p = f.cold_region(&[b"a cold blob of some length"]);
    let unlisted = {
        let mut g = f.clone();
        let at = g.region_start(p) + HEADER_BLOCK + 80;
        g.bytes_mut()[at as usize] ^= 1;
        g
    };
    assert!(problems(&unlisted, Depth::Full).is_empty());
    f.index();
    let at = f.region_start(p) + HEADER_BLOCK;
    // The body follows the 40-byte head, the meta and its CRC.
    let body = at as usize + 80;
    f.bytes_mut()[body] ^= 1;
    assert!(problems(&f, Depth::Quick).is_empty());
    let full = problems(&f, Depth::Full);
    assert!(full.iter().any(|p| p.contains("cold region")), "{full:?}");
}

/// A damaged record in a head region that is not the base, after the
/// records any item names, is found at `Depth::Full`: its log does not
/// reach the `prev_end` its successor names.
#[test]
fn verify_full_finds_a_damaged_record_in_an_earlier_head_region() {
    use crate::archive::Depth;
    let mut f = with_rows(3);
    f.retire_rows(1, 1, 3);
    let marker = f.marker();
    f.change_region();
    f.wal_row(1, 1, 4, b"4");
    f.bytes_mut()[marker as usize + 44] ^= 1;
    assert!(problems(&f, Depth::Quick).is_empty());
    let full = problems(&f, Depth::Full);
    assert!(full.iter().any(|p| p.contains("not at")), "{full:?}");
}

/// A `Regions` section that lists a region at another position than its
/// header is reported.
#[test]
fn verify_finds_a_regions_section_that_contradicts_the_headers() {
    use crate::archive::Depth;
    let mut f = with_rows(1);
    f.change_region();
    let v = Vector::read(&f.w.bytes, S, &f.w.header.file_uuid)
        .unwrap()
        .unwrap();
    let head = *v.slots[1].header().unwrap();
    f.w.regions_override = Some(RegionsSection {
        regions: vec![
            RegionEntry {
                position: 5,
                seq: 1,
                role: Role::Head,
                end: 0,
            },
            RegionEntry {
                position: 1,
                seq: head.seq,
                role: Role::Head,
                end: 0,
            },
        ],
        high_seq: head.seq,
    });
    f.index();
    let quick = problems(&f, Depth::Quick);
    assert!(
        quick.iter().any(|p| p.contains("Regions section")),
        "{quick:?}"
    );
}

/// A header that checks with a `role` above 2 is a later layout's: the
/// open refuses the archive rather than take the region as free (§R2.2).
#[test]
fn a_header_with_a_role_above_2_is_refused() {
    use crate::archive::v6::codec::Put;
    use crate::archive::v6::record::{encode, Kind};
    let mut f = with_rows(1);
    let mut meta = Vec::new();
    meta.put_u64(9);
    meta.put_u64(1);
    meta.put_u32(1);
    meta.put_fileid(&f.w.header.file_uuid);
    meta.put_u8(3);
    meta.put_u64(1);
    let mut block = encode(Kind::Region as u8, 0, 0, &meta, &[]);
    block.resize(HEADER_BLOCK as usize, 0);
    let at = f.region_start(1) as usize;
    f.bytes_mut().resize(at + S as usize, 0);
    f.bytes_mut()[at..at + block.len()].copy_from_slice(&block);
    let e = Archive::open_bytes(f.bytes().to_vec()).unwrap_err();
    assert!(matches!(e, Error::UnsupportedFeature { .. }), "{e:?}");
}

/// §R5 step 3's search of a change in progress takes only a record
/// numbered above the header's `first_number` and at most `first_number +
/// region_bytes / 64`: every record of an earlier use of the position is
/// numbered at or below `first_number`. Here a record that checks under
/// the new header (as one in 2^32 of an earlier use's would) carries an
/// earlier number, and the region is still a change in progress.
#[test]
fn the_search_of_a_change_in_progress_is_bounded_by_number() {
    use crate::archive::v6::ops::encode_commit;
    use crate::archive::v6::record::{encode_seeded, Kind};
    let base = with_rows(2);
    let mut f = base.clone();
    let p = f.begin_change(false);
    let v = Vector::read(&f.w.bytes, S, &f.w.header.file_uuid)
        .unwrap()
        .unwrap();
    let h = *v.slots[p as usize].header().unwrap();
    let first = h.prev.unwrap().first_number;
    let (meta, body) = encode_commit::<Vec<u8>>(&[]);
    let at = f.region_start(p) + 2 * HEADER_BLOCK;
    for (number, in_progress) in [(first, true), (first - 3, true), (first + 1, false)] {
        let mut g = f.clone();
        let rec = encode_seeded(
            Some(seed_crc(h.seq, h.nonce)),
            Kind::Commit as u8,
            number,
            at,
            &meta,
            &body,
        );
        g.w.put(at, &rec);
        let got = Archive::open_bytes(g.bytes().to_vec());
        if in_progress {
            assert_eq!(rows(&got.unwrap()).len(), 2, "number {number}");
        } else {
            assert!(
                matches!(got, Err(Error::Corrupt { .. })),
                "number {number}: {got:?}"
            );
        }
    }
}

/// Every record of a head region names the region's newest `Index` by its
/// file offset (§R2.3). A file whose records after a later `Index` name the
/// earlier one does not change between attempts, so the open reports
/// `Corrupt` within its restart limit, and does not loop.
#[test]
fn a_record_naming_an_index_before_the_newest_is_corrupt() {
    let mut f = with_rows(2);
    let first = f.first_index();
    f.index();
    f.name_index(first);
    f.wal_row(1, 1, 3, b"three");
    let bytes = f.bytes().to_vec();
    let (got, counts) = crate::archive::v6::log::open_counting(&bytes[..], "f");
    assert!(matches!(got, Err(Error::Corrupt { .. })), "{got:?}");
    assert!(
        counts.restarts <= open::RESTARTS as u64,
        "{}",
        counts.restarts
    );
}

/// A capped open checks the header of the cap's region at each attempt:
/// once the region holds another use, the open is `Evicted` (§R8.3).
#[test]
fn a_capped_open_of_a_reused_region_is_evicted() {
    use crate::archive::v6::log::{open_counting, Counts};
    let mut f = with_rows(2);
    let bytes = f.bytes().to_vec();
    let opened = open_counting(&bytes[..], "f").0.unwrap();
    let r = opened.regions.unwrap();
    let cap = open::Cap {
        at: opened.end,
        region: r.base,
    };
    f.retire_rows(1, 1, 2);
    f.change_region();
    f.free(0);
    assert_eq!(f.change_region(), 0);
    let header = crate::archive::v6::log::read_header(f.bytes(), "f")
        .unwrap()
        .1;
    let got = open::open_capped(
        f.bytes(),
        "f",
        &header,
        &mut Counts::default(),
        Some(&cap),
        &Default::default(),
    );
    assert!(matches!(got, Err(Error::Evicted { .. })), "{got:?}");
    // The same region unchanged: the cap applies.
    let got = open::open_capped(
        &bytes[..],
        "f",
        &header,
        &mut Counts::default(),
        Some(&cap),
        &Default::default(),
    );
    assert_eq!(got.unwrap().end, opened.end);
}

/// `verify` checks every header and tombstone at every depth (§R9): a head
/// header's `head_seq` is its own `seq`, a cold header's or a tombstone's
/// is below it, and no `seq` is held twice with one nonce.
#[test]
fn verify_checks_head_seq_and_repeated_headers() {
    use crate::archive::Depth;
    let mut f = with_rows(1);
    f.change_region();
    f.cold_region(&[b"blob"]);
    let v = Vector::read(&f.w.bytes, S, &f.w.header.file_uuid)
        .unwrap()
        .unwrap();
    assert!(problems(&f, Depth::Quick).is_empty());
    // A head header whose head_seq is not its own seq.
    let mut g = f.clone();
    let mut head = *v.slots[1].header().unwrap();
    head.head_seq -= 1;
    let at = g.region_start(1) as usize;
    g.bytes_mut()[at..at + HEADER_BLOCK as usize].copy_from_slice(&head.encode_block());
    let quick = problems(&g, Depth::Quick);
    assert!(quick.iter().any(|p| p.contains("head_seq")), "{quick:?}");
    // A cold header whose head_seq is its own seq.
    let mut g = f.clone();
    let mut cold = *v.slots[2].header().unwrap();
    cold.head_seq = cold.seq;
    let at = g.region_start(2) as usize;
    g.bytes_mut()[at..at + HEADER_BLOCK as usize].copy_from_slice(&cold.encode_block());
    let quick = problems(&g, Depth::Quick);
    assert!(quick.iter().any(|p| p.contains("head_seq")), "{quick:?}");
    // A tombstone holding the cold header's seq and nonce at another
    // position.
    let mut g = f.clone();
    let tomb = RegionHeader {
        role: Role::Tombstone,
        position: 3,
        prev: None,
        ..*v.slots[2].header().unwrap()
    };
    let at = g.region_start(3) as usize;
    g.bytes_mut().resize(at + S as usize, 0);
    g.bytes_mut()[at..at + HEADER_BLOCK as usize].copy_from_slice(&tomb.encode_block());
    let quick = problems(&g, Depth::Quick);
    assert!(quick.iter().any(|p| p.contains("one nonce")), "{quick:?}");
}

/// The bound (§R8.1): the highest `head_seq` above `h` in the vector,
/// with the position and `(seq, nonce)` of a value carrying it.
#[test]
fn the_bound_is_the_highest_head_seq_above_h() {
    let mut f = with_rows(1);
    let p = f.begin_change(false);
    let x = f.cold_region(&[b"x"]);
    f.set_header_block(p, &[0; HEADER_BLOCK as usize]);
    let v = Vector::read(&f.w.bytes, S, &f.w.header.file_uuid)
        .unwrap()
        .unwrap();
    let xh = *v.slots[x as usize].header().unwrap();
    assert_eq!(
        open::Bound::of(&v, 1),
        Some(open::Bound {
            b: 2,
            position: x,
            seq: xh.seq,
            nonce: xh.nonce
        })
    );
    assert_eq!(open::Bound::of(&v, 2), None);
}

/// The `Regions` section must list the base as the newest head region,
/// with `end` 0 (§R3).
#[test]
fn verify_finds_a_regions_section_without_the_base_as_newest() {
    use crate::archive::Depth;
    let mut f = with_rows(1);
    f.change_region();
    let v = Vector::read(&f.w.bytes, S, &f.w.header.file_uuid)
        .unwrap()
        .unwrap();
    let old = *v.slots[0].header().unwrap();
    let head = *v.slots[1].header().unwrap();
    f.w.regions_override = Some(RegionsSection {
        regions: vec![
            RegionEntry {
                position: 0,
                seq: old.seq,
                role: Role::Head,
                end: 4096 + 4096,
            },
            RegionEntry {
                position: 1,
                seq: head.seq,
                role: Role::Head,
                end: 77,
            },
        ],
        high_seq: head.seq,
    });
    f.index();
    let quick = problems(&f, Depth::Quick);
    assert!(
        quick
            .iter()
            .any(|p| p.contains("as the newest head region")),
        "{quick:?}"
    );
}

/// Reads of `images[n]`, where `n` counts the header-vector reads made so
/// far: the file holds the same headers throughout and another record
/// content, which a writer changing a log's tail does without moving the
/// vector.
struct Cycling {
    images: Vec<Vec<u8>>,
    at: u64,
    vectors: std::cell::Cell<usize>,
    log: std::cell::RefCell<Vec<(u64, usize)>>,
}

impl crate::archive::v6::io::ReadAt for Cycling {
    fn len_now(&self) -> std::io::Result<u64> {
        Ok(self.images[0].len() as u64)
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        if offset == self.at && buf.len() == HEADER_BLOCK as usize {
            self.vectors.set(self.vectors.get() + 1);
        }
        self.log.borrow_mut().push((offset, buf.len()));
        let n = (self.vectors.get().saturating_sub(1) / 2).min(self.images.len() - 1);
        self.images[n].as_slice().read_exact_at(buf, offset)
    }
}

/// An image whose records after a later `Index` name `named` as their
/// region's newest (the true one when `None`); every image has the same
/// headers.
fn naming(named: Option<u64>) -> Vec<u8> {
    let mut f = with_rows(2);
    let first = f.first_index();
    f.index();
    if let Some(n) = named {
        f.name_index(n);
    }
    let _ = first;
    f.wal_row(1, 1, 3, b"three");
    f.bytes().to_vec()
}

fn open_cycling(
    images: Vec<Vec<u8>>,
) -> (
    crate::error::Result<crate::archive::v6::log::Opened>,
    crate::archive::v6::log::Counts,
) {
    let c = Cycling {
        images,
        at: region_start(0, S),
        vectors: Default::default(),
        log: Default::default(),
    };
    let header = crate::archive::v6::log::read_header(&c, "f").unwrap().1;
    c.vectors.set(0);
    let mut counts = crate::archive::v6::log::Counts::default();
    let got = open::open(&c, "f", &header, &mut counts);
    (got, counts)
}

/// "Errors and the header vector": an attempt that fails reports nothing
/// on its own. The first attempt reads records that do not agree, the
/// vector is the same at both reads, and the second attempt reads them
/// whole: the open succeeds. An open that reported the first attempt's
/// error would fail here.
#[test]
fn an_error_on_one_attempt_alone_is_not_reported() {
    let first = with_rows(2).first_index();
    let (got, counts) = open_cycling(vec![naming(Some(first + 1)), naming(None)]);
    got.unwrap();
    assert_eq!(counts.restarts, 1);
}

/// §R5 step 6: after [`open::RESTARTS`] restarts the result is `Evicted`,
/// not the last attempt's error. Here every attempt fails with an error
/// that differs from the one before, on an unchanged vector.
#[test]
fn restarts_that_never_agree_end_in_evicted() {
    let first = with_rows(2).first_index();
    let images = (0..20).map(|k| naming(Some(first + 1 + k))).collect();
    let (got, counts) = open_cycling(images);
    assert!(matches!(got, Err(Error::Evicted { .. })), "{got:?}");
    assert_eq!(counts.restarts, open::RESTARTS as u64);
}
