//! Tests of the log layer as a whole: a writer's file read back by open.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use proptest::prelude::*;

use super::catalog::Catalog;
use super::fault::{Fault, FaultPoint, Faults};
use super::log::{self, open, scan_from_start};
use super::ops::{AddSource, CarryRowOp, Op, PutDocument, SegmentOp, WalRowOp};
use super::record::{
    encode, encode_superseded, read_framed, Framed, Kind, HEADER_OFFSET, HEAD_LEN, TAIL_LEN,
};
use super::sys::Durability;
use super::writer::LogWriter;
use crate::error::Error;

type Ops = Vec<Op<Vec<u8>>>;

/// A fault hook under which the writer keeps no zeros ahead of the log
/// (§10.1), for tests that build a file by appending bytes at its end or
/// cut it at a record: the file then ends where the log does.
fn ends_at_log() -> Faults {
    let f = Faults::none();
    f.set_no_extend(true);
    f
}

fn archive_path(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("a.dendro")
}

fn add_source(id: u32) -> Op<Vec<u8>> {
    Op::AddSource(AddSource {
        source_id: id,
        uuid: format!("source-{id}"),
        origin: None,
        labels: BTreeMap::from([("host".into(), "h".into())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 1,
        complete: false,
        heartbeat: Some(0),
        heartbeat_interval_ns: Some(5_000_000_000),
    })
}

fn rows(source_id: u32, stream_id: u32, ts: &[i64]) -> Op<Vec<u8>> {
    Op::WalRows {
        source_id,
        rows: ts
            .iter()
            .map(|&ts| WalRowOp {
                stream_id,
                ts,
                wall_offset: 7,
                row: ts.to_le_bytes().to_vec(),
            })
            .collect(),
    }
}

/// The bytes of the log of the file at `path`, which a writer has closed:
/// the file cut at the end of its log, after checking that every byte past
/// it is zero. A writing handle keeps the file's length at close and
/// leaves zeros after `Closed` (FORMAT-v6.md §4.4, §10.1).
fn closed_log(path: &Path) -> Vec<u8> {
    let mut bytes = std::fs::read(path).unwrap();
    let end = log::open_path(path).unwrap().end;
    assert!(
        bytes[end as usize..].iter().all(|&b| b == 0),
        "a byte after the log's end at {end} is not zero"
    );
    bytes.truncate(end as usize);
    bytes
}

/// Every record of the log from the header on, read forward. Only for files
/// nothing has punched.
fn records(bytes: &[u8]) -> Vec<Framed> {
    let len = bytes.len() as u64;
    let mut out = Vec::new();
    let mut at = HEADER_OFFSET;
    while let Some(f) = read_framed(bytes, at, len).unwrap() {
        at = f.end();
        out.push(f);
    }
    out
}

/// A writer with one source, one stream and three commits of rows, and the
/// catalog after each commit.
fn three_ticks(path: &Path) -> (Vec<Catalog>, Vec<u8>) {
    let mut w = LogWriter::create(path, ends_at_log()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
    ])
    .unwrap();
    let mut catalogs = vec![w.catalog().clone()];
    for ts in [10, 20, 30] {
        w.commit(&[rows(1, 1, &[ts, ts + 1])]).unwrap();
        catalogs.push(w.catalog().clone());
    }
    drop(w);
    (catalogs, std::fs::read(path).unwrap())
}

// §2.4: a final record cut anywhere is a torn write, and the log ends at
// the record before it.
#[test]
fn a_torn_final_record_reads_as_the_end_of_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let (catalogs, bytes) = three_ticks(&path);
    let last = records(&bytes).pop().unwrap();
    assert_eq!(last.end(), bytes.len() as u64);
    let before = &catalogs[catalogs.len() - 2];
    let cuts = [
        last.offset + 1,
        last.offset + HEAD_LEN,
        last.offset + last.layout.body_start + 3,
        last.end() - TAIL_LEN,
        last.end() - 1,
    ];
    for cut in cuts {
        let torn = &bytes[..cut as usize];
        let opened = open(torn, "torn").unwrap();
        assert_eq!(&opened.catalog, before, "cut at {cut}");
        assert_eq!(opened.end, last.offset, "cut at {cut}");
    }
    assert_eq!(
        &open(&bytes[..], "whole").unwrap().catalog,
        catalogs.last().unwrap()
    );
}

// §2.4: the final record can be torn inside its body with its tail intact.
// Its blobs are checked before its meta is used, and a failure ends the log.
#[test]
fn a_final_record_torn_inside_its_body_reads_as_the_end_of_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let (catalogs, mut bytes) = three_ticks(&path);
    let last = records(&bytes).pop().unwrap();
    bytes[(last.body_start() + 2) as usize] ^= 0xff;
    let opened = open(&bytes[..], "torn body").unwrap();
    assert_eq!(&opened.catalog, &catalogs[catalogs.len() - 2]);
    assert_eq!(opened.end, last.offset);
}

// A writer opening a torn file truncates the torn tail before it appends
// (§2.4, §8.1), and its next commit follows the last valid record.
#[test]
fn a_writer_truncates_a_torn_tail_and_appends_after_the_last_valid_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let (catalogs, bytes) = three_ticks(&path);
    let last = records(&bytes).pop().unwrap();
    let cut = last.offset + last.layout.record_len / 2;
    std::fs::write(&path, &bytes[..cut as usize]).unwrap();
    let mut w = LogWriter::open(&path, Faults::none()).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), last.offset);
    assert_eq!(w.catalog(), &catalogs[catalogs.len() - 2]);
    w.commit(&[rows(1, 1, &[40])]).unwrap();
    drop(w);
    let opened = log::open_path(&path).unwrap();
    let live: Vec<i64> = opened.catalog.sources[&1].streams[&1]
        .live
        .keys()
        .copied()
        .collect();
    assert_eq!(live, vec![10, 11, 20, 21, 40]);
}

/// One record of every kind: the header, the create index, a commit with
/// blobs, the close index, `Closed`, and a `Superseded` appended by hand
/// (§10.6's rebase writes it; it is not implemented).
fn one_of_each_kind(path: &Path) -> Vec<u8> {
    let mut w = LogWriter::create(path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
        rows(1, 1, &[1, 2]),
    ])
    .unwrap();
    w.close().unwrap();
    let mut bytes = closed_log(path);
    let recs = records(&bytes);
    let last = recs.last().unwrap();
    let index_at = recs[recs.len() - 2].offset;
    bytes.extend(encode(
        Kind::Superseded as u8,
        last.head.number + 1,
        index_at,
        &encode_superseded(&[9; 16]),
        &[],
    ));
    bytes
}

// §2.2: `meta_crc` covers the head and the meta, the tail repeats it, and
// `sync`, `end_sync` and `record_len` frame the record. Flipping any byte of
// those in a record of any kind makes the record invalid. A blob's bytes are
// covered by the blob's own CRC. The zero padding is covered by nothing and
// read by nothing, so it is not flipped here.
#[test]
fn a_flipped_byte_in_any_record_kind_fails_its_checksum() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = one_of_each_kind(&archive_path(&dir));
    let recs = records(&bytes);
    let kinds: Vec<u8> = recs.iter().map(|f| f.head.kind).collect();
    assert_eq!(
        kinds,
        vec![
            Kind::Header as u8,
            Kind::Index as u8,
            Kind::Commit as u8,
            Kind::Index as u8,
            Kind::Closed as u8,
            Kind::Superseded as u8
        ]
    );
    let len = bytes.len() as u64;
    for f in &recs {
        let checked = (f.offset..f.offset + f.layout.meta_crc_at + 4)
            .chain(f.offset + f.layout.tail_at..f.end());
        for at in checked {
            let mut damaged = bytes.clone();
            damaged[at as usize] ^= 0x01;
            assert_eq!(
                read_framed(&damaged[..], f.offset, len).unwrap(),
                None,
                "kind {} byte {} of the record",
                f.head.kind,
                at - f.offset
            );
        }
    }
    let commit = &recs[2];
    let (log::Decoded::Commit(c), _) = log::decode(commit).unwrap() else {
        panic!("record 2 is the commit");
    };
    let mut blobs = Vec::new();
    for op in &c.ops {
        super::ops::visit_blobs(op, |b| blobs.push(b));
    }
    assert_eq!(blobs.len(), 2);
    for b in blobs {
        for i in 0..u64::from(b.len) {
            let mut damaged = bytes.clone();
            let at = (commit.body_start() + b.offset + i) as usize;
            damaged[at] ^= 0x01;
            let s = &damaged[at - i as usize..at - i as usize + b.len as usize];
            assert_ne!(crc32c::crc32c(s), b.crc, "blob byte {i}");
        }
    }
}

// §8.1: one writing handle per archive. A second writer is refused with
// `InUse` and writes nothing; a reader opens beside the writer; the lock
// goes with the handle.
#[test]
fn a_second_writer_is_refused_by_the_lock_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut first = LogWriter::create(&path, Faults::none()).unwrap();
    first.commit(&[add_source(1)]).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
    let err = LogWriter::open(&path, Faults::none()).unwrap_err();
    assert!(matches!(err, Error::InUse { .. }), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime);
    assert_eq!(&log::open_path(&path).unwrap().catalog, first.catalog());
    drop(first);
    let second = LogWriter::open(&path, Faults::none()).unwrap();
    assert_eq!(second.catalog().sources.len(), 1);
}

/// The names in `dir`, sorted.
fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

// §9: create interrupted at every write, sync and rename, and at the
// directory sync, by an I/O error or by a crash (with and without a short
// write), leaves the name holding a valid archive or nothing; after it,
// `create` of the name succeeds, or reports the archive that is there.
#[test]
fn create_interrupted_at_every_step_leaves_a_valid_archive_or_nothing() {
    let modes: [fn(u64) -> Fault; 3] = [
        |at| Fault::Fail { at },
        |at| Fault::Crash { at, short: None },
        |at| Fault::Crash {
            at,
            short: Some(13),
        },
    ];
    for mode in modes {
        let mut at = 1;
        loop {
            let dir = tempfile::tempdir().unwrap();
            let path = archive_path(&dir);
            let faults = Faults::new(mode(at));
            let result = LogWriter::create(&path, faults.clone());
            if !faults.fired() {
                let w = result.unwrap();
                assert_eq!(
                    faults.calls(),
                    vec![
                        FaultPoint::Write,
                        FaultPoint::Write,
                        FaultPoint::Sync,
                        FaultPoint::Rename,
                        FaultPoint::SyncDir
                    ]
                );
                assert_eq!(at, 6, "every step was interrupted once");
                drop(w);
                break;
            }
            let fault = mode(at);
            assert!(result.is_err(), "{fault:?} returned Ok");
            drop(result);
            if path.exists() {
                let opened = log::open_path(&path)
                    .unwrap_or_else(|e| panic!("{fault:?} left an unreadable archive: {e}"));
                assert!(opened.catalog.sources.is_empty());
                let err = LogWriter::create(&path, Faults::none()).unwrap_err();
                assert!(matches!(err, Error::AlreadyExists(_)), "{err}");
                LogWriter::open(&path, Faults::none()).unwrap();
            } else {
                if matches!(fault, Fault::Fail { .. }) {
                    assert!(
                        listing(dir.path()).is_empty(),
                        "{fault:?} left {:?}",
                        listing(dir.path())
                    );
                }
                LogWriter::create(&path, Faults::none())
                    .unwrap_or_else(|e| panic!("create after {fault:?}: {e}"));
            }
            at += 1;
        }
    }
}

// A failed append leaves the log as it was: the catalog is unchanged, the
// bytes written are truncated before the next append, and open reads every
// commit that succeeded.
#[test]
fn a_failed_append_is_not_in_the_log_and_the_next_one_is() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    LogWriter::create(&path, Faults::none()).unwrap();
    // Open: two counted calls, its rewrite of the last record and its
    // sync. The first commit's write, then its sync.
    for fault in [Fault::Fail { at: 3 }, Fault::Fail { at: 4 }] {
        let mut w = LogWriter::open(&path, Faults::new(fault)).unwrap();
        let before = w.catalog().clone();
        let next = before.next_source_id;
        assert!(w.commit(&[add_source(next)]).is_err(), "{fault:?}");
        assert_eq!(w.catalog(), &before);
        w.commit(&[add_source(next)]).unwrap();
        let after = w.catalog().clone();
        drop(w);
        assert_eq!(log::open_path(&path).unwrap().catalog, after, "{fault:?}");
    }
}

/// An abstract step of the property test, interpreted against the writer's
/// catalog so every commit it builds is valid.
#[derive(Debug, Clone)]
struct Step {
    action: u8,
    a: u64,
    b: u64,
    payload: Vec<u8>,
}

/// Actions by weight: rows, seals and indexes most often, so that most
/// cases end with live rows in records before the newest index.
const ACTIONS: &[(u8, u32)] = &[
    (0, 1),
    (1, 2),
    (2, 10),
    (4, 4),
    (5, 2),
    (6, 6),
    (7, 2),
    (8, 2),
    (9, 1),
    (10, 1),
    (11, 1),
    (12, 1),
    (13, 1),
    (14, 1),
    (15, 1),
    (16, 1),
    (17, 4),
];

fn step() -> impl Strategy<Value = Step> {
    let actions = ACTIONS
        .iter()
        .map(|&(a, w)| (w, Just(a).boxed()))
        .collect::<Vec<_>>();
    (
        proptest::strategy::Union::new_weighted(actions),
        any::<u64>(),
        any::<u64>(),
        proptest::collection::vec(any::<u8>(), 0..6),
    )
        .prop_map(|(action, a, b, payload)| Step {
            action,
            a,
            b,
            payload,
        })
}

fn pick<T: Copy>(items: &[T], n: u64) -> Option<T> {
    (!items.is_empty()).then(|| items[(n % items.len() as u64) as usize])
}

/// The ops one step builds, or `None` for a step with nothing to act on, or
/// `Some(vec![])` for "write an index".
fn build(c: &Catalog, s: &Step) -> Option<Ops> {
    let sources: Vec<u32> = c.sources.keys().copied().collect();
    let streams: Vec<(u32, u32)> = c
        .sources
        .iter()
        .flat_map(|(&id, src)| src.streams.keys().map(move |&sid| (id, sid)))
        .collect();
    let stream = |sid: u32, st: u32| &c.sources[&sid].streams[&st];
    // Above the floor, every live row and every segment.
    let next_ts = |sid: u32, st: u32| {
        let s = stream(sid, st);
        let top = [
            s.wal_floor,
            s.live.keys().next_back().copied(),
            s.segments.values().map(|g| g.last_ts).max(),
        ]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(0);
        top + 1
    };
    let p = s.payload.clone();
    Some(match s.action {
        0 => vec![add_source(c.next_source_id)],
        1 => {
            let sid = pick(&sources, s.a)?;
            let next = c.sources[&sid].next_stream_id()?;
            vec![Op::DefineStream {
                source_id: sid,
                stream_id: next,
                name: format!("stream-{next}"),
            }]
        }
        2 | 3 => {
            let (sid, st) = pick(&streams, s.a)?;
            let first = next_ts(sid, st) + (s.b % 3) as i64;
            let n = 1 + (s.b / 3 % 3) as i64;
            let ts: Vec<i64> = (0..n).map(|i| first + 2 * i).collect();
            vec![rows(sid, st, &ts)]
        }
        4 => {
            // Seal some of a stream's live rows.
            let (sid, st) = pick(&streams, s.a)?;
            let live: Vec<i64> = stream(sid, st).live.keys().copied().collect();
            let last = pick(&live, s.b)?;
            let seq = stream(sid, st)
                .segments
                .keys()
                .next_back()
                .map_or(1, |q| q + 1);
            vec![Op::Segment(SegmentOp {
                source_id: sid,
                stream_id: st,
                seq,
                rows: live.iter().filter(|&&t| t <= last).count() as u64,
                first_ts: live[0],
                last_ts: last,
                dropped_leading: s.b % 2,
                data: p.clone(),
                index: s.b.is_multiple_of(3).then(|| p.clone()),
            })]
        }
        5 => {
            let (sid, st) = pick(&streams, s.a)?;
            let live: Vec<i64> = stream(sid, st).live.keys().copied().collect();
            let through = pick(&live, s.b)?;
            vec![Op::RetireRows {
                source_id: sid,
                stream_id: st,
                through_ts: through,
            }]
        }
        6 => {
            // Carry a stream's live rows forward.
            let (sid, st) = pick(&streams, s.a)?;
            let str_ = stream(sid, st);
            let newest = str_.live.keys().next_back().copied()?;
            // Half the time through any live row, which leaves later rows of
            // the same records live, and may be below the previous carry:
            // §3 refuses that commit.
            let through = if s.b.is_multiple_of(2) {
                pick(&str_.live.keys().copied().collect::<Vec<_>>(), s.b / 2)?
            } else {
                str_.carry.map_or(newest, |(_, t)| t.max(newest))
            };
            vec![Op::CarryRows {
                source_id: sid,
                stream_id: st,
                through_ts: through,
                rows: str_
                    .live
                    .iter()
                    .filter(|(&t, _)| t <= through)
                    .map(|(&ts, r)| CarryRowOp {
                        ts,
                        wall_offset: r.wall_offset,
                        row: p.clone(),
                    })
                    .collect(),
            }]
        }
        7 => {
            // Delete the newest segment outside compaction (§5.1): drop it,
            // reset the floor to the newest remaining segment, and carry the
            // rows that were live.
            let (sid, st) = pick(&streams, s.a)?;
            let str_ = stream(sid, st);
            let (&newest, _) = str_.segments.iter().next_back()?;
            let floor = str_
                .segments
                .range(..newest)
                .next_back()
                .map(|(_, g)| g.last_ts);
            let mut ops = vec![
                Op::DropSegments {
                    source_id: sid,
                    segments: vec![(st, newest)],
                },
                Op::ResetStream {
                    source_id: sid,
                    stream_id: st,
                    floor,
                },
            ];
            if let Some(&through) = str_.live.keys().next_back() {
                ops.push(Op::CarryRows {
                    source_id: sid,
                    stream_id: st,
                    through_ts: through,
                    rows: str_
                        .live
                        .iter()
                        .map(|(&ts, r)| CarryRowOp {
                            ts,
                            wall_offset: r.wall_offset,
                            row: p.clone(),
                        })
                        .collect(),
                });
            }
            ops
        }
        8 => {
            let sid = pick(&sources, s.a)?;
            let base = (s.b % 50) as i64;
            vec![Op::CallerRows {
                source_id: sid,
                name: format!("name-{}", s.b % 2),
                rows: (0..1 + s.a % 3)
                    .map(|i| (base + i as i64, p.clone()))
                    .collect(),
            }]
        }
        9 => vec![Op::DropCallerRows {
            source_id: pick(&sources, s.a)?,
            name: format!("name-{}", s.b % 2),
            below_ts: (s.b % 60) as i64,
        }],
        10 => vec![Op::ClockOffset {
            source_id: pick(&sources, s.a)?,
            ts: (s.b % 20) as i64,
            offset_ns: s.a as i64,
        }],
        11 => vec![Op::DropClockOffsets {
            source_id: pick(&sources, s.a)?,
            below_ts: (s.b % 20) as i64,
        }],
        12 => vec![Op::Bound {
            source_id: pick(&sources, s.a)?,
            kind: (s.b % 2) as u8,
            name: format!("b{}", s.b % 3),
            ts: (s.a % 100) as i64,
        }],
        13 => {
            let sid = pick(&sources, s.a)?;
            vec![
                Op::PatchMetadata {
                    source_id: sid,
                    set: BTreeMap::from([(format!("k{}", s.b % 3), format!("{}", s.a))]),
                    remove: vec![format!("k{}", s.a % 3)],
                },
                Op::SetHeartbeatInterval {
                    source_id: sid,
                    interval_ns: s.b as i64,
                },
                Op::Beat {
                    beats: vec![(sid, s.a)],
                },
                Op::SetComplete {
                    source_id: sid,
                    complete: s.b.is_multiple_of(2),
                },
            ]
        }
        14 => vec![Op::PutDocument(PutDocument {
            uuid: format!("doc-{}", c.documents.len()),
            kind: "annotation".into(),
            name: format!("n{}", s.a % 2),
            content: (!s.b.is_multiple_of(3)).then(|| ("v1".into(), p.clone())),
            created_wall_ns: s.a as i64,
            supersedes: c.documents.last().map(|d| d.uuid.clone()),
        })],
        15 => {
            // Drop a stream's oldest segment while a newer one stays.
            let (sid, st) = pick(&streams, s.a)?;
            let segs: Vec<u64> = stream(sid, st).segments.keys().copied().collect();
            if segs.len() < 2 {
                return None;
            }
            vec![Op::DropSegments {
                source_id: sid,
                segments: vec![(st, segs[0])],
            }]
        }
        16 => {
            let (sid, st) = pick(&streams, s.a)?;
            let seq = pick(
                &stream(sid, st).segments.keys().copied().collect::<Vec<_>>(),
                s.b,
            )?;
            vec![Op::SegmentIndex {
                source_id: sid,
                stream_id: st,
                seq,
                index: s.b.is_multiple_of(2).then(|| p.clone()),
            }]
        }
        _ => vec![],
    })
}

/// Whether `ops` is one `CarryRows` through a timestamp below its stream's
/// previous carry, which §3 makes invalid.
fn carries_below_the_previous_carry(c: &Catalog, ops: &Ops) -> bool {
    let [Op::CarryRows {
        source_id,
        stream_id,
        through_ts,
        ..
    }] = &ops[..]
    else {
        return false;
    };
    c.sources[source_id].streams[stream_id]
        .carry
        .is_some_and(|(_, prev)| *through_ts < prev)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    // §4.2: an open from the newest index and the records after it builds
    // the same catalog as applying every commit from the header forward,
    // which is also the catalog the writer holds.
    #[test]
    fn an_open_from_the_newest_index_matches_a_full_forward_scan(
        steps in proptest::collection::vec(step(), 1..80),
        close in any::<bool>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = archive_path(&dir);
        let mut w = LogWriter::create(&path, Faults::none()).unwrap();
        // The forward scan below reads every record from the header, which
        // a punch would zero (§10.3).
        w.stop_punching();
        // Two sources of two streams each, so most steps have something to
        // act on.
        for id in 1..=2 {
            w.commit(&[
                add_source(id),
                Op::DefineStream { source_id: id, stream_id: 1, name: "a".into() },
                Op::DefineStream { source_id: id, stream_id: 2, name: "b".into() },
            ])
            .unwrap();
        }
        for s in &steps {
            match build(w.catalog(), s) {
                None => {}
                Some(ops) if ops.is_empty() => w.write_index().unwrap(),
                Some(ops) => match w.commit(&ops) {
                    Ok(()) => {}
                    Err(_) if carries_below_the_previous_carry(w.catalog(), &ops) => {}
                    Err(e) => panic!("{s:?}: {ops:?}: {e}"),
                },
            }
        }
        let held = w.catalog().clone();
        if close {
            w.close().unwrap();
        } else {
            drop(w);
        }
        let bytes = std::fs::read(&path).unwrap();
        let opened = open(&bytes[..], "prop").unwrap();
        prop_assert_eq!(&opened.catalog, &held);
        prop_assert_eq!(&scan_from_start(&bytes), &held);
    }
}

// §4.2: a record the newest index lists in `LiveRecords` that no longer
// checks sends open back to the end of the file. On a file that does not
// change between attempts that is damage, not eviction.
#[test]
fn a_damaged_live_record_before_the_index_is_corrupt_on_an_unchanging_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
        rows(1, 1, &[1]),
    ])
    .unwrap();
    let live_at = w.catalog().live_records().into_iter().next().unwrap();
    w.write_index().unwrap();
    w.commit(&[rows(1, 1, &[2])]).unwrap();
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    assert_eq!(
        open(&bytes[..], "whole").unwrap().catalog.sources[&1].streams[&1]
            .live
            .len(),
        2
    );
    bytes[(live_at + HEAD_LEN) as usize] ^= 0x01;
    let err = open(&bytes[..], "damaged").unwrap_err();
    assert!(matches!(err, Error::Corrupt { .. }), "{err}");
}

// §2.4 and §4.2: a commit torn after its head was written, whose blob holds
// a record that names the real newest index. The backward search finds the
// embedded record first; the forward read meets the torn container before
// it. The log ends before the container, for a reader and for the writer
// that then truncates it.
#[test]
fn a_torn_record_holding_a_record_shaped_blob_ends_the_log_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    let before = w.catalog().clone();
    let bytes = std::fs::read(&path).unwrap();
    let index_at = records(&bytes)[1].offset;
    let (meta, body) = super::ops::encode_commit::<Vec<u8>>(&[Op::SetComplete {
        source_id: 1,
        complete: true,
    }]);
    // A copy of an earlier record of this archive: it names the real index
    // and a number this log has already used.
    let embedded = encode(Kind::Commit as u8, 2, index_at, &meta, &body);
    w.commit(&[Op::CallerRows {
        source_id: 1,
        name: "copy".into(),
        rows: vec![(1, embedded.clone())],
    }])
    .unwrap();
    drop(w);
    let bytes = std::fs::read(&path).unwrap();
    let container = records(&bytes).pop().unwrap();
    // The embedded record is the body's first blob, so it starts 8-aligned
    // at the body.
    assert_eq!(
        &bytes[container.body_start() as usize..][..embedded.len()],
        &embedded[..]
    );
    let cut = container.end() - 1;
    std::fs::write(&path, &bytes[..cut as usize]).unwrap();
    let opened = log::open_path(&path).unwrap();
    assert_eq!(opened.catalog, before);
    assert_eq!(opened.end, container.offset);
    let w = LogWriter::open(&path, Faults::none()).unwrap();
    assert_eq!(w.catalog(), &before);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), container.offset);
}

// A commit whose write lands and whose sync fails is reported as failed.
// The bytes are truncated at once, so a later open, after the handle is
// dropped without another append, does not find it.
#[test]
fn a_commit_whose_sync_failed_is_not_in_the_file_after_the_handle_drops() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    LogWriter::create(&path, Faults::none()).unwrap();
    // The open's rewrite of the last record and its sync, then the
    // commit's write and its sync.
    let mut w = LogWriter::open(&path, Faults::new(Fault::Fail { at: 4 })).unwrap();
    let err = w.commit(&[add_source(1)]).unwrap_err();
    assert!(err.to_string().contains("injected"), "{err}");
    drop(w);
    assert!(log::open_path(&path).unwrap().catalog.sources.is_empty());
    let mut w = LogWriter::open(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
}

// §4.1 lets `LiveRecords` list records that may no longer hold a live row.
// Open applies each stream's reset (`rows_from`) and carry to the rows of
// every listed record, so rows a reset or a carry superseded stay dead.
#[test]
fn open_applies_reset_and_carry_to_records_the_index_lists_beyond_the_live_ones() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
    ])
    .unwrap();
    let a = w.end();
    // Row 10 is above the carry's through_ts, so only the reset excludes it.
    w.commit(&[rows(1, 1, &[1, 2, 10])]).unwrap();
    w.commit::<Vec<u8>>(&[Op::ResetStream {
        source_id: 1,
        stream_id: 1,
        floor: None,
    }])
    .unwrap();
    let c = w.end();
    w.commit(&[rows(1, 1, &[1])]).unwrap();
    let d = w.end();
    w.commit(&[rows(1, 1, &[5])]).unwrap();
    w.commit(&[Op::CarryRows {
        source_id: 1,
        stream_id: 1,
        through_ts: 5,
        rows: [1, 5]
            .iter()
            .map(|&ts| CarryRowOp {
                ts,
                wall_offset: 0,
                row: vec![ts as u8],
            })
            .collect(),
    }])
    .unwrap();
    assert_eq!(w.catalog().live_records().len(), 1);
    w.write_index_listing_also(&[a, c, d]).unwrap();
    let held = w.catalog().clone();
    drop(w);
    assert_eq!(log::open_path(&path).unwrap().catalog, held);
}

// Audit finding 14: `seq` is a `u64` everywhere, so `u64::MAX` is a valid
// sequence number and its neighbour check does not overflow.
#[test]
fn a_segment_at_seq_u64_max_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    let seg = |seq, first_ts, last_ts| {
        Op::Segment(SegmentOp {
            source_id: 1,
            stream_id: 1,
            seq,
            rows: 1,
            first_ts,
            last_ts,
            dropped_leading: 0,
            data: vec![1],
            index: None,
        })
    };
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
        seg(u64::MAX, 10, 20),
    ])
    .unwrap();
    w.commit(&[seg(u64::MAX - 1, 1, 5)]).unwrap();
    let held = w.catalog().clone();
    drop(w);
    let opened = log::open_path(&path).unwrap();
    assert_eq!(opened.catalog, held);
    let seqs: Vec<u64> = opened.catalog.sources[&1].streams[&1]
        .segments
        .keys()
        .copied()
        .collect();
    assert_eq!(seqs, vec![u64::MAX - 1, u64::MAX]);
}

// §2.2: a non-zero reserved field is a feature this build does not
// implement, refused by name rather than read or reported as damage.
#[test]
fn a_header_with_a_non_zero_reserved_field_is_an_unsupported_feature() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    LogWriter::create(&path, Faults::none()).unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    let header = records(&bytes)[0].clone();
    let mut meta = header.meta.clone();
    meta[2] = 1;
    let rebuilt = encode(Kind::Header as u8, 0, 0, &meta, &[]);
    assert_eq!(rebuilt.len() as u64, header.layout.record_len);
    bytes[HEADER_OFFSET as usize..header.end() as usize].copy_from_slice(&rebuilt);
    let err = open(&bytes[..], "reserved").unwrap_err();
    assert!(matches!(err, Error::UnsupportedFeature { .. }), "{err}");
}

// A flipped bit in a complete middle record's `body_len` makes its head
// claim an extent past the last record. The last record names the same
// index and a later number, so the gap is damage: open reports `Corrupt`
// and the writer refuses, rather than ending the log early and truncating
// the commits after it.
#[test]
fn a_damaged_length_in_a_middle_record_is_corrupt_and_nothing_is_truncated() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    for id in 1..=4 {
        w.commit(&[add_source(id)]).unwrap();
    }
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    let second = records(&bytes)[3].clone();
    // The high byte of `body_len`, the head's last 8 bytes.
    bytes[(second.offset + HEAD_LEN - 1) as usize] ^= 0x01;
    std::fs::write(&path, &bytes).unwrap();
    let err = log::open_path(&path).unwrap_err();
    assert!(matches!(err, Error::Corrupt { .. }), "{err}");
    assert!(LogWriter::open(&path, Faults::none()).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

// A torn tail can hold a fake tail that points at a real record's start
// with the wrong length. The search must still take that record as the
// candidate at its true end.
#[test]
fn a_fake_tail_pointing_at_a_real_record_does_not_hide_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    w.write_index().unwrap();
    let held = w.catalog().clone();
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    let index = records(&bytes).pop().unwrap();
    assert_eq!(index.head.kind, Kind::Index as u8);
    bytes.extend_from_slice(&[0u8; 16]);
    let fake_end = (bytes.len() + 16) as u64;
    bytes.extend_from_slice(&(fake_end - index.offset).to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&super::record::END_SYNC.to_le_bytes());
    let opened = open(&bytes[..], "fake tail").unwrap();
    assert_eq!(opened.catalog, held);
    assert_eq!(opened.end, index.end());
}

// §2.2: a record whose checksums match but whose meta names a blob outside
// its body is not valid. As the final record it is the end of the log.
#[test]
fn a_final_record_with_a_blob_outside_its_body_ends_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    let held = w.catalog().clone();
    let at = w.end();
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    let index_at = records(&bytes)[1].offset;
    let (meta, body) = super::ops::encode_commit(&[Op::CallerRows {
        source_id: 1,
        name: "n".into(),
        rows: vec![(1, vec![7u8; 16])],
    }]);
    // The body is one byte short of what the blob names.
    bytes.extend(encode(Kind::Commit as u8, 3, index_at, &meta, &body[..15]));
    let opened = open(&bytes[..], "short body").unwrap();
    assert_eq!(opened.catalog, held);
    assert_eq!(opened.end, at);
}

/// A log of one source and two commits, then a commit whose only blob is
/// the record `embedded` builds from the newest index's offset and the
/// container's own number. The blob is the body's first, so it starts
/// 8-aligned. Returns the bytes, the catalog before the container, the
/// container, and the newest index's offset.
fn with_container(
    path: &Path,
    embedded: impl FnOnce(u64, u64) -> Vec<u8>,
) -> (Vec<u8>, Catalog, Framed, u64) {
    let mut w = LogWriter::create(path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    w.commit(&[add_source(2)]).unwrap();
    let before = w.catalog().clone();
    let bytes = std::fs::read(path).unwrap();
    let recs = records(&bytes);
    let index_at = recs[1].offset;
    let number = recs.last().unwrap().head.number + 1;
    let blob = embedded(index_at, number);
    w.commit(&[Op::CallerRows {
        source_id: 1,
        name: "copy".into(),
        rows: vec![(1, blob.clone())],
    }])
    .unwrap();
    drop(w);
    let bytes = std::fs::read(path).unwrap();
    let container = records(&bytes).pop().unwrap();
    assert_eq!(container.head.number, number);
    assert_eq!(
        &bytes[container.body_start() as usize..][..blob.len()],
        &blob[..]
    );
    (bytes, before, container, index_at)
}

/// A commit record of one `SetComplete`, numbered `number`, naming the index
/// at `index_at`.
fn small_commit(number: u64, index_at: u64) -> Vec<u8> {
    let (meta, body) = super::ops::encode_commit::<Vec<u8>>(&[Op::SetComplete {
        source_id: 1,
        complete: true,
    }]);
    encode(Kind::Commit as u8, number, index_at, &meta, &body)
}

/// Zero the container's head, as a power loss after the file was extended
/// can leave it, and write the file.
fn zero_head(path: &Path, bytes: &mut [u8], container: &Framed) {
    let at = container.offset as usize;
    bytes[at..at + HEAD_LEN as usize].fill(0);
    std::fs::write(path, &bytes).unwrap();
}

/// A torn final record must end the log at its offset for a reader, and the
/// writer must truncate it there.
fn assert_log_ends_before(path: &Path, before: &Catalog, container: &Framed) {
    let opened = log::open_path(path).unwrap_or_else(|e| panic!("reader open: {e}"));
    assert_eq!(&opened.catalog, before);
    assert_eq!(opened.end, container.offset);
    let w = LogWriter::open(path, Faults::none()).unwrap_or_else(|e| panic!("writer open: {e}"));
    assert_eq!(w.catalog(), before);
    assert_eq!(std::fs::metadata(path).unwrap().len(), container.offset);
}

// §4.2, torn shape (b): the final record's head reads as zeros, and its body
// and tail are on disk. Its blob holds a copy of an earlier record of this
// log, which names the real newest index.
#[test]
fn a_torn_record_with_a_zeroed_head_ends_the_log_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let (mut bytes, before, container, _) =
        with_container(&path, |index_at, _| small_commit(2, index_at));
    zero_head(&path, &mut bytes, &container);
    assert_log_ends_before(&path, &before, &container);
}

// §4.2, torn shape (c): the blob holds the last record of another archive.
// The offset it names as its index holds no index of this file, and its
// number is above any this log reached.
#[test]
fn a_torn_record_holding_another_archives_record_ends_the_log_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let other_path = dir.path().join("other.dendro");
    let mut other = LogWriter::create(&other_path, Faults::none()).unwrap();
    other.commit(&[add_source(1)]).unwrap();
    other.write_index().unwrap();
    for _ in 0..6 {
        other
            .commit::<Vec<u8>>(&[Op::SetComplete {
                source_id: 1,
                complete: true,
            }])
            .unwrap();
    }
    drop(other);
    let foreign = records(&std::fs::read(&other_path).unwrap()).pop().unwrap();
    let foreign_bytes = std::fs::read(&other_path).unwrap()
        [foreign.offset as usize..foreign.end() as usize]
        .to_vec();
    let path = archive_path(&dir);
    let (mut bytes, before, container, index_at) =
        with_container(&path, |_, _| foreign_bytes.clone());
    let named = foreign.head.index_offset;
    assert_ne!(named, index_at);
    assert!(named < container.offset, "{named}");
    let at_named = read_framed(&bytes[..], named, bytes.len() as u64).unwrap();
    assert!(
        at_named.is_none_or(|f| f.head.kind != Kind::Index as u8),
        "the foreign record names a real index of this file"
    );
    assert!(foreign.head.number > container.head.number);
    zero_head(&path, &mut bytes, &container);
    assert_log_ends_before(&path, &before, &container);
}

// §4.2, torn shape (d): the blob holds a record that names this file's real
// newest index and the number the container itself has, so the forward read
// from the index would accept it at its own offset.
#[test]
fn a_torn_record_holding_a_record_that_names_the_newest_index_ends_the_log_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let (mut bytes, before, container, _) =
        with_container(&path, |index_at, number| small_commit(number, index_at));
    zero_head(&path, &mut bytes, &container);
    assert_log_ends_before(&path, &before, &container);
}

// §4.2's residual case: the blob holds a record that names this log's index
// and a number past the container's, as a copy of a later state of this
// same log would. Open cannot tell it from a record of this log after a
// damaged one, so it reports `Corrupt`, and the writer truncates nothing.
#[test]
fn a_torn_record_holding_a_later_record_of_this_log_is_corrupt_and_nothing_is_truncated() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let (mut bytes, _, container, _) =
        with_container(&path, |index_at, number| small_commit(number + 3, index_at));
    zero_head(&path, &mut bytes, &container);
    let err = log::open_path(&path).unwrap_err();
    assert!(matches!(err, Error::Corrupt { .. }), "{err}");
    assert!(LogWriter::open(&path, Faults::none()).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

/// Replace the first occurrence of `from` in `bytes` with `to`.
fn replace_once(bytes: &mut [u8], from: &[u8], to: &[u8]) {
    let at = bytes
        .windows(from.len())
        .position(|w| w == from)
        .expect("the pattern is present");
    bytes[at..at + to.len()].copy_from_slice(to);
}

// §2.2 and §3: a record whose checksums match is valid whatever its meta
// says. A final commit whose meta does not decode (a string that is not
// UTF-8) is damage, reported as `Corrupt` naming the record; it is never the
// end of the log, so the writer refuses and truncates nothing.
#[test]
fn a_commit_whose_meta_does_not_decode_is_corrupt_and_the_writer_truncates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, ends_at_log()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    let recs = records(&bytes);
    let index_at = recs[1].offset;
    let number = recs.last().unwrap().head.number + 1;
    let (mut meta, body) = super::ops::encode_commit(&[Op::CallerRows {
        source_id: 1,
        name: "zq".into(),
        rows: vec![(1, vec![7u8; 4])],
    }]);
    replace_once(&mut meta, b"zq", &[0xff, 0xfe]);
    bytes.extend(encode(Kind::Commit as u8, number, index_at, &meta, &body));
    std::fs::write(&path, &bytes).unwrap();
    let err = log::open_path(&path).unwrap_err();
    match &err {
        Error::Corrupt { detail, .. } => {
            assert!(detail.contains(&format!("record {number}")), "{err}")
        }
        _ => panic!("{err}"),
    }
    assert!(LogWriter::open(&path, Faults::none()).is_err());
    assert_eq!(std::fs::metadata(&path).unwrap().len(), bytes.len() as u64);
}

/// The timestamps of a caller-row name's rows that a read returns: each
/// run's rows, read from its record, at or above the run's clip.
fn readable_caller_ts(bytes: &[u8], c: &Catalog, source: u32, name: &str) -> Vec<i64> {
    let entry = &c.sources[&source].caller[name];
    let mut out = Vec::new();
    for run in &entry.runs {
        let f = read_framed(bytes, run.record, bytes.len() as u64)
            .unwrap()
            .unwrap();
        let (log::Decoded::Commit(commit), _) = log::decode(&f).unwrap() else {
            panic!("a run names a commit");
        };
        let Op::CallerRows { rows, .. } = &commit.ops[run.op_index as usize] else {
            panic!("a run names a CallerRows");
        };
        out.extend(rows.iter().map(|r| r.0).filter(|&ts| run.reads(ts)));
    }
    out
}

// v5's `insert_caller_rows` accepts a row below an earlier `DropCallerRows`,
// and the row is read. A drop clips the runs that exist when it applies; a
// run appended later starts unclipped, and open from the index agrees with
// a forward replay.
#[test]
fn a_caller_row_appended_below_an_earlier_drop_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    let caller = |ts: &[i64]| Op::CallerRows {
        source_id: 1,
        name: "n".into(),
        rows: ts.iter().map(|&t| (t, vec![t as u8])).collect(),
    };
    w.commit(&[add_source(1), caller(&[1, 8, 12])]).unwrap();
    w.commit::<Vec<u8>>(&[Op::DropCallerRows {
        source_id: 1,
        name: "n".into(),
        below_ts: 10,
    }])
    .unwrap();
    w.commit(&[caller(&[5])]).unwrap();
    w.write_index().unwrap();
    let held = w.catalog().clone();
    drop(w);
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(readable_caller_ts(&bytes, &held, 1, "n"), vec![12, 5]);
    let opened = open(&bytes[..], "caller").unwrap();
    assert_eq!(opened.catalog, held);
    assert_eq!(scan_from_start(&bytes), held);
}

/// A real archive's header and create index, then `levels` commit records
/// nested inside each other's metas around a meta of `core` zero bytes,
/// with numbers no log reaches. The outermost record ends the file. Every
/// level is a valid record, so a search that verifies each one it meets
/// reads about `levels × core` bytes of meta.
fn nested_records(path: &Path, levels: usize, core: usize) -> Vec<u8> {
    LogWriter::create(path, Faults::none()).unwrap();
    let mut bytes = std::fs::read(path).unwrap();
    let mut rec = encode(Kind::Commit as u8, 1 << 40, 0, &vec![0u8; core], &[]);
    for i in 1..levels {
        rec = encode(Kind::Commit as u8, (1 << 40) + i as u64, 0, &rec, &[]);
    }
    bytes.extend(rec);
    bytes
}

/// The file, with `len_now` reporting `short` for its first `stale` calls:
/// an open that read the length before a newer index landed.
struct Stale<'a> {
    bytes: &'a [u8],
    short: u64,
    stale: std::cell::Cell<u32>,
}

impl super::io::ReadAt for Stale<'_> {
    fn len_now(&self) -> std::io::Result<u64> {
        let n = self.stale.get();
        if n == 0 {
            return Ok(self.bytes.len() as u64);
        }
        self.stale.set(n - 1);
        Ok(self.short)
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        self.bytes.read_exact_at(buf, offset)
    }
}

/// A log whose create index survives and whose second index is zeroed, as
/// a punch after a newer index leaves it (§10.3): the create index, a
/// commit, the zeroed index, two commits that name it, then a newer index.
/// Returns the bytes, the length before the newer index, and the writer's
/// catalog.
fn punched_index(path: &Path) -> (Vec<u8>, u64, Catalog) {
    let mut w = LogWriter::create(path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
        rows(1, 1, &[1]),
    ])
    .unwrap();
    let punched = w.end();
    w.write_index().unwrap();
    let punched_end = w.end();
    w.commit(&[rows(1, 1, &[2])]).unwrap();
    w.commit(&[rows(1, 1, &[3])]).unwrap();
    let short = w.end();
    w.write_index().unwrap();
    let held = w.catalog().clone();
    drop(w);
    let mut bytes = std::fs::read(path).unwrap();
    bytes[punched as usize..punched_end as usize].fill(0);
    (bytes, short, held)
}

// §4.2: an open that reads the length before the writer appended a newer
// index, then meets the old index punched, restarts. The log the surviving
// create index reaches ends at the punched index, and the two commits after
// it name that index with later numbers, so they are records of this log,
// not a torn record. Once the file holds no newer index, the restarts end in
// `Corrupt`, and the writer refuses without truncating.
#[test]
fn records_after_an_index_punched_under_the_open_restart_it_and_never_end_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let (bytes, short, held) = punched_index(&path);

    // The header read and the first attempt see the short length.
    let racing = Stale {
        bytes: &bytes,
        short,
        stale: std::cell::Cell::new(2),
    };
    assert_eq!(open(&racing, "racing").unwrap().catalog, held);

    // With the create index punched too, no candidate the first attempt
    // finds lands. The search reaches the header having set candidates
    // aside, so it restarts rather than failing.
    let mut all_punched = bytes.clone();
    let create_index = records(&bytes)[1].clone();
    assert_eq!(create_index.head.kind, Kind::Index as u8);
    all_punched[create_index.offset as usize..create_index.end() as usize].fill(0);
    let racing = Stale {
        bytes: &all_punched,
        short,
        stale: std::cell::Cell::new(2),
    };
    assert_eq!(open(&racing, "racing").unwrap().catalog, held);

    std::fs::write(&path, &bytes[..short as usize]).unwrap();
    let err = log::open_path(&path).unwrap_err();
    assert!(matches!(err, Error::Corrupt { .. }), "{err}");
    assert!(LogWriter::open(&path, Faults::none()).is_err());
    assert_eq!(std::fs::metadata(&path).unwrap().len(), short);
}

// §4.2's search bound: a file of record-shaped blobs nested inside each
// other, over 4 MB, fails as `Corrupt` once one attempt has verified more
// than the budget, instead of verifying every level.
#[test]
fn a_hostile_file_of_nested_records_is_bounded_by_bytes_verified() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = nested_records(&archive_path(&dir), 64, 4 << 20);
    let len = bytes.len() as u64;
    assert!(len >= 4_000_000);
    let (result, counts) = log::open_counting(&bytes[..], "hostile");
    let verified = counts.verified;
    let bound = (log::RESTARTS as u64 + 1) * log::search_budget(len);
    assert!(
        verified <= bound,
        "verified {verified} bytes, bound {bound}"
    );
    match result {
        Ok(_) | Err(Error::Corrupt { .. }) => {}
        Err(e) => panic!("{e}"),
    }
}

// §3: a `CarryRows` whose `through_ts` is below the stream's previous carry
// since its last reset is refused. The index stores one carry per stream,
// so after rows 1..6 in one record, a carry through 5 and then a carry
// through 3, open would take rows 4 and 5 from the first record while the
// forward read holds them from the second.
#[test]
fn a_carry_below_the_previous_carry_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
        rows(1, 1, &[1, 2, 3, 4, 5, 6]),
    ])
    .unwrap();
    let carry = |through: i64| Op::CarryRows {
        source_id: 1,
        stream_id: 1,
        through_ts: through,
        rows: (1..=through)
            .map(|ts| CarryRowOp {
                ts,
                wall_offset: 0,
                row: vec![ts as u8],
            })
            .collect(),
    };
    w.commit(&[carry(5)]).unwrap();
    let held = w.catalog().clone();
    assert!(w.commit(&[carry(3)]).is_err());
    assert_eq!(w.catalog(), &held);
    w.write_index().unwrap();
    drop(w);
    assert_eq!(log::open_path(&path).unwrap().catalog, held);
}

// §2.3: a writer refuses a file holding a record kind it skips, since it
// would drop that record when it rewrites state; a reader opens it.
#[test]
fn a_writer_refuses_a_file_holding_a_record_kind_it_skips() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, ends_at_log()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    let recs = records(&bytes);
    let next = recs.last().unwrap().head.number + 1;
    bytes.extend(encode(0x40, next, recs[1].offset, &[], &[]));
    std::fs::write(&path, &bytes).unwrap();
    let opened = log::open_path(&path).unwrap();
    assert!(opened.catalog.skipped_unknown);
    assert_eq!(opened.last_number, next);
    let err = LogWriter::open(&path, Faults::none()).unwrap_err();
    assert!(matches!(err, Error::UnsupportedFeature { .. }), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

// §8.1: a writer that locked a file which was then replaced at the path
// (a rebase renames a new file over it) opens the path again and works on
// the file now there.
#[test]
fn a_writer_reopens_the_path_when_the_file_it_locked_was_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut old = LogWriter::create(&path, Faults::none()).unwrap();
    old.commit(&[add_source(1)]).unwrap();
    drop(old);
    let new_path = dir.path().join("new.dendro");
    let mut new = LogWriter::create(&new_path, Faults::none()).unwrap();
    new.commit(&[add_source(1)]).unwrap();
    new.commit(&[add_source(2)]).unwrap();
    let new_uuid = new.header().file_uuid;
    drop(new);
    let faults = Faults::none();
    let (from, to) = (new_path.clone(), path.clone());
    faults.on_lock(move || std::fs::rename(from, to).unwrap());
    let w = LogWriter::open(&path, faults).unwrap();
    assert_eq!(w.header().file_uuid, new_uuid);
    assert_eq!(w.catalog().sources.len(), 2);
}

// §4.1: `Streams.live` is the summary the rows rebuilt from `LiveRecords`
// must match. An index that leaves a record holding a live row out of
// `LiveRecords` is damage, not an archive with fewer live rows.
#[test]
fn an_index_whose_live_records_miss_a_live_row_is_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
        rows(1, 1, &[1]),
    ])
    .unwrap();
    w.commit(&[rows(1, 1, &[2])]).unwrap();
    let mut live = w.catalog().live_records();
    assert_eq!(live.len(), 2);
    live.pop_last();
    w.write_index_listing(live).unwrap();
    drop(w);
    let err = log::open_path(&path).unwrap_err();
    assert!(matches!(err, Error::Corrupt { .. }), "{err}");
}

// §4.2 step 1: a later version's header is reported as
// `UnsupportedSchema` by its version, before anything else in it is read,
// even when it sets head flags this build does not know.
#[test]
fn a_later_versions_header_is_an_unsupported_schema_whatever_its_flags() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    LogWriter::create(&path, Faults::none()).unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    let header = records(&bytes)[0].clone();
    let mut meta = header.meta.clone();
    meta[..2].copy_from_slice(&7u16.to_le_bytes());
    let mut rebuilt = encode(Kind::Header as u8, 0, 0, &meta, &[]);
    // Set a flag and recompute the meta CRC over the changed head.
    rebuilt[5] = 1;
    let crc = crc32c::crc32c(&rebuilt[..(HEAD_LEN as usize + meta.len())]);
    let at = HEAD_LEN as usize + meta.len();
    rebuilt[at..at + 4].copy_from_slice(&crc.to_le_bytes());
    let n = rebuilt.len();
    rebuilt[n - 8..n - 4].copy_from_slice(&crc.to_le_bytes());
    bytes[HEADER_OFFSET as usize..header.end() as usize].copy_from_slice(&rebuilt);
    let err = open(&bytes[..], "v7").unwrap_err();
    assert!(
        matches!(err, Error::UnsupportedSchema { found: 7, .. }),
        "{err}"
    );
}

// §4.2: a torn final record whose blob holds a byte copy of this same file,
// taken when it was closed. The copied index stores the offset it had in
// the copy, not the offset it sits at here, so it is another file's and the
// search goes on.
#[test]
fn a_torn_record_holding_a_copy_of_this_file_ends_the_log_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    w.close().unwrap();
    let copy = std::fs::read(&path).unwrap();
    let mut w = LogWriter::open(&path, Faults::none()).unwrap();
    w.commit(&[add_source(2)]).unwrap();
    w.commit(&[add_source(3)]).unwrap();
    let before = w.catalog().clone();
    w.commit(&[Op::CallerRows {
        source_id: 1,
        name: "copy".into(),
        rows: vec![(1, copy.clone())],
    }])
    .unwrap();
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    let container = records(&bytes).pop().unwrap();
    assert_eq!(
        &bytes[container.body_start() as usize..][..copy.len()],
        &copy[..]
    );
    zero_head(&path, &mut bytes, &container);
    assert_log_ends_before(&path, &before, &container);
}

// §4.2: a torn final record whose blob holds another archive's index
// record, numbered past this log. It anchors itself in the gap after the
// end of this log, but its `file_uuid` is another file's, so it is not a
// later record of this log and the log ends before the torn record.
#[test]
fn a_torn_record_holding_another_archives_index_ends_the_log_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let other_path = dir.path().join("other.dendro");
    let mut other = LogWriter::create(&other_path, Faults::none()).unwrap();
    for id in 1..=6 {
        other.commit(&[add_source(id)]).unwrap();
    }
    other.write_index().unwrap();
    drop(other);
    let other_bytes = std::fs::read(&other_path).unwrap();
    let foreign = records(&other_bytes).pop().unwrap();
    assert_eq!(foreign.head.kind, Kind::Index as u8);
    let foreign_bytes = other_bytes[foreign.offset as usize..foreign.end() as usize].to_vec();
    let path = archive_path(&dir);
    let (mut bytes, before, container, _) = with_container(&path, |_, _| foreign_bytes.clone());
    assert!(foreign.head.number > container.head.number);
    zero_head(&path, &mut bytes, &container);
    assert_log_ends_before(&path, &before, &container);
}

// §4.2: a reader reads the length L. The writer then appends a newer index
// past L and punches the older index and every record from it to L, all
// dead once the newer index is durable (§10.2). The reader's search below L
// lands on the last record before the punched index, and nothing after it
// is set aside, so only a second look at the length shows that the file
// changed. Open restarts and returns the newer catalog, or `Evicted`, never
// the catalog of the records before the punch; the writer truncates nothing.
#[test]
fn a_reader_racing_a_punch_of_every_record_below_its_length_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, ends_at_log()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    let punched = w.end();
    w.write_index().unwrap();
    w.commit(&[add_source(2)]).unwrap();
    w.commit(&[add_source(3)]).unwrap();
    let short = w.end();
    w.write_index().unwrap();
    let held = w.catalog().clone();
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[punched as usize..short as usize].fill(0);

    // The header read and the first attempt see the short length.
    let racing = Stale {
        bytes: &bytes,
        short,
        stale: std::cell::Cell::new(2),
    };
    match open(&racing, "racing") {
        Ok(o) => assert_eq!(o.catalog, held),
        Err(Error::Evicted { .. }) => {}
        Err(e) => panic!("{e}"),
    }

    std::fs::write(&path, &bytes).unwrap();
    let w = LogWriter::open(&path, Faults::none()).unwrap();
    assert_eq!(w.catalog(), &held);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), bytes.len() as u64);
}

// §4.1 and §4.2: a torn final record whose blob holds a prefix of a copy of
// this file that ends just after an index: the copy was taken after create,
// a commit, an index and another commit, and the copied bytes after its
// index are zeroed. The copied index stores the offset it had in the copy,
// not the offset it sits at here, so it is another file's and the log ends
// before the torn record with all three sources.
#[test]
fn a_torn_record_holding_a_copy_of_this_file_cut_after_its_index_ends_the_log_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, ends_at_log()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    w.write_index().unwrap();
    let copy_index_end = w.end();
    w.commit(&[add_source(2)]).unwrap();
    let copy = std::fs::read(&path).unwrap();
    w.commit(&[add_source(3)]).unwrap();
    let before = w.catalog().clone();
    w.commit(&[Op::CallerRows {
        source_id: 1,
        name: "copy".into(),
        rows: vec![(1, copy.clone())],
    }])
    .unwrap();
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    let container = records(&bytes).pop().unwrap();
    let body = container.body_start() as usize;
    assert_eq!(&bytes[body..][..copy.len()], &copy[..]);
    bytes[body + copy_index_end as usize..body + copy.len()].fill(0);
    zero_head(&path, &mut bytes, &container);
    assert_log_ends_before(&path, &before, &container);
}

/// A log of one source and `n` commits after the create index, then a torn
/// final record whose head is zeroed and whose blob holds `n` records that
/// name the create index. Returns the bytes and the torn record's offset.
fn fakes_naming_the_index(path: &Path, n: u64) -> (Vec<u8>, u64) {
    let mut w = LogWriter::create(path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    for _ in 1..n {
        w.commit::<Vec<u8>>(&[Op::SetComplete {
            source_id: 1,
            complete: true,
        }])
        .unwrap();
    }
    let bytes = std::fs::read(path).unwrap();
    let index_at = records(&bytes)[1].offset;
    let fakes: Vec<u8> = (1..=n).flat_map(|i| small_commit(i, index_at)).collect();
    w.commit(&[Op::CallerRows {
        source_id: 1,
        name: "fakes".into(),
        rows: vec![(1, fakes)],
    }])
    .unwrap();
    drop(w);
    let mut bytes = std::fs::read(path).unwrap();
    let container = records(&bytes).pop().unwrap();
    zero_head(path, &mut bytes, &container);
    (bytes, container.offset)
}

// §4.2's bound on the search: candidates that name the same index share one
// forward read from it. A torn record holding n records that name the create
// index, after n records of the log, costs a number of forward steps linear
// in n, not one forward read of the log per candidate.
#[test]
fn candidates_naming_one_index_share_its_forward_read() {
    let dir = tempfile::tempdir().unwrap();
    let mut steps = Vec::new();
    for n in [100, 400] {
        let path = dir.path().join(format!("{n}.dendro"));
        let (bytes, torn) = fakes_naming_the_index(&path, n);
        let (result, counts) = log::open_counting(&bytes[..], "fakes");
        assert_eq!(result.unwrap().end, torn);
        assert!(
            counts.steps <= 8 * n + 64,
            "{} forward steps for n = {n}",
            counts.steps
        );
        steps.push(counts.steps);
    }
    assert!(steps[1] <= 5 * steps[0], "{steps:?}");
}

// §2.2 and §4.2: a torn final record whose blob holds an index-kind record
// with valid checksums and a meta that does not decode. It is not a record
// of this log; it is set aside and the log ends before the torn record.
#[test]
fn a_torn_record_holding_an_index_whose_meta_does_not_decode_ends_the_log_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let (mut bytes, before, container, _) = with_container(&path, |_, number| {
        encode(Kind::Index as u8, number, 0, &[0xff; 8], &[])
    });
    zero_head(&path, &mut bytes, &container);
    assert_log_ends_before(&path, &before, &container);
}

/// Add to an index meta a section whose code has the must-understand bit
/// set.
fn add_required_section(meta: &mut Vec<u8>) {
    let count = u32::from_le_bytes(meta[..4].try_into().unwrap());
    meta[..4].copy_from_slice(&(count + 1).to_le_bytes());
    meta.extend_from_slice(&0x0080u16.to_le_bytes());
    meta.extend_from_slice(&0u32.to_le_bytes());
}

/// The meta of the index record at `at` in `bytes`, with a section added by
/// [`add_required_section`].
fn with_required_section(bytes: &[u8], at: u64) -> Vec<u8> {
    let f = read_framed(bytes, at, bytes.len() as u64).unwrap().unwrap();
    assert_eq!(f.head.kind, Kind::Index as u8);
    let mut meta = f.meta.clone();
    add_required_section(&mut meta);
    meta
}

// §2.3 and §4.2: a torn final record whose blob holds a copy of this file's
// index with a section this build must understand and does not. It is not a
// record of this log, so it is set aside rather than reported as an
// unsupported feature.
#[test]
fn a_torn_record_holding_an_index_with_an_unknown_required_section_ends_the_log_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let (mut bytes, before, container, _) = with_container(&path, |index_at, number| {
        let bytes = std::fs::read(&path).unwrap();
        let meta = with_required_section(&bytes, index_at);
        encode(Kind::Index as u8, number, 0, &meta, &[])
    });
    zero_head(&path, &mut bytes, &container);
    assert_log_ends_before(&path, &before, &container);
}

// §2.3 and §14.6: when the newest index of the log holds a section this
// build must understand, open reports `UnsupportedFeature`, even when the
// index before it was punched and the search finds no other log.
#[test]
fn a_newest_index_with_an_unknown_required_section_is_an_unsupported_feature() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    w.write_index_with(add_required_section).unwrap();
    w.commit(&[add_source(2)]).unwrap();
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    // Punch the create index.
    let create = records(&bytes)[1].clone();
    assert_eq!(create.head.kind, Kind::Index as u8);
    bytes[create.offset as usize..create.end() as usize].fill(0);
    std::fs::write(&path, &bytes).unwrap();
    let err = log::open_path(&path).unwrap_err();
    assert!(matches!(err, Error::UnsupportedFeature { .. }), "{err}");
    assert!(LogWriter::open(&path, Faults::none()).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

// §4.2: a reader that read the length while it was the end of the log, and
// whose log reaches that length, does not restart when the writer appends
// after it: no record below that length can have been punched.
#[test]
fn a_reader_whose_log_reaches_its_length_does_not_restart_when_the_file_grows() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    let short = w.end();
    let then = w.catalog().clone();
    w.commit(&[add_source(2)]).unwrap();
    drop(w);
    let bytes = std::fs::read(&path).unwrap();
    let racing = Stale {
        bytes: &bytes,
        short,
        stale: std::cell::Cell::new(2),
    };
    let (result, counts) = log::open_counting(&racing, "racing");
    assert_eq!(result.unwrap().catalog, then);
    assert_eq!(counts.restarts, 0);
}

/// Insert at the front of an index meta a section whose code has the
/// must-understand bit set, before the `Archive` section.
fn prepend_required_section(meta: &mut Vec<u8>) {
    let count = u32::from_le_bytes(meta[..4].try_into().unwrap());
    meta[..4].copy_from_slice(&(count + 1).to_le_bytes());
    let mut section = 0x0080u16.to_le_bytes().to_vec();
    section.extend_from_slice(&4u32.to_le_bytes());
    section.extend_from_slice(&[1, 2, 3, 4]);
    meta.splice(4..4, section);
}

/// Claim one more section than an index meta holds, so the meta does not
/// decode while its `Archive` section does.
fn claim_a_missing_section(meta: &mut [u8]) {
    let count = u32::from_le_bytes(meta[..4].try_into().unwrap());
    meta[..4].copy_from_slice(&(count + 1).to_le_bytes());
}

/// A log whose newest index is written by `edit`, with the records between
/// the index before it and that index zeroed, as a punch after the newest
/// index leaves them (§10.3 keeps the header's block and the create index
/// and first commit in it). Returns the bytes written to `path` after the
/// zeroing.
fn surviving_older_log_and_newest_index(path: &Path, edit: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut w = LogWriter::create(path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    let punch_from = w.end();
    w.write_index().unwrap();
    w.commit(&[add_source(2)]).unwrap();
    let punch_to = w.end();
    w.write_index_with(edit).unwrap();
    w.commit(&[add_source(3)]).unwrap();
    drop(w);
    let mut bytes = std::fs::read(path).unwrap();
    bytes[punch_from as usize..punch_to as usize].fill(0);
    std::fs::write(path, &bytes).unwrap();
    bytes
}

// §2.3 and §4.2: the newest index of this file holds a section this build
// must understand, and an older log (the create index and the first commit)
// survives the punch before it. Open reports `UnsupportedFeature` rather
// than the older log's catalog, and the writer refuses without truncating.
#[test]
fn a_newest_index_with_an_unknown_required_section_is_reported_over_an_older_surviving_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let bytes = surviving_older_log_and_newest_index(&path, add_required_section);
    let r = log::open_path(&path);
    let w = LogWriter::open(&path, Faults::none());
    drop(w);
    assert!(matches!(r, Err(Error::UnsupportedFeature { .. })), "{r:?}");
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

// §4.1 and §4.2: as above with the unknown section before `Archive`, so the
// `Archive` section is found by skipping a section this build cannot decode.
#[test]
fn a_newest_index_with_an_unknown_section_before_archive_is_reported_over_an_older_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let bytes = surviving_older_log_and_newest_index(&path, prepend_required_section);
    let r = log::open_path(&path);
    let w = LogWriter::open(&path, Faults::none());
    drop(w);
    assert!(matches!(r, Err(Error::UnsupportedFeature { .. })), "{r:?}");
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

// §3 and §4.2: the newest index of this file checks and its meta is
// malformed, with an older log surviving before it. Open reports `Corrupt`,
// and the writer refuses without truncating.
#[test]
fn a_malformed_newest_index_is_corrupt_over_an_older_surviving_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let bytes = surviving_older_log_and_newest_index(&path, |m| claim_a_missing_section(m));
    let r = log::open_path(&path);
    let w = LogWriter::open(&path, Faults::none());
    drop(w);
    assert!(matches!(r, Err(Error::Corrupt { .. })), "{r:?}");
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

/// A file whose last record is being written: each `len_now` reports more
/// of it, and reads past the reported length fail.
struct Growing<'a> {
    bytes: &'a [u8],
    at: std::cell::Cell<u64>,
    step: u64,
}

impl super::io::ReadAt for Growing<'_> {
    fn len_now(&self) -> std::io::Result<u64> {
        let n = (self.at.get() + self.step).min(self.bytes.len() as u64 - 8);
        self.at.set(n);
        Ok(n)
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        self.bytes[..self.at.get() as usize].read_exact_at(buf, offset)
    }
}

// §4.2 step 6: a reader whose every length read cuts an 8 MiB commit that
// is still being written. The log ends before the length read and the
// length changes on every read, with nothing punched. Open returns the
// catalog before the commit, without restarting.
#[test]
fn a_reader_during_a_large_append_returns_the_catalog_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    let base = w.end();
    let then = w.catalog().clone();
    w.commit(&[Op::CallerRows {
        source_id: 1,
        name: "big".into(),
        rows: vec![(1, vec![0u8; 8 << 20])],
    }])
    .unwrap();
    drop(w);
    let bytes = std::fs::read(&path).unwrap();
    let g = Growing {
        bytes: &bytes,
        at: std::cell::Cell::new(base),
        step: 64 << 10,
    };
    let (r, counts) = log::open_counting(&g, "growing");
    assert_eq!(r.unwrap().catalog, then);
    assert_eq!(counts.restarts, 0);
}

// §4.2 step 6 and §10.3: a punch keeps the partial block at the start of a
// punched run, so the head of the first punched record survives with the
// rest zeroed. The reader read the length before the newer index was
// written; its log ends at that head. The head shows a record that ended
// before the length read, so it was not being written: open restarts and
// never returns the catalog before the punch.
#[test]
fn a_reader_racing_a_punch_that_keeps_the_first_head_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    let punched = w.end();
    w.write_index().unwrap();
    w.commit(&[add_source(2)]).unwrap();
    w.commit(&[add_source(3)]).unwrap();
    let short = w.end();
    w.write_index().unwrap();
    let held = w.catalog().clone();
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[(punched + HEAD_LEN) as usize..short as usize].fill(0);

    let racing = Stale {
        bytes: &bytes,
        short,
        stale: std::cell::Cell::new(2),
    };
    match open(&racing, "racing") {
        Ok(o) => assert_eq!(o.catalog, held),
        Err(Error::Evicted { .. }) => {}
        Err(e) => panic!("{e}"),
    }
}

// §4.2 step 3: as the torn-record tests above, with the index-shaped record
// in the blob numbered two past the log's last record. An index names
// itself, so it lies in the gap after the end of the log and meets every
// other clause of "The end of the log"; only its `Archive` section, which
// does not decode, shows it is not this file's index. The log ends before
// the torn record.
#[test]
fn a_torn_record_holding_a_later_numbered_index_whose_meta_does_not_decode_ends_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let (mut bytes, before, container, _) = with_container(&path, |_, number| {
        encode(Kind::Index as u8, number + 1, 0, &[0xff; 8], &[])
    });
    zero_head(&path, &mut bytes, &container);
    assert_log_ends_before(&path, &before, &container);
}

// §4.2 step 3: a torn record whose blob holds a copy of this file's index,
// with a section this build must understand, numbered two past the log's
// last record. Its `Archive` section names this file and the offset of the
// index it copies, not the offset it sits at, so it is set aside as
// another file's rather than reported.
#[test]
fn a_torn_record_holding_a_later_numbered_copy_of_an_unsupported_index_ends_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let (mut bytes, before, container, _) = with_container(&path, |index_at, number| {
        let bytes = std::fs::read(&path).unwrap();
        let meta = with_required_section(&bytes, index_at);
        encode(Kind::Index as u8, number + 1, 0, &meta, &[])
    });
    zero_head(&path, &mut bytes, &container);
    assert_log_ends_before(&path, &before, &container);
}

// §4.2 steps 3 and 4: an older index of this file holds a section this
// build must understand, and a newer index after it decodes. The reader
// read the length before the writer wrote a third index and punched the
// newer index and the commit after it. The search meets only candidates
// naming the undecodable index, but the file has grown, so open restarts
// and returns the third index's catalog (or `Evicted`), never the older
// index's error.
#[test]
fn a_reader_racing_a_punch_down_to_an_older_undecodable_index_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    w.write_index_with(add_required_section).unwrap();
    w.commit(&[add_source(2)]).unwrap();
    let punched = w.end();
    w.write_index().unwrap();
    w.commit(&[add_source(3)]).unwrap();
    let short = w.end();
    w.write_index().unwrap();
    let held = w.catalog().clone();
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[punched as usize..short as usize].fill(0);
    assert_eq!(log::open(&bytes[..], "full").unwrap().catalog, held);

    let racing = Stale {
        bytes: &bytes,
        short,
        stale: std::cell::Cell::new(2),
    };
    match open(&racing, "racing") {
        Ok(o) => assert_eq!(o.catalog, held),
        Err(Error::Evicted { .. }) => {}
        Err(e) => panic!("{e}"),
    }
}

/// A file whose newest index is written by `edit`, followed by `commits`
/// commits, read through a [`Growing`] reader that reports more of the file
/// on every `len_now`, as a writer still appending commits.
fn open_while_appending_after(
    edit: impl FnOnce(&mut Vec<u8>),
    commits: u32,
) -> crate::error::Result<log::Opened> {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    w.write_index_with(edit).unwrap();
    let base = w.end();
    for id in 2..2 + commits {
        w.commit(&[add_source(id)]).unwrap();
    }
    drop(w);
    let bytes = std::fs::read(&path).unwrap();
    let g = Growing {
        bytes: &bytes,
        at: std::cell::Cell::new(base),
        step: 8,
    };
    log::open(&g, "growing")
}

// §4.2 "Errors and the length": the newest index holds a section this build
// must understand, and a writer keeps appending commits after it, so the
// length changes between every two reads. Two attempts in a row find the
// same error, so open reports it as `UnsupportedFeature`, not `Evicted`.
#[test]
fn an_unsupported_newest_index_in_a_file_being_appended_to_is_an_unsupported_feature() {
    let r = open_while_appending_after(add_required_section, 38);
    assert!(matches!(r, Err(Error::UnsupportedFeature { .. })), "{r:?}");
}

// §4.2 "Errors and the length": as above with a malformed newest index.
// Open reports `Corrupt`, not `Evicted`.
#[test]
fn a_malformed_newest_index_in_a_file_being_appended_to_is_corrupt() {
    let r = open_while_appending_after(|m| claim_a_missing_section(m), 38);
    assert!(matches!(r, Err(Error::Corrupt { .. })), "{r:?}");
}

/// A file that changes between attempts: each `len_now` that follows a
/// read moves to the next of `snaps` (bytes and the length reported), and
/// stays on the last.
struct Snapshots {
    snaps: Vec<(Vec<u8>, u64)>,
    at: std::cell::Cell<usize>,
    read: std::cell::Cell<bool>,
}

impl super::io::ReadAt for Snapshots {
    fn len_now(&self) -> std::io::Result<u64> {
        if self.read.replace(false) {
            self.at.set((self.at.get() + 1).min(self.snaps.len() - 1));
        }
        Ok(self.snaps[self.at.get()].1)
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        self.read.set(true);
        self.snaps[self.at.get()].0[..].read_exact_at(buf, offset)
    }
}

// §4.2 step 4: a writer punches under two consecutive attempts. Each
// attempt reads a length before the writer's newest index and then meets
// the records before that length with their index punched (and the create
// index gone), so its search reaches the header having set candidates
// aside. Each such search restarts; this restart is not subject to the
// equal-error rule ("Errors and the length"), so two attempts in a row
// meeting it both restart. The third
// attempt reads the newest index and returns its catalog.
#[test]
fn a_reader_meeting_a_punch_under_two_consecutive_attempts_restarts_each_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    let i1 = w.end();
    w.write_index().unwrap();
    let i1_end = w.end();
    w.commit(&[add_source(2)]).unwrap();
    w.commit(&[add_source(3)]).unwrap();
    let i2 = w.end();
    w.write_index().unwrap();
    let i2_end = w.end();
    w.commit(&[add_source(4)]).unwrap();
    let l2 = w.end();
    w.write_index().unwrap();
    let held = w.catalog().clone();
    drop(w);
    let full = std::fs::read(&path).unwrap();
    let create = records(&full)[1].clone();
    assert_eq!(create.head.kind, Kind::Index as u8);
    let mut a = full.clone();
    a[create.offset as usize..create.end() as usize].fill(0);
    a[i1 as usize..i1_end as usize].fill(0);
    let mut b = a.clone();
    b[i2 as usize..i2_end as usize].fill(0);
    let len = full.len() as u64;
    let r = Snapshots {
        snaps: vec![(a.clone(), i2), (a, i2), (b.clone(), l2), (b, len)],
        at: std::cell::Cell::new(0),
        read: std::cell::Cell::new(false),
    };
    let (result, counts) = log::open_counting(&r, "racing");
    assert_eq!(result.unwrap().catalog, held);
    assert_eq!(counts.restarts, 2);
}

// §4.2 "Errors and the length": the search budget's `Corrupt` stands on a
// file whose length does not change. On a growing file it is not subject
// to the equal-error rule: every attempt restarts, and the open ends in
// `Evicted`. A caller blob holding record-shaped bytes can exceed the
// budget while its record is still being written, so `Corrupt` there would
// be a non-retryable error on a healthy file.
#[test]
fn the_budget_error_stands_on_a_static_file_and_restarts_on_a_growing_one() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = nested_records(&archive_path(&dir), 64, 4 << 20);
    let total = bytes.len() as u64;
    let fixed = log::open(&bytes[..total as usize - 8], "static");
    assert!(
        matches!(&fixed, Err(Error::Corrupt { detail, .. }) if detail.contains("verified more than")),
        "{fixed:?}"
    );
    let g = Growing {
        bytes: &bytes,
        at: std::cell::Cell::new(total - 8 - 8 * 100),
        step: 8,
    };
    let (r, counts) = log::open_counting(&g, "growing");
    assert!(matches!(r, Err(Error::Evicted { .. })), "{r:?}");
    assert_eq!(counts.restarts, log::RESTARTS as u64 + 1);
}

// §4.2 step 6: the log ends before the length read, and when the length
// is read again the file does not yet hold the 40-byte head of the record
// being written at the log's end, so the attempt restarts with nothing
// punched. The next attempt returns the log, after at most one restart.
#[test]
fn a_length_cutting_the_head_of_the_record_being_written_restarts_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    let e = w.end();
    w.commit(&[add_source(2)]).unwrap();
    drop(w);
    let bytes = std::fs::read(&path).unwrap();
    let g = Growing {
        bytes: &bytes,
        at: std::cell::Cell::new(e),
        step: 8,
    };
    let (r, counts) = log::open_counting(&g, "growing");
    r.unwrap();
    assert!(counts.restarts <= 1, "restarts {}", counts.restarts);
}

/// The reader reads `long` as the length (the first two `len_now` calls:
/// the header's and the first attempt's), then the file is `bytes`, which
/// is shorter: a writer truncated a torn tail after the length was read.
struct TruncatedAfterLen<'a> {
    bytes: &'a [u8],
    long: u64,
    calls: std::cell::Cell<u32>,
}

impl super::io::ReadAt for TruncatedAfterLen<'_> {
    fn len_now(&self) -> std::io::Result<u64> {
        let n = self.calls.get();
        self.calls.set(n + 1);
        if n < 2 {
            return Ok(self.long);
        }
        Ok(self.bytes.len() as u64)
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        self.bytes.read_exact_at(buf, offset)
    }
}

// §4.2 "Errors and the length": a crashed writer left a torn tail, a
// reader reads a length inside it, and a new writer truncates the tail.
// The search's first read reaches past the new end and meets end of file.
// The attempt restarts and the next returns the log ending at E.
#[test]
fn a_truncate_under_the_search_restarts_the_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    let e = w.end() as usize;
    let held = w.catalog().clone();
    w.commit(&[add_source(2)]).unwrap();
    drop(w);
    let full = std::fs::read(&path).unwrap();
    let torn_len = (e + (full.len() - e) / 2) as u64;
    let r = TruncatedAfterLen {
        bytes: &full[..e],
        long: torn_len,
        calls: std::cell::Cell::new(0),
    };
    let (res, counts) = log::open_counting(&r, "truncated");
    let opened = res.unwrap();
    assert_eq!(opened.end, e as u64);
    assert_eq!(opened.catalog, held);
    assert_eq!(counts.restarts, 1);
}

// The same, with the writer appending after the truncate so that the
// length is again the one the reader read: a failed append truncated to E
// and wrote the same record again (writer.rs reuses the record number).
// The read inside the length still met end of file, so the attempt
// restarts, and the next returns the log with the record.
#[test]
fn a_truncate_and_reappend_to_the_same_length_under_the_search_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, ends_at_log()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    let e = w.end() as usize;
    w.commit(&[add_source(2)]).unwrap();
    let held = w.catalog().clone();
    drop(w);
    let full = std::fs::read(&path).unwrap();
    let len = full.len() as u64;
    let r = Snapshots {
        snaps: vec![
            (full.clone(), len),
            (full[..e].to_vec(), len),
            (full.clone(), len),
        ],
        at: std::cell::Cell::new(0),
        read: std::cell::Cell::new(false),
    };
    let (res, counts) = log::open_counting(&r, "reappended");
    let opened = res.unwrap();
    assert_eq!(opened.catalog, held);
    assert_eq!(opened.end, len);
    assert_eq!(counts.restarts, 1);
}

/// A source whose `len_now` always reports `long` while its bytes are
/// shorter: a filesystem whose length and contents disagree.
struct LongerThanItReads<'a> {
    bytes: &'a [u8],
    long: u64,
}

impl super::io::ReadAt for LongerThanItReads<'_> {
    fn len_now(&self) -> std::io::Result<u64> {
        Ok(self.long)
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        self.bytes.read_exact_at(buf, offset)
    }
}

// §4.2 "Errors and the length": a read inside the length meets end of file
// on every attempt, and the length read again after each short read equals
// the attempt's own. After the restart cap the open reports the read error;
// it neither returns a log nor `Evicted`.
#[test]
fn a_length_the_file_never_holds_reports_the_read_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    let e = w.end() as usize;
    w.commit(&[add_source(2)]).unwrap();
    drop(w);
    let full = std::fs::read(&path).unwrap();
    let r = LongerThanItReads {
        bytes: &full[..e],
        long: full.len() as u64,
    };
    let (res, counts) = log::open_counting(&r, "inconsistent");
    assert!(
        matches!(&res, Err(Error::Message(m)) if m.contains("unexpected end of file")),
        "{res:?}"
    );
    assert_eq!(counts.restarts, log::RESTARTS as u64 + 1);
}

/// A source whose length is `long` when each attempt reads it and `short`
/// when it is read again inside the attempt: a writer that truncates the
/// file back during every attempt, such as `append`'s cleanup after a
/// failed write that the caller keeps retrying. The first `len_now` call
/// is the header's.
struct ShrinksDuringEachAttempt<'a> {
    bytes: &'a [u8],
    long: u64,
    short: u64,
    calls: std::cell::Cell<u32>,
}

impl super::io::ReadAt for ShrinksDuringEachAttempt<'_> {
    fn len_now(&self) -> std::io::Result<u64> {
        let n = self.calls.get();
        self.calls.set(n + 1);
        Ok(if n == 0 || n % 2 == 1 {
            self.long
        } else {
            self.short
        })
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        self.bytes.read_exact_at(buf, offset)
    }
}

// §4.2 "Errors and the length": every attempt reads short because the file
// was truncated during it, and the length after the short read is always
// the same. The file changed during each attempt, so the open ends in
// `Evicted`, which is retryable; it does not report the read error.
#[test]
fn a_file_truncated_during_every_attempt_is_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    let e = w.end() as usize;
    w.commit(&[add_source(2)]).unwrap();
    drop(w);
    let full = std::fs::read(&path).unwrap();
    let r = ShrinksDuringEachAttempt {
        bytes: &full[..e],
        long: (e + (full.len() - e) / 2) as u64,
        short: e as u64,
        calls: std::cell::Cell::new(0),
    };
    let (res, counts) = log::open_counting(&r, "shrinking");
    assert!(matches!(res, Err(Error::Evicted { .. })), "{res:?}");
    assert_eq!(counts.restarts, log::RESTARTS as u64 + 1);
}

// The same for the search bound: every attempt exceeds it, and the length
// read again afterwards differs from the attempt's own. The file changed
// during each attempt, so the open ends in `Evicted`, not `Corrupt`.
#[test]
fn a_search_bound_error_during_every_attempt_on_a_changing_file_is_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = nested_records(&archive_path(&dir), 64, 4 << 20);
    let total = bytes.len() as u64;
    let r = ShrinksDuringEachAttempt {
        bytes: &bytes,
        long: total - 8,
        short: total - 16,
        calls: std::cell::Cell::new(0),
    };
    let (res, counts) = log::open_counting(&r, "shrinking");
    assert!(matches!(res, Err(Error::Evicted { .. })), "{res:?}");
    assert_eq!(counts.restarts, log::RESTARTS as u64 + 1);
}

/// A source whose `len_now` returns the scripted lengths in order (the
/// last one repeats) over fixed bytes.
struct ScriptedLengths<'a> {
    bytes: &'a [u8],
    lens: Vec<u64>,
    calls: std::cell::Cell<usize>,
}

impl super::io::ReadAt for ScriptedLengths<'_> {
    fn len_now(&self) -> std::io::Result<u64> {
        let n = self.calls.get();
        self.calls.set(n + 1);
        Ok(self.lens[n.min(self.lens.len() - 1)])
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        self.bytes.read_exact_at(buf, offset)
    }
}

// The read error is reported only when the last two attempts both read
// short with the file's length equal to the attempt's own. Here the third
// attempt's file changed during it (length `b`, then `a`) and the fourth
// read short on an unchanged `a`: the two compare by their lengths alone
// as equal, but the third proves a writer was active, so the open ends in
// `Evicted`.
#[test]
fn a_short_read_after_a_changed_attempt_is_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    let e = w.end() as usize;
    w.commit(&[add_source(2)]).unwrap();
    drop(w);
    let full = std::fs::read(&path).unwrap();
    let a = (e + (full.len() - e) / 2) as u64;
    let b = full.len() as u64;
    // header; then (attempt length, length after the short read) x 4.
    let lens = vec![a, b, a, b, a, b, a, a, a];
    let r = ScriptedLengths {
        bytes: &full[..e],
        lens,
        calls: std::cell::Cell::new(0),
    };
    let (res, counts) = log::open_counting(&r, "scripted");
    assert!(matches!(res, Err(Error::Evicted { .. })), "{res:?}");
    assert_eq!(counts.restarts, log::RESTARTS as u64 + 1);
}

// §4.2 step 6 under the same writer: each attempt reads a length that
// holds a record still being appended, the forward read stops before it,
// and by the time the length is read again the failed append was
// truncated back. Every attempt is a changed attempt, so the open ends in
// `Evicted`, not `Corrupt`.
#[test]
fn a_log_ending_early_during_every_attempt_on_a_changing_file_is_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    let e = w.end() as usize;
    w.commit(&[add_source(2)]).unwrap();
    drop(w);
    let mut full = std::fs::read(&path).unwrap();
    // The second record does not check yet: its tail is not written.
    let n = full.len();
    full[n - 8..].fill(0);
    let r = ShrinksDuringEachAttempt {
        bytes: &full,
        long: n as u64,
        short: e as u64,
        calls: std::cell::Cell::new(0),
    };
    let (res, counts) = log::open_counting(&r, "step6");
    assert!(matches!(res, Err(Error::Evicted { .. })), "{res:?}");
    assert_eq!(counts.restarts, log::RESTARTS as u64 + 1);
}

// A changed attempt from the error rules (here the search bound, with the
// length moving to `n + 64` during the third attempt) followed by a short
// read on that unchanged length: the two compare by length alone as equal,
// but the third proves a writer was active, so the open ends in `Evicted`
// rather than reporting the read error.
#[test]
fn a_short_read_after_a_changed_error_attempt_is_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = nested_records(&archive_path(&dir), 64, 4 << 20);
    let n = bytes.len() as u64;
    // header; then (attempt length, length read again) x 4.
    let lens = vec![
        n - 8,
        n - 8,
        n - 16,
        n - 8,
        n - 16,
        n - 8,
        n + 64,
        n + 64,
        n + 64,
    ];
    let r = ScriptedLengths {
        bytes: &bytes,
        lens,
        calls: std::cell::Cell::new(0),
    };
    let (res, counts) = log::open_counting(&r, "scripted");
    assert!(matches!(res, Err(Error::Evicted { .. })), "{res:?}");
    assert_eq!(counts.restarts, log::RESTARTS as u64 + 1);
}

// §4.2 "Restarts": a record the newest index lists in `LiveRecords` that
// does not check, in a file a writer keeps appending to. Each attempt reads
// a length holding one more record, so the attempts' lengths all differ,
// and the length does not change during an attempt; the second attempt to
// restart on the same damaged record reports it as `Corrupt`, naming its
// offset, rather than `Evicted` at the restart limit.
#[test]
fn a_damaged_live_record_in_a_growing_file_is_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
        rows(1, 1, &[1]),
    ])
    .unwrap();
    let live_at = w.catalog().live_records().into_iter().next().unwrap();
    w.write_index().unwrap();
    let mut ends = Vec::new();
    for ts in 2..8 {
        w.commit(&[rows(1, 1, &[ts])]).unwrap();
        ends.push(w.end());
    }
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[(live_at + HEAD_LEN) as usize] ^= 0x01;
    // The header's read, then one length per attempt, one record longer
    // each time. Each attempt reads its length twice: at its start, and
    // again when it restarts on the damaged record, to check that no writer
    // punched it during the attempt.
    let mut lens = vec![ends[0]];
    lens.extend(ends.iter().flat_map(|&e| [e, e]));
    let r = ScriptedLengths {
        bytes: &bytes,
        lens,
        calls: std::cell::Cell::new(0),
    };
    let (res, counts) = log::open_counting(&r, "growing");
    match res {
        Err(Error::Corrupt { detail, .. }) => {
            assert!(detail.contains(&format!("offset {live_at}")), "{detail}")
        }
        other => panic!("expected Corrupt, got {other:?}"),
    }
    assert_eq!(counts.restarts, 2);
}

// As above, but the writer's append lands during each attempt: the attempt
// reads one length, restarts on the damaged record, and reads the next
// record's end when it checks whether the length moved. The record was not
// punched (no 512-byte-aligned block of it reads all zeros), so the moved
// length does not make the attempt a changed one, and the open reports the
// record as `Corrupt` rather than `Evicted` at the restart limit.
#[test]
fn a_damaged_live_record_in_a_file_growing_during_each_attempt_is_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
        rows(1, 1, &[1]),
    ])
    .unwrap();
    let live_at = w.catalog().live_records().into_iter().next().unwrap();
    w.write_index().unwrap();
    let mut ends = Vec::new();
    for ts in 2..9 {
        w.commit(&[rows(1, 1, &[ts])]).unwrap();
        ends.push(w.end());
    }
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[(live_at + HEAD_LEN) as usize] ^= 0x01;
    // The header's read, then per attempt its length and the next record's
    // end.
    let mut lens = vec![ends[0]];
    lens.extend(ends.windows(2).flat_map(|p| [p[0], p[1]]));
    let r = ScriptedLengths {
        bytes: &bytes,
        lens,
        calls: std::cell::Cell::new(0),
    };
    let (res, counts) = log::open_counting(&r, "growing");
    match res {
        Err(Error::Corrupt { detail, .. }) => {
            assert!(detail.contains(&format!("offset {live_at}")), "{detail}")
        }
        other => panic!("expected Corrupt, got {other:?}"),
    }
    assert_eq!(counts.restarts, 2);
}

// The same, with the damage in the record's `body_len` and the zeros a
// writer keeps ahead of its log after the last record. The length the
// damaged head gives reaches those zeros; the check for a punched record
// reads only up to the newest index, so the record still reads as damaged
// in place and the open reports `Corrupt`.
#[test]
fn a_damaged_length_field_in_a_file_growing_during_each_attempt_is_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
        rows(1, 1, &[1]),
    ])
    .unwrap();
    let live_at = w.catalog().live_records().into_iter().next().unwrap();
    w.write_index().unwrap();
    let mut ends = Vec::new();
    for ts in 2..9 {
        w.commit(&[rows(1, 1, &[ts])]).unwrap();
        ends.push(w.end());
    }
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    // The high byte of `body_len`, the head's last field.
    bytes[(live_at + HEAD_LEN - 1) as usize] ^= 0x01;
    bytes.resize(bytes.len() + 8192, 0);
    let mut lens = vec![ends[0]];
    lens.extend(ends.windows(2).flat_map(|p| [p[0], p[1] + 8192]));
    let r = ScriptedLengths {
        bytes: &bytes,
        lens,
        calls: std::cell::Cell::new(0),
    };
    let (res, counts) = log::open_counting(&r, "growing");
    match res {
        Err(Error::Corrupt { detail, .. }) => {
            assert!(detail.contains(&format!("offset {live_at}")), "{detail}")
        }
        other => panic!("expected Corrupt, got {other:?}"),
    }
    assert_eq!(counts.restarts, 2);
}

// A file whose record `big` has a meta of several KiB, followed by an
// index and then commits (`index_after`), or by commits only, with the
// bytes of `big` that a punch of a run starting before it and ending after
// it zeros: `[round_up(at, bs), round_down(end, bs))`, for the smallest
// block size `bs` that keeps its head whole. Its head and the partial
// blocks at its two ends survive, so only the check of the range inside
// its extent finds the zeros. An open reads one length for
// the header, then one per attempt and the next record's end when it
// restarts. Returns the result, the restart count and `big`'s offset.
fn open_with_a_punched_meta_block(index_after: bool) -> (crate::error::Result<()>, u64, u64) {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
    ])
    .unwrap();
    if !index_after {
        w.write_index().unwrap();
    }
    let ts: Vec<i64> = (1..=300).collect();
    w.commit(&[rows(1, 1, &ts)]).unwrap();
    if index_after {
        w.write_index().unwrap();
    }
    let mut ends = Vec::new();
    for t in 301..308 {
        w.commit(&[rows(1, 1, &[t])]).unwrap();
        ends.push(w.end());
    }
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    let big = records(&bytes)
        .into_iter()
        .max_by_key(|f| f.layout.meta_crc_at)
        .unwrap();
    let (at, end) = (big.offset, big.end());
    // The smallest block size whose punch keeps the head whole.
    let bs = (9..=20)
        .map(|k| 1u64 << k)
        .find(|bs| at.div_ceil(*bs) * bs >= at + HEAD_LEN)
        .unwrap();
    let (p, q) = (at.div_ceil(bs) * bs, end / bs * bs);
    assert!(p < q && q < end, "{at}..{end}, block {bs}");
    bytes[p as usize..q as usize].fill(0);
    let mut lens = vec![ends[0]];
    lens.extend(ends.windows(2).flat_map(|p| [p[0], p[1]]));
    let r = ScriptedLengths {
        bytes: &bytes,
        lens,
        calls: std::cell::Cell::new(0),
    };
    let (res, counts) = log::open_counting(&r, "punched");
    (res.map(|_| ()), counts.restarts, big.offset)
}

// §4.2 "Restarts": a record the newest index lists in `LiveRecords`, with
// its head intact and the whole blocks inside it zeroed, in a
// file whose length moves during each attempt, reads as punched: no
// attempt names it, and the open gives `Evicted` at the restart limit.
// Mutation checked by hand: cutting the extent at the record's own offset,
// rather than at the index, gives `Corrupt`, and so does dropping the
// check of the range inside the extent.
#[test]
fn a_live_record_punched_after_its_head_in_a_file_growing_during_each_attempt_is_evicted() {
    let (res, restarts, _) = open_with_a_punched_meta_block(true);
    assert!(matches!(res, Err(Error::Evicted { .. })), "{res:?}");
    assert_eq!(restarts, log::RESTARTS as u64 + 1);
}

// The same for the record at the end of the log that later records of the
// log follow. Mutation checked by hand: cutting the extent at the record's
// own offset, rather than at the later record, gives `Corrupt`.
#[test]
fn a_record_at_the_log_end_punched_after_its_head_in_a_file_growing_during_each_attempt_is_evicted()
{
    let (res, restarts, _) = open_with_a_punched_meta_block(false);
    assert!(matches!(res, Err(Error::Evicted { .. })), "{res:?}");
    assert_eq!(restarts, log::RESTARTS as u64 + 1);
}

// §4.2 "Restarts", §10.3: a punch of 512-byte blocks that ends inside the
// head of a record the newest index lists, in a file whose length moves
// during each attempt. The record before it is a catalog commit longer
// than a block, so the zeroed block lies in the two records alone. The
// head's `sync` is zeroed and its other fields are not, so only the check
// of the block holding the record's first byte finds the punch; the open
// gives `Evicted` at the restart limit. Mutation checked by hand: dropping
// that check gives `Corrupt` naming the record.
#[test]
fn a_live_record_whose_head_a_punch_ends_inside_in_a_file_growing_during_each_attempt_is_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
    ])
    .unwrap();
    // Catalog commits of more than a block, one byte of metadata longer
    // each time, until the next record's head crosses a 512-byte boundary.
    let mut id = 2;
    let mut prev = w.end();
    while w.end() < 1024 || w.end() % 512 <= 512 - HEAD_LEN {
        prev = w.end();
        let mut src = add_source(id);
        if let Op::AddSource(a) = &mut src {
            a.metadata
                .insert("pad".into(), "x".repeat(600 + id as usize));
        }
        w.commit(&[src]).unwrap();
        id += 1;
    }
    let at = w.end();
    w.commit(&[rows(1, 1, &[1, 2, 3])]).unwrap();
    assert!(w.catalog().live_records().contains(&at));
    w.write_index().unwrap();
    let mut ends = Vec::new();
    for t in 4..12 {
        w.commit(&[rows(1, 1, &[t])]).unwrap();
        ends.push(w.end());
    }
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    let block = at / 512 * 512;
    assert!(prev < block && at < block + 512 && block + 512 < at + HEAD_LEN);
    bytes[block as usize..(block + 512) as usize].fill(0);
    let mut lens = vec![ends[0]];
    lens.extend(ends.windows(2).flat_map(|p| [p[0], p[1]]));
    let r = ScriptedLengths {
        bytes: &bytes,
        lens,
        calls: std::cell::Cell::new(0),
    };
    let (res, counts) = log::open_counting(&r, "punched");
    assert!(matches!(res, Err(Error::Evicted { .. })), "{res:?}");
    assert_eq!(counts.restarts, log::RESTARTS as u64 + 1);
}

// §4.2 "Restarts": a damaged commit whose rows hold runs of zeros longer
// than a block, listed by the newest index, in a file whose length moves
// during each attempt. Each row is 2 KiB of zeros with a nonzero byte at
// each end, so many 512-byte blocks inside the commit read all zeros, and
// no punch of whole blocks leaves that shape. The open reports the record
// as `Corrupt` after two restarts. Mutation checked by hand: reading any
// all-zero 512-byte block of the extent as a punch, as `may_be_punched`
// did before, gives `Evicted`.
#[test]
fn a_damaged_commit_whose_rows_hold_zero_runs_in_a_file_growing_during_each_attempt_is_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
    ])
    .unwrap();
    let at = w.end();
    let row = |ts: i64| {
        let mut row = vec![0u8; 2048];
        row[0] = 1;
        row[2047] = 1;
        WalRowOp {
            stream_id: 1,
            ts,
            wall_offset: 7,
            row,
        }
    };
    w.commit(&[Op::WalRows {
        source_id: 1,
        rows: (1..=20).map(row).collect(),
    }])
    .unwrap();
    assert!(w.catalog().live_records().contains(&at));
    w.write_index().unwrap();
    let mut ends = Vec::new();
    for t in 21..29 {
        w.commit(&[rows(1, 1, &[t])]).unwrap();
        ends.push(w.end());
    }
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    let f = records(&bytes)
        .into_iter()
        .find(|f| f.offset == at)
        .unwrap();
    let zero_blocks = (at.div_ceil(512)..f.end() / 512)
        .filter(|b| {
            bytes[(b * 512) as usize..((b + 1) * 512) as usize]
                .iter()
                .all(|&x| x == 0)
        })
        .count();
    assert!(zero_blocks >= 20, "{zero_blocks}");
    bytes[(at + HEAD_LEN) as usize] ^= 0x01;
    let mut lens = vec![ends[0]];
    lens.extend(ends.windows(2).flat_map(|p| [p[0], p[1]]));
    let r = ScriptedLengths {
        bytes: &bytes,
        lens,
        calls: std::cell::Cell::new(0),
    };
    let (res, counts) = log::open_counting(&r, "zero runs");
    match res {
        Err(Error::Corrupt { detail, .. }) => {
            assert!(detail.contains(&format!("offset {at}")), "{detail}")
        }
        other => panic!("expected Corrupt, got {other:?}"),
    }
    assert_eq!(counts.restarts, 2);
}

/// A file whose length stays at `len` while the log in it grows: what a
/// writer that extends the file ahead of its log (§10.1) leaves between
/// two extensions. `images[k]` is the file after the writer's `k`th
/// append. Every second `len_now` call, the header's first, moves reads to
/// the next image, so each attempt reads one image throughout and the next
/// attempt the image after it.
struct GrowingInZeros {
    images: Vec<Vec<u8>>,
    len: u64,
    calls: std::cell::Cell<usize>,
}

impl super::io::ReadAt for GrowingInZeros {
    fn len_now(&self) -> std::io::Result<u64> {
        self.calls.set(self.calls.get() + 1);
        Ok(self.len)
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        let i = (self.calls.get().saturating_sub(1) / 2).min(self.images.len() - 1);
        self.images[i][..].read_exact_at(buf, offset)
    }
}

// A file with a flipped byte in one record's meta, appended to inside one
// length as `GrowingInZeros` describes: the record the newest index lists
// in `LiveRecords` (`live`), or the commit after the newest index, which
// later commits of the log follow. Returns the result, the restart count
// and the damaged record's offset.
fn open_appended_inside_one_length(live: bool) -> (crate::error::Result<()>, u64, u64) {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
        rows(1, 1, &[1]),
    ])
    .unwrap();
    let live_at = w.catalog().live_records().into_iter().next().unwrap();
    w.write_index().unwrap();
    let after_index = w.end();
    w.commit(&[rows(1, 1, &[2])]).unwrap();
    let mut ends = Vec::new();
    for ts in 3..12 {
        w.commit(&[rows(1, 1, &[ts])]).unwrap();
        ends.push(w.end());
    }
    drop(w);
    let mut bytes = std::fs::read(&path).unwrap();
    let at = if live { live_at } else { after_index };
    bytes[(at + HEAD_LEN) as usize] ^= 0x01;
    let len = (bytes.len() as u64 + 8192).div_ceil(4096) * 4096;
    let images = ends
        .iter()
        .map(|&e| {
            let mut image = bytes[..e as usize].to_vec();
            image.resize(len as usize, 0);
            image
        })
        .collect();
    let r = GrowingInZeros {
        images,
        len,
        calls: std::cell::Cell::new(0),
    };
    let (res, counts) = log::open_counting(&r, "inside one length");
    (res.map(|_| ()), counts.restarts, at)
}

// §4.2 "Restarts": a damaged record the newest index lists, in a file a
// writer appends to inside one length. Every attempt reads the same
// length, which does not change during the attempt either, and a log that
// ends one record later than the previous attempt's. The second attempt to
// restart on the record reports it as `Corrupt`. Mutation checked by hand:
// comparing the attempts by length alone, as open did before, gives
// `Evicted` at the restart limit.
#[test]
fn a_damaged_live_record_in_a_file_appended_to_inside_one_length_is_corrupt() {
    let (res, restarts, at) = open_appended_inside_one_length(true);
    match res {
        Err(Error::Corrupt { detail, .. }) => {
            assert!(detail.contains(&format!("offset {at}")), "{detail}")
        }
        other => panic!("expected Corrupt, got {other:?}"),
    }
    assert_eq!(restarts, 2);
}

// The same for a damaged record at the end of the newest index's log that
// later records of the log follow: each attempt's last candidate is the
// newest of them, one record later each time.
#[test]
fn a_damaged_record_at_the_log_end_in_a_file_appended_to_inside_one_length_is_corrupt() {
    let (res, restarts, at) = open_appended_inside_one_length(false);
    match res {
        Err(Error::Corrupt { detail, .. }) => {
            assert!(detail.contains(&format!("offset {at}")), "{detail}")
        }
        other => panic!("expected Corrupt, got {other:?}"),
    }
    assert_eq!(restarts, 2);
}

// §4.2 "Restarts", §10.3: every record a punch of whole blocks zeroed
// part of reads as one a punch could have left, for each run of
// consecutive records a punch could free and blocks of 512 and 4096
// bytes, including punches that start or end inside a record's head. A
// record damaged in place, in its meta or in its length, does not, even
// with zeros after the log.
#[test]
fn a_record_a_punch_zeroed_part_of_reads_as_punched_and_a_damaged_one_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    let mut spans = Vec::new();
    let mut start = w.end();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
    ])
    .unwrap();
    spans.push((start, w.end()));
    for i in 0..40i64 {
        start = w.end();
        let n = 1 + (i * 37 % 61);
        let ts: Vec<i64> = (0..n).map(|t| i * 100 + t + 1).collect();
        w.commit(&[rows(1, 1, &ts)]).unwrap();
        spans.push((start, w.end()));
    }
    drop(w);
    let bytes = std::fs::read(&path).unwrap();
    let len = bytes.len() as u64;
    let (mut ends_in_head, mut starts_in_head, mut cases) = (0, 0, 0);
    for bs in [512u64, 4096] {
        for i in 0..spans.len() {
            for j in i..spans.len() {
                let (p, q) = (spans[i].0.div_ceil(bs) * bs, spans[j].1 / bs * bs);
                if p >= q {
                    continue;
                }
                let mut image = bytes.clone();
                image[p as usize..q as usize].fill(0);
                for &(at, end) in &spans[i..=j] {
                    if q <= at || end <= p {
                        continue;
                    }
                    cases += 1;
                    ends_in_head += usize::from(at < q && q < at + HEAD_LEN);
                    starts_in_head += usize::from(at < p && p < at + HEAD_LEN);
                    assert!(
                        log::may_be_punched_at(&image[..], at, end, len).unwrap(),
                        "block {bs}, punch {p}..{q}, record {at}..{end}"
                    );
                }
            }
        }
    }
    assert!(
        ends_in_head > 0 && starts_in_head > 0,
        "{ends_in_head} {starts_in_head}"
    );
    assert!(cases > 1000, "{cases}");
    // Damaged in place, with 8 KiB of zeros after the log.
    let mut padded = bytes.clone();
    padded.resize(bytes.len() + 8192, 0);
    let now = padded.len() as u64;
    for &(at, end) in &spans {
        for flip in [at + HEAD_LEN, at + HEAD_LEN - 1] {
            let mut image = padded.clone();
            image[flip as usize] ^= 0x01;
            assert!(
                !log::may_be_punched_at(&image[..], at, end, now).unwrap(),
                "record {at}..{end}, byte {flip}"
            );
        }
    }
    // A file cut to a length that ends inside the largest record, 50 bytes
    // before its end and not on a 512-byte boundary, with the damage a run
    // of zeros from the last boundary up to that length: less than a
    // block, so not what a punch leaves.
    let &(at, end) = spans.iter().max_by_key(|&&(a, e)| e - a).unwrap();
    let now = end - 50;
    let from = now / 512 * 512;
    assert!(at + HEAD_LEN < from && from < now, "{at}..{end}");
    let mut image = bytes.clone();
    image[from as usize..now as usize].fill(0);
    assert!(!log::may_be_punched_at(&image[..now as usize], at, end, now).unwrap());
}

/// §10.6: the check just before the rename. Another file renamed over the
/// path after the rebase's copy started is not replaced: `finish_rebase`
/// refuses, and the file at the path is the one renamed there.
#[cfg(unix)]
#[test]
fn a_rebase_does_not_rename_over_a_file_renamed_to_the_path_during_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let w = LogWriter::create(&path, Faults::none()).unwrap();
    let held = w.file_clone().unwrap();
    let mut nw = LogWriter::create_rebase(&path, w.header(), Faults::none()).unwrap();
    let other = dir.path().join("b");
    std::fs::write(&other, b"another file").unwrap();
    std::fs::rename(&other, &path).unwrap();
    match nw.finish_rebase(&path, false, Some(&held)) {
        Err(Error::Message(m)) => assert!(m.contains("no longer names"), "{m}"),
        other => panic!("finish_rebase over a replaced path: {other:?}"),
    }
    assert_eq!(std::fs::read(&path).unwrap(), b"another file");
}

/// §2.3, §10.6: a new file has generation 0, and each rebase writes the
/// replaced file's generation plus one, whatever the wall clock reads.
#[cfg(unix)]
#[test]
fn a_rebase_writes_the_replaced_files_generation_plus_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let w = LogWriter::create(&path, Faults::none()).unwrap();
    assert_eq!(w.header().generation, 0);
    let faults = Faults::none();
    faults.set_wall_ns(Some(w.header().created_wall_ns - 1_000_000_000));
    let nw = LogWriter::create_rebase(&path, w.header(), faults).unwrap();
    assert_eq!(nw.header().generation, 1);
    assert_eq!(nw.header().rebased_from, Some(w.header().file_uuid));
    assert!(nw.header().created_wall_ns < w.header().created_wall_ns);
    let nnw = {
        let _ = std::fs::remove_file(super::writer::rebase_path(&path));
        LogWriter::create_rebase(&path, nw.header(), Faults::none()).unwrap()
    };
    assert_eq!(nnw.header().generation, 2);
}

/// §10.6: a rebase of a file whose generation is `u64::MAX` is refused
/// before `<path>.dendro-rebase` is created.
#[cfg(unix)]
#[test]
fn a_rebase_at_the_largest_generation_is_refused_and_leaves_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    let w = LogWriter::create(&path, Faults::none()).unwrap();
    let mut from = w.header().clone();
    from.generation = u64::MAX;
    match LogWriter::create_rebase(&path, &from, Faults::none()) {
        Err(Error::Message(m)) => assert!(m.contains("generation"), "{m}"),
        other => panic!("a rebase at u64::MAX: {:?}", other.map(|_| ())),
    }
    assert!(!super::writer::rebase_path(&path).exists());
}

// §4.3: a writer marked `index_at_close_only` writes no `Index` between
// its create and its close. More than `INDEX_EVERY_BYTES` of commits would
// otherwise write one part way, which the closing `Index` makes dead.
#[test]
fn a_copy_writes_its_index_only_at_close() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none())
        .unwrap()
        .index_at_close_only();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
    ])
    .unwrap();
    let big = vec![7u8; 1 << 20];
    for ts in 0..20 {
        w.commit(&[Op::WalRows {
            source_id: 1,
            rows: vec![WalRowOp {
                stream_id: 1,
                ts,
                wall_offset: 7,
                row: big.clone(),
            }],
        }])
        .unwrap();
    }
    w.close().unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let kinds: Vec<u8> = records(&bytes).iter().map(|f| f.head.kind).collect();
    let mut want = vec![Kind::Header as u8, Kind::Index as u8];
    want.extend([Kind::Commit as u8; 21]);
    want.extend([Kind::Index as u8, Kind::Closed as u8]);
    assert_eq!(kinds, want);
}

// §4.4: a close after an `Index` that ends the log writes only `Closed`.
#[test]
fn a_create_then_close_writes_one_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    LogWriter::create(&path, Faults::none())
        .unwrap()
        .close()
        .unwrap();
    let kinds: Vec<u8> = records(&std::fs::read(&path).unwrap())
        .iter()
        .map(|f| f.head.kind)
        .collect();
    assert_eq!(
        kinds,
        [Kind::Header as u8, Kind::Index as u8, Kind::Closed as u8]
    );
}

#[test]
fn an_open_of_a_file_ending_in_an_index_closes_with_only_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    w.write_index().unwrap();
    let log_end = w.end() as usize;
    // No close: the log ends in the `Index`, as after a writer killed
    // after an index. The file may be longer than the log (§10.1).
    drop(w);
    let mut before = std::fs::read(&path).unwrap();
    before.truncate(log_end);

    LogWriter::open(&path, Faults::none())
        .unwrap()
        .close()
        .unwrap();
    // The close kept the file's length and zeros after its log (§4.4).
    let after = closed_log(&path);
    assert!(after.starts_with(&before));
    assert_eq!(records(&after).last().unwrap().end(), after.len() as u64);
    let added: Vec<u8> = records(&after)
        .iter()
        .skip(records(&before).len())
        .map(|f| f.head.kind)
        .collect();
    assert_eq!(added, [Kind::Closed as u8]);
}

// §4.4: a writer that opens a closed file and appends nothing leaves it as
// it was. A second `Index` would make the first dead, and punching it would
// leave a hole. One that commits closes with a new `Index` and `Closed`.
#[test]
fn a_session_that_appends_nothing_leaves_a_closed_file_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
    ])
    .unwrap();
    w.close().unwrap();
    let before = closed_log(&path);

    // The open truncates the zeros the close kept (§8.1); the close then
    // writes nothing.
    LogWriter::open(&path, Faults::none())
        .unwrap()
        .close()
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let mut w = LogWriter::open(&path, Faults::none()).unwrap();
    w.commit(&[Op::WalRows {
        source_id: 1,
        rows: vec![WalRowOp {
            stream_id: 1,
            ts: 1,
            wall_offset: 7,
            row: vec![1, 2, 3],
        }],
    }])
    .unwrap();
    w.close().unwrap();
    let kinds: Vec<u8> = records(&std::fs::read(&path).unwrap())
        .iter()
        .map(|f| f.head.kind)
        .collect();
    assert_eq!(
        kinds[kinds.len() - 3..],
        [Kind::Commit as u8, Kind::Index as u8, Kind::Closed as u8]
    );
}

// The copies the library makes through its own entry points write their
// index only at close: `snapshot_into` and `serialize` of more than
// `INDEX_EVERY_BYTES` hold one `Index` from the create and one before
// `Closed`.
#[test]
fn a_snapshot_and_serialize_of_more_than_16_mib_write_one_closing_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
    ])
    .unwrap();
    for ts in 0..20 {
        w.commit(&[Op::WalRows {
            source_id: 1,
            rows: vec![WalRowOp {
                stream_id: 1,
                ts,
                wall_offset: 7,
                row: vec![(ts % 251) as u8; 1 << 20],
            }],
        }])
        .unwrap();
    }
    w.close().unwrap();
    let ar = crate::archive::Archive::open(&path).unwrap();
    let dest = dir.path().join("snapshot.dendro");
    ar.snapshot_into(&dest).unwrap();
    for bytes in [std::fs::read(&dest).unwrap(), ar.serialize().unwrap()] {
        let kinds: Vec<u8> = records(&bytes).iter().map(|f| f.head.kind).collect();
        let indexes = kinds.iter().filter(|&&k| k == Kind::Index as u8).count();
        assert_eq!(indexes, 2, "{kinds:?}");
        assert_eq!(kinds[1], Kind::Index as u8);
        assert_eq!(
            kinds[kinds.len() - 2..],
            [Kind::Index as u8, Kind::Closed as u8]
        );
    }
}

// A rebase's copy writes no `Index` part way (§4.3): its only `Index` is
// the one that ends the rebase, however much it copies.
#[test]
fn a_rebase_of_more_than_16_mib_writes_one_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
    ])
    .unwrap();
    for ts in 0..20 {
        w.commit(&[Op::WalRows {
            source_id: 1,
            rows: vec![WalRowOp {
                stream_id: 1,
                ts,
                wall_offset: 7,
                row: vec![(ts % 251) as u8; 1 << 20],
            }],
        }])
        .unwrap();
    }
    w.close().unwrap();
    let mut db = crate::archive::ArchiveMut::open(&path).unwrap();
    db.rebase().unwrap();
    let bytes = std::fs::read(&path).unwrap();
    drop(db);
    let kinds: Vec<u8> = records(&bytes).iter().map(|f| f.head.kind).collect();
    let indexes = kinds.iter().filter(|&&k| k == Kind::Index as u8).count();
    assert_eq!(indexes, 1, "{kinds:?}");
    assert_eq!(kinds.last(), Some(&(Kind::Index as u8)), "{kinds:?}");
}

/// A closed archive with 20 MiB of rows in one stream and enough other
/// streams that its `Index` spans several blocks, so punching a dead copy
/// of it would leave a hole.
fn closed_archive_with_a_large_index(path: &Path) {
    let mut w = LogWriter::create(path, Faults::none()).unwrap();
    let mut ops = vec![add_source(1)];
    ops.extend((1..=4000).map(|stream_id| Op::DefineStream {
        source_id: 1,
        stream_id,
        name: format!("a-stream-name-long-enough-to-take-space-{stream_id}"),
    }));
    w.commit(&ops).unwrap();
    for ts in 0..20 {
        w.commit(&[Op::WalRows {
            source_id: 1,
            rows: vec![WalRowOp {
                stream_id: 1,
                ts,
                wall_offset: 7,
                row: vec![(ts % 251) as u8; 1 << 20],
            }],
        }])
        .unwrap();
    }
    w.close().unwrap();
}

// A close after `ArchiveMut::rebase` that added nothing writes only
// `Closed` (§4.4): the rebase's `Index` already covers the log, and a
// second one would make it dead and its whole blocks punched, leaving a
// hole about one `Index` long.
#[cfg(unix)]
#[test]
fn a_close_after_a_rebase_that_added_nothing_writes_only_closed_and_leaves_no_hole() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    closed_archive_with_a_large_index(&path);
    let mut db = crate::archive::ArchiveMut::open(&path).unwrap();
    db.rebase().unwrap();
    drop(db);

    let bytes = closed_log(&path);
    let opened = open(&bytes[..], "rebased").unwrap();
    let m = std::fs::metadata(&path).unwrap();
    assert!(
        opened.newest_index_len >= 4 * m.blksize(),
        "the Index spans whole blocks a punch would free"
    );
    // The close punched the zeros after the log (§4.4), so the log's end
    // stands for the apparent size here.
    let (apparent, allocated) = (opened.end, m.blocks() * 512);
    assert!(
        allocated + m.blksize() >= apparent,
        "log {apparent}, allocated {allocated}"
    );

    let kinds: Vec<u8> = records(&bytes).iter().map(|f| f.head.kind).collect();
    assert_eq!(
        kinds[kinds.len() - 2..],
        [Kind::Index as u8, Kind::Closed as u8],
        "{kinds:?}"
    );
    let indexes = kinds.iter().filter(|&&k| k == Kind::Index as u8).count();
    assert_eq!(indexes, 1, "{kinds:?}");
    assert_eq!(opened.end, bytes.len() as u64);
}

// A close after a rebase and an append writes an `Index` of the appended
// record, then `Closed`. The rebase's `Index` is then dead and punched, so
// the records are read from the commit after it, not from the header.
#[test]
fn a_close_after_a_rebase_and_an_append_writes_an_index_and_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    closed_archive_with_a_large_index(&path);
    let mut db = crate::archive::ArchiveMut::open(&path).unwrap();
    db.rebase().unwrap();
    let rebased = records(&std::fs::read(&path).unwrap());
    let rebase_index = rebased.last().unwrap();
    assert_eq!(rebase_index.head.kind, Kind::Index as u8);
    db.put_document("note", "n", "v1", r#"{"after":"rebase"}"#)
        .unwrap();
    drop(db);

    let bytes = closed_log(&path);
    let len = bytes.len() as u64;
    let opened = open(&bytes[..], "closed").unwrap();
    assert_eq!(opened.last_kind, Kind::Closed as u8);
    let mut appended = Vec::new();
    let mut at = rebase_index.end();
    while at < opened.newest_index {
        let f = read_framed(&bytes[..], at, len).unwrap().unwrap();
        appended.push(f.head.kind);
        at = f.end();
    }
    assert_eq!(at, opened.newest_index);
    assert_eq!(
        appended.first(),
        Some(&(Kind::Commit as u8)),
        "{appended:?}"
    );
    assert!(!appended.contains(&(Kind::Index as u8)), "{appended:?}");
    let index = read_framed(&bytes[..], at, len).unwrap().unwrap();
    assert_eq!(index.head.kind, Kind::Index as u8);
    let closed = read_framed(&bytes[..], index.end(), len).unwrap().unwrap();
    assert_eq!(closed.head.kind, Kind::Closed as u8);
    assert_eq!(closed.end(), len);
    let db = crate::archive::Archive::open(&path).unwrap();
    assert_eq!(db.documents("note").unwrap().len(), 1);
}

// A handle that opened a closed file and whose only commit failed, with
// the cleanup of its bytes failing too, zeros them at close and leaves the
// log as it was, at the length the failed commit reached (§4.4, §10.1).
// The zeros ahead of the log are turned off, so the failed commit's write
// is what moves the length.
#[test]
fn a_close_after_a_failed_commit_on_a_closed_file_zeros_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    w.close().unwrap();
    let faults = Faults::none();
    let before_bytes = closed_log(&path);
    let mut w = LogWriter::open(&path, faults.clone()).unwrap();
    w.stop_preallocating();
    let before = w.catalog().clone();
    // The commit's write lands; its sync and the zeroing after it fail.
    faults.set(Some(Fault::FailFrom {
        at: faults.count() + 2,
    }));
    assert!(w.commit(&[add_source(2)]).is_err());
    faults.set(None);
    let failed_len = file_len(&path);
    assert!(failed_len > before_bytes.len() as u64);
    w.close().unwrap();
    assert_eq!(
        file_len(&path),
        failed_len,
        "the close took the length down"
    );
    let bytes = closed_log(&path);
    let kinds: Vec<u8> = records(&bytes).iter().map(|f| f.head.kind).collect();
    assert_eq!(
        kinds[kinds.len() - 2..],
        [Kind::Index as u8, Kind::Closed as u8],
        "{kinds:?}"
    );
    assert_eq!(log::open_path(&path).unwrap().catalog, before);
    assert_eq!(bytes, before_bytes);
}

// `finish_rebase` ends the copy's index-at-close-only mode (§4.3): the
// handle that continues on the rebased file writes `Index` records at the
// usual cadence again.
#[cfg(unix)]
#[test]
fn a_rebased_handle_writes_indexes_at_the_usual_cadence() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let w = LogWriter::create(&path, Faults::none()).unwrap();
    let held = w.file_clone().unwrap();
    let mut nw = LogWriter::create_rebase(&path, w.header(), Faults::none()).unwrap();
    nw.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
    ])
    .unwrap();
    nw.finish_rebase(&path, false, Some(&held)).unwrap();
    drop(w);
    let rebased_end = records(&std::fs::read(&path).unwrap())
        .last()
        .unwrap()
        .end();
    for ts in 0..20 {
        nw.commit(&[Op::WalRows {
            source_id: 1,
            rows: vec![WalRowOp {
                stream_id: 1,
                ts,
                wall_offset: 7,
                row: vec![(ts % 251) as u8; 1 << 20],
            }],
        }])
        .unwrap();
    }
    let bytes = std::fs::read(&path).unwrap();
    let after: Vec<u8> = records(&bytes)
        .iter()
        .filter(|f| f.offset >= rebased_end)
        .map(|f| f.head.kind)
        .collect();
    assert!(after.contains(&(Kind::Index as u8)), "{after:?}");
    nw.close().unwrap();
}

/// A writer on `path` with one source and one stream.
fn one_stream(path: &Path, faults: Faults) -> LogWriter {
    let mut w = LogWriter::create(path, faults).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
    ])
    .unwrap();
    w
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

// §10.1: a live writer keeps the file longer than its log, so a commit
// inside the zeros it wrote overwrites them and the file's length does not
// change: the commit's sync commits no change of size.
#[test]
fn commits_inside_the_extended_range_leave_the_file_length_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = one_stream(&path, Faults::none());
    let len = file_len(&path);
    assert!(len > w.end(), "the file is longer than its log");
    // A multiple of the chunk plus the handle's offset, below a block.
    assert!(len % super::space::EXTEND_CHUNK < 4096, "{len}");
    for ts in 0..200 {
        let before = w.end();
        w.commit(&[rows(1, 1, &[ts])]).unwrap();
        assert!(w.end() > before);
        assert_eq!(file_len(&path), len, "commit {ts} changed the length");
    }
    // The zeros after the log read as no record.
    let bytes = std::fs::read(&path).unwrap();
    assert!(bytes[w.end() as usize..].iter().all(|&b| b == 0));
    assert_eq!(records(&bytes).last().unwrap().end(), w.end());
    assert_eq!(log::open_path(&path).unwrap().end, w.end());
}

// §10.1: an append that crosses the length extends again, to the next
// multiple of the chunk past it.
#[test]
fn an_append_past_the_length_extends_to_the_next_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = one_stream(&path, Faults::none());
    let chunk = super::space::EXTEND_CHUNK;
    let big = vec![7u8; (chunk + 4096) as usize];
    w.commit(&[Op::WalRows {
        source_id: 1,
        rows: vec![WalRowOp {
            stream_id: 1,
            ts: 1,
            wall_offset: 0,
            row: big,
        }],
    }])
    .unwrap();
    let next = w.end().div_ceil(chunk) * chunk;
    let len = file_len(&path);
    assert!(next < len && len < next + 4096, "{len} {next}");
}

// §10.5: the bound on the file's length past its log counts from the
// furthest byte of a record written, a failed append's included. A failed
// append has already written its zeros when its sync fails, and the
// cleanup after the failure zeros the record and keeps that length
// (§10.1).
#[test]
fn the_length_bound_counts_a_failed_appends_record() {
    let chunk = super::space::EXTEND_CHUNK;
    let block = 4096;
    let salt = 4088;
    // The record's length, from the same commit in another file.
    let big = || {
        [Op::WalRows {
            source_id: 1,
            rows: vec![WalRowOp {
                stream_id: 1,
                ts: 1,
                wall_offset: 0,
                row: vec![7u8; (16 << 20) - 512],
            }],
        }]
    };
    let dir = tempfile::tempdir().unwrap();
    let record_len = {
        let path = dir.path().join("probe.dendro");
        let mut w = one_stream(&path, Faults::none());
        let e = w.end();
        w.commit(&big()).unwrap();
        w.end() - e
    };
    let path = archive_path(&dir);
    let faults = Faults::none();
    faults.set_len_salt(Some(salt));
    let mut w = one_stream(&path, faults.clone());
    let end0 = w.end();
    // The record ends just past a multiple of 8 MiB, so its zeros reach
    // almost 8 MiB past it, plus the salt.
    let furthest = end0 + record_len;
    assert!(
        furthest > 2 * chunk && furthest < 2 * chunk + 4088 - 8,
        "{furthest}"
    );
    // A commit whose sync fails: the write is the append's first counted
    // call, the sync its second.
    faults.set(Some(Fault::Fail {
        at: faults.count() + 2,
    }));
    w.commit(&big()).unwrap_err();
    faults.set(None);
    assert_eq!(w.end(), end0, "the failed commit is not in the log");
    w.commit(&[rows(1, 1, &[2])]).unwrap();
    let end = w.end();
    let len = file_len(&path);
    // Past what a bound counted from the log allows.
    assert!(len > end + chunk + 2 * block, "{end} {len}");
    // The length the failed append's zeros reached, kept.
    assert_eq!(len, furthest.div_ceil(chunk) * chunk + salt);
    // Inside the bound of §10.5: one failed append since the last append
    // that ended past the largest length and whose sync succeeded.
    assert!(len < furthest + chunk + block + block, "{furthest} {len}");
}

// §10.1: a failed write that moved the file's length is recorded, so the
// next extension goes past that length rather than back to it, and the
// cleanup keeps it. A short write crosses the length to exactly one block
// past it, which is where the next extension would go if the short
// write's length went unrecorded.
#[test]
fn a_failed_short_writes_length_does_not_come_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let faults = Faults::none();
    faults.set_len_salt(Some(4088));
    let mut w = one_stream(&path, faults.clone());
    let block = 4096;
    let end = w.end();
    let len = file_len(&path);
    let crossed = len + block;
    faults.set(Some(Fault::Short {
        at: faults.count() + 1,
        short: usize::try_from(crossed - end).unwrap(),
    }));
    w.commit(&[Op::WalRows {
        source_id: 1,
        rows: vec![WalRowOp {
            stream_id: 1,
            ts: 1,
            wall_offset: 0,
            row: vec![7u8; 9 << 20],
        }],
    }])
    .unwrap_err();
    faults.set(None);
    assert_eq!(w.end(), end);
    assert_eq!(file_len(&path), crossed, "the cleanup kept the length");
    let bytes = std::fs::read(&path).unwrap();
    assert!(
        bytes[end as usize..].iter().all(|&b| b == 0),
        "the cleanup zeroed the failed append"
    );
    w.commit(&[rows(1, 1, &[2])]).unwrap();
    assert_eq!(file_len(&path), crossed);
    // A record that crosses that length extends past it.
    let past = usize::try_from(crossed - w.end()).unwrap();
    w.commit(&[Op::WalRows {
        source_id: 1,
        rows: vec![WalRowOp {
            stream_id: 1,
            ts: 3,
            wall_offset: 0,
            row: vec![7u8; past],
        }],
    }])
    .unwrap();
    let after = file_len(&path);
    assert!(after > crossed + block, "{crossed} {after}");
}

// §10.1: when the zeros fail, a record's own write can end at a length the
// handle has had (here, one a failed short write reached, which the
// cleanup keeps). The writer punches nothing until the length passes
// every length it has had.
#[test]
fn a_record_that_ends_at_a_length_left_earlier_does_not_release_a_punch() {
    let dir = tempfile::tempdir().unwrap();
    // A file that ends at its log (the zeros fail) with dead records for
    // an index to punch: a source's labels, set again and again.
    let setup = |path: &Path| {
        let faults = Faults::none();
        faults.set_len_salt(Some(4088));
        faults.set_fail_allocate(true);
        let mut w = one_stream(path, faults.clone());
        for i in 0..16 {
            w.commit::<Vec<u8>>(&[Op::SetLabels {
                source_id: 1,
                labels: BTreeMap::from([("host".into(), format!("{i}{}", "x".repeat(8192)))]),
            }])
            .unwrap();
        }
        w.write_index().unwrap();
        (w, faults)
    };
    let more = || -> [Op<Vec<u8>>; 1] {
        [Op::SetLabels {
            source_id: 1,
            labels: BTreeMap::from([("host".into(), format!("y{}", "y".repeat(8192)))]),
        }]
    };
    // How far a commit and an index reach, from the same steps in another
    // file.
    let reach = {
        let (mut w, _) = setup(&dir.path().join("probe.dendro"));
        let e = w.end();
        w.commit(&more()).unwrap();
        w.write_index().unwrap();
        w.end() - e
    };
    let path = archive_path(&dir);
    let (mut w, faults) = setup(&path);
    let end = w.end();
    assert_eq!(file_len(&path), end, "the file ends at its log");
    // A write that lands exactly as far as the commit and index will.
    let left = end + reach;
    faults.set(Some(Fault::Short {
        at: faults.count() + 1,
        short: usize::try_from(reach).unwrap(),
    }));
    w.commit(&[Op::WalRows {
        source_id: 1,
        rows: vec![WalRowOp {
            stream_id: 1,
            ts: 1,
            wall_offset: 0,
            row: vec![7u8; 1 << 20],
        }],
    }])
    .unwrap_err();
    faults.set(None);
    assert_eq!(file_len(&path), left, "the cleanup kept the length");
    let before = w.space_report().unwrap().2.unwrap().punched_bytes;
    w.commit(&more()).unwrap();
    w.write_index().unwrap();
    assert_eq!(w.end(), left, "the index ends where the short write did");
    let after = w.space_report().unwrap().2.unwrap().punched_bytes;
    let len = file_len(&path);
    assert!(
        after == before || len > left,
        "punched {before} -> {after} at length {len}, a length left at {left}"
    );
    // The index's held punch grew the file past that length instead
    // (§10.1, "A full volume"), and then punched.
    assert!(
        len > left && after > before,
        "{before} {after} {len} {left}"
    );
}

// §11.2: an in-memory archive models a short write as a file does: the
// write lands its first bytes and fails, the cleanup cuts them, and the
// log ends where it did.
#[test]
fn an_in_memory_short_write_fails_its_commit() {
    let faults = Faults::none();
    let mut w = LogWriter::create_in_memory("<m>", faults.clone()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
    ])
    .unwrap();
    let end = w.end();
    faults.set(Some(Fault::Short {
        at: faults.count() + 1,
        short: 100,
    }));
    w.commit(&[rows(1, 1, &[1, 2, 3])]).unwrap_err();
    faults.set(None);
    assert_eq!(w.end(), end);
    w.commit(&[rows(1, 1, &[4])]).unwrap();
    let end2 = w.end();
    let bytes = w.into_memory().unwrap();
    assert_eq!(bytes.len() as u64, end2);
    assert_eq!(log::open(&bytes, "<m>").unwrap().end, end2);
}

// §10.1, §4.2 step 6: every `Index` moves the file's length after its bytes
// are written, even when it fits inside the zeros, so a reader that read
// the length before the index sees it change before anything is punched.
#[test]
fn an_index_moves_the_file_length() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = one_stream(&path, Faults::none());
    let before = file_len(&path);
    w.write_index().unwrap();
    assert!(w.end() < before, "the index fits inside the zeros");
    let after = file_len(&path);
    assert!(after > before, "{before} {after}");
    // A commit after it leaves the length alone again.
    w.commit(&[rows(1, 1, &[1])]).unwrap();
    assert_eq!(file_len(&path), after);
}

// §4.4, §10.1: close keeps the file's length. The zeros after `Closed`
// stay, punched, so the file takes the space of its log. The next writer's
// open truncates them, and a session that appends nothing leaves the log.
#[cfg(unix)]
#[test]
fn a_close_keeps_the_length_and_punches_the_zeros() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = one_stream(&path, Faults::none());
    w.commit(&[rows(1, 1, &[1, 2])]).unwrap();
    let len = file_len(&path);
    assert!(len > w.end());
    w.close().unwrap();
    assert!(file_len(&path) >= len, "the close took the length down");
    let bytes = closed_log(&path);
    let last = records(&bytes).pop().unwrap();
    assert_eq!(last.head.kind, Kind::Closed as u8);
    assert_eq!(last.end(), bytes.len() as u64);
    let m = std::fs::metadata(&path).unwrap();
    let allocated = m.blocks() * 512;
    assert!(
        allocated <= (bytes.len() as u64).div_ceil(m.blksize()) * m.blksize() + m.blksize(),
        "log {}, allocated {allocated}: the zeros after it were not punched",
        bytes.len()
    );
    // A session that appends nothing to it leaves the log.
    LogWriter::open(&path, Faults::none())
        .unwrap()
        .close()
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

// §10.1: within a writing handle's life the file's length never
// decreases. Each test below takes one path that removes a failed write's
// bytes after the end of the log, on a handle that keeps the zeros ahead of
// it, and checks that the length stays and the bytes read as zeros. A
// truncate on any of these paths would take the length back to the end of
// the log, a length a reader may have read before a punch (§4.2 step 6).

/// A writer whose file is longer than its log, and that file's length.
fn keeping_writer(path: &Path, faults: Faults) -> (LogWriter, u64) {
    let mut w = one_stream(path, faults);
    w.commit(&[rows(1, 1, &[1])]).unwrap();
    let len = file_len(path);
    assert!(len > w.end() + (1 << 20), "zeros ahead of the log");
    (w, len)
}

/// The file at `path` is `len` bytes, and every byte after the log's end
/// `end` is zero.
fn assert_kept(path: &Path, len: u64, end: u64, what: &str) {
    assert_eq!(file_len(path), len, "{what} changed the length");
    let bytes = std::fs::read(path).unwrap();
    assert!(
        bytes[end as usize..].iter().all(|&b| b == 0),
        "{what} left a byte after the log that is not zero"
    );
}

/// A commit whose sync fails, and whose cleanup fails too when
/// `cleanup_fails`: the writer is left with the failed bytes to remove.
fn fail_a_commit(w: &mut LogWriter, faults: &Faults, cleanup_fails: bool) {
    let at = faults.count() + 2;
    faults.set(Some(if cleanup_fails {
        Fault::FailFrom { at }
    } else {
        Fault::Fail { at }
    }));
    w.commit(&[rows(1, 1, &[2])]).unwrap_err();
    faults.set(None);
}

#[test]
fn a_failed_commits_cleanup_keeps_the_length() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let faults = Faults::none();
    let (mut w, len) = keeping_writer(&path, faults.clone());
    let end = w.end();
    fail_a_commit(&mut w, &faults, false);
    assert_eq!(w.end(), end);
    assert_kept(&path, len, end, "the cleanup of a failed commit");
}

#[test]
fn the_next_append_retries_the_cleanup_and_keeps_the_length() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let faults = Faults::none();
    let (mut w, len) = keeping_writer(&path, faults.clone());
    let end = w.end();
    fail_a_commit(&mut w, &faults, true);
    assert_eq!(file_len(&path), len);
    w.commit(&[rows(1, 1, &[3])]).unwrap();
    assert_kept(&path, len, w.end(), "the next append's cleanup");
    assert!(w.end() > end);
}

#[test]
fn an_empty_commit_retries_the_cleanup_and_keeps_the_length() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let faults = Faults::none();
    let (mut w, len) = keeping_writer(&path, faults.clone());
    let end = w.end();
    fail_a_commit(&mut w, &faults, true);
    w.settle().unwrap();
    assert_kept(&path, len, end, "an empty commit's cleanup");
}

#[test]
fn the_idle_sync_check_retries_the_cleanup_and_keeps_the_length() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let faults = Faults::none();
    let (mut w, len) = keeping_writer(&path, faults.clone());
    let end = w.end();
    fail_a_commit(&mut w, &faults, true);
    w.sync_if_due().unwrap();
    assert_kept(&path, len, end, "the idle sync check's cleanup");
}

#[test]
fn a_failed_sync_markers_cleanup_keeps_the_length() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let faults = Faults::none();
    let (mut w, len) = keeping_writer(&path, faults.clone());
    w.mark_synced_commits();
    let end = w.end();
    // The commit's write, its sync, then the marker's write, which fails.
    faults.set(Some(Fault::Fail {
        at: faults.count() + 3,
    }));
    w.commit(&[rows(1, 1, &[2])]).unwrap();
    faults.set(None);
    assert!(w.end() > end);
    assert_kept(&path, len, w.end(), "the cleanup of a failed sync marker");
}

// §4.4, §10.1: close after a failed commit whose cleanup failed zeros its
// bytes and keeps the length.
#[test]
fn a_close_after_a_failed_cleanup_keeps_the_length() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let faults = Faults::none();
    let (mut w, _) = keeping_writer(&path, faults.clone());
    fail_a_commit(&mut w, &faults, true);
    let len = file_len(&path);
    w.close().unwrap();
    // The close's `Index` moves the length past every length the handle
    // has had (§10.1); the cleanup after `Closed` keeps it there.
    let after = file_len(&path);
    assert!(after > len, "{len} {after}");
    let end = log::open_path(&path).unwrap().end;
    assert_kept(&path, after, end, "the close");
}

// §4.3, §10.1: a copy that writes its index only at close (a conversion,
// a snapshot, a rebase before its rename) keeps no zeros ahead of its log:
// nothing reads it while it is written, and writing its bytes twice would
// slow it.
#[test]
fn a_copy_keeps_no_zeros_ahead_of_its_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, Faults::none())
        .unwrap()
        .index_at_close_only();
    for ts in 0..20 {
        let ops = if ts == 0 {
            vec![
                add_source(1),
                Op::DefineStream {
                    source_id: 1,
                    stream_id: 1,
                    name: "cpu".into(),
                },
            ]
        } else {
            vec![rows(1, 1, &[ts])]
        };
        w.commit(&ops).unwrap();
        assert_eq!(file_len(&path), w.end(), "commit {ts}");
    }
}

// §10.6: once a rebase renames its copy over the path, the handle is the
// live writer and keeps the file longer than its log like any other.
#[test]
fn a_rebased_handle_extends_ahead_of_its_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let w = one_stream(&path, Faults::none());
    let held = w.file_clone().unwrap();
    let mut nw = LogWriter::create_rebase(&path, w.header(), Faults::none()).unwrap();
    nw.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
    ])
    .unwrap();
    nw.finish_rebase(&path, false, Some(&held)).unwrap();
    drop(w);
    nw.commit(&[rows(1, 1, &[1])]).unwrap();
    let len = file_len(&path);
    assert!(len > nw.end(), "{len} {}", nw.end());
    nw.commit(&[rows(1, 1, &[2])]).unwrap();
    assert_eq!(file_len(&path), len);
    nw.close().unwrap();
    let log = closed_log(&path);
    assert_eq!(records(&log).last().unwrap().end(), log.len() as u64);
    assert!(file_len(&path) >= len, "the close took the length down");
}

// §8.4, §10.1: where preallocation is refused (a filesystem without
// `fallocate`, or off Linux and macOS), the rebase's copy appends without
// it, and once renamed over the path the handle keeps zeros ahead of its
// log like any other.
#[test]
fn a_rebased_handle_extends_ahead_where_preallocation_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let faults = Faults::none();
    faults.set_refuse_preallocation(true);
    let w = one_stream(&path, faults.clone());
    assert!(file_len(&path) > w.end(), "the first writer extends ahead");
    let held = w.file_clone().unwrap();
    let mut nw = LogWriter::create_rebase(&path, w.header(), faults.clone()).unwrap();
    nw.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
    ])
    .unwrap();
    let st = nw.space_report().unwrap().2.unwrap();
    assert!(st.counts.preallocations_refused > 0, "{st:?}");
    nw.finish_rebase(&path, false, Some(&held)).unwrap();
    drop(w);
    nw.commit(&[rows(1, 1, &[1])]).unwrap();
    let len = file_len(&path);
    assert!(len > nw.end(), "{len} {}", nw.end());
    nw.commit(&[rows(1, 1, &[2])]).unwrap();
    assert_eq!(file_len(&path), len);
}

// A rebase's copy is not synced commit by commit: `finish_rebase` syncs
// it once, before the rename (§10.6 step 3), and the handle syncs each
// commit again from then on.
#[test]
fn a_rebase_syncs_its_copy_once_before_the_rename() {
    for closing in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = archive_path(&dir);
        let faults = Faults::none();
        let w = one_stream(&path, faults.clone());
        let held = w.file_clone().unwrap();
        let syncs = |from: usize| {
            faults.calls()[from..]
                .iter()
                .filter(|&&c| c == FaultPoint::Sync)
                .count()
        };
        let from = faults.calls().len();
        let mut nw = LogWriter::create_rebase(&path, w.header(), faults.clone()).unwrap();
        nw.commit(&[
            add_source(1),
            Op::DefineStream {
                source_id: 1,
                stream_id: 1,
                name: "cpu".into(),
            },
        ])
        .unwrap();
        for ts in 0..10 {
            nw.commit(&[rows(1, 1, &[ts])]).unwrap();
        }
        assert_eq!(syncs(from), 0, "the copy's commits are not synced");
        let at = faults.calls().len();
        let synced = faults.syncs().len();
        nw.finish_rebase(&path, closing, Some(&held)).unwrap();
        let calls = faults.calls()[at..].to_vec();
        let rename = calls.iter().position(|&c| c == FaultPoint::Rename).unwrap();
        assert_eq!(
            calls[..rename]
                .iter()
                .filter(|&&c| c == FaultPoint::Sync)
                .count(),
            1,
            "closing {closing}: {calls:?}"
        );
        // That sync takes the copy out of the drive's cache too (§7).
        assert_eq!(
            faults.syncs()[synced..].first(),
            Some(&Durability::Full),
            "closing {closing}"
        );
        drop(w);
        if !closing {
            let at = faults.calls().len();
            nw.commit(&[rows(1, 1, &[10])]).unwrap();
            assert_eq!(syncs(at), 1, "a commit after the rename is synced");
        }
    }
}

/// What a killed writer can leave after its log, in the zeros it kept
/// ahead of it (§2.4, §10.1).
#[derive(Debug, Clone, Copy)]
enum Past {
    /// Only zeros.
    Zeros,
    /// The first part of the next record, the rest still zeros.
    PartOfNext,
    /// A whole record of the log from before, as bytes left by a write
    /// that a power loss half undid.
    OldRecord,
}

// §2.4, §4.2, §8.1: a killed writer's file is longer than its log. A
// reader finds the log through the zeros and whatever else lies after
// it, an image in memory too (§12.4); the next writer truncates what lies
// after the log, appends, and keeps only zeros after its own log.
#[test]
fn a_killed_writers_bytes_past_the_log_are_not_part_of_it() {
    for past in [Past::Zeros, Past::PartOfNext, Past::OldRecord] {
        let dir = tempfile::tempdir().unwrap();
        let path = archive_path(&dir);
        let mut w = one_stream(&path, Faults::none());
        for ts in 0..5 {
            w.commit(&[rows(1, 1, &[ts])]).unwrap();
        }
        let end = w.end();
        let catalog = w.catalog().clone();
        // Killed: no close.
        drop(w);
        let mut bytes = std::fs::read(&path).unwrap();
        assert!(bytes.len() as u64 > end, "{past:?}");
        let recs = records(&bytes);
        let last = recs.last().unwrap().clone();
        match past {
            Past::Zeros => {}
            Past::PartOfNext => {
                // The next record, as the writer would have framed it, cut
                // after its head and a few bytes.
                let (meta, body) = super::ops::encode_commit(&[rows(1, 1, &[99])]);
                let next = encode(
                    Kind::Commit as u8,
                    last.head.number + 1,
                    last.head.index_offset,
                    &meta,
                    &body,
                );
                let cut = HEAD_LEN as usize + 8;
                bytes[end as usize..end as usize + cut].copy_from_slice(&next[..cut]);
            }
            Past::OldRecord => {
                // A copy of an earlier record of this log, 4 KiB past the end.
                let old = &recs[recs.len() - 3];
                let src = bytes[old.offset as usize..old.end() as usize].to_vec();
                let at = end as usize + 4096;
                bytes[at..at + src.len()].copy_from_slice(&src);
            }
        }
        std::fs::write(&path, &bytes).unwrap();
        let opened = log::open_path(&path).unwrap();
        assert_eq!(opened.end, end, "{past:?}");
        assert_eq!(opened.catalog, catalog, "{past:?}");
        let image = log::open(&bytes, "image").unwrap();
        assert_eq!(image.end, end, "{past:?}");

        let mut w = LogWriter::open(&path, Faults::none()).unwrap();
        assert_eq!(w.end(), end, "{past:?}");
        w.commit(&[rows(1, 1, &[100])]).unwrap();
        let end2 = w.end();
        drop(w);
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes[end2 as usize..].iter().all(|&b| b == 0),
            "{past:?}: only zeros follow the new writer's log"
        );
        let opened = log::open_path(&path).unwrap();
        assert_eq!(opened.end, end2, "{past:?}");
        assert!(
            opened.catalog.sources[&1].streams[&1]
                .live
                .contains_key(&100),
            "{past:?}"
        );
    }
}

// §8.1: the open's truncate alone removes what a killed writer left after
// its log. With the release of preallocated blocks failing (it also cuts
// the file to the log), the file is its log once the open returns, and
// only zeros follow the new writer's log after a commit.
#[test]
fn an_open_whose_release_fails_still_truncates_a_killed_writers_tail() {
    for past in [Past::Zeros, Past::OldRecord] {
        let dir = tempfile::tempdir().unwrap();
        let path = archive_path(&dir);
        let mut w = one_stream(&path, Faults::none());
        for ts in 0..5 {
            w.commit(&[rows(1, 1, &[ts])]).unwrap();
        }
        let end = w.end();
        // Killed: no close.
        drop(w);
        let mut bytes = std::fs::read(&path).unwrap();
        assert!(bytes.len() as u64 > end, "{past:?}");
        if let Past::OldRecord = past {
            let recs = records(&bytes);
            let old = &recs[recs.len() - 3];
            let src = bytes[old.offset as usize..old.end() as usize].to_vec();
            let at = end as usize + 4096;
            bytes[at..at + src.len()].copy_from_slice(&src);
            std::fs::write(&path, &bytes).unwrap();
        }

        let faults = Faults::none();
        faults.set_fail_allocate(true);
        let mut w = LogWriter::open(&path, faults.clone()).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            end,
            "{past:?}: the open cut the file to its log"
        );
        faults.set_fail_allocate(false);
        w.commit(&[rows(1, 1, &[100])]).unwrap();
        let end2 = w.end();
        drop(w);
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes[end2 as usize..].iter().all(|&b| b == 0),
            "{past:?}: only zeros follow the new writer's log"
        );
        assert_eq!(log::open_path(&path).unwrap().end, end2, "{past:?}");
    }
}

// §8.1, §10.1: on a full volume, where a shrinking truncate fails until a
// punch frees a block (measured on APFS), a writer still opens a killed
// writer's file: it punches the whole blocks after the log, then
// truncates.
#[test]
fn an_open_on_a_full_volume_truncates_a_killed_writers_tail() {
    for past in [Past::Zeros, Past::OldRecord] {
        let dir = tempfile::tempdir().unwrap();
        let path = archive_path(&dir);
        let mut w = one_stream(&path, Faults::none());
        for ts in 0..5 {
            w.commit(&[rows(1, 1, &[ts])]).unwrap();
        }
        let end = w.end();
        // Killed: no close.
        drop(w);
        let mut bytes = std::fs::read(&path).unwrap();
        assert!(bytes.len() as u64 > end + 8192, "{past:?}");
        if let Past::OldRecord = past {
            let recs = records(&bytes);
            let old = &recs[recs.len() - 3];
            let src = bytes[old.offset as usize..old.end() as usize].to_vec();
            let at = end as usize;
            bytes[at..at + src.len()].copy_from_slice(&src);
            std::fs::write(&path, &bytes).unwrap();
        }

        let faults = Faults::none();
        faults.set_volume_full(true);
        let mut w = LogWriter::open(&path, faults.clone())
            .unwrap_or_else(|e| panic!("{past:?}: open on a full volume: {e}"));
        assert_eq!(w.end(), end, "{past:?}");
        assert_eq!(
            file_len(&path),
            end,
            "{past:?}: the open cut the file to its log"
        );
        w.commit(&[rows(1, 1, &[100])]).unwrap();
        let end2 = w.end();
        drop(w);
        assert_eq!(log::open_path(&path).unwrap().end, end2, "{past:?}");
    }
}

// §8.1, §10.1: on a full volume, a killed writer's file whose tail the
// open can neither truncate nor free by a punch: a length past the log but
// in no whole block after it, or whole blocks after the log that are holes
// already (as a writer's full-volume fallback leaves them), so the punch
// frees nothing. The open overwrites with zeros the allocated blocks after
// the log that are not zeros (no block is needed) and keeps the length. Readers then find
// the log's end, and so does the next open. The length did not move, so
// the open punches none of the dead records the killed writer left.
#[cfg(unix)]
#[test]
fn an_open_on_a_full_volume_keeps_a_tail_it_cannot_cut_as_zeros() {
    use std::os::unix::fs::FileExt;
    // `Some(n)`: the length is n bytes past the log. `None`: the killed
    // writer's length, its whole blocks after the log punched.
    for (past, extra) in [
        (Past::Zeros, Some(8u64)),
        (Past::PartOfNext, Some(8)),
        (Past::PartOfNext, Some(120)),
        (Past::Zeros, None),
        (Past::PartOfNext, None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = archive_path(&dir);
        let mut w = one_stream(&path, Faults::none());
        // Records that are dead once an index follows, left unpunched.
        w.stop_punching();
        for i in 0..16 {
            w.commit::<Vec<u8>>(&[Op::SetLabels {
                source_id: 1,
                labels: BTreeMap::from([("host".into(), format!("{i}{}", "x".repeat(8192)))]),
            }])
            .unwrap();
        }
        w.write_index().unwrap();
        for ts in 0..5 {
            w.commit(&[rows(1, 1, &[ts])]).unwrap();
        }
        // The next record's first bytes, as a killed writer left them.
        let next = {
            let before = std::fs::read(&path).unwrap();
            let end = w.end();
            w.commit(&[rows(1, 1, &[99])]).unwrap();
            let after = std::fs::read(&path).unwrap();
            assert_eq!(before[..end as usize], after[..end as usize]);
            (end, after[end as usize..w.end() as usize].to_vec())
        };
        let (end, rec) = next;
        drop(w);
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let len = match extra {
            Some(n) => {
                // Cut to a length in no whole block past the log.
                let len = end + n;
                assert!(
                    len / 4096 * 4096 <= end.div_ceil(4096) * 4096,
                    "{end} {len}"
                );
                f.set_len(len).unwrap();
                len
            }
            None => file_len(&path),
        };
        let tail = match past {
            Past::PartOfNext => rec[..rec.len() - 8].to_vec(),
            _ => vec![0; 8],
        };
        let n = tail.len().min((len - end) as usize);
        f.write_all_at(&tail[..n], end).unwrap();
        // The rest of the next record, which the killed writer had not
        // written.
        let rest = (rec.len() - n).min((len - end) as usize - n);
        f.write_all_at(&vec![0; rest], end + n as u64).unwrap();
        f.sync_all().unwrap();
        if extra.is_none() {
            let (lo, hi) = (end.div_ceil(4096) * 4096, len / 4096 * 4096);
            assert!(hi > lo, "{end} {len}");
            assert_eq!(
                super::sys::punch(
                    &super::sys::os(f.try_clone().unwrap()),
                    &Faults::none(),
                    lo,
                    hi - lo
                ),
                super::sys::SpaceCall::Done
            );
            f.sync_all().unwrap();
            assert!(
                super::sys::data_from_os(&f, lo).unwrap() >= hi,
                "{past:?}: the whole blocks after the log are holes"
            );
        }
        drop(f);

        let faults = Faults::none();
        faults.set_volume_full(true);
        let w = LogWriter::open(&path, faults.clone())
            .unwrap_or_else(|e| panic!("{past:?} {extra:?}: open on a full volume: {e}"));
        assert_eq!(w.end(), end, "{past:?} {extra:?}");
        // Kept, except in the (PartOfNext, None) case when the test runs on
        // APFS (macOS's own volume, not full): after the open writes the
        // block before the hole and syncs, the first block after it reads
        // as data again. The extension's full-volume fallback then punches
        // it, which the model takes as space freed, and grows the file
        // (§10.1): the length moves past, which also lets the open punch.
        // On a full APFS disk image this case's open fails instead, at that
        // sync, with `ENOSPC` (§10.1); the model's syncs do not fail.
        let kept = file_len(&path);
        assert!(kept >= len, "{past:?} {extra:?}: {kept} {len}");
        if extra.is_some() {
            assert_eq!(kept, len, "{past:?} {extra:?}: the length is kept");
        }
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes[end as usize..].iter().all(|&b| b == 0),
            "{past:?} {extra:?}: zeros after the log"
        );
        assert_eq!(
            log::open_path(&path).unwrap().end,
            end,
            "{past:?} {extra:?}"
        );
        let st = w.space_report().unwrap().2.unwrap();
        let punched = st.punched_bytes > 0;
        if kept == len {
            assert!(!punched, "{past:?} {extra:?}: {st:?}");
        }
        drop(w);
        // Space again: the next open cuts the file to its log, and punches
        // what the first did not.
        let mut w = LogWriter::open(&path, Faults::none()).unwrap();
        assert_eq!(w.end(), end, "{past:?} {extra:?}");
        assert_eq!(file_len(&path), end, "{past:?} {extra:?}");
        let st = w.space_report().unwrap().2.unwrap();
        assert!(
            punched || st.punched_bytes > 0,
            "{past:?} {extra:?}: {st:?}"
        );
        w.commit(&[rows(1, 1, &[100])]).unwrap();
        let end2 = w.end();
        drop(w);
        assert_eq!(
            log::open_path(&path).unwrap().end,
            end2,
            "{past:?} {extra:?}"
        );
    }
}

// §8.1, §10.1: a writer's open that has dead records to punch, on a file
// that ends at its log (so its truncate does not move the length), moves
// the length before it punches.
#[test]
fn an_open_that_punches_without_truncating_moves_the_length_first() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let faults = ends_at_log();
    let mut w = one_stream(&path, faults.clone());
    w.stop_punching();
    // Commits whose content is dead once an index follows: a source's
    // labels, set again and again.
    for i in 0..64 {
        w.commit::<Vec<u8>>(&[Op::SetLabels {
            source_id: 1,
            labels: BTreeMap::from([("host".into(), format!("{i}{}", "x".repeat(8192)))]),
        }])
        .unwrap();
    }
    w.write_index().unwrap();
    let end = w.end();
    drop(w);
    assert_eq!(file_len(&path), end, "the file ends at its log");
    let w = LogWriter::open(&path, Faults::none()).unwrap();
    assert_eq!(w.end(), end);
    assert!(file_len(&path) > end, "the open moved the length");
    let st = w.space_report().unwrap().2.unwrap();
    assert!(st.punched_bytes > 0, "{st:?}");
}

// §4.2 step 6: how often a reader's open restarts, and fails with
// `Evicted`, while a writer appends at a backfill's rate. Not a check: it
// prints what it measured. `DENDRO_OPEN_BENCH_MBPS` sets the write rate
// (default 200), `DENDRO_OPEN_BENCH_SECS` the duration (default 5), and
// `DENDRO_OPEN_BENCH_READ_US` a sleep before each of the open's reads
// (default 0), to stand for a slower disk or a larger catalog. Run
// with `cargo test --release --lib -- --ignored opens_under_a_backfill
// --nocapture`.
#[test]
#[ignore = "a measurement; prints its result"]
fn opens_under_a_backfill() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    let env = |k: &str, d: u64| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    let mbps = env("DENDRO_OPEN_BENCH_MBPS", 200);
    let secs = env("DENDRO_OPEN_BENCH_SECS", 5);
    let read_us = env("DENDRO_OPEN_BENCH_READ_US", 0);
    struct Slow(std::fs::File, Duration);
    impl super::io::ReadAt for Slow {
        fn len_now(&self) -> std::io::Result<u64> {
            self.0.len_now()
        }
        fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
            std::thread::sleep(self.1);
            self.0.read_exact_at(buf, offset)
        }
        fn data_from(&self, offset: u64) -> std::io::Result<u64> {
            self.0.data_from(offset)
        }
        fn block_size(&self) -> u64 {
            self.0.block_size()
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let faults = Faults::none();
    // `DENDRO_OPEN_BENCH_NO_EXTEND=1`: no zeros ahead of the log, as before
    // §10.1's rule, for a baseline.
    faults.set_no_extend(env("DENDRO_OPEN_BENCH_NO_EXTEND", 0) == 1);
    let mut w = one_stream(&path, faults);
    let done = Arc::new(AtomicBool::new(false));
    let reader = {
        let path = path.clone();
        let done = done.clone();
        std::thread::spawn(move || {
            let (mut opens, mut failed, mut restarted) = (0u64, 0u64, 0u64);
            let mut restarts = BTreeMap::<u64, u64>::new();
            let mut took = Vec::new();
            while !done.load(Ordering::Relaxed) {
                let t = Instant::now();
                let f = Slow(
                    std::fs::File::open(&path).unwrap(),
                    Duration::from_micros(read_us),
                );
                let (r, c) = log::open_counting(&f, "bench");
                took.push(t.elapsed());
                opens += 1;
                *restarts.entry(c.restarts).or_default() += 1;
                if c.restarts > 0 {
                    restarted += 1;
                }
                match r {
                    Ok(_) => {}
                    Err(Error::Evicted { .. }) => failed += 1,
                    Err(e) => panic!("{e}"),
                }
            }
            took.sort();
            (opens, restarted, failed, restarts, took)
        })
    };
    let commit = 256usize << 10;
    let per_sec = (mbps << 20) / commit as u64;
    let start = Instant::now();
    let mut n = 0u64;
    let mut indexes = 0u64;
    let mut index_at = w.newest_index();
    while start.elapsed() < Duration::from_secs(secs) {
        n += 1;
        w.commit(&[Op::WalRows {
            source_id: 1,
            rows: vec![WalRowOp {
                stream_id: 1,
                ts: n as i64,
                wall_offset: 0,
                row: vec![n as u8; commit],
            }],
        }])
        .unwrap();
        if w.newest_index() != index_at {
            index_at = w.newest_index();
            indexes += 1;
        }
        let due = start + Duration::from_secs_f64(n as f64 / per_sec as f64);
        if let Some(d) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    done.store(true, Ordering::Relaxed);
    let (opens, restarted, failed, restarts, took) = reader.join().unwrap();
    let q = |p: f64| took[((took.len() - 1) as f64 * p) as usize];
    println!(
        "wrote {:.0} MB/s for {elapsed:.1} s ({n} commits, {indexes} indexes, log {} MiB); \
         {opens} opens, {restarted} restarted, {failed} failed with Evicted; \
         restarts per open {restarts:?}; open time p50 {:?} p99 {:?} max {:?}",
        (n * commit as u64) as f64 / elapsed / 1e6,
        w.end() >> 20,
        q(0.5),
        q(0.99),
        q(1.0),
    );
}

/// A file whose `len_now` runs `hook` once, on its `nth` call, and `after`
/// on the call after that: a writer's steps at a chosen point of an open.
struct Hooked {
    file: std::fs::File,
    calls: std::cell::Cell<u32>,
    nth: u32,
    hook: std::cell::RefCell<Option<Box<dyn FnOnce()>>>,
    after: std::cell::RefCell<Option<Box<dyn FnOnce()>>>,
}

impl super::io::ReadAt for Hooked {
    fn len_now(&self) -> std::io::Result<u64> {
        self.calls.set(self.calls.get() + 1);
        let run = if self.calls.get() == self.nth {
            self.hook.borrow_mut().take()
        } else if self.calls.get() == self.nth + 1 {
            self.after.borrow_mut().take()
        } else {
            None
        };
        if let Some(h) = run {
            h();
        }
        self.file.len_now()
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        self.file.read_exact_at(buf, offset)
    }
    fn data_from(&self, offset: u64) -> std::io::Result<u64> {
        self.file.data_from(offset)
    }
    fn block_size(&self) -> u64 {
        self.file.block_size()
    }
}

// §4.2 step 6: an open that finds the log ending in the zeros a live writer
// keeps after it, while the writer appends a commit there and then an index
// that moves the length, takes the log it read without restarting: the
// commit at the log's end checks whole and is numbered next. Two controls
// restart: the same with one block of the commit's body zeroed, as a punch
// would leave it, and with a whole record numbered one past the next
// copied over the commit's start (put back before the restarted attempt
// reads the file).
#[derive(Debug, Clone, Copy, PartialEq)]
enum AtEnd {
    Next,
    Punched,
    NumberedPastNext,
}

#[cfg(unix)]
#[test]
fn an_open_takes_a_log_whose_next_record_was_written_during_it() {
    for at_end in [AtEnd::Next, AtEnd::Punched, AtEnd::NumberedPastNext] {
        let punched = at_end == AtEnd::Punched;
        let dir = tempfile::tempdir().unwrap();
        let path = archive_path(&dir);
        let mut w = one_stream(&path, Faults::none());
        w.commit(&[rows(1, 1, &[1])]).unwrap();
        let end = w.end();
        let len = file_len(&path);
        // The open's last read of the length is step 6's.
        let probe = Hooked {
            file: std::fs::File::open(&path).unwrap(),
            calls: std::cell::Cell::new(0),
            nth: 0,
            hook: std::cell::RefCell::new(None),
            after: std::cell::RefCell::new(None),
        };
        log::open_counting(&probe, "probe").0.unwrap();
        let w = std::rc::Rc::new(std::cell::RefCell::new(w));
        let hook_w = w.clone();
        let hook_path = path.clone();
        // The first commit's bytes, which the restarted attempt reads
        // back in place of the copy over them.
        let first = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let hook_first = first.clone();
        let after_path = path.clone();
        let f = Hooked {
            file: std::fs::File::open(&path).unwrap(),
            calls: std::cell::Cell::new(0),
            nth: probe.calls.get(),
            hook: std::cell::RefCell::new(Some(Box::new(move || {
                let mut w = hook_w.borrow_mut();
                w.commit(&[Op::WalRows {
                    source_id: 1,
                    rows: vec![WalRowOp {
                        stream_id: 1,
                        ts: 2,
                        wall_offset: 0,
                        row: vec![9u8; 64 << 10],
                    }],
                }])
                .unwrap();
                if at_end == AtEnd::NumberedPastNext {
                    // A smaller commit, numbered one past the first, copied
                    // over the first's start: whole, at the log's end, and
                    // not numbered next.
                    let at = w.end();
                    *hook_first.borrow_mut() =
                        std::fs::read(&hook_path).unwrap()[end as usize..at as usize].to_vec();
                    w.commit::<Vec<u8>>(&[Op::SetLabels {
                        source_id: 1,
                        labels: BTreeMap::from([("host".into(), "b".into())]),
                    }])
                    .unwrap();
                    let bytes = std::fs::read(&hook_path).unwrap();
                    let copy = &bytes[at as usize..w.end() as usize];
                    assert!(copy.len() < (64 << 10) as usize);
                    use std::os::unix::fs::FileExt;
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&hook_path)
                        .unwrap()
                        .write_all_at(copy, end)
                        .unwrap();
                }
                w.write_index().unwrap();
                if punched {
                    use std::os::unix::fs::FileExt;
                    let f = std::fs::OpenOptions::new()
                        .write(true)
                        .open(&hook_path)
                        .unwrap();
                    let at = (end + 8192) / 4096 * 4096;
                    f.write_all_at(&[0u8; 4096], at).unwrap();
                }
            }))),
            after: std::cell::RefCell::new(Some(Box::new(move || {
                use std::os::unix::fs::FileExt;
                let first = first.borrow();
                if !first.is_empty() {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&after_path)
                        .unwrap()
                        .write_all_at(&first, end)
                        .unwrap();
                }
            }))),
        };
        let (opened, counts) = log::open_counting(&f, "hooked");
        assert!(f.hook.borrow().is_none(), "the hook ran");
        assert!(file_len(&path) > len, "the index moved the length");
        let opened = opened.unwrap_or_else(|e| panic!("{at_end:?}: {e}"));
        if at_end == AtEnd::Next {
            assert_eq!(counts.restarts, 0, "{counts:?}");
            assert_eq!(opened.end, end);
        } else {
            assert!(counts.restarts > 0, "{at_end:?}: {counts:?}");
        }
        drop(w);
    }
}

/// The file `before` until the `swap_at`-th read that overlaps `at`, and
/// `after` from that read on: a writer that replaced the record at `at`
/// while an open was reading.
struct Swap<'a> {
    before: &'a [u8],
    after: &'a [u8],
    at: u64,
    reads_left: std::cell::Cell<u32>,
}

impl Swap<'_> {
    fn now(&self) -> &[u8] {
        if self.reads_left.get() == 0 {
            self.after
        } else {
            self.before
        }
    }
}

impl super::io::ReadAt for Swap<'_> {
    fn len_now(&self) -> std::io::Result<u64> {
        Ok(self.now().len() as u64)
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        let n = self.reads_left.get();
        if n > 0 && offset <= self.at && self.at < offset + buf.len() as u64 {
            self.reads_left.set(n - 1);
        }
        self.now().read_exact_at(buf, offset)
    }
}

// §4.2: a writer appends an `Index`, its sync fails, it truncates the
// index away and writes a sync marker (a `Commit` with no operations) at
// the same offset with the same number. An open whose walk framed the
// index and whose build frames the marker restarts and reads the marker's
// log; an open that read the record only before the swap, or only after
// it, reads that file's log. Each `swap_at` puts the replacement before a different read of the
// record's offset, so one of them falls between the walk and the build.
//
// Mutations checked by hand. `build` comparing only the record number of
// the frame it re-reads with the walk's, and taking a `chain[0]` that does
// not decode as an `Index` as unreachable (the code before this test),
// panics at "chain[0] is an index record". Either change alone passes:
// comparing number and kind with the `unreachable!` kept, or comparing
// only the number with the restart in place of the `unreachable!`.
#[test]
fn an_open_restarts_when_a_marker_replaces_the_index_it_walked() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, ends_at_log()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
        rows(1, 1, &[1, 2]),
    ])
    .unwrap();
    let at = w.end();
    let held = w.catalog().clone();
    w.write_index().unwrap();
    let mut with_index = std::fs::read(&path).unwrap();
    with_index.truncate(w.end() as usize);
    drop(w);

    let index = records(&with_index).pop().unwrap();
    assert_eq!(index.offset, at);
    assert_eq!(index.head.kind, Kind::Index as u8);
    let (meta, body) = super::ops::encode_commit::<Vec<u8>>(&[]);
    let mut with_marker = with_index[..at as usize].to_vec();
    with_marker.extend(encode(
        Kind::Commit as u8,
        index.head.number,
        index.head.index_offset,
        &meta,
        &body,
    ));
    assert_eq!(open(&with_marker[..], "marker").unwrap().catalog, held);

    let mut restarted = 0;
    for swap_at in 1..=8 {
        let racing = Swap {
            before: &with_index,
            after: &with_marker,
            at,
            reads_left: std::cell::Cell::new(swap_at),
        };
        let (opened, counts) = log::open_counting(&racing, "racing");
        let opened = opened.unwrap();
        if counts.restarts > 0 {
            restarted += 1;
            assert_eq!(
                opened.end,
                with_marker.len() as u64,
                "swap at read {swap_at}"
            );
        }
        assert_eq!(opened.catalog, held, "swap at read {swap_at}");
        // A swap after the build reads the index's log, the file's log
        // when the open read it.
        assert!(
            [with_index.len(), with_marker.len()].contains(&(opened.end as usize)),
            "swap at read {swap_at}: end {}",
            opened.end
        );
    }
    assert!(restarted > 0, "no swap fell between the walk and the build");
}

/// The file `images[0]` until the `swaps[0]`-th read that overlaps `at`,
/// then `images[1]` until `swaps[1]` more such reads, and so on: a writer
/// that replaced the record at `at` more than once while an open was
/// reading.
struct Swaps<'a> {
    images: Vec<&'a [u8]>,
    at: u64,
    swaps: Vec<u32>,
    current: std::cell::Cell<usize>,
    reads_left: std::cell::Cell<u32>,
}

impl<'a> Swaps<'a> {
    fn new(images: Vec<&'a [u8]>, at: u64, swaps: Vec<u32>) -> Self {
        assert_eq!(images.len(), swaps.len() + 1);
        let first = swaps[0];
        Swaps {
            images,
            at,
            swaps,
            current: std::cell::Cell::new(0),
            reads_left: std::cell::Cell::new(first),
        }
    }
}

impl super::io::ReadAt for Swaps<'_> {
    fn len_now(&self) -> std::io::Result<u64> {
        Ok(self.images[self.current.get()].len() as u64)
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        let i = self.current.get();
        if i < self.swaps.len() && offset <= self.at && self.at < offset + buf.len() as u64 {
            let n = self.reads_left.get() - 1;
            if n == 0 {
                self.current.set(i + 1);
                if let Some(&next) = self.swaps.get(i + 1) {
                    self.reads_left.set(next);
                }
            } else {
                self.reads_left.set(n);
            }
        }
        self.images[self.current.get()].read_exact_at(buf, offset)
    }
}

// §4.2: the record at one offset is replaced twice while an open reads: an
// `Index` whose sync failed by a sync marker with its number, and that
// marker, after its own append failed, by a commit with the same number and
// another length; or a marker by a commit and that commit by a longer one,
// each running past the length the attempt before it read; or a commit by a
// shorter commit and that by a marker. A record that checks but differs
// from the one the walk framed is a replacement, not damage, so two
// restarts in a row on that offset, with the file's length changed between
// them, do not make the open report a damaged record. Every pair of swap
// points opens to the log and catalog of one of the sequence's images, or
// of the log before `at`.
//
// Mutations checked by hand: restarting with the record's offset as
// damaged when the re-read frame checks but differs, or when it no longer
// checks, each fails a sequence with "does not check".
// Comparing only the number and kind of the re-read frame, not its end
// and `index_offset`, passes: the replacing commit `build` then reads is
// a record of the file at that moment, so no assertion here tells the two
// apart.
#[test]
fn an_open_restarts_when_one_offset_is_replaced_twice() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let mut w = LogWriter::create(&path, ends_at_log()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
        rows(1, 1, &[1, 2]),
    ])
    .unwrap();
    let at = w.end();
    w.write_index().unwrap();
    let mut with_index = std::fs::read(&path).unwrap();
    with_index.truncate(w.end() as usize);
    drop(w);

    let index = records(&with_index).pop().unwrap();
    assert_eq!(index.offset, at);
    let replace = |ops: &[Op<Vec<u8>>]| {
        let (meta, body) = super::ops::encode_commit(ops);
        let mut image = with_index[..at as usize].to_vec();
        image.extend(encode(
            Kind::Commit as u8,
            index.head.number,
            index.head.index_offset,
            &meta,
            &body,
        ));
        image
    };
    let with_marker = replace(&[]);
    let with_commit = replace(&[rows(1, 1, &[3, 4, 5])]);
    let with_longer = replace(&[rows(1, 1, &(3..=20).collect::<Vec<_>>())]);
    assert!(with_marker.len() < with_commit.len());
    assert!(with_commit.len() < with_longer.len());
    for image in [&with_marker, &with_commit, &with_longer] {
        let opened = open(&image[..], "replaced").unwrap();
        assert_eq!(opened.end, image.len() as u64);
    }
    // An `Index` replaced by a shorter marker, then by a longer commit; a
    // marker replaced by a commit, then by a longer commit, so that each
    // replacement runs past the length the attempt before it read; and a
    // commit replaced by a shorter commit, then by a marker, so that each
    // re-read is a record that checks and differs.
    let sequences: [[&[u8]; 3]; 3] = [
        [&with_index, &with_marker, &with_commit],
        [&with_marker, &with_commit, &with_longer],
        [&with_longer, &with_commit, &with_marker],
    ];
    for (n, images) in sequences.iter().enumerate() {
        let mut restarted = 0;
        for first in 1..=10 {
            for second in 1..=10 {
                let racing = Swaps::new(images.to_vec(), at, vec![first, second]);
                let (opened, counts) = log::open_counting(&racing, "racing");
                let opened = opened
                    .unwrap_or_else(|e| panic!("sequence {n}, swaps at {first}, {second}: {e}"));
                if counts.restarts > 1 {
                    restarted += 1;
                }
                // The log of one of the sequence's images, or the log before
                // `at`: the file between a failed append's truncate and the
                // record written in its place.
                let image = images
                    .iter()
                    .find(|i| i.len() as u64 == opened.end)
                    .map(|i| &i[..])
                    .unwrap_or(&with_index[..at as usize]);
                assert_eq!(
                    image.len() as u64,
                    opened.end,
                    "sequence {n}, swaps at {first}, {second}"
                );
                assert_eq!(
                    opened.catalog,
                    open(image, "image").unwrap().catalog,
                    "sequence {n}, swaps at {first}, {second}"
                );
            }
        }
        assert!(
            restarted > 0,
            "sequence {n}: no pair of swaps restarted twice"
        );
    }
}

/// A file whose log ends in commit A (rows at ts 1), the bytes of A's
/// image, and A's frame: the start of the lost-marker images below.
fn commit_a(path: &Path) -> (Vec<u8>, Framed) {
    let mut w = LogWriter::create(path, ends_at_log()).unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
        rows(1, 1, &[1]),
    ])
    .unwrap();
    let end = w.end() as usize;
    drop(w);
    let mut bytes = std::fs::read(path).unwrap();
    bytes.truncate(end);
    let a = records(&bytes).pop().unwrap();
    assert_eq!(a.head.kind, Kind::Commit as u8);
    assert_eq!(a.end(), bytes.len() as u64);
    (bytes, a)
}

/// The sync marker a writer appends after `a`, numbered one more.
fn marker_after(a: &Framed) -> Vec<u8> {
    let (meta, body) = super::ops::encode_commit::<Vec<u8>>(&[]);
    encode(
        Kind::Commit as u8,
        a.head.number + 1,
        a.head.index_offset,
        &meta,
        &body,
    )
}

/// A commit of rows at `ts`, numbered `number` and naming the index at
/// `index_offset`.
fn rows_commit(number: u64, index_offset: u64, ts: &[i64]) -> Vec<u8> {
    let (meta, body) = super::ops::encode_commit(&[rows(1, 1, ts)]);
    encode(Kind::Commit as u8, number, index_offset, &meta, &body)
}

/// The live row timestamps of stream 1 of source 1.
fn live_ts(c: &Catalog) -> Vec<i64> {
    c.sources[&1].streams[&1].live.keys().copied().collect()
}

// §2.4, "A lost sync marker": a sync marker is 64 bytes, and a commit with
// an operation is longer, so the gap a lost marker leaves cannot hold a
// record that changes state.
#[test]
fn a_marker_is_64_bytes_and_a_commit_with_an_operation_is_longer() {
    let dir = tempfile::tempdir().unwrap();
    let (_, a) = commit_a(&archive_path(&dir));
    assert_eq!(marker_after(&a).len() as u64, log::MARKER_LEN);
    let (meta, body) = super::ops::encode_commit::<Vec<u8>>(&[Op::Beat { beats: vec![] }]);
    let smallest = encode(Kind::Commit as u8, 1, 0, &meta, &body);
    assert!(
        smallest.len() as u64 > log::MARKER_LEN,
        "{}",
        smallest.len()
    );
}

// §2.4, "A lost sync marker": commit A, its marker lost (all zeros, or its
// head lost and its tail kept, as when it crosses a sector boundary and
// only its second sector reaches the disk), then commit B whole. The open
// keeps A and B and records the marker's offset.
#[test]
fn a_lost_marker_before_a_whole_commit_is_stepped_over() {
    let dir = tempfile::tempdir().unwrap();
    let (bytes, a) = commit_a(&archive_path(&dir));
    let marker = marker_after(&a);
    let mut head_lost = marker.clone();
    head_lost[..32].fill(0);
    let b = rows_commit(a.head.number + 2, a.head.index_offset, &[2]);
    for gap in [vec![0u8; 64], head_lost] {
        let mut image = bytes.clone();
        image.extend(&gap);
        image.extend(&b);
        let (opened, counts) = log::open_counting(&image[..], "lost");
        let opened = opened.unwrap();
        assert_eq!(counts.restarts, 0);
        assert_eq!(opened.end, image.len() as u64);
        assert_eq!(opened.last_number, a.head.number + 2);
        assert_eq!(live_ts(&opened.catalog), vec![1, 2]);
        assert_eq!(opened.lost_markers, vec![a.end()]);
        // A later commit after B, and B's own marker: the rule still
        // applies on the next open.
        let mut later = image.clone();
        later.extend(marker_after(&records_at(&image, a.end() + 64)));
        later.extend(rows_commit(a.head.number + 4, a.head.index_offset, &[3]));
        let opened = open(&later[..], "later").unwrap();
        assert_eq!(live_ts(&opened.catalog), vec![1, 2, 3]);
        assert_eq!(opened.lost_markers, vec![a.end()]);
    }
}

#[test]
fn a_writer_counts_lost_markers_as_dead_space_at_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let (bytes, a) = commit_a(&path);
    let mut head_lost = marker_after(&a);
    head_lost[..32].fill(0);
    for gap in [vec![0u8; 64], head_lost] {
        let mut image = bytes.clone();
        for n in 1..=2 {
            image.extend(&gap);
            image.extend(rows_commit(
                a.head.number + 2 * n,
                a.head.index_offset,
                &[n as i64 + 1],
            ));
            std::fs::write(&path, &image).unwrap();
            let w = crate::archive::ArchiveMut::open(&path).unwrap();
            assert_eq!(w.space_stats().unwrap().dead_bytes, n * log::MARKER_LEN);
        }
    }
}

// §10.2, §10.3, §10.7: a lost marker joins the punchable runs on both
// sides while their commits await an index. The index then makes those
// commits dead and punches the whole blocks, including the marker's block.
#[cfg(unix)]
#[test]
fn a_writer_punches_a_lost_marker_with_the_dead_commits_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let (mut bytes, first) = commit_a(&path);
    // Large row commits put whole blocks on both sides of the hole.
    let left_ts: Vec<i64> = (2..=2048).collect();
    let right_ts: Vec<i64> = (2049..=4096).collect();
    let left_at = bytes.len() as u64;
    bytes.extend(rows_commit(
        first.head.number + 1,
        first.head.index_offset,
        &left_ts,
    ));
    let left = records_at(&bytes, left_at);
    let mut head_lost = marker_after(&left);
    head_lost[..32].fill(0);
    let right = rows_commit(left.head.number + 2, left.head.index_offset, &right_ts);
    for gap in [vec![0u8; 64], head_lost] {
        let mut image = bytes.clone();
        image.extend(&gap);
        image.extend(&right);
        std::fs::write(&path, &image).unwrap();
        let mut w = crate::archive::ArchiveMut::open(&path).unwrap();
        let opened = w.space_stats().unwrap();
        assert_eq!(opened.dead_bytes, log::MARKER_LEN);
        assert_eq!(opened.punchable_bytes, 0);
        let block = opened.block_size;
        let hole_block = left.end() / block * block;
        assert!(hole_block >= left_at.div_ceil(block) * block);
        assert!(hole_block + block <= image.len() as u64 / block * block);
        assert!(left.end() + log::MARKER_LEN <= hole_block + block);
        assert!(image[hole_block as usize..(hole_block + block) as usize]
            .iter()
            .any(|&b| b != 0));

        w.commit_ops::<Vec<u8>>(&[Op::RetireRows {
            source_id: 1,
            stream_id: 1,
            through_ts: 4096,
        }])
        .unwrap();
        let awaiting = w.space_stats().unwrap();
        assert_eq!(awaiting.dead_bytes, log::MARKER_LEN);
        assert_eq!(awaiting.punched_bytes, opened.punched_bytes);
        assert_eq!(
            awaiting.awaiting_index_bytes,
            awaiting.log_bytes - first.offset - log::MARKER_LEN
        );
        assert_eq!(
            awaiting.punchable_bytes,
            awaiting.log_bytes / block * block - first.offset.div_ceil(block) * block,
            "the lost marker joins both awaiting runs"
        );

        // reclaim writes the newer index and runs its punches (§10.3).
        assert!(w.reclaim().unwrap() >= awaiting.punchable_bytes);
        let indexed = w.space_stats().unwrap();
        assert!(indexed.punched_bytes > awaiting.punched_bytes);
        assert_eq!(indexed.awaiting_index_bytes, 0);
        assert_eq!(indexed.punchable_bytes, 0);
        let f = std::fs::File::open(&path).unwrap();
        assert!(super::sys::data_from_os(&f, hole_block).unwrap() >= hole_block + block);
        let punched = std::fs::read(&path).unwrap();
        assert!(punched[hole_block as usize..(hole_block + block) as usize]
            .iter()
            .all(|&b| b == 0));
    }
}

/// The record at `at` in `bytes`.
fn records_at(bytes: &[u8], at: u64) -> Framed {
    read_framed(bytes, at, bytes.len() as u64).unwrap().unwrap()
}

// §2.4, "A lost sync marker": the final record after the gap is checked as
// any final record is, blobs included. B torn inside its body ends the log
// at A, with no marker recorded.
#[test]
fn a_torn_commit_after_a_lost_marker_ends_the_log_at_the_commit_before() {
    let dir = tempfile::tempdir().unwrap();
    let (bytes, a) = commit_a(&archive_path(&dir));
    let b = rows_commit(a.head.number + 2, a.head.index_offset, &[2]);
    let mut image = bytes.clone();
    image.extend([0u8; 64]);
    let b_at = image.len();
    image.extend(&b);
    let f = records_at(&image, b_at as u64);
    image[f.body_start() as usize] ^= 0xff;
    let opened = open(&image[..], "torn").unwrap();
    assert_eq!(opened.end, a.end());
    assert_eq!(live_ts(&opened.catalog), vec![1]);
    assert!(opened.lost_markers.is_empty());
}

/// Whether an open of `image` is `Corrupt`.
fn is_corrupt(image: &[u8]) -> bool {
    matches!(open(image, "image"), Err(Error::Corrupt { .. }))
}

// §2.4, "A lost sync marker": each image below differs from a lost marker
// in one condition, and the open does not read past the gap. All but the
// last stay `Corrupt`: a record of the log after one that does not check
// (§4.2, "The end of the log"). The last ends the log before the gap.
#[test]
fn a_gap_that_is_not_a_lost_marker_is_not_read_past() {
    let dir = tempfile::tempdir().unwrap();
    let (bytes, a) = commit_a(&archive_path(&dir));
    let (n, i) = (a.head.number, a.head.index_offset);
    let image = |prefix: &[u8], gap: usize, b: &[u8]| {
        let mut out = prefix.to_vec();
        out.extend(vec![0u8; gap]);
        out.extend(b);
        out
    };
    // The control: a lost marker opens.
    assert!(open(
        &image(&bytes, 64, &rows_commit(n + 2, i, &[2]))[..],
        "control"
    )
    .is_ok());
    // A gap of 72 bytes, the length of the shortest commit with an
    // operation, and of 56.
    assert!(is_corrupt(&image(&bytes, 72, &rows_commit(n + 2, i, &[2]))));
    assert!(is_corrupt(&image(&bytes, 56, &rows_commit(n + 2, i, &[2]))));
    // The record after the gap numbered three past the commit.
    assert!(is_corrupt(&image(&bytes, 64, &rows_commit(n + 3, i, &[2]))));
    // The record after the gap naming another index: an offset in the gap,
    // where an index punched under the open would lie.
    assert!(is_corrupt(&image(
        &bytes,
        64,
        &rows_commit(n + 2, a.end(), &[2])
    )));
    // A 64-byte gap after an empty commit: a kept marker, then a lost
    // record of 64 bytes.
    let mut with_marker = bytes.clone();
    with_marker.extend(marker_after(&a));
    assert!(is_corrupt(&image(
        &with_marker,
        64,
        &rows_commit(n + 3, i, &[2])
    )));

    // A 64-byte gap after an `Index`.
    let path = dir.path().join("index.dendro");
    let mut w = LogWriter::create(&path, ends_at_log()).unwrap();
    w.commit(&[add_source(1)]).unwrap();
    w.write_index().unwrap();
    let end = w.end() as usize;
    drop(w);
    let mut indexed = std::fs::read(&path).unwrap();
    indexed.truncate(end);
    let index = records(&indexed).pop().unwrap();
    assert_eq!(index.head.kind, Kind::Index as u8);
    let (meta, body) = super::ops::encode_commit::<Vec<u8>>(&[Op::DefineStream {
        source_id: 1,
        stream_id: 1,
        name: "cpu".into(),
    }]);
    // Numbered two past the index and naming the index's own
    // `index_offset`, as a record after a marker after a commit would: it
    // differs from a lost marker only in following an `Index`. It names an
    // older index than the log's, so it is not a later record of this log,
    // and the log ends at the index.
    let after = encode(
        Kind::Commit as u8,
        index.head.number + 2,
        index.head.index_offset,
        &meta,
        &body,
    );
    let opened = open(&image(&indexed, 64, &after)[..], "after an index").unwrap();
    assert_eq!(opened.end, index.end());
    assert!(opened.lost_markers.is_empty());
}

// §2.4, "A lost sync marker", and §12.1: a reader whose view ends at commit
// A takes the commits after lost markers on its next refresh.
#[test]
fn a_reader_refresh_steps_over_a_lost_marker() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    let (bytes, a) = commit_a(&path);
    std::fs::write(&path, &bytes).unwrap();
    let db = crate::archive::Archive::open(&path).unwrap();
    let ts = |db: &crate::archive::Archive| -> Vec<i64> {
        db.live_wal(1, "cpu")
            .unwrap()
            .iter()
            .map(|r| r.ts)
            .collect()
    };
    assert_eq!(ts(&db), vec![1]);
    // B after a lost marker after A, the view's last record, and C after a
    // lost marker after B, a record this refresh read.
    let mut image = bytes.clone();
    image.extend([0u8; 64]);
    image.extend(rows_commit(a.head.number + 2, a.head.index_offset, &[2]));
    image.extend([0u8; 64]);
    image.extend(rows_commit(a.head.number + 4, a.head.index_offset, &[3]));
    std::fs::write(&path, &image).unwrap();
    assert_eq!(ts(&db), vec![1, 2, 3]);
}

// §2.4, "A lost sync marker", and §4.2: a writer appends commit A's marker
// M and commit B over the zeros it keeps after its log while an open runs.
// The open can find nothing at M's offset and then find B. M is in the
// file, so the open reads the gap again after B checks and does not step
// over it: it returns the log ending at A or the one ending at B, with no
// lost marker. Each `swap_at` puts the append before a different read of
// B's offset, so one falls between the read of M's offset and B's.
#[test]
fn a_marker_appended_during_an_open_is_not_taken_for_a_lost_one() {
    let dir = tempfile::tempdir().unwrap();
    let (bytes, a) = commit_a(&archive_path(&dir));
    let b = rows_commit(a.head.number + 2, a.head.index_offset, &[2]);
    let mut after = bytes.clone();
    after.extend(marker_after(&a));
    after.extend(&b);
    after.extend([0u8; 4096]);
    let mut before = bytes.clone();
    before.resize(after.len(), 0);
    let mut stepped = 0;
    for swap_at in 1..=12 {
        let racing = Swap {
            before: &before,
            after: &after,
            at: a.end() + log::MARKER_LEN,
            reads_left: std::cell::Cell::new(swap_at),
        };
        let opened = open(&racing, "racing").unwrap();
        assert!(
            opened.lost_markers.is_empty(),
            "swap at read {swap_at}: {:?}",
            opened.lost_markers
        );
        let want: &[i64] = if opened.end == a.end() { &[1] } else { &[1, 2] };
        assert_eq!(live_ts(&opened.catalog), want, "swap at read {swap_at}");
        stepped += usize::from(opened.end != a.end());
    }
    assert!(stepped > 0, "no swap point let the open reach B");
}

/// The file `images[0]`, then `images[1]` from the `at[0]`-th call (length
/// or read) on, then `images[2]` from the `at[1]`-th, and so on: a writer
/// that changed the file between two of an open's calls.
struct Script<'a> {
    images: &'a [Vec<u8>],
    at: &'a [u32],
    calls: std::cell::Cell<u32>,
}

impl Script<'_> {
    fn now(&self) -> &[u8] {
        let n = self.calls.get() + 1;
        self.calls.set(n);
        &self.images[self.at.iter().filter(|&&a| a <= n).count()]
    }
}

impl super::io::ReadAt for Script<'_> {
    fn len_now(&self) -> std::io::Result<u64> {
        Ok(self.now().len() as u64)
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        self.now().read_exact_at(buf, offset)
    }
}

// §4.2, "Restarts": a writer closes, reopens, and appends Index I4, commit
// C5 and Index I6, punching the `Closed` record X after I4 and I4 after
// I6. An open that walked I1 -> X restarts when `build` finds X punched.
// Its next attempt reads a longer length, finds I4 punched, falls back to
// I1, and restarts on X as the record at the end of the log, a second
// restart on X's offset with a different length. The first restart named
// no damaged record, so the open does not report X as damaged, and the
// third attempt opens to I6. Every pair of switch points opens to the log
// of one of the three files.
//
// Mutation checked by hand: restarting `build` with the re-read record's
// offset as damaged fails this test with "does not check".
#[test]
fn an_open_restarts_twice_on_one_punched_record_when_the_first_was_a_reread() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    LogWriter::create(&path, ends_at_log())
        .unwrap()
        .close()
        .unwrap();
    let mut w = LogWriter::open(&path, ends_at_log()).unwrap();
    w.stop_punching();
    w.write_index().unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
        rows(1, 1, &[1, 2]),
    ])
    .unwrap();
    w.write_index().unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.truncate(w.end() as usize);
    drop(w);

    let recs = records(&bytes);
    let kinds: Vec<u8> = recs.iter().skip(1).map(|f| f.head.kind).collect();
    assert_eq!(
        kinds,
        [
            Kind::Index,
            Kind::Closed,
            Kind::Index,
            Kind::Commit,
            Kind::Index
        ]
        .map(|k| k as u8)
    );
    let (x, i4, c5, i6) = (&recs[2], &recs[3], &recs[4], &recs[5]);
    let punch = |image: &mut Vec<u8>, f: &Framed| {
        image[f.offset as usize..f.end() as usize].fill(0);
    };
    let first = bytes[..x.end() as usize].to_vec();
    let mut second = bytes[..c5.end() as usize].to_vec();
    punch(&mut second, x);
    let mut third = bytes[..i6.end() as usize].to_vec();
    punch(&mut third, x);
    punch(&mut third, i4);
    let images = [first, second, third];
    let logs: Vec<_> = images
        .iter()
        .map(|i| open(&i[..], "image").unwrap())
        .collect();
    assert_eq!(logs[0].end, x.end());
    assert_eq!(logs[1].end, c5.end());
    assert_eq!(logs[2].end, i6.end());

    let mut twice = 0;
    for a in 1..=40 {
        for b in a..=40 {
            let racing = Script {
                images: &images,
                at: &[a, b],
                calls: std::cell::Cell::new(0),
            };
            let (opened, counts) = log::open_counting(&racing, "racing");
            let opened = opened.unwrap_or_else(|e| panic!("switch at {a}, {b}: {e}"));
            let log = logs
                .iter()
                .find(|l| l.end == opened.end)
                .unwrap_or_else(|| panic!("switch at {a}, {b}: end {}", opened.end));
            assert_eq!(opened.catalog, log.catalog, "switch at {a}, {b}");
            twice += usize::from(counts.restarts >= 2);
        }
    }
    assert!(twice > 0, "no pair of switch points restarted twice");
}

// §4.2, "Restarts": a writer's append of commit P at X fails its sync; it
// truncates P and writes a longer commit R at X with P's number. R's sync
// fails too, and it writes P's bytes there again, and so on. Two
// consecutive attempts of one open read the same length, and in each the
// walk frames the record at X and `build` reads a different record there.
// Neither attempt meets a damaged record: the file changed under each one.
// The images switch at calls c, c + d, c + 2d and c + 3d, so the last two
// attempts can read one length and one candidate. Each open returns P's
// log, R's log, the log ending before X (the file between the truncate and
// the next append), or `Evicted`; none returns `Corrupt`.
//
// Mutation checked by hand: `build` returning a restart with no damaged
// record when a re-read differs (the code before this test) fails it with
// `Corrupt` on 78 of the 1,800 pairs with P first, among them (19, 30).
#[test]
fn restarts_on_a_record_replaced_at_one_length_are_changed_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let (bytes, a) = commit_a(&archive_path(&dir));
    let p = rows_commit(a.head.number + 1, a.head.index_offset, &[2]);
    let r = rows_commit(
        a.head.number + 1,
        a.head.index_offset,
        &[2, 3, 4, 5, 6, 7, 8],
    );
    assert!(r.len() > p.len());
    let len = bytes.len() + r.len() + 4096;
    let image = |rec: &[u8]| {
        let mut i = bytes.clone();
        i.extend(rec);
        i.resize(len, 0);
        i
    };
    let (with_p, with_r) = (image(&p), image(&r));
    // Between P and R the writer truncated the file back to X, so the
    // log ending at A existed too.
    let logs = [
        open(&with_p[..], "p").unwrap(),
        open(&with_r[..], "r").unwrap(),
        open(&bytes[..], "a").unwrap(),
    ];
    assert_eq!(logs[2].end, a.end());
    assert_eq!(live_ts(&logs[0].catalog), [1, 2]);
    assert_eq!(live_ts(&logs[1].catalog), [1, 2, 3, 4, 5, 6, 7, 8]);

    for (first, second) in [(&with_p, &with_r), (&with_r, &with_p)] {
        let images = [
            first.clone(),
            second.clone(),
            first.clone(),
            second.clone(),
            first.clone(),
        ];
        let (mut evicted, mut failed) = (0, Vec::new());
        for c in 1..=60 {
            for d in 1..=30 {
                let racing = Script {
                    images: &images,
                    at: &[c, c + d, c + 2 * d, c + 3 * d],
                    calls: std::cell::Cell::new(0),
                };
                match open(&racing, "racing") {
                    Ok(opened) => {
                        let log = logs
                            .iter()
                            .find(|l| l.end == opened.end)
                            .unwrap_or_else(|| panic!("switch at {c}, {d}: end {}", opened.end));
                        assert_eq!(opened.catalog, log.catalog, "switch at {c}, {d}");
                    }
                    Err(Error::Evicted { .. }) => evicted += 1,
                    Err(e) => failed.push(format!("switch at {c}, {d}: {e}")),
                }
            }
        }
        assert!(failed.is_empty(), "{} of 1800: {failed:#?}", failed.len());
        assert!(
            evicted > 0,
            "no pair of switch points restarted to the limit"
        );
    }
}

// §4.2, "Restarts": a writer closes, reopens, and appends Index I4, commit
// C5, Index I6, commit C7 and Index I8, punching the `Closed` record X
// after I4, I4 after I6 and I6 after I8. The labels are positions in the
// log. The four images are the file after each punch or append: X punched;
// I4 punched with I6 appended; C7 appended; I6 punched with I8 appended.
// An attempt that read a length ending at C5 and then reads the second
// image finds I4 punched, falls back to I1, stops at X, and restarts on X
// as the record at the end of the log. The next attempt, reading a length
// ending at I6 (switch points 8, 24, 24) or at C7 (8, 8, 24), finds I6
// punched too and restarts on X again on a different length. Each restart
// re-reads the file's length, finds it moved, and counts as a changed
// attempt, so the open does not report X as damaged. Every triple of
// switch points opens to one image's log or gives `Evicted`.
//
// Mutation checked by hand: the code before this test, where such a
// restart names X whatever the length, fails 2,573 of the 11,480 triples
// with "the record at offset 344 ... does not check", among them (8, 24, 24)
// and (8, 8, 24). Keeping the re-read but naming X when the length moved
// fails 2,688; the re-read shifts the calls by one, so the triples differ.
#[test]
fn restarts_after_two_newest_indexes_punched_under_one_open_are_changed_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let path = archive_path(&dir);
    LogWriter::create(&path, ends_at_log())
        .unwrap()
        .close()
        .unwrap();
    let mut w = LogWriter::open(&path, ends_at_log()).unwrap();
    w.stop_punching();
    w.write_index().unwrap();
    w.commit(&[
        add_source(1),
        Op::DefineStream {
            source_id: 1,
            stream_id: 1,
            name: "cpu".into(),
        },
        rows(1, 1, &[1, 2]),
    ])
    .unwrap();
    w.write_index().unwrap();
    w.commit(&[rows(1, 1, &[3])]).unwrap();
    w.write_index().unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.truncate(w.end() as usize);
    drop(w);

    let recs = records(&bytes);
    let kinds: Vec<u8> = recs.iter().skip(1).map(|f| f.head.kind).collect();
    assert_eq!(
        kinds,
        [
            Kind::Index,
            Kind::Closed,
            Kind::Index,
            Kind::Commit,
            Kind::Index,
            Kind::Commit,
            Kind::Index
        ]
        .map(|k| k as u8)
    );
    let (x, i4, c5, i6, c7, i8) = (&recs[2], &recs[3], &recs[4], &recs[5], &recs[6], &recs[7]);
    let image = |end: &Framed, punched: &[&Framed]| {
        let mut image = bytes[..end.end() as usize].to_vec();
        for f in punched {
            image[f.offset as usize..f.end() as usize].fill(0);
        }
        image
    };
    let images = [
        image(c5, &[x]),
        image(i6, &[x, i4]),
        image(c7, &[x, i4]),
        image(i8, &[x, i4, i6]),
    ];
    let logs: Vec<_> = images
        .iter()
        .map(|i| open(&i[..], "image").unwrap())
        .collect();
    let ends: Vec<u64> = logs.iter().map(|l| l.end).collect();
    assert_eq!(ends, [c5.end(), i6.end(), c7.end(), i8.end()]);

    let (mut restarted, mut failed) = (0, Vec::new());
    for a in 1..=40 {
        for b in a..=40 {
            for c in b..=40 {
                let racing = Script {
                    images: &images,
                    at: &[a, b, c],
                    calls: std::cell::Cell::new(0),
                };
                let (opened, counts) = log::open_counting(&racing, "racing");
                restarted += usize::from(counts.restarts >= 2);
                match opened {
                    Ok(opened) => {
                        let log = logs
                            .iter()
                            .find(|l| l.end == opened.end)
                            .unwrap_or_else(|| {
                                panic!("switch at {a}, {b}, {c}: end {}", opened.end)
                            });
                        assert_eq!(opened.catalog, log.catalog, "switch at {a}, {b}, {c}");
                    }
                    Err(Error::Evicted { .. }) => {}
                    Err(e) => failed.push(format!("switch at {a}, {b}, {c}: {e}")),
                }
            }
        }
    }
    assert!(
        failed.is_empty(),
        "{} of 11480: {:#?}",
        failed.len(),
        &failed[..failed.len().min(10)]
    );
    assert!(restarted > 0, "no triple of switch points restarted twice");
}
