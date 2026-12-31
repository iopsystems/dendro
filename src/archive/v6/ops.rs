//! Commit records' operations (FORMAT-v6.md §3): their encoding and
//! decoding. What each one does to the catalog is in [`super::catalog`].
//!
//! An [`Op`] is generic over its blob type. The writer builds `Op<Vec<u8>>`
//! (or any `AsRef<[u8]>`), [`encode_commit`] lays the bytes into the body and
//! writes a [`Blob`] for each, and [`decode_commit`] returns `Op<Blob>`. The
//! writer applies what it decoded from the bytes it is about to write, so
//! the writer's catalog and a reader's are built by the same code.

use std::collections::BTreeMap;

use super::codec::{len32, put_opt, Blob, DecodeResult, Get, Malformed, Put};
use super::record::MUST_UNDERSTAND;

/// `AddSource` (code 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddSource {
    pub(crate) source_id: u32,
    pub(crate) uuid: String,
    pub(crate) origin: Option<String>,
    pub(crate) labels: BTreeMap<String, String>,
    pub(crate) metadata: BTreeMap<String, String>,
    pub(crate) clock_anchor_wall_ns: i64,
    pub(crate) complete: bool,
    pub(crate) heartbeat: Option<u64>,
    pub(crate) heartbeat_interval_ns: Option<i64>,
}

/// One row of a `WalRows` (code 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WalRowOp<B> {
    pub(crate) stream_id: u32,
    pub(crate) ts: i64,
    pub(crate) wall_offset: i64,
    pub(crate) row: B,
}

/// One row of a `CarryRows` (code 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CarryRowOp<B> {
    pub(crate) ts: i64,
    pub(crate) wall_offset: i64,
    pub(crate) row: B,
}

/// `Segment` (code 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SegmentOp<B> {
    pub(crate) source_id: u32,
    pub(crate) stream_id: u32,
    pub(crate) seq: u64,
    pub(crate) rows: u64,
    pub(crate) first_ts: i64,
    pub(crate) last_ts: i64,
    pub(crate) dropped_leading: u64,
    pub(crate) data: B,
    pub(crate) index: Option<B>,
}

/// `PutDocument` (code 21). `content` absent is a deletion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PutDocument<B> {
    pub(crate) uuid: String,
    pub(crate) kind: String,
    pub(crate) name: String,
    pub(crate) content: Option<(String, B)>,
    pub(crate) created_wall_ns: i64,
    pub(crate) supersedes: Option<String>,
}

/// A `Bound`'s kind (`FORMAT.md` §3.7).
pub(crate) const BOUND_STREAM: u8 = 0;
pub(crate) const BOUND_CALLER_ROWS: u8 = 1;

/// One operation of a `Commit` record (§3.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Op<B> {
    AddSource(AddSource),
    DefineStream {
        source_id: u32,
        stream_id: u32,
        name: String,
    },
    WalRows {
        source_id: u32,
        rows: Vec<WalRowOp<B>>,
    },
    CarryRows {
        source_id: u32,
        stream_id: u32,
        through_ts: i64,
        rows: Vec<CarryRowOp<B>>,
    },
    Segment(SegmentOp<B>),
    SegmentIndex {
        source_id: u32,
        stream_id: u32,
        seq: u64,
        index: Option<B>,
    },
    DropSegments {
        source_id: u32,
        segments: Vec<(u32, u64)>,
    },
    RetireRows {
        source_id: u32,
        stream_id: u32,
        through_ts: i64,
    },
    CallerRows {
        source_id: u32,
        name: String,
        rows: Vec<(i64, B)>,
    },
    DropCallerRows {
        source_id: u32,
        name: String,
        below_ts: i64,
    },
    ClockOffset {
        source_id: u32,
        ts: i64,
        offset_ns: i64,
    },
    DropClockOffsets {
        source_id: u32,
        below_ts: i64,
    },
    Bound {
        source_id: u32,
        kind: u8,
        name: String,
        ts: i64,
    },
    PatchMetadata {
        source_id: u32,
        set: BTreeMap<String, String>,
        remove: Vec<String>,
    },
    SetLabels {
        source_id: u32,
        labels: BTreeMap<String, String>,
    },
    SetIdentity {
        source_id: u32,
        labels: BTreeMap<String, String>,
        metadata: BTreeMap<String, String>,
    },
    SetOrigin {
        source_id: u32,
        origin: String,
    },
    SetHeartbeatInterval {
        source_id: u32,
        interval_ns: i64,
    },
    Beat {
        beats: Vec<(u32, u64)>,
    },
    SetComplete {
        source_id: u32,
        complete: bool,
    },
    PutDocument(PutDocument<B>),
    ResetStream {
        source_id: u32,
        stream_id: u32,
        floor: Option<i64>,
    },
    /// An operation this build does not implement, with the high bit clear,
    /// so it is skipped (§3). Kept in the list so later operations keep
    /// their index, which `CallerRuns` names.
    Unknown {
        code: u8,
    },
}

impl<B> Op<B> {
    /// The operation code (§3.2).
    pub(crate) fn code(&self) -> u8 {
        match self {
            Op::AddSource(_) => 1,
            Op::DefineStream { .. } => 2,
            Op::WalRows { .. } => 3,
            Op::CarryRows { .. } => 4,
            Op::Segment(_) => 5,
            Op::SegmentIndex { .. } => 6,
            Op::DropSegments { .. } => 7,
            Op::RetireRows { .. } => 8,
            Op::CallerRows { .. } => 9,
            Op::DropCallerRows { .. } => 10,
            Op::ClockOffset { .. } => 11,
            Op::DropClockOffsets { .. } => 12,
            Op::Bound { .. } => 13,
            Op::PatchMetadata { .. } => 14,
            Op::SetLabels { .. } => 15,
            Op::SetIdentity { .. } => 16,
            Op::SetOrigin { .. } => 17,
            Op::SetHeartbeatInterval { .. } => 18,
            Op::Beat { .. } => 19,
            Op::SetComplete { .. } => 20,
            Op::PutDocument(_) => 21,
            Op::ResetStream { .. } => 22,
            Op::Unknown { code } => *code,
        }
    }
}

/// A decoded `Commit` meta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommitMeta {
    pub(crate) ops: Vec<Op<Blob>>,
    /// The meta held an operation or a trailing field this build skipped.
    /// A writer refuses such a file (§2.3).
    pub(crate) skipped: bool,
}

/// Why a commit meta does not decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommitError {
    /// The bytes do not hold the layout.
    Malformed(Malformed),
    /// The meta decodes, and a blob it names lies outside the body (§2.2).
    BlobOutside(Malformed),
    /// An operation code with the high bit set that this build does not
    /// implement.
    MustUnderstand(u8),
}

impl From<Malformed> for CommitError {
    fn from(m: Malformed) -> Self {
        CommitError::Malformed(m)
    }
}

/// Encode a commit's operations: the meta, and the body holding every blob
/// in operation order.
pub(crate) fn encode_commit<B: AsRef<[u8]>>(ops: &[Op<B>]) -> (Vec<u8>, Vec<u8>) {
    let mut body = Vec::new();
    let mut blob = |b: &B| {
        let bytes = b.as_ref();
        let offset = body.len() as u64;
        body.extend_from_slice(bytes);
        Blob {
            offset,
            len: len32(bytes.len()),
            crc: crc32c::crc32c(bytes),
        }
    };
    let mut meta = Vec::new();
    meta.put_u32(len32(ops.len()));
    for op in ops {
        put_op(&mut meta, op, &mut blob);
    }
    (meta, body)
}

/// The bytes `op` adds to a commit's meta and to its body, as
/// [`encode_commit`] lays them out: a commit's meta is 4 bytes plus the sum
/// of its operations' metas, and its body the sum of their bodies. Nothing
/// is copied or checksummed.
pub(crate) fn op_lens<B: AsRef<[u8]>>(op: &Op<B>) -> (u64, u64) {
    let mut body = 0u64;
    let mut blob = |b: &B| {
        let len = b.as_ref().len();
        body += len as u64;
        Blob {
            offset: 0,
            len: len32(len),
            crc: 0,
        }
    };
    let mut meta = Vec::new();
    put_op(&mut meta, op, &mut blob);
    (meta.len() as u64, body)
}

fn put_op<B>(out: &mut Vec<u8>, op: &Op<B>, blob: &mut impl FnMut(&B) -> Blob) {
    let mut f = Vec::new();
    match op {
        Op::AddSource(a) => {
            f.put_u32(a.source_id);
            f.put_str(&a.uuid);
            put_opt(&mut f, a.origin.as_deref(), |o, v| o.put_str(v));
            f.put_map(&a.labels);
            f.put_map(&a.metadata);
            f.put_i64(a.clock_anchor_wall_ns);
            f.put_bool(a.complete);
            put_opt(&mut f, a.heartbeat, |o, v| o.put_u64(v));
            put_opt(&mut f, a.heartbeat_interval_ns, |o, v| o.put_i64(v));
        }
        Op::DefineStream {
            source_id,
            stream_id,
            name,
        } => {
            f.put_u32(*source_id);
            f.put_u32(*stream_id);
            f.put_str(name);
        }
        Op::WalRows { source_id, rows } => {
            f.put_u32(*source_id);
            f.put_u32(len32(rows.len()));
            for r in rows {
                f.put_u32(r.stream_id);
                f.put_i64(r.ts);
                f.put_i64(r.wall_offset);
                f.put_blob(blob(&r.row));
            }
        }
        Op::CarryRows {
            source_id,
            stream_id,
            through_ts,
            rows,
        } => {
            f.put_u32(*source_id);
            f.put_u32(*stream_id);
            f.put_i64(*through_ts);
            f.put_u32(len32(rows.len()));
            for r in rows {
                f.put_i64(r.ts);
                f.put_i64(r.wall_offset);
                f.put_blob(blob(&r.row));
            }
        }
        Op::Segment(s) => {
            f.put_u32(s.source_id);
            f.put_u32(s.stream_id);
            f.put_u64(s.seq);
            f.put_u64(s.rows);
            f.put_i64(s.first_ts);
            f.put_i64(s.last_ts);
            f.put_u64(s.dropped_leading);
            f.put_blob(blob(&s.data));
            match &s.index {
                None => f.put_u8(0),
                Some(i) => {
                    f.put_u8(1);
                    f.put_blob(blob(i));
                }
            }
        }
        Op::SegmentIndex {
            source_id,
            stream_id,
            seq,
            index,
        } => {
            f.put_u32(*source_id);
            f.put_u32(*stream_id);
            f.put_u64(*seq);
            match index {
                None => f.put_u8(0),
                Some(i) => {
                    f.put_u8(1);
                    f.put_blob(blob(i));
                }
            }
        }
        Op::DropSegments {
            source_id,
            segments,
        } => {
            f.put_u32(*source_id);
            f.put_u32(len32(segments.len()));
            for (stream_id, seq) in segments {
                f.put_u32(*stream_id);
                f.put_u64(*seq);
            }
        }
        Op::RetireRows {
            source_id,
            stream_id,
            through_ts,
        } => {
            f.put_u32(*source_id);
            f.put_u32(*stream_id);
            f.put_i64(*through_ts);
        }
        Op::CallerRows {
            source_id,
            name,
            rows,
        } => {
            f.put_u32(*source_id);
            f.put_str(name);
            f.put_u32(len32(rows.len()));
            for (ts, row) in rows {
                f.put_i64(*ts);
                f.put_blob(blob(row));
            }
        }
        Op::DropCallerRows {
            source_id,
            name,
            below_ts,
        } => {
            f.put_u32(*source_id);
            f.put_str(name);
            f.put_i64(*below_ts);
        }
        Op::ClockOffset {
            source_id,
            ts,
            offset_ns,
        } => {
            f.put_u32(*source_id);
            f.put_i64(*ts);
            f.put_i64(*offset_ns);
        }
        Op::DropClockOffsets {
            source_id,
            below_ts,
        } => {
            f.put_u32(*source_id);
            f.put_i64(*below_ts);
        }
        Op::Bound {
            source_id,
            kind,
            name,
            ts,
        } => {
            f.put_u32(*source_id);
            f.put_u8(*kind);
            f.put_str(name);
            f.put_i64(*ts);
        }
        Op::PatchMetadata {
            source_id,
            set,
            remove,
        } => {
            f.put_u32(*source_id);
            f.put_map(set);
            f.put_u32(len32(remove.len()));
            for k in remove {
                f.put_str(k);
            }
        }
        Op::SetLabels { source_id, labels } => {
            f.put_u32(*source_id);
            f.put_map(labels);
        }
        Op::SetIdentity {
            source_id,
            labels,
            metadata,
        } => {
            f.put_u32(*source_id);
            f.put_map(labels);
            f.put_map(metadata);
        }
        Op::SetOrigin { source_id, origin } => {
            f.put_u32(*source_id);
            f.put_str(origin);
        }
        Op::SetHeartbeatInterval {
            source_id,
            interval_ns,
        } => {
            f.put_u32(*source_id);
            f.put_i64(*interval_ns);
        }
        Op::Beat { beats } => {
            f.put_u32(len32(beats.len()));
            for (source_id, heartbeat) in beats {
                f.put_u32(*source_id);
                f.put_u64(*heartbeat);
            }
        }
        Op::SetComplete {
            source_id,
            complete,
        } => {
            f.put_u32(*source_id);
            f.put_bool(*complete);
        }
        Op::PutDocument(d) => {
            f.put_str(&d.uuid);
            f.put_str(&d.kind);
            f.put_str(&d.name);
            match &d.content {
                None => f.put_u8(0),
                Some((schema, body)) => {
                    f.put_u8(1);
                    f.put_str(schema);
                    f.put_blob(blob(body));
                }
            }
            f.put_i64(d.created_wall_ns);
            put_opt(&mut f, d.supersedes.as_deref(), |o, v| o.put_str(v));
        }
        Op::ResetStream {
            source_id,
            stream_id,
            floor,
        } => {
            f.put_u32(*source_id);
            f.put_u32(*stream_id);
            put_opt(&mut f, *floor, |o, v| o.put_i64(v));
        }
        Op::Unknown { .. } => {}
    }
    out.put_u8(op.code());
    out.put_u32(len32(f.len()));
    out.extend_from_slice(&f);
}

/// Decode a commit meta whose record has a body of `body_len` bytes. Every
/// blob must lie inside the body (§2.2).
pub(crate) fn decode_commit(meta: &[u8], body_len: u64) -> Result<CommitMeta, CommitError> {
    let mut g = Get::new(meta);
    let n = g.count("op_count", 5)?;
    let mut ops = Vec::with_capacity(n);
    let mut skipped = false;
    for i in 0..n {
        let code = g.u8("op code")?;
        let len = g.u32("op len")? as usize;
        let fields = g.take(len, "op fields")?;
        let mut f = Get::new(fields);
        let what = format!("operation {i} (code {code})");
        let op = match decode_op(code, &mut f) {
            Ok(Some(op)) => op,
            Ok(None) if code & MUST_UNDERSTAND != 0 => {
                return Err(CommitError::MustUnderstand(code));
            }
            Ok(None) => {
                skipped = true;
                Op::Unknown { code }
            }
            Err(Malformed(m)) => return Err(Malformed(format!("{what}: {m}")).into()),
        };
        if f.remaining() != 0 {
            skipped = true;
        }
        ops.push(op);
    }
    g.finish("commit meta")?;
    for (i, op) in ops.iter().enumerate() {
        let mut outside = None;
        visit_blobs(op, |b| {
            if outside.is_none()
                && b.offset
                    .checked_add(u64::from(b.len))
                    .is_none_or(|e| e > body_len)
            {
                outside = Some(b);
            }
        });
        if let Some(b) = outside {
            return Err(CommitError::BlobOutside(Malformed(format!(
                "operation {i}: blob at {} of {} bytes lies outside a body of {body_len}",
                b.offset, b.len
            ))));
        }
    }
    Ok(CommitMeta { ops, skipped })
}

/// Call `f` on every blob an operation names.
pub(crate) fn visit_blobs(op: &Op<Blob>, mut f: impl FnMut(Blob)) {
    match op {
        Op::WalRows { rows, .. } => rows.iter().for_each(|r| f(r.row)),
        Op::CarryRows { rows, .. } => rows.iter().for_each(|r| f(r.row)),
        Op::Segment(s) => {
            f(s.data);
            s.index.iter().for_each(|&i| f(i));
        }
        Op::SegmentIndex { index, .. } => index.iter().for_each(|&i| f(i)),
        Op::CallerRows { rows, .. } => rows.iter().for_each(|r| f(r.1)),
        Op::PutDocument(d) => d.content.iter().for_each(|c| f(c.1)),
        _ => {}
    }
}

/// One operation's fields, or `Ok(None)` for a code this build does not
/// implement.
fn decode_op(code: u8, f: &mut Get<'_>) -> DecodeResult<Option<Op<Blob>>> {
    let blob = |f: &mut Get<'_>, what: &str| f.blob(what);
    let op = match code {
        1 => Op::AddSource(AddSource {
            source_id: f.u32("source_id")?,
            uuid: f.string("uuid")?,
            origin: f.opt("origin", |f| f.string("origin"))?,
            labels: f.map("labels")?,
            metadata: f.map("metadata")?,
            clock_anchor_wall_ns: f.i64("clock_anchor_wall_ns")?,
            complete: f.bool("complete")?,
            heartbeat: f.opt("heartbeat", |f| f.u64("heartbeat"))?,
            heartbeat_interval_ns: f
                .opt("heartbeat_interval_ns", |f| f.i64("heartbeat_interval_ns"))?,
        }),
        2 => Op::DefineStream {
            source_id: f.u32("source_id")?,
            stream_id: f.u32("stream_id")?,
            name: f.string("name")?,
        },
        3 => {
            let source_id = f.u32("source_id")?;
            let n = f.count("count", 36)?;
            let mut rows = Vec::with_capacity(n);
            for _ in 0..n {
                rows.push(WalRowOp {
                    stream_id: f.u32("stream_id")?,
                    ts: f.i64("ts")?,
                    wall_offset: f.i64("wall_offset")?,
                    row: blob(f, "row")?,
                });
            }
            Op::WalRows { source_id, rows }
        }
        4 => {
            let source_id = f.u32("source_id")?;
            let stream_id = f.u32("stream_id")?;
            let through_ts = f.i64("through_ts")?;
            let n = f.count("count", 32)?;
            let mut rows = Vec::with_capacity(n);
            for _ in 0..n {
                rows.push(CarryRowOp {
                    ts: f.i64("ts")?,
                    wall_offset: f.i64("wall_offset")?,
                    row: blob(f, "row")?,
                });
            }
            Op::CarryRows {
                source_id,
                stream_id,
                through_ts,
                rows,
            }
        }
        5 => Op::Segment(SegmentOp {
            source_id: f.u32("source_id")?,
            stream_id: f.u32("stream_id")?,
            seq: f.u64("seq")?,
            rows: f.u64("rows")?,
            first_ts: f.i64("first_ts")?,
            last_ts: f.i64("last_ts")?,
            dropped_leading: f.u64("dropped_leading")?,
            data: blob(f, "data")?,
            index: if f.present("index")? {
                Some(blob(f, "index")?)
            } else {
                None
            },
        }),
        6 => Op::SegmentIndex {
            source_id: f.u32("source_id")?,
            stream_id: f.u32("stream_id")?,
            seq: f.u64("seq")?,
            index: if f.present("index")? {
                Some(blob(f, "index")?)
            } else {
                None
            },
        },
        7 => {
            let source_id = f.u32("source_id")?;
            let n = f.count("count", 12)?;
            let mut segments = Vec::with_capacity(n);
            for _ in 0..n {
                segments.push((f.u32("stream_id")?, f.u64("seq")?));
            }
            Op::DropSegments {
                source_id,
                segments,
            }
        }
        8 => Op::RetireRows {
            source_id: f.u32("source_id")?,
            stream_id: f.u32("stream_id")?,
            through_ts: f.i64("through_ts")?,
        },
        9 => {
            let source_id = f.u32("source_id")?;
            let name = f.string("name")?;
            let n = f.count("count", 24)?;
            let mut rows = Vec::with_capacity(n);
            for _ in 0..n {
                rows.push((f.i64("ts")?, blob(f, "row")?));
            }
            Op::CallerRows {
                source_id,
                name,
                rows,
            }
        }
        10 => Op::DropCallerRows {
            source_id: f.u32("source_id")?,
            name: f.string("name")?,
            below_ts: f.i64("below_ts")?,
        },
        11 => Op::ClockOffset {
            source_id: f.u32("source_id")?,
            ts: f.i64("ts")?,
            offset_ns: f.i64("offset_ns")?,
        },
        12 => Op::DropClockOffsets {
            source_id: f.u32("source_id")?,
            below_ts: f.i64("below_ts")?,
        },
        13 => Op::Bound {
            source_id: f.u32("source_id")?,
            kind: f.u8("kind")?,
            name: f.string("name")?,
            ts: f.i64("ts")?,
        },
        14 => {
            let source_id = f.u32("source_id")?;
            let set = f.map("set")?;
            let n = f.count("remove", 4)?;
            let mut remove = Vec::with_capacity(n);
            for _ in 0..n {
                remove.push(f.string("remove")?);
            }
            Op::PatchMetadata {
                source_id,
                set,
                remove,
            }
        }
        15 => Op::SetLabels {
            source_id: f.u32("source_id")?,
            labels: f.map("labels")?,
        },
        16 => Op::SetIdentity {
            source_id: f.u32("source_id")?,
            labels: f.map("labels")?,
            metadata: f.map("metadata")?,
        },
        17 => Op::SetOrigin {
            source_id: f.u32("source_id")?,
            origin: f.string("origin")?,
        },
        18 => Op::SetHeartbeatInterval {
            source_id: f.u32("source_id")?,
            interval_ns: f.i64("interval_ns")?,
        },
        19 => {
            let n = f.count("count", 12)?;
            let mut beats = Vec::with_capacity(n);
            for _ in 0..n {
                beats.push((f.u32("source_id")?, f.u64("heartbeat")?));
            }
            Op::Beat { beats }
        }
        20 => Op::SetComplete {
            source_id: f.u32("source_id")?,
            complete: f.bool("complete")?,
        },
        21 => Op::PutDocument(PutDocument {
            uuid: f.string("uuid")?,
            kind: f.string("kind")?,
            name: f.string("name")?,
            content: if f.present("content")? {
                Some((f.string("schema")?, blob(f, "body")?))
            } else {
                None
            },
            created_wall_ns: f.i64("created_wall_ns")?,
            supersedes: f.opt("supersedes", |f| f.string("supersedes"))?,
        }),
        22 => Op::ResetStream {
            source_id: f.u32("source_id")?,
            stream_id: f.u32("stream_id")?,
            floor: f.opt("floor", |f| f.i64("floor"))?,
        },
        _ => return Ok(None),
    };
    Ok(Some(op))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use proptest::prelude::*;

    fn map() -> impl Strategy<Value = BTreeMap<String, String>> {
        proptest::collection::btree_map("[a-z]{0,4}", ".{0,6}", 0..3)
    }

    fn bytes() -> impl Strategy<Value = Vec<u8>> {
        proptest::collection::vec(any::<u8>(), 0..20)
    }

    /// Every operation of §3.2, with arbitrary field values.
    pub(crate) fn any_op() -> impl Strategy<Value = Op<Vec<u8>>> {
        let id = any::<u32>();
        prop_oneof![
            (
                id,
                ".{0,8}",
                proptest::option::of(".{0,8}"),
                map(),
                map(),
                any::<i64>(),
                any::<bool>(),
                any::<Option<u64>>(),
                any::<Option<i64>>()
            )
                .prop_map(
                    |(source_id, uuid, origin, labels, metadata, a, c, h, hi)| {
                        Op::AddSource(AddSource {
                            source_id,
                            uuid,
                            origin,
                            labels,
                            metadata,
                            clock_anchor_wall_ns: a,
                            complete: c,
                            heartbeat: h,
                            heartbeat_interval_ns: hi,
                        })
                    }
                ),
            (id, id, ".{0,8}").prop_map(|(source_id, stream_id, name)| Op::DefineStream {
                source_id,
                stream_id,
                name
            }),
            (
                id,
                proptest::collection::vec((id, any::<i64>(), any::<i64>(), bytes()), 0..4)
            )
                .prop_map(|(source_id, rows)| Op::WalRows {
                    source_id,
                    rows: rows
                        .into_iter()
                        .map(|(stream_id, ts, wall_offset, row)| WalRowOp {
                            stream_id,
                            ts,
                            wall_offset,
                            row
                        })
                        .collect()
                }),
            (
                id,
                id,
                any::<i64>(),
                proptest::collection::vec((any::<i64>(), any::<i64>(), bytes()), 0..4)
            )
                .prop_map(|(source_id, stream_id, through_ts, rows)| Op::CarryRows {
                    source_id,
                    stream_id,
                    through_ts,
                    rows: rows
                        .into_iter()
                        .map(|(ts, wall_offset, row)| CarryRowOp {
                            ts,
                            wall_offset,
                            row
                        })
                        .collect()
                }),
            (
                (id, id, any::<u64>(), any::<u64>()),
                (any::<i64>(), any::<i64>(), any::<u64>()),
                bytes(),
                proptest::option::of(bytes())
            )
                .prop_map(
                    |((source_id, stream_id, seq, rows), (f, l, d), data, index)| {
                        Op::Segment(SegmentOp {
                            source_id,
                            stream_id,
                            seq,
                            rows,
                            first_ts: f,
                            last_ts: l,
                            dropped_leading: d,
                            data,
                            index,
                        })
                    }
                ),
            (id, id, any::<u64>(), proptest::option::of(bytes())).prop_map(
                |(source_id, stream_id, seq, index)| Op::SegmentIndex {
                    source_id,
                    stream_id,
                    seq,
                    index
                }
            ),
            (id, proptest::collection::vec((id, any::<u64>()), 0..4)).prop_map(
                |(source_id, segments)| Op::DropSegments {
                    source_id,
                    segments
                }
            ),
            (id, id, any::<i64>()).prop_map(|(source_id, stream_id, through_ts)| {
                Op::RetireRows {
                    source_id,
                    stream_id,
                    through_ts,
                }
            }),
            (
                id,
                ".{0,8}",
                proptest::collection::vec((any::<i64>(), bytes()), 0..4)
            )
                .prop_map(|(source_id, name, rows)| Op::CallerRows {
                    source_id,
                    name,
                    rows
                }),
            (id, ".{0,8}", any::<i64>()).prop_map(|(source_id, name, below_ts)| {
                Op::DropCallerRows {
                    source_id,
                    name,
                    below_ts,
                }
            }),
            (id, any::<i64>(), any::<i64>()).prop_map(|(source_id, ts, offset_ns)| {
                Op::ClockOffset {
                    source_id,
                    ts,
                    offset_ns,
                }
            }),
            (id, any::<i64>()).prop_map(|(source_id, below_ts)| Op::DropClockOffsets {
                source_id,
                below_ts
            }),
            (id, any::<u8>(), ".{0,8}", any::<i64>()).prop_map(|(source_id, kind, name, ts)| {
                Op::Bound {
                    source_id,
                    kind,
                    name,
                    ts,
                }
            }),
            (id, map(), proptest::collection::vec(".{0,4}", 0..3)).prop_map(
                |(source_id, set, remove)| Op::PatchMetadata {
                    source_id,
                    set,
                    remove
                }
            ),
            (id, map()).prop_map(|(source_id, labels)| Op::SetLabels { source_id, labels }),
            (id, map(), map()).prop_map(|(source_id, labels, metadata)| Op::SetIdentity {
                source_id,
                labels,
                metadata
            }),
            (id, ".{0,8}").prop_map(|(source_id, origin)| Op::SetOrigin { source_id, origin }),
            (id, any::<i64>()).prop_map(|(source_id, interval_ns)| {
                Op::SetHeartbeatInterval {
                    source_id,
                    interval_ns,
                }
            }),
            proptest::collection::vec((id, any::<u64>()), 0..4)
                .prop_map(|beats| Op::Beat { beats }),
            (id, any::<bool>()).prop_map(|(source_id, complete)| Op::SetComplete {
                source_id,
                complete
            }),
            (
                (".{0,8}", ".{0,8}", ".{0,8}"),
                proptest::option::of((".{0,8}", bytes())),
                any::<i64>(),
                proptest::option::of(".{0,8}")
            )
                .prop_map(|((uuid, kind, name), content, c, supersedes)| {
                    Op::PutDocument(PutDocument {
                        uuid,
                        kind,
                        name,
                        content,
                        created_wall_ns: c,
                        supersedes,
                    })
                }),
            (id, id, any::<Option<i64>>()).prop_map(|(source_id, stream_id, floor)| {
                Op::ResetStream {
                    source_id,
                    stream_id,
                    floor,
                }
            }),
        ]
    }

    /// Replace each blob in a decoded op with the body bytes it names.
    pub(crate) fn resolve(op: Op<Blob>, body: &[u8]) -> Op<Vec<u8>> {
        let b = |b: Blob| body[b.offset as usize..b.offset as usize + b.len as usize].to_vec();
        match op {
            Op::WalRows { source_id, rows } => Op::WalRows {
                source_id,
                rows: rows
                    .into_iter()
                    .map(|r| WalRowOp {
                        stream_id: r.stream_id,
                        ts: r.ts,
                        wall_offset: r.wall_offset,
                        row: b(r.row),
                    })
                    .collect(),
            },
            Op::CarryRows {
                source_id,
                stream_id,
                through_ts,
                rows,
            } => Op::CarryRows {
                source_id,
                stream_id,
                through_ts,
                rows: rows
                    .into_iter()
                    .map(|r| CarryRowOp {
                        ts: r.ts,
                        wall_offset: r.wall_offset,
                        row: b(r.row),
                    })
                    .collect(),
            },
            Op::Segment(s) => Op::Segment(SegmentOp {
                source_id: s.source_id,
                stream_id: s.stream_id,
                seq: s.seq,
                rows: s.rows,
                first_ts: s.first_ts,
                last_ts: s.last_ts,
                dropped_leading: s.dropped_leading,
                data: b(s.data),
                index: s.index.map(b),
            }),
            Op::SegmentIndex {
                source_id,
                stream_id,
                seq,
                index,
            } => Op::SegmentIndex {
                source_id,
                stream_id,
                seq,
                index: index.map(b),
            },
            Op::CallerRows {
                source_id,
                name,
                rows,
            } => Op::CallerRows {
                source_id,
                name,
                rows: rows.into_iter().map(|(ts, r)| (ts, b(r))).collect(),
            },
            Op::PutDocument(d) => Op::PutDocument(PutDocument {
                uuid: d.uuid,
                kind: d.kind,
                name: d.name,
                content: d.content.map(|(s, body)| (s, b(body))),
                created_wall_ns: d.created_wall_ns,
                supersedes: d.supersedes,
            }),
            Op::AddSource(a) => Op::AddSource(a),
            Op::DefineStream {
                source_id,
                stream_id,
                name,
            } => Op::DefineStream {
                source_id,
                stream_id,
                name,
            },
            Op::DropSegments {
                source_id,
                segments,
            } => Op::DropSegments {
                source_id,
                segments,
            },
            Op::RetireRows {
                source_id,
                stream_id,
                through_ts,
            } => Op::RetireRows {
                source_id,
                stream_id,
                through_ts,
            },
            Op::DropCallerRows {
                source_id,
                name,
                below_ts,
            } => Op::DropCallerRows {
                source_id,
                name,
                below_ts,
            },
            Op::ClockOffset {
                source_id,
                ts,
                offset_ns,
            } => Op::ClockOffset {
                source_id,
                ts,
                offset_ns,
            },
            Op::DropClockOffsets {
                source_id,
                below_ts,
            } => Op::DropClockOffsets {
                source_id,
                below_ts,
            },
            Op::Bound {
                source_id,
                kind,
                name,
                ts,
            } => Op::Bound {
                source_id,
                kind,
                name,
                ts,
            },
            Op::PatchMetadata {
                source_id,
                set,
                remove,
            } => Op::PatchMetadata {
                source_id,
                set,
                remove,
            },
            Op::SetLabels { source_id, labels } => Op::SetLabels { source_id, labels },
            Op::SetIdentity {
                source_id,
                labels,
                metadata,
            } => Op::SetIdentity {
                source_id,
                labels,
                metadata,
            },
            Op::SetOrigin { source_id, origin } => Op::SetOrigin { source_id, origin },
            Op::SetHeartbeatInterval {
                source_id,
                interval_ns,
            } => Op::SetHeartbeatInterval {
                source_id,
                interval_ns,
            },
            Op::Beat { beats } => Op::Beat { beats },
            Op::SetComplete {
                source_id,
                complete,
            } => Op::SetComplete {
                source_id,
                complete,
            },
            Op::ResetStream {
                source_id,
                stream_id,
                floor,
            } => Op::ResetStream {
                source_id,
                stream_id,
                floor,
            },
            Op::Unknown { code } => Op::Unknown { code },
        }
    }

    proptest! {
        // Every operation, in any order, decodes to what was encoded, with
        // its blobs' bytes and CRCs intact.
        #[test]
        fn every_operation_round_trips(ops in proptest::collection::vec(any_op(), 0..8)) {
            let (meta, body) = encode_commit(&ops);
            let decoded = decode_commit(&meta, body.len() as u64).unwrap();
            prop_assert!(!decoded.skipped);
            let mut back = Vec::new();
            for op in decoded.ops {
                let check = |b: Blob| {
                    let bytes = &body[b.offset as usize..b.offset as usize + b.len as usize];
                    assert_eq!(crc32c::crc32c(bytes), b.crc);
                };
                visit_blobs(&op, check);
                back.push(resolve(op, &body));
            }
            prop_assert_eq!(back, ops);
        }
    }

    fn visit_blobs(op: &Op<Blob>, mut f: impl FnMut(Blob)) {
        match op {
            Op::WalRows { rows, .. } => rows.iter().for_each(|r| f(r.row)),
            Op::CarryRows { rows, .. } => rows.iter().for_each(|r| f(r.row)),
            Op::Segment(s) => {
                f(s.data);
                s.index.iter().for_each(|&i| f(i));
            }
            Op::SegmentIndex { index, .. } => index.iter().for_each(|&i| f(i)),
            Op::CallerRows { rows, .. } => rows.iter().for_each(|r| f(r.1)),
            Op::PutDocument(d) => d.content.iter().for_each(|c| f(c.1)),
            _ => {}
        }
    }

    #[test]
    fn an_unknown_operation_without_the_high_bit_is_skipped_and_flagged() {
        let mut meta = Vec::new();
        meta.put_u32(2);
        // No fields, so only the unknown code can set `skipped`, not the
        // trailing-field rule.
        meta.put_u8(0x7f);
        meta.put_u32(0);
        meta.put_u8(20);
        meta.put_u32(5);
        meta.put_u32(7);
        meta.put_u8(1);
        let decoded = decode_commit(&meta, 0).unwrap();
        assert!(decoded.skipped);
        assert_eq!(
            decoded.ops,
            vec![
                Op::Unknown { code: 0x7f },
                Op::SetComplete {
                    source_id: 7,
                    complete: true
                }
            ]
        );
    }

    #[test]
    fn an_unknown_operation_with_the_high_bit_is_refused() {
        let mut meta = Vec::new();
        meta.put_u32(1);
        meta.put_u8(0xff);
        meta.put_u32(0);
        assert_eq!(
            decode_commit(&meta, 0),
            Err(CommitError::MustUnderstand(0xff))
        );
    }

    #[test]
    fn a_trailing_field_after_known_fields_is_skipped_and_flagged() {
        let mut meta = Vec::new();
        meta.put_u32(1);
        meta.put_u8(20);
        meta.put_u32(6);
        meta.put_u32(7);
        meta.put_u8(0);
        meta.put_u8(9);
        let decoded = decode_commit(&meta, 0).unwrap();
        assert!(decoded.skipped);
        assert_eq!(
            decoded.ops,
            vec![Op::SetComplete {
                source_id: 7,
                complete: false
            }]
        );
    }

    #[test]
    fn a_blob_outside_the_body_is_reported_apart_from_a_malformed_meta() {
        let ops = vec![Op::CallerRows {
            source_id: 1,
            name: "n".into(),
            rows: vec![(1, vec![0u8; 10])],
        }];
        let (meta, body) = encode_commit(&ops);
        assert!(decode_commit(&meta, body.len() as u64).is_ok());
        assert!(matches!(
            decode_commit(&meta, body.len() as u64 - 1),
            Err(CommitError::BlobOutside(_))
        ));
        assert!(matches!(
            decode_commit(&meta[..meta.len() - 1], body.len() as u64),
            Err(CommitError::Malformed(_))
        ));
    }
}
