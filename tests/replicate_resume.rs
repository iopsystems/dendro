// Drives writers on both sides through test-support hooks, so it needs `write` and `test-support`.
#![cfg(all(feature = "write", feature = "test-support"))]

//! Resuming a replicated copy end to end: an origin written by a `Writer`,
//! an `ArchivePublisher::resuming` answering the copy's `ResumeRequest`, the
//! frames through a version 2 `FrameWriter` and `FrameReader`, and a resumed
//! `Subscriber`. "Holds" is compared timestamp by timestamp, per stream,
//! between the two files.

use std::collections::BTreeMap;
use std::path::Path;

use dendro::archive::{Archive, ArchiveMut, Faults, SegmentMeta, SourceMeta, WalRow};
use dendro::replicate::wire::{FrameReader, FrameWriter, PROTOCOL_VERSION_2};
use dendro::replicate::{Applied, ArchivePublisher, Frame, ResumeRequest, Subscriber};
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::{SourceWriter, Writer};

/// Rows as a comma-joined list of timestamps, so a reader can list what a
/// segment holds without parquet. Refuses rows in `[1000, 2000)`, which
/// stand for rows an encoder cannot seal.
struct Tags;

impl SegmentEncoder for Tags {
    fn encode(&self, _ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        if rows.is_empty() {
            return Ok(None);
        }
        if rows.iter().any(|r| (1000..2000).contains(&r.ts)) {
            return Err("rows in [1000, 2000) do not encode".into());
        }
        Ok(Some(Segment {
            bytes: tags(rows.iter().map(|r| r.ts)),
            rows: rows.len() as u64,
            first_ts: rows[0].ts,
            last_ts: rows[rows.len() - 1].ts,
            index: None,
        }))
    }
}

fn tags(ts: impl Iterator<Item = i64>) -> Vec<u8> {
    ts.map(|t| t.to_string())
        .collect::<Vec<_>>()
        .join(",")
        .into_bytes()
}

fn row(stream: &str, ts: i64) -> WalRow {
    WalRow {
        stream: stream.to_string(),
        ts,
        wall_offset: 0,
        row: ts.to_le_bytes().to_vec(),
    }
}

/// The origin: one source, written and sealed by a test.
struct Origin {
    archive: Writer,
    w: SourceWriter,
}

impl Origin {
    fn create(path: &Path) -> Self {
        Self::create_with(path, Box::new(Tags))
    }

    fn create_with(path: &Path, encoder: Box<dyn SegmentEncoder + Send>) -> Self {
        let mut archive = Writer::create(path, encoder).unwrap();
        let w = archive
            .add_source(SourceMeta {
                labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
                metadata: BTreeMap::new(),
                clock_anchor_wall_ns: 0,
            })
            .unwrap();
        Origin { archive, w }
    }

    fn rows(&mut self, stream: &str, ts: impl IntoIterator<Item = i64>) {
        self.w
            .wal(ts.into_iter().map(|t| row(stream, t)).collect())
            .unwrap();
        self.w.sync().unwrap();
    }

    fn seal(&mut self, streams: &[&str]) {
        self.w
            .seal(streams.iter().map(|s| s.to_string()).collect())
            .unwrap();
        self.w.sync().unwrap();
    }

    fn close(self) {
        drop(self.w);
        let mut archive = self.archive;
        archive.join().unwrap();
    }
}

/// Every timestamp a file's one source holds of each stream, sealed or live.
fn readable(path: &Path) -> BTreeMap<String, Vec<i64>> {
    let db = Archive::open(path).unwrap();
    let mut out = BTreeMap::new();
    for rec in db.read_sources().unwrap() {
        for stream in db.all_streams(rec.id).unwrap() {
            let mut ts: Vec<i64> = Vec::new();
            for seg in db
                .segments_overlapping(rec.id, &stream, i64::MIN, i64::MAX)
                .unwrap()
            {
                // `Padded` segments end in spaces after the timestamps.
                let mut bytes = seg.bytes;
                bytes.truncate(padding_start(&bytes));
                let text = String::from_utf8(bytes).unwrap();
                ts.extend(text.split(',').map(|t| t.parse::<i64>().unwrap()));
            }
            ts.extend(db.live_wal(rec.id, &stream).unwrap().iter().map(|r| r.ts));
            if !ts.is_empty() {
                out.insert(stream, ts);
            }
        }
    }
    out
}

/// Where a segment's padding starts, or its length if it has none.
fn padding_start(bytes: &[u8]) -> usize {
    bytes.iter().position(|&b| b == b' ').unwrap_or(bytes.len())
}

/// Through the version 2 codec and into the subscriber.
fn pump(frames: Vec<Frame>, sub: &mut Subscriber) -> Applied {
    let mut w = FrameWriter::new(Vec::new(), PROTOCOL_VERSION_2).unwrap();
    for f in &frames {
        w.write(f).unwrap();
    }
    let mut reader = FrameReader::new(std::io::Cursor::new(w.into_inner())).unwrap();
    let mut decoded = Vec::new();
    while let Some(f) = reader.next_frame().unwrap() {
        decoded.push(f);
    }
    let applied = sub.apply_all(decoded).unwrap();
    sub.sync().unwrap();
    applied
}

/// Open the copy for a resume, and its request through the codec.
fn resume_copy(copy: &Path) -> (Subscriber, ResumeRequest) {
    resume_copy_with(copy, || Box::new(Tags))
}

/// [`resume_copy`], with the copy's writer sealing with `encoder`.
fn resume_copy_with(
    copy: &Path,
    encoder: fn() -> Box<dyn SegmentEncoder + Send>,
) -> (Subscriber, ResumeRequest) {
    resume_copy_faulted(copy, encoder, &Faults::new())
}

/// [`resume_copy_with`], with the copy's writes passing through `faults`.
fn resume_copy_faulted(
    copy: &Path,
    encoder: fn() -> Box<dyn SegmentEncoder + Send>,
    faults: &Faults,
) -> (Subscriber, ResumeRequest) {
    let writer = if copy.exists() {
        Writer::open_with_faults(copy, encoder(), faults).unwrap()
    } else {
        Writer::create_with_faults(copy, encoder(), faults).unwrap()
    };
    let (sub, request) = Subscriber::resume(writer).unwrap();
    let request = ResumeRequest::decode(&request.encode().unwrap()).unwrap();
    (sub, request)
}

/// A connection: the publisher's opening frames applied.
struct Link {
    publisher: ArchivePublisher,
    sub: Subscriber,
    opened: Applied,
    frames: Vec<Frame>,
}

/// The opening batch and the first poll, which ships the live rows.
fn connect(origin: &Path, copy: &Path) -> Link {
    connect_with(origin, copy, || Box::new(Tags))
}

/// [`connect`], with the copy sealing with `encoder`.
fn connect_with(
    origin: &Path,
    copy: &Path,
    encoder: fn() -> Box<dyn SegmentEncoder + Send>,
) -> Link {
    connect_faulted(origin, copy, encoder, &Faults::new())
}

/// [`connect_with`], with the copy's writes passing through `faults`.
fn connect_faulted(
    origin: &Path,
    copy: &Path,
    encoder: fn() -> Box<dyn SegmentEncoder + Send>,
    faults: &Faults,
) -> Link {
    let (mut sub, request) = resume_copy_faulted(copy, encoder, faults);
    let db = Archive::open(origin).unwrap();
    let (mut publisher, mut frames) = ArchivePublisher::resuming(&db, &request).unwrap();
    frames.extend(publisher.next(&db).unwrap());
    let opened = pump(frames.clone(), &mut sub);
    Link {
        publisher,
        sub,
        opened,
        frames,
    }
}

impl Link {
    fn poll(&mut self, origin: &Path) -> (Applied, Vec<Frame>) {
        let frames = self
            .publisher
            .next(&Archive::open(origin).unwrap())
            .unwrap();
        (pump(frames.clone(), &mut self.sub), frames)
    }

    fn close(self) {
        self.sub.finish().unwrap();
    }
}

fn count(frames: &[Frame], pick: impl Fn(&Frame) -> bool) -> usize {
    frames.iter().filter(|f| pick(f)).count()
}

fn is_sync(f: &Frame) -> bool {
    matches!(f, Frame::Sync { .. })
}

fn is_segment_after(f: &Frame) -> bool {
    matches!(f, Frame::SegmentAfter { .. })
}

/// Rows of `stream` in the `Rows` frames.
fn shipped_rows(frames: &[Frame], stream: &str) -> Vec<i64> {
    frames
        .iter()
        .flat_map(|f| match f {
            Frame::Rows { rows, .. } => rows
                .iter()
                .filter(|r| r.stream == stream)
                .map(|r| r.ts)
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// A copy from an empty archive is a full catch-up.
#[test]
fn an_empty_copy_resumes_as_a_full_catch_up() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=4);
    origin.seal(&["s"]);
    origin.rows("s", 5..=6);
    let link = connect(&o, &c);
    link.close();
    assert_eq!(readable(&c), readable(&o));
    origin.close();
}

/// Neither side sealed past the copy's watermark: the fast path ships only
/// the rows past the copy's newest, deletes nothing, and a quiet stream
/// ships nothing.
#[test]
fn a_resume_with_nothing_newly_sealed_ships_only_newer_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=3);
    origin.seal(&["s"]);
    origin.rows("s", 4..=5);
    origin.rows("quiet", 1..=2);
    connect(&o, &c).close();

    origin.rows("s", 6..=8);
    let link = connect(&o, &c);
    assert_eq!(count(&link.frames, is_sync), 0);
    assert_eq!(
        count(&link.frames, |f| matches!(f, Frame::Segment { .. })),
        0
    );
    assert_eq!(shipped_rows(&link.frames, "s"), vec![6, 7, 8]);
    assert!(shipped_rows(&link.frames, "quiet").is_empty());
    assert_eq!(link.opened.rows_replaced, 0);
    link.close();
    let report = Archive::open(&c)
        .unwrap()
        .verify(dendro::archive::Depth::Full)
        .unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(readable(&c), readable(&o));
    origin.close();
}

/// A seal on the origin while connected arrives as a `SegmentAfter` at the
/// copy's watermark, and rows past it stay live.
#[test]
fn a_connected_seal_arrives_as_a_segment_after_the_copys_watermark() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=3);
    origin.seal(&["s"]);
    let mut link = connect(&o, &c);
    origin.rows("s", 4..=6);
    link.poll(&o);
    origin.seal(&["s"]);
    origin.rows("s", [7]);
    let (applied, frames) = link.poll(&o);
    assert_eq!(count(&frames, is_sync), 0);
    let after: Vec<i64> = frames
        .iter()
        .filter_map(|f| match f {
            Frame::SegmentAfter { after, .. } => Some(*after),
            _ => None,
        })
        .collect();
    assert_eq!(after, vec![3]);
    assert_eq!(applied.rows_pruned, 0);
    link.close();
    assert_eq!(readable(&c), readable(&o));
    let db = Archive::open(&c).unwrap();
    let id = db.read_sources().unwrap()[0].id;
    assert_eq!(
        db.live_wal(id, "s")
            .unwrap()
            .iter()
            .map(|r| r.ts)
            .collect::<Vec<_>>(),
        vec![7]
    );
    origin.close();
}

/// A seal that outruns the publisher's polls is carried by the segment; on
/// version 2 that is not an error.
#[test]
fn a_seal_the_publisher_had_not_polled_is_carried_by_its_segment() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=2);
    let mut link = connect(&o, &c);
    origin.rows("s", 3..=5);
    origin.seal(&["s"]);
    origin.rows("s", [6]);
    link.poll(&o);
    link.close();
    assert_eq!(readable(&c), readable(&o));
    origin.close();
}

/// The origin seals while the copy is away: the copy's live rows are
/// replaced by the origin's segment, and no row is held twice.
#[test]
fn seals_while_disconnected_replace_the_copys_live_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=3);
    origin.seal(&["s"]);
    origin.rows("s", 4..=5);
    connect(&o, &c).close();

    origin.rows("s", 6..=7);
    origin.seal(&["s"]);
    origin.rows("s", [8]);
    let link = connect(&o, &c);
    assert_eq!(count(&link.frames, is_segment_after), 1);
    link.close();
    assert_eq!(readable(&c), readable(&o));
    origin.close();
}

/// The origin's first seal of a stream happens while the copy, which holds
/// it only live, is away.
#[test]
fn a_first_seal_while_disconnected_is_not_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=3);
    connect(&o, &c).close();
    origin.rows("s", 4..=5);
    origin.seal(&["s"]);
    let link = connect(&o, &c);
    link.close();
    assert_eq!(readable(&c), readable(&o));
    origin.close();
}

/// The origin evicts past the copy's newest row while the copy is away: the
/// span is reported, and the copy's rows stay readable.
#[test]
fn eviction_past_the_copys_newest_is_reported_and_the_copy_keeps_its_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=3);
    origin.seal(&["s"]);
    connect(&o, &c).close();

    origin.rows("s", 4..=6);
    origin.seal(&["s"]);
    origin.rows("s", 7..=9);
    origin.seal(&["s"]);
    origin.w.evict_before(7).unwrap();
    origin.rows("s", [10]);
    let link = connect(&o, &c);
    assert!(link.frames.iter().any(|f| matches!(
        f,
        Frame::Unavailable {
            after: 3,
            before: 7,
            ..
        }
    )));
    assert_eq!(link.opened.unavailable, 1);
    link.close();
    assert_eq!(
        readable(&c)["s"],
        vec![1, 2, 3, 7, 8, 9, 10],
        "the copy keeps 1..=3; 4..=6 were evicted before it got them"
    );
    origin.close();
}

/// Reconnect after losing a connection between segment frames and evicting
/// the segment the copy last received. The live poll path is covered by
/// `eviction_between_live_polls_reports_missing_rows`.
///
/// The copy keeps that segment. Segments retention removed before delivery
/// are reported as unavailable, including when retention emptied the stream.
#[test]
fn eviction_between_segment_frames_resumes_and_reports_missing_rows() {
    for cutoff in [4, 7, 10] {
        let dir = tempfile::tempdir().unwrap();
        let (o, c) = (dir.path().join("o"), dir.path().join("c"));
        let mut origin = Origin::create(&o);
        for first in [1, 4, 7] {
            origin.rows("s", first..=first + 2);
            origin.seal(&["s"]);
        }

        let (mut sub, request) = resume_copy(&c);
        let (_, mut frames) =
            ArchivePublisher::resuming(&Archive::open(&o).unwrap(), &request).unwrap();
        assert_eq!(count(&frames, |f| matches!(f, Frame::Segment { .. })), 3);
        let first_segment = frames
            .iter()
            .position(|f| matches!(f, Frame::Segment { meta, .. } if meta.last_ts == 3))
            .unwrap();
        let undelivered = frames.split_off(first_segment + 1);
        assert!(matches!(
            &undelivered[0],
            Frame::Segment { meta, .. } if meta.first_ts == 4
        ));
        assert_eq!(pump(frames, &mut sub).segments, 1);
        assert_eq!(readable(&c)["s"], vec![1, 2, 3]);

        // Retention commits after the first segment was received, before
        // the next frame is delivered. Discard the old connection's frames.
        let evicted = origin.w.evict_before(cutoff).unwrap();
        assert_eq!(evicted.segments, (cutoff / 3) as usize);
        origin.w.sync().unwrap();
        assert_eq!(
            Archive::open(&o)
                .unwrap()
                .read_segment_meta(origin.w.source_id(), "s")
                .unwrap()
                .len(),
            3 - evicted.segments
        );
        drop(undelivered);
        drop(sub);

        let (mut sub, request) = resume_copy(&c);
        let stream = &request.sources[0].streams[0];
        assert_eq!(stream.newest, 3);
        assert_eq!(stream.spans, vec![(1, 3)]);
        let (mut publisher, frames) =
            ArchivePublisher::resuming(&Archive::open(&o).unwrap(), &request).unwrap();
        let expected_unavailable = if cutoff == 4 {
            Vec::new()
        } else {
            vec![("s".to_string(), 3, cutoff)]
        };
        assert_eq!(unavailable(&frames), expected_unavailable);
        assert_eq!(count(&frames, is_sync), 0);
        assert_eq!(count(&frames, is_segment_after), 3 - evicted.segments);
        let applied = pump(frames, &mut sub);
        assert_eq!(applied.unavailable, expected_unavailable.len());
        assert_eq!(applied.rows_replaced, 0);
        assert!(!applied.gap, "retention is reported through unavailable");

        // The resumed connection also continues receiving new live rows.
        origin.rows("s", [10]);
        let frames = publisher.next(&Archive::open(&o).unwrap()).unwrap();
        assert_eq!(shipped_rows(&frames, "s"), vec![10]);
        assert_eq!(pump(frames, &mut sub).rows, 1);
        sub.finish().unwrap();
        let expected: Vec<i64> = (1..=3).chain(cutoff..=10).collect();
        assert_eq!(readable(&c)["s"], expected, "cutoff {cutoff}");
        origin.close();
    }
}

/// Retention between polls can remove every segment before the next live
/// poll, with or without a new live row making the stream visible again.
/// Report each missing range before shipping later rows.
#[test]
fn eviction_between_live_polls_reports_missing_rows() {
    for new_row_before_poll in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (o, c) = (dir.path().join("o"), dir.path().join("c"));
        let mut origin = Origin::create(&o);
        origin.rows("s", 1..=3);
        origin.seal(&["s"]);
        let mut link = connect(&o, &c);
        assert_eq!(link.opened.segments, 1);
        assert_eq!(readable(&c)["s"], vec![1, 2, 3]);

        // Neither segment reaches the copy before retention removes it,
        // along with the segment the copy last received.
        for first in [4, 7] {
            origin.rows("s", first..=first + 2);
            origin.seal(&["s"]);
        }
        assert_eq!(origin.w.evict_before(10).unwrap().segments, 3);
        origin.w.sync().unwrap();
        if new_row_before_poll {
            origin.rows("s", [10]);
        }

        let (applied, frames) = link.poll(&o);
        assert_eq!(unavailable(&frames), vec![("s".to_string(), 3, 10)]);
        assert_eq!(applied.unavailable, 1);
        assert!(!applied.gap, "retention is reported through unavailable");
        assert_eq!(applied.rows_replaced, 0);
        assert_eq!(count(&frames, is_sync), 0);
        assert_eq!(count(&frames, is_segment_after), 0);
        if new_row_before_poll {
            let gap = frames
                .iter()
                .position(|f| matches!(f, Frame::Unavailable { .. }))
                .unwrap();
            let rows = frames
                .iter()
                .position(|f| matches!(f, Frame::Rows { rows, .. } if !rows.is_empty()))
                .unwrap();
            assert!(gap < rows, "report the gap before rows beyond it");
            assert_eq!(shipped_rows(&frames, "s"), vec![10]);
        } else {
            assert_eq!(applied.rows, 0);
            assert_eq!(readable(&c)["s"], vec![1, 2, 3]);
        }
        let (applied, frames) = link.poll(&o);
        assert_eq!(applied.unavailable, 0, "do not repeat a reported range");
        assert!(unavailable(&frames).is_empty());
        let next_row = if new_row_before_poll { 10 } else { 20 };
        if !new_row_before_poll {
            origin.rows("s", [next_row]);
            let (applied, frames) = link.poll(&o);
            // Conservatively report a second range: the publisher cannot
            // distinguish sparse timestamps from a segment sealed and
            // evicted between polls. The seal path reports the same way.
            assert_eq!(unavailable(&frames), vec![("s".to_string(), 9, 20)]);
            assert_eq!(applied.unavailable, 1);
            assert_eq!(shipped_rows(&frames, "s"), vec![next_row]);
        }
        // A later seal must still resume from the copy's held segment and
        // live rows after the publisher advanced through the reported gap.
        origin.rows("s", next_row + 1..=next_row + 2);
        origin.seal(&["s"]);
        let (applied, _) = link.poll(&o);
        assert_eq!(applied.unavailable, 0);
        assert_eq!(applied.segments, 1);
        link.close();
        assert_eq!(
            readable(&c)["s"],
            vec![1, 2, 3, next_row, next_row + 1, next_row + 2]
        );

        // Once later rows are held, a reconnect cannot discover the old gap.
        // The live poll must have reported it when it first crossed it.
        let link = connect(&o, &c);
        assert_eq!(link.opened.unavailable, 0);
        link.close();
        origin.close();
    }
}

/// A stream the origin evicted to nothing is not refused.
#[test]
fn a_stream_evicted_to_nothing_is_not_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("gone", 1..=3);
    origin.seal(&["gone"]);
    origin.rows("s", 1..=3);
    connect(&o, &c).close();
    origin
        .w
        .evict_streams_before(100, Box::new(|s: &str| s == "gone"))
        .unwrap();
    origin.rows("s", 4..=5);
    let link = connect(&o, &c);
    link.close();
    assert_eq!(readable(&c)["gone"], vec![1, 2, 3]);
    assert_eq!(readable(&c)["s"], readable(&o)["s"]);
    origin.close();
}

/// Index entries continue after the copy's position: none twice, and the
/// rows built against the new ones are applied.
#[test]
fn index_entries_continue_after_the_copys_position() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    let entry = |ts: i64| dendro::archive::CallerRow {
        ts,
        blob: ts.to_le_bytes().to_vec(),
    };
    origin
        .w
        .caller_rows("idx", vec![entry(1), entry(2)])
        .unwrap();
    origin.rows("s", 1..=2);
    connect(&o, &c).close();

    origin
        .w
        .caller_rows("idx", vec![entry(2), entry(3)])
        .unwrap();
    origin.rows("s", 3..=4);
    let link = connect(&o, &c);
    assert_eq!(link.opened.index_entries, 2, "the second 2 and the 3");
    assert_eq!(link.opened.rows_skipped, 0);
    link.close();
    let entries = |path: &Path| {
        let db = Archive::open(path).unwrap();
        let id = db.read_sources().unwrap()[0].id;
        db.read_caller_rows(id, "idx", i64::MIN, i64::MAX)
            .unwrap()
            .iter()
            .map(|r| r.ts)
            .collect::<Vec<_>>()
    };
    assert_eq!(entries(&c), vec![1, 2, 2, 3]);
    assert_eq!(entries(&c), entries(&o));
    assert_eq!(readable(&c), readable(&o));
    origin.close();
}

/// A stream created on the origin while the copy was away ships from its
/// first row.
#[test]
fn a_stream_created_while_disconnected_ships_from_its_first_row() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=2);
    connect(&o, &c).close();
    origin.rows("new", 1..=3);
    origin.seal(&["new"]);
    origin.rows("new", [4]);
    connect(&o, &c).close();
    assert_eq!(readable(&c), readable(&o));
    origin.close();
}

/// A request ahead of the origin, as from an origin restored behind its
/// copy, is refused.
#[test]
fn a_request_ahead_of_the_origin_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c, b) = (
        dir.path().join("o"),
        dir.path().join("c"),
        dir.path().join("backup"),
    );
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=2);
    origin.close();
    std::fs::copy(&o, &b).unwrap();
    let mut db = Writer::open(&o, Box::new(Tags)).unwrap();
    let id = Archive::open(&o).unwrap().read_sources().unwrap()[0].id;
    let (mut w, _) = db.resume_source(id, 1_000).unwrap();
    w.wal(vec![row("s", 2_000)]).unwrap();
    drop(w);
    db.join().unwrap();
    connect(&o, &c).close();

    let (sub, request) = resume_copy(&c);
    let err = ArchivePublisher::resuming(&Archive::open(&b).unwrap(), &request)
        .unwrap_err()
        .to_string();
    assert!(err.contains("ahead of this archive"), "{err}");
    sub.finish().unwrap();
}

/// The origin merges segments across the copy's watermark, while connected
/// and while the copy is away: a `Sync` below the merge, then the merged
/// segment, and no row twice.
#[test]
fn a_merge_across_the_copys_watermark_syncs_below_it() {
    for connected in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (o, c) = (dir.path().join("o"), dir.path().join("c"));
        let mut origin = Origin::create(&o);
        origin.rows("s", 1..=2);
        origin.seal(&["s"]);
        origin.rows("s", 3..=4);
        origin.seal(&["s"]);
        let mut link = Some(connect(&o, &c));
        origin.rows("s", 5..=6);
        // The copy takes 5 and 6 live, and its watermark stays 4.
        if connected {
            link.as_mut().unwrap().poll(&o);
        } else {
            link.take().unwrap().close();
        }
        origin.seal(&["s"]);
        // Merge [3, 4] and [5, 6] into [3, 6], as compaction does, in one
        // transaction: the copy's watermark 4 is inside the merge.
        origin.close();
        let mut db = ArchiveMut::open(&o).unwrap();
        let id = db.read_sources().unwrap()[0].id;
        let metas = db.read_segment_meta(id, "s").unwrap();
        db.transaction(|tx| {
            for (seq, m) in &metas {
                if m.first_ts >= 3 {
                    tx.delete_segment(id, "s", *seq)?;
                }
            }
            tx.insert_segment(
                id,
                "s",
                100,
                &SegmentMeta {
                    rows: 4,
                    first_ts: 3,
                    last_ts: 6,
                },
                &tags(3..=6),
            )
        })
        .unwrap();
        // A new segment past the merge, so the merge reaches the copy.
        let rows: Vec<WalRow> = (7..=8).map(|t| row("s", t)).collect();
        db.transaction(|tx| {
            tx.insert_wal_rows(id, &rows)?;
            tx.insert_segment(
                id,
                "s",
                101,
                &SegmentMeta {
                    rows: 2,
                    first_ts: 7,
                    last_ts: 8,
                },
                &tags(7..=8),
            )
        })
        .unwrap();
        drop(db);

        let frames = if let Some(mut link) = link {
            let (_, frames) = link.poll(&o);
            link.close();
            frames
        } else {
            let link = connect(&o, &c);
            let frames = link.frames.clone();
            link.close();
            frames
        };
        assert!(
            frames
                .iter()
                .any(|f| matches!(f, Frame::Sync { at: 2, .. })),
            "connected {connected}: {frames:?}"
        );
        assert_eq!(readable(&c), readable(&o), "connected {connected}");
    }
}

/// A `Sync` whose commit fails changes nothing: the segments it would
/// remove stay and the live rows stay. A retry after the fault clears
/// leaves the copy holding what the origin holds.
#[test]
fn a_sync_whose_commit_fails_changes_nothing_and_a_retry_applies_it() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=2);
    origin.seal(&["s"]);
    origin.rows("s", 3..=4);
    origin.seal(&["s"]);
    origin.rows("s", 5..=6);
    connect(&o, &c).close();
    origin.seal(&["s"]);
    origin.close();
    // Merge [3, 4] and [5, 6] into [3, 6] across the copy's watermark 4, and
    // add rows past it, so the resume ships a `Sync` at 2.
    put(&o, &[3, 5], &[(1, 3, 6)]);
    {
        let mut db = ArchiveMut::open(&o).unwrap();
        let id = db.read_sources().unwrap()[0].id;
        let rows: Vec<WalRow> = (7..=8).map(|t| row("s", t)).collect();
        db.transaction(|tx| tx.insert_wal_rows(id, &rows)).unwrap();
    }
    let segments = |p: &Path| -> Vec<(i64, i64)> {
        let db = Archive::open(p).unwrap();
        let id = db.read_sources().unwrap()[0].id;
        db.read_segment_meta(id, "s")
            .unwrap()
            .into_iter()
            .map(|(_, m)| (m.first_ts, m.last_ts))
            .collect()
    };
    let wal = |p: &Path| -> Vec<i64> {
        let db = Archive::open(p).unwrap();
        let id = db.read_sources().unwrap()[0].id;
        db.read_wal(id, "s").unwrap().iter().map(|r| r.ts).collect()
    };
    assert_eq!(segments(&c), vec![(1, 2), (3, 4)]);
    assert_eq!(wal(&c), vec![5, 6]);

    let faults = dendro::archive::Faults::new();
    let writer = Writer::open_with_faults(&c, Box::new(Tags), &faults).unwrap();
    let (mut sub, request) = Subscriber::resume(writer).unwrap();
    let request = ResumeRequest::decode(&request.encode().unwrap()).unwrap();
    let db = Archive::open(&o).unwrap();
    let (mut publisher, mut frames) = ArchivePublisher::resuming(&db, &request).unwrap();
    frames.extend(publisher.next(&db).unwrap());
    let sync_at = frames
        .iter()
        .position(|f| matches!(f, Frame::Sync { at: 2, .. }))
        .unwrap_or_else(|| panic!("{frames:?}"));
    // Every write of the `Sync` fails, past the writer's retries.
    sub.apply_all(frames[..sync_at].to_vec()).unwrap();
    sub.sync().unwrap();
    faults.fail_from_next();
    let err = sub.apply(frames[sync_at].clone()).unwrap_err().to_string();
    assert!(
        err.contains("injected fault"),
        "the failed commit fails the sync: {err}"
    );
    faults.clear();
    assert!(faults.fired());
    drop(sub);

    assert_eq!(segments(&c), vec![(1, 2), (3, 4)], "a segment went");
    assert_eq!(wal(&c), vec![5, 6], "a row went");

    // Without the fault, the same resume applies the sync, and the copy
    // holds what the origin holds.
    connect(&o, &c).close();
    assert_eq!(readable(&c), readable(&o));
    assert_eq!(wal(&c), vec![7, 8]);
}

/// The origin resumes a source the copy had finalized: the copy is
/// un-finalized and the new rows arrive.
#[test]
fn an_origin_resumed_after_the_copy_finalized_reopens_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let (archive, mut w) = Writer::single(
        &o,
        Box::new(Tags),
        SourceMeta {
            labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
            metadata: BTreeMap::new(),
            clock_anchor_wall_ns: 0,
        },
    )
    .unwrap();
    w.wal(vec![row("s", 1)]).unwrap();
    archive.finalize_single(w, (1, 0)).unwrap();
    connect(&o, &c).close();
    let complete = |p: &Path| Archive::open(p).unwrap().read_sources().unwrap()[0].complete;
    assert!(complete(&c));

    let mut db = Writer::open(&o, Box::new(Tags)).unwrap();
    let id = Archive::open(&o).unwrap().read_sources().unwrap()[0].id;
    let (mut w, _) = db.resume_source(id, 1_000).unwrap();
    w.wal(vec![row("s", 1_001)]).unwrap();
    w.sync().unwrap();
    let link = connect(&o, &c);
    assert!(!complete(&c));
    link.close();
    drop(w);
    db.join().unwrap();
    assert_eq!(readable(&c), readable(&o));
}

/// A chain: A to B, then B to C. C resumes from B and holds A's rows once.
#[test]
fn a_chained_copy_resumes_from_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b, c) = (
        dir.path().join("a"),
        dir.path().join("b"),
        dir.path().join("c"),
    );
    let mut origin = Origin::create(&a);
    origin.rows("s", 1..=3);
    origin.seal(&["s"]);
    origin.rows("s", 4..=5);
    connect(&a, &b).close();
    connect(&b, &c).close();

    origin.rows("s", 6..=7);
    origin.seal(&["s"]);
    origin.rows("s", [8]);
    connect(&a, &b).close();
    connect(&b, &c).close();
    assert_eq!(readable(&b), readable(&a));
    assert_eq!(readable(&c), readable(&a));
    origin.close();
}

/// Write `frames` through the version 2 codec with the first one `lose`
/// picks left out of the bytes, and apply what the reader returns until it
/// fails; the reader's error.
fn apply_losing(frames: &[Frame], sub: &mut Subscriber, lose: impl Fn(&Frame) -> bool) -> String {
    let mut w = FrameWriter::new(Vec::new(), PROTOCOL_VERSION_2).unwrap();
    let mut ends = vec![w.get_ref().len()];
    for f in frames {
        w.write(f).unwrap();
        ends.push(w.get_ref().len());
    }
    let bytes = w.into_inner();
    let lost = frames.iter().position(lose).expect("a frame to lose");
    let mut cut = bytes[..ends[lost]].to_vec();
    cut.extend_from_slice(&bytes[ends[lost + 1]..]);
    let mut reader = FrameReader::new(std::io::Cursor::new(cut)).unwrap();
    loop {
        match reader.next_frame() {
            Ok(Some(f)) => {
                sub.apply(f).unwrap();
            }
            Ok(None) => panic!("the loss was not detected"),
            Err(e) => break e.to_string(),
        }
    }
}

/// A `Segment`, `Rows` or `Index` frame lost between the writer and the
/// reader stops the stream at the reader when the next frame arrives, and a
/// resume afterwards completes the copy.
#[test]
fn a_frame_lost_in_transit_stops_the_stream_and_resume_completes_the_copy() {
    type Pick = fn(&Frame) -> bool;
    let kinds: [(&str, Pick); 3] = [
        ("Segment", |f| matches!(f, Frame::Segment { .. })),
        (
            "Rows",
            |f| matches!(f, Frame::Rows { rows, .. } if !rows.is_empty()),
        ),
        ("Index", |f| matches!(f, Frame::Index { .. })),
    ];
    for (kind, lose) in kinds {
        let dir = tempfile::tempdir().unwrap();
        let (o, c) = (dir.path().join("o"), dir.path().join("c"));
        let mut origin = Origin::create(&o);
        origin
            .w
            .caller_rows(
                "idx",
                vec![dendro::archive::CallerRow {
                    ts: 1,
                    blob: vec![1],
                }],
            )
            .unwrap();
        origin.rows("s", 1..=2);
        origin.seal(&["s"]);
        origin.rows("s", 3..=4);

        let (mut sub, request) = resume_copy(&c);
        let db = Archive::open(&o).unwrap();
        let (mut publisher, mut frames) = ArchivePublisher::resuming(&db, &request).unwrap();
        frames.extend(publisher.next(&db).unwrap());
        // The next poll's keepalive: a stream that ends just after a lost
        // frame reads as a clean end until the next frame arrives.
        frames.extend(publisher.next(&db).unwrap());
        let err = apply_losing(&frames, &mut sub, lose);
        assert!(err.contains("was next"), "{kind}: {err}");
        sub.finish().unwrap();

        connect(&o, &c).close();
        assert_eq!(readable(&c), readable(&o), "{kind}");
        origin.close();
    }
}

/// A lost `SegmentAfter` that ends below the copy's newest row moves no
/// timestamp the copy could compare; the frame number detects it.
#[test]
fn a_lost_segment_ending_below_the_copys_newest_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=7);
    origin.close();
    let mut link = connect(&o, &c);
    // A segment of 1..=5, while the copy holds 1..=7 live.
    put(&o, &[], &[(0, 1, 5)]);
    let db = Archive::open(&o).unwrap();
    let mut frames = link.publisher.next(&db).unwrap();
    // The next poll's keepalive, so the loss is seen.
    frames.extend(link.publisher.next(&db).unwrap());
    let err = apply_losing(&frames, &mut link.sub, is_segment_after);
    assert!(err.contains("was next"), "{err}");
    link.close();
    connect(&o, &c).close();
    assert_eq!(readable(&c), readable(&o));
}

/// A segment above `MAX_FRAME_BYTES` is sent in parts and adopted whole.
#[test]
fn a_segment_above_the_frame_limit_is_adopted_whole() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let origin = Origin::create(&o);
    origin.close();
    let mut db = ArchiveMut::open(&o).unwrap();
    let id = db.read_sources().unwrap()[0].id;
    let mut bytes = tags(1..=2);
    bytes.resize(dendro::replicate::wire::MAX_FRAME_BYTES + 1, b' ');
    db.insert_segment(
        id,
        "s",
        0,
        &SegmentMeta {
            rows: 2,
            first_ts: 1,
            last_ts: 2,
        },
        &bytes,
    )
    .unwrap();
    drop(db);
    let (mut sub, request) = resume_copy(&c);
    let (_, frames) = ArchivePublisher::resuming(&Archive::open(&o).unwrap(), &request).unwrap();
    let applied = pump(frames, &mut sub);
    assert_eq!(applied.segments, 1);
    sub.finish().unwrap();
    let db = Archive::open(&c).unwrap();
    let id = db.read_sources().unwrap()[0].id;
    let segs = db
        .segments_overlapping(id, "s", i64::MIN, i64::MAX)
        .unwrap();
    assert_eq!(segs.len(), 1);
    assert_eq!(segs[0].bytes, bytes);
}

/// The origin discards live rows its encoder cannot seal, then writes and
/// seals new ones: the copy's own copies of the discarded rows do not seal
/// either, are deleted and counted, and the copy keeps running.
#[test]
fn a_discard_before_the_first_seal_does_not_stop_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1000..=1002);
    connect(&o, &c).close();
    origin
        .w
        .discard_live_rows(Box::new(|s: &str| s == "s"))
        .unwrap();
    origin.rows("s", 2000..=2001);
    origin.seal(&["s"]);
    origin.rows("s", [2002]);
    let link = connect(&o, &c);
    assert_eq!(link.opened.rows_unsealable, 3);
    link.close();
    assert_eq!(readable(&c), readable(&o));
    origin.close();
}

/// Retention on the origin past the copy's watermark while connected, then a
/// seal: a `Sync` seals the copy's live rows the origin evicted, so they stay
/// readable, where a `SegmentAfter` alone would delete them.
#[test]
fn connected_eviction_past_the_copys_watermark_syncs_and_keeps_its_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=3);
    origin.seal(&["s"]);
    let mut link = connect(&o, &c);
    origin.rows("s", 4..=6);
    link.poll(&o);
    origin.seal(&["s"]);
    origin.rows("s", 7..=9);
    origin.seal(&["s"]);
    origin.w.evict_before(7).unwrap();
    origin.rows("s", [10]);
    let (applied, frames) = link.poll(&o);
    assert!(frames
        .iter()
        .any(|f| matches!(f, Frame::Sync { at: 6, .. })));
    assert_eq!(applied.rows_replaced, 0);
    link.close();
    assert_eq!(readable(&c)["s"], (1..=10).collect::<Vec<_>>());
    assert_eq!(readable(&o)["s"], vec![7, 8, 9, 10]);
    origin.close();
}

/// A caller-row name the origin evicted to nothing is not refused as ahead
/// of it.
#[test]
fn a_caller_row_name_evicted_to_nothing_is_not_ahead() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    let entry = |ts: i64| dendro::archive::CallerRow {
        ts,
        blob: ts.to_le_bytes().to_vec(),
    };
    origin
        .w
        .caller_rows("idx", vec![entry(1), entry(2)])
        .unwrap();
    origin.rows("s", [5]);
    connect(&o, &c).close();
    origin.w.evict_before(3).unwrap();
    origin.rows("s", [6]);
    let link = connect(&o, &c);
    link.close();
    assert_eq!(readable(&c), readable(&o));
    origin.close();
}

fn offsets(path: &Path) -> Vec<(i64, i64)> {
    let db = Archive::open(path).unwrap();
    let id = db.read_sources().unwrap()[0].id;
    db.read_clock_offsets(id).unwrap()
}

/// Clock offsets the origin recorded while the copy was away arrive on
/// resume.
#[test]
fn clock_offsets_recorded_while_disconnected_arrive() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=2);
    origin.seal(&["s"]);
    connect(&o, &c).close();
    origin.rows("s", 3..=4);
    origin.seal(&["s"]);
    connect(&o, &c).close();
    assert_eq!(offsets(&c), offsets(&o));
    assert_eq!(offsets(&o).len(), 2);
    origin.close();
}

/// A copy a version 1 subscriber sealed with its own boundaries: the sync
/// point goes below both sides' segments, the copy's are replaced by the
/// origin's, and no row is lost or held twice.
#[test]
fn a_copy_with_its_own_segment_boundaries_resyncs_below_them() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=5);
    origin.close();
    // A version 1 copy that seals 1..=5 as one segment.
    {
        let db = Archive::open(&o).unwrap();
        let (mut publisher, mut frames) = ArchivePublisher::catching_up(&db, i64::MIN).unwrap();
        frames.extend(publisher.next(&db).unwrap());
        let mut sub = Subscriber::new(Writer::create(&c, Box::new(Tags)).unwrap());
        sub.apply_all(frames).unwrap();
        sub.seal(0, vec!["s".to_string()]).unwrap();
        sub.finish().unwrap();
    }
    // The origin seals the same rows as [1, 3] and [4, 6].
    let mut db = Writer::open(&o, Box::new(Tags)).unwrap();
    let id = Archive::open(&o).unwrap().read_sources().unwrap()[0].id;
    let (mut w, _) = db.resume_source(id, 1_000).unwrap();
    w.sync().unwrap();
    drop(w);
    db.join().unwrap();
    let mut db = ArchiveMut::open(&o).unwrap();
    db.transaction(|tx| {
        tx.insert_wal_rows(id, &[row("s", 6)])?;
        tx.insert_segment(
            id,
            "s",
            0,
            &SegmentMeta {
                rows: 3,
                first_ts: 1,
                last_ts: 3,
            },
            &tags(1..=3),
        )?;
        tx.insert_segment(
            id,
            "s",
            1,
            &SegmentMeta {
                rows: 3,
                first_ts: 4,
                last_ts: 6,
            },
            &tags(4..=6),
        )
    })
    .unwrap();
    drop(db);

    let link = connect(&o, &c);
    assert!(link
        .frames
        .iter()
        .any(|f| matches!(f, Frame::Sync { at: 0, .. })));
    assert_eq!(link.opened.rows_replaced, 5);
    link.close();
    assert_eq!(readable(&c), readable(&o));
}

fn unavailable(frames: &[Frame]) -> Vec<(String, i64, i64)> {
    frames
        .iter()
        .filter_map(|f| match f {
            Frame::Unavailable {
                stream,
                after,
                before,
                ..
            } => Some((stream.clone(), *after, *before)),
            _ => None,
        })
        .collect()
}

/// Rewrite the origin's or copy's segments of `s` in one transaction:
/// delete those whose `first_ts` is listed, insert `(seq, first, last)`.
fn put(path: &Path, delete: &[i64], insert: &[(u64, i64, i64)]) {
    let mut db = ArchiveMut::open(path).unwrap();
    let id = db.read_sources().unwrap()[0].id;
    let metas = db.read_segment_meta(id, "s").unwrap();
    db.transaction(|tx| {
        for (seq, m) in &metas {
            if delete.contains(&m.first_ts) {
                tx.delete_segment(id, "s", *seq)?;
            }
        }
        for (seq, a, b) in insert {
            tx.insert_segment(
                id,
                "s",
                *seq,
                &SegmentMeta {
                    rows: (b - a + 1) as u64,
                    first_ts: *a,
                    last_ts: *b,
                },
                &tags(*a..=*b),
            )?;
        }
        Ok(())
    })
    .unwrap();
}

/// While connected, the origin seals and evicts past the copy's newest row
/// between two polls: the span is reported, as on resume.
#[test]
fn a_connected_seal_and_eviction_between_polls_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=3);
    origin.seal(&["s"]);
    let mut link = connect(&o, &c);
    origin.rows("s", 4..=6);
    origin.seal(&["s"]);
    origin.rows("s", 7..=9);
    origin.seal(&["s"]);
    origin.w.evict_before(7).unwrap();
    origin.rows("s", [10]);
    let (applied, frames) = link.poll(&o);
    assert_eq!(unavailable(&frames), vec![("s".to_string(), 3, 7)]);
    assert_eq!(applied.unavailable, 1);
    link.close();
    assert_eq!(readable(&c)["s"], vec![1, 2, 3, 7, 8, 9, 10]);
    origin.close();
}

/// A stream the origin evicted to nothing after rows the copy never had:
/// the span is reported, and a later seal of the stream reaches the copy
/// through a sync point instead of stopping it.
#[test]
fn a_stream_evicted_to_nothing_past_the_copy_is_reported_and_continues() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("gone", 1..=3);
    origin.rows("s", 1..=3);
    connect(&o, &c).close();
    origin.rows("gone", 4..=6);
    origin.seal(&["gone"]);
    origin
        .w
        .evict_streams_before(100, Box::new(|s: &str| s == "gone"))
        .unwrap();
    origin.rows("s", 4..=5);
    let mut link = connect(&o, &c);
    assert_eq!(unavailable(&link.frames), vec![("gone".to_string(), 3, 7)]);
    origin.rows("gone", 200..=201);
    origin.seal(&["gone"]);
    link.poll(&o);
    link.close();
    assert_eq!(readable(&c)["gone"], vec![1, 2, 3, 200, 201]);
    assert_eq!(readable(&c)["s"], readable(&o)["s"]);
    origin.close();
}

/// The opening batch ends with the copy holding live rows past what this
/// publisher shipped; a seal and an eviction before the first poll must not
/// delete them.
#[test]
fn live_rows_the_copy_kept_at_open_survive_a_seal_before_the_first_poll() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=10);
    origin.seal(&["s"]);
    origin.rows("s", 11..=20);
    connect(&o, &c).close();
    origin.close();
    put(&o, &[], &[(1, 11, 15)]);

    let (mut sub, request) = resume_copy(&c);
    let (mut publisher, frames) =
        ArchivePublisher::resuming(&Archive::open(&o).unwrap(), &request).unwrap();
    pump(frames, &mut sub);
    {
        let mut db = ArchiveMut::open(&o).unwrap();
        let id = db.read_sources().unwrap()[0].id;
        let rows: Vec<WalRow> = (21..=25).map(|t| row("s", t)).collect();
        db.transaction(|tx| tx.insert_wal_rows(id, &rows)).unwrap();
        drop(db);
        put(&o, &[], &[(2, 16, 20), (3, 21, 25)]);
        let mut db = ArchiveMut::open(&o).unwrap();
        db.evict_before(id, 21).unwrap();
    }
    let frames = publisher.next(&Archive::open(&o).unwrap()).unwrap();
    assert!(frames
        .iter()
        .any(|f| matches!(f, Frame::Sync { at: 20, .. })));
    let applied = pump(frames, &mut sub);
    assert_eq!(applied.rows_pruned, 0);
    sub.finish().unwrap();
    assert_eq!(readable(&c)["s"], (1..=25).collect::<Vec<_>>());
}

/// A source the request does not name ships from `since_for_new_sources`,
/// as `catching_up` from it would.
#[test]
fn a_new_source_ships_from_since_for_new_sources() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=10);
    origin.seal(&["s"]);
    origin.rows("s", 101..=105);
    origin.close();
    let db = Archive::open(&o).unwrap();
    let (mut sub, mut request) = resume_copy(&c);
    request.since_for_new_sources = 100;
    let (mut publisher, mut frames) = ArchivePublisher::resuming(&db, &request).unwrap();
    frames.extend(publisher.next(&db).unwrap());
    assert_eq!(count(&frames, is_sync), 0);
    pump(frames, &mut sub);
    sub.finish().unwrap();
    assert_eq!(readable(&c)["s"], (101..=105).collect::<Vec<_>>());
}

/// The copy's spans a `Sync` deleted are forgotten: a stale span would
/// contain the next sync point and refuse the stream.
#[test]
fn spans_a_sync_deleted_do_not_block_a_later_sync() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    Origin::create(&o).close();
    put(&o, &[], &[(0, 1, 10), (1, 11, 20), (2, 21, 25)]);
    connect(&o, &c).close();
    // The copy merges [11, 20] and [21, 25] into [11, 25].
    put(&c, &[11, 21], &[(100, 11, 25)]);
    let mut link = connect(&o, &c);
    // The origin merges [21, 25] with new rows into [21, 35].
    put(&o, &[21], &[(3, 21, 35)]);
    link.poll(&o);
    // And again across the copy's watermark, then evicts below 21.
    put(&o, &[21], &[(4, 21, 40), (5, 41, 45)]);
    {
        let mut db = ArchiveMut::open(&o).unwrap();
        let id = db.read_sources().unwrap()[0].id;
        db.evict_before(id, 21).unwrap();
    }
    link.poll(&o);
    link.close();
    assert_eq!(readable(&c)["s"], (1..=45).collect::<Vec<_>>());
}

/// A caller-row position past the origin's entries at the same `ts` is
/// ahead of it, and refused.
#[test]
fn a_caller_row_position_ahead_of_the_origin_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    let entry = |ts: i64| dendro::archive::CallerRow {
        ts,
        blob: ts.to_le_bytes().to_vec(),
    };
    origin.w.caller_rows("idx", vec![entry(1)]).unwrap();
    origin.rows("s", [1]);
    let backup = dir.path().join("backup");
    origin.w.sync().unwrap();
    origin.close();
    std::fs::copy(&o, &backup).unwrap();
    let mut origin = Writer::open(&o, Box::new(Tags)).unwrap();
    let id = Archive::open(&o).unwrap().read_sources().unwrap()[0].id;
    let (mut w, _) = origin.resume_source(id, 1_000).unwrap();
    w.caller_rows("idx", vec![entry(1)]).unwrap();
    w.sync().unwrap();
    drop(w);
    origin.join().unwrap();
    connect(&o, &c).close();

    // The copy holds two entries at 1; the backup holds one.
    let (sub, request) = resume_copy(&c);
    assert_eq!(request.sources[0].caller_rows[0].at_ts, 2);
    let err = ArchivePublisher::resuming(&Archive::open(&backup).unwrap(), &request)
        .unwrap_err()
        .to_string();
    assert!(err.contains("caller-row name `idx`"), "{err}");
    sub.finish().unwrap();
}

/// Several sources on one connection resume independently, and a source
/// created on the origin while connected is caught up and tailed.
#[test]
fn several_sources_and_one_created_while_connected_resume_independently() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let meta = |name: &str| SourceMeta {
        labels: BTreeMap::from([("source".to_string(), name.to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    };
    let mut archive = Writer::create(&o, Box::new(Tags)).unwrap();
    let mut a = archive.add_source(meta("a")).unwrap();
    let mut b = archive.add_source(meta("b")).unwrap();
    a.wal((1..=3).map(|t| row("s", t)).collect()).unwrap();
    a.seal(vec!["s".to_string()]).unwrap();
    b.wal((1..=2).map(|t| row("s", t)).collect()).unwrap();
    b.sync().unwrap();
    a.sync().unwrap();
    connect(&o, &c).close();

    a.wal((4..=5).map(|t| row("s", t)).collect()).unwrap();
    a.seal(vec!["s".to_string()]).unwrap();
    b.wal((3..=4).map(|t| row("s", t)).collect()).unwrap();
    b.sync().unwrap();
    a.sync().unwrap();
    let mut link = connect(&o, &c);
    let mut later = archive.add_source(meta("later")).unwrap();
    later.wal((1..=2).map(|t| row("s", t)).collect()).unwrap();
    later.seal(vec!["s".to_string()]).unwrap();
    later.wal(vec![row("s", 3)]).unwrap();
    later.sync().unwrap();
    let (_, mut frames) = link.poll(&o);
    later.wal(vec![row("s", 4)]).unwrap();
    later.seal(vec!["s".to_string()]).unwrap();
    later.sync().unwrap();
    frames.extend(link.poll(&o).1);
    // The new source's catch-up ships its first segment, and its second
    // seal goes out after it, with no `Sync` and nothing sent twice.
    let ordinal = 2;
    assert!(!frames
        .iter()
        .any(|f| matches!(f, Frame::Sync { source, .. } if *source == ordinal)));
    let after: Vec<i64> = frames
        .iter()
        .filter_map(|f| match f {
            Frame::SegmentAfter { source, after, .. } if *source == ordinal => Some(*after),
            _ => None,
        })
        .collect();
    assert_eq!(after, vec![2]);
    link.close();

    let by_source = |path: &Path| {
        let db = Archive::open(path).unwrap();
        let mut out = BTreeMap::new();
        for rec in db.read_sources().unwrap() {
            let mut ts: Vec<i64> = Vec::new();
            for seg in db
                .segments_overlapping(rec.id, "s", i64::MIN, i64::MAX)
                .unwrap()
            {
                let text = String::from_utf8(seg.bytes).unwrap();
                ts.extend(text.split(',').map(|t| t.parse::<i64>().unwrap()));
            }
            ts.extend(db.live_wal(rec.id, "s").unwrap().iter().map(|r| r.ts));
            out.insert(rec.uuid.unwrap(), ts);
        }
        out
    };
    assert_eq!(by_source(&c).len(), 3);
    assert_eq!(by_source(&c), by_source(&o));
    drop((a, b, later));
    archive.join().unwrap();
}

/// A stream with more segments than a request lists still resumes: the
/// request carries the newest 256 spans, and the sync point is the copy's
/// watermark.
#[test]
fn a_copy_with_more_segments_than_a_request_lists_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    Origin::create(&o).close();
    let spans: Vec<(u64, i64, i64)> = (0..300)
        .map(|i| (i as u64, i * 10 + 1, i * 10 + 10))
        .collect();
    put(&o, &[], &spans);
    connect(&o, &c).close();
    put(&o, &[], &[(300, 3001, 3010)]);
    let (sub, request) = resume_copy(&c);
    assert_eq!(request.sources[0].streams[0].spans.len(), 256);
    assert_eq!(request.sources[0].streams[0].watermark(), Some(3000));
    sub.finish().unwrap();
    let link = connect(&o, &c);
    assert_eq!(count(&link.frames, is_sync), 0);
    link.close();
    assert_eq!(readable(&c), readable(&o));
}

/// The limit WIRE.md §8.2 states: a sync point below the listed spans can be
/// inside a segment the request left out. The copy refuses that `Sync`, the
/// source stops, and the copy loses nothing.
#[test]
fn a_sync_point_inside_an_unlisted_segment_is_refused_by_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    Origin::create(&o).close();
    let spans: Vec<(u64, i64, i64)> = (0..300)
        .map(|i| (i as u64, i * 10 + 1, i * 10 + 10))
        .collect();
    put(&o, &[], &spans);
    connect(&o, &c).close();
    let before = readable(&c);
    // The origin's segments become one with other boundaries: [5, 3005]
    // contains the copy's watermark, so the point falls to 4, inside the
    // copy's oldest segment [1, 10], which the request does not list.
    let firsts: Vec<i64> = spans.iter().map(|(_, a, _)| *a).collect();
    put(&o, &firsts, &[(400, 5, 3005)]);
    let (mut sub, request) = resume_copy(&c);
    let (_, frames) = ArchivePublisher::resuming(&Archive::open(&o).unwrap(), &request).unwrap();
    assert!(frames
        .iter()
        .any(|f| matches!(f, Frame::Sync { at: 4, .. })));
    let mut w = FrameWriter::new(Vec::new(), PROTOCOL_VERSION_2).unwrap();
    for f in &frames {
        w.write(f).unwrap();
    }
    let mut reader = FrameReader::new(std::io::Cursor::new(w.into_inner())).unwrap();
    let mut refused = None;
    while let Some(f) = reader.next_frame().unwrap() {
        if let Err(e) = sub.apply(f) {
            refused.get_or_insert(e.to_string());
        }
    }
    let refused = refused.expect("the copy refuses the sync point");
    assert!(refused.contains("inside the copy's segment"), "{refused}");
    assert!(sub.finish().is_err());
    assert_eq!(readable(&c), before);
}

/// An interval whose rows exceed one frame goes out as several `Rows` frames
/// with one `seq` on version 2 too, and every row arrives.
#[test]
fn an_interval_larger_than_a_frame_arrives_whole_on_version_2() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", [1]);
    let mut link = connect(&o, &c);
    let n = dendro::replicate::wire::MAX_FRAME_BYTES / (1 << 20) + 6;
    let rows: Vec<WalRow> = (2..2 + n as i64)
        .map(|ts| WalRow {
            stream: "s".to_string(),
            ts,
            wall_offset: 0,
            row: vec![7; 1 << 20],
        })
        .collect();
    origin.w.wal(rows).unwrap();
    origin.w.sync().unwrap();
    let (applied, frames) = link.poll(&o);
    let parts: Vec<u64> = frames
        .iter()
        .filter_map(|f| match f {
            Frame::Rows { seq, rows, .. } if !rows.is_empty() => Some(*seq),
            _ => None,
        })
        .collect();
    assert!(parts.len() >= 2, "{} parts", parts.len());
    assert!(parts.windows(2).all(|p| p[0] == p[1]), "one seq: {parts:?}");
    assert_eq!(applied.rows, n);
    assert!(!applied.gap);
    link.close();
    assert_eq!(readable(&c), readable(&o));
    origin.close();
}

/// The copy holds live rows the origin has since sealed and evicted, with
/// newer rows after them: the sync point is the copy's newest row, above its
/// watermark, and the copy seals those rows itself, so they stay readable.
#[test]
fn rows_the_copy_holds_live_that_the_origin_evicted_are_sealed_by_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=3);
    origin.seal(&["s"]);
    origin.rows("s", 4..=6);
    connect(&o, &c).close();
    origin.seal(&["s"]);
    origin.rows("s", 7..=9);
    origin.seal(&["s"]);
    origin.w.evict_before(7).unwrap();
    let link = connect(&o, &c);
    assert!(link
        .frames
        .iter()
        .any(|f| matches!(f, Frame::Sync { at: 6, .. })));
    assert_eq!(link.opened.rows_unsealable, 0);
    link.close();
    assert_eq!(readable(&c)["s"], (1..=9).collect::<Vec<_>>());
    let db = Archive::open(&c).unwrap();
    let id = db.read_sources().unwrap()[0].id;
    assert!(db.live_wal(id, "s").unwrap().is_empty(), "4..=6 sealed");
    origin.close();
}

/// A `Sync` over live rows the origin discarded, some of which the copy's
/// encoder refuses: the encoder's error covers the batch, so all of them are
/// deleted and counted unsealable, and the span is reported.
#[test]
fn discarded_rows_the_copys_encoder_refuses_are_counted_unsealable() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    // 998 and 999 encode on their own; 1000..=1002 do not.
    origin.rows("s", 998..=1002);
    connect(&o, &c).close();
    origin
        .w
        .discard_live_rows(Box::new(|_: &str| true))
        .unwrap();
    origin.rows("s", 2000..=2001);
    origin.seal(&["s"]);
    let link = connect(&o, &c);
    assert!(link
        .frames
        .iter()
        .any(|f| matches!(f, Frame::Sync { at: 1002, .. })));
    assert_eq!(link.opened.rows_unsealable, 5);
    assert_eq!(link.opened.unavailable, 1);
    link.close();
    assert_eq!(readable(&c), readable(&o));
    origin.close();
}

/// The origin merges its oldest segments, all at or below the copy's
/// watermark: nothing is shipped again and no row is held twice.
#[test]
fn a_merge_of_the_origins_oldest_segments_ships_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    Origin::create(&o).close();
    put(&o, &[], &[(0, 1, 2), (1, 3, 4), (2, 5, 6)]);
    let mut link = connect(&o, &c);
    // Under the first merged segment's seq, as compaction does: a segment's
    // seq orders it in time among the stream's others (FORMAT-v6.md §5.2).
    put(&o, &[1, 3], &[(0, 1, 4)]);
    let (applied, frames) = link.poll(&o);
    assert_eq!(
        count(&frames, is_sync) + count(&frames, is_segment_after),
        0
    );
    assert_eq!(applied.segments, 0);
    link.close();
    let link = connect(&o, &c);
    assert_eq!(link.opened.segments, 0);
    link.close();
    assert_eq!(readable(&c)["s"], (1..=6).collect::<Vec<_>>());
}

/// The origin seals part of what the copy holds live and leaves the rest
/// live: the sync point is the copy's watermark, the rows past the segment
/// stay on the copy, and nothing is dropped as late or repeated.
#[test]
fn rows_the_origin_left_live_below_the_copys_newest_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=3);
    origin.seal(&["s"]);
    origin.rows("s", 4..=5);
    connect(&o, &c).close();
    origin.close();
    // A segment of 4 alone; 5 stays live on the origin.
    put(&o, &[], &[(1, 4, 4)]);
    let link = connect(&o, &c);
    assert_eq!(count(&link.frames, is_sync), 0);
    assert_eq!(link.opened.rows_repeated, 0);
    assert_eq!(link.opened.rows_pruned, 0);
    link.close();
    assert_eq!(readable(&c), readable(&o));
}

/// A stream with no sync point is refused, naming why.
#[test]
fn a_stream_with_no_sync_point_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    Origin::create(&o).close();
    put(&o, &[], &[(0, 1, 10)]);
    connect(&o, &c).close();
    // The origin's boundaries are not the copy's: [5, 20] after 1..=4 were
    // evicted. Every value from O - 1 = 4 to the copy's watermark 10 is
    // inside [1, 10] or [5, 20].
    put(&o, &[1], &[(1, 5, 20)]);
    let (sub, request) = resume_copy(&c);
    let err = ArchivePublisher::resuming(&Archive::open(&o).unwrap(), &request)
        .unwrap_err()
        .to_string();
    assert!(err.contains("no sync point in [4, 10]"), "{err}");
    sub.finish().unwrap();
}

/// A chain A to B to C where B stopped partway through its catch-up: C is
/// not refused by B, and once B completes, C does too.
#[test]
fn a_chain_whose_middle_stopped_partway_completes_once_it_does() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b, c) = (
        dir.path().join("a"),
        dir.path().join("b"),
        dir.path().join("c"),
    );
    let mut origin = Origin::create(&a);
    origin.rows("s", 1..=3);
    origin.seal(&["s"]);
    origin.rows("s", 4..=6);
    origin.seal(&["s"]);
    origin.rows("s", 7..=8);

    // B applies its catch-up up to its first segment and stops.
    let (mut sub, request) = resume_copy(&b);
    let db = Archive::open(&a).unwrap();
    let (mut publisher, mut frames) = ArchivePublisher::resuming(&db, &request).unwrap();
    frames.extend(publisher.next(&db).unwrap());
    let first = frames
        .iter()
        .position(|f| matches!(f, Frame::Segment { .. }))
        .unwrap();
    sub.apply_all(frames.into_iter().take(first + 1)).unwrap();
    sub.finish().unwrap();
    assert_eq!(readable(&b)["s"], vec![1, 2, 3]);

    connect(&b, &c).close();
    assert_eq!(readable(&c), readable(&b));
    connect(&a, &b).close();
    connect(&b, &c).close();
    assert_eq!(readable(&c), readable(&a));
    origin.close();
}

/// A clock offset the origin records after a newer one the copy already has
/// arrives on version 2.
#[test]
fn clock_offsets_recorded_out_of_order_all_arrive_on_version_2() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("a", [1]);
    origin.rows("b", [1]);
    connect(&o, &c).close();
    // Sealing `a` to 100 and then `b` to 80 records 80 after 100.
    origin.rows("a", [100]);
    origin.rows("b", [80]);
    origin.seal(&["a"]);
    // The copy takes 100 before the origin records 80.
    let mut link = connect(&o, &c);
    origin.seal(&["b"]);
    link.poll(&o);
    link.close();
    let held = offsets(&c);
    assert_eq!(held, offsets(&o));
    assert!(held.iter().any(|(ts, _)| *ts == 80));
    assert!(held.iter().any(|(ts, _)| *ts == 100));
    origin.close();
}

/// The origin evicts past the copy's newest row without sealing anything
/// past the copy's watermark: the fast path keeps what the copy holds and
/// still reports the span. Eviction keeps live rows, so the origin's live
/// rows 4 and 5 are discarded first.
#[test]
fn an_eviction_on_the_fast_path_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=3);
    origin.seal(&["s"]);
    origin.rows("s", 4..=5);
    connect(&o, &c).close();
    origin
        .w
        .discard_live_rows(Box::new(|_: &str| true))
        .unwrap();
    origin.rows("s", 10..=12);
    origin.w.evict_before(10).unwrap();
    let link = connect(&o, &c);
    assert_eq!(count(&link.frames, is_sync), 0);
    assert_eq!(unavailable(&link.frames), vec![("s".to_string(), 5, 10)]);
    link.close();
    assert_eq!(readable(&c)["s"], vec![1, 2, 3, 4, 5, 10, 11, 12]);
    origin.close();
}

/// A connected `Sync` deletes the copy's live rows above the sync point,
/// and the publisher moves its row cursor back, so the ones the origin still
/// holds live above its watermark arrive again.
#[test]
fn rows_a_connected_sync_deleted_are_shipped_again() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create(&o);
    origin.rows("s", 1..=2);
    origin.seal(&["s"]);
    origin.rows("s", 3..=4);
    origin.seal(&["s"]);
    let mut link = connect(&o, &c);
    // The copy takes 5..=8 live; its watermark stays 4.
    origin.rows("s", 5..=8);
    link.poll(&o);
    origin.close();
    // The origin merges [3, 4] with a new [5, 6] into [3, 6]: the copy's
    // watermark is inside it, so the sync point falls to 2, and the `Sync`
    // deletes the copy's segment [3, 4] and its live 5..=8. 7 and 8 stay
    // live on the origin.
    put(&o, &[3], &[(10, 3, 6)]);
    let (applied, frames) = link.poll(&o);
    assert!(frames
        .iter()
        .any(|f| matches!(f, Frame::Sync { at: 2, .. })));
    assert_eq!(applied.rows_replaced, 6, "3..=8");
    assert_eq!(shipped_rows(&frames, "s"), vec![7, 8]);
    link.close();
    assert_eq!(readable(&c)["s"], (1..=8).collect::<Vec<_>>());
}

/// `Tags`, with each segment padded with spaces to the size of the rows it
/// holds, as an encoder that keeps the rows' bytes would make it.
struct Padded;

impl SegmentEncoder for Padded {
    fn encode(&self, ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        let mut segment = Tags.encode(ctx, rows)?;
        if let Some(segment) = segment.as_mut() {
            let size: usize = rows.iter().map(|r| r.row.len()).sum();
            if segment.bytes.len() < size {
                segment.bytes.resize(size, b' ');
            }
        }
        Ok(segment)
    }
}

/// One live row whose `Rows` frame is above `MAX_FRAME_BYTES` on its own.
fn oversized_row(stream: &str, ts: i64) -> WalRow {
    WalRow {
        stream: stream.to_string(),
        ts,
        wall_offset: 0,
        row: vec![7; dendro::replicate::wire::MAX_FRAME_BYTES + 1],
    }
}

fn poll_error(link: &mut Link, origin: &Path) -> String {
    link.publisher
        .next(&Archive::open(origin).unwrap())
        .unwrap_err()
        .to_string()
}

/// On version 2, a live row too large for a frame stops `next` until it is
/// sealed: the seal ships it in a `SegmentAfter` after the stream's shipped
/// rows, sent in parts because the segment is above the frame limit too, and
/// the copy ends up holding what the origin holds.
#[test]
fn an_oversized_row_on_a_shipped_stream_is_cleared_by_sealing_it() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create_with(&o, Box::new(Padded));
    origin.rows("s", [1]);
    origin.seal(&["s"]);
    origin.rows("s", [2]);
    let mut link = connect(&o, &c);
    assert_eq!(shipped_rows(&link.frames, "s"), vec![2]);

    origin.w.wal(vec![oversized_row("s", 3)]).unwrap();
    origin.w.sync().unwrap();
    for _ in 0..2 {
        let err = poll_error(&mut link, &o);
        assert!(err.contains("a row makes a"), "{err}");
    }

    origin.seal(&["s"]);
    let (applied, frames) = link.poll(&o);
    let sizes: Vec<usize> = frames
        .iter()
        .filter_map(|f| match f {
            Frame::SegmentAfter { bytes, .. } => Some(bytes.len()),
            _ => None,
        })
        .collect();
    assert_eq!(sizes.len(), 1);
    assert!(
        sizes[0] > dendro::replicate::wire::MAX_FRAME_BYTES,
        "{sizes:?}"
    );
    assert_eq!(applied.rows_unsealable, 0);
    link.close();
    assert_eq!(readable(&c), readable(&o));
    assert_eq!(readable(&c)["s"], vec![1, 2, 3]);
    origin.close();
}

/// The same on a stream the publisher has shipped nothing of: once sealed,
/// the stream is first seen sealed and its segment, above the frame limit,
/// ships in parts.
#[test]
fn an_oversized_row_on_an_unshipped_stream_is_cleared_by_sealing_it() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create_with(&o, Box::new(Padded));
    origin.rows("s", [1]);
    let mut link = connect(&o, &c);

    origin.w.wal(vec![oversized_row("t", 2)]).unwrap();
    origin.w.sync().unwrap();
    for _ in 0..2 {
        let err = poll_error(&mut link, &o);
        assert!(err.contains("a row makes a"), "{err}");
    }

    origin.seal(&["t"]);
    let (applied, frames) = link.poll(&o);
    let sizes: Vec<usize> = frames
        .iter()
        .filter_map(|f| match f {
            Frame::Segment { bytes, .. } => Some(bytes.len()),
            _ => None,
        })
        .collect();
    assert_eq!(sizes.len(), 1);
    assert!(
        sizes[0] > dendro::replicate::wire::MAX_FRAME_BYTES,
        "{sizes:?}"
    );
    assert_eq!(applied.segments, 1);
    link.close();
    assert_eq!(readable(&c), readable(&o));
    assert_eq!(readable(&c)["t"], vec![2]);
    origin.close();
}

/// A seal the encoder refuses leaves the oversized row live, so `next` keeps
/// failing. The seal is deferred and counted, and the writer stays up, so
/// its `discard_live_rows` removes the row and `next` succeeds.
#[test]
fn an_oversized_row_the_encoder_refuses_to_seal_stays_live() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create_with(&o, Box::new(Padded));
    origin.rows("s", [1]);
    origin.seal(&["s"]);
    let mut link = connect(&o, &c);

    // `Tags` refuses rows in [1000, 2000).
    origin.w.wal(vec![oversized_row("s", 1_500)]).unwrap();
    origin.w.sync().unwrap();
    let err = poll_error(&mut link, &o);
    assert!(err.contains("a row makes a"), "{err}");

    origin.w.seal(vec!["s".to_string()]).unwrap();
    origin.w.sync().unwrap();
    assert_eq!(
        origin.w.deferred_seals(),
        BTreeMap::from([("s".to_string(), 1)])
    );
    let db = Archive::open(&o).unwrap();
    let id = db.read_sources().unwrap()[0].id;
    let live: Vec<i64> = db.live_wal(id, "s").unwrap().iter().map(|r| r.ts).collect();
    assert_eq!(live, vec![1_500]);
    drop(db);
    let err = poll_error(&mut link, &o);
    assert!(err.contains("a row makes a"), "{err}");

    assert_eq!(
        origin
            .w
            .discard_live_rows(Box::new(|s: &str| s == "s"))
            .unwrap(),
        1
    );
    assert_eq!(origin.w.deferred_seals(), BTreeMap::new());
    origin.w.sync().unwrap();
    let (_, frames) = link.poll(&o);
    assert!(shipped_rows(&frames, "s").is_empty());
    link.close();
    origin.close();
}

/// An encoder whose rows depend on an earlier row, as metriken-storage's
/// do: its writer puts a group's schema on the first row after a seal and
/// on each change of schema. A row whose payload starts with `b'A'` is such
/// an anchor. A row before the first anchor of the rows given cannot be
/// decoded; like metriken-storage's encoder, this claims it and leaves it
/// out of the segment, and gives no segment when no row decodes. A part of
/// a capped seal is anchored from the rows before it, as metriken-storage's
/// `encode_after` does.
struct Anchored;

impl SegmentEncoder for Anchored {
    fn encode(&self, _ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        let Some(first) = rows.iter().position(is_anchor) else {
            return Ok(None);
        };
        Ok(Some(Segment {
            bytes: tags(rows[first..].iter().map(|r| r.ts)),
            rows: rows.len() as u64,
            first_ts: rows[0].ts,
            last_ts: rows[rows.len() - 1].ts,
            index: None,
        }))
    }

    fn encode_after(
        &self,
        ctx: &EncodeContext<'_>,
        before: &[WalRow],
        rows: &[WalRow],
    ) -> EncodeResult {
        if rows.is_empty() || !before.iter().any(is_anchor) {
            return self.encode(ctx, rows);
        }
        Ok(Some(Segment {
            bytes: tags(rows.iter().map(|r| r.ts)),
            rows: rows.len() as u64,
            first_ts: rows[0].ts,
            last_ts: rows[rows.len() - 1].ts,
            index: None,
        }))
    }
}

fn is_anchor(row: &WalRow) -> bool {
    row.row.first() == Some(&b'A')
}

fn anchored() -> Box<dyn SegmentEncoder + Send> {
    Box::new(Anchored)
}

/// A run of `ts` rows of stream `s` as the origin's writer writes it after
/// a seal: the first row carries the anchor when `opens` is set.
fn run(origin: &mut Origin, ts: std::ops::RangeInclusive<i64>, opens: bool) {
    let first = *ts.start();
    let rows = ts
        .map(|t| {
            let mut r = row("s", t);
            r.row
                .insert(0, if opens && t == first { b'A' } else { b'R' });
            r
        })
        .collect();
    origin.w.wal(rows).unwrap();
    origin.w.sync().unwrap();
}

/// What a reader of `path` can decode of stream `s`: the rows its segments
/// hold, and the live rows from the first anchor of the live tail on.
fn decodable(path: &Path) -> Vec<i64> {
    let db = Archive::open(path).unwrap();
    let id = db.read_sources().unwrap()[0].id;
    let mut ts: Vec<i64> = Vec::new();
    for seg in db
        .segments_overlapping(id, "s", i64::MIN, i64::MAX)
        .unwrap()
    {
        let text = String::from_utf8(seg.bytes).unwrap();
        ts.extend(
            text.split(',')
                .filter(|t| !t.is_empty())
                .map(|t| t.parse::<i64>().unwrap()),
        );
    }
    let live = db.live_wal(id, "s").unwrap();
    if let Some(first) = live.iter().position(is_anchor) {
        ts.extend(live[first..].iter().map(|r| r.ts));
    }
    ts
}

/// The copy holds the origin's open run 1..=3 live and reconnects after
/// the origin wrote 4 and 5 to it. Nothing is sealed past the copy's
/// watermark, so the publisher sends no `Sync` and the copy keeps the run's
/// anchor among its live rows; after the origin seals, the copy takes the
/// segment and the next run with its anchor.
#[test]
fn a_resume_inside_the_origins_open_run_keeps_the_runs_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create_with(&o, anchored());
    run(&mut origin, 1..=3, true);
    connect_with(&o, &c, anchored).close();
    run(&mut origin, 4..=5, false);
    let link = connect_with(&o, &c, anchored);
    assert_eq!(count(&link.frames, is_sync), 0);
    link.close();
    assert_eq!(decodable(&c), (1..=5).collect::<Vec<_>>());

    origin.seal(&["s"]);
    run(&mut origin, 6..=7, true);
    connect_with(&o, &c, anchored).close();
    assert_eq!(decodable(&o), (1..=7).collect::<Vec<_>>());
    assert_eq!(decodable(&c), decodable(&o));
    origin.close();
}

/// The copy holds 1..=3 live; the origin seals 1..=5 and opens a run at 6.
/// The sync point falls below the origin's segment, and the copy takes the
/// segment whole and the open run from its anchor.
#[test]
fn a_sync_below_an_origin_seal_ships_the_open_run_from_its_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create_with(&o, anchored());
    run(&mut origin, 1..=3, true);
    connect_with(&o, &c, anchored).close();
    run(&mut origin, 4..=5, false);
    origin.seal(&["s"]);
    run(&mut origin, 6..=7, true);
    let link = connect_with(&o, &c, anchored);
    assert!(link
        .frames
        .iter()
        .any(|f| matches!(f, Frame::Sync { at: 0, .. })));
    assert_eq!(shipped_rows(&link.frames, "s"), vec![6, 7]);
    link.close();
    assert_eq!(decodable(&c), (1..=7).collect::<Vec<_>>());
    origin.close();
}

/// While connected, the origin seals the run the copy holds live and opens
/// another: the segment replaces the copy's live rows, and the new run
/// arrives with its anchor.
#[test]
fn a_connected_seal_ships_the_next_run_from_its_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create_with(&o, anchored());
    run(&mut origin, 1..=3, true);
    let mut link = connect_with(&o, &c, anchored);
    run(&mut origin, 4..=5, false);
    link.poll(&o);
    origin.seal(&["s"]);
    run(&mut origin, 6..=7, true);
    let (_, frames) = link.poll(&o);
    assert_eq!(count(&frames, is_segment_after), 1);
    link.close();
    assert_eq!(decodable(&c), (1..=7).collect::<Vec<_>>());
    origin.close();
}

/// The copy holds 1..=5 live, one run; the origin seals it with more rows,
/// opens and seals a run at 9, and evicts before 9. The `Sync` at the copy's
/// newest row seals the copy's live rows with its own encoder, and the run's
/// anchor is among them, so none is lost.
#[test]
fn a_sync_after_eviction_seals_the_copys_tail_with_its_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut origin = Origin::create_with(&o, anchored());
    run(&mut origin, 1..=3, true);
    connect_with(&o, &c, anchored).close();
    run(&mut origin, 4..=5, false);
    connect_with(&o, &c, anchored).close();
    run(&mut origin, 6..=8, false);
    origin.seal(&["s"]);
    run(&mut origin, 9..=11, true);
    origin.seal(&["s"]);
    origin.w.evict_before(9).unwrap();
    origin.w.sync().unwrap();
    let link = connect_with(&o, &c, anchored);
    assert!(link
        .frames
        .iter()
        .any(|f| matches!(f, Frame::Sync { at: 5, .. })));
    assert_eq!(link.opened.rows_unsealable, 0);
    link.close();
    assert_eq!(decodable(&c), (1..=5).chain(9..=11).collect::<Vec<_>>());
    origin.close();
}

fn is_segment_group(f: &Frame) -> bool {
    matches!(f, Frame::SegmentGroup { .. })
}

/// An origin holding the run 4..=13 live after a sealed 1..=3, a copy
/// connected to it holding the same, and the origin's seal of 4..=13 in two
/// parts, [4, 8] and [9, 13], with `seal_capped`. Returns the poll that
/// ships the seal.
fn capped_seal(o: &Path, c: &Path) -> (Origin, Link, Vec<Frame>) {
    capped_seal_by(o, c, 5)
}

/// [`capped_seal`], with parts of at most `max_rows` rows.
fn capped_seal_by(o: &Path, c: &Path, max_rows: usize) -> (Origin, Link, Vec<Frame>) {
    capped_seal_faulted(o, c, max_rows, &Faults::new())
}

/// [`capped_seal_by`], with the copy's writes passing through `faults`.
fn capped_seal_faulted(
    o: &Path,
    c: &Path,
    max_rows: usize,
    faults: &Faults,
) -> (Origin, Link, Vec<Frame>) {
    let mut origin = Origin::create_with(o, anchored());
    run(&mut origin, 1..=3, true);
    origin.seal(&["s"]);
    run(&mut origin, 4..=13, true);
    let link = connect_faulted(o, c, anchored, faults);
    assert_eq!(decodable(c), (1..=13).collect::<Vec<_>>());
    origin
        .w
        .seal_capped(vec!["s".to_string()], max_rows)
        .unwrap();
    origin.w.sync().unwrap();
    let mut link = link;
    let frames = link.publisher.next(&Archive::open(o).unwrap()).unwrap();
    (origin, link, frames)
}

/// The parts of a capped seal go out as a `SegmentGroup` of two, and the
/// copy adopts them together: the frame that completes the group reports
/// both segments.
#[test]
fn a_capped_seal_goes_out_as_one_group() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let (origin, mut link, frames) = capped_seal(&o, &c);
    assert_eq!(count(&frames, is_segment_after), 2);
    let group = frames.iter().position(is_segment_group).unwrap();
    assert!(matches!(
        &frames[group],
        Frame::SegmentGroup { count: 2, .. }
    ));
    assert!(is_segment_after(&frames[group + 1]) && is_segment_after(&frames[group + 2]));
    pump(frames[..=group].to_vec(), &mut link.sub);
    let staged = link.sub.apply(frames[group + 1].clone()).unwrap();
    assert_eq!(staged.segments, 0, "the first part is staged");
    link.sub.sync().unwrap();
    assert_eq!(decodable(&c), (1..=13).collect::<Vec<_>>());
    let done = link.sub.apply(frames[group + 2].clone()).unwrap();
    assert_eq!(done.segments, 2);
    link.sub.apply_all(frames[group + 3..].to_vec()).unwrap();
    link.close();
    assert_eq!(decodable(&c), (1..=13).collect::<Vec<_>>());
    origin.close();
}

/// The connection drops between the two parts of a capped seal. The copy
/// adopted neither, so it keeps 4..=13 live with 4, the run's anchor. The
/// origin then seals the next run and evicts before it, and the resume's
/// `Sync` seals 4..=13 on the copy with the anchor present.
///
/// Before `SegmentGroup`, the copy adopted [4, 8] alone, which deleted 4,
/// and the `Sync` then deleted 9..=13 as unsealable.
#[test]
fn a_capped_seal_cut_between_its_parts_keeps_the_copys_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let (mut origin, mut link, frames) = capped_seal(&o, &c);
    let cut = frames.iter().position(is_segment_after).unwrap() + 1;
    pump(frames[..cut].to_vec(), &mut link.sub);
    let err = link.sub.finish().unwrap_err().to_string();
    assert!(err.contains("still due"), "{err}");
    assert_eq!(decodable(&o), (1..=13).collect::<Vec<_>>());
    assert_eq!(decodable(&c), (1..=13).collect::<Vec<_>>());

    run(&mut origin, 14..=15, true);
    origin.seal(&["s"]);
    origin.w.evict_before(14).unwrap();
    origin.w.sync().unwrap();
    let link = connect_with(&o, &c, anchored);
    assert!(link
        .frames
        .iter()
        .any(|f| matches!(f, Frame::Sync { at: 13, .. })));
    assert_eq!(link.opened.rows_unsealable, 0);
    link.close();
    assert_eq!(decodable(&c), (1..=15).collect::<Vec<_>>());
    origin.close();
}

/// A subscriber that skips `SegmentGroup`, as one built before the kind
/// existed does, adopts each part on its own, and a cut between them loses
/// the copy's unanchored rows as before the kind existed.
#[test]
fn a_subscriber_that_skips_the_group_adopts_each_part_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let (mut origin, mut link, frames) = capped_seal(&o, &c);
    let frames: Vec<Frame> = frames
        .into_iter()
        .filter(|f| !is_segment_group(f))
        .collect();
    let cut = frames.iter().position(is_segment_after).unwrap() + 1;
    let applied = pump(frames[..cut].to_vec(), &mut link.sub);
    assert_eq!(applied.segments, 1);
    link.close();
    assert_eq!(
        decodable(&c),
        (1..=8).collect::<Vec<_>>(),
        "9..=13 live, no anchor"
    );

    run(&mut origin, 14..=15, true);
    origin.seal(&["s"]);
    origin.w.evict_before(14).unwrap();
    origin.w.sync().unwrap();
    let link = connect_with(&o, &c, anchored);
    assert_eq!(link.opened.rows_unsealable, 5);
    link.close();
    assert_eq!(decodable(&c), (1..=8).chain(14..=15).collect::<Vec<_>>());
    origin.close();
}

/// Any other frame of the source before a group completes is refused, and
/// the source stops; the copy keeps what it held, and a resume sends the
/// group again.
#[test]
fn a_group_interrupted_by_another_frame_stops_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let (origin, mut link, frames) = capped_seal(&o, &c);
    let first = frames.iter().position(is_segment_after).unwrap();
    pump(frames[..=first].to_vec(), &mut link.sub);
    let rows = frames.last().unwrap().clone();
    assert!(matches!(rows, Frame::Rows { .. }));
    let err = link.sub.apply(rows).unwrap_err().to_string();
    assert!(err.contains("Rows frame arrived while 1 more"), "{err}");
    assert!(
        link.sub.apply(frames[first + 1].clone()).is_err(),
        "stopped"
    );
    assert!(link.sub.finish().is_err());
    assert_eq!(decodable(&c), (1..=13).collect::<Vec<_>>());

    let link = connect_with(&o, &c, anchored);
    assert_eq!(count(&link.frames, is_segment_group), 1);
    assert_eq!(link.opened.segments, 2);
    link.close();
    assert_eq!(decodable(&c), (1..=13).collect::<Vec<_>>());
    origin.close();
}

/// A group whose later part the copy refuses commits none of its parts.
#[test]
fn a_group_with_a_refused_part_adopts_none() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let (origin, mut link, mut frames) = capped_seal(&o, &c);
    let second = frames.iter().rposition(is_segment_after).unwrap();
    if let Frame::SegmentAfter { after, .. } = &mut frames[second] {
        *after = 3;
    }
    pump(frames[..second].to_vec(), &mut link.sub);
    let err = link
        .sub
        .apply(frames[second].clone())
        .unwrap_err()
        .to_string();
    assert!(err.contains("would overlap it"), "{err}");
    assert!(link.sub.finish().is_err());
    let copy = Archive::open(&c).unwrap();
    let source = copy.read_sources().unwrap()[0].id;
    let held = copy
        .segments_overlapping(source, "s", i64::MIN, i64::MAX)
        .unwrap();
    assert_eq!(held.len(), 1, "only [1, 3]");
    assert_eq!(decodable(&c), (1..=13).collect::<Vec<_>>());
    origin.close();
}

/// The segments the copy holds of stream `s`, as `(first_ts, last_ts)`.
fn held_spans(c: &Path) -> Vec<(i64, i64)> {
    let copy = Archive::open(c).unwrap();
    let source = copy.read_sources().unwrap()[0].id;
    copy.segments_overlapping(source, "s", i64::MIN, i64::MAX)
        .unwrap()
        .iter()
        .map(|s| (s.meta.first_ts, s.meta.last_ts))
        .collect()
}

/// Adopt a group's frames, `frames[last]` completing the commit, with the
/// copy's writes failing as `arm` sets them, and check the commit lands
/// whole or not at all: the copy then holds `[1, 3]` and every part, or
/// `[1, 3]` alone, and every row decodes either way. `held` is how many
/// frames before `frames[last]` the subscriber holds staged; `max_rows`
/// sizes the parts. Returns whether the adopt succeeded, whether the fault
/// fired, and how many calls the copy's writer made during the adopt.
fn adopt_with_faults(
    max_rows: usize,
    staging_limit: Option<usize>,
    last: impl Fn(&[Frame]) -> usize,
    arm: impl Fn(&Faults),
) -> (bool, bool, u64) {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let faults = Faults::new();
    let (origin, mut link, frames) = capped_seal_faulted(&o, &c, max_rows, &faults);
    if let Some(limit) = staging_limit {
        link.sub.set_group_staging_limit(limit);
    }
    let last = last(&frames);
    pump(frames[..last].to_vec(), &mut link.sub);
    link.sub.sync().unwrap();
    let parts = frames[..=last]
        .iter()
        .filter(|f| is_segment_after(f))
        .count();
    let before = faults.calls();
    arm(&faults);
    let result = link.sub.apply(frames[last].clone());
    faults.clear();
    let calls = faults.calls() - before;
    let fired = faults.fired();
    let ok = result.is_ok();
    if ok {
        link.sub.apply_all(frames[last + 1..].to_vec()).unwrap();
        link.close();
    } else {
        let err = result.unwrap_err().to_string();
        assert!(err.contains("injected fault"), "{err}");
        assert!(link.sub.finish().is_err());
    }
    let held = held_spans(&c);
    assert!(
        held.len() == 1 || (ok && held.len() > parts),
        "a partial group: {held:?} after {result_kind}",
        result_kind = if ok { "success" } else { "failure" }
    );
    if !ok {
        assert_eq!(held, vec![(1, 3)]);
    }
    assert_eq!(decodable(&c), (1..=13).collect::<Vec<_>>());
    origin.close();
    (ok, fired, calls)
}

/// [`adopt_with_faults`] with every write failing, then with one failure
/// at each call a clean adopt makes, in turn.
fn adopt_sweep(max_rows: usize, staging_limit: Option<usize>, last: impl Fn(&[Frame]) -> usize) {
    let (ok, fired, _) = adopt_with_faults(max_rows, staging_limit, &last, Faults::fail_from_next);
    assert!(
        !ok && fired,
        "a commit that cannot be written fails the adopt"
    );
    let (ok, _, calls) = adopt_with_faults(max_rows, staging_limit, &last, |_| {});
    assert!(ok && calls >= 2, "a clean adopt commits: {calls} call(s)");
    for k in 1..=calls {
        let (_, fired, _) = adopt_with_faults(max_rows, staging_limit, &last, |f| f.fail_in(k));
        assert!(fired, "call {k} of {calls}");
    }
}

/// A group whose commit fails, past the writer's retries, commits none of
/// its parts; and a single failure at any call of the adopt leaves the
/// group whole or absent, never [4, 8] without [9, 13].
#[test]
fn a_group_whose_commit_fails_commits_no_part() {
    adopt_sweep(5, None, |frames: &[Frame]| {
        frames.iter().rposition(is_segment_after).unwrap()
    });
}

/// A limit crossed with more than one frame held adopts the frames held
/// together, then each later frame of the group as it arrives. The seal of
/// 4..=13 in parts of three rows makes four frames, and the limit is the
/// first frame's size, so the second crosses it.
#[test]
fn a_group_crossing_the_staging_limit_adopts_the_frames_held_together() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let (origin, mut link, frames) = capped_seal_by(&o, &c, 3);
    let group = frames.iter().position(is_segment_group).unwrap();
    assert!(matches!(
        &frames[group],
        Frame::SegmentGroup { count: 4, .. }
    ));
    let Frame::SegmentAfter { bytes, .. } = &frames[group + 1] else {
        panic!("a SegmentAfter follows the group");
    };
    link.sub.set_group_staging_limit(bytes.len());
    pump(frames[..=group].to_vec(), &mut link.sub);
    let segments: Vec<usize> = frames[group + 1..group + 5]
        .iter()
        .map(|f| link.sub.apply(f.clone()).unwrap().segments)
        .collect();
    assert_eq!(segments, vec![0, 2, 1, 1]);
    link.sub.apply_all(frames[group + 5..].to_vec()).unwrap();
    link.close();
    let copy = Archive::open(&c).unwrap();
    let source = copy.read_sources().unwrap()[0].id;
    let held = copy
        .segments_overlapping(source, "s", i64::MIN, i64::MAX)
        .unwrap();
    assert_eq!(held.len(), 5, "[1, 3] and the four parts");
    assert_eq!(decodable(&c), (1..=13).collect::<Vec<_>>());
    origin.close();
}

/// The frames held when the limit is crossed commit together: when their
/// commit fails, [4, 6] is not committed without [7, 9].
#[test]
fn a_group_crossing_the_limit_commits_the_frames_held_together() {
    let crossing = |frames: &[Frame]| frames.iter().position(is_segment_group).unwrap() + 2;
    let limit = {
        let dir = tempfile::tempdir().unwrap();
        let (o, c) = (dir.path().join("o"), dir.path().join("c"));
        let (origin, _link, frames) = capped_seal_by(&o, &c, 3);
        let group = frames.iter().position(is_segment_group).unwrap();
        let Frame::SegmentAfter { bytes, .. } = &frames[group + 1] else {
            panic!("a SegmentAfter follows the group");
        };
        origin.close();
        bytes.len()
    };
    adopt_sweep(3, Some(limit), crossing);
}

/// Past the staging limit the copy adopts a group's frames as they arrive,
/// so a cut between them leaves what it left before the kind existed.
#[test]
fn a_group_past_the_staging_limit_is_adopted_frame_by_frame() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let (origin, mut link, frames) = capped_seal(&o, &c);
    link.sub.set_group_staging_limit(0);
    let cut = frames.iter().position(is_segment_after).unwrap() + 1;
    let applied = pump(frames[..cut].to_vec(), &mut link.sub);
    assert_eq!(applied.segments, 1);
    let err = link.sub.finish().unwrap_err().to_string();
    assert!(
        err.contains("1 frame(s) of the group were adopted"),
        "{err}"
    );
    assert_eq!(decodable(&c), (1..=8).collect::<Vec<_>>());
    origin.close();
}

/// A row inserted through `ArchiveMut` at or below its stream's newest live
/// row is refused at the origin. The publisher ships a stream's live rows
/// after the newest it has sent, so a row at 3 committed after it shipped 5
/// would be live at the origin and never sent as a live row, with no frame
/// saying so. The refused insert leaves the origin as it was, the next row
/// in order ships, and after a later seal on the origin the copy holds what
/// the origin holds.
#[test]
fn a_row_inserted_below_a_shipped_row_is_refused_at_the_origin() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut db = ArchiveMut::create(&o).unwrap();
    let id = db
        .insert_source(&SourceMeta {
            labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
            metadata: BTreeMap::new(),
            clock_anchor_wall_ns: 0,
        })
        .unwrap();
    db.insert_wal_rows(id, &[row("s", 1), row("s", 2), row("s", 5)])
        .unwrap();
    let mut link = connect(&o, &c);
    assert_eq!(shipped_rows(&link.frames, "s"), [1, 2, 5]);

    let err = db.insert_wal_rows(id, &[row("s", 3)]).unwrap_err();
    assert!(
        matches!(
            err,
            dendro::Error::OutOfOrder {
                ts: 3,
                newest: 5,
                ..
            }
        ),
        "{err:?}"
    );
    let live = |p: &Path| -> Vec<i64> {
        Archive::open(p)
            .unwrap()
            .read_wal(id, "s")
            .unwrap()
            .iter()
            .map(|r| r.ts)
            .collect()
    };
    assert_eq!(live(&o), [1, 2, 5]);

    db.insert_wal_rows(id, &[row("s", 6)]).unwrap();
    let (_, frames) = link.poll(&o);
    assert_eq!(shipped_rows(&frames, "s"), [6]);
    drop(db);

    let mut origin = Writer::open(&o, Box::new(Tags)).unwrap();
    let (mut w, _) = origin.resume_source(id, 1_000).unwrap();
    w.seal(vec!["s".to_string()]).unwrap();
    w.sync().unwrap();
    drop(w);
    origin.join().unwrap();
    link.poll(&o);
    link.close();
    assert_eq!(readable(&o)["s"], [1, 2, 5, 6]);
    assert_eq!(readable(&c), readable(&o));
}

/// The insert does not check the stream's recorded bound, only its newest
/// row before the commit. After a delete of the newest segment lowers the
/// floor, a later commit can insert a live row the publisher has passed:
/// it is live at the origin, and the next poll does not ship it.
#[test]
fn a_row_below_a_deleted_newest_segment_is_live_and_not_shipped() {
    let dir = tempfile::tempdir().unwrap();
    let (o, c) = (dir.path().join("o"), dir.path().join("c"));
    let mut db = ArchiveMut::create(&o).unwrap();
    let id = db
        .insert_source(&SourceMeta {
            labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
            metadata: BTreeMap::new(),
            clock_anchor_wall_ns: 0,
        })
        .unwrap();
    let seal = |db: &mut ArchiveMut, seq: u64, ts: &[i64]| {
        let meta = SegmentMeta {
            rows: ts.len() as u64,
            first_ts: ts[0],
            last_ts: ts[ts.len() - 1],
        };
        db.insert_segment(id, "s", seq, &meta, &tags(ts.iter().copied()))
            .unwrap();
    };
    seal(&mut db, 0, &[1, 2, 3, 4, 5]);
    db.insert_wal_rows(id, &[row("s", 6), row("s", 8), row("s", 10)])
        .unwrap();
    let mut link = connect(&o, &c);
    assert_eq!(shipped_rows(&link.frames, "s"), [6, 8, 10]);

    seal(&mut db, 1, &[6, 8, 10]);
    link.poll(&o);
    db.transaction(|tx| tx.delete_segment(id, "s", 1)).unwrap();
    db.insert_wal_rows(id, &[row("s", 7)]).unwrap();
    let live: Vec<i64> = Archive::open(&o)
        .unwrap()
        .live_wal(id, "s")
        .unwrap()
        .iter()
        .map(|r| r.ts)
        .collect();
    assert_eq!(live, [7]);

    let (_, frames) = link.poll(&o);
    assert!(shipped_rows(&frames, "s").is_empty(), "{frames:?}");
    drop(db);
    link.close();
    assert_eq!(readable(&o)["s"], [1, 2, 3, 4, 5, 7]);
    assert!(!readable(&c)["s"].contains(&7), "{:?}", readable(&c));
}

#[path = "support/region_files.rs"]
mod region_files;

/// Every test in this file again, on region files: the replication stream
/// does not depend on the layout, and the publisher reads a region file
/// through its synced view (FORMAT-v6-regions §R10, §R8).
#[test]
fn every_test_here_passes_on_region_files() {
    region_files::rerun_on_region_files(
        "every_test_here_passes_on_region_files",
        &[
            "an_interval_larger_than_a_frame_arrives_whole_on_version_2",
            "an_oversized_row_on_an_unshipped_stream_is_cleared_by_sealing_it",
            "an_oversized_row_on_a_shipped_stream_is_cleared_by_sealing_it",
            "an_oversized_row_the_encoder_refuses_to_seal_stays_live",
            "a_segment_above_the_frame_limit_is_adopted_whole",
        ],
    );
}
