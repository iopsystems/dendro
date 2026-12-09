//! Dense copies of a view: `snapshot_into` and `serialize` (FORMAT-v6.md
//! §11.2). The copy holds the view's content in commits of at most 64 MiB
//! of blobs each, live rows and caller rows before segments, then an
//! `Index` and `Closed`.

use std::path::{Path, PathBuf};

use super::super::v6::catalog::Catalog;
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
        if !self.ops.is_empty() && self.bytes + bytes > BATCH_BYTES {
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
        }
        // Segments after every source's live rows and caller rows (§11.2):
        // a seal followed by an index can punch tick records under a live
        // archive within seconds, segments only retention and compaction
        // punch. A segment's `last_ts` is below every live row of its
        // stream, so committing it after them retires none.
        for (&sid, s) in &catalog.sources {
            for (&stid, st) in &s.streams {
                for (&seq, g) in &st.segments {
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
            }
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
