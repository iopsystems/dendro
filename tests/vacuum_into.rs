// Drives the writer, so it needs the `write` feature.
#![cfg(feature = "write")]

//! `vacuum_into` on the read handle of an archive a writer is still
//! appending to: the one handle a second party can hold on a live archive.

use std::collections::BTreeMap;

use dendro::archive::{Archive, SourceMeta, WalRow};
use dendro::segment::{EncodeContext, EncodeResult, SegmentEncoder};
use dendro::writer::Writer;

struct Never;
impl SegmentEncoder for Never {
    fn encode(&self, _ctx: &EncodeContext<'_>, _rows: &[WalRow]) -> EncodeResult {
        Ok(None)
    }
}

fn row(ts: i64) -> WalRow {
    WalRow {
        stream: "s".to_string(),
        ts,
        wall_offset: 0,
        row: vec![1],
    }
}

#[test]
fn a_live_archive_dumps_through_its_read_handle() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.dendro");
    let mut archive = Writer::create(&path, Box::new(Never)).unwrap();
    let mut w = archive
        .add_source(SourceMeta {
            labels: BTreeMap::new(),
            metadata: BTreeMap::new(),
            clock_anchor_wall_ns: 0,
        })
        .unwrap();
    let id = w.source_id();
    w.wal(vec![row(1_000), row(2_000)]).unwrap();
    w.sync().unwrap();

    let reader = Archive::open(&path).unwrap();
    let copy = dir.path().join("copy.dendro");
    reader.vacuum_into(&copy).unwrap();

    // The copy holds the rows committed so far, WAL frames included.
    let copied = Archive::open(&copy).unwrap();
    assert_eq!(copied.live_wal(id, "s").unwrap().len(), 2);

    // And the writer carries on.
    w.wal(vec![row(3_000)]).unwrap();
    w.sync().unwrap();
    assert_eq!(
        Archive::open(&path)
            .unwrap()
            .live_wal(id, "s")
            .unwrap()
            .len(),
        3
    );
}

/// A live archive's file is longer than its log: the writer keeps zeros
/// after it (FORMAT-v6.md §10.1). `snapshot_into` and `serialize` read the
/// log through them and write a copy that is exactly its log.
#[test]
fn a_snapshot_of_a_file_longer_than_its_log_is_its_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.dendro");
    let mut archive = Writer::create(&path, Box::new(Never)).unwrap();
    let mut w = archive
        .add_source(SourceMeta {
            labels: BTreeMap::new(),
            metadata: BTreeMap::new(),
            clock_anchor_wall_ns: 0,
        })
        .unwrap();
    let id = w.source_id();
    w.wal(vec![row(1_000), row(2_000)]).unwrap();
    w.sync().unwrap();
    let live = std::fs::read(&path).unwrap();
    assert_eq!(live.last(), Some(&0), "zeros follow the live log");

    let reader = Archive::open(&path).unwrap();
    let copy = dir.path().join("copy.dendro");
    reader.snapshot_into(&copy).unwrap();
    let image = reader.serialize().unwrap();
    for bytes in [std::fs::read(&copy).unwrap(), image] {
        // The last byte of the last record's `end_sync`.
        assert_eq!(bytes.last(), Some(&0x44));
        assert_eq!(
            Archive::open_bytes(bytes)
                .unwrap()
                .live_wal(id, "s")
                .unwrap()
                .len(),
            2
        );
    }
    drop(w);
}
