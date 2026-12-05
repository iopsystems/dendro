//! Gate 1 row F3 (docs/journal/2026-11-18-single-file-log-container.md)
//! for the copy-forward: the v6 file an in-place conversion leaves and a
//! `rewrite::copy_forward` copy are each a file that a `Writer` opens and
//! appends to while a reader refreshes and reads every appended tick. The
//! v5 input is `tests/fixtures/v5-dendro-0.8.3.dendro` (see
//! `tests/open_bytes_v5.rs`).
//!
//! Two differences from the row: the reader is in the test's process, not
//! another one; and a copy without its final `Index` and `Closed` records,
//! the row's mutation, still opens in this build, so the check that turns
//! red under it is the synced-view assertion in the crate's
//! `copy_forward_writes_a_v6_file_and_leaves_the_source` unit test.
#![cfg(all(feature = "write", feature = "read-v5"))]

use std::path::Path;

use dendro::archive::{sniff, Archive, Sniff, WalRow};
use dendro::segment::{EncodeContext, EncodeResult, SegmentEncoder};
use dendro::writer::Writer;

const IMAGE: &[u8] = include_bytes!("fixtures/v5-dendro-0.8.3.dendro");

struct Never;
impl SegmentEncoder for Never {
    fn encode(&self, _ctx: &EncodeContext<'_>, _rows: &[WalRow]) -> EncodeResult {
        Ok(None)
    }
}

/// Resume source 1 of the v6 file at `path`, append ticks 8 to 12 on
/// `s0`, and after each check that a reader opened before the first sees
/// it on its next read.
fn writable(path: &Path) {
    assert_eq!(sniff(path).unwrap(), Sniff::Stamped { version: 6 });
    let reader = Archive::open(path).unwrap();
    assert_eq!(reader.converted_from(), None);
    assert_eq!(reader.live_wal(1, "s0").unwrap().len(), 1);
    let mut w = Writer::open(path, Box::new(Never)).unwrap();
    let (mut sw, last) = w.resume_source(1, 1_000).unwrap();
    assert_eq!(last, Some(7));
    for ts in 8..=12 {
        w.wal_tick(vec![(
            1,
            vec![WalRow {
                stream: "s0".into(),
                ts,
                wall_offset: 0,
                row: format!("1:s0:{ts}").into_bytes(),
            }],
        )])
        .unwrap();
        // Returns once the writer thread has committed everything sent
        // before it.
        sw.sync().unwrap();
        let live = reader.live_wal(1, "s0").unwrap();
        assert_eq!(live.last().unwrap().ts, ts, "{}", path.display());
        assert_eq!(live.len() as i64, ts - 6);
    }
    drop(sw);
    w.join().unwrap();
}

#[test]
fn an_in_place_conversion_leaves_a_file_a_writer_appends_to() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    std::fs::write(&path, IMAGE).unwrap();
    drop(dendro::archive::ArchiveMut::open(&path).unwrap());
    writable(&path);
}

#[test]
fn a_copy_forward_copy_is_a_file_a_writer_appends_to() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("a.dendro");
    let dest = dir.path().join("b.dendro");
    std::fs::write(&src, IMAGE).unwrap();
    dendro::rewrite::copy_forward(&src, &dest).unwrap();
    assert_eq!(std::fs::read(&src).unwrap(), IMAGE);
    writable(&dest);
}
