//! FORMAT-v6.md §10.6, the rebase while writing: a `Writer` used as a
//! rolling buffer (retention keeps a fixed window) rebases between messages,
//! so the file's apparent size stays bounded with punching, and its apparent
//! and allocated sizes stay bounded without it. No tick is lost or counted
//! as dropped for a rebase, and readers and a publisher follow each rebase
//! and ship every row once.

#![cfg(all(feature = "write", feature = "test-support"))]

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use dendro::archive::{Archive, Faults, RebaseWhileWriting, SourceMeta, SpaceStats, WalRow};
use dendro::replicate::{ArchivePublisher, Frame};
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::{SourceWriter, Writer};

/// The bytes of each tick's one row.
const ROW: usize = 16 << 10;
/// Ticks per seal and retention pass.
const ROUND: i64 = 8;
/// Retention keeps the ticks after `ts - WINDOW`.
const WINDOW: i64 = 64;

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
        row: vec![ts as u8; ROW],
    }
}

/// A segment holding its rows' bytes, so a seal appends as much as the
/// ticks it retires.
struct Concat;

impl SegmentEncoder for Concat {
    fn encode(&self, _ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
            return Ok(None);
        };
        Ok(Some(Segment {
            bytes: rows.iter().flat_map(|r| r.row.iter().copied()).collect(),
            rows: rows.len() as u64,
            first_ts: first.ts,
            last_ts: last.ts,
            index: None,
        }))
    }
}

/// Thresholds under which neither trigger holds on these archives.
fn never() -> RebaseWhileWriting {
    RebaseWhileWriting {
        min_apparent: u64::MAX,
        min_unpunched: u64::MAX,
        ..RebaseWhileWriting::default()
    }
}

/// A rolling buffer at `path`: a writer with `limits` and one source.
fn rolling(path: &Path, faults: &Faults, limits: RebaseWhileWriting) -> (Writer, SourceWriter) {
    let mut w = Writer::create_with_faults(path, Box::new(Concat), faults).unwrap();
    w.set_rebase_while_writing(limits).unwrap();
    let s = w.add_source(meta()).unwrap();
    (w, s)
}

/// One round: `ROUND` ticks after `ts`, a seal, and a retention pass that
/// keeps the last `WINDOW` ticks. Returns the newest tick.
fn round(s: &mut SourceWriter, ts: i64) -> i64 {
    for t in ts + 1..=ts + ROUND {
        s.wal(vec![row(t)]).unwrap();
    }
    let newest = ts + ROUND;
    s.seal(vec!["s".to_string()]).unwrap();
    s.evict_before(newest - WINDOW).unwrap();
    newest
}

/// The bytes one round appends: its ticks, its segment, and an allowance
/// for the commit framing and indexes that follow.
const ROUND_BYTES: u64 = 2 * ROUND as u64 * ROW as u64 + (256 << 10);

/// The ticks the archive at `path` holds, sealed or live, in order.
fn held(path: &Path, id: i64) -> Vec<i64> {
    let r = Archive::open(path).unwrap();
    let mut ts: Vec<i64> = r
        .read_segments(id, "s")
        .unwrap()
        .iter()
        .flat_map(|g| g.meta.first_ts..=g.meta.last_ts)
        .collect();
    ts.extend(r.live_wal(id, "s").unwrap().iter().map(|w| w.ts));
    ts
}

/// `ts` is every tick from about `newest - WINDOW` to `newest`: retention
/// keeps whole segments, so up to one round more.
fn assert_window(ts: &[i64], newest: i64) {
    let first = *ts.first().expect("the window is empty");
    assert_eq!(
        ts,
        (first..=newest).collect::<Vec<_>>(),
        "not contiguous to {newest}"
    );
    assert!(
        (newest - WINDOW - ROUND..=newest - WINDOW).contains(&first),
        "the window starts at {first}, newest {newest}"
    );
}

/// Run `rounds` rounds and return the space stats after each.
fn run(w: &mut Writer, s: &mut SourceWriter, rounds: usize) -> (i64, Vec<SpaceStats>) {
    let mut ts = 0;
    let mut seen = Vec::new();
    for _ in 0..rounds {
        ts = round(s, ts);
        seen.push(w.space_stats().unwrap());
    }
    (ts, seen)
}

/// With punching, trigger 1 (apparent size past max(min_apparent,
/// live_factor x live)) keeps the file's length bounded while the writer
/// appends many times the live size. With the trigger off the same
/// workload's length is every byte appended.
#[test]
fn a_rolling_buffer_s_apparent_size_stays_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let limits = RebaseWhileWriting {
        min_apparent: 4 << 20,
        live_factor: 4,
        min_unpunched: u64::MAX,
        ..RebaseWhileWriting::default()
    };
    let rounds = 200;

    let path = dir.path().join("on.dendro");
    let faults = Faults::new();
    let (mut w, mut s) = rolling(&path, &faults, limits);
    let id = s.source_id();
    let (newest, seen) = run(&mut w, &mut s, rounds);
    let max_live = seen.iter().map(|st| st.live_bytes).max().unwrap();
    for (i, st) in seen.iter().enumerate() {
        assert_eq!(st.punches_refused, 0);
        let bound = limits.min_apparent.max(limits.live_factor * max_live) + ROUND_BYTES;
        assert!(
            st.apparent_bytes <= bound,
            "round {i}: apparent {} above {bound}: {st:?}",
            st.apparent_bytes
        );
    }
    let last = seen.last().unwrap();
    assert!(last.rebases >= 3, "{last:?}");
    assert_eq!(last.rebases_skipped, 0, "{last:?}");
    let appended = rounds as u64 * 2 * ROUND as u64 * ROW as u64;
    assert!(
        appended >= 20 * max_live,
        "the workload appended {appended}, under 20 x its live {max_live}"
    );
    assert_eq!(s.dropped_ticks(), 0);
    drop(s);
    w.join().unwrap();
    assert_window(&held(&path, id), newest);

    // The control: the same workload with the triggers off grows with every
    // byte appended.
    let path = dir.path().join("off.dendro");
    let (mut w, mut s) = rolling(&path, &Faults::new(), never());
    let (_, seen) = run(&mut w, &mut s, rounds);
    let last = seen.last().unwrap();
    assert_eq!(last.rebases, 0);
    assert!(
        last.apparent_bytes >= appended,
        "without the trigger: {last:?}"
    );
}

/// Where punching is refused, trigger 2 (bytes not live past
/// max(min_unpunched, live)) bounds both the apparent and the allocated
/// size. Trigger 1 is set out of reach, so it is trigger 2 that acts.
#[test]
fn a_rolling_buffer_without_punching_stays_bounded() {
    let dir = tempfile::tempdir().unwrap();
    // Steps back to back: the bound below does not count what is appended
    // while a rebase rests between its steps.
    let limits = RebaseWhileWriting {
        min_unpunched: 2 << 20,
        rest_factor: 0,
        ..RebaseWhileWriting::default()
    };
    let rounds = 200;
    let path = dir.path().join("np.dendro");
    let faults = Faults::new();
    faults.refuse_punches(true);
    let (mut w, mut s) = rolling(&path, &faults, limits);
    let id = s.source_id();
    let (newest, seen) = run(&mut w, &mut s, rounds);
    let max_live = seen.iter().map(|st| st.live_bytes).max().unwrap();
    // The 16 MiB preallocation chunk (§10.1) beyond the apparent size.
    let chunk = 16 << 20;
    for (i, st) in seen.iter().enumerate() {
        let bound = max_live + limits.min_unpunched.max(max_live) + ROUND_BYTES;
        assert!(
            st.apparent_bytes <= bound,
            "round {i}: apparent {} above {bound}: {st:?}",
            st.apparent_bytes
        );
        if let Some(a) = st.allocated_bytes {
            assert!(
                a <= bound + chunk,
                "round {i}: allocated {a} above {}: {st:?}",
                bound + chunk
            );
        }
    }
    let last = seen.last().unwrap();
    assert!(last.punches_refused >= 1, "{last:?}");
    assert!(last.rebases >= 3, "{last:?}");
    let appended = rounds as u64 * 2 * ROUND as u64 * ROW as u64;
    assert!(appended >= 2 * (bound_of(max_live, &limits) + chunk));
    assert_eq!(s.dropped_ticks(), 0);
    drop(s);
    w.join().unwrap();
    assert_window(&held(&path, id), newest);
}

fn bound_of(live: u64, l: &RebaseWhileWriting) -> u64 {
    live + l.min_unpunched.max(live) + ROUND_BYTES
}

fn shipped(frames: &[Frame]) -> Vec<i64> {
    frames
        .iter()
        .flat_map(|f| match f {
            Frame::Rows { rows, .. } => rows.iter().map(|r| r.ts).collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// §12.1, §13: a reader and a publisher reading a rolling buffer that
/// rebases while writing follow each rebase, lose no committed row, and
/// ship each row once. A second reader that only refreshes reaches the same
/// file.
#[test]
fn readers_and_a_publisher_follow_rebases_while_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let limits = RebaseWhileWriting {
        min_apparent: 1 << 20,
        live_factor: 4,
        min_unpunched: u64::MAX,
        ..RebaseWhileWriting::default()
    };
    let (mut w, mut s) = rolling(&path, &Faults::new(), limits);
    let id = s.source_id();
    s.sync().unwrap();
    let reader = Archive::open(&path).unwrap();
    let plain = Archive::open(&path).unwrap();
    let (mut publisher, opening) = ArchivePublisher::catching_up(&reader, 0).unwrap();
    let mut sent = shipped(&opening);
    let mut ts = 0;
    let mut uuids = vec![reader.file_uuid()];
    for _ in 0..60 {
        for t in ts + 1..=ts + ROUND {
            s.wal(vec![row(t)]).unwrap();
            s.sync().unwrap();
            sent.extend(shipped(&publisher.next(&reader).unwrap()));
        }
        ts += ROUND;
        s.seal(vec!["s".to_string()]).unwrap();
        s.evict_before(ts - WINDOW).unwrap();
        s.sync().unwrap();
        sent.extend(shipped(&publisher.next(&reader).unwrap()));
        if uuids.last() != Some(&reader.file_uuid()) {
            uuids.push(reader.file_uuid());
        }
    }
    let st = w.space_stats().unwrap();
    assert!(st.rebases >= 3, "{st:?}");
    assert!(
        uuids.len() >= 3,
        "the reader followed {} files",
        uuids.len()
    );
    assert_eq!(sent, (1..=ts).collect::<Vec<_>>(), "each row shipped once");
    // `space_stats` is a message, and a rebase step (the final one
    // included) may run before the writer takes it: refresh both.
    reader.refresh().unwrap();
    plain.refresh().unwrap();
    assert_eq!(plain.file_uuid(), reader.file_uuid());
    let mut seen: Vec<i64> = plain
        .read_segments(id, "s")
        .unwrap()
        .iter()
        .flat_map(|g| g.meta.first_ts..=g.meta.last_ts)
        .collect();
    seen.extend(plain.live_wal(id, "s").unwrap().iter().map(|r| r.ts));
    assert_window(&seen, ts);
    assert_eq!(s.dropped_ticks(), 0);
    drop(s);
    w.join().unwrap();
}

/// A rebase that fails before its rename is skipped and counted, the ticks
/// around it commit, and none counts as dropped; the next try waits for
/// `retry_after`.
#[test]
fn a_failed_rebase_while_writing_drops_no_tick() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.dendro");
    let faults = Faults::new();
    let limits = RebaseWhileWriting {
        min_apparent: 1 << 20,
        live_factor: 4,
        min_unpunched: u64::MAX,
        retry_after: Duration::from_secs(3600),
        ..RebaseWhileWriting::default()
    };
    let (mut w, mut s) = rolling(&path, &faults, limits);
    let id = s.source_id();
    let mut ts = 0;
    // Fill to just under the bound with the triggers off, then arm a
    // failure of the next rebase's first write (the new file's header).
    // It is armed when that rebase starts, so a heartbeat or a due full
    // sync before it cannot take the fault.
    w.set_rebase_while_writing(never()).unwrap();
    while {
        let st = w.space_stats().unwrap();
        st.apparent_bytes <= limits.min_apparent.max(limits.live_factor * st.live_bytes)
    } {
        ts = round(&mut s, ts);
    }
    faults.fail_in_next_rebase(1);
    w.set_rebase_while_writing(limits).unwrap();
    // Rounds that keep the trigger holding: a try after each would rebase.
    for _ in 0..4 {
        ts = round(&mut s, ts);
        let st = w.space_stats().unwrap();
        assert!(
            st.apparent_bytes > limits.min_apparent.max(limits.live_factor * st.live_bytes),
            "the trigger holds: {st:?}"
        );
    }
    let st = w.space_stats().unwrap();
    assert!(faults.fired());
    assert_eq!(st.rebases, 0, "{st:?}");
    assert_eq!(st.rebases_skipped, 1, "one try, then the wait: {st:?}");
    assert!(
        st.last_rebase_skipped
            .as_deref()
            .is_some_and(|r| r.contains("while writing (apparent)")),
        "{st:?}"
    );
    assert_eq!(s.dropped_ticks(), 0);
    drop(s);
    w.join().unwrap();
    assert_window(&held(&path, id), ts);
}

/// Run rounds until trigger 1 holds for `limits`, with the triggers off
/// until then. Returns the newest tick.
fn fill_to_trigger(w: &mut Writer, s: &mut SourceWriter, limits: &RebaseWhileWriting) -> i64 {
    let mut ts = 0;
    w.set_rebase_while_writing(never()).unwrap();
    while {
        let st = w.space_stats().unwrap();
        st.apparent_bytes <= limits.min_apparent.max(limits.live_factor * st.live_bytes)
    } {
        ts = round(s, ts);
    }
    ts
}

/// §10.6: a rebase while writing whose copy passes its deadline is
/// abandoned and counted as skipped, and no tick is dropped for it. A
/// budget of zero puts the deadline before the copy's first commit.
#[test]
fn a_rebase_while_writing_past_its_deadline_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("d.dendro");
    let limits = RebaseWhileWriting {
        min_apparent: 1 << 20,
        live_factor: 4,
        min_unpunched: u64::MAX,
        budget: Duration::ZERO,
        retry_after: Duration::from_secs(3600),
        ..RebaseWhileWriting::default()
    };
    let (mut w, mut s) = rolling(&path, &Faults::new(), never());
    let id = s.source_id();
    let mut ts = fill_to_trigger(&mut w, &mut s, &limits);
    let dropped = s.dropped_ticks();
    w.set_rebase_while_writing(limits).unwrap();
    for _ in 0..4 {
        ts = round(&mut s, ts);
    }
    let st = w.space_stats().unwrap();
    assert_eq!(st.rebases, 0, "{st:?}");
    assert_eq!(st.rebases_skipped, 1, "one try, then the wait: {st:?}");
    assert!(
        st.last_rebase_skipped
            .as_deref()
            .is_some_and(|r| r.contains("while writing (apparent)") && r.contains("deadline")),
        "{st:?}"
    );
    assert_eq!(s.dropped_ticks(), dropped);
    assert_eq!(dropped, 0);
    drop(s);
    w.join().unwrap();
    assert_window(&held(&path, id), ts);
}

/// §10.6: while a rebase keeps being skipped, each skip in a row doubles
/// the wait before the next try. With a 250 ms first wait, the tries come
/// at about 0, 0.25, 0.75 and 1.75 s, four in all, and the next at 3.75 s;
/// 2 to 5 leaves room for a loaded runner. Without the doubling there are
/// about thirteen.
#[test]
fn skipped_rebases_while_writing_back_off() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("b.dendro");
    let limits = RebaseWhileWriting {
        min_apparent: 1 << 20,
        live_factor: 4,
        min_unpunched: u64::MAX,
        budget: Duration::ZERO,
        retry_after: Duration::from_millis(250),
        max_retry_after: Duration::from_secs(3600),
        ..RebaseWhileWriting::default()
    };
    let (mut w, mut s) = rolling(&path, &Faults::new(), never());
    fill_to_trigger(&mut w, &mut s, &limits);
    w.set_rebase_while_writing(limits).unwrap();
    // The first try runs before the writer takes its next message.
    assert_eq!(w.space_stats().unwrap().rebases_skipped, 1);
    let start = std::time::Instant::now();
    // Keep the writer taking messages, so it checks the trigger often.
    while start.elapsed() < Duration::from_secs(3) {
        w.space_stats().unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }
    let st = w.space_stats().unwrap();
    assert_eq!(st.rebases, 0, "{st:?}");
    assert!(
        (2..=5).contains(&st.rebases_skipped),
        "{} tries in about 3 s: {st:?}",
        st.rebases_skipped
    );
    assert_eq!(s.dropped_ticks(), 0);
    drop(s);
    w.join().unwrap();
}

/// `Faults::fail_in_next_rebase` counts from the rebase's start. A rebase
/// that stops before the counted call (here at its deadline, after the
/// header write) disarms it, so no commit after the rebase fails.
#[test]
fn a_rebase_fault_past_the_rebases_last_call_fails_nothing_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.dendro");
    let limits = RebaseWhileWriting {
        min_apparent: 1 << 20,
        live_factor: 4,
        min_unpunched: u64::MAX,
        budget: Duration::ZERO,
        retry_after: Duration::from_secs(3600),
        ..RebaseWhileWriting::default()
    };
    let faults = Faults::new();
    let (mut w, mut s) = rolling(&path, &faults, never());
    let id = s.source_id();
    let mut ts = fill_to_trigger(&mut w, &mut s, &limits);
    const N: u64 = 5;
    faults.fail_in_next_rebase(N);
    let before = faults.calls();
    w.set_rebase_while_writing(limits).unwrap();
    for _ in 0..4 {
        ts = round(&mut s, ts);
    }
    let st = w.space_stats().unwrap();
    assert_eq!(st.rebases_skipped, 1, "{st:?}");
    // The rounds after the rebase made calls past the one the fault named.
    assert!(
        faults.calls() > before + 2 * N,
        "{}",
        faults.calls() - before
    );
    assert!(!faults.fired());
    assert_eq!(s.dropped_ticks(), 0);
    drop(s);
    w.join().unwrap();
    assert_window(&held(&path, id), ts);
}

/// §10.6: a writer with no messages still takes the next step of a rebase
/// when its rest ends, rather than at its next heartbeat or checkpoint
/// (5 s and 10 s), so a rebase of many steps finishes on an idle writer in
/// about four times its steps' time.
///
/// Mutation: drop `.min(db.rebase_step_wait()...)` from the writer's
/// `recv_timeout`. Each step after the first then waits up to 5 s, and the
/// rename comes after the 4 s this allows.
#[test]
fn an_idle_writer_takes_the_next_step_when_its_rest_ends() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("idle.dendro");
    let faults = Faults::new();
    let step = 2 * ROUND as u64 * ROW as u64;
    let (mut w, mut s) = rolling(
        &path,
        &faults,
        RebaseWhileWriting {
            step_bytes: step,
            ..never()
        },
    );
    let id = s.source_id();
    // Eight segments of `step / 2` bytes: at least four steps.
    let mut ts = 0;
    for _ in 0..8 {
        for t in ts + 1..=ts + ROUND {
            s.wal(vec![row(t)]).unwrap();
        }
        ts += ROUND;
        s.seal(vec!["s".to_string()]).unwrap();
    }
    let before = Archive::open(&path).unwrap().file_uuid();
    w.set_rebase_while_writing(RebaseWhileWriting {
        min_apparent: 0,
        live_factor: 0,
        min_unpunched: u64::MAX,
        step_bytes: step,
        ..RebaseWhileWriting::default()
    })
    .unwrap();
    // No message from here until the rename.
    let start = std::time::Instant::now();
    while Archive::open(&path).unwrap().file_uuid() == before {
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "the rebase did not finish on an idle writer"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(s);
    w.join().unwrap();
    assert_eq!(held(&path, id), (1..=ts).collect::<Vec<_>>());
}
