//! The in-memory catalog (FORMAT-v6.md §4): the state a reader builds from
//! the newest index and the commits after it, and what the writer checks a
//! commit against before writing it.
//!
//! [`Catalog::apply_commit`] is the meaning of each operation of §3.2. It is
//! the one place that meaning is written: the writer applies the operations
//! it decoded from the record it is about to append, and a reader applies
//! what it decodes from the file.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use super::codec::{Blob, FileId, Ref};
use super::ops::{Op, BOUND_CALLER_ROWS, BOUND_STREAM};
use crate::error::Error;

/// A sealed segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Segment {
    pub(crate) rows: u64,
    pub(crate) first_ts: i64,
    pub(crate) last_ts: i64,
    pub(crate) dropped_leading: u64,
    pub(crate) data: Ref,
    pub(crate) index: Option<Ref>,
}

/// A live row: where its bytes are, and the record that holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LiveRow {
    pub(crate) record: u64,
    pub(crate) wall_offset: i64,
    pub(crate) row: Ref,
}

/// A stream of one source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stream {
    pub(crate) name: String,
    /// The liveness floor (§5.1): rows at or below it are not live.
    pub(crate) wal_floor: Option<i64>,
    /// The offset of the record holding the stream's newest `ResetStream`.
    /// Rows in earlier records are not live.
    pub(crate) rows_from: Option<u64>,
    /// The newest `CarryRows` since `rows_from`, as `(record offset,
    /// through_ts)`: rows in earlier records at or below `through_ts` are
    /// not live.
    pub(crate) carry: Option<(u64, i64)>,
    pub(crate) segments: BTreeMap<u64, Segment>,
    /// The live rows by timestamp; one per `ts` (§5.2).
    pub(crate) live: BTreeMap<i64, LiveRow>,
}

impl Stream {
    fn new(name: String) -> Self {
        Stream {
            name,
            wal_floor: None,
            rows_from: None,
            carry: None,
            segments: BTreeMap::new(),
            live: BTreeMap::new(),
        }
    }

    /// `(count, first_ts, last_ts)` of the live rows, as the index's
    /// `Streams.live` records it.
    pub(crate) fn live_summary(&self) -> Option<(u64, i64, i64)> {
        let first = *self.live.keys().next()?;
        let last = *self.live.keys().next_back()?;
        Some((self.live.len() as u64, first, last))
    }

    /// Would a row with `ts` in the record at `record` be live under this
    /// stream's floor, reset and carry? The rule of §5.1 that open applies
    /// to the rows of `LiveRecords` entries.
    pub(crate) fn admits(&self, record: u64, ts: i64) -> bool {
        self.wal_floor.is_none_or(|f| ts > f)
            && self.rows_from.is_none_or(|r| record >= r)
            && self
                .carry
                .is_none_or(|(at, through)| record >= at || ts > through)
    }

    /// Remove the live rows `keep` refuses, noting them in `log`.
    fn retain_live(&mut self, at: (u32, u32), log: &mut Log, keep: impl Fn(i64, &LiveRow) -> bool) {
        if !log.on() {
            self.live.retain(|&ts, r| keep(ts, r));
            return;
        }
        let mut removed = BTreeMap::new();
        self.live.retain(|&ts, r| {
            let kept = keep(ts, r);
            if !kept {
                removed.insert(ts, *r);
            }
            kept
        });
        if !removed.is_empty() {
            log.push(|| Undo::LiveRemoved(at.0, at.1, removed));
        }
    }

    /// Note the stream's floor, reset and carry in `log`, before a change.
    fn note_state(&self, at: (u32, u32), log: &mut Log) {
        log.push(|| Undo::StreamState(at.0, at.1, self.wal_floor, self.rows_from, self.carry));
    }

    fn raise_floor(&mut self, at: (u32, u32), log: &mut Log, to: i64) {
        self.note_state(at, log);
        let floor = self.wal_floor.map_or(to, |f| f.max(to));
        self.wal_floor = Some(floor);
        self.retain_live(at, log, |ts, _| ts > floor);
    }
}

/// One `CallerRows` operation's rows, as `CallerRuns` lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CallerRun {
    pub(crate) record: u64,
    pub(crate) op_index: u32,
    pub(crate) first_ts: i64,
    pub(crate) last_ts: i64,
    pub(crate) count: u32,
    /// The run's clip: its rows with `ts` below this are not read. Set or
    /// raised by each `DropCallerRows` of the name that applies after the
    /// run; `None` when none has.
    pub(crate) below_ts: Option<i64>,
}

impl CallerRun {
    /// Whether a read returns this run's row at `ts`.
    pub(crate) fn reads(&self, ts: i64) -> bool {
        self.below_ts.is_none_or(|b| ts >= b)
    }
}

/// One caller-row name of a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallerName {
    /// Runs in file order. A drop removes the runs wholly below its
    /// `below_ts` and clips the rest; a run appended after the drop is not
    /// clipped by it, so a row below an earlier drop is read, as in v5.
    /// A name with no runs is not held.
    pub(crate) runs: Vec<CallerRun>,
}

/// A source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Source {
    pub(crate) uuid: String,
    pub(crate) origin: Option<String>,
    pub(crate) labels: BTreeMap<String, String>,
    pub(crate) metadata: BTreeMap<String, String>,
    pub(crate) clock_anchor_wall_ns: i64,
    pub(crate) complete: bool,
    pub(crate) heartbeat: Option<u64>,
    pub(crate) heartbeat_interval_ns: Option<i64>,
    pub(crate) streams: BTreeMap<u32, Stream>,
    pub(crate) clock_offsets: BTreeMap<i64, i64>,
    pub(crate) caller: BTreeMap<String, CallerName>,
}

impl Source {
    pub(crate) fn stream_id(&self, name: &str) -> Option<u32> {
        self.streams
            .iter()
            .find_map(|(&id, s)| (s.name == name).then_some(id))
    }

    /// The id the next `DefineStream` must use: streams are never removed,
    /// so one more than the highest. `None` when the ids are exhausted.
    pub(crate) fn next_stream_id(&self) -> Option<u32> {
        self.streams
            .keys()
            .next_back()
            .map_or(Some(1), |&id| id.checked_add(1))
    }
}

/// A document revision (`FORMAT.md` §3.6); its id is its position in
/// [`Catalog::documents`] plus one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Document {
    pub(crate) uuid: String,
    pub(crate) kind: String,
    pub(crate) name: String,
    pub(crate) content: Option<(String, Ref)>,
    pub(crate) created_wall_ns: i64,
    pub(crate) supersedes: Option<String>,
}

/// The catalog as of one record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Catalog {
    pub(crate) file_uuid: FileId,
    /// The id the next `AddSource` must use.
    pub(crate) next_source_id: u32,
    pub(crate) sources: BTreeMap<u32, Source>,
    /// `(source_id, kind, name)` to the bound's `ts` (`FORMAT.md` §3.7).
    pub(crate) bounds: BTreeMap<(u32, u8, String), i64>,
    pub(crate) documents: Vec<Document>,
    /// A record, operation, section or trailing field was skipped because
    /// this build does not implement it. A writer refuses the file (§2.3).
    pub(crate) skipped_unknown: bool,
}

fn invalid(detail: impl Into<String>) -> Error {
    Error::Message(detail.into())
}

/// One change [`Catalog::apply`] made, holding what undoes it. Streams are
/// `(source_id, stream_id)`.
#[derive(Debug)]
enum Undo {
    NextSourceId(u32),
    AddedSource(u32),
    DefinedStream(u32, u32),
    LiveInserted(u32, u32, i64),
    LiveRemoved(u32, u32, BTreeMap<i64, LiveRow>),
    /// A stream's `wal_floor`, `rows_from` and `carry` before the change.
    StreamState(u32, u32, Option<i64>, Option<u64>, Option<(u64, i64)>),
    SegmentInserted(u32, u32, u64),
    SegmentRemoved(u32, u32, u64, Segment),
    SegmentIndex(u32, u32, u64, Option<Ref>),
    /// A run pushed to a caller-row name, and whether the name was held.
    CallerRun(u32, String, bool),
    /// A caller-row name's runs before a drop.
    Caller(u32, String, CallerName),
    ClockOffsetInserted(u32, i64),
    ClockOffsetsRemoved(u32, BTreeMap<i64, i64>),
    Bound((u32, u8, String), Option<i64>),
    /// Metadata keys' values before a patch; `None` when not held.
    MetadataKeys(u32, Vec<(String, Option<String>)>),
    Labels(u32, BTreeMap<String, String>),
    Metadata(u32, BTreeMap<String, String>),
    Origin(u32, Option<String>),
    HeartbeatInterval(u32, Option<i64>),
    Heartbeat(u32, Option<u64>),
    Complete(u32, bool),
    PushedDocument,
    SkippedUnknown(bool),
}

/// The changes one commit made, in order, while the writer applies it
/// ([`Catalog::try_commit`]); off for a reader, which drops the catalog on
/// `Err`.
#[derive(Debug)]
struct Log(Option<Vec<Undo>>);

impl Log {
    fn on(&self) -> bool {
        self.0.is_some()
    }

    fn push(&mut self, undo: impl FnOnce() -> Undo) {
        if let Some(steps) = &mut self.0 {
            steps.push(undo());
        }
    }
}

/// What [`Catalog::try_commit`] changed, for [`Catalog::revert`].
#[derive(Debug)]
#[must_use = "a commit that is not kept must be reverted"]
pub(crate) struct Applied(Vec<Undo>);

impl Applied {
    /// The undo steps' kinds, for a test that every kind is exercised.
    #[cfg(test)]
    fn kinds(&self) -> BTreeSet<std::mem::Discriminant<Undo>> {
        self.0.iter().map(std::mem::discriminant).collect()
    }
}

impl Catalog {
    /// The empty catalog of a new file.
    pub(crate) fn new(file_uuid: FileId) -> Self {
        Catalog {
            file_uuid,
            next_source_id: 1,
            sources: BTreeMap::new(),
            bounds: BTreeMap::new(),
            documents: Vec::new(),
            skipped_unknown: false,
        }
    }

    fn source(&mut self, id: u32) -> Result<&mut Source, Error> {
        self.sources
            .get_mut(&id)
            .ok_or_else(|| invalid(format!("source {id} does not exist")))
    }

    fn stream(&mut self, source_id: u32, stream_id: u32) -> Result<&mut Stream, Error> {
        self.source(source_id)?
            .streams
            .get_mut(&stream_id)
            .ok_or_else(|| {
                invalid(format!(
                    "stream {stream_id} of source {source_id} does not exist"
                ))
            })
    }

    /// Offsets of every record holding a live row: the index's
    /// `LiveRecords`.
    pub(crate) fn live_records(&self) -> BTreeSet<u64> {
        self.sources
            .values()
            .flat_map(|s| s.streams.values())
            .flat_map(|st| st.live.values().map(|r| r.record))
            .collect()
    }

    /// Apply one commit's operations, in order, as the record at
    /// `record_offset` whose body starts at `body_start`.
    ///
    /// On `Err` the catalog may hold some of the operations, and a reader
    /// reports the archive as damaged and drops it. The writer uses
    /// [`try_commit`](Self::try_commit), which leaves the catalog as it was.
    ///
    /// Two orderings within one record are refused because open could not
    /// rebuild the same live rows from the index (§4.2): a `ResetStream` of
    /// a stream after a row of that stream, and a `CarryRows` of a stream
    /// after a row of that stream. A row there would be live by the forward
    /// read and not by the floor, reset and carry the index records, or the
    /// other way round. The writer builds commits that hold neither.
    pub(crate) fn apply_commit(
        &mut self,
        record_offset: u64,
        body_start: u64,
        ops: &[Op<Blob>],
    ) -> Result<(), Error> {
        self.apply_logged(record_offset, body_start, ops, &mut Log(None))
    }

    /// [`apply_commit`](Self::apply_commit), for the writer: on `Err` the
    /// catalog is as it was, with the same error. On `Ok` the commit is
    /// applied, and [`revert`](Self::revert) with what this returns undoes
    /// it, for a commit that is checked and not kept or whose append fails.
    ///
    /// This takes the place of applying the commit to a copy of the whole
    /// catalog: it changes only what the operations name, and keeps what
    /// each change replaced.
    pub(crate) fn try_commit(
        &mut self,
        record_offset: u64,
        body_start: u64,
        ops: &[Op<Blob>],
    ) -> Result<Applied, Error> {
        let mut log = Log(Some(Vec::new()));
        let applied = self.apply_logged(record_offset, body_start, ops, &mut log);
        let steps = log.0.unwrap_or_default();
        match applied {
            Ok(()) => Ok(Applied(steps)),
            Err(e) => {
                self.revert(Applied(steps));
                Err(e)
            }
        }
    }

    /// Undo what [`try_commit`](Self::try_commit) applied, newest change
    /// first. The catalog must not have changed since.
    pub(crate) fn revert(&mut self, applied: Applied) {
        for step in applied.0.into_iter().rev() {
            self.undo(step);
        }
    }

    fn undo(&mut self, step: Undo) {
        // Each step names what its change made or changed, so the lookups
        // below find it.
        fn src(c: &mut Catalog, s: u32) -> &mut Source {
            c.sources.get_mut(&s).expect("undo: source held")
        }
        fn st(c: &mut Catalog, s: u32, t: u32) -> &mut Stream {
            src(c, s).streams.get_mut(&t).expect("undo: stream held")
        }
        match step {
            Undo::NextSourceId(id) => self.next_source_id = id,
            Undo::AddedSource(id) => {
                self.sources.remove(&id);
            }
            Undo::DefinedStream(s, t) => {
                src(self, s).streams.remove(&t);
            }
            Undo::LiveInserted(s, t, ts) => {
                st(self, s, t).live.remove(&ts);
            }
            Undo::LiveRemoved(s, t, mut rows) => {
                let live = &mut st(self, s, t).live;
                if live.is_empty() {
                    *live = rows;
                } else {
                    live.append(&mut rows);
                }
            }
            Undo::StreamState(s, t, wal_floor, rows_from, carry) => {
                let stream = st(self, s, t);
                stream.wal_floor = wal_floor;
                stream.rows_from = rows_from;
                stream.carry = carry;
            }
            Undo::SegmentInserted(s, t, seq) => {
                st(self, s, t).segments.remove(&seq);
            }
            Undo::SegmentRemoved(s, t, seq, seg) => {
                st(self, s, t).segments.insert(seq, seg);
            }
            Undo::SegmentIndex(s, t, seq, index) => {
                st(self, s, t)
                    .segments
                    .get_mut(&seq)
                    .expect("undo: segment held")
                    .index = index;
            }
            Undo::CallerRun(s, name, held) => {
                let caller = &mut src(self, s).caller;
                if held {
                    caller.get_mut(&name).expect("undo: name held").runs.pop();
                } else {
                    caller.remove(&name);
                }
            }
            Undo::Caller(s, name, runs) => {
                src(self, s).caller.insert(name, runs);
            }
            Undo::ClockOffsetInserted(s, ts) => {
                src(self, s).clock_offsets.remove(&ts);
            }
            Undo::ClockOffsetsRemoved(s, mut removed) => {
                src(self, s).clock_offsets.append(&mut removed);
            }
            Undo::Bound(key, was) => match was {
                Some(ts) => {
                    self.bounds.insert(key, ts);
                }
                None => {
                    self.bounds.remove(&key);
                }
            },
            Undo::MetadataKeys(s, was) => {
                let metadata = &mut src(self, s).metadata;
                for (k, v) in was.into_iter().rev() {
                    match v {
                        Some(v) => metadata.insert(k, v),
                        None => metadata.remove(&k),
                    };
                }
            }
            Undo::Labels(s, labels) => src(self, s).labels = labels,
            Undo::Metadata(s, metadata) => src(self, s).metadata = metadata,
            Undo::Origin(s, origin) => src(self, s).origin = origin,
            Undo::HeartbeatInterval(s, v) => src(self, s).heartbeat_interval_ns = v,
            Undo::Heartbeat(s, v) => src(self, s).heartbeat = v,
            Undo::Complete(s, v) => src(self, s).complete = v,
            Undo::PushedDocument => {
                self.documents.pop();
            }
            Undo::SkippedUnknown(v) => self.skipped_unknown = v,
        }
    }

    fn apply_logged(
        &mut self,
        record_offset: u64,
        body_start: u64,
        ops: &[Op<Blob>],
        log: &mut Log,
    ) -> Result<(), Error> {
        let mut rows_in_record: BTreeSet<(u32, u32)> = BTreeSet::new();
        for (i, op) in ops.iter().enumerate() {
            self.apply(record_offset, body_start, i, op, &mut rows_in_record, log)
                .map_err(|e| match e {
                    Error::Message(m) => invalid(format!("operation {i}: {m}")),
                    other => other,
                })?;
        }
        Ok(())
    }

    fn apply(
        &mut self,
        record: u64,
        body_start: u64,
        op_index: usize,
        op: &Op<Blob>,
        rows_in_record: &mut BTreeSet<(u32, u32)>,
        log: &mut Log,
    ) -> Result<(), Error> {
        match op {
            Op::AddSource(a) => {
                if a.source_id != self.next_source_id {
                    return Err(invalid(format!(
                        "AddSource assigns id {}, the next id is {}",
                        a.source_id, self.next_source_id
                    )));
                }
                if self.sources.values().any(|s| s.uuid == a.uuid) {
                    return Err(Error::DuplicateSource {
                        uuid: a.uuid.clone(),
                    });
                }
                let next = self
                    .next_source_id
                    .checked_add(1)
                    .ok_or_else(|| invalid("source ids exhausted"))?;
                log.push(|| Undo::NextSourceId(self.next_source_id));
                self.next_source_id = next;
                // `source_id` was the next id, so no source holds it.
                log.push(|| Undo::AddedSource(a.source_id));
                self.sources.insert(
                    a.source_id,
                    Source {
                        uuid: a.uuid.clone(),
                        origin: a.origin.clone(),
                        labels: a.labels.clone(),
                        metadata: a.metadata.clone(),
                        clock_anchor_wall_ns: a.clock_anchor_wall_ns,
                        complete: a.complete,
                        heartbeat: a.heartbeat,
                        heartbeat_interval_ns: a.heartbeat_interval_ns,
                        streams: BTreeMap::new(),
                        clock_offsets: BTreeMap::new(),
                        caller: BTreeMap::new(),
                    },
                );
            }
            Op::DefineStream {
                source_id,
                stream_id,
                name,
            } => {
                let source = self.source(*source_id)?;
                let next = source
                    .next_stream_id()
                    .ok_or_else(|| invalid("stream ids exhausted"))?;
                if *stream_id != next {
                    return Err(invalid(format!(
                        "DefineStream assigns id {stream_id}, the next id is {next}"
                    )));
                }
                if source.stream_id(name).is_some() {
                    return Err(invalid(format!("stream {name:?} is already defined")));
                }
                // `stream_id` is above every held id, so none holds it.
                log.push(|| Undo::DefinedStream(*source_id, *stream_id));
                source.streams.insert(*stream_id, Stream::new(name.clone()));
            }
            Op::WalRows { source_id, rows } => {
                let source = self.source(*source_id)?;
                for r in rows {
                    let stream = source
                        .streams
                        .get_mut(&r.stream_id)
                        .ok_or_else(|| invalid(format!("stream {} does not exist", r.stream_id)))?;
                    rows_in_record.insert((*source_id, r.stream_id));
                    // A row at or below the floor is not live (§5.1); the
                    // writer drops such rows before building the record.
                    if stream.wal_floor.is_some_and(|f| r.ts <= f) {
                        continue;
                    }
                    if stream.live.contains_key(&r.ts) {
                        return Err(invalid(format!(
                            "a second live row at ts {} on stream {}",
                            r.ts, r.stream_id
                        )));
                    }
                    log.push(|| Undo::LiveInserted(*source_id, r.stream_id, r.ts));
                    stream.live.insert(
                        r.ts,
                        LiveRow {
                            record,
                            wall_offset: r.wall_offset,
                            row: r.row.at(body_start),
                        },
                    );
                }
            }
            Op::CarryRows {
                source_id,
                stream_id,
                through_ts,
                rows,
            } => {
                if !rows_in_record.insert((*source_id, *stream_id)) {
                    return Err(invalid(format!(
                        "CarryRows of stream {stream_id} after a row of it in the same record"
                    )));
                }
                let at = (*source_id, *stream_id);
                let stream = self.stream(*source_id, *stream_id)?;
                if let Some((_, prev)) = stream.carry {
                    if *through_ts < prev {
                        return Err(invalid(format!(
                            "CarryRows through {through_ts} is below the previous carry's {prev}"
                        )));
                    }
                }
                stream.retain_live(at, log, |ts, r| r.record >= record || ts > *through_ts);
                for r in rows {
                    if r.ts > *through_ts || stream.wal_floor.is_some_and(|f| r.ts <= f) {
                        return Err(invalid(format!(
                            "carried row at ts {} is above through_ts or not live",
                            r.ts
                        )));
                    }
                    if stream.live.contains_key(&r.ts) {
                        return Err(invalid(format!("a second live row at ts {}", r.ts)));
                    }
                    log.push(|| Undo::LiveInserted(at.0, at.1, r.ts));
                    stream.live.insert(
                        r.ts,
                        LiveRow {
                            record,
                            wall_offset: r.wall_offset,
                            row: r.row.at(body_start),
                        },
                    );
                }
                stream.note_state(at, log);
                stream.carry = Some((record, *through_ts));
            }
            Op::Segment(s) => {
                let at = (s.source_id, s.stream_id);
                let stream = self.stream(s.source_id, s.stream_id)?;
                if s.first_ts > s.last_ts {
                    return Err(invalid(format!(
                        "segment {} has first_ts {} above last_ts {}",
                        s.seq, s.first_ts, s.last_ts
                    )));
                }
                if stream.segments.contains_key(&s.seq) {
                    return Err(invalid(format!("segment {} already exists", s.seq)));
                }
                if let Some((_, prev)) = stream.segments.range(..s.seq).next_back() {
                    if prev.last_ts >= s.first_ts {
                        return Err(invalid(format!(
                            "segment {} starts at {}, not after the previous segment's {}",
                            s.seq, s.first_ts, prev.last_ts
                        )));
                    }
                }
                if let Some((_, next)) = stream
                    .segments
                    .range((Bound::Excluded(s.seq), Bound::Unbounded))
                    .next()
                {
                    if next.first_ts <= s.last_ts {
                        return Err(invalid(format!(
                            "segment {} ends at {}, not before the next segment's {}",
                            s.seq, s.last_ts, next.first_ts
                        )));
                    }
                }
                log.push(|| Undo::SegmentInserted(at.0, at.1, s.seq));
                stream.segments.insert(
                    s.seq,
                    Segment {
                        rows: s.rows,
                        first_ts: s.first_ts,
                        last_ts: s.last_ts,
                        dropped_leading: s.dropped_leading,
                        data: s.data.at(body_start),
                        index: s.index.map(|i| i.at(body_start)),
                    },
                );
                stream.raise_floor(at, log, s.last_ts);
            }
            Op::SegmentIndex {
                source_id,
                stream_id,
                seq,
                index,
            } => {
                let stream = self.stream(*source_id, *stream_id)?;
                let seg = stream
                    .segments
                    .get_mut(seq)
                    .ok_or_else(|| invalid(format!("segment {seq} does not exist")))?;
                log.push(|| Undo::SegmentIndex(*source_id, *stream_id, *seq, seg.index));
                seg.index = index.map(|i| i.at(body_start));
            }
            Op::DropSegments {
                source_id,
                segments,
            } => {
                for (stream_id, seq) in segments {
                    let stream = self.stream(*source_id, *stream_id)?;
                    let Some(seg) = stream.segments.remove(seq) else {
                        return Err(invalid(format!("segment {seq} does not exist")));
                    };
                    log.push(|| Undo::SegmentRemoved(*source_id, *stream_id, *seq, seg));
                }
            }
            Op::RetireRows {
                source_id,
                stream_id,
                through_ts,
            } => {
                self.stream(*source_id, *stream_id)?.raise_floor(
                    (*source_id, *stream_id),
                    log,
                    *through_ts,
                );
            }
            Op::CallerRows {
                source_id,
                name,
                rows,
            } => {
                let source = self.source(*source_id)?;
                let first_ts = rows.iter().map(|r| r.0).min();
                let last_ts = rows.iter().map(|r| r.0).max();
                if let (Some(first_ts), Some(last_ts)) = (first_ts, last_ts) {
                    let held = source.caller.contains_key(name);
                    log.push(|| Undo::CallerRun(*source_id, name.clone(), held));
                    let entry = source
                        .caller
                        .entry(name.clone())
                        .or_insert(CallerName { runs: Vec::new() });
                    entry.runs.push(CallerRun {
                        record,
                        op_index: u32::try_from(op_index).expect("op count is a u32"),
                        first_ts,
                        last_ts,
                        count: u32::try_from(rows.len()).expect("row count is a u32"),
                        below_ts: None,
                    });
                }
            }
            Op::DropCallerRows {
                source_id,
                name,
                below_ts,
            } => {
                let source = self.source(*source_id)?;
                if let Some(entry) = source.caller.get_mut(name) {
                    log.push(|| Undo::Caller(*source_id, name.clone(), entry.clone()));
                    for run in &mut entry.runs {
                        run.below_ts = Some(run.below_ts.map_or(*below_ts, |b| b.max(*below_ts)));
                    }
                    entry
                        .runs
                        .retain(|r| r.below_ts.is_none_or(|b| r.last_ts >= b));
                    if entry.runs.is_empty() {
                        source.caller.remove(name);
                    }
                }
            }
            Op::ClockOffset {
                source_id,
                ts,
                offset_ns,
            } => {
                let offsets = &mut self.source(*source_id)?.clock_offsets;
                if !offsets.contains_key(ts) {
                    log.push(|| Undo::ClockOffsetInserted(*source_id, *ts));
                    offsets.insert(*ts, *offset_ns);
                }
            }
            Op::DropClockOffsets {
                source_id,
                below_ts,
            } => {
                let offsets = &mut self.source(*source_id)?.clock_offsets;
                let kept = offsets.split_off(below_ts);
                let removed = std::mem::replace(offsets, kept);
                if !removed.is_empty() {
                    log.push(|| Undo::ClockOffsetsRemoved(*source_id, removed));
                }
            }
            Op::Bound {
                source_id,
                kind,
                name,
                ts,
            } => {
                self.source(*source_id)?;
                if *kind != BOUND_STREAM && *kind != BOUND_CALLER_ROWS {
                    return Err(invalid(format!("bound kind {kind} is not 0 or 1")));
                }
                let key = (*source_id, *kind, name.clone());
                let was = self.bounds.get(&key).copied();
                if was.is_none_or(|held| held < *ts) {
                    log.push(|| Undo::Bound(key.clone(), was));
                    self.bounds.insert(key, *ts);
                }
            }
            Op::PatchMetadata {
                source_id,
                set,
                remove,
            } => {
                let source = self.source(*source_id)?;
                let mut was = Vec::new();
                for (k, v) in set {
                    let old = source.metadata.insert(k.clone(), v.clone());
                    if log.on() {
                        was.push((k.clone(), old));
                    }
                }
                for k in remove {
                    let old = source.metadata.remove(k);
                    if log.on() && old.is_some() {
                        was.push((k.clone(), old));
                    }
                }
                log.push(|| Undo::MetadataKeys(*source_id, was));
            }
            Op::SetLabels { source_id, labels } => {
                let old = std::mem::replace(&mut self.source(*source_id)?.labels, labels.clone());
                log.push(|| Undo::Labels(*source_id, old));
            }
            Op::SetIdentity {
                source_id,
                labels,
                metadata,
            } => {
                let source = self.source(*source_id)?;
                let old_labels = std::mem::replace(&mut source.labels, labels.clone());
                log.push(|| Undo::Labels(*source_id, old_labels));
                let old_metadata = std::mem::replace(&mut source.metadata, metadata.clone());
                log.push(|| Undo::Metadata(*source_id, old_metadata));
            }
            Op::SetOrigin { source_id, origin } => {
                let old = self.source(*source_id)?.origin.replace(origin.clone());
                log.push(|| Undo::Origin(*source_id, old));
            }
            Op::SetHeartbeatInterval {
                source_id,
                interval_ns,
            } => {
                let old = self
                    .source(*source_id)?
                    .heartbeat_interval_ns
                    .replace(*interval_ns);
                log.push(|| Undo::HeartbeatInterval(*source_id, old));
            }
            Op::Beat { beats } => {
                for (source_id, heartbeat) in beats {
                    let old = self.source(*source_id)?.heartbeat.replace(*heartbeat);
                    log.push(|| Undo::Heartbeat(*source_id, old));
                }
            }
            Op::SetComplete {
                source_id,
                complete,
            } => {
                let old = std::mem::replace(&mut self.source(*source_id)?.complete, *complete);
                log.push(|| Undo::Complete(*source_id, old));
            }
            Op::PutDocument(d) => {
                log.push(|| Undo::PushedDocument);
                self.documents.push(Document {
                    uuid: d.uuid.clone(),
                    kind: d.kind.clone(),
                    name: d.name.clone(),
                    content: d
                        .content
                        .as_ref()
                        .map(|(schema, body)| (schema.clone(), body.at(body_start))),
                    created_wall_ns: d.created_wall_ns,
                    supersedes: d.supersedes.clone(),
                });
            }
            Op::ResetStream {
                source_id,
                stream_id,
                floor,
            } => {
                if rows_in_record.contains(&(*source_id, *stream_id)) {
                    return Err(invalid(format!(
                        "ResetStream of stream {stream_id} after a row of it in the same record"
                    )));
                }
                let at = (*source_id, *stream_id);
                let stream = self.stream(*source_id, *stream_id)?;
                stream.note_state(at, log);
                stream.wal_floor = *floor;
                stream.rows_from = Some(record);
                stream.carry = None;
                let old = std::mem::take(&mut stream.live);
                if !old.is_empty() {
                    log.push(|| Undo::LiveRemoved(at.0, at.1, old));
                }
            }
            Op::Unknown { .. } => {
                log.push(|| Undo::SkippedUnknown(self.skipped_unknown));
                self.skipped_unknown = true;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::v6::ops::{AddSource, CarryRowOp, SegmentOp, WalRowOp};

    fn blob(offset: u64) -> Blob {
        Blob {
            offset,
            len: 1,
            crc: 0,
        }
    }

    fn with_stream() -> Catalog {
        let mut c = Catalog::new([0; 16]);
        c.apply_commit(
            100,
            140,
            &[
                Op::AddSource(AddSource {
                    source_id: 1,
                    uuid: "u".into(),
                    origin: None,
                    labels: BTreeMap::new(),
                    metadata: BTreeMap::new(),
                    clock_anchor_wall_ns: 0,
                    complete: false,
                    heartbeat: None,
                    heartbeat_interval_ns: None,
                }),
                Op::DefineStream {
                    source_id: 1,
                    stream_id: 1,
                    name: "s".into(),
                },
            ],
        )
        .unwrap();
        c
    }

    fn rows(ts: &[i64]) -> Op<Blob> {
        Op::WalRows {
            source_id: 1,
            rows: ts
                .iter()
                .map(|&ts| WalRowOp {
                    stream_id: 1,
                    ts,
                    wall_offset: 0,
                    row: blob(0),
                })
                .collect(),
        }
    }

    #[test]
    fn a_second_live_row_at_one_ts_is_refused() {
        let mut c = with_stream();
        c.apply_commit(200, 240, &[rows(&[5])]).unwrap();
        assert!(c.apply_commit(300, 340, &[rows(&[5])]).is_err());
    }

    #[test]
    fn a_segment_raises_the_floor_and_retires_the_rows_it_covers() {
        let mut c = with_stream();
        c.apply_commit(200, 240, &[rows(&[1, 2, 3, 4])]).unwrap();
        c.apply_commit(
            300,
            340,
            &[Op::Segment(SegmentOp {
                source_id: 1,
                stream_id: 1,
                seq: 1,
                rows: 2,
                first_ts: 1,
                last_ts: 2,
                dropped_leading: 0,
                data: blob(0),
                index: None,
            })],
        )
        .unwrap();
        let s = &c.sources[&1].streams[&1];
        assert_eq!(s.wal_floor, Some(2));
        assert_eq!(s.live_summary(), Some((2, 3, 4)));
        assert_eq!(c.live_records(), BTreeSet::from([200]));
    }

    #[test]
    fn a_segment_overlapping_its_neighbour_is_refused() {
        let mut c = with_stream();
        let seg = |seq, first_ts, last_ts| {
            Op::Segment(SegmentOp {
                source_id: 1,
                stream_id: 1,
                seq,
                rows: 1,
                first_ts,
                last_ts,
                dropped_leading: 0,
                data: blob(0),
                index: None,
            })
        };
        c.apply_commit(200, 240, &[seg(1, 1, 10)]).unwrap();
        assert!(c.clone().apply_commit(300, 340, &[seg(2, 10, 20)]).is_err());
        c.apply_commit(300, 340, &[seg(2, 11, 20)]).unwrap();
    }

    #[test]
    fn a_carry_supersedes_rows_in_earlier_records() {
        let mut c = with_stream();
        c.apply_commit(200, 240, &[rows(&[1, 2])]).unwrap();
        c.apply_commit(300, 340, &[rows(&[3])]).unwrap();
        c.apply_commit(
            400,
            440,
            &[Op::CarryRows {
                source_id: 1,
                stream_id: 1,
                through_ts: 3,
                rows: [1, 2, 3]
                    .iter()
                    .map(|&ts| CarryRowOp {
                        ts,
                        wall_offset: 0,
                        row: blob(0),
                    })
                    .collect(),
            }],
        )
        .unwrap();
        assert_eq!(c.live_records(), BTreeSet::from([400]));
        let s = &c.sources[&1].streams[&1];
        assert!(!s.admits(300, 3));
        assert!(s.admits(400, 3));
    }

    #[test]
    fn a_reset_after_a_row_of_its_stream_in_one_record_is_refused() {
        let mut c = with_stream();
        let reset = Op::ResetStream {
            source_id: 1,
            stream_id: 1,
            floor: None,
        };
        assert!(c
            .clone()
            .apply_commit(200, 240, &[rows(&[1]), reset.clone()])
            .is_err());
        c.apply_commit(200, 240, &[reset, rows(&[1])]).unwrap();
    }

    #[test]
    fn an_add_source_with_a_held_uuid_is_a_duplicate_source() {
        let mut c = with_stream();
        let err = c
            .apply_commit(
                200,
                240,
                &[Op::AddSource(AddSource {
                    source_id: 2,
                    uuid: "u".into(),
                    origin: None,
                    labels: BTreeMap::new(),
                    metadata: BTreeMap::new(),
                    clock_anchor_wall_ns: 0,
                    complete: false,
                    heartbeat: None,
                    heartbeat_interval_ns: None,
                })],
            )
            .unwrap_err();
        assert!(matches!(err, Error::DuplicateSource { .. }), "{err}");
    }
}
