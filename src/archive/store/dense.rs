//! Dense copies of a view: the rebase's copy (FORMAT-v6.md §10.6 step 2),
//! `snapshot_into` and `serialize` (§11.2, FORMAT-v6-regions §R9). The
//! copy holds the view's content in commits, live rows and caller rows
//! before segments, documents last, then an `Index` and `Closed`. A
//! snapshot of a linear file holds each stream's segments together in
//! commits of at most 64 MiB of blobs; a rebase holds every segment in
//! order of `last_ts`, in commits of at most 4 MiB. A snapshot of a region
//! file is a region file with the same `region_bytes`, its segments in
//! order of `last_ts`, each commit as long as the head region it starts in
//! has room for, so that head regions fill in order (§R9); the region
//! writer writes the `Index` at each region start and before `Closed`, and
//! moves entries into parts when one would exceed T (§R3.1).

use std::path::{Path, PathBuf};
use std::time::Instant;

use super::super::v6::catalog::Catalog;
use super::super::v6::fault::Faults;
use super::super::v6::ops::{halve_rows, op_lens, AddSource, Op, PutDocument, SegmentOp, WalRowOp};
use super::super::v6::writer::regions::{commit_record_len, RowOps};
use super::super::v6::writer::{LayoutChoice, LogWriter};
use super::{read_failed, Archive};
use crate::error::{Error, Result};

/// The most blob bytes one commit of a copy holds, unless one blob is
/// larger (§10.6 step 2). Also the most blob bytes a rebase's copy commits
/// between two checks of its deadline.
const BATCH_BYTES: usize = 64 << 20;

/// The most segment bytes one commit of a rebase's copy holds, unless one
/// segment is larger (§10.6 step 2). Retention drops a commit's segments
/// together, since they are adjacent in `last_ts`, and the commit is dead
/// once the last of them is dropped: a smaller commit is freed sooner.
const SEGMENT_BATCH_BYTES: usize = 4 << 20;

/// How a copy lays out its segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Layout {
    /// Each stream's segments in `seq` order, streams contiguous, in
    /// commits of at most [`BATCH_BYTES`]: `snapshot_into` and `serialize`
    /// (§11.2), a file nothing retires segments from while it is read.
    Streams,
    /// Every segment in order of `last_ts`, in commits of at most
    /// [`SEGMENT_BATCH_BYTES`] holding segments only: a rebase (§10.6),
    /// whose file a writer keeps writing and retention keeps dropping
    /// segments from, oldest `last_ts` first.
    Retention,
}

/// Which commits of a rebase's copy check its deadline: the first, and
/// each one that would take the blob bytes committed since the last check
/// past [`BATCH_BYTES`]. Before each check after the first, the copy is
/// written back to the device ([`LogWriter::write_back`]).
#[derive(Debug, Default)]
struct DeadlineGate {
    /// Blob bytes committed since the last check; `None` before the first.
    unchecked: Option<usize>,
}

impl DeadlineGate {
    /// Whether a commit of `bytes` blob bytes checks the deadline. Counts
    /// the commit as made.
    fn commit(&mut self, bytes: usize) -> bool {
        let check = self.unchecked.is_none_or(|n| n + bytes > BATCH_BYTES);
        let since = if check {
            0
        } else {
            self.unchecked.unwrap_or(0)
        };
        self.unchecked = Some(since + bytes);
        check
    }
}

/// Commits ops in batches of about `limit` bytes of blobs.
struct Batcher<'a> {
    w: &'a mut LogWriter,
    ops: Vec<Op<Vec<u8>>>,
    bytes: usize,
    limit: usize,
    /// The rebase's deadline, checked by the writer on the commits
    /// [`DeadlineGate`] picks.
    deadline: Option<Instant>,
    gate: DeadlineGate,
    /// On a region file: the meta and body lengths of the ops pushed so
    /// far, and the longest record the commit may be, which
    /// [`LogWriter::region_room`] gave when its first op was pushed.
    room: Option<(u64, u64, u64)>,
}

impl<'a> Batcher<'a> {
    fn new(w: &'a mut LogWriter, deadline: Option<Instant>) -> Self {
        Batcher {
            w,
            ops: Vec::new(),
            bytes: 0,
            limit: BATCH_BYTES,
            deadline,
            gate: DeadlineGate::default(),
            room: None,
        }
    }

    fn push(&mut self, op: Op<Vec<u8>>, bytes: usize) -> Result<()> {
        if self.w.region_room().is_some() {
            return self.push_region(op, bytes);
        }
        if !self.ops.is_empty() && self.bytes + bytes > self.limit {
            self.flush()?;
        }
        self.bytes += bytes;
        self.ops.push(op);
        Ok(())
    }

    /// [`push`](Self::push) on a region file (FORMAT-v6-regions §R9): a
    /// commit ends where the next op would take its record past the room
    /// the head region had when the commit's first op was pushed. A commit
    /// whose first op does not fit that room is sized to an empty region's,
    /// since the writer changes region before writing it.
    fn push_region(&mut self, mut op: Op<Vec<u8>>, bytes: usize) -> Result<()> {
        let (m, b) = op_lens(&op);
        if let Some((meta, body, room)) = self.room {
            if !self.ops.is_empty() && commit_record_len(meta + m, body + b) > room {
                self.flush()?;
            }
        }
        if self.ops.is_empty() {
            let room = self.w.region_batch_room(m, b).expect("a region file");
            if commit_record_len(4 + m, b) > room {
                // A row operation too long for the room beside a large
                // `Index` is halved, since its rows may each fit.
                op = match halve_rows(op) {
                    Ok((first, rest)) => {
                        self.push_region(first, bytes / 2)?;
                        return self.push_region(rest, bytes - bytes / 2);
                    }
                    Err(op) => op,
                };
            }
            self.room = Some((4, 0, room));
        }
        if let Some((meta, body, _)) = &mut self.room {
            *meta += m;
            *body += b;
        }
        self.bytes += bytes;
        self.ops.push(op);
        Ok(())
    }

    /// Commit the ops pushed so far, checking the deadline if
    /// [`DeadlineGate`] says this commit does.
    fn flush(&mut self) -> Result<()> {
        if self.ops.is_empty() {
            return Ok(());
        }
        if self.deadline.is_some() {
            let first = self.gate.unchecked.is_none();
            let check = self.gate.commit(self.bytes);
            if check && !first {
                // The copy is unsynced (`create_rebase`): write what it has
                // committed back to the device, so the check below covers
                // that write-back too.
                self.w.write_back()?;
            }
            self.w
                .set_deadline(if check { self.deadline } else { None });
        }
        self.w.commit(&self.ops)?;
        self.ops.clear();
        self.bytes = 0;
        Ok(())
    }
}

/// Write the view's content into `w`, its segments laid out as `layout`
/// says, or, when `w` writes a region file, in order of `last_ts` (§R9).
/// Past `deadline`, a commit fails and the copy stops (§10.6). On a reader
/// of a region file, the blobs are read ahead oldest region `seq` first
/// ([`Archive::prefetch`]).
pub(super) fn copy(
    db: &Archive,
    w: &mut LogWriter,
    layout: Layout,
    deadline: Option<Instant>,
) -> Result<()> {
    db.read_snapshot(|db| {
        let catalog: Catalog = db.state.borrow().catalog().clone();
        if db.reads_regions() {
            db.prefetch(db.copy_refs(&|_, _| true, i64::MIN, i64::MAX)?)?;
        }
        let regions = w.region_room().is_some();
        let mut b = Batcher::new(w, deadline);
        for (&sid, s) in &catalog.sources {
            b.push(
                Op::AddSource(AddSource {
                    source_id: sid,
                    uuid: s.uuid.clone(),
                    origin: s.origin.clone(),
                    labels: s.labels.clone(),
                    metadata: s.metadata.clone(),
                    clock_anchor_wall_ns: s.clock_anchor_wall_ns,
                    complete: s.complete,
                    heartbeat: s.heartbeat,
                    heartbeat_interval_ns: s.heartbeat_interval_ns,
                }),
                0,
            )?;
            for (&stid, st) in &s.streams {
                b.push(
                    Op::DefineStream {
                        source_id: sid,
                        stream_id: stid,
                        name: st.name.clone(),
                    },
                    0,
                )?;
            }
            for (&ts, &offset_ns) in &s.clock_offsets {
                b.push(
                    Op::ClockOffset {
                        source_id: sid,
                        ts,
                        offset_ns,
                    },
                    0,
                )?;
            }
            for ((bsid, kind, name), &ts) in &catalog.bounds {
                if *bsid == sid {
                    b.push(
                        Op::Bound {
                            source_id: sid,
                            kind: *kind,
                            name: name.clone(),
                            ts,
                        },
                        0,
                    )?;
                }
            }
            for (&stid, st) in &s.streams {
                let newest = st.segments.values().map(|g| g.last_ts).max();
                if let Some(f) = st.wal_floor {
                    if newest.is_none_or(|n| f > n) {
                        b.push(
                            Op::RetireRows {
                                source_id: sid,
                                stream_id: stid,
                                through_ts: f,
                            },
                            0,
                        )?;
                    }
                }
                let push = |b: &mut Batcher, (rows, n)| {
                    b.push(
                        Op::WalRows {
                            source_id: sid,
                            rows,
                        },
                        n,
                    )
                };
                let mut ops = RowOps::new(regions);
                for (&ts, r) in &st.live {
                    let row = db.blob_at(r.row, |c| {
                        c.sources
                            .get(&sid)
                            .and_then(|s| s.streams.get(&stid))
                            .and_then(|st| st.live.get(&ts))
                            .map(|r| r.row)
                    })?;
                    let n = row.len();
                    let op = WalRowOp {
                        stream_id: stid,
                        ts,
                        wall_offset: r.wall_offset,
                        row,
                    };
                    if let Some(full) = ops.add(op, n) {
                        push(&mut b, full)?;
                    }
                }
                if let Some(last) = ops.finish() {
                    push(&mut b, last)?;
                }
            }
            for name in s.caller.keys() {
                let push = |b: &mut Batcher, (rows, n)| {
                    b.push(
                        Op::CallerRows {
                            source_id: sid,
                            name: name.clone(),
                            rows,
                        },
                        n,
                    )
                };
                let mut ops = RowOps::new(regions);
                for (ts, r) in db.caller_rows_of(i64::from(sid), name, i64::MIN, i64::MAX)? {
                    let blob = db.caller_blob(i64::from(sid), name, ts, r)?;
                    let n = blob.len();
                    if let Some(full) = ops.add((ts, blob), n) {
                        push(&mut b, full)?;
                    }
                }
                if let Some(last) = ops.finish() {
                    push(&mut b, last)?;
                }
            }
        }
        // Segments after every source's live rows and caller rows (§11.2):
        // a seal followed by an index can punch tick records under a live
        // archive within seconds, segments only retention and compaction
        // punch. A segment's `last_ts` is below every live row of its
        // stream, so committing it after them retires none.
        let mut order: Vec<(i64, u32, u32, u64)> = catalog
            .sources
            .iter()
            .flat_map(|(&sid, s)| {
                s.streams.iter().flat_map(move |(&stid, st)| {
                    st.segments
                        .iter()
                        .map(move |(&seq, g)| (g.last_ts, sid, stid, seq))
                })
            })
            .collect();
        if layout == Layout::Retention || regions {
            // Each commit then holds segments that leave retention at about
            // the same time, and dies with the last of them; commits die in
            // the order they were written. A stream's segments do not
            // overlap in time, so each stream's stay in `seq` order. In a
            // region file a region empties as the segments in it leave
            // retention, so it empties whole sooner (§R9).
            order.sort_unstable();
        }
        if layout == Layout::Retention && !regions {
            b.flush()?;
            b.limit = SEGMENT_BATCH_BYTES;
        }
        for (_, sid, stid, seq) in order {
            let g = &catalog.sources[&sid].streams[&stid].segments[&seq];
            let seg = |c: &Catalog| {
                c.sources
                    .get(&sid)
                    .and_then(|s| s.streams.get(&stid))
                    .and_then(|st| st.segments.get(&seq))
                    .cloned()
            };
            let data = db.blob_at(g.data, |c| seg(c).map(|g| g.data))?;
            let index = match g.index {
                Some(r) => Some(db.blob_at(r, |c| seg(c).and_then(|g| g.index))?),
                None => None,
            };
            let n = data.len() + index.as_ref().map_or(0, Vec::len);
            b.push(
                Op::Segment(SegmentOp {
                    source_id: sid,
                    stream_id: stid,
                    seq,
                    rows: g.rows,
                    first_ts: g.first_ts,
                    last_ts: g.last_ts,
                    dropped_leading: g.dropped_leading,
                    data,
                    index,
                }),
                n,
            )?;
        }
        if layout == Layout::Retention && !regions {
            // A commit holding a document stays live (§10.2), so the
            // documents do not share one with segments.
            b.flush()?;
            b.limit = BATCH_BYTES;
        }
        for (i, d) in catalog.documents.iter().enumerate() {
            let content = match &d.content {
                Some((schema, body)) => Some((
                    schema.clone(),
                    db.blob_at(*body, |c| {
                        c.documents
                            .get(i)
                            .and_then(|d| d.content.as_ref().map(|x| x.1))
                    })?,
                )),
                None => None,
            };
            let n = content.as_ref().map_or(0, |c| c.1.len());
            b.push(
                Op::PutDocument(PutDocument {
                    uuid: d.uuid.clone(),
                    kind: d.kind.clone(),
                    name: d.name.clone(),
                    content,
                    created_wall_ns: d.created_wall_ns,
                    supersedes: d.supersedes.clone(),
                }),
                n,
            )?;
        }
        b.flush()
    })
}

/// The layout a copy of `db` is written in: its own (§R9).
fn layout_of(db: &Archive) -> LayoutChoice {
    match db.state.borrow().header().region_bytes {
        Some(n) => LayoutChoice::Regions(n),
        None => LayoutChoice::Linear,
    }
}

pub(super) fn serialize(db: &Archive) -> Result<Vec<u8>> {
    let layout = layout_of(db);
    db.restarting(|db| {
        let mut w = LogWriter::create_in_memory_as("<memory>", Faults::none(), layout)?
            .index_at_close_only();
        copy(db, &mut w, Layout::Streams, None)?;
        w.close_in_place()?;
        Ok(w.into_memory().expect("an in-memory writer"))
    })
}

pub(super) fn snapshot_into(db: &Archive, dest: &Path) -> Result<()> {
    if dest.symlink_metadata().is_ok() {
        return Err(Error::AlreadyExists(dest.to_path_buf()));
    }
    let suffix: [u8; 8] = super::super::v6::writer::random_bytes()?;
    let mut tmp = dest.as_os_str().to_os_string();
    tmp.push(".dendro-snapshot-");
    for b in suffix {
        tmp.push(format!("{b:02x}"));
    }
    let tmp = PathBuf::from(tmp);
    let layout = layout_of(db);
    let result = db
        .restarting(|db| {
            let _ = std::fs::remove_file(&tmp);
            let mut w = LogWriter::create_as(&tmp, Faults::none(), layout)?.index_at_close_only();
            copy(db, &mut w, Layout::Streams, None)?;
            w.close()
        })
        .and_then(|()| {
            let faults = Faults::none();
            super::super::v6::sys::rename_noreplace(&tmp, dest, &faults).map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    Error::AlreadyExists(dest.to_path_buf())
                } else {
                    read_failed(&dest.display().to_string(), e)
                }
            })?;
            super::super::v6::sys::sync_dir(dest, &faults)
                .map_err(|e| read_failed(&dest.display().to_string(), e))
        });
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::super::super::v6::log::ops_from_start;
    use super::super::super::v6::ops::Op;
    use crate::archive::types::{CallerRow, SourceMeta};
    use crate::archive::{ArchiveMut, SegmentMeta, WalRow};

    fn meta(name: &str) -> SourceMeta {
        SourceMeta {
            labels: BTreeMap::from([("source".to_string(), name.to_string())]),
            metadata: BTreeMap::new(),
            clock_anchor_wall_ns: 0,
        }
    }

    fn row(stream: &str, ts: i64) -> WalRow {
        WalRow {
            stream: stream.to_string(),
            ts,
            wall_offset: 0,
            row: vec![1],
        }
    }

    /// A copy commits every source's live rows and caller rows before any
    /// segment (§11.2), so with two sources the second source's rows come
    /// before the first source's segment.
    #[test]
    fn a_copy_commits_live_rows_and_caller_rows_before_any_segment() {
        let mut db = ArchiveMut::create_in_memory().unwrap();
        for (name, stream) in [("a", "cpu"), ("b", "net")] {
            let id = db.insert_source(&meta(name)).unwrap();
            db.insert_segment_with_index(
                id,
                stream,
                0,
                &SegmentMeta {
                    rows: 2,
                    first_ts: 1,
                    last_ts: 2,
                },
                b"segment",
                Some(b"index"),
            )
            .unwrap();
            db.insert_wal_rows(id, &[row(stream, 5), row(stream, 6)])
                .unwrap();
            db.insert_caller_rows(
                id,
                "events",
                &[CallerRow {
                    ts: 3,
                    blob: b"e".to_vec(),
                }],
            )
            .unwrap();
        }
        let ops = ops_from_start(&db.serialize().unwrap());
        let first_segment = ops
            .iter()
            .position(|op| matches!(op, Op::Segment(_)))
            .expect("the copy holds segments");
        let last_row = ops
            .iter()
            .rposition(|op| matches!(op, Op::WalRows { .. } | Op::CallerRows { .. }))
            .expect("the copy holds rows");
        assert!(
            last_row < first_segment,
            "a row at op {last_row} follows a segment at op {first_segment}"
        );
        assert_eq!(
            ops.iter().filter(|op| matches!(op, Op::Segment(_))).count(),
            2
        );
    }

    /// `serialize` and `snapshot_into` keep each stream's segments
    /// together in `seq` order (§11.2), whatever the order of `last_ts`
    /// across streams; only a rebase orders them by `last_ts` (§10.6).
    #[test]
    fn a_snapshot_keeps_each_streams_segments_together() {
        let mut db = ArchiveMut::create_in_memory().unwrap();
        let id = db.insert_source(&meta("a")).unwrap();
        for seq in 0..3u64 {
            for (stream, at) in [("cpu", 0), ("net", 5)] {
                let first = seq as i64 * 10 + at;
                db.insert_segment(
                    id,
                    stream,
                    seq,
                    &SegmentMeta {
                        rows: 1,
                        first_ts: first,
                        last_ts: first + 1,
                    },
                    b"segment",
                )
                .unwrap();
            }
        }
        let got: Vec<(u32, u64)> = ops_from_start(&db.serialize().unwrap())
            .iter()
            .filter_map(|op| match op {
                Op::Segment(s) => Some((s.stream_id, s.seq)),
                _ => None,
            })
            .collect();
        let mut want = got.clone();
        want.sort_unstable();
        assert_eq!(got, want);
        assert_eq!(got.len(), 6);
    }

    /// The commits of `sizes` that check the deadline, by index.
    fn checked(sizes: &[usize]) -> Vec<usize> {
        let mut gate = super::DeadlineGate::default();
        (0..sizes.len())
            .filter(|&i| gate.commit(sizes[i]))
            .collect()
    }

    // 100 MiB in commits of 4 MiB: a check at the first commit and at the
    // one that would take the bytes since it past 64 MiB, the 17th.
    #[test]
    fn a_copy_in_small_commits_checks_its_deadline_once_per_64_mib() {
        assert_eq!(checked(&[4 << 20; 25]), vec![0, 16]);
        assert_eq!(checked(&[4 << 20; 16]), vec![0]);
        // Rows in a commit of their own, then segments.
        let mut sizes = vec![1 << 20];
        sizes.extend([4 << 20; 25]);
        assert_eq!(checked(&sizes), vec![0, 16]);
    }

    // A blob over 64 MiB is a commit of its own, and each such commit
    // checks.
    #[test]
    fn a_commit_over_64_mib_always_checks_the_deadline() {
        assert_eq!(checked(&[65 << 20; 3]), vec![0, 1, 2]);
        assert_eq!(checked(&[4 << 20, 65 << 20, 4 << 20]), vec![0, 1, 2]);
    }
}
