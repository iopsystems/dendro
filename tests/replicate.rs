// Drives the writer through a subscriber, so it needs the append side.
#![cfg(feature = "write")]

//! Replication, end to end, over a payload that has nothing to do with
//! metrics.
//!
//! That is deliberate, and it is the same reason `roundtrip.rs` gives: the
//! frames carry opaque rows and an opaque index blob, so a suite that proves
//! replication works must not need the row shape any real caller uses. If
//! these pass, the boundary held across the wire as well as inside the file.

use std::collections::BTreeMap;

use dendro::archive::{Archive, CallerRow, SegmentMeta, SourceMeta, WalRow};
use dendro::replicate::{Frame, IndexKind, Subscriber, NO_INDEX_STATE};
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::Writer;

/// Rows as a comma-joined list of timestamps: readable, and not parquet, so a
/// test can compare segment bytes directly.
struct Tags;

impl SegmentEncoder for Tags {
    fn encode(&self, _ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        if rows.is_empty() {
            return Ok(None);
        }
        let ts: Vec<String> = rows.iter().map(|r| r.ts.to_string()).collect();
        Ok(Some(Segment {
            bytes: ts.join(",").into_bytes(),
            rows: rows.len() as u64,
            first_ts: rows[0].ts,
            last_ts: rows[rows.len() - 1].ts,
            index: None,
        }))
    }
}

/// [`Tags`] with a version, so the writer records `encoder` for its sources.
struct VersionedTags;

impl SegmentEncoder for VersionedTags {
    fn encode(&self, ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        Tags.encode(ctx, rows)
    }

    fn version(&self) -> Option<&str> {
        Some("copy-1")
    }
}

fn source_meta(name: &str) -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), name.to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 1_700_000_000_000_000_000,
    }
}

fn row(stream: &str, ts: i64) -> WalRow {
    WalRow {
        stream: stream.to_string(),
        ts,
        wall_offset: 7,
        row: ts.to_le_bytes().to_vec(),
    }
}

/// A handshake for one source, at ordinal 0.
fn handshake(complete: bool) -> Frame {
    let meta = source_meta("a");
    Frame::Handshake {
        source: 0,
        uuid: Some("3f2b1c4d-0000-4000-8000-00000000abcd".to_string()),
        labels: meta.labels,
        metadata: meta.metadata,
        clock_anchor_wall_ns: meta.clock_anchor_wall_ns,
        complete,
    }
}

fn full_index(ts: i64, state: (u64, u64)) -> Frame {
    Frame::Index {
        source: 0,
        stream: "s".to_string(),
        ts,
        kind: IndexKind::Full,
        state,
        blob: format!("full@{ts}").into_bytes(),
    }
}

fn rows_frame(seq: u64, state: (u64, u64), ts: &[i64]) -> Frame {
    Frame::Rows {
        source: 0,
        seq,
        index_state: state,
        rows: ts.iter().map(|t| row("s", *t)).collect(),
    }
}

fn subscriber(path: &std::path::Path) -> Subscriber {
    Subscriber::new(Writer::create(path, Box::new(Tags)).unwrap())
}

fn wal_ts(db: &Archive, id: i64, stream: &str) -> Vec<i64> {
    db.read_wal(id, stream)
        .unwrap()
        .into_iter()
        .map(|r| r.ts)
        .collect()
}

/// A subscriber that joins mid-stream has no identity to attribute rows to,
/// so it drops them until the first `Full` — and then reaches complete state
/// from that one frame, with nothing replayed.
#[test]
fn a_mid_stream_join_reaches_state_within_one_full() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("join.dendro");
    let mut sub = subscriber(&path);

    sub.apply(handshake(false)).unwrap();

    // Rows arriving before any index entry: correctly attributable to nothing.
    let early = sub.apply(rows_frame(0, (5, 5), &[1_000, 2_000])).unwrap();
    assert_eq!(early.rows, 0);
    assert_eq!(early.rows_skipped, 2);

    // One `Full`, and the very next frame applies.
    let idx = sub.apply(full_index(2_500, (5, 5))).unwrap();
    assert_eq!(idx.index_entries, 1);
    let after = sub.apply(rows_frame(1, (5, 5), &[3_000, 4_000])).unwrap();
    assert_eq!(after.rows, 2);
    assert_eq!(after.rows_skipped, 0);

    sub.sync().unwrap();
    sub.finish().unwrap();

    let db = Archive::open(&path).unwrap();
    assert_eq!(
        wal_ts(&db, 1, "s"),
        vec![3_000, 4_000],
        "only the rows whose identity had arrived"
    );
    let entries = db.read_caller_rows(1, "s", i64::MIN, i64::MAX).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].blob, b"full@2500");
}

/// Rule 9. A row built against an index state the subscriber does not hold is
/// dropped and counted: attributing it to the wrong slot would be a wrong
/// value with nothing to show for it, where a gap is visible.
#[test]
fn a_row_against_an_unmatched_index_state_is_dropped_and_counted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mismatch.dendro");
    let mut sub = subscriber(&path);

    sub.apply(handshake(false)).unwrap();
    sub.apply(full_index(500, (1, 1))).unwrap();

    // Matches: applied.
    assert_eq!(sub.apply(rows_frame(0, (1, 1), &[1_000])).unwrap().rows, 1);

    // The publisher moved on and the `Index` frame carrying the move was lost.
    // Its rows now reference identity this subscriber does not have.
    let stale = sub.apply(rows_frame(1, (2, 2), &[2_000])).unwrap();
    assert_eq!(stale.rows, 0);
    assert_eq!(stale.rows_skipped, 1);

    // The next index entry resynchronizes it; nothing had to be replayed.
    sub.apply(full_index(2_500, (2, 2))).unwrap();
    assert_eq!(sub.apply(rows_frame(2, (2, 2), &[3_000])).unwrap().rows, 1);

    sub.sync().unwrap();
    sub.finish().unwrap();

    let db = Archive::open(&path).unwrap();
    assert_eq!(
        wal_ts(&db, 1, "s"),
        vec![1_000, 3_000],
        "the dropped row is absent, and the gap is where it was"
    );
}

/// Rule 6. Every interval produces a frame, so a hole in the sequence means a
/// lost reading and nothing else. The rows that did arrive are still applied.
#[test]
fn a_lost_frame_shows_as_a_sequence_gap() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gap.dendro");
    let mut sub = subscriber(&path);

    sub.apply(handshake(false)).unwrap();
    sub.apply(full_index(500, NO_INDEX_STATE)).unwrap();

    assert!(
        !sub.apply(rows_frame(0, NO_INDEX_STATE, &[1_000]))
            .unwrap()
            .gap
    );
    assert!(
        !sub.apply(rows_frame(1, NO_INDEX_STATE, &[2_000]))
            .unwrap()
            .gap
    );
    // seq 2 never arrives.
    let after = sub.apply(rows_frame(3, NO_INDEX_STATE, &[4_000])).unwrap();
    assert!(after.gap, "the sequence skipped one");
    assert_eq!(after.rows, 1, "and the rows that arrived still landed");
    // Back in step: not a second gap.
    assert!(
        !sub.apply(rows_frame(4, NO_INDEX_STATE, &[5_000]))
            .unwrap()
            .gap
    );

    sub.sync().unwrap();
    sub.finish().unwrap();

    let db = Archive::open(&path).unwrap();
    assert_eq!(wal_ts(&db, 1, "s"), vec![1_000, 2_000, 4_000, 5_000]);
}

/// An empty `Rows` frame is the keepalive: it advances the sequence, writes
/// nothing, and is not a gap.
#[test]
fn the_keepalive_advances_the_sequence_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keepalive.dendro");
    let mut sub = subscriber(&path);

    sub.apply(handshake(false)).unwrap();
    sub.apply(full_index(500, NO_INDEX_STATE)).unwrap();
    sub.apply(rows_frame(0, NO_INDEX_STATE, &[1_000])).unwrap();

    let idle = sub.apply(rows_frame(1, NO_INDEX_STATE, &[])).unwrap();
    assert_eq!(idle.rows, 0);
    assert!(!idle.gap);

    // The keepalive counted, so the next frame is in step rather than a gap.
    assert!(
        !sub.apply(rows_frame(2, NO_INDEX_STATE, &[2_000]))
            .unwrap()
            .gap
    );

    sub.sync().unwrap();
    sub.finish().unwrap();
    let db = Archive::open(&path).unwrap();
    assert_eq!(wal_ts(&db, 1, "s"), vec![1_000, 2_000]);
}

/// A frame naming a source no handshake introduced is an error rather than a
/// source invented from it: the handshake is what carries the identity, and
/// guessing one would produce a source that is not the publisher's.
#[test]
fn a_frame_without_a_handshake_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nohandshake.dendro");
    let mut sub = subscriber(&path);

    let err = sub
        .apply(rows_frame(0, NO_INDEX_STATE, &[1_000]))
        .unwrap_err()
        .to_string();
    assert!(err.contains("no handshake has introduced"), "{err}");
    sub.finish().unwrap();
}

/// A second handshake for an ordinal already in use on the connection is
/// refused, and creates no source. It used to replace the first source's
/// state, so every later frame for that ordinal went to the second source
/// with nothing said.
#[test]
fn a_handshake_for_an_ordinal_in_use_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reused.dendro");
    let mut sub = subscriber(&path);
    sub.apply(handshake(false)).unwrap();

    let meta = source_meta("b");
    let err = sub
        .apply(Frame::Handshake {
            source: 0,
            uuid: None,
            labels: meta.labels,
            metadata: meta.metadata,
            clock_anchor_wall_ns: meta.clock_anchor_wall_ns,
            complete: false,
        })
        .unwrap_err()
        .to_string();
    assert!(err.contains("ordinal 0"), "{err}");

    // The first source still owns the ordinal.
    sub.apply(rows_frame(0, NO_INDEX_STATE, &[1_000])).unwrap();
    sub.sync().unwrap();
    let db = Archive::open(&path).unwrap();
    let sources = db.read_sources().unwrap();
    assert_eq!(sources.len(), 1, "the refused handshake created no source");
    assert_eq!(sources[0].meta.labels["source"], "a");
    assert_eq!(wal_ts(&db, sources[0].id, "s"), vec![1_000]);
    drop(db);
    sub.finish().unwrap();
}

/// A frame that repeats rows the connection already delivered (an
/// at-least-once transport redelivering it) writes its new rows and counts
/// the repeats. One repeated row used to collide in the WAL and cost the
/// whole frame, while `Applied::rows` reported every row as written.
#[test]
fn a_repeated_row_costs_only_itself() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repeat.dendro");
    let mut sub = subscriber(&path);
    sub.apply(handshake(false)).unwrap();
    sub.apply(rows_frame(0, NO_INDEX_STATE, &[1_000, 2_000]))
        .unwrap();

    let applied = sub
        .apply(Frame::Rows {
            source: 0,
            seq: 1,
            index_state: NO_INDEX_STATE,
            rows: vec![row("s", 2_000), row("s", 3_000), row("u", 3_000)],
        })
        .unwrap();
    assert_eq!((applied.rows, applied.rows_repeated), (2, 1));

    // Within a frame a stream's rows may arrive in any order; only a second
    // row at one timestamp is a repeat.
    let applied = sub
        .apply(Frame::Rows {
            source: 0,
            seq: 2,
            index_state: NO_INDEX_STATE,
            rows: vec![row("s", 5_000), row("s", 4_000), row("s", 5_000)],
        })
        .unwrap();
    assert_eq!((applied.rows, applied.rows_repeated), (2, 1));
    sub.sync().unwrap();

    let db = Archive::open(&path).unwrap();
    let id = db.read_sources().unwrap()[0].id;
    assert_eq!(
        wal_ts(&db, id, "s"),
        vec![1_000, 2_000, 3_000, 4_000, 5_000]
    );
    assert_eq!(wal_ts(&db, id, "u"), vec![3_000]);
    drop(db);
    sub.finish().unwrap();
}

/// A complete source whose publisher sent no clock observation is finalized
/// with none. `finish` used to record `(0, 0)`, an observation nothing made.
#[test]
fn finishing_without_a_clock_observation_records_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nooffset.dendro");
    let mut sub = subscriber(&path);
    sub.apply(handshake(true)).unwrap();
    sub.apply(rows_frame(0, NO_INDEX_STATE, &[1_000])).unwrap();
    sub.finish().unwrap();

    let db = Archive::open(&path).unwrap();
    let src = db.read_sources().unwrap().remove(0);
    assert!(src.complete, "the publisher's source was complete");
    assert!(
        db.read_clock_offsets(src.id).unwrap().is_empty(),
        "no observation arrived, so none is recorded"
    );
}

/// Tags with a version, to stand for an encoder that versions itself.
struct Versioned(&'static str);
impl SegmentEncoder for Versioned {
    fn encode(&self, ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        Tags.encode(ctx, rows)
    }
    fn version(&self) -> Option<&str> {
        Some(self.0)
    }
}

/// A handshake whose source was written by an encoder version other than
/// the subscriber's is refused, and creates no source: the subscriber would
/// seal the publisher's rows with an encoder not known to decode them. It
/// used to be accepted, and the copy's `encoder` key was replaced with the
/// subscriber's own.
#[test]
fn a_handshake_from_another_encoder_version_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("encoder.dendro");
    let mut sub = Subscriber::new(Writer::create(&path, Box::new(Versioned("sub-B"))).unwrap());
    let with_encoder = |version: &str| {
        let Frame::Handshake {
            source,
            uuid,
            labels,
            mut metadata,
            clock_anchor_wall_ns,
            complete,
        } = handshake(false)
        else {
            unreachable!()
        };
        metadata.insert(dendro::keys::ENCODER.to_string(), version.to_string());
        Frame::Handshake {
            source,
            uuid,
            labels,
            metadata,
            clock_anchor_wall_ns,
            complete,
        }
    };

    let err = sub.apply(with_encoder("pub-A")).unwrap_err().to_string();
    assert!(err.contains("pub-A") && err.contains("sub-B"), "{err}");

    // The same version is accepted, and the key is the publisher's.
    sub.apply(with_encoder("sub-B")).unwrap();
    sub.sync().unwrap();
    let db = Archive::open(&path).unwrap();
    let sources = db.read_sources().unwrap();
    assert_eq!(sources.len(), 1, "the refused handshake created no source");
    assert_eq!(
        sources[0]
            .meta
            .metadata
            .get(dendro::keys::ENCODER)
            .map(String::as_str),
        Some("sub-B")
    );
    drop(db);
    sub.finish().unwrap();
}

/// `complete` travels: a copy of a finished source answers "was this
/// finished" the same way, and a copy of a live one says it may be missing
/// data after its last row — which it is, because the publisher is still
/// recording.
#[test]
fn complete_travels_and_a_live_tail_stays_incomplete() {
    let dir = tempfile::tempdir().unwrap();

    for (complete, name) in [(true, "done.dendro"), (false, "live.dendro")] {
        let path = dir.path().join(name);
        let mut sub = subscriber(&path);
        sub.apply(handshake(complete)).unwrap();
        sub.apply(full_index(500, NO_INDEX_STATE)).unwrap();
        sub.apply(rows_frame(0, NO_INDEX_STATE, &[1_000])).unwrap();
        sub.apply(Frame::ClockOffset {
            source: 0,
            ts: 1_000,
            offset_ns: 7,
        })
        .unwrap();
        sub.finish().unwrap();

        let db = Archive::open(&path).unwrap();
        let sources = db.read_sources().unwrap();
        assert_eq!(sources[0].complete, complete, "{name}");
        // The identity crossed too, which is what makes "the same source"
        // a comparison rather than a guess from labels.
        assert_eq!(
            sources[0].uuid.as_deref(),
            Some("3f2b1c4d-0000-4000-8000-00000000abcd"),
            "{name}"
        );
    }
}

/// A catch-up ships sealed segments; a live tail ships the rows. The same span
/// through either path has to read back the same, or "give me the last hour"
/// is a different answer from having been there.
#[test]
fn segment_frames_and_rows_frames_agree_on_one_span() {
    let dir = tempfile::tempdir().unwrap();
    let ts = [1_000i64, 2_000, 3_000, 4_000];

    // As a live tail.
    let tailed = dir.path().join("tailed.dendro");
    {
        let mut sub = subscriber(&tailed);
        sub.apply(handshake(true)).unwrap();
        sub.apply(full_index(500, NO_INDEX_STATE)).unwrap();
        sub.apply(rows_frame(0, NO_INDEX_STATE, &ts)).unwrap();
        // Sealed by the caller, because the subscriber never seals on its own.
        sub.sync().unwrap();
        sub.seal(0, vec!["s".to_string()]).unwrap();
        sub.finish().unwrap();
    }

    // As a catch-up: the same rows, already encoded.
    let caught_up = dir.path().join("caught-up.dendro");
    {
        let mut sub = subscriber(&caught_up);
        sub.apply(handshake(true)).unwrap();
        sub.apply(full_index(500, NO_INDEX_STATE)).unwrap();
        sub.apply(Frame::Segment {
            source: 0,
            stream: "s".to_string(),
            meta: SegmentMeta {
                rows: 4,
                first_ts: 1_000,
                last_ts: 4_000,
            },
            bytes: b"1000,2000,3000,4000".to_vec(),
            caller_index: None,
        })
        .unwrap();
        sub.finish().unwrap();
    }

    let a = Archive::open(&tailed).unwrap();
    let b = Archive::open(&caught_up).unwrap();
    let seg_a = a.read_segments(1, "s").unwrap();
    let seg_b = b.read_segments(1, "s").unwrap();
    assert_eq!(seg_a.len(), 1);
    assert_eq!(seg_b.len(), 1);
    assert_eq!(
        seg_a[0].bytes, seg_b[0].bytes,
        "the same span, whichever way it arrived"
    );
    assert_eq!(seg_a[0].meta, seg_b[0].meta);
}

/// A reconnect asks for a span and is re-sent segments the subscriber already
/// holds. Skipping those is the normal outcome, and it is counted rather than
/// silent so a caller can tell a re-send from a loss.
#[test]
fn a_reconnect_re_sending_held_segments_is_a_skip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reconnect.dendro");
    let mut sub = subscriber(&path);
    sub.apply(handshake(true)).unwrap();

    let segment = Frame::Segment {
        source: 0,
        stream: "s".to_string(),
        meta: SegmentMeta {
            rows: 2,
            first_ts: 1_000,
            last_ts: 2_000,
        },
        bytes: b"1000,2000".to_vec(),
        caller_index: Some(b"idx".to_vec()),
    };

    let first = sub.apply(segment.clone()).unwrap();
    assert_eq!((first.segments, first.segments_held), (1, 0));
    let again = sub.apply(segment).unwrap();
    assert_eq!((again.segments, again.segments_held), (0, 1));

    sub.finish().unwrap();
    let db = Archive::open(&path).unwrap();
    assert_eq!(db.read_segments(1, "s").unwrap().len(), 1);
}

/// One connection carries every source, so the ordinals have to stay apart:
/// each keeps its own index state, its own sequence and its own streams.
#[test]
fn two_sources_on_one_connection_keep_their_own_state() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("multi.dendro");
    let mut sub = subscriber(&path);

    for (ordinal, name) in [(0u32, "a"), (1, "b")] {
        let meta = source_meta(name);
        sub.apply(Frame::Handshake {
            source: ordinal,
            uuid: None,
            labels: meta.labels,
            metadata: meta.metadata,
            clock_anchor_wall_ns: meta.clock_anchor_wall_ns,
            complete: true,
        })
        .unwrap();
        sub.apply(Frame::Index {
            source: ordinal,
            stream: "s".to_string(),
            ts: 500,
            kind: IndexKind::Full,
            state: (ordinal as u64, 0),
            blob: vec![ordinal as u8],
        })
        .unwrap();
    }

    // Source 0's state applied to source 1's rows must not match.
    let crossed = sub
        .apply(Frame::Rows {
            source: 1,
            seq: 0,
            index_state: (0, 0),
            rows: vec![row("s", 1_000)],
        })
        .unwrap();
    assert_eq!(crossed.rows_skipped, 1, "source 1 is at (1, 0), not (0, 0)");

    for (ordinal, ts) in [(0u32, 1_000i64), (1, 2_000)] {
        let applied = sub
            .apply(Frame::Rows {
                source: ordinal,
                seq: 0,
                index_state: (ordinal as u64, 0),
                rows: vec![row("s", ts)],
            })
            .unwrap();
        assert_eq!(applied.rows, 1);
    }

    sub.sync().unwrap();
    sub.finish().unwrap();

    let db = Archive::open(&path).unwrap();
    let sources = db.read_sources().unwrap();
    assert_eq!(sources.len(), 2);
    assert_eq!(wal_ts(&db, sources[0].id, "s"), vec![1_000]);
    assert_eq!(wal_ts(&db, sources[1].id, "s"), vec![2_000]);
}

// ------------------------------------------------------------ round trip

/// What a comparison of two archives can actually assert.
///
/// Not raw table equality. `sources.id` is local to a file and renumbered by
/// every copy (FORMAT.md §3.1); `segments.seq` is renumbered by a copy; and a
/// subscriber lands rows in its own WAL and seals on its own cadence, so the
/// same rows sit in different tables on the two sides at any given moment.
/// What must match is what READS BACK, which is the property the format is
/// for.
#[derive(Debug, PartialEq, Eq)]
struct Readable {
    uuid: Option<String>,
    labels: BTreeMap<String, String>,
    complete: bool,
    clock_anchor_wall_ns: i64,
    /// Per stream, every row's `(ts, wall_offset, payload)`, segments and live
    /// tail spliced the way a reader splices them.
    streams: BTreeMap<String, Vec<(i64, i64, Vec<u8>)>>,
    clock_offsets: Vec<(i64, i64)>,
    caller_rows: BTreeMap<String, Vec<(i64, Vec<u8>)>>,
}

/// Read every source of an archive into the comparable form above.
fn readable(path: &std::path::Path) -> Vec<Readable> {
    let db = Archive::open(path).unwrap();
    db.read_snapshot(|db| {
        let mut out = Vec::new();
        for rec in db.read_sources()? {
            let mut streams = BTreeMap::new();
            for stream in db.all_streams(rec.id)? {
                let mut rows: Vec<(i64, i64, Vec<u8>)> = Vec::new();
                // Sealed segments in `seq` order, then the live tail: §4 rule
                // 3. The test encoder writes timestamps, so a segment decodes
                // back to the rows that went into it.
                for segment in db.read_segments(rec.id, &stream)? {
                    for ts in String::from_utf8(segment.bytes).unwrap().split(',') {
                        rows.push((
                            ts.parse().unwrap(),
                            7,
                            ts.parse::<i64>().unwrap().to_le_bytes().to_vec(),
                        ));
                    }
                }
                for r in db.live_wal(rec.id, &stream)? {
                    rows.push((r.ts, r.wall_offset, r.row));
                }
                streams.insert(stream, rows);
            }
            let mut caller_rows = BTreeMap::new();
            for name in db.caller_row_streams(rec.id)? {
                caller_rows.insert(
                    name.clone(),
                    db.read_caller_rows(rec.id, &name, i64::MIN, i64::MAX)?
                        .into_iter()
                        .map(|r| (r.ts, r.blob))
                        .collect(),
                );
            }
            out.push(Readable {
                uuid: rec.uuid,
                labels: rec.meta.labels,
                complete: rec.complete,
                clock_anchor_wall_ns: rec.meta.clock_anchor_wall_ns,
                streams,
                clock_offsets: db.read_clock_offsets(rec.id)?,
                caller_rows,
            });
        }
        Ok(out)
    })
    .unwrap()
}

/// Build a publisher-side archive with something in all five tables.
fn build_publisher_archive(path: &std::path::Path) {
    let mut archive = Writer::create(path, Box::new(Tags)).unwrap();

    for name in ["a", "b"] {
        let mut w = archive.add_source(source_meta(name)).unwrap();

        // The caller's secondary index, which is what `caller_rows` is for.
        w.caller_rows(
            "s",
            vec![
                CallerRow {
                    ts: 500,
                    blob: format!("{name}:slots@500").into_bytes(),
                },
                // Two at one timestamp, which the table allows and which a
                // cursor keyed on timestamp alone would resume wrongly.
                CallerRow {
                    ts: 500,
                    blob: format!("{name}:more@500").into_bytes(),
                },
            ],
        )
        .unwrap();
        // A name no stream uses: still the caller's to keep, and still copied.
        w.caller_rows(
            "notes",
            vec![CallerRow {
                ts: 600,
                blob: b"a note".to_vec(),
            }],
        )
        .unwrap();

        // Two streams, one of them sealed and one left entirely in the tail.
        w.wal(vec![row("s", 1_000), row("s", 2_000), row("t", 1_500)])
            .unwrap();
        w.seal(vec!["s".to_string()]).unwrap();
        w.sync().unwrap();
        w.wal(vec![row("s", 3_000), row("t", 3_500)]).unwrap();
        w.sync().unwrap();
        w.finalize((3_500, 7)).unwrap();
    }
    archive.join().unwrap();
}

/// **The test this whole module exists for.** Publish an archive, subscribe
/// into a fresh one, and compare what reads back across all five tables
/// `rewrite` calls an archive.
///
/// It is the strongest available test of a replication format, and being able
/// to write it with no caller involved is the reason the format lives in this
/// crate rather than in a consumer.
#[test]
fn round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("origin.dendro");
    let copy = dir.path().join("copy.dendro");
    build_publisher_archive(&origin);

    {
        let db = Archive::open(&origin).unwrap();
        // From the beginning of time: a full copy is a catch-up with no floor.
        let (mut pub_, opening) =
            dendro::replicate::ArchivePublisher::catching_up(&db, i64::MIN).unwrap();
        let mut sub = subscriber(&copy);
        sub.apply_all(opening).unwrap();
        // One more poll, which ships the live tail the opening batch's
        // segments did not cover.
        sub.apply_all(pub_.next(&db).unwrap()).unwrap();
        sub.sync().unwrap();
        sub.finish().unwrap();
    }

    let before = readable(&origin);
    let after = readable(&copy);
    assert_eq!(before.len(), 2, "two sources");
    assert_eq!(
        before, after,
        "an archive published and subscribed back is the archive"
    );
}

/// Frames survive the wire on the way, which is the only way a real
/// publisher and subscriber are ever connected.
#[test]
fn round_trip_through_the_codec() {
    use dendro::replicate::wire::{encode_frame, write_preamble, FrameReader};

    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("origin.dendro");
    let copy = dir.path().join("copy.dendro");
    build_publisher_archive(&origin);

    let mut bytes = Vec::new();
    write_preamble(&mut bytes).unwrap();
    {
        let db = Archive::open(&origin).unwrap();
        let (mut pub_, opening) =
            dendro::replicate::ArchivePublisher::catching_up(&db, i64::MIN).unwrap();
        for frame in opening.iter().chain(&pub_.next(&db).unwrap()) {
            encode_frame(frame, &mut bytes).unwrap();
        }
    }

    let mut sub = subscriber(&copy);
    let mut reader = FrameReader::new(std::io::Cursor::new(bytes)).unwrap();
    while let Some(frame) = reader.next_frame().unwrap() {
        sub.apply(frame).unwrap();
    }
    sub.sync().unwrap();
    sub.finish().unwrap();

    assert_eq!(readable(&origin), readable(&copy));
}

/// A tailing publisher starts at the archive's present: the rows already there
/// are not re-shipped, and the ones that arrive after are.
#[test]
fn a_tailing_publisher_ships_only_what_arrives_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("live.dendro");
    let copy = dir.path().join("tail.dendro");

    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source_meta("a")).unwrap();
    w.wal(vec![row("s", 1_000), row("s", 2_000)]).unwrap();
    w.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    let (mut publisher, opening) = dendro::replicate::ArchivePublisher::tailing(&db).unwrap();
    let mut sub = subscriber(&copy);
    sub.apply_all(opening).unwrap();

    // Nothing new yet: one empty `Rows` frame, which is the keepalive.
    let idle = publisher.next(&db).unwrap();
    assert_eq!(idle.len(), 1);
    assert_eq!(sub.apply_all(idle).unwrap().rows, 0);

    w.wal(vec![row("s", 3_000)]).unwrap();
    w.sync().unwrap();
    assert_eq!(sub.apply_all(publisher.next(&db).unwrap()).unwrap().rows, 1);

    drop(w);
    archive.join().unwrap();
    sub.sync().unwrap();
    sub.finish().unwrap();

    let dst = Archive::open(&copy).unwrap();
    assert_eq!(
        wal_ts(&dst, 1, "s"),
        vec![3_000],
        "the archive's past was not re-shipped"
    );
}

/// An interval whose rows exceed one frame's limit is shipped as several
/// `Rows` frames sharing the interval's `seq`, each of which encodes. One
/// frame used to hold every row, and encoding it failed after the cursor had
/// moved past them, so the rows were never sent.
#[test]
fn an_interval_larger_than_a_frame_is_split_and_every_row_arrives() {
    use dendro::replicate::wire::{encode, MAX_FRAME_BYTES};

    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("live.dendro");
    let copy = dir.path().join("tail.dendro");
    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source_meta("a")).unwrap();
    w.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    let (mut publisher, opening) = dendro::replicate::ArchivePublisher::tailing(&db).unwrap();
    let mut sub = subscriber(&copy);
    sub.apply_all(opening).unwrap();

    // A little over one frame's worth, in 1 MiB rows.
    let n = MAX_FRAME_BYTES / (1 << 20) + 6;
    for ts in 0..n as i64 {
        w.wal(vec![WalRow {
            stream: "s".to_string(),
            ts,
            wall_offset: 0,
            row: vec![1; 1 << 20],
        }])
        .unwrap();
    }
    w.sync().unwrap();

    let frames = publisher.next(&db).unwrap();
    let seqs: Vec<u64> = frames
        .iter()
        .filter_map(|f| match f {
            Frame::Rows { seq, .. } => Some(*seq),
            _ => None,
        })
        .collect();
    assert!(seqs.len() > 1, "the interval is split: {seqs:?}");
    assert!(
        seqs.windows(2).all(|p| p[0] == p[1]),
        "one interval, one seq: {seqs:?}"
    );
    for frame in &frames {
        encode(frame).expect("every part fits in a frame");
    }
    let applied = sub.apply_all(frames).unwrap();
    assert_eq!((applied.rows, applied.gap), (n, false));

    drop(w);
    archive.join().unwrap();
    sub.sync().unwrap();
    sub.finish().unwrap();
    let dst = Archive::open(&copy).unwrap();
    assert_eq!(wal_ts(&dst, 1, "s").len(), n);
}

/// A `next` that fails changes nothing, so the call after the cause is gone
/// ships everything once: the index entry, the rows that depend on it, and
/// the sequence without a gap. A failed call used to have moved the index
/// cursor and the declared state already, so the entry was never sent and
/// the subscriber skipped every later row.
#[test]
fn a_failed_poll_leaves_nothing_shipped_and_the_retry_ships_it_once() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("live.dendro");
    let copy = dir.path().join("tail.dendro");
    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source_meta("a")).unwrap();
    w.wal(vec![row("b", 1_000)]).unwrap();
    w.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    let (mut publisher, opening) = dendro::replicate::ArchivePublisher::tailing(&db).unwrap();
    let mut sub = subscriber(&copy);
    sub.apply_all(opening).unwrap();

    // In one interval: an index entry and two rows on `a`, and a seal of `b`
    // past the cursor the opening set on it.
    w.caller_rows(
        "a".to_string(),
        vec![CallerRow {
            ts: 10_000,
            blob: b"slot".to_vec(),
        }],
    )
    .unwrap();
    w.wal(vec![row("a", 10_000), row("a", 11_000), row("b", 2_000)])
        .unwrap();
    w.seal(vec!["b".to_string()]).unwrap();
    w.sync().unwrap();
    assert!(publisher.next(&db).is_err());
    assert!(publisher.next(&db).is_err(), "the cause is still there");

    // Remove the cause: `b`'s segment goes, so nothing is past its cursor.
    w.evict_streams_before(5_000, Box::new(|s: &str| s == "b"))
        .unwrap();
    w.sync().unwrap();
    let frames = publisher.next(&db).unwrap();
    let applied = sub.apply_all(frames).unwrap();
    assert_eq!(
        (
            applied.index_entries,
            applied.rows,
            applied.rows_skipped,
            applied.gap
        ),
        (1, 2, 0, false)
    );
    drop(w);
    archive.join().unwrap();
    sub.finish().unwrap();
}

/// A seal carries rows out of the live tail. A publisher polling more slowly
/// than the source seals says so rather than shipping a stream with a hole in
/// it — the caller reconnects with a catch-up, which is what the segment
/// frames are for.
#[test]
fn a_publisher_outrun_by_a_seal_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("outrun.dendro");

    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source_meta("a")).unwrap();
    w.wal(vec![row("s", 1_000)]).unwrap();
    w.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    let (mut publisher, _) = dendro::replicate::ArchivePublisher::tailing(&db).unwrap();

    // Rows arrive and are sealed before the publisher ever reads them.
    w.wal(vec![row("s", 2_000), row("s", 3_000)]).unwrap();
    w.seal(vec!["s".to_string()]).unwrap();
    w.sync().unwrap();

    let err = publisher.next(&db).unwrap_err().to_string();
    assert!(err.contains("sealed past this publisher's cursor"), "{err}");
    assert!(err.contains("catching_up"), "{err}");

    drop(w);
    archive.join().unwrap();
}

/// An archive that has no index entries when the publisher attaches, and
/// gains them later, must still send a `Full` for the first of them.
///
/// The opening batch is `Full` and everything after it is `Delta`, which is
/// the truth for an archive — the opening batch is everything it holds. But an
/// archive holding *nothing* has an empty opening batch, and marking the
/// source as having sent its `Full` on the strength of an empty batch leaves
/// every later entry a `Delta`. A subscriber waits for a `Full` before it will
/// attribute rows to an index, so it would then skip every row for the life of
/// the connection.
#[test]
fn an_index_that_appears_after_the_publisher_attached_still_opens_with_a_full() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("late-index.dendro");
    let copy = dir.path().join("late-index-copy.dendro");

    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source_meta("a")).unwrap();
    // Rows, but no index entries at all when the publisher attaches.
    w.wal(vec![row("s", 1_000)]).unwrap();
    w.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    let (mut publisher, opening) = dendro::replicate::ArchivePublisher::tailing(&db).unwrap();
    let mut sub = subscriber(&copy);
    sub.apply_all(opening).unwrap();

    // The caller starts keeping an index, and then observes.
    w.caller_rows(
        "s",
        vec![CallerRow {
            ts: 1_500,
            blob: b"slots@1500".to_vec(),
        }],
    )
    .unwrap();
    w.wal(vec![row("s", 2_000)]).unwrap();
    w.sync().unwrap();

    let frames = publisher.next(&db).unwrap();
    let kinds: Vec<IndexKind> = frames
        .iter()
        .filter_map(|f| match f {
            Frame::Index { kind, .. } => Some(*kind),
            _ => None,
        })
        .collect();
    assert_eq!(
        kinds,
        vec![IndexKind::Full],
        "the first entry a source ever sends is its complete state"
    );

    let applied = sub.apply_all(frames).unwrap();
    assert_eq!(applied.index_entries, 1);
    assert_eq!(
        applied.rows, 1,
        "and the rows that reference it are applied, not skipped"
    );
    assert_eq!(applied.rows_skipped, 0);

    drop(w);
    archive.join().unwrap();
    sub.sync().unwrap();
    sub.finish().unwrap();

    let dst = Archive::open(&copy).unwrap();
    assert_eq!(wal_ts(&dst, 1, "s"), vec![2_000]);
}

/// A subscriber meeting a frame kind it does not know skips it and counts it
/// (WIRE.md §7), and the frames around it still arrive. Before this the
/// reader returned an error, so a subscriber older than its publisher stopped
/// at the first new kind rather than losing only what that kind carried.
#[test]
fn an_unknown_frame_kind_is_skipped_not_fatal() {
    use dendro::replicate::wire::{encode, write_preamble, FrameReader};

    let before = Frame::ClockOffset {
        source: 0,
        ts: 1,
        offset_ns: 2,
    };
    let after = Frame::ClockOffset {
        source: 0,
        ts: 3,
        offset_ns: 4,
    };
    let mut stream = Vec::new();
    write_preamble(&mut stream).unwrap();
    stream.extend(encode(&before).unwrap());
    // A kind no build has yet, without the must-understand bit: a length
    // prefix and a payload of kind 100.
    let unknown = [100u8, 9, 9, 9];
    stream.extend((unknown.len() as u32).to_le_bytes());
    stream.extend(unknown);
    stream.extend(encode(&after).unwrap());

    let mut reader = FrameReader::new(stream.as_slice()).unwrap();
    assert_eq!(reader.next_frame().unwrap(), Some(before));
    assert_eq!(reader.next_frame().unwrap(), Some(after));
    assert_eq!(reader.next_frame().unwrap(), None);
    assert_eq!(reader.skipped(), 1);
}

/// A kind with the high bit set is one a reader must understand to apply the
/// stream correctly, so a reader that does not know it stops there rather
/// than skipping it; the frames before it were read.
#[test]
fn an_unknown_must_understand_kind_is_an_error() {
    use dendro::replicate::wire::{encode, write_preamble, FrameReader};

    let before = Frame::ClockOffset {
        source: 0,
        ts: 1,
        offset_ns: 2,
    };
    let mut stream = Vec::new();
    write_preamble(&mut stream).unwrap();
    stream.extend(encode(&before).unwrap());
    let unknown = [0x80u8 | 100, 9, 9, 9];
    stream.extend((unknown.len() as u32).to_le_bytes());
    stream.extend(unknown);

    let mut reader = FrameReader::new(stream.as_slice()).unwrap();
    assert_eq!(reader.next_frame().unwrap(), Some(before));
    let err = reader.next_frame().unwrap_err().to_string();
    assert!(err.contains("228") && err.contains("must"), "{err}");
    assert_eq!(reader.skipped(), 0);
}

/// The frames that act on a resumed copy are refused by a subscriber that
/// resumes none, and the report of an unavailable span changes nothing.
#[test]
fn a_subscriber_that_resumes_nothing_refuses_the_resume_frames() {
    let dir = tempfile::tempdir().unwrap();
    let mut sub = subscriber(&dir.path().join("copy.dendro"));
    sub.apply(handshake(false)).unwrap();
    for frame in [
        Frame::Sync {
            source: 0,
            stream: "s".to_string(),
            at: 5,
        },
        Frame::SegmentAfter {
            source: 0,
            stream: "s".to_string(),
            after: 5,
            meta: SegmentMeta {
                rows: 1,
                first_ts: 6,
                last_ts: 6,
            },
            bytes: b"6".to_vec(),
            caller_index: None,
        },
    ] {
        let err = sub.apply(frame).unwrap_err().to_string();
        assert!(err.contains("resumes none"), "{err}");
    }
    let applied = sub
        .apply(Frame::Unavailable {
            source: 0,
            stream: "s".to_string(),
            after: 1,
            before: 9,
        })
        .unwrap();
    assert_eq!((applied.unavailable, applied.rows), (1, 0));
    sub.finish().unwrap();
}

/// The identity the subscriber's copy holds for its one source.
fn identity(path: &std::path::Path) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let db = Archive::open(path).unwrap();
    let sources = db.read_sources().unwrap();
    assert_eq!(sources.len(), 1);
    let meta = sources.into_iter().next().unwrap().meta;
    (meta.labels, meta.metadata)
}

fn source_updates(frames: &[Frame]) -> Vec<&Frame> {
    frames
        .iter()
        .filter(|f| matches!(f, Frame::SourceUpdate { .. }))
        .collect()
}

/// A metadata change after the handshake reaches a tailing subscriber as a
/// `SourceUpdate`, ahead of the source's rows, and a poll with no change
/// sends none.
#[test]
fn a_metadata_change_after_the_handshake_reaches_the_subscriber() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("live.dendro");
    let copy = dir.path().join("tail.dendro");

    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source_meta("a")).unwrap();
    w.wal(vec![row("s", 1_000)]).unwrap();
    w.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    let (mut publisher, opening) = dendro::replicate::ArchivePublisher::tailing(&db).unwrap();
    let mut sub = subscriber(&copy);
    sub.apply_all(opening).unwrap();

    let idle = publisher.next(&db).unwrap();
    assert!(
        source_updates(&idle).is_empty(),
        "nothing changed: {idle:?}"
    );

    w.update_metadata(BTreeMap::from([("k".to_string(), "v".to_string())]))
        .unwrap();
    w.wal(vec![row("s", 2_000)]).unwrap();
    w.sync().unwrap();

    let frames = publisher.next(&db).unwrap();
    assert_eq!(source_updates(&frames).len(), 1, "{frames:?}");
    assert!(
        matches!(frames.first(), Some(Frame::SourceUpdate { source: 0, metadata, .. })
            if metadata.get("k").map(String::as_str) == Some("v")),
        "the update precedes the source's rows: {frames:?}"
    );
    let applied = sub.apply_all(frames).unwrap();
    assert_eq!((applied.source_updates, applied.rows), (1, 1));

    let again = publisher.next(&db).unwrap();
    assert!(source_updates(&again).is_empty(), "sent once: {again:?}");

    drop(w);
    archive.join().unwrap();
    sub.sync().unwrap();
    sub.finish().unwrap();

    let (labels, metadata) = identity(&copy);
    assert_eq!(labels, source_meta("a").labels);
    assert_eq!(metadata.get("k").map(String::as_str), Some("v"));
}

/// A `SourceUpdate` replaces both maps, so a key the publisher's source no
/// longer has is removed from the copy rather than left behind.
#[test]
fn a_removed_key_is_removed_from_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("live.dendro");
    let copy = dir.path().join("tail.dendro");

    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut seed = source_meta("a");
    seed.labels.insert("tier".to_string(), "client".to_string());
    seed.metadata.insert("old".to_string(), "1".to_string());
    let mut w = archive.add_source(seed).unwrap();
    w.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    let (mut publisher, opening) = dendro::replicate::ArchivePublisher::tailing(&db).unwrap();
    // The copy's writer records its own encoder. The handshake carries no
    // `encoder` (the origin's encoder is unversioned), and the update below
    // carries a different one, which the copy must not take.
    let mut sub = Subscriber::new(Writer::create(&copy, Box::new(VersionedTags)).unwrap());
    sub.apply_all(opening).unwrap();

    let labels = BTreeMap::from([("source".to_string(), "renamed".to_string())]);
    let mut metadata = BTreeMap::from([("new".to_string(), "2".to_string())]);
    metadata.insert(dendro::keys::ENCODER.to_string(), "tags-1".to_string());
    w.set_identity(labels.clone(), metadata.clone()).unwrap();
    w.sync().unwrap();
    assert_eq!(
        sub.apply_all(publisher.next(&db).unwrap())
            .unwrap()
            .source_updates,
        1
    );

    drop(w);
    archive.join().unwrap();
    sub.sync().unwrap();
    sub.finish().unwrap();

    // The copy's own writer sessions are its file's, and are kept.
    let (got_labels, mut got_metadata) = identity(&copy);
    assert_eq!(
        got_metadata.remove(dendro::keys::ENCODER).as_deref(),
        Some("copy-1"),
        "the copy's encoder is kept"
    );
    let sessions = got_metadata
        .remove(dendro::keys::WRITER_SESSIONS)
        .expect("the copy's writer sessions are kept");
    metadata.remove(dendro::keys::ENCODER);
    assert_eq!((got_labels, got_metadata), (labels, metadata));
    let sessions: serde_json::Value = serde_json::from_str(&sessions).unwrap();
    assert_eq!(sessions.as_array().map(Vec::len), Some(2), "{sessions}");
}

/// A change to the labels alone, with the metadata unchanged, is sent too.
#[test]
fn a_label_change_alone_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("live.dendro");
    let copy = dir.path().join("tail.dendro");

    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source_meta("a")).unwrap();
    w.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    // The stored metadata, which holds keys the writer added (`encoder`).
    let metadata = db.read_sources().unwrap().remove(0).meta.metadata;
    assert!(!metadata.is_empty());
    let (mut publisher, opening) = dendro::replicate::ArchivePublisher::tailing(&db).unwrap();
    let mut sub = subscriber(&copy);
    sub.apply_all(opening).unwrap();

    let labels = BTreeMap::from([
        ("source".to_string(), "a".to_string()),
        ("tier".to_string(), "server".to_string()),
    ]);
    w.set_identity(labels.clone(), metadata.clone()).unwrap();
    w.sync().unwrap();
    assert_eq!(
        sub.apply_all(publisher.next(&db).unwrap())
            .unwrap()
            .source_updates,
        1
    );

    drop(w);
    archive.join().unwrap();
    sub.sync().unwrap();
    sub.finish().unwrap();

    // `writer_sessions` is the copy's own (`a_removed_key_is_removed_from_the_copy`).
    let (got_labels, mut got_metadata) = identity(&copy);
    let mut want_metadata = metadata;
    got_metadata.remove(dendro::keys::WRITER_SESSIONS);
    want_metadata.remove(dendro::keys::WRITER_SESSIONS);
    assert_eq!((got_labels, got_metadata), (labels, want_metadata));
}

/// A source created after the publisher opened gets a handshake with the next
/// ordinal and everything it holds, sealed segments included, on the next
/// poll, and its rows after that arrive as rows.
#[test]
fn a_source_created_after_the_publisher_opened_is_handshaken_and_caught_up() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("live.dendro");
    let copy = dir.path().join("tail.dendro");

    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut a = archive.add_source(source_meta("a")).unwrap();
    a.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    let (mut publisher, opening) = dendro::replicate::ArchivePublisher::tailing(&db).unwrap();
    let mut sub = subscriber(&copy);
    sub.apply_all(opening).unwrap();

    // Sealed and live rows, all written before the publisher's next poll.
    let mut b = archive.add_source(source_meta("b")).unwrap();
    b.wal(vec![row("s", 1_000), row("s", 2_000)]).unwrap();
    b.seal(vec!["s".to_string()]).unwrap();
    b.wal(vec![row("s", 3_000)]).unwrap();
    b.sync().unwrap();

    let frames = publisher.next(&db).unwrap();
    assert!(
        frames
            .iter()
            .any(|f| matches!(f, Frame::Handshake { source: 1, labels, .. }
                if labels == &source_meta("b").labels)),
        "{frames:?}"
    );
    let applied = sub.apply_all(frames).unwrap();
    assert_eq!((applied.sources, applied.segments, applied.rows), (1, 1, 1));

    b.wal(vec![row("s", 4_000)]).unwrap();
    b.sync().unwrap();
    let frames = publisher.next(&db).unwrap();
    assert!(
        !frames.iter().any(|f| matches!(f, Frame::Handshake { .. })),
        "handshaken once: {frames:?}"
    );
    assert_eq!(sub.apply_all(frames).unwrap().rows, 1);

    drop((a, b));
    archive.join().unwrap();
    sub.sync().unwrap();
    sub.finish().unwrap();

    let got = readable(&copy);
    let want = readable(&origin);
    assert_eq!(got.len(), 2);
    assert_eq!(got[1].labels, want[1].labels);
    assert_eq!(got[1].uuid, want[1].uuid);
    assert_eq!(
        got[1].streams["s"].iter().map(|r| r.0).collect::<Vec<_>>(),
        vec![1_000, 2_000, 3_000, 4_000]
    );
}

/// A `SourceUpdate` for an ordinal no handshake introduced is refused, as
/// every other frame kind is.
#[test]
fn a_source_update_without_a_handshake_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut sub = subscriber(&dir.path().join("copy.dendro"));
    let err = sub
        .apply(Frame::SourceUpdate {
            source: 3,
            ts: 0,
            labels: BTreeMap::new(),
            metadata: BTreeMap::new(),
        })
        .unwrap_err()
        .to_string();
    assert!(err.contains("no handshake"), "{err}");
}

/// A source created after a catching-up publisher opened is shipped from that
/// publisher's `since`, as the sources it opened with were.
#[test]
fn a_source_created_later_is_caught_up_from_since() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("live.dendro");
    let copy = dir.path().join("tail.dendro");

    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut a = archive.add_source(source_meta("a")).unwrap();
    a.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    let (mut publisher, opening) =
        dendro::replicate::ArchivePublisher::catching_up(&db, 5_000).unwrap();
    let mut sub = subscriber(&copy);
    sub.apply_all(opening).unwrap();

    // One segment before `since`, one after, and a live row.
    let mut b = archive.add_source(source_meta("b")).unwrap();
    b.wal(vec![row("s", 1_000), row("s", 2_000)]).unwrap();
    b.seal(vec!["s".to_string()]).unwrap();
    b.wal(vec![row("s", 6_000)]).unwrap();
    b.seal(vec!["s".to_string()]).unwrap();
    b.wal(vec![row("s", 7_000)]).unwrap();
    b.sync().unwrap();

    let applied = sub.apply_all(publisher.next(&db).unwrap()).unwrap();
    assert_eq!((applied.sources, applied.segments, applied.rows), (1, 1, 1));

    drop((a, b));
    archive.join().unwrap();
    sub.sync().unwrap();
    sub.finish().unwrap();

    assert_eq!(
        readable(&copy)[1].streams["s"]
            .iter()
            .map(|r| r.0)
            .collect::<Vec<_>>(),
        vec![6_000, 7_000]
    );
}

/// `events` is not one of the keys a copy keeps: an update replaces the
/// copy's with the publisher's.
#[test]
fn an_update_replaces_the_copys_events() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("live.dendro");
    let copy = dir.path().join("tail.dendro");

    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    // The copy receives this in the handshake, so it holds `events` before
    // the update.
    let mut seed = source_meta("a");
    seed.metadata.insert(
        dendro::keys::EVENTS.to_string(),
        r#"{"events":[{"timestamp":0,"description":"old"}]}"#.to_string(),
    );
    let mut w = archive.add_source(seed).unwrap();
    w.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    let (mut publisher, opening) = dendro::replicate::ArchivePublisher::tailing(&db).unwrap();
    let mut sub = subscriber(&copy);
    sub.apply_all(opening).unwrap();
    sub.sync().unwrap();

    let events = r#"{"events":[{"timestamp":1,"description":"publisher"}]}"#;
    w.update_metadata(BTreeMap::from([(
        dendro::keys::EVENTS.to_string(),
        events.to_string(),
    )]))
    .unwrap();
    w.sync().unwrap();
    sub.apply_all(publisher.next(&db).unwrap()).unwrap();

    drop(w);
    archive.join().unwrap();
    sub.sync().unwrap();
    sub.finish().unwrap();

    let (_, metadata) = identity(&copy);
    assert_eq!(
        metadata.get(dendro::keys::EVENTS).map(String::as_str),
        Some(events)
    );
}

/// A stream the publisher has shipped nothing of, sealed before a poll read
/// it, arrives as segments rather than losing the sealed rows: on a source
/// created after the publisher opened, and on a stream new to a source it
/// opened with.
#[test]
fn a_stream_sealed_before_its_first_poll_ships_its_segments() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("live.dendro");
    let copy = dir.path().join("tail.dendro");

    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut a = archive.add_source(source_meta("a")).unwrap();
    a.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    let (mut publisher, opening) = dendro::replicate::ArchivePublisher::tailing(&db).unwrap();
    let mut sub = subscriber(&copy);
    sub.apply_all(opening).unwrap();

    // `b` is handshaken while empty, so its stream is first seen later.
    let mut b = archive.add_source(source_meta("b")).unwrap();
    b.sync().unwrap();
    sub.apply_all(publisher.next(&db).unwrap()).unwrap();

    for w in [&mut a, &mut b] {
        w.wal(vec![row("s", 1_000), row("s", 2_000)]).unwrap();
        w.seal(vec!["s".to_string()]).unwrap();
        w.wal(vec![row("s", 3_000)]).unwrap();
        w.sync().unwrap();
    }
    let applied = sub.apply_all(publisher.next(&db).unwrap()).unwrap();
    assert_eq!((applied.segments, applied.rows), (2, 2));

    // A stream with nothing after its seal: its cursor starts at the
    // watermark, so a later poll does not ship its segment again.
    a.wal(vec![row("t", 1_000)]).unwrap();
    a.seal(vec!["t".to_string()]).unwrap();
    a.sync().unwrap();
    let applied = sub.apply_all(publisher.next(&db).unwrap()).unwrap();
    assert_eq!((applied.segments, applied.rows), (1, 0));
    let applied = sub.apply_all(publisher.next(&db).unwrap()).unwrap();
    assert_eq!((applied.segments, applied.segments_held), (0, 0));

    drop((a, b));
    archive.join().unwrap();
    sub.sync().unwrap();
    sub.finish().unwrap();

    let got = readable(&copy);
    assert_eq!(
        got[0].streams["t"].iter().map(|r| r.0).collect::<Vec<_>>(),
        vec![1_000]
    );
    for source in got {
        assert_eq!(
            source.streams["s"].iter().map(|r| r.0).collect::<Vec<_>>(),
            vec![1_000, 2_000, 3_000],
            "{:?}",
            source.labels
        );
    }
}

/// Under `catching_up`, a stream with only live rows when the publisher
/// opened has no cursor; a seal before the first poll ships those rows as a
/// segment too.
#[test]
fn a_live_only_stream_sealed_before_the_first_poll_is_caught_up() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("live.dendro");
    let copy = dir.path().join("tail.dendro");

    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut a = archive.add_source(source_meta("a")).unwrap();
    a.wal(vec![row("s", 1_000)]).unwrap();
    a.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    let (mut publisher, opening) =
        dendro::replicate::ArchivePublisher::catching_up(&db, 0).unwrap();
    let mut sub = subscriber(&copy);
    sub.apply_all(opening).unwrap();

    a.wal(vec![row("s", 2_000)]).unwrap();
    a.seal(vec!["s".to_string()]).unwrap();
    a.wal(vec![row("s", 3_000)]).unwrap();
    a.sync().unwrap();
    sub.apply_all(publisher.next(&db).unwrap()).unwrap();

    drop(a);
    archive.join().unwrap();
    sub.sync().unwrap();
    sub.finish().unwrap();
    assert_eq!(readable(&copy), readable(&origin));
}

/// A handshake for a source the subscriber's archive already holds is
/// refused by uuid, and the archive keeps its one copy. Each handshake used
/// to insert a new source row, so a reconnect into the same archive copied
/// every source again under the same uuid.
#[test]
fn a_reconnect_into_the_same_archive_is_refused_by_uuid() {
    use dendro::replicate::ArchivePublisher;

    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("live.dendro");
    let copy = dir.path().join("copy.dendro");
    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source_meta("a")).unwrap();
    w.wal(vec![row("s", 1_000)]).unwrap();
    w.sync().unwrap();
    let db = Archive::open(&origin).unwrap();

    let (_, opening) = ArchivePublisher::catching_up(&db, i64::MIN).unwrap();
    let mut sub = Subscriber::new(Writer::create(&copy, Box::new(Tags)).unwrap());
    sub.apply_all(opening).unwrap();
    sub.finish().unwrap();

    let (_, opening) = ArchivePublisher::catching_up(&db, i64::MIN).unwrap();
    let mut sub = Subscriber::new(Writer::open(&copy, Box::new(Tags)).unwrap());
    let err = sub.apply_all(opening).unwrap_err();
    assert!(
        matches!(err, dendro::Error::DuplicateSource { .. }),
        "{err}"
    );
    sub.finish().unwrap();
    drop(w);
    archive.join().unwrap();

    assert_eq!(
        Archive::open(&copy).unwrap().read_sources().unwrap().len(),
        1
    );
}

/// A seal records its clock observation at the newest row it sealed, so
/// offsets are not inserted in timestamp order: sealing stream `a` to 100 and
/// then `b` to 80 inserts 80 after 100, and the publisher ships the 80
/// although it has already shipped the 100.
#[test]
fn a_clock_offset_older_than_one_already_shipped_still_ships() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("offsets.dendro");
    let copy = dir.path().join("offsets-copy.dendro");

    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source_meta("a")).unwrap();
    w.wal(vec![row("a", 100), row("b", 80)]).unwrap();
    w.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    let (mut publisher, opening) = dendro::replicate::ArchivePublisher::tailing(&db).unwrap();
    let mut sub = subscriber(&copy);
    sub.apply_all(opening).unwrap();

    w.seal(vec!["a".to_string()]).unwrap();
    w.sync().unwrap();
    assert_eq!(
        sub.apply_all(publisher.next(&db).unwrap())
            .unwrap()
            .clock_offsets,
        1
    );

    w.seal(vec!["b".to_string()]).unwrap();
    w.sync().unwrap();
    let id = db.read_sources().unwrap()[0].id;
    assert_eq!(
        db.read_clock_offsets(id)
            .unwrap()
            .iter()
            .map(|o| o.0)
            .collect::<Vec<_>>(),
        vec![80, 100],
        "the origin holds both observations"
    );
    assert_eq!(
        sub.apply_all(publisher.next(&db).unwrap())
            .unwrap()
            .clock_offsets,
        1,
        "the observation at 80 arrived after the one at 100 and is shipped"
    );
    // Shipped once: a later poll sends neither again.
    assert_eq!(
        sub.apply_all(publisher.next(&db).unwrap())
            .unwrap()
            .clock_offsets,
        0
    );

    drop(w);
    archive.join().unwrap();
    sub.sync().unwrap();
    sub.finish().unwrap();
    let dst = Archive::open(&copy).unwrap();
    let dst_id = dst.read_sources().unwrap()[0].id;
    assert_eq!(
        dst.read_clock_offsets(dst_id)
            .unwrap()
            .iter()
            .map(|o| o.0)
            .collect::<Vec<_>>(),
        vec![80, 100]
    );
}

/// A tailing publisher starts at the archive's present, clock offsets
/// included: an observation the archive already held is not shipped.
#[test]
fn a_tailing_publisher_does_not_ship_the_clock_offsets_already_held() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("held.dendro");

    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source_meta("a")).unwrap();
    w.wal(vec![row("a", 100)]).unwrap();
    w.seal(vec!["a".to_string()]).unwrap();
    w.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    let (mut publisher, opening) = dendro::replicate::ArchivePublisher::tailing(&db).unwrap();
    let offsets = |frames: &[Frame]| {
        frames
            .iter()
            .filter(|f| matches!(f, Frame::ClockOffset { .. }))
            .count()
    };
    assert_eq!(offsets(&opening), 0);
    assert_eq!(
        offsets(&publisher.next(&db).unwrap()),
        0,
        "the held offset is the archive's past"
    );

    drop(w);
    archive.join().unwrap();
}

/// A catch-up from `since` ships the clock offsets held at or after it, and
/// not those held below it. An offset recorded after it opened ships
/// whatever its timestamp, as the segment its seal made does.
#[test]
fn a_catch_up_ships_the_offsets_from_since_and_every_later_one() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("since.dendro");

    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source_meta("a")).unwrap();
    w.wal(vec![
        row("old", 40),
        row("held", 95),
        row("a", 100),
        row("b", 50),
    ])
    .unwrap();
    w.seal(vec!["old".to_string()]).unwrap();
    w.seal(vec!["held".to_string()]).unwrap();
    w.sync().unwrap();

    let db = Archive::open(&origin).unwrap();
    let offsets = |frames: &[Frame]| -> Vec<i64> {
        frames
            .iter()
            .filter_map(|f| match f {
                Frame::ClockOffset { ts, .. } => Some(*ts),
                _ => None,
            })
            .collect()
    };
    let (mut publisher, opening) =
        dendro::replicate::ArchivePublisher::catching_up(&db, 90).unwrap();
    assert_eq!(offsets(&opening), vec![95], "40 is below since");

    w.seal(vec!["b".to_string()]).unwrap();
    w.seal(vec!["a".to_string()]).unwrap();
    w.sync().unwrap();
    let polled = publisher.next(&db).unwrap();
    assert!(
        polled
            .iter()
            .any(|f| matches!(f, Frame::Segment { stream, .. } if stream == "b")),
        "the segment of `b` ships"
    );
    assert_eq!(
        offsets(&polled),
        vec![50, 100],
        "and so does the offset its seal recorded"
    );
    assert_eq!(offsets(&publisher.next(&db).unwrap()), Vec::<i64>::new());

    drop(w);
    archive.join().unwrap();
}

/// The publisher forgets the offsets retention removed, once a poll has
/// seen them gone, so an observation recorded again at one of their
/// timestamps is shipped. A removal and a new observation at the same
/// timestamp between two polls read as the offset already sent.
#[test]
fn an_offset_recorded_again_after_retention_removed_it_ships() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("evicted.dendro");

    let mut archive = Writer::create(&origin, Box::new(Tags)).unwrap();
    let mut w = archive.add_source(source_meta("a")).unwrap();
    w.wal(vec![row("a", 100)]).unwrap();
    w.sync().unwrap();
    let db = Archive::open(&origin).unwrap();
    let (mut publisher, _) = dendro::replicate::ArchivePublisher::tailing(&db).unwrap();
    let offsets = |frames: Vec<Frame>| -> Vec<i64> {
        frames
            .into_iter()
            .filter_map(|f| match f {
                Frame::ClockOffset { ts, .. } => Some(ts),
                _ => None,
            })
            .collect()
    };

    w.clock_offset(10, 1).unwrap();
    w.sync().unwrap();
    assert_eq!(offsets(publisher.next(&db).unwrap()), vec![10]);

    w.evict_before(50).unwrap();
    assert!(offsets(publisher.next(&db).unwrap()).is_empty());
    w.clock_offset(10, 2).unwrap();
    w.sync().unwrap();
    assert_eq!(
        offsets(publisher.next(&db).unwrap()),
        vec![10],
        "the new observation at 10"
    );

    drop(w);
    archive.join().unwrap();
}

#[cfg(feature = "test-support")]
#[path = "support/region_files.rs"]
mod region_files;

/// Every test in this file again, on region files: the replication stream
/// does not depend on the layout, and the publisher reads a region file
/// through its synced view (FORMAT-v6-regions §R10, §R8).
#[cfg(feature = "test-support")]
#[test]
fn every_test_here_passes_on_region_files() {
    region_files::rerun_on_region_files(
        "every_test_here_passes_on_region_files",
        &["an_interval_larger_than_a_frame_is_split_and_every_row_arrives"],
    );
}
