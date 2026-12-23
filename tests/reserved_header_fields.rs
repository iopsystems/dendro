//! The reserved header fields (FORMAT-v6.md §14.6): a reader refuses a
//! file with a non-zero value in any of them, by name and before it reads
//! anything after the header record, so that a later 6.x layout under a
//! feature bit is refused rather than misread. A writer refuses it the
//! same way, and a refresh does not move to it.
//!
//! Bit 0 of the meta's `reserved` field is "regions" (FORMAT-v6-regions
//! §R2.1, §R11), which this build reads, so the meta field's lowest
//! value here is bit 1; `tests/regions_open.rs` covers bit 0.
//!
//! Mutations seen red: dropping the meta `reserved` check in
//! `log::read_header` fails the two open tests; dropping it there and in
//! `HeaderMeta::decode` also fails the refresh test's meta case, which
//! then moves to the successor; dropping the head's reserved fields from
//! `Head::uses_unknown_feature` fails the two open tests and the refresh
//! test's head cases.
#![cfg(all(feature = "write", unix))]

use std::collections::BTreeMap;
use std::path::Path;

use dendro::archive::{sniff, Archive, ArchiveMut, Sniff, SourceMeta, WalRow};
use dendro::Error;

/// The header record's head starts after the 8-byte magic (§2.1, §2.2).
const HEAD_AT: usize = 8;
const HEAD_LEN: usize = 40;
const TAIL_LEN: usize = 16;

/// Each reserved field (§14.6's table): its file offset and width.
const FIELDS: [(&str, usize, usize); 4] = [
    ("head flags", 13, 1),
    ("head reserved u16", 14, 2),
    ("head reserved u32", 36, 4),
    ("meta reserved u16", 50, 2),
];

fn meta() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

fn row(ts: i64) -> WalRow {
    WalRow {
        stream: "s".to_string(),
        ts,
        wall_offset: 0,
        row: vec![ts as u8; 16],
    }
}

/// A finished archive at `path` with rows 1 and 2, and its source id.
fn archive(path: &Path) -> (ArchiveMut, i64) {
    let mut db = ArchiveMut::create(path).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    db.insert_wal_rows(id, &[row(1), row(2)]).unwrap();
    (db, id)
}

/// The end of the header record in `b`.
fn header_end(b: &[u8]) -> usize {
    let meta_len = u32::from_le_bytes(b[HEAD_AT + 24..HEAD_AT + 28].try_into().unwrap()) as usize;
    let body_len = u64::from_le_bytes(b[HEAD_AT + 32..HEAD_AT + 40].try_into().unwrap());
    assert_eq!(body_len, 0, "a header has no body");
    HEAD_AT + (HEAD_LEN + meta_len + 4).next_multiple_of(8) + TAIL_LEN
}

/// Write `value` (little-endian, `width` bytes) at file offset `at`, inside
/// the header record, and recompute the header's `meta_crc` and its copy
/// in the tail, so the header record stays valid (§2.2).
fn set(b: &mut [u8], at: usize, width: usize, value: u32) {
    b[at..at + width].copy_from_slice(&value.to_le_bytes()[..width]);
    let meta_len = u32::from_le_bytes(b[HEAD_AT + 24..HEAD_AT + 28].try_into().unwrap()) as usize;
    let crc_at = HEAD_AT + HEAD_LEN + meta_len;
    let crc = crc32c::crc32c(&b[HEAD_AT..crc_at]);
    b[crc_at..crc_at + 4].copy_from_slice(&crc.to_le_bytes());
    let end = header_end(b);
    b[end - 8..end - 4].copy_from_slice(&crc.to_le_bytes());
}

/// The lowest value of a field that this build refuses: 1, except in the
/// meta's `reserved` field, whose bit 0 is the regions layout.
fn lowest(at: usize) -> u32 {
    if at == 50 {
        2
    } else {
        1
    }
}

fn is_unsupported_feature<T>(r: Result<T, Error>) -> bool {
    matches!(r, Err(Error::UnsupportedFeature { .. }))
}

/// Every reserved field, with the lowest and the highest value its width
/// holds, is refused by `Archive::open`, `Archive::open_bytes` and
/// `ArchiveMut::open` with `UnsupportedFeature`; the writer's refusal
/// leaves the file unchanged, and `sniff` still reports version 6. With
/// the field zero again the same file opens.
#[test]
fn a_non_zero_reserved_header_field_is_refused_by_every_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (db, _) = archive(&path);
    drop(db);
    let clean = std::fs::read(&path).unwrap();
    for (name, at, width) in FIELDS {
        let max = if width == 4 {
            u32::MAX
        } else {
            (1u32 << (8 * width)) - 1
        };
        let top = 1u32 << (8 * width - 1);
        for value in [lowest(at), top, max] {
            let mut b = clean.clone();
            set(&mut b, at, width, value);
            std::fs::write(&path, &b).unwrap();
            let case = format!("{name} = {value:#x}");
            assert_eq!(
                sniff(&path).unwrap(),
                Sniff::Stamped { version: 6 },
                "{case}"
            );
            assert!(is_unsupported_feature(Archive::open(&path)), "{case}");
            assert!(
                is_unsupported_feature(Archive::open_bytes(b.clone())),
                "{case}"
            );
            assert!(is_unsupported_feature(ArchiveMut::open(&path)), "{case}");
            assert_eq!(std::fs::read(&path).unwrap(), b, "{case}: unchanged");
        }
    }
    std::fs::write(&path, &clean).unwrap();
    Archive::open(&path).unwrap();
    ArchiveMut::open(&path).unwrap();
}

/// A later 6.x layout under a meta bit may frame everything after the
/// header differently. Here the bytes after the header record are not v6
/// records at all, and the file ends without a valid tail: a reader
/// refuses it as `UnsupportedFeature`, never as damage, a missing archive
/// or an empty log. Without the bit the same bytes are not refused as a
/// feature, which shows the refusal comes from the field and not from the
/// junk.
#[test]
fn a_reserved_bit_is_refused_before_anything_after_the_header_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let (db, _) = archive(&path);
    drop(db);
    let mut b = std::fs::read(&path).unwrap();
    let end = header_end(&b);
    for (i, byte) in b[end..].iter_mut().enumerate() {
        *byte = (i as u8).wrapping_mul(37) ^ 0xa5;
    }
    std::fs::write(&path, &b).unwrap();
    assert!(!is_unsupported_feature(Archive::open(&path)), "control");
    for (name, at, width) in FIELDS {
        let mut b = b.clone();
        set(&mut b, at, width, lowest(at));
        std::fs::write(&path, &b).unwrap();
        assert!(is_unsupported_feature(Archive::open(&path)), "{name}");
        assert!(is_unsupported_feature(ArchiveMut::open(&path)), "{name}");
        assert_eq!(std::fs::read(&path).unwrap(), b, "{name}: unchanged");
    }
}

/// A rebase's file with a reserved field set, in the meta or in the head,
/// is not followed: the refresh returns `Ok`, the reader stays on its file
/// and reads its rows, and `path_refused` reports the path (§12.1). The
/// same file with every field zero is followed.
#[test]
fn a_refresh_does_not_move_to_a_successor_with_a_reserved_field_set() {
    let cases = std::iter::once(None).chain(FIELDS.into_iter().map(Some));
    for field in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.dendro");
        let (mut db, id) = archive(&path);
        let reader = Archive::open(&path).unwrap();
        let held = reader.file_uuid();
        db.rebase().unwrap();
        db.insert_wal_rows(id, &[row(3)]).unwrap();
        drop(db);
        if let Some((_, at, width)) = field {
            let mut b = std::fs::read(&path).unwrap();
            set(&mut b, at, width, lowest(at));
            std::fs::write(&path, &b).unwrap();
        }
        reader.refresh().unwrap();
        let ts: Vec<i64> = reader
            .live_wal(id, "s")
            .unwrap()
            .iter()
            .map(|w| w.ts)
            .collect();
        if let Some((name, _, _)) = field {
            assert!(reader.path_refused(), "{name}");
            assert_eq!(reader.file_uuid(), held, "{name}");
            assert_eq!(ts, vec![1, 2], "{name}: the held file's rows");
        } else {
            assert!(!reader.path_refused());
            assert_ne!(reader.file_uuid(), held);
            assert_eq!(ts, vec![1, 2, 3]);
        }
    }
}
