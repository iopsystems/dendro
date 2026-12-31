//! Rules of the cleaning operations (FORMAT-v6-regions §R7.4, §R8.3) that
//! no other test held.

use super::*;

/// A segment commit of `q` with `len` bytes of data.
fn put(s: &Sim, q: u64, len: usize) {
    let op = Op::Segment(SegmentOp {
        source_id: s.src,
        stream_id: s.stream,
        seq: q,
        rows: 1,
        first_ts: q as i64 * 10,
        last_ts: q as i64 * 10 + 5,
        dropped_leading: 0,
        data: payload(q, len),
        index: None,
    });
    s.lw(|w| w.commit(&[op])).unwrap();
}

/// §R3, a cold region's `end` after a failed `Blobs` record: a move of
/// two records into the cold region an `Index` lists, whose second write
/// fails. The first was written and moved the region's `end`; the failed
/// move puts it back to before the first, so the next `Index` lists the
/// end it had.
#[test]
fn a_failed_second_write_of_a_move_puts_the_end_back_before_the_first() {
    let s = sim(CrashMode::Adversarial);
    for (q, len) in [(1u64, 30usize), (2, 1500 << 10), (3, 1500 << 10)] {
        put(&s, q, len);
    }
    s.lw(|w| w.move_blobs(&[(s.src, s.stream, 1, MOVE_DATA)]))
        .unwrap();
    s.index().unwrap();
    let c = data_seq(&s, 1);
    let end = |s: &Sim| {
        s.lw(|w| w.newest_regions_section_for_test())
            .regions
            .iter()
            .find(|e| e.seq == c)
            .map(|e| e.end)
    };
    let listed = end(&s);
    assert!(listed.is_some());
    // Two records, each of one blob of half a region less a little: the
    // first write, then the second.
    s.fail_in(2);
    let r = s.lw(|w| {
        w.move_blobs(&[
            (s.src, s.stream, 2, MOVE_DATA),
            (s.src, s.stream, 3, MOVE_DATA),
        ])
    });
    s.faults.set(None);
    assert!(r.is_err());
    s.index().unwrap();
    assert_eq!(end(&s), listed);
    s.live_checks();
    assert_eq!(problems(&s.path), vec![]);
}

/// §R8.3: a writer open issues no `seq` at or below the highest any
/// `MoveBlobs` in the base's log names, among all of its entries. One move
/// puts two blobs in two cold regions (a cold region holds one); the
/// segments are dropped, the writer is killed with no `Index` after the
/// move, and the header block of the later region reads as zeros, as
/// after a torn reuse (§R2.7). Its `seq` is then in no header and in no
/// `Index`: only the move's second entry names it, and every header the
/// next writer open writes must take a `seq` above it.
#[test]
fn a_move_into_two_cold_regions_raises_the_opens_high_seq_to_the_higher() {
    use crate::archive::v6::region::{region_start, seq_of, Vector};
    use std::os::unix::fs::FileExt;
    let _cap = ColdCap;
    crate::archive::v6::writer::regions::set_cold_cap(Some(4 << 10));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let faults = Faults::none();
    let mut w = ArchiveMut::create_with_layout_faults(&path, LAYOUT, faults.clone()).unwrap();
    let meta = SourceMeta {
        labels: [("n".to_string(), "a".to_string())].into(),
        metadata: Default::default(),
        clock_anchor_wall_ns: 0,
    };
    let id = w.insert_source(&meta).unwrap();
    for q in 0..4u64 {
        let m = SegmentMeta {
            rows: 1,
            first_ts: q as i64 * 10,
            last_ts: q as i64 * 10 + 5,
        };
        w.insert_segment(id, "s", q, &m, &payload(q, 3000)).unwrap();
    }
    let (src, stream) = w.with_log_writer(|lw| {
        let (&src, s) = lw.catalog().sources.iter().next().unwrap();
        (src, s.stream_id("s").unwrap())
    });
    w.with_log_writer(|lw| {
        lw.move_blobs(&[(src, stream, 1, MOVE_DATA), (src, stream, 2, MOVE_DATA)])
    })
    .unwrap();
    let at = |lw: &crate::archive::v6::writer::LogWriter, q: u64| {
        seq_of(
            lw.catalog().sources[&src].streams[&stream].segments[&q]
                .data
                .offset,
        )
    };
    let (a, b) = w.with_log_writer(|lw| (at(lw, 1), at(lw, 2)));
    assert!(a < b, "{a} {b}");
    let in_use = w.with_log_writer(|lw| lw.regions_in_use_for_test());
    let pb = in_use.iter().find(|u| u.1 == b).unwrap().0;
    assert_eq!(in_use.iter().map(|u| u.1).max(), Some(b), "{in_use:?}");
    w.with_log_writer(|lw| {
        lw.commit(&[Op::<Vec<u8>>::DropSegments {
            source_id: src,
            segments: vec![(stream, 1), (stream, 2)],
        }])
    })
    .unwrap();
    // Killed: its close writes no `Index`.
    faults.set(Some(Fault::FailFrom {
        at: faults.count() + 1,
    }));
    drop(w);
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.write_all_at(&[0u8; 4096], region_start(pb, 4 << 20))
        .unwrap();
    drop(file);
    let headers = || {
        let f =
            crate::archive::v6::sys::open(&path, crate::archive::v6::sys::OpenHow::Read).unwrap();
        let o = crate::archive::v6::log::open(&f, "t").unwrap();
        let r = o.regions.as_ref().unwrap();
        let v = Vector::read(&f, 4 << 20, &r.base.file_uuid)
            .unwrap()
            .unwrap();
        v.headers().copied().collect::<Vec<_>>()
    };
    let before = headers();
    assert!(before.iter().all(|h| h.seq < b), "{before:?}");
    let w = ArchiveMut::open_with_layout(&path, LAYOUT).unwrap();
    drop(w);
    let written: Vec<_> = headers()
        .into_iter()
        .filter(|h| !before.iter().any(|o| o.same(h)))
        .collect();
    assert!(!written.is_empty());
    assert!(
        written.iter().all(|h| h.seq > b),
        "b {b}: the open wrote {written:?}"
    );
}
