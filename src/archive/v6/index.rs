//! `Index` records (FORMAT-v6.md §4.1): the whole catalog as a list of
//! sections.
//!
//! An index holds no live row itself. It holds `LiveRecords`, the records
//! that do, and each stream's floor, reset and carry, from which open
//! rebuilds the live rows (§4.2); `Streams.live` is the summary that rebuild
//! must reproduce.

use std::collections::{BTreeMap, BTreeSet};

use super::catalog::{CallerName, CallerRun, Catalog, Document, Segment, Source, Stream};
use super::codec::{len32, put_opt, DecodeResult, FileId, Get, Malformed, Put, Ref};
use super::record::MUST_UNDERSTAND;
use super::region::parts::{self, NamedPart, PartRef, PARTS_SECTION};
use super::region::{RegionsSection, Space, REGIONS_SECTION};

const ARCHIVE: u16 = 1;
const SOURCES: u16 = 2;
const STREAMS: u16 = 3;
const SEGMENTS: u16 = 4;
const LIVE_RECORDS: u16 = 5;
const CALLER_RUNS: u16 = 6;
const CLOCK_OFFSETS: u16 = 7;
const BOUNDS: u16 = 8;
const DOCUMENTS: u16 = 9;

/// A decoded index: the catalog without its live rows, and what open needs
/// to rebuild them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexMeta {
    /// Every stream's `live` field is empty here; open fills it.
    pub(crate) catalog: Catalog,
    pub(crate) live_records: BTreeSet<u64>,
    /// `Streams.live` per `(source_id, stream_id)`, for streams that have
    /// live rows.
    pub(crate) live: BTreeMap<(u32, u32), (u64, i64, i64)>,
    /// The file offset this index was written at (`Archive.index_offset`),
    /// a log address in a region file. Open refuses an index read anywhere
    /// else as another file's (§4.2).
    pub(crate) offset: u64,
    /// The `Regions` section (FORMAT-v6-regions §R3), present exactly in
    /// a region file.
    pub(crate) regions: Option<RegionsSection>,
    /// The parts the `Parts` section names (FORMAT-v6-regions §R3.1), in
    /// its order; empty without the section. `catalog` holds the inline
    /// sections only until [`parts::merge`] merges the parts into it.
    pub(crate) parts: Vec<PartRef>,
}

/// Why an index meta does not decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IndexError {
    Malformed(Malformed),
    /// A section code with the high bit of its low byte set that this
    /// build does not implement.
    MustUnderstand(u16),
    /// A part whose `what` this build does not implement
    /// (FORMAT-v6-regions §R3.1, "What does not move").
    UnknownPart(u8),
}

impl From<Malformed> for IndexError {
    fn from(m: Malformed) -> Self {
        IndexError::Malformed(m)
    }
}

pub(crate) fn section(out: &mut Vec<u8>, code: u16, f: Vec<u8>) {
    out.put_u16(code);
    out.put_u32(len32(f.len()));
    out.extend_from_slice(&f);
}

/// Encode `catalog` as the meta of an index record written at `offset`.
pub(crate) fn encode_index(catalog: &Catalog, offset: u64) -> Vec<u8> {
    encode_index_listing(catalog, catalog.live_records(), offset)
}

/// Encode `catalog` with `live` as its `LiveRecords`. §4.1 allows a superset
/// of the records holding a live row ("may be live"); tests use one to check
/// that open applies each stream's floor, reset and carry to what is listed.
pub(crate) fn encode_index_listing(catalog: &Catalog, live: BTreeSet<u64>, offset: u64) -> Vec<u8> {
    encode_index_in(catalog, live, offset, None)
}

/// How an index writes the record offsets and `ref`s of its catalog: as
/// file offsets in a linear file, and in a region file as `(seq, offset)`
/// (FORMAT-v6-regions §R3), converted from log addresses through the
/// regions of a [`Space`].
#[derive(Clone, Copy)]
pub(crate) struct Addrs<'a>(pub(crate) Option<&'a Space>);

impl Addrs<'_> {
    pub(crate) fn put(&self, out: &mut Vec<u8>, a: u64) {
        match self.0 {
            None => out.put_u64(a),
            Some(space) => {
                let (seq, off) = space
                    .to_file(a)
                    .expect("an index names only items of regions in use");
                out.put_u64(seq);
                out.put_u64(off);
            }
        }
    }
    pub(crate) fn put_ref(&self, out: &mut Vec<u8>, r: Ref) {
        self.put(out, r.offset);
        out.put_u32(r.len);
        out.put_u32(r.crc);
    }
    pub(crate) fn get(&self, g: &mut Get<'_>, what: &str) -> DecodeResult<u64> {
        match self.0 {
            None => g.u64(what),
            Some(space) => {
                let seq = g.u64(what)?;
                let off = g.u64(what)?;
                space.to_addr(seq, off)
            }
        }
    }
    pub(crate) fn get_ref(&self, g: &mut Get<'_>, what: &str) -> DecodeResult<Ref> {
        match self.0 {
            None => g.reference(what),
            Some(_) => {
                let offset = self.get(g, what)?;
                let r = g.reference_tail(offset, what)?;
                Ok(r)
            }
        }
    }
    /// The bytes one address takes.
    pub(crate) fn width(&self) -> usize {
        if self.0.is_some() {
            16
        } else {
            8
        }
    }
}

/// Encode an index in a region file (`space` and `regions` given), or in a
/// linear file.
pub(crate) fn encode_index_in(
    catalog: &Catalog,
    live: BTreeSet<u64>,
    offset: u64,
    regions: Option<(&Space, &RegionsSection)>,
) -> Vec<u8> {
    let a = Addrs(regions.map(|(s, _)| s));
    let mut out = Vec::new();
    out.put_u32(if regions.is_some() { 10 } else { 9 });

    let mut f = Vec::new();
    f.put_fileid(&catalog.file_uuid);
    f.put_u32(catalog.next_source_id);
    f.put_u64(catalog.documents.len() as u64);
    a.put(&mut f, offset);
    section(&mut out, ARCHIVE, f);

    let mut f = Vec::new();
    f.put_u32(len32(catalog.sources.len()));
    for (&id, s) in &catalog.sources {
        f.put_u32(id);
        f.put_str(&s.uuid);
        put_opt(&mut f, s.origin.as_deref(), |o, v| o.put_str(v));
        f.put_map(&s.labels);
        f.put_map(&s.metadata);
        f.put_i64(s.clock_anchor_wall_ns);
        f.put_bool(s.complete);
        put_opt(&mut f, s.heartbeat, |o, v| o.put_u64(v));
        put_opt(&mut f, s.heartbeat_interval_ns, |o, v| o.put_i64(v));
    }
    section(&mut out, SOURCES, f);

    let mut f = Vec::new();
    f.put_u32(len32(catalog.sources.len()));
    for (&id, s) in &catalog.sources {
        f.put_u32(id);
        f.put_u32(len32(s.streams.len()));
        for (&stream_id, st) in &s.streams {
            f.put_u32(stream_id);
            f.put_str(&st.name);
            put_opt(&mut f, st.wal_floor, |o, v| o.put_i64(v));
            put_opt(&mut f, st.rows_from, |o, v| a.put(o, v));
            put_opt(&mut f, st.carry, |o, (at, through)| {
                a.put(o, at);
                o.put_i64(through);
            });
            put_opt(&mut f, st.live_summary(), |o, (n, first, last)| {
                o.put_u64(n);
                o.put_i64(first);
                o.put_i64(last);
            });
        }
    }
    section(&mut out, STREAMS, f);

    let mut f = Vec::new();
    let streams: Vec<_> = catalog
        .sources
        .iter()
        .flat_map(|(&id, s)| s.streams.iter().map(move |(&sid, st)| (id, sid, st)))
        .filter(|(_, _, st)| !st.segments.is_empty())
        .collect();
    f.put_u32(len32(streams.len()));
    for (id, stream_id, st) in streams {
        f.put_u32(id);
        f.put_u32(stream_id);
        f.put_u32(len32(st.segments.len()));
        for (&seq, seg) in &st.segments {
            put_segment(&mut f, a, seq, seg);
        }
    }
    section(&mut out, SEGMENTS, f);

    let mut f = Vec::new();
    f.put_u32(len32(live.len()));
    for off in live {
        a.put(&mut f, off);
    }
    section(&mut out, LIVE_RECORDS, f);

    let mut f = Vec::new();
    let names: Vec<_> = catalog
        .sources
        .iter()
        .flat_map(|(&id, s)| s.caller.iter().map(move |(n, c)| (id, n, c)))
        .collect();
    f.put_u32(len32(names.len()));
    for (id, name, c) in names {
        f.put_u32(id);
        f.put_str(name);
        f.put_u32(len32(c.runs.len()));
        for r in &c.runs {
            a.put(&mut f, r.record);
            f.put_u32(r.op_index);
            f.put_i64(r.first_ts);
            f.put_i64(r.last_ts);
            f.put_u32(r.count);
            put_opt(&mut f, r.below_ts, |o, v| o.put_i64(v));
        }
    }
    section(&mut out, CALLER_RUNS, f);

    let mut f = Vec::new();
    f.put_u32(len32(catalog.sources.len()));
    for (&id, s) in &catalog.sources {
        f.put_u32(id);
        f.put_u32(len32(s.clock_offsets.len()));
        for (&ts, &off) in &s.clock_offsets {
            f.put_i64(ts);
            f.put_i64(off);
        }
    }
    section(&mut out, CLOCK_OFFSETS, f);

    let mut f = Vec::new();
    f.put_u32(len32(catalog.bounds.len()));
    for ((id, kind, name), &ts) in &catalog.bounds {
        f.put_u32(*id);
        f.put_u8(*kind);
        f.put_str(name);
        f.put_i64(ts);
    }
    section(&mut out, BOUNDS, f);

    let mut f = Vec::new();
    f.put_u32(len32(catalog.documents.len()));
    for d in &catalog.documents {
        f.put_str(&d.uuid);
        f.put_str(&d.kind);
        f.put_str(&d.name);
        match &d.content {
            None => f.put_u8(0),
            Some((schema, body)) => {
                f.put_u8(1);
                f.put_str(schema);
                a.put_ref(&mut f, *body);
            }
        }
        f.put_i64(d.created_wall_ns);
        put_opt(&mut f, d.supersedes.as_deref(), |o, v| o.put_str(v));
    }
    section(&mut out, DOCUMENTS, f);

    if let Some((_, r)) = regions {
        section(&mut out, REGIONS_SECTION, r.encode());
    }

    out
}

/// A `Segments` entry (§4.1): its `seq`, then the segment.
pub(crate) fn put_segment(f: &mut Vec<u8>, a: Addrs<'_>, seq: u64, seg: &Segment) {
    f.put_u64(seq);
    f.put_u64(seg.rows);
    f.put_i64(seg.first_ts);
    f.put_i64(seg.last_ts);
    f.put_u64(seg.dropped_leading);
    a.put_ref(f, seg.data);
    put_opt(f, seg.index, |o, v| a.put_ref(o, v));
}

/// The fewest bytes a `Segments` entry takes.
pub(crate) fn segment_min_len(a: Addrs<'_>) -> usize {
    49 + a.width()
}

/// Decode a `Segments` entry (§4.1).
pub(crate) fn get_segment(f: &mut Get<'_>, a: Addrs<'_>) -> DecodeResult<(u64, Segment)> {
    let seq = f.u64("seq")?;
    let seg = Segment {
        rows: f.u64("rows")?,
        first_ts: f.i64("first_ts")?,
        last_ts: f.i64("last_ts")?,
        dropped_leading: f.u64("dropped_leading")?,
        data: a.get_ref(f, "data")?,
        index: f.opt("index", |f| a.get_ref(f, "index"))?,
    };
    Ok((seq, seg))
}

#[cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))]
/// Encode `catalog` as the meta of an `Index` of a region file that
/// names `named` in its `Parts` section (FORMAT-v6-regions §R3.1). Each
/// part's `edits` say how `catalog` differs from it: a `Segments` entry of
/// the part that `catalog` no longer holds, or holds with another value,
/// has its `dead` bit set; a metadata key of the part that `catalog` does
/// not hold is listed in `removed`. The inline sections hold the rest:
/// every segment no part states live, and every metadata key whose value
/// differs from the part's or that the part does not hold. With `named`
/// empty this is [`encode_index_in`].
pub(crate) fn encode_index_with_parts(
    catalog: &Catalog,
    live: BTreeSet<u64>,
    offset: u64,
    space: &Space,
    regions: &RegionsSection,
    named: &[NamedPart<'_>],
) -> Vec<u8> {
    let (inline, refs) = parts::split(catalog, named);
    let mut out = encode_index_in(&inline, live, offset, Some((space, regions)));
    if !refs.is_empty() {
        let count = u32::from_le_bytes(out[..4].try_into().expect("a section count"));
        out[..4].copy_from_slice(&(count + 1).to_le_bytes());
        section(
            &mut out,
            PARTS_SECTION,
            parts::encode_section(&refs, Addrs(Some(space))),
        );
    }
    out
}

fn missing(what: &str) -> Malformed {
    Malformed(format!(
        "{what} names a source the Sources section does not hold"
    ))
}

/// The `Archive` section's `file_uuid` and `index_offset`, read without
/// decoding any other section: the sections before it are skipped by their
/// `len`, whatever their code. `None` when the section framing up to it, or
/// the section itself, does not decode. Open uses it to tell this file's
/// index whose meta does not decode from bytes that only look like one
/// (§4.2 step 3).
pub(crate) fn archive_identity(meta: &[u8], space: Option<&Space>) -> Option<(FileId, u64)> {
    let a = Addrs(space);
    let mut g = Get::new(meta);
    let n = g.u32("section_count").ok()?;
    for _ in 0..n {
        let code = g.u16("section code").ok()?;
        let len = g.u32("section len").ok()? as usize;
        let mut f = Get::new(g.take(len, "section").ok()?);
        if code == ARCHIVE {
            let file_uuid = f.fileid("file_uuid").ok()?;
            f.u32("next_source_id").ok()?;
            f.u64("document_revisions").ok()?;
            return Some((file_uuid, a.get(&mut f, "index_offset").ok()?));
        }
    }
    None
}

/// What [`parts::resolve`] reads of a decoded `Index` to check its parts,
/// as bytes: two `Index` records of one file with equal keys, checked
/// through one header vector, check the same way, so a reader checks
/// each key once. The key holds, each list prefixed by its `u32` count
/// and in the catalog's order:
///
/// - the source ids of the `Sources` section, for the lookup of each
///   part's source;
/// - the `(source_id, stream_id)` pairs of the `Streams` section, for the
///   lookup of each entry's stream;
/// - the `(source_id, stream_id, seq)` keys of the inline `Segments`
///   section, for the rule that a segment is stated once;
/// - each entry of the `Parts` section: its `what`, for the kind of body
///   it is checked against; its `source_id`, for the lookup of its
///   source; the body's log address, length and CRC, which [`parts::load`]
///   reads it by and checks it against, and whose length the budget
///   charges; and, for a `Segments` part, `entries`, which the body's
///   count is checked against, and the `dead` bitmap, which says which
///   entries are checked as stated. A metadata part's `removed` keys are
///   not in the key: only [`parts::merge`] reads them, and no merge is
///   skipped by its key.
///
/// Every field is of fixed width or prefixed by its length, and a part's
/// `what` says which fields follow its `ref`, so the key decodes to one
/// state. Each item of the key is no longer than the meta bytes it is
/// decoded from (a source is at least 28 bytes there, a stream 12, an
/// inline segment more than 16, a part's `ref` 24 and its edits at least
/// 4), and the four counts are no longer than the meta's `Archive`
/// section, so a key is no larger than its meta, and building it is
/// linear in the meta.
pub(crate) fn parts_check_key(meta: &IndexMeta) -> Vec<u8> {
    let c = &meta.catalog;
    let mut key = Vec::new();
    key.put_u32(len32(c.sources.len()));
    for id in c.sources.keys() {
        key.put_u32(*id);
    }
    let streams = || {
        c.sources
            .iter()
            .flat_map(|(id, s)| s.streams.iter().map(move |(sid, st)| (*id, *sid, st)))
    };
    key.put_u32(len32(streams().count()));
    for (id, stream_id, _) in streams() {
        key.put_u32(id);
        key.put_u32(stream_id);
    }
    key.put_u32(len32(streams().map(|(_, _, st)| st.segments.len()).sum()));
    for (id, stream_id, st) in streams() {
        for seq in st.segments.keys() {
            key.put_u32(id);
            key.put_u32(stream_id);
            key.put_u64(*seq);
        }
    }
    key.put_u32(len32(meta.parts.len()));
    for p in &meta.parts {
        key.put_u8(p.what());
        key.put_u32(p.source_id);
        Addrs(None).put_ref(&mut key, p.body);
        if let parts::Edits::Segments { entries, dead } = &p.edits {
            key.put_u32(*entries);
            key.put_u32(len32(dead.len()));
            key.extend_from_slice(dead);
        }
    }
    key
}

/// Decode an index meta of a linear file.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn decode_index(meta: &[u8]) -> Result<IndexMeta, IndexError> {
    decode_index_in(meta, None)
}

/// Decode an index meta, of a region file when `space` is given: its
/// offsets are `(seq, offset)` pairs, each of which must name a region of
/// `space` (FORMAT-v6-regions §R3, §R5 step 5), and it must hold a
/// `Regions` section, which a linear file's must not.
pub(crate) fn decode_index_in(meta: &[u8], space: Option<&Space>) -> Result<IndexMeta, IndexError> {
    let a = Addrs(space);
    let mut regions = None;
    let mut part_refs: Option<Vec<PartRef>> = None;
    let mut g = Get::new(meta);
    let n = g.count("section_count", 6)?;
    let mut catalog: Option<Catalog> = None;
    let mut documents_expected = 0u64;
    let mut offset = 0u64;
    let mut live_records = BTreeSet::new();
    let mut live = BTreeMap::new();
    let mut skipped = false;
    let mut seen = BTreeSet::new();
    for _ in 0..n {
        let code = g.u16("section code")?;
        let len = g.u32("section len")? as usize;
        let mut f = Get::new(g.take(len, "section")?);
        let known = (ARCHIVE..=DOCUMENTS).contains(&code);
        if known && !seen.insert(code) {
            return Err(Malformed(format!("section {code} appears twice")).into());
        }
        if known && code != ARCHIVE && catalog.is_none() {
            return Err(Malformed(format!("section {code} before the Archive section")).into());
        }
        match code {
            ARCHIVE => {
                let mut c = Catalog::new(f.fileid("file_uuid")?);
                c.next_source_id = f.u32("next_source_id")?;
                documents_expected = f.u64("document_revisions")?;
                offset = a.get(&mut f, "index_offset")?;
                catalog = Some(c);
            }
            SOURCES => {
                let c = catalog.as_mut().expect("checked above");
                let n = f.count("sources", 28)?;
                for _ in 0..n {
                    let id = f.u32("source_id")?;
                    let s = Source {
                        uuid: f.string("uuid")?,
                        origin: f.opt("origin", |f| f.string("origin"))?,
                        labels: f.map("labels")?,
                        metadata: f.map("metadata")?,
                        clock_anchor_wall_ns: f.i64("clock_anchor_wall_ns")?,
                        complete: f.bool("complete")?,
                        heartbeat: f.opt("heartbeat", |f| f.u64("heartbeat"))?,
                        heartbeat_interval_ns: f
                            .opt("heartbeat_interval_ns", |f| f.i64("heartbeat_interval_ns"))?,
                        streams: BTreeMap::new(),
                        clock_offsets: BTreeMap::new(),
                        caller: BTreeMap::new(),
                    };
                    if id >= c.next_source_id || c.sources.insert(id, s).is_some() {
                        return Err(
                            Malformed(format!("source id {id} repeated or unassigned")).into()
                        );
                    }
                }
            }
            STREAMS => {
                let c = catalog.as_mut().expect("checked above");
                let n = f.count("sources", 8)?;
                for _ in 0..n {
                    let id = f.u32("source_id")?;
                    let source = c.sources.get_mut(&id).ok_or_else(|| missing("Streams"))?;
                    let m = f.count("streams", 12)?;
                    for _ in 0..m {
                        let stream_id = f.u32("stream_id")?;
                        let st = Stream {
                            name: f.string("name")?,
                            wal_floor: f.opt("wal_floor", |f| f.i64("wal_floor"))?,
                            rows_from: f.opt("rows_from", |f| a.get(f, "rows_from"))?,
                            carry: f.opt("carry", |f| Ok((a.get(f, "carry")?, f.i64("carry")?)))?,
                            segments: BTreeMap::new(),
                            live: BTreeMap::new(),
                        };
                        let summary = f.opt("live", |f| {
                            Ok((f.u64("live")?, f.i64("live")?, f.i64("live")?))
                        })?;
                        if let Some(s) = summary {
                            live.insert((id, stream_id), s);
                        }
                        if source.streams.insert(stream_id, st).is_some() {
                            return Err(Malformed(format!("stream {stream_id} repeated")).into());
                        }
                    }
                }
            }
            SEGMENTS => {
                let c = catalog.as_mut().expect("checked above");
                let n = f.count("streams", 12)?;
                for _ in 0..n {
                    let id = f.u32("source_id")?;
                    let stream_id = f.u32("stream_id")?;
                    let st = c
                        .sources
                        .get_mut(&id)
                        .and_then(|s| s.streams.get_mut(&stream_id))
                        .ok_or_else(|| missing("Segments"))?;
                    let m = f.count("segments", segment_min_len(a))?;
                    for _ in 0..m {
                        let (seq, seg) = get_segment(&mut f, a)?;
                        if st.segments.insert(seq, seg).is_some() {
                            return Err(Malformed(format!("segment {seq} repeated")).into());
                        }
                    }
                }
            }
            LIVE_RECORDS => {
                let n = f.count("live records", a.width())?;
                for _ in 0..n {
                    live_records.insert(a.get(&mut f, "record offset")?);
                }
            }
            CALLER_RUNS => {
                let c = catalog.as_mut().expect("checked above");
                let n = f.count("names", 12)?;
                for _ in 0..n {
                    let id = f.u32("source_id")?;
                    let name = f.string("name")?;
                    let m = f.count("runs", 25 + a.width())?;
                    if m == 0 {
                        return Err(
                            Malformed(format!("caller-row name {name:?} has no runs")).into()
                        );
                    }
                    let mut runs = Vec::with_capacity(m);
                    for _ in 0..m {
                        runs.push(CallerRun {
                            record: a.get(&mut f, "record_offset")?,
                            op_index: f.u32("op_index")?,
                            first_ts: f.i64("first_ts")?,
                            last_ts: f.i64("last_ts")?,
                            count: f.u32("count")?,
                            below_ts: f.opt("below_ts", |f| f.i64("below_ts"))?,
                        });
                    }
                    let source = c
                        .sources
                        .get_mut(&id)
                        .ok_or_else(|| missing("CallerRuns"))?;
                    if source.caller.insert(name, CallerName { runs }).is_some() {
                        return Err(Malformed("a caller-row name repeated".into()).into());
                    }
                }
            }
            CLOCK_OFFSETS => {
                let c = catalog.as_mut().expect("checked above");
                let n = f.count("sources", 8)?;
                for _ in 0..n {
                    let id = f.u32("source_id")?;
                    let source = c
                        .sources
                        .get_mut(&id)
                        .ok_or_else(|| missing("ClockOffsets"))?;
                    let m = f.count("offsets", 16)?;
                    for _ in 0..m {
                        let ts = f.i64("ts")?;
                        source.clock_offsets.insert(ts, f.i64("offset_ns")?);
                    }
                }
            }
            BOUNDS => {
                let c = catalog.as_mut().expect("checked above");
                let n = f.count("bounds", 17)?;
                for _ in 0..n {
                    let id = f.u32("source_id")?;
                    let kind = f.u8("kind")?;
                    let name = f.string("name")?;
                    c.bounds.insert((id, kind, name), f.i64("ts")?);
                }
            }
            DOCUMENTS => {
                let c = catalog.as_mut().expect("checked above");
                let n = f.count("documents", 22)?;
                for _ in 0..n {
                    c.documents.push(Document {
                        uuid: f.string("uuid")?,
                        kind: f.string("kind")?,
                        name: f.string("name")?,
                        content: if f.present("content")? {
                            Some((f.string("schema")?, a.get_ref(&mut f, "body")?))
                        } else {
                            None
                        },
                        created_wall_ns: f.i64("created_wall_ns")?,
                        supersedes: f.opt("supersedes", |f| f.string("supersedes"))?,
                    });
                }
            }
            REGIONS_SECTION if space.is_some() => {
                if regions.is_some() {
                    return Err(Malformed("the Regions section appears twice".into()).into());
                }
                regions = Some(RegionsSection::decode(&mut f)?);
            }
            PARTS_SECTION if space.is_some() => {
                if part_refs.is_some() {
                    return Err(Malformed("the Parts section appears twice".into()).into());
                }
                let space = space.expect("checked above");
                part_refs = Some(parts::decode_section(&mut f, a, space.region_bytes)?);
            }
            _ if (code as u8) & MUST_UNDERSTAND != 0 => {
                return Err(IndexError::MustUnderstand(code));
            }
            _ => {
                skipped = true;
                continue;
            }
        }
        if f.remaining() != 0 {
            skipped = true;
        }
    }
    g.finish("index meta")?;
    let Some(mut catalog) = catalog else {
        return Err(Malformed("no Archive section".into()).into());
    };
    if seen.len() != usize::from(DOCUMENTS) {
        return Err(Malformed("a section of §4.1 is missing".into()).into());
    }
    if catalog.documents.len() as u64 != documents_expected {
        return Err(Malformed(format!(
            "Archive says {documents_expected} document revisions, Documents holds {}",
            catalog.documents.len()
        ))
        .into());
    }
    if space.is_some() && regions.is_none() {
        return Err(Malformed("a region file's index has no Regions section".into()).into());
    }
    let parts = part_refs.unwrap_or_default();
    catalog.skipped_unknown = skipped;
    Ok(IndexMeta {
        catalog,
        live_records,
        live,
        offset,
        regions,
        parts,
    })
}

/// Check every live-row summary against the rows open rebuilt.
pub(crate) fn check_live(index: &IndexMeta, catalog: &Catalog) -> DecodeResult<()> {
    let mut rebuilt = BTreeMap::new();
    for (&id, s) in &catalog.sources {
        for (&stream_id, st) in &s.streams {
            if let Some(summary) = st.live_summary() {
                rebuilt.insert((id, stream_id), summary);
            }
        }
    }
    if rebuilt != index.live {
        return Err(Malformed(format!(
            "the live rows rebuilt from LiveRecords ({rebuilt:?}) differ from the index's \
             Streams.live ({:?})",
            index.live
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_catalog_round_trips() {
        let c = Catalog::new([7; 16]);
        let back = decode_index(&encode_index(&c, 4096)).unwrap();
        assert_eq!(back.catalog, c);
        assert_eq!(back.offset, 4096);
        assert!(back.live_records.is_empty());
        assert!(back.live.is_empty());
    }

    #[test]
    fn an_unknown_section_with_the_high_bit_is_refused() {
        let mut meta = encode_index(&Catalog::new([7; 16]), 64);
        let count = u32::from_le_bytes(meta[..4].try_into().unwrap());
        meta[..4].copy_from_slice(&(count + 1).to_le_bytes());
        meta.put_u16(0x0080);
        meta.put_u32(0);
        assert_eq!(decode_index(&meta), Err(IndexError::MustUnderstand(0x80)));
    }

    /// A `Parts` section (FORMAT-v6-regions §R3.1, code 0x8b) is a
    /// region file's: in a linear file it is a section with the high bit
    /// that this reader does not understand.
    #[test]
    fn a_parts_section_in_a_linear_file_is_refused() {
        let mut meta = encode_index(&Catalog::new([7; 16]), 64);
        let count = u32::from_le_bytes(meta[..4].try_into().unwrap());
        meta[..4].copy_from_slice(&(count + 1).to_le_bytes());
        meta.put_u16(PARTS_SECTION);
        meta.put_u32(4);
        meta.put_u32(0);
        assert_eq!(
            decode_index(&meta),
            Err(IndexError::MustUnderstand(PARTS_SECTION))
        );
        assert_eq!(PARTS_SECTION, 139);
    }

    #[test]
    fn an_unknown_section_without_the_high_bit_is_skipped_and_flagged() {
        let mut meta = encode_index(&Catalog::new([7; 16]), 64);
        let count = u32::from_le_bytes(meta[..4].try_into().unwrap());
        meta[..4].copy_from_slice(&(count + 1).to_le_bytes());
        meta.put_u16(0x0040);
        meta.put_u32(2);
        meta.put_u16(0);
        let back = decode_index(&meta).unwrap();
        assert!(back.catalog.skipped_unknown);
    }
}
