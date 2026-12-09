//! Dense copies of a view: `snapshot_into` and `serialize` (FORMAT-v6.md
//! §11.2). The copy holds the view's content in commits of at most 64 MiB
//! of blobs each, live rows and caller rows before segments, then an
//! `Index` and `Closed`. Also the incremental copy a rebase builds over
//! several steps (§10.6), [`Incremental`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::super::v6::catalog::{Catalog, Document, Segment, Source, Stream};
use super::super::v6::codec::Ref;
use super::super::v6::fault::Faults;
use super::super::v6::ops::{AddSource, Op, PutDocument, SegmentOp, WalRowOp};
use super::super::v6::writer::LogWriter;
use super::{read_failed, Archive};
use crate::error::{Error, Result};

/// The most blob bytes one commit of a copy holds, unless one blob is
/// larger (§10.6 step 2).
const BATCH_BYTES: usize = 64 << 20;

/// How many times a copy starts again when a blob it needs is evicted
/// under it (§11.2).
const ATTEMPTS: usize = 3;

/// Commits ops in batches of about [`BATCH_BYTES`] of blobs.
struct Batcher<'a> {
    w: &'a mut LogWriter,
    ops: Vec<Op<Vec<u8>>>,
    bytes: usize,
}

impl Batcher<'_> {
    fn push(&mut self, op: Op<Vec<u8>>, bytes: usize) -> Result<()> {
        // A batch of only zero-byte ops (catalog ops) is not flushed alone:
        // the copy's index would make that commit dead and its punch would
        // leave a hole.
        if self.bytes > 0 && self.bytes + bytes > BATCH_BYTES {
            self.flush()?;
        }
        self.bytes += bytes;
        self.ops.push(op);
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if !self.ops.is_empty() {
            self.w.commit(&self.ops)?;
            self.ops.clear();
            self.bytes = 0;
        }
        Ok(())
    }
}

/// Write the view's content into `w`.
pub(super) fn copy(db: &Archive, w: &mut LogWriter) -> Result<()> {
    db.read_snapshot(|db| {
        let catalog: Catalog = db.state.borrow().catalog().clone();
        let mut b = Batcher {
            w,
            ops: Vec::new(),
            bytes: 0,
        };
        for (&sid, s) in &catalog.sources {
            b.push(add_source(sid, s), 0)?;
            for (&stid, st) in &s.streams {
                b.push(define_stream(sid, stid, st), 0)?;
            }
            source_state(db, &catalog, sid, s, &mut b, None)?;
        }
        // Segments after every source's live rows and caller rows (§11.2):
        // a seal followed by an index can punch tick records under a live
        // archive within seconds, segments only retention and compaction
        // punch. A segment's `last_ts` is below every live row of its
        // stream, so committing it after them retires none.
        for (&sid, s) in &catalog.sources {
            for (&stid, st) in &s.streams {
                for (&seq, g) in &st.segments {
                    let (op, n) = segment_op(db, sid, stid, seq, g)?;
                    b.push(op, n)?;
                }
            }
        }
        for (i, d) in catalog.documents.iter().enumerate() {
            let (op, n) = document_op(db, i, d)?;
            b.push(op, n)?;
        }
        b.flush()
    })
}

fn add_source(sid: u32, s: &Source) -> Op<Vec<u8>> {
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
    })
}

fn define_stream(sid: u32, stid: u32, st: &Stream) -> Op<Vec<u8>> {
    Op::DefineStream {
        source_id: sid,
        stream_id: stid,
        name: st.name.clone(),
    }
}

/// The `Segment` op restating segment `seq` of stream `stid` of source
/// `sid`, with its blobs read from `db`, and its blob bytes.
fn segment_op(
    db: &Archive,
    sid: u32,
    stid: u32,
    seq: u64,
    g: &Segment,
) -> Result<(Op<Vec<u8>>, usize)> {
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
    Ok((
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
    ))
}

/// The `PutDocument` op restating document revision `i` (0-based).
fn document_op(db: &Archive, i: usize, d: &Document) -> Result<(Op<Vec<u8>>, usize)> {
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
    Ok((
        Op::PutDocument(PutDocument {
            uuid: d.uuid.clone(),
            kind: d.kind.clone(),
            name: d.name.clone(),
            content,
            created_wall_ns: d.created_wall_ns,
            supersedes: d.supersedes.clone(),
        }),
        n,
    ))
}

/// A source's clock observations, bounds, liveness floors, live rows and
/// caller rows. `floors` is the floor each stream of the copy has now,
/// for a copy whose segments are already written (the incremental
/// rebase): a floor below the archive's is raised with `RetireRows`, one
/// above it set with `ResetStream`. `None` is the dense copy, which writes
/// segments after this and so only needs `RetireRows` for a floor above
/// the newest segment.
fn source_state(
    db: &Archive,
    catalog: &Catalog,
    sid: u32,
    s: &Source,
    b: &mut Batcher<'_>,
    floors: Option<&BTreeMap<u32, Option<i64>>>,
) -> Result<()> {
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
        match floors {
            None => {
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
            }
            Some(floors) => {
                let have = floors.get(&stid).copied().flatten();
                if have != st.wal_floor {
                    // `None` orders below every floor.
                    let op = match st.wal_floor {
                        Some(f) if have < Some(f) => Op::RetireRows {
                            source_id: sid,
                            stream_id: stid,
                            through_ts: f,
                        },
                        floor => Op::ResetStream {
                            source_id: sid,
                            stream_id: stid,
                            floor,
                        },
                    };
                    b.push(op, 0)?;
                }
            }
        }
        let mut rows = Vec::with_capacity(st.live.len());
        let mut n = 0;
        for (&ts, r) in &st.live {
            let row = db.blob_at(r.row, |c| {
                c.sources
                    .get(&sid)
                    .and_then(|s| s.streams.get(&stid))
                    .and_then(|st| st.live.get(&ts))
                    .map(|r| r.row)
            })?;
            if !rows.is_empty() && n + row.len() > BATCH_BYTES {
                // At most one batch per op, so each record stays within
                // §10.6's 64 MiB and the deadline is checked between them.
                b.push(
                    Op::WalRows {
                        source_id: sid,
                        rows: std::mem::take(&mut rows),
                    },
                    n,
                )?;
                n = 0;
            }
            n += row.len();
            rows.push(WalRowOp {
                stream_id: stid,
                ts,
                wall_offset: r.wall_offset,
                row,
            });
        }
        if !rows.is_empty() {
            b.push(
                Op::WalRows {
                    source_id: sid,
                    rows,
                },
                n,
            )?;
        }
    }
    for name in s.caller.keys() {
        let refs = db.caller_rows_of(i64::from(sid), name, i64::MIN, i64::MAX)?;
        let mut rows = Vec::with_capacity(refs.len());
        let mut n = 0;
        for (ts, r) in refs {
            let blob = db.caller_blob(i64::from(sid), name, ts, r)?;
            if !rows.is_empty() && n + blob.len() > BATCH_BYTES {
                b.push(
                    Op::CallerRows {
                        source_id: sid,
                        name: name.clone(),
                        rows: std::mem::take(&mut rows),
                    },
                    n,
                )?;
                n = 0;
            }
            n += blob.len();
            rows.push((ts, blob));
        }
        if !rows.is_empty() {
            b.push(
                Op::CallerRows {
                    source_id: sid,
                    name: name.clone(),
                    rows,
                },
                n,
            )?;
        }
    }
    Ok(())
}

/// The incremental rebase's copy (FORMAT-v6.md §10.6): the archive's
/// content written into a new file over several steps, between which the
/// archive takes other commits.
///
/// Every [`step`](Self::step) brings the copy's sources, streams, segments
/// and documents up to the archive's, writing at most a given number of
/// segment bytes; segments the archive has dropped since they were copied
/// are dropped from the copy. Sealed segments and documents do not change
/// once written, so what a step copied stays right. [`finish`](Self::finish)
/// does the same with no limit, then restates what can change in place:
/// segment indexes, each source's identity, origin, heartbeat and
/// completeness, liveness floors, clock observations, bounds, live rows and
/// caller rows. Then it checks the copy's catalog against the archive's.
#[derive(Debug, Default)]
pub(super) struct Incremental {
    /// The segments copied, by `(source, stream, seq)`, with the archive's
    /// references to their data and index when they were copied.
    copied: BTreeMap<(u32, u32, u64), (Ref, Option<Ref>)>,
    /// The archive's documents copied: the first this many.
    docs: usize,
}

/// What one step of an [`Incremental`] copy did.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Progress {
    /// Segment blob bytes this step copied.
    pub(super) copied: u64,
    /// Segment blob bytes the archive holds that the copy does not yet.
    pub(super) backlog: u64,
}

impl Incremental {
    /// One step: bring sources, streams and documents up to date, drop the
    /// segments the archive has dropped, and copy segments in `seq` order
    /// per stream until `limit` bytes of segment blobs are copied. A step
    /// copies at least one segment when there is one to copy, so a segment
    /// larger than `limit` is still copied.
    pub(super) fn step(&mut self, db: &Archive, w: &mut LogWriter, limit: u64) -> Result<Progress> {
        db.read_snapshot(|db| {
            let catalog: Catalog = db.state.borrow().catalog().clone();
            let mut b = Batcher {
                w,
                ops: Vec::new(),
                bytes: 0,
            };
            let p = self.step_in(db, &catalog, &mut b, limit)?;
            b.flush()?;
            Ok(p)
        })
    }

    /// The ops of a step, pushed to `b` and not flushed.
    fn step_in(
        &mut self,
        db: &Archive,
        catalog: &Catalog,
        b: &mut Batcher<'_>,
        limit: u64,
    ) -> Result<Progress> {
        let mut structure = Vec::new();
        {
            let have = b.w.catalog();
            if have.file_uuid == catalog.file_uuid {
                return Err(Error::Message("a rebase copies into a new file".into()));
            }
            for (&sid, s) in &catalog.sources {
                match have.sources.get(&sid) {
                    None => {
                        structure.push(add_source(sid, s));
                        for (&stid, st) in &s.streams {
                            structure.push(define_stream(sid, stid, st));
                        }
                    }
                    Some(h) => {
                        for (&stid, st) in &s.streams {
                            if !h.streams.contains_key(&stid) {
                                structure.push(define_stream(sid, stid, st));
                            }
                        }
                    }
                }
            }
        }
        // Segments the archive no longer holds, or holds with other data
        // (dropped and sealed again at the same `seq`).
        let mut drops: BTreeMap<u32, Vec<(u32, u64)>> = BTreeMap::new();
        self.copied.retain(|&(sid, stid, seq), (data, _)| {
            let same = catalog
                .sources
                .get(&sid)
                .and_then(|s| s.streams.get(&stid))
                .and_then(|st| st.segments.get(&seq))
                .is_some_and(|g| g.data == *data);
            if !same {
                drops.entry(sid).or_default().push((stid, seq));
            }
            same
        });
        for op in structure {
            b.push(op, 0)?;
        }
        for (source_id, segments) in drops {
            b.push(
                Op::DropSegments {
                    source_id,
                    segments,
                },
                0,
            )?;
        }
        let mut p = Progress::default();
        for (&sid, s) in &catalog.sources {
            for (&stid, st) in &s.streams {
                for (&seq, g) in &st.segments {
                    if self.copied.contains_key(&(sid, stid, seq)) {
                        continue;
                    }
                    let n = u64::from(g.data.len) + g.index.map_or(0, |r| u64::from(r.len));
                    if p.copied > 0 && p.copied >= limit {
                        p.backlog += n;
                        continue;
                    }
                    let (op, _) = segment_op(db, sid, stid, seq, g)?;
                    b.push(op, n as usize)?;
                    self.copied.insert((sid, stid, seq), (g.data, g.index));
                    p.copied += n;
                }
            }
        }
        for (i, d) in catalog.documents.iter().enumerate().skip(self.docs) {
            let (op, n) = document_op(db, i, d)?;
            b.push(op, n)?;
        }
        self.docs = catalog.documents.len();
        Ok(p)
    }

    /// The final step: [`step`](Self::step) with no limit, then what can
    /// change in place, then a check that the copy's catalog holds what
    /// the archive's does. Its work is the segments not yet copied (less
    /// than one step's, when the rebase while writing runs it), replaced
    /// segment indexes, and, whole, every live row, caller row and clock
    /// observation and the state of each source: work that grows with the
    /// live rows and caller rows, not with the segments.
    pub(super) fn finish(&mut self, db: &Archive, w: &mut LogWriter) -> Result<()> {
        db.read_snapshot(|db| {
            let catalog: Catalog = db.state.borrow().catalog().clone();
            // One batch for the whole final step: a commit of only catalog
            // ops (new streams, dropped segments) would be dead once the
            // copy's index restates the catalog, and its punch would leave
            // a hole in the new file.
            let mut b = Batcher {
                w,
                ops: Vec::new(),
                bytes: 0,
            };
            self.step_in(db, &catalog, &mut b, u64::MAX)?;
            let mut ops = Vec::new();
            let mut floors: BTreeMap<u32, BTreeMap<u32, Option<i64>>> = BTreeMap::new();
            {
                // The copy as it is once the ops so far are committed.
                let have = b.w.catalog_with(&b.ops)?;
                for (&sid, s) in &catalog.sources {
                    let h = have
                        .sources
                        .get(&sid)
                        .ok_or_else(|| Error::Message(format!("source {sid} was not copied")))?;
                    restate_source(sid, s, h, &mut ops)?;
                    floors.insert(
                        sid,
                        h.streams
                            .iter()
                            .map(|(&stid, st)| (stid, st.wal_floor))
                            .collect(),
                    );
                }
            }
            for op in ops {
                b.push(op, 0)?;
            }
            for (&(sid, stid, seq), (_, index)) in &mut self.copied {
                let g = catalog
                    .sources
                    .get(&sid)
                    .and_then(|s| s.streams.get(&stid))
                    .and_then(|st| st.segments.get(&seq))
                    .ok_or_else(|| Error::Message(format!("segment {seq} was not dropped")))?;
                if g.index != *index {
                    let blob = match g.index {
                        Some(r) => Some(db.blob_at(r, |c| {
                            c.sources
                                .get(&sid)
                                .and_then(|s| s.streams.get(&stid))
                                .and_then(|st| st.segments.get(&seq))
                                .and_then(|g| g.index)
                        })?),
                        None => None,
                    };
                    let n = blob.as_ref().map_or(0, Vec::len);
                    b.push(
                        Op::SegmentIndex {
                            source_id: sid,
                            stream_id: stid,
                            seq,
                            index: blob,
                        },
                        n,
                    )?;
                    *index = g.index;
                }
            }
            for (&sid, s) in &catalog.sources {
                source_state(db, &catalog, sid, s, &mut b, floors.get(&sid))?;
            }
            b.flush()?;
            same_content(&catalog, b.w.catalog())
        })
    }
}

/// The ops that make the copy's source `h` state what the archive's `s`
/// does: identity, origin, heartbeat interval, heartbeat and completeness.
/// What no op can restate (an origin, interval or heartbeat removed, the
/// clock anchor) is an error, and the rebase is not renamed.
fn restate_source(sid: u32, s: &Source, h: &Source, ops: &mut Vec<Op<Vec<u8>>>) -> Result<()> {
    let cannot = |what: &str| {
        Err(Error::Message(format!(
            "source {sid}'s {what} changed in a way the copy cannot restate"
        )))
    };
    if s.clock_anchor_wall_ns != h.clock_anchor_wall_ns {
        return cannot("clock anchor");
    }
    if s.labels != h.labels || s.metadata != h.metadata {
        ops.push(Op::SetIdentity {
            source_id: sid,
            labels: s.labels.clone(),
            metadata: s.metadata.clone(),
        });
    }
    if s.origin != h.origin {
        match &s.origin {
            Some(o) => ops.push(Op::SetOrigin {
                source_id: sid,
                origin: o.clone(),
            }),
            None => return cannot("origin"),
        }
    }
    if s.heartbeat_interval_ns != h.heartbeat_interval_ns {
        match s.heartbeat_interval_ns {
            Some(i) => ops.push(Op::SetHeartbeatInterval {
                source_id: sid,
                interval_ns: i,
            }),
            None => return cannot("heartbeat interval"),
        }
    }
    if s.heartbeat != h.heartbeat {
        match s.heartbeat {
            Some(beat) => ops.push(Op::Beat {
                beats: vec![(sid, beat)],
            }),
            None => return cannot("heartbeat"),
        }
    }
    if s.complete != h.complete {
        ops.push(Op::SetComplete {
            source_id: sid,
            complete: s.complete,
        });
    }
    Ok(())
}

/// Whether `copy`, the catalog an incremental rebase built, holds the
/// content of `archive`'s: the same sources and their state, streams,
/// liveness floors, segments, live rows, clock observations, bounds,
/// caller-row names and documents, compared by blob length and CRC rather
/// than by offset. An error names the first difference.
fn same_content(archive: &Catalog, copy: &Catalog) -> Result<()> {
    let differ = |what: String| {
        Err(Error::Message(format!(
            "the rebase's copy differs from the archive: {what}"
        )))
    };
    let blob = |r: &Ref| (r.len, r.crc);
    if archive.next_source_id != copy.next_source_id {
        return differ("the next source id".into());
    }
    if archive.sources.len() != copy.sources.len() {
        return differ("the number of sources".into());
    }
    for ((&sid, a), (&cid, c)) in archive.sources.iter().zip(&copy.sources) {
        if sid != cid {
            return differ(format!("source {sid}"));
        }
        if (
            &a.uuid,
            &a.origin,
            &a.labels,
            &a.metadata,
            a.clock_anchor_wall_ns,
            a.complete,
            a.heartbeat,
            a.heartbeat_interval_ns,
            &a.clock_offsets,
        ) != (
            &c.uuid,
            &c.origin,
            &c.labels,
            &c.metadata,
            c.clock_anchor_wall_ns,
            c.complete,
            c.heartbeat,
            c.heartbeat_interval_ns,
            &c.clock_offsets,
        ) {
            return differ(format!("source {sid}'s state"));
        }
        if !a.caller.keys().eq(c.caller.keys()) {
            return differ(format!("source {sid}'s caller-row names"));
        }
        if a.streams.len() != c.streams.len() {
            return differ(format!("source {sid}'s streams"));
        }
        for ((&stid, x), (&ctid, y)) in a.streams.iter().zip(&c.streams) {
            if stid != ctid || x.name != y.name || x.wal_floor != y.wal_floor {
                return differ(format!("stream {stid} of source {sid}"));
            }
            let segs = |st: &Stream| -> Vec<_> {
                st.segments
                    .iter()
                    .map(|(&seq, g)| {
                        (
                            seq,
                            g.rows,
                            g.first_ts,
                            g.last_ts,
                            g.dropped_leading,
                            blob(&g.data),
                            g.index.as_ref().map(blob),
                        )
                    })
                    .collect()
            };
            if segs(x) != segs(y) {
                return differ(format!("the segments of stream {stid} of source {sid}"));
            }
            let live = |st: &Stream| -> Vec<_> {
                st.live
                    .iter()
                    .map(|(&ts, r)| (ts, r.wall_offset, blob(&r.row)))
                    .collect()
            };
            if live(x) != live(y) {
                return differ(format!("the live rows of stream {stid} of source {sid}"));
            }
        }
    }
    if archive.bounds != copy.bounds {
        return differ("the bounds".into());
    }
    let docs = |c: &Catalog| -> Vec<_> {
        c.documents
            .iter()
            .map(|d| {
                (
                    d.uuid.clone(),
                    d.kind.clone(),
                    d.name.clone(),
                    d.content.as_ref().map(|(s, r)| (s.clone(), blob(r))),
                    d.created_wall_ns,
                    d.supersedes.clone(),
                )
            })
            .collect()
    };
    if docs(archive) != docs(copy) {
        return differ("the documents".into());
    }
    Ok(())
}

/// Retry `f` while a blob it needs is evicted under it.
fn retrying<T>(db: &Archive, mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut last = None;
    for _ in 0..ATTEMPTS {
        match f() {
            Err(Error::Evicted { what }) => {
                last = Some(Error::Evicted { what });
                db.reopen()?;
            }
            other => return other,
        }
    }
    Err(last.expect("at least one attempt"))
}

pub(super) fn serialize(db: &Archive) -> Result<Vec<u8>> {
    retrying(db, || {
        let mut w = LogWriter::create_in_memory("<memory>", Faults::none())?.index_at_close_only();
        copy(db, &mut w)?;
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
    let result = retrying(db, || {
        let _ = std::fs::remove_file(&tmp);
        let mut w = LogWriter::create(&tmp, Faults::none())?.index_at_close_only();
        copy(db, &mut w)?;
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

    /// A caller-row name over one batch is written as several
    /// `CallerRows` ops, each within the batch, so no record is over
    /// 64 MiB (§10.6) and a deadline is checked between them.
    ///
    /// Mutation: removing the split in `source_state` gives one op of
    /// 80 MiB.
    #[test]
    fn caller_rows_over_a_batch_are_split() {
        let mut db = ArchiveMut::create_in_memory().unwrap();
        let id = db.insert_source(&meta("a")).unwrap();
        let big = 8 << 20;
        for ts in 0..10i64 {
            db.insert_caller_rows(
                id,
                "events",
                &[CallerRow {
                    ts,
                    blob: vec![ts as u8; big],
                }],
            )
            .unwrap();
        }
        let ops = ops_from_start(&db.serialize().unwrap());
        let sizes: Vec<usize> = ops
            .iter()
            .filter_map(|op| match op {
                Op::CallerRows { rows, .. } => Some(rows.iter().map(|r| r.1.len as usize).sum()),
                _ => None,
            })
            .collect();
        assert!(sizes.len() >= 2, "{sizes:?}");
        assert!(sizes.iter().all(|&n| n <= super::BATCH_BYTES), "{sizes:?}");
        assert_eq!(sizes.iter().sum::<usize>(), 10 * big);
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
}
