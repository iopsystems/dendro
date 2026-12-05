// Drives the writer and its test-only constructor, so it needs both features.
#![cfg(all(feature = "write", feature = "test-support"))]

//! Retention and deferred seals: the writer seals the deferred streams
//! before it evicts, and a pass keeps every live row, so rows whose seal is
//! pending are never deleted. Those rows can include the one the rest need
//! to decode (a schema stated at a segment's start).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use dendro::archive::{Archive, Evicted, Faults, SourceMeta, WalRow};
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::{SourceWriter, Writer};

fn source() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

/// A row of stream `s`; `anchor` marks the row the rows after it need.
fn row(ts: i64, anchor: bool) -> WalRow {
    row_of("s", ts, anchor)
}

fn row_of(stream: &str, ts: i64, anchor: bool) -> WalRow {
    WalRow {
        stream: stream.to_string(),
        ts,
        wall_offset: ts * 10,
        row: vec![if anchor { b'A' } else { b'R' }],
    }
}

/// Decodes a row only after an anchor row and drops the rows before the
/// first anchor, as an encoder whose schema is stated once per segment does.
/// Sends the running count of `encode` calls on `calls`, when set, and
/// fails every call from `fail_from.0` on that encodes stream `fail_from.1`.
struct Anchored {
    count: Arc<AtomicUsize>,
    calls: Option<Mutex<Sender<usize>>>,
    fail_from: Option<(usize, &'static str)>,
}

impl Anchored {
    fn new(calls: Option<Sender<usize>>) -> Self {
        Self {
            count: Arc::new(AtomicUsize::new(0)),
            calls: calls.map(Mutex::new),
            fail_from: None,
        }
    }
}

impl SegmentEncoder for Anchored {
    fn encode(&self, ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        let stream = ctx.stream;
        let n = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(calls) = &self.calls {
            let _ = calls.lock().unwrap().send(n);
        }
        if self
            .fail_from
            .is_some_and(|(from, name)| n >= from && stream == name)
        {
            return Err("encoder refused the rows".into());
        }
        let mut anchored = false;
        let mut decoded = Vec::new();
        for r in rows {
            anchored |= r.row == b"A";
            if anchored {
                decoded.push(r.ts);
            }
        }
        let (Some(first), Some(last)) = (decoded.first(), decoded.last()) else {
            return Ok(None);
        };
        let ts: Vec<String> = decoded.iter().map(|t| t.to_string()).collect();
        Ok(Some(Segment {
            bytes: ts.join(",").into_bytes(),
            rows: decoded.len() as u64,
            first_ts: *first,
            last_ts: *last,
            index: None,
        }))
    }
}

/// Fail every write the archive makes from now on, and stop failing them
/// when `release` yields.
fn fail_until(faults: &Faults, release: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    faults.fail_from_next();
    let faults = faults.clone();
    std::thread::spawn(move || {
        release();
        faults.clear();
    })
}

/// Each segment of `s` as `(first_ts, last_ts)`, and its bytes.
fn segments(path: &Path, id: i64) -> (Vec<(i64, i64)>, Vec<String>) {
    segments_of(path, id, "s")
}

fn segments_of(path: &Path, id: i64, stream: &str) -> (Vec<(i64, i64)>, Vec<String>) {
    let segs = Archive::open(path)
        .unwrap()
        .read_segments(id, stream)
        .unwrap();
    (
        segs.iter()
            .map(|s| (s.meta.first_ts, s.meta.last_ts))
            .collect(),
        segs.iter()
            .map(|s| String::from_utf8(s.bytes.clone()).unwrap())
            .collect(),
    )
}

fn wal_rows(path: &Path) -> i64 {
    wal_rows_of(path, "s")
}

/// The live rows of `stream` of the archive's one source.
fn wal_rows_of(path: &Path, stream: &str) -> i64 {
    let db = Archive::open(path).unwrap();
    let id = db.read_sources().unwrap()[0].id;
    db.read_wal(id, stream).unwrap().len() as i64
}

/// A seal deferred by failing writes, then a retention pass after the
/// writes succeed again: the pass seals the stream first, so the anchor
/// at 1000 is in a segment and the rows after the cutoff decode. Before,
/// the pass deleted the live rows at 1000 and 2000 and the next seal of
/// 3000 decoded nothing.
#[test]
fn eviction_seals_a_deferred_stream_first() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deferred.dendro");
    let faults = Faults::new();
    let mut archive =
        Writer::create_with_faults(&path, Box::new(Anchored::new(None)), &faults).unwrap();
    let mut w = archive.add_source(source()).unwrap();
    let id = w.source_id();
    for ts in 1..=3 {
        w.wal(vec![row(ts * 1_000, ts == 1)]).unwrap();
    }
    w.sync().unwrap();

    faults.fail_from_next();
    w.seal(vec!["s".to_string()]).unwrap();
    w.sync().unwrap();
    faults.clear();
    assert_eq!(segments(&path, id).0, [], "the seal was deferred");

    let evicted = w.evict_before(2_500).unwrap();
    assert_eq!(evicted.kept_live_rows, 0, "{evicted:?}");
    assert_eq!(
        segments(&path, id),
        (vec![(1_000, 3_000)], vec!["1000,2000,3000".to_string()])
    );

    drop(w);
    archive.join().unwrap();
}

/// A stream nobody has sealed keeps its live rows through a pass whose
/// cutoff is past them, so the anchor at 1000 is still there when the stream
/// seals and every row decodes. When eviction deleted live rows, the pass
/// took 1000 and 2000, and the seal of 3000 decoded nothing.
#[test]
fn eviction_keeps_an_unsealed_streams_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("anchor.dendro");
    let mut archive = Writer::create(&path, Box::new(Anchored::new(None))).unwrap();
    let mut w = archive.add_source(source()).unwrap();
    let id = w.source_id();
    for ts in 1..=3 {
        w.wal(vec![row(ts * 1_000, ts == 1)]).unwrap();
    }
    w.sync().unwrap();

    let evicted = w.evict_before(2_500).unwrap();
    assert_eq!(
        (evicted.wal_rows, evicted.kept_live_rows),
        (0, 2),
        "{evicted:?}"
    );
    w.seal(vec!["s".to_string()]).unwrap();
    w.sync().unwrap();
    assert_eq!(
        segments(&path, id),
        (vec![(1_000, 3_000)], vec!["1000,2000,3000".to_string()])
    );
    drop(w);
    archive.join().unwrap();
}

/// The retry before the pass fails in the encoder, which no retry fixes:
/// the stream is no longer deferred, so the next pass does not retry it,
/// the pass keeps its live rows as it keeps any stream's, and the writer
/// stays up.
#[test]
fn an_encoder_failure_in_the_retry_is_not_retried_at_the_next_pass() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("encoder.dendro");
    let mut encoder = Anchored::new(None);
    // Calls 1 to 4 are the deferred seal's attempts; 5 is the retry, and
    // every call after it fails too, so a stream left on the list would be
    // retried and fail again rather than seal.
    encoder.fail_from = Some((5, "s"));
    let calls = Arc::clone(&encoder.count);
    let faults = Faults::new();
    let mut archive = Writer::create_with_faults(&path, Box::new(encoder), &faults).unwrap();
    let mut w = archive.add_source(source()).unwrap();
    for ts in 1..=3 {
        w.wal(vec![row(ts * 1_000, ts == 1)]).unwrap();
    }
    w.sync().unwrap();

    faults.fail_from_next();
    w.seal(vec!["s".to_string()]).unwrap();
    w.sync().unwrap();
    faults.clear();

    let evicted = w.evict_before(2_500).unwrap();
    assert_eq!(evicted.kept_live_rows, 2, "{evicted:?}");
    assert_eq!(wal_rows(&path), 3);

    assert_eq!(calls.load(Ordering::SeqCst), 5);
    let evicted = w.evict_before(2_500).unwrap();
    assert_eq!(evicted.kept_live_rows, 2, "{evicted:?}");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        5,
        "taken off the list: the second pass did not retry it"
    );
    w.wal(vec![row(4_000, true)]).unwrap();
    w.sync().unwrap();
    drop(w);
    archive.join().unwrap();
    assert_eq!(wal_rows(&path), 4, "the writer still commits");
}

/// Two streams deferred in one seal, and the retry fails in the encoder for
/// `s` only, which is retried first: `t` is still tried and seals, `s`
/// keeps its live rows, and neither stays deferred. Calls 1 to 8 are the
/// deferred seal's four attempts at both streams; 9 is the retry of `s`
/// and 10 the retry of `t`.
#[test]
fn an_encoder_failure_in_one_stream_does_not_hold_another() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two.dendro");
    let mut encoder = Anchored::new(None);
    encoder.fail_from = Some((9, "s"));
    let faults = Faults::new();
    let mut archive = Writer::create_with_faults(&path, Box::new(encoder), &faults).unwrap();
    let mut w = archive.add_source(source()).unwrap();
    let id = w.source_id();
    for ts in 1..=3 {
        w.wal(vec![
            row_of("s", ts * 1_000, ts == 1),
            row_of("t", ts * 1_000, ts == 1),
        ])
        .unwrap();
    }
    w.sync().unwrap();

    faults.fail_from_next();
    w.seal(vec!["s".to_string(), "t".to_string()]).unwrap();
    w.sync().unwrap();
    faults.clear();

    let evicted = w.evict_before(2_500).unwrap();
    assert_eq!(
        evicted.kept_live_rows, 2,
        "s's rows at 1000 and 2000: {evicted:?}"
    );
    assert_eq!(
        segments_of(&path, id, "t"),
        (vec![(1_000, 3_000)], vec!["1000,2000,3000".to_string()])
    );
    assert_eq!(segments_of(&path, id, "s").0, []);
    assert_eq!(wal_rows_of(&path, "s"), 3);
    drop(w);
    archive.join().unwrap();
}

/// The retry before the pass also fails, and writes succeed again only
/// after it: the pass still evicts the stream's segment before the cutoff
/// and keeps its live rows, which seal whole with the next seal.
///
/// The writes start succeeding between the retry's last attempt and the
/// end of the pass's retries. The encoder runs once per attempt, before the
/// attempt's commit, so the ninth call (one for the first seal, four
/// attempts for the deferred seal, four for the retry) starts the last
/// attempt, whose commit fails at once. The pass that follows retries for
/// 10 + 50 + 250 ms, so clearing the fault 150 ms after the ninth call
/// lands inside the pass's retries.
#[test]
fn eviction_keeps_the_live_rows_of_a_stream_whose_seal_still_cannot_commit() {
    still_deferred(|w, cutoff| w.evict_before(cutoff).unwrap(), true);
}

/// The same with a caller's filter that names the stream.
#[test]
fn a_filtered_eviction_of_a_still_deferred_stream_keeps_its_live_rows() {
    still_deferred(
        |w, cutoff| {
            w.evict_streams_before(cutoff, Box::new(|s: &str| s == "s"))
                .unwrap()
        },
        true,
    );
}

/// A caller's filter that does not name the stream leaves it alone.
#[test]
fn a_still_deferred_stream_the_filter_skips_is_left_alone() {
    still_deferred(
        |w, cutoff| {
            w.evict_streams_before(cutoff, Box::new(|s: &str| s != "s"))
                .unwrap()
        },
        false,
    );
}

/// A sealed segment [100, 200], then rows 1000 (an anchor), 2000 and 3000
/// whose seal is deferred, its retry at the start of `evict` failing too,
/// and the pass at 2500 that follows. `named` is whether the pass's filter
/// names the stream.
fn still_deferred(evict: fn(&mut SourceWriter, i64) -> Evicted, named: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deferred.dendro");
    let (calls_tx, calls_rx): (Sender<usize>, Receiver<usize>) = channel();
    let faults = Faults::new();
    let mut archive =
        Writer::create_with_faults(&path, Box::new(Anchored::new(Some(calls_tx))), &faults)
            .unwrap();
    let mut w = archive.add_source(source()).unwrap();
    let id = w.source_id();
    w.wal(vec![row(100, true)]).unwrap();
    w.wal(vec![row(200, false)]).unwrap();
    w.seal(vec!["s".to_string()]).unwrap();
    for ts in 1..=3 {
        w.wal(vec![row(ts * 1_000, ts == 1)]).unwrap();
    }
    w.sync().unwrap();
    assert_eq!(segments(&path, id).0, [(100, 200)]);

    let holder = fail_until(&faults, move || {
        while calls_rx.recv().unwrap() < 9 {}
        std::thread::sleep(Duration::from_millis(150));
    });
    w.seal(vec!["s".to_string()]).unwrap();
    let evicted = evict(&mut w, 2_500);
    holder.join().unwrap();
    let (segments_gone, kept) = if named { (1, 2) } else { (0, 0) };
    assert_eq!(evicted.segments, segments_gone, "{evicted:?}");
    assert_eq!(evicted.kept_live_rows, kept, "{evicted:?}");
    assert_eq!(wal_rows(&path), 3, "the live rows are kept");

    w.seal(vec!["s".to_string()]).unwrap();
    w.sync().unwrap();
    drop(w);
    archive.join().unwrap();
    let sealed = segments(&path, id);
    let last = (vec![(1_000, 3_000)], vec!["1000,2000,3000".to_string()]);
    if named {
        assert_eq!(sealed, last);
    } else {
        assert_eq!(sealed.0, [(100, 200), (1_000, 3_000)]);
        assert_eq!(sealed.1[1], last.1[0]);
    }
}

/// Two streams deferred, and the retry of the first fails on its writes:
/// the second is not tried, so a pass costs one retry schedule however many
/// streams are deferred. Calls 1 to 8 are the deferred seal's four attempts
/// at both streams and 9 to 12 the retry of `s`; the fault clears 150 ms
/// after call 12, inside the pass's retries, as in [`still_deferred`].
#[test]
fn after_one_retry_fails_the_rest_are_not_tried() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("untried.dendro");
    let (calls_tx, calls_rx): (Sender<usize>, Receiver<usize>) = channel();
    let encoder = Anchored::new(Some(calls_tx));
    let calls = Arc::clone(&encoder.count);
    let faults = Faults::new();
    let mut archive = Writer::create_with_faults(&path, Box::new(encoder), &faults).unwrap();
    let mut w = archive.add_source(source()).unwrap();
    for ts in 1..=3 {
        w.wal(vec![
            row_of("s", ts * 1_000, ts == 1),
            row_of("t", ts * 1_000, ts == 1),
        ])
        .unwrap();
    }
    w.sync().unwrap();

    let holder = fail_until(&faults, move || {
        while calls_rx.recv().unwrap() < 12 {}
        std::thread::sleep(Duration::from_millis(150));
    });
    w.seal(vec!["s".to_string(), "t".to_string()]).unwrap();
    let evicted = w.evict_before(2_500).unwrap();
    holder.join().unwrap();
    assert_eq!(evicted.kept_live_rows, 4, "{evicted:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 12, "t was not tried");
    assert_eq!(wal_rows_of(&path, "s"), 3);
    assert_eq!(wal_rows_of(&path, "t"), 3);
    drop(w);
    archive.join().unwrap();
}
