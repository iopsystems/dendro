//! A call on a [`Transaction`] that returns `Err` leaves the staged catalog
//! and the staged operations as they were, so a closure that ignores the
//! error stages what the same closure without that call stages.

use std::collections::BTreeMap;

use proptest::prelude::*;

use super::*;

const STREAMS: [&str; 3] = ["a", "b", "c"];

/// One public call on a [`Transaction`], or a crate-internal one that
/// stages more than one operation. A source index of 0 is the archive's
/// source; any other is a source it does not hold.
#[derive(Debug, Clone)]
enum Call {
    Source(u8),
    Rows(u8, Vec<(u8, i64)>),
    Segment(u8, u8, u64, i64, i64),
    DeleteSegment(u8, u8, u64),
    SegmentIndex(u8, u8, u64, bool),
    Heartbeat(u8, Option<i64>, Option<i64>),
    HeartbeatInterval(u8, i64),
    Beat(Vec<u8>),
    Prune(u8, u8, i64),
    Discard(u8, u8),
    Evict(u8, i64, bool),
    Reset(u8, u8, Option<i64>),
    DeleteRange(u8, u8, Option<i64>, Option<i64>),
    StreamBound(u8, u8, i64),
    ClockOffset(u8, i64, i64),
    CallerRows(u8, u8, Vec<i64>),
    Complete(u8, bool),
}

fn call() -> impl Strategy<Value = Call> {
    let src = 0u8..3;
    let stream = 0u8..3;
    let ts = -1i64..12;
    prop_oneof![
        (0u8..3).prop_map(Call::Source),
        (
            src.clone(),
            prop::collection::vec((stream.clone(), ts.clone()), 1..4)
        )
            .prop_map(|(s, rows)| Call::Rows(s, rows)),
        (src.clone(), stream.clone(), 0u64..3, ts.clone(), ts.clone())
            .prop_map(|(s, t, seq, a, b)| Call::Segment(s, t, seq, a, b)),
        (src.clone(), stream.clone(), 0u64..3)
            .prop_map(|(s, t, seq)| Call::DeleteSegment(s, t, seq)),
        (src.clone(), stream.clone(), 0u64..3, any::<bool>())
            .prop_map(|(s, t, seq, i)| Call::SegmentIndex(s, t, seq, i)),
        (
            src.clone(),
            prop::option::of(-2i64..3),
            prop::option::of(-2i64..3)
        )
            .prop_map(|(s, h, i)| Call::Heartbeat(s, h, i)),
        (src.clone(), -2i64..3).prop_map(|(s, i)| Call::HeartbeatInterval(s, i)),
        prop::collection::vec(src.clone(), 0..3).prop_map(Call::Beat),
        (src.clone(), stream.clone(), ts.clone()).prop_map(|(s, t, u)| Call::Prune(s, t, u)),
        (src.clone(), stream.clone()).prop_map(|(s, t)| Call::Discard(s, t)),
        (src.clone(), ts.clone(), any::<bool>()).prop_map(|(s, c, f)| Call::Evict(s, c, f)),
        (src.clone(), stream.clone(), prop::option::of(ts.clone()))
            .prop_map(|(s, t, f)| Call::Reset(s, t, f)),
        (
            src.clone(),
            stream.clone(),
            prop::option::of(ts.clone()),
            prop::option::of(ts.clone())
        )
            .prop_map(|(s, t, a, u)| Call::DeleteRange(s, t, a, u)),
        (src.clone(), stream.clone(), ts.clone()).prop_map(|(s, t, b)| Call::StreamBound(s, t, b)),
        (src.clone(), ts.clone(), -2i64..3).prop_map(|(s, t, o)| Call::ClockOffset(s, t, o)),
        (
            src.clone(),
            stream.clone(),
            prop::collection::vec(ts.clone(), 1..3)
        )
            .prop_map(|(s, t, rows)| Call::CallerRows(s, t, rows)),
        (src, any::<bool>()).prop_map(|(s, c)| Call::Complete(s, c)),
    ]
}

fn meta() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

fn uuid(n: u8) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

fn wal_row(stream: &str, ts: i64) -> WalRow {
    WalRow {
        stream: stream.to_string(),
        ts,
        wall_offset: 0,
        row: vec![ts as u8, 1],
    }
}

fn segment(first_ts: i64, last_ts: i64) -> SegmentMeta {
    SegmentMeta {
        rows: 1,
        first_ts,
        last_ts,
    }
}

/// An archive with source 0: `a` sealed through 3 with live rows 4 and 5,
/// `b` with live row 2, caller rows of `a` at 1 and 2, and clock offsets
/// at 1 and 2.
fn archive() -> (ArchiveMut, i64) {
    let mut db = ArchiveMut::create_in_memory().unwrap();
    let id = db.insert_source_with_uuid(&meta(), Some(&uuid(0))).unwrap();
    db.transaction(|tx| {
        tx.insert_segment(id, "a", 0, &segment(1, 3), b"seg")?;
        tx.insert_wal_rows(id, &[wal_row("a", 4), wal_row("a", 5), wal_row("b", 2)])?;
        let rows = [1, 2].map(|ts| CallerRow {
            ts,
            blob: vec![ts as u8],
        });
        tx.insert_caller_rows(id, "a", &rows)?;
        tx.insert_clock_offset(id, 1, 0)?;
        tx.insert_clock_offset(id, 2, 1)
    })
    .unwrap();
    (db, id)
}

/// Make `call` on `tx`, returning what it returned, as text.
fn make(tx: &Transaction<'_>, id: i64, call: &Call) -> Result<String> {
    let src = |s: u8| if s == 0 { id } else { id + 10 * i64::from(s) };
    let st = |t: u8| STREAMS[usize::from(t)];
    let out = match call {
        Call::Source(n) => format!(
            "{:?}",
            tx.insert_source_with_uuid(&meta(), Some(&uuid(*n)))?
        ),
        Call::Rows(s, rows) => {
            let rows: Vec<WalRow> = rows.iter().map(|&(t, ts)| wal_row(st(t), ts)).collect();
            format!("{:?}", tx.insert_wal_rows(src(*s), &rows)?)
        }
        Call::Segment(s, t, seq, a, b) => format!(
            "{:?}",
            tx.insert_segment(src(*s), st(*t), *seq, &segment(*a, *b), b"seg")?
        ),
        Call::DeleteSegment(s, t, seq) => {
            format!("{:?}", tx.delete_segment(src(*s), st(*t), *seq)?)
        }
        Call::SegmentIndex(s, t, seq, i) => format!(
            "{:?}",
            tx.replace_segment_index(src(*s), st(*t), *seq, i.then_some(&b"ix"[..]))?
        ),
        Call::Heartbeat(s, h, i) => format!("{:?}", tx.set_heartbeat(src(*s), *h, *i)?),
        Call::HeartbeatInterval(s, i) => {
            format!("{:?}", tx.set_heartbeat_interval(src(*s), *i)?)
        }
        Call::Beat(s) => {
            let ids: Vec<i64> = s.iter().map(|&s| src(s)).collect();
            format!("{:?}", tx.beat(&ids)?)
        }
        Call::Prune(s, t, u) => format!("{:?}", tx.prune_wal(src(*s), st(*t), *u)?),
        Call::Discard(s, t) => format!("{:?}", tx.discard_live(src(*s), st(*t))?),
        Call::Evict(s, cutoff, per_stream) => {
            let only_a = |name: &str| name == "a";
            let streams: Option<&dyn Fn(&str) -> bool> = per_stream.then_some(&only_a);
            format!("{:?}", tx.evict(tx.db(), src(*s), *cutoff, streams, None)?)
        }
        Call::Reset(s, t, f) => format!("{:?}", tx.reset_stream(src(*s), st(*t), *f)?),
        Call::DeleteRange(s, t, a, u) => {
            format!("{:?}", tx.delete_wal_range(src(*s), st(*t), *a, *u)?)
        }
        Call::StreamBound(s, t, b) => {
            format!("{:?}", tx.record_stream_bound(src(*s), st(*t), *b)?)
        }
        Call::ClockOffset(s, ts, o) => format!("{:?}", tx.insert_clock_offset(src(*s), *ts, *o)?),
        Call::CallerRows(s, t, rows) => {
            let rows: Vec<CallerRow> = rows
                .iter()
                .map(|&ts| CallerRow {
                    ts,
                    blob: vec![ts as u8],
                })
                .collect();
            format!("{:?}", tx.insert_caller_rows(src(*s), st(*t), &rows)?)
        }
        Call::Complete(s, true) => format!("{:?}", tx.mark_complete(src(*s))?),
        Call::Complete(s, false) => format!("{:?}", tx.mark_incomplete(src(*s))?),
    };
    Ok(out)
}

/// What a transaction has staged.
type Staged = (Catalog, Vec<Op<Vec<u8>>>);

fn staged(tx: &Transaction<'_>) -> Staged {
    (tx.staged().clone(), tx.ops().clone())
}

/// Run `f` in a transaction on `db` and write nothing.
fn discarded<T>(db: &mut ArchiveMut, f: impl FnOnce(&Transaction<'_>) -> T) -> T {
    let mut out = None;
    let r = db.transaction(|tx| {
        out = Some(f(tx));
        Err::<(), _>(Error::Message("discarded".into()))
    });
    assert!(r.is_err());
    out.unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Any sequence of calls, each error ignored: every refused call
    /// stages nothing, and the transaction stages what the calls that
    /// succeeded stage on their own, each returning what it returned.
    #[test]
    fn refused_calls_stage_nothing(calls in prop::collection::vec(call(), 1..12)) {
        let (mut db, id) = archive();
        let (kept, with_refused) = discarded(&mut db, |tx| {
            let mut kept = Vec::new();
            for c in &calls {
                let before = staged(tx);
                match make(tx, id, c) {
                    Ok(out) => kept.push((c.clone(), out)),
                    Err(e) => assert!(staged(tx) == before, "{c:?} was refused ({e}) and staged"),
                }
            }
            (kept, staged(tx))
        });
        let without = discarded(&mut db, |tx| {
            for (c, out) in &kept {
                match make(tx, id, c) {
                    Ok(o) => assert_eq!(&o, out, "{c:?}"),
                    Err(e) => panic!("{c:?} succeeded with the refused calls and fails without: {e}"),
                }
            }
            staged(tx)
        });
        prop_assert!(with_refused == without);
    }
}

/// A call that fails after `push_reset` took rows and operations of the
/// stream out of the staged operations puts them back: the rows of the
/// stream in a `WalRows` that also holds another stream's, a `WalRows` of
/// the stream alone, and an earlier `ResetStream` of it. No public call
/// fails after a reset today, so the failure here is the closure's.
#[test]
fn a_call_that_fails_after_a_reset_puts_back_what_the_reset_took_out() {
    let (mut db, id) = archive();
    discarded(&mut db, |tx| {
        tx.reset_stream(id, "a", Some(5)).unwrap();
        tx.insert_wal_rows(id, &[wal_row("b", 7), wal_row("a", 6), wal_row("b", 8)])
            .unwrap();
        tx.insert_wal_rows(id, &[wal_row("a", 8)]).unwrap();
        tx.insert_clock_offset(id, 3, 0).unwrap();
        let before = staged(tx);
        let r = tx.atomic(|| {
            tx.reset_stream(id, "a", Some(9))?;
            assert!(staged(tx) != before, "the reset changed what is staged");
            Err::<(), _>(Error::Message("refused".into()))
        });
        assert!(r.is_err());
        assert!(staged(tx) == before, "what the reset took out is back");
        // An inner call that fails undoes only its own changes.
        let r = tx.atomic(|| {
            tx.reset_stream(id, "a", Some(9))?;
            let inner = tx.atomic(|| {
                tx.reset_stream(id, "b", Some(9))?;
                Err::<(), _>(Error::Message("refused".into()))
            });
            assert!(inner.is_err());
            tx.reset_stream(id, "a", Some(9))
        });
        assert!(r.is_ok());
        let after = staged(tx);
        assert!(after != before);
        let b = after.0.sources[&u32::try_from(id).unwrap()]
            .streams
            .values()
            .find(|s| s.name == "b");
        assert_eq!(
            b.unwrap().live.keys().copied().collect::<Vec<_>>(),
            [2, 7, 8]
        );
    });
}
