//! FORMAT-v6.md §10.6, the incremental rebase: the dense copy is built in
//! steps of at most `step_bytes` of segments, between which the archive
//! takes other commits, then a final step copies what changed and renames.
//! These tests drive the steps one at a time through
//! `ArchiveMut::rebase_while_writing_step`, with `step_bytes` far below the
//! archive's live bytes, as an archive over the old 256 MiB limit is to the
//! default 64 MiB step.

#![cfg(feature = "test-support")]

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use dendro::archive::{
    Archive, ArchiveMut, Faults, RebaseWhileWriting, SegmentMeta, SourceMeta, WalRow,
};
use dendro::Error;

/// The bytes of each segment.
const SEG: usize = 256 << 10;
/// Segments in the fixture.
const SEGS: u64 = 16;
/// The step: two segments.
const STEP: u64 = 2 * SEG as u64;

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
        row: vec![ts as u8; 1024],
    }
}

fn seg_bytes(seq: u64) -> Vec<u8> {
    vec![(seq * 7) as u8; SEG]
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// Limits under which the trigger always holds, with `STEP` per step and
/// no rest between steps.
fn always() -> RebaseWhileWriting {
    RebaseWhileWriting {
        min_apparent: 0,
        live_factor: 0,
        step_bytes: STEP,
        rest_factor: 0,
        ..RebaseWhileWriting::default()
    }
}

/// Limits under which no rebase starts; one in progress still steps, with
/// no rest between steps.
fn never() -> RebaseWhileWriting {
    RebaseWhileWriting {
        min_apparent: u64::MAX,
        min_unpunched: u64::MAX,
        step_bytes: STEP,
        rest_factor: 0,
        ..RebaseWhileWriting::default()
    }
}

/// What the archive holds: its live ticks and segments.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Model {
    id: i64,
    live: Vec<i64>,
    segments: Vec<u64>,
}

/// One source with `SEGS` sealed segments of `SEG` bytes (ticks 1 to
/// `4 * SEGS`, four per segment) and two live ticks after them.
fn fixture(db: &mut ArchiveMut) -> Model {
    let id = db.insert_source(&meta()).unwrap();
    for seq in 1..=SEGS {
        let last = (seq * 4) as i64;
        for ts in last - 3..=last {
            db.insert_wal_rows(id, &[row(ts)]).unwrap();
        }
        db.insert_segment(
            id,
            "s",
            seq,
            &SegmentMeta {
                rows: 4,
                first_ts: last - 3,
                last_ts: last,
            },
            &seg_bytes(seq),
        )
        .unwrap();
    }
    let next = (SEGS * 4) as i64;
    db.insert_wal_rows(id, &[row(next + 1)]).unwrap();
    db.insert_wal_rows(id, &[row(next + 2)]).unwrap();
    Model {
        id,
        live: vec![next + 1, next + 2],
        segments: (1..=SEGS).collect(),
    }
}

/// Check the archive at `path`, opened fresh, holds `m`.
fn check(path: &Path, m: &Model) {
    let r = Archive::open(path).unwrap();
    let live: Vec<i64> = r
        .live_wal(m.id, "s")
        .unwrap()
        .iter()
        .map(|w| w.ts)
        .collect();
    assert_eq!(live, m.live, "live ticks");
    let segs: Vec<u64> = r
        .read_segment_meta(m.id, "s")
        .unwrap()
        .iter()
        .map(|(seq, _)| *seq)
        .collect();
    assert_eq!(segs, m.segments, "segments");
    for &seq in &m.segments {
        assert_eq!(
            r.read_segment_bytes(m.id, "s", seq).unwrap().unwrap(),
            seg_bytes(seq)
        );
    }
    assert!(r.verify(dendro::archive::Depth::Full).unwrap().is_sound());
}

/// Run one step and expect it to have run without error.
fn step(db: &mut ArchiveMut, limits: RebaseWhileWriting) {
    match db.rebase_while_writing_step(limits) {
        Some(Ok(())) => {}
        Some(Err(e)) => panic!("a step failed: {e}"),
        None => panic!("no step ran"),
    }
}

/// §10.6: an archive many steps large is rebased in steps that each copy
/// at most `step_bytes` (one segment over at most), while the archive
/// takes ticks, seals and evictions between them. The final step copies
/// what changed, segments evicted after they were copied are not in the
/// new file, and the new file is dense.
///
/// Mutation: copying every segment in the first step (the limit ignored in
/// `Incremental::step_in`) fails the per-step bound; not dropping copied
/// segments that retention evicted fails the final step's content check,
/// so the rebase is skipped and the file is not replaced.
#[test]
fn an_archive_is_rebased_in_bounded_steps_while_it_takes_commits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let mut m = fixture(&mut db);
    let old = db.file_uuid();
    let live = db.space_stats().unwrap().live_bytes;
    assert!(live > 6 * STEP, "{live}");
    let mut copy = 0;
    let mut steps = 0;
    let mut ts = *m.live.last().unwrap();
    let mut next_seq = SEGS + 1;
    let mut limits = always();
    loop {
        step(&mut db, limits);
        limits = never();
        let st = db.space_stats().unwrap();
        let Some(now) = st.rebase_copy_bytes else {
            break;
        };
        steps += 1;
        assert!(
            now - copy <= STEP + SEG as u64 + (64 << 10),
            "step {steps} wrote {} bytes, over the step",
            now - copy
        );
        copy = now;
        // Commits between steps: ticks, a seal of the oldest live ticks
        // every other step, and the eviction of the oldest segment, which
        // the first steps have already copied.
        for _ in 0..2 {
            ts += 1;
            db.insert_wal_rows(m.id, &[row(ts)]).unwrap();
            m.live.push(ts);
        }
        if steps % 2 == 0 {
            let first = m.live[0];
            let last = m.live[m.live.len() - 2];
            db.insert_segment(
                m.id,
                "s",
                next_seq,
                &SegmentMeta {
                    rows: (last - first + 1) as u64,
                    first_ts: first,
                    last_ts: last,
                },
                &seg_bytes(next_seq),
            )
            .unwrap();
            m.live.retain(|&t| t > last);
            m.segments.push(next_seq);
            next_seq += 1;
        }
        let oldest = m.segments.remove(0);
        db.evict_before(m.id, (oldest * 4) as i64 + 1).unwrap();
        assert!(steps < 100, "the rebase does not finish");
    }
    assert!(steps >= 4, "{steps} steps");
    let st = db.space_stats().unwrap();
    assert_eq!(st.rebases, 1, "{st:?}");
    assert_eq!(st.rebases_skipped, 0, "{st:?}");
    assert_ne!(db.file_uuid(), old);
    assert_eq!(names(dir.path()), vec!["a.dendro".to_string()]);
    // Dense, up to the segments evicted after they were copied, which are
    // punched holes in the new file.
    let evicted_during = steps as u64 * SEG as u64;
    assert!(
        st.apparent_bytes <= st.live_bytes + evicted_during + (256 << 10),
        "{st:?}"
    );
    drop(db);
    check(&path, &m);
}

/// §10.6 at close: a close with an incremental rebase in progress finishes
/// it when the segment bytes it has left to copy are within the close's
/// limit, whatever the live bytes; with more left, or with no rebase in
/// progress and live bytes over the limit, the close does not rebase and
/// leaves no temporary file.
///
/// Here the limit is 1 MiB, live bytes are over 2 MiB (eight segments of
/// 256 KiB and two live ticks), and each step copies two segments.
///
/// Mutations: applying the live-bytes limit to a rebase in progress (the
/// `(Ok(n), None)` arm in `close_with_rebase` matching any backlog) leaves
/// the old file after two steps; not applying the limit to the bytes left
/// (the `(Ok(_), Some(left))` arm removed) rebases after one step.
#[test]
fn a_close_finishes_an_incremental_rebase_over_the_close_limit() {
    let dir = tempfile::tempdir().unwrap();
    let limit = 1 << 20;
    for (steps, rebased) in [(0, false), (1, false), (2, true)] {
        let path = dir.path().join(format!("c-{steps}.dendro"));
        let mut db = ArchiveMut::create(&path).unwrap();
        let m = fixture(&mut db);
        db.evict_before(m.id, 4 * 8 + 1).unwrap();
        db.reclaim().unwrap();
        db.mark_complete(m.id).unwrap();
        let mut m = m;
        m.segments.retain(|&s| s > 8);
        let old = db.file_uuid();
        assert!(db.space_stats().unwrap().live_bytes > 2 * limit);
        db.set_rebase_at_close_limits(std::time::Duration::from_secs(5), limit);
        for i in 0..steps {
            step(&mut db, if i == 0 { always() } else { never() });
            assert!(db.space_stats().unwrap().rebase_copy_bytes.is_some());
        }
        let before = std::fs::metadata(&path).unwrap().len();
        drop(db);
        let uuid = Archive::open(&path).unwrap().file_uuid();
        if rebased {
            assert_ne!(
                uuid, old,
                "after {steps} steps the close finished the rebase"
            );
            let after = std::fs::metadata(&path).unwrap().len();
            assert!(after * 3 < before * 2, "{before} -> {after}");
        } else {
            assert_eq!(uuid, old, "after {steps} steps the close does not rebase");
        }
        check(&path, &m);
    }
    assert_eq!(
        names(dir.path()),
        vec![
            "c-0.dendro".to_string(),
            "c-1.dendro".to_string(),
            "c-2.dendro".to_string()
        ]
    );
}

/// `step_bytes` of 0 still copies one segment a step, and the rebase
/// finishes.
///
/// Mutation: dropping `p.copied > 0 &&` in `Incremental::step_in` copies
/// nothing and the rebase never finishes.
#[test]
fn a_step_of_zero_bytes_still_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("z.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let m = fixture(&mut db);
    let zero = |l: RebaseWhileWriting| RebaseWhileWriting { step_bytes: 0, ..l };
    step(&mut db, zero(always()));
    let mut steps = 1;
    while db.space_stats().unwrap().rebase_copy_bytes.is_some() {
        step(&mut db, zero(never()));
        steps += 1;
        assert!(steps <= SEGS + 2, "the rebase does not finish");
    }
    assert_eq!(db.space_stats().unwrap().rebases, 1);
    drop(db);
    check(&path, &m);
}

/// §10.6: what changes in place between steps reaches the new file: a
/// replaced segment index, metadata, labels, origin, heartbeat interval,
/// heartbeat, completeness, clock observations, bounds, caller rows,
/// documents, a second source, and a stream reset by discarding its live
/// rows. The final step's content check refuses the rename if any differs.
///
/// Mutation: not restating a replaced segment index (the `SegmentIndex`
/// loop in `Incremental::finish` removed), or the per-source restatement
/// (`restate_source` returning no ops), makes the check fail and the
/// rebase skipped.
#[test]
fn state_changed_between_steps_reaches_the_rebased_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let m = fixture(&mut db);
    let old = db.file_uuid();
    db.replace_segment_index(m.id, "s", 1, Some(b"first"))
        .unwrap();
    step(&mut db, always());
    step(&mut db, never());
    db.replace_segment_index(m.id, "s", 1, Some(b"second"))
        .unwrap();
    db.replace_segment_index(m.id, "s", 2, Some(b"new"))
        .unwrap();
    db.patch_source_metadata(m.id, &BTreeMap::from([("k".to_string(), "v".to_string())]))
        .unwrap();
    db.transaction(|tx| {
        tx.set_origin(m.id, "origin")?;
        tx.set_heartbeat_interval(m.id, 1_000_000_000)?;
        tx.beat(&[m.id])?;
        tx.insert_clock_offset(m.id, 10, 5)?;
        tx.record_stream_bound(m.id, "s", 100)?;
        Ok(())
    })
    .unwrap();
    db.insert_caller_rows(
        m.id,
        "events",
        &[dendro::archive::CallerRow {
            ts: 3,
            blob: b"e".to_vec(),
        }],
    )
    .unwrap();
    db.put_document("notes", "n", "text", "\"hello\"").unwrap();
    let second = db
        .insert_source(&SourceMeta {
            labels: BTreeMap::from([("source".to_string(), "b".to_string())]),
            ..meta()
        })
        .unwrap();
    db.insert_wal_rows(second, &[row(1)]).unwrap();
    step(&mut db, never());
    db.discard_live_rows(m.id, &|s| s == "s").unwrap();
    db.insert_wal_rows(m.id, &[row(1000)]).unwrap();
    db.mark_complete(second).unwrap();
    while db.space_stats().unwrap().rebase_copy_bytes.is_some() {
        step(&mut db, never());
    }
    let st = db.space_stats().unwrap();
    assert_eq!(st.rebases_skipped, 0, "{st:?}");
    assert_ne!(db.file_uuid(), old);
    drop(db);
    let r = Archive::open(&path).unwrap();
    let idx: BTreeMap<u64, Option<Vec<u8>>> = r
        .read_segment_indexes(m.id, "s")
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(idx[&1].as_deref(), Some(&b"second"[..]));
    assert_eq!(idx[&2].as_deref(), Some(&b"new"[..]));
    assert_eq!(r.source_metadata(m.id).unwrap()["k"], "v");
    let live: Vec<i64> = r
        .live_wal(m.id, "s")
        .unwrap()
        .iter()
        .map(|w| w.ts)
        .collect();
    assert_eq!(live, vec![1000]);
    let rows = r.read_caller_rows(m.id, "events", 0, 10).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(r.document("notes", "n").unwrap().unwrap().body, "\"hello\"");
    assert!(r.verify(dendro::archive::Depth::Full).unwrap().is_sound());
}

/// Gate 1 row L4 for the incremental rebase: a crash at every write, sync,
/// rename and directory sync of every step and of the final step, with
/// ticks and an eviction committed between the steps, leaves `<path>` a
/// valid archive holding every acknowledged tick: the old file until the
/// rename, the new one after. The next writer removes a stale
/// `<path>.dendro-rebase`. The crash is the fault hook's: every call from
/// it on fails, as after a kill (`tests/space.rs` does the same for the
/// rebase in one call).
///
/// Mutation: `remove_stale_rebase` returning at once leaves the killed
/// rebase's `<path>.dendro-rebase` beside the archive after the next
/// writer's open.
#[test]
fn an_incremental_rebase_crashed_at_every_call_leaves_a_valid_archive() {
    let dir = tempfile::tempdir().unwrap();
    let template = dir.path().join("template.dendro");
    let base = {
        let mut db = ArchiveMut::create(&template).unwrap();
        let m = fixture(&mut db);
        std::mem::forget(db);
        m
    };
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("r.dendro");
    let only = vec!["r.dendro".to_string()];
    let mut finished = false;
    let mut renamed_at = None;
    let mut in_steps = 0;
    for k in 1..400u64 {
        let _ = std::fs::remove_file(&path);
        std::fs::copy(&template, &path).unwrap();
        let faults = Faults::new();
        let mut db = ArchiveMut::open_with_faults(&path, &faults).unwrap();
        let old = db.file_uuid();
        let mut m = base.clone();
        let mut ts = *m.live.last().unwrap();
        faults.crash_in(k, None);
        let mut limits = always();
        let mut rounds = 0;
        let mut stepped = false;
        // A commit whose call crashed after its write may be in the file
        // although it was not acknowledged.
        let mut unacked_tick = None;
        let mut unacked_evict = false;
        loop {
            let r = db.rebase_while_writing_step(limits);
            limits = never();
            if !faults.fired()
                && db
                    .space_stats()
                    .is_ok_and(|s| s.rebase_copy_bytes.is_some())
            {
                stepped = true;
            }
            if db.file_uuid() != old || matches!(r, Some(Err(_)) | None) {
                break;
            }
            ts += 1;
            if db.insert_wal_rows(m.id, &[row(ts)]).is_ok() {
                m.live.push(ts);
            } else if unacked_tick.is_none() {
                unacked_tick = Some(ts);
            }
            if rounds == 2 {
                if db.evict_before(m.id, 4 + 1).is_ok() {
                    m.segments.retain(|&s| s > 1);
                } else {
                    unacked_evict = true;
                }
            }
            rounds += 1;
            assert!(rounds < 100);
        }
        let fired = faults.fired();
        drop(db);
        // What the file holds, with the unacknowledged commit if it landed.
        let m = {
            let r = Archive::open(&path).unwrap();
            let mut m = m;
            let live: Vec<i64> = r
                .live_wal(m.id, "s")
                .unwrap()
                .iter()
                .map(|w| w.ts)
                .collect();
            if let Some(t) = unacked_tick {
                if live.contains(&t) {
                    m.live.push(t);
                }
            }
            if unacked_evict && r.read_segment_bytes(m.id, "s", 1).unwrap().is_none() {
                m.segments.retain(|&s| s > 1);
            }
            m
        };
        check(&path, &m);
        if !fired {
            finished = true;
            assert_ne!(Archive::open(&path).unwrap().file_uuid(), old);
            break;
        }
        if stepped {
            in_steps += 1;
        }
        let replaced = Archive::open(&path).unwrap().file_uuid() != old;
        if replaced && renamed_at.is_none() {
            renamed_at = Some(k);
        }
        let next = ArchiveMut::open(&path).unwrap();
        assert_eq!(names(work.path()), only, "open after k={k}");
        drop(next);
        assert_eq!(names(work.path()), only, "close after k={k}");
        check(&path, &m);
    }
    assert!(finished, "the rebase never ran to the end");
    assert!(renamed_at.is_some(), "no crash point fell after the rename");
    assert!(
        in_steps >= 8,
        "only {in_steps} crash points fell between steps"
    );
}

/// §12.1, §12.3 for the incremental rebase: a reader holding a view inside
/// `read_snapshot` across the steps, an eviction with its punch, and the
/// final step gets its view's bytes or `Evicted` for every segment, never
/// other bytes. Outside the snapshot it follows the rename.
///
/// Mutation: not dropping copied segments that retention evicted makes the
/// final step's content check fail, so the rebase is skipped and the
/// reader has no new file to follow.
#[test]
fn a_reader_holding_a_view_across_an_incremental_rebase_gets_its_answer_or_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let mut m = fixture(&mut db);
    let reader = Archive::open(&path).unwrap();
    let mut evicted = 0;
    reader
        .read_snapshot(|r| {
            assert_eq!(r.read_segment_meta(m.id, "s")?.len(), SEGS as usize);
            step(&mut db, always());
            step(&mut db, never());
            db.evict_before(m.id, 4 * 4 + 1).unwrap();
            db.reclaim().unwrap();
            for seq in 1..=SEGS {
                if answer_or_evicted(r.read_segment_bytes(m.id, "s", seq), &seg_bytes(seq)) {
                    evicted += 1;
                }
            }
            while db.space_stats().unwrap().rebase_copy_bytes.is_some() {
                step(&mut db, never());
            }
            for seq in 1..=SEGS {
                answer_or_evicted(r.read_segment_bytes(m.id, "s", seq), &seg_bytes(seq));
            }
            assert_eq!(r.read_segment_meta(m.id, "s")?.len(), SEGS as usize);
            Ok(())
        })
        .unwrap();
    assert!(
        evicted >= 3,
        "the punched segments read as Evicted: {evicted}"
    );
    m.segments.retain(|&s| s > 4);
    let segs: Vec<u64> = reader
        .read_segment_meta(m.id, "s")
        .unwrap()
        .iter()
        .map(|(s, _)| *s)
        .collect();
    assert_eq!(segs, m.segments);
    assert_eq!(reader.file_uuid(), db.file_uuid());
    assert_eq!(db.space_stats().unwrap().rebases, 1);
    drop(db);
    check(&path, &m);
}

fn answer_or_evicted(got: dendro::Result<Option<Vec<u8>>>, want: &[u8]) -> bool {
    match got {
        Ok(Some(b)) => {
            assert_eq!(b, want, "a read returned bytes that are not its view's");
            false
        }
        Ok(None) => panic!("the view holds the segment"),
        Err(Error::Evicted { .. }) => true,
        Err(e) => panic!("a read across a rebase must be its view's answer or Evicted: {e}"),
    }
}

/// §10.6, the cap on the writer's time spent on steps: after a step or
/// final step whose pause took t, no step runs for `rest_factor` × t. At
/// the default 3, a rebase driven by a caller that asks for a step as
/// often as it can spends at most about a quarter of the elapsed time in
/// steps, and still finishes.
///
/// Mutation: `rest` always `Duration::ZERO` in
/// `rebase_while_writing_if_due`. The call right after a step then runs
/// another, and the share is close to 1.
#[test]
fn steps_take_at_most_about_a_quarter_of_the_writer_s_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("q.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let m = fixture(&mut db);
    let limits = RebaseWhileWriting {
        rest_factor: 3,
        ..always()
    };
    assert_eq!(
        limits.rest_factor,
        RebaseWhileWriting::default().rest_factor
    );
    let before = db.file_uuid();
    let start = Instant::now();
    let mut busy = Duration::ZERO;
    let mut steps = 0;
    // Up to the start of the first step after the rename (the trigger
    // holds again), so the final step's rest is counted too.
    let total = loop {
        assert!(start.elapsed() < Duration::from_secs(60), "never finished");
        let call = Instant::now();
        let renamed = db.file_uuid() != before;
        match db.rebase_while_writing_step(limits) {
            Some(Ok(())) if renamed => break call - start,
            Some(Ok(())) => {
                busy += call.elapsed();
                steps += 1;
                assert!(
                    db.rebase_while_writing_step(limits).is_none(),
                    "step {steps}: the next step ran without a rest"
                );
            }
            Some(Err(e)) => panic!("a step failed: {e}"),
            None => std::thread::sleep(Duration::from_micros(200)),
        }
    };
    let share = busy.as_secs_f64() / total.as_secs_f64();
    assert!(steps > 4, "{steps} steps");
    assert!(
        share <= 0.3,
        "{steps} steps took {busy:?} of {total:?}: {share:.2}"
    );
    drop(db);
    check(&path, &m);
}

/// §10.6: a step that leaves its rebase more to copy than the smallest
/// backlog so far does not rest, so a recording that seals segments faster
/// than rested steps copy them still gets its rebase finished.
///
/// Mutation: `rests` true for every step in `rebase_while_writing_if_due`.
/// The call right after the step that did not lower the backlog then
/// returns `None`.
#[test]
fn a_step_that_does_not_lower_the_backlog_does_not_rest() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("b.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let m = fixture(&mut db);
    let limits = RebaseWhileWriting {
        rest_factor: 100,
        ..always()
    };
    step(&mut db, limits);
    assert!(
        db.rebase_while_writing_step(limits).is_none(),
        "a step that lowered the backlog rests"
    );
    // Four steps' worth of new segments, on another stream, while it rests.
    for seq in 1..=8u64 {
        let ts = 1_000 + seq as i64;
        db.insert_wal_rows(
            m.id,
            &[WalRow {
                stream: "t".to_string(),
                ..row(ts)
            }],
        )
        .unwrap();
        db.insert_segment(
            m.id,
            "t",
            seq,
            &SegmentMeta {
                rows: 1,
                first_ts: ts,
                last_ts: ts,
            },
            &seg_bytes(seq),
        )
        .unwrap();
    }
    let start = Instant::now();
    loop {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the rest never ended"
        );
        match db.rebase_while_writing_step(limits) {
            Some(Ok(())) => break,
            Some(Err(e)) => panic!("a step failed: {e}"),
            None => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    // That step left more than the first one did.
    assert!(
        matches!(db.rebase_while_writing_step(limits), Some(Ok(()))),
        "a step that did not lower the backlog rested"
    );
    while db.space_stats().unwrap().rebase_copy_bytes.is_some() {
        step(&mut db, always());
    }
    let r = Archive::open(&path).unwrap();
    assert_eq!(r.read_segment_meta(m.id, "t").unwrap().len(), 8);
    drop(r);
    drop(db);
    check(&path, &m);
}
