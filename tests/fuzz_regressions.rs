//! Inputs the fuzz targets in fuzz/ found, each minimised. An open, read,
//! verify or writer open of one returns `Ok` or an error and does not
//! panic.

// The archive, which the wire-only build (`--no-default-features`) leaves out.
#![cfg(feature = "archive")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use dendro::archive::{Archive, Depth};
use dendro::Error;

/// The system allocator, recording the largest single allocation, so a
/// test can check that a length read from a damaged file did not size one.
/// The record is shared by every test in this binary, which run in
/// parallel: a test added here must not allocate 64 MiB or more.
struct Largest;

static LARGEST: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Largest {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LARGEST.fetch_max(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        LARGEST.fetch_max(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LARGEST.fetch_max(new_size, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Largest = Largest;

/// The errors a reader may return for a damaged file.
fn documented(e: &Error) -> bool {
    matches!(
        e,
        Error::Corrupt { .. }
            | Error::Evicted { .. }
            | Error::NotAnArchive { .. }
            | Error::UnsupportedFeature { .. }
            | Error::UnsupportedSchema { .. }
            | Error::ReadV5Disabled { .. }
    ) || matches!(e, Error::Message(m) if m.starts_with("failed to read"))
}

fn ok_or_documented<T>(r: dendro::Result<T>) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(e) => {
            assert!(documented(&e), "undocumented error: {e:?}");
            None
        }
    }
}

/// Read everything the catalog lists and verify at both depths.
fn read_all(db: &Archive) {
    for s in ok_or_documented(db.read_sources()).unwrap_or_default() {
        for st in ok_or_documented(db.all_streams(s.id)).unwrap_or_default() {
            ok_or_documented(db.read_segments(s.id, &st));
            ok_or_documented(db.read_segment_indexes(s.id, &st));
            ok_or_documented(db.read_wal(s.id, &st));
        }
        for st in ok_or_documented(db.caller_row_streams(s.id)).unwrap_or_default() {
            ok_or_documented(db.read_caller_rows(s.id, &st, i64::MIN, i64::MAX));
        }
    }
    for kind in ok_or_documented(db.document_kinds()).unwrap_or_default() {
        ok_or_documented(db.documents(&kind));
    }
    ok_or_documented(db.verify(Depth::Quick));
    ok_or_documented(db.verify(Depth::Full));
}

/// `open_bytes`, `Archive::open` and `ArchiveMut::open` of `bytes`.
fn check(bytes: &[u8]) {
    if let Some(db) = ok_or_documented(Archive::open_bytes(bytes.to_vec())) {
        read_all(&db);
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    std::fs::write(&path, bytes).unwrap();
    if let Some(db) = ok_or_documented(Archive::open(&path)) {
        read_all(&db);
    }
    #[cfg(feature = "write")]
    {
        let _ = ok_or_documented(dendro::archive::ArchiveMut::open(&path));
    }
}

/// A record head whose `body_len` is within 8 of `u64::MAX`: rounding the
/// record's end up to a multiple of 8 overflowed (FORMAT-v6.md §2.2).
#[test]
fn a_body_length_near_u64_max_is_an_invalid_record() {
    check(&[
        0x89, 0x44, 0x4e, 0x44, 0x0d, 0x0a, 0x1a, 0x0a, 0x44, 0x4e, 0x44, 0x52, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x4d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x6d, 0xb3, 0xa6, 0xe8, 0x9d, 0x8a, 0x1b, 0xbe,
        0xa6, 0xb7, 0x96, 0x6c, 0x24, 0x3e, 0x6b, 0x98, 0x00, 0x0e, 0xc3, 0x20, 0xac, 0x68, 0xdb,
        0x08, 0x2e, 0x9e, 0xe0, 0x74, 0x7e, 0x18, 0x50, 0x08, 0x81, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x38, 0x0b, 0xc3, 0x9a, 0x36, 0xbb, 0xef, 0x18, 0x14, 0x00, 0x00, 0x00,
        0x64, 0x65, 0x6e, 0x64, 0x72, 0x6f, 0x20, 0x30, 0x2e, 0x39, 0x2e, 0x30, 0x2d, 0x61, 0x6c,
        0x70, 0x68, 0x61, 0x2e, 0x32, 0xde, 0xee, 0xaf, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xde, 0xee, 0xaf, 0x11, 0x52, 0x44,
        0x4e, 0x44, 0x44, 0x4e, 0x44, 0x52, 0x03, 0x00, 0x00, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5,
        0xa5, 0x4e, 0x44, 0x52, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x6e, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x5a, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x03, 0x00, 0x00,
        0x00, 0x7d, 0xfb, 0xd2, 0x50, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x44, 0x00,
        0xd2, 0x50, 0x52, 0x44, 0x4e, 0x44,
    ]);
}

/// A file whose index gives a document a zero-length body at an offset far
/// past the end of the file. `Archive::open` returned the document with an
/// empty body, because a read of no bytes from a file succeeds at any
/// offset, while `Archive::open_bytes` reported `Corrupt`. Both now report
/// `Corrupt`.
#[test]
fn an_empty_blob_past_the_end_reads_the_same_from_a_file_and_from_bytes() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/fuzz/empty-document-body-past-the-end.dendro");
    let bytes = std::fs::read(&path).unwrap();
    check(&bytes);
    let from_bytes = Archive::open_bytes(bytes).unwrap().documents("notes");
    let from_file = Archive::open(&path).unwrap().documents("notes");
    assert!(
        matches!(from_bytes, Err(Error::Corrupt { .. })),
        "{from_bytes:?}"
    );
    assert!(
        matches!(from_file, Err(Error::Corrupt { .. })),
        "{from_file:?}"
    );
}

/// A file of 3,863 bytes whose index gives a document a body of 889 MB.
/// Each read of the document allocated the body's length before finding
/// that the range runs past the end of the file.
#[test]
fn a_blob_longer_than_the_file_allocates_no_more_than_the_file() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/fuzz/document-body-ref-of-889-mb.dendro");
    let bytes = std::fs::read(&path).unwrap();
    check(&bytes);
    let largest = LARGEST.load(Ordering::Relaxed);
    assert!(
        largest < 64 << 20,
        "an allocation of {largest} bytes for a file of {} bytes",
        bytes.len()
    );
}
