//! `Index` parts (FORMAT-v6-regions §R3.1): the `Parts` section, the
//! bodies it names, the merge of the parts into the catalog an `Index`
//! states, and the encoder that splits a catalog over a set of parts.
//!
//! A part is an immutable blob in a cold region, in a `Blobs` record of its
//! own (§R2.6). The `Parts` section names it by `ref`, a log address here,
//! with its `edits`: the keys removed from a metadata part, or the `dead`
//! bitmap of a `Segments` part. A part never changes, so a reader keeps the
//! bodies it has read by log address ([`PartCache`]) and reads only parts it
//! has not seen (§R3.1 "Reading", §R8.2 step 2).

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::archive::v6::catalog::{Catalog, Segment};
use crate::archive::v6::codec::{len32, DecodeResult, Get, Malformed, Put, Ref};
use crate::archive::v6::index::{put_segment, segment_min_len, Addrs, IndexError, IndexMeta};
use crate::archive::v6::io::ReadAt;

/// The `Parts` index section's code (§R3.1): the high bit of its low byte
/// is set, so a build without it refuses the index.
pub(crate) const PARTS_SECTION: u16 = 0x8b;

/// `what` 0: a source's metadata.
pub(crate) const WHAT_METADATA: u8 = 0;
/// `what` 1: `Segments` entries of one source.
pub(crate) const WHAT_SEGMENTS: u8 = 1;

/// A part's `edits` in the `Parts` section: how the catalog differs from
/// the part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Edits {
    /// `what` 0: keys of the part's map that the catalog no longer holds.
    Metadata { removed: Vec<String> },
    /// `what` 1: the body's entry count, and the `dead` bitmap, empty or
    /// `ceil(entries / 8)` bytes, bit `i % 8` of byte `i / 8` set for a dead
    /// ordinal `i`.
    Segments { entries: u32, dead: Vec<u8> },
}

/// One entry of the `Parts` section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PartRef {
    pub(crate) source_id: u32,
    /// The part's body: its log address, length and CRC.
    pub(crate) body: Ref,
    pub(crate) edits: Edits,
}

impl PartRef {
    pub(crate) fn what(&self) -> u8 {
        match self.edits {
            Edits::Metadata { .. } => WHAT_METADATA,
            Edits::Segments { .. } => WHAT_SEGMENTS,
        }
    }

    /// The `dead` bitmap of a `Segments` part; empty for a metadata part.
    #[cfg_attr(not(any(test, feature = "write")), allow(dead_code))]
    pub(crate) fn dead_bits(&self) -> &[u8] {
        match &self.edits {
            Edits::Segments { dead, .. } => dead,
            Edits::Metadata { .. } => &[],
        }
    }

    /// Whether ordinal `i` of a `Segments` part is dead.
    fn dead(&self, i: usize) -> bool {
        match &self.edits {
            Edits::Segments { dead, .. } => {
                dead.get(i / 8).is_some_and(|b| b & (1 << (i % 8)) != 0)
            }
            Edits::Metadata { .. } => false,
        }
    }

    /// The part named in an error message.
    fn describe(&self) -> String {
        format!(
            "the {} part of source {} at log address {:#x}",
            if self.what() == WHAT_METADATA {
                "metadata"
            } else {
                "Segments"
            },
            self.source_id,
            self.body.offset
        )
    }
}

/// A part's body as a writer holds it: a `Segments` part's `ref`s are log
/// addresses. A reader decodes a body as [`Loaded`].
#[cfg_attr(not(any(test, feature = "write")), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Body {
    /// The source's `metadata` map as of the part.
    Metadata(BTreeMap<String, String>),
    /// `(stream_id, seq, segment)` per entry, ordered by `stream_id` then
    /// `seq`; an entry's ordinal is its position here.
    Segments(Vec<(u32, u64, Segment)>),
}

impl Body {
    /// The body's bytes: the map in the `Sources` section's encoding, or
    /// `u32 entries, entries × (u32 stream_id, entry)` with each `entry` a
    /// `Segments` entry (§4.1, §R3).
    #[cfg_attr(not(any(test, feature = "write")), allow(dead_code))]
    pub(crate) fn encode(&self, a: Addrs<'_>) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Body::Metadata(map) => out.put_map(map),
            Body::Segments(entries) => {
                out.put_u32(len32(entries.len()));
                for (stream_id, seq, seg) in entries {
                    out.put_u32(*stream_id);
                    put_segment(&mut out, a, *seq, seg);
                }
            }
        }
        out
    }
}

/// A `ref` in a part's body as stored: in a region file `(seq, offset)`
/// with `offset` a file offset, in a linear file a file offset (`seq` 0).
/// It is resolved to a log address only for an entry that is live in the
/// `Index` being read (FORMAT-v6-regions §R5 step 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StoredRef {
    seq: u64,
    file: Ref,
}

impl StoredRef {
    fn get(g: &mut Get<'_>, a: Addrs<'_>, what: &str) -> DecodeResult<StoredRef> {
        let seq = if a.0.is_some() { g.u64(what)? } else { 0 };
        let offset = g.u64(what)?;
        Ok(StoredRef {
            seq,
            file: g.reference_tail(offset, what)?,
        })
    }

    /// The `ref` with its offset a log address: an offset outside the
    /// regions, or in a region that does not hold `seq`, is malformed.
    fn resolve(&self, a: Addrs<'_>) -> DecodeResult<Ref> {
        let offset = match a.0 {
            Some(space) => space.to_addr(self.seq, self.file.offset)?,
            None => self.file.offset,
        };
        Ok(Ref {
            offset,
            ..self.file
        })
    }
}

/// One entry of a `Segments` part's body as read: `(stream_id, seq)` and
/// the segment, its `ref`s not resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) stream_id: u32,
    pub(crate) seq: u64,
    rows: u64,
    first_ts: i64,
    last_ts: i64,
    dropped_leading: u64,
    data: StoredRef,
    index: Option<StoredRef>,
}

impl Entry {
    fn get(g: &mut Get<'_>, a: Addrs<'_>) -> DecodeResult<Entry> {
        Ok(Entry {
            stream_id: g.u32("stream_id")?,
            seq: g.u64("seq")?,
            rows: g.u64("rows")?,
            first_ts: g.i64("first_ts")?,
            last_ts: g.i64("last_ts")?,
            dropped_leading: g.u64("dropped_leading")?,
            data: StoredRef::get(g, a, "data")?,
            index: g.opt("index", |g| StoredRef::get(g, a, "index"))?,
        })
    }

    /// The segment, its data and caller-index `ref`s resolved through `a`.
    fn segment(&self, a: Addrs<'_>) -> DecodeResult<Segment> {
        Ok(Segment {
            rows: self.rows,
            first_ts: self.first_ts,
            last_ts: self.last_ts,
            dropped_leading: self.dropped_leading,
            data: self.data.resolve(a)?,
            index: self.index.map(|r| r.resolve(a)).transpose()?,
        })
    }
}

/// A part's body as a reader decodes and keeps it: a `Segments` part's
/// `ref`s are not resolved, so the same body serves every `Index` and
/// header vector that names it, and a dead entry's `ref` is never
/// resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Loaded {
    /// The source's `metadata` map as of the part.
    Metadata(BTreeMap<String, String>),
    /// The entries, ordered by `stream_id` then `seq`; an entry's ordinal
    /// is its position here.
    Segments(Vec<Entry>),
}

impl Loaded {
    /// The body as a writer holds it, with the `dead` bitmap of the
    /// entries it cannot hold live: those `dead` (the bitmap an `Index`
    /// gave the part) marks, and those whose `ref`s do not resolve through
    /// `a`. A dead entry's `ref` may name a region freed since; such an
    /// entry keeps a `ref` of offset 0, which names nothing.
    #[cfg_attr(not(any(test, feature = "write")), allow(dead_code))]
    pub(crate) fn to_body(&self, a: Addrs<'_>, dead: &[u8]) -> (Body, Vec<u8>) {
        match self {
            Loaded::Metadata(m) => (Body::Metadata(m.clone()), Vec::new()),
            Loaded::Segments(list) => {
                let mut out_dead = vec![0u8; list.len().div_ceil(8)];
                let mut any = false;
                let mut entries = Vec::with_capacity(list.len());
                for (i, e) in list.iter().enumerate() {
                    let was_dead = dead.get(i / 8).is_some_and(|b| b & (1 << (i % 8)) != 0);
                    let seg = if was_dead { None } else { e.segment(a).ok() };
                    let seg = seg.unwrap_or_else(|| {
                        out_dead[i / 8] |= 1 << (i % 8);
                        any = true;
                        Segment {
                            rows: e.rows,
                            first_ts: e.first_ts,
                            last_ts: e.last_ts,
                            dropped_leading: e.dropped_leading,
                            data: Ref {
                                offset: 0,
                                len: 0,
                                crc: 0,
                            },
                            index: None,
                        }
                    });
                    entries.push((e.stream_id, e.seq, seg));
                }
                if !any {
                    out_dead.clear();
                }
                (Body::Segments(entries), out_dead)
            }
        }
    }

    /// The `seq`s of the regions the `ref`s of the entries live under
    /// `dead` name, as stored (a linear file's are 0).
    #[cfg_attr(not(any(test, feature = "write")), allow(dead_code))]
    pub(crate) fn live_seqs(&self, dead: &[u8]) -> Vec<u64> {
        let Loaded::Segments(list) = self else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (i, e) in list.iter().enumerate() {
            if dead.get(i / 8).is_some_and(|b| b & (1 << (i % 8)) != 0) {
                continue;
            }
            out.push(e.data.seq);
            out.extend(e.index.map(|r| r.seq));
        }
        out
    }

    pub(crate) fn what(&self) -> u8 {
        match self {
            Loaded::Metadata(_) => WHAT_METADATA,
            Loaded::Segments(_) => WHAT_SEGMENTS,
        }
    }

    /// Decode a body of `what`. Nothing may follow it, and a `Segments`
    /// body's entries must be ordered by `stream_id` then `seq`, each pair
    /// once. No `ref` is resolved.
    pub(crate) fn decode(what: u8, bytes: &[u8], a: Addrs<'_>) -> DecodeResult<Loaded> {
        let mut g = Get::new(bytes);
        let body = match what {
            WHAT_METADATA => Loaded::Metadata(g.map("metadata part")?),
            _ => {
                let n = g.count("part entries", 4 + segment_min_len(a))?;
                let mut entries: Vec<Entry> = Vec::with_capacity(n);
                for _ in 0..n {
                    let e = Entry::get(&mut g, a)?;
                    let (stream_id, seq) = (e.stream_id, e.seq);
                    if let Some(l) = entries.last() {
                        if (l.stream_id, l.seq) == (stream_id, seq) {
                            return Err(Malformed(format!(
                                "segment {seq} of stream {stream_id} is stated twice in one part"
                            )));
                        }
                        if (l.stream_id, l.seq) > (stream_id, seq) {
                            return Err(Malformed(
                                "the part's entries are not ordered by stream_id then seq".into(),
                            ));
                        }
                    }
                    entries.push(e);
                }
                Loaded::Segments(entries)
            }
        };
        g.finish("part body")?;
        Ok(body)
    }
}

/// Decode the `Parts` section (§R3.1) of a region file whose regions are
/// `region_bytes` long. A `what` other than 0 and 1 is refused
/// ([`IndexError::UnknownPart`]). Each part must fit half a region
/// (§R2.1), a `dead` bitmap must be empty or `ceil(entries / 8)` bytes, and
/// a source has at most one metadata part.
pub(crate) fn decode_section(
    g: &mut Get<'_>,
    a: Addrs<'_>,
    region_bytes: u64,
) -> Result<Vec<PartRef>, IndexError> {
    // what, source_id, a ref of a region file, and a u32 of edits.
    let n = g.count("parts", 1 + 4 + 24 + 4)?;
    let mut parts = Vec::with_capacity(n);
    let mut metadata = std::collections::BTreeSet::new();
    for _ in 0..n {
        let what = g.u8("what")?;
        if what != WHAT_METADATA && what != WHAT_SEGMENTS {
            return Err(IndexError::UnknownPart(what));
        }
        let source_id = g.u32("source_id")?;
        let body = a.get_ref(g, "part body")?;
        if u64::from(body.len) > region_bytes / 2 {
            return Err(Malformed(format!(
                "a part of source {source_id} is {} bytes, more than half a region ({} bytes), \
                 which a part must fit",
                body.len,
                region_bytes / 2
            ))
            .into());
        }
        let edits = if what == WHAT_METADATA {
            let m = g.count("removed", 4)?;
            let mut removed = Vec::with_capacity(m);
            for _ in 0..m {
                removed.push(g.string("removed key")?);
            }
            if !metadata.insert(source_id) {
                return Err(Malformed(format!(
                    "source {source_id} has two metadata parts; a source has at most one"
                ))
                .into());
            }
            Edits::Metadata { removed }
        } else {
            let entries = g.u32("entries")?;
            let dead_len = g.count("dead_len", 1)?;
            let dead = g.take(dead_len, "dead")?.to_vec();
            let full = entries.div_ceil(8) as usize;
            if dead_len != 0 && dead_len != full {
                return Err(Malformed(format!(
                    "a Segments part of source {source_id} has a dead bitmap of {dead_len} \
                     bytes; with {entries} entries it must be 0 or {full}"
                ))
                .into());
            }
            Edits::Segments { entries, dead }
        };
        parts.push(PartRef {
            source_id,
            body,
            edits,
        });
    }
    Ok(parts)
}

/// Encode the `Parts` section.
pub(crate) fn encode_section(parts: &[PartRef], a: Addrs<'_>) -> Vec<u8> {
    let mut f = Vec::new();
    f.put_u32(len32(parts.len()));
    for p in parts {
        f.put_u8(p.what());
        f.put_u32(p.source_id);
        a.put_ref(&mut f, p.body);
        match &p.edits {
            Edits::Metadata { removed } => {
                f.put_u32(len32(removed.len()));
                for k in removed {
                    f.put_str(k);
                }
            }
            Edits::Segments { entries, dead } => {
                f.put_u32(*entries);
                f.put_u32(len32(dead.len()));
                f.extend_from_slice(dead);
            }
        }
    }
    f
}

/// Check `parts`, whose bodies are `bodies`, against `catalog`, which
/// holds an `Index`'s inline sections (§R3.1, "The catalog an `Index`
/// states"), without building the merged catalog. Damage: a part of a
/// source the `Sources` section does not hold, a body of another kind
/// than its `what`, a part whose `entries` differ from its body's, an
/// entry of a stream the `Streams` section does not define (a dead entry
/// included), and a segment stated twice (in two parts, or in a part with
/// its bit clear and inline). The data and caller-index `ref`s of each
/// live entry are resolved through `a`: one that names a region `a`'s
/// space does not hold with its `seq` fails §R5 step 5. A dead entry's
/// `ref`s are not resolved: the catalog does not name them.
pub(crate) fn check(
    catalog: &Catalog,
    parts: &[PartRef],
    bodies: &[Arc<Loaded>],
    a: Addrs<'_>,
) -> DecodeResult<()> {
    let mut live = std::collections::HashSet::new();
    for (p, body) in parts.iter().zip(bodies) {
        let source = catalog.sources.get(&p.source_id).ok_or_else(|| {
            Malformed(format!(
                "the Parts section names source {}, which the Sources section does not hold",
                p.source_id
            ))
        })?;
        match (&p.edits, &**body) {
            (Edits::Metadata { .. }, Loaded::Metadata(_)) => {}
            (Edits::Segments { entries, .. }, Loaded::Segments(list)) => {
                if list.len() as u64 != u64::from(*entries) {
                    return Err(Malformed(format!(
                        "{} has {entries} entries in the Parts section and {} in its body",
                        p.describe(),
                        list.len()
                    )));
                }
                for (i, e) in list.iter().enumerate() {
                    let (stream_id, seq) = (e.stream_id, e.seq);
                    let Some(st) = source.streams.get(&stream_id) else {
                        return Err(Malformed(format!(
                            "{} holds an entry of stream {stream_id}, which the Streams \
                             section does not define",
                            p.describe()
                        )));
                    };
                    if p.dead(i) {
                        continue;
                    }
                    if st.segments.contains_key(&seq) || !live.insert((p.source_id, stream_id, seq))
                    {
                        return Err(Malformed(format!(
                            "segment {seq} of stream {stream_id} of source {} is stated twice \
                             (in two parts, or in a part and inline)",
                            p.source_id
                        )));
                    }
                    e.segment(a).map_err(|m| {
                        Malformed(format!(
                            "{} holds segment {seq} of stream {stream_id} live, and {}",
                            p.describe(),
                            m.0
                        ))
                    })?;
                }
            }
            _ => {
                return Err(Malformed(format!(
                    "{} has a body of another kind",
                    p.describe()
                )))
            }
        }
    }
    Ok(())
}

/// [`check`] `parts`, then merge them into `catalog` (§R3.1, "The catalog
/// an `Index` states"):
///
/// - metadata: the part's map, less the keys `removed` lists, then the
///   inline map over it;
/// - segments: the entries of each `Segments` part whose `dead` bit is
///   clear, their `ref`s resolved through `a`, added to the inline
///   entries.
pub(crate) fn merge(
    catalog: &mut Catalog,
    parts: &[PartRef],
    bodies: &[Arc<Loaded>],
    a: Addrs<'_>,
) -> DecodeResult<()> {
    check(catalog, parts, bodies, a)?;
    for (p, body) in parts.iter().zip(bodies) {
        let source = catalog
            .sources
            .get_mut(&p.source_id)
            .expect("checked: the source is held");
        match (&p.edits, &**body) {
            (Edits::Metadata { removed }, Loaded::Metadata(map)) => {
                let mut m = map.clone();
                for k in removed {
                    m.remove(k);
                }
                m.extend(std::mem::take(&mut source.metadata));
                source.metadata = m;
            }
            (Edits::Segments { .. }, Loaded::Segments(list)) => {
                for (i, e) in list.iter().enumerate() {
                    if !p.dead(i) {
                        source
                            .streams
                            .get_mut(&e.stream_id)
                            .expect("checked: the stream is defined")
                            .segments
                            .insert(e.seq, e.segment(a)?);
                    }
                }
            }
            _ => unreachable!("checked: each body is of its part's kind"),
        }
    }
    Ok(())
}

/// The bytes a [`check`] of one `Segments` entry is charged: the
/// `(source_id, stream_id, seq)` key it keeps.
pub(crate) const CHECK_ENTRY_BYTES: u64 = 16;

/// What a reader does with the parts of an `Index` it has read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Use {
    /// [`merge`]: the catalog is kept. Each part named is charged its
    /// body's length, since the merge copies the body.
    Merge,
    /// [`check`] only: the catalog is replaced by a later `Index`'s, or
    /// was built another way. Each `Segments` part named is charged
    /// [`CHECK_ENTRY_BYTES`] per entry of its body; a metadata part costs
    /// a source lookup and is not charged.
    Check,
}

impl Use {
    /// What using `bodies` this way is charged.
    pub(crate) fn cost(self, parts: &[PartRef], bodies: &[Arc<Loaded>]) -> u64 {
        parts
            .iter()
            .zip(bodies)
            .map(|(p, b)| match (self, &**b) {
                (Use::Merge, _) => u64::from(p.body.len),
                (Use::Check, Loaded::Segments(list)) => {
                    (list.len() as u64).saturating_mul(CHECK_ENTRY_BYTES)
                }
                (Use::Check, Loaded::Metadata(_)) => 0,
            })
            .fold(0, u64::saturating_add)
    }
}

/// A part body read and checked, as a [`PartCache`] holds it: the `ref`
/// it was read for, the nonce of the region header it was read under, and
/// whether the current open has used it.
#[derive(Debug, Clone)]
struct Cached {
    len: u32,
    crc: u32,
    nonce: u64,
    used: bool,
    body: Arc<Loaded>,
}

/// The part bodies a reader has read, by log address, `(seq, offset)`
/// (§R3.1 "Reading"). A body is taken from here only for a `ref` with the
/// same length, CRC and `what`, while the space it is read through holds
/// its region's `seq` with the nonce it was read under: a region freed
/// and reused, or a `seq` issued again, has another nonce. Each body is
/// kept as decoded, its `ref`s not resolved ([`Loaded`]), so a body taken
/// from here checks and merges under a later `Index` and header vector
/// as one read again does.
#[derive(Debug, Clone, Default)]
pub(crate) struct PartCache {
    parts: BTreeMap<u64, Cached>,
    /// Every part `ref` [`load`] has been asked for since
    /// [`seed`](Self::seed), whether read or taken from here.
    named: std::collections::BTreeSet<Ref>,
}

impl PartCache {
    fn get(&mut self, p: &PartRef, nonce: Option<u64>) -> Option<Arc<Loaded>> {
        let c = self.parts.get_mut(&p.body.offset).filter(|c| {
            c.len == p.body.len
                && c.crc == p.body.crc
                && c.body.what() == p.what()
                && Some(c.nonce) == nonce
        })?;
        c.used = true;
        Some(Arc::clone(&c.body))
    }

    fn insert(&mut self, p: &PartRef, nonce: u64, body: Arc<Loaded>) {
        self.parts.insert(
            p.body.offset,
            Cached {
                len: p.body.len,
                crc: p.body.crc,
                nonce,
                used: true,
                body,
            },
        );
    }

    /// The cache an open starts from: these bodies, none of them used yet,
    /// and no `ref` named.
    pub(crate) fn seed(&self) -> PartCache {
        let mut c = PartCache {
            parts: self.parts.clone(),
            named: Default::default(),
        };
        for p in c.parts.values_mut() {
            p.used = false;
        }
        c
    }

    /// Drop the bodies not used since [`seed`](Self::seed).
    pub(crate) fn retain_used(&mut self) {
        self.parts.retain(|_, c| c.used);
    }

    /// Whether no part has been read.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    /// Each distinct part `ref` (log address, length and CRC) named since
    /// [`seed`](Self::seed): two `Parts` entries at one address with
    /// another length or CRC are two.
    pub(crate) fn refs(&self) -> impl Iterator<Item = Ref> + '_ {
        self.named.iter().copied()
    }

    /// The log addresses of the parts read.
    #[cfg(test)]
    pub(crate) fn addresses(&self) -> Vec<u64> {
        self.parts.keys().copied().collect()
    }
}

/// Why the parts of an `Index` were not read and merged.
#[derive(Debug)]
pub(crate) enum PartError<E> {
    /// The caller's budget refused a charge.
    Stopped(E),
    /// A read failed other than by reaching past a region.
    Io(std::io::Error),
    /// A part does not check, does not decode, or does not merge; the
    /// message says which rule failed.
    Damaged(String),
}

/// Read each part of `parts` that `cache` does not hold through `r`, which
/// reads at log addresses: check its CRC and decode it. `charge` is called
/// with the length of each body read, before it is read. A body taken from
/// `cache` is first located through `r` with a read of no bytes, so the
/// `ref` must lie in a region `r`'s space holds, with the nonce the body
/// was read under, and a reader that checks headers after each read
/// ([`super::Mapped`]) reads the region's header (§R8.3). Returns the
/// bodies in the order of `parts`, and puts those read into `cache`.
pub(crate) fn load<R: ReadAt + ?Sized, E>(
    r: &R,
    parts: &[PartRef],
    cache: &mut PartCache,
    mut charge: impl FnMut(u64) -> Result<(), E>,
) -> Result<Vec<Arc<Loaded>>, PartError<E>> {
    let a = Addrs(r.space().map(|s| &**s));
    let nonce_of = |p: &PartRef| {
        r.space()
            .and_then(|s| s.region(super::seq_of(p.body.offset)))
            .map(|(_, n)| n)
    };
    let outside = |p: &PartRef| {
        PartError::Damaged(format!(
            "{} lies outside its region's records",
            p.describe()
        ))
    };
    let mut out = Vec::with_capacity(parts.len());
    for p in parts {
        let nonce = nonce_of(p);
        if let Some(b) = cache.get(p, nonce) {
            match r.read_exact_at(&mut [], p.body.offset) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Err(outside(p)),
                Err(e) => return Err(PartError::Io(e)),
            }
            cache.named.insert(p.body);
            out.push(b);
            continue;
        }
        charge(u64::from(p.body.len)).map_err(PartError::Stopped)?;
        let bytes = match r.read_vec_at(p.body.offset, p.body.len as usize) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Err(outside(p)),
            Err(e) => return Err(PartError::Io(e)),
        };
        if crc32c::crc32c(&bytes) != p.body.crc {
            return Err(PartError::Damaged(format!(
                "{} does not match its CRC",
                p.describe()
            )));
        }
        let body = Loaded::decode(p.what(), &bytes, a).map_err(|m| {
            PartError::Damaged(format!("{} does not decode: {}", p.describe(), m.0))
        })?;
        let body = Arc::new(body);
        // A read through a space holds its region's nonce; one without a
        // space (a test) keeps 0.
        cache.insert(p, nonce.unwrap_or(0), Arc::clone(&body));
        cache.named.insert(p.body);
        out.push(body);
    }
    Ok(out)
}

/// [`load`] the parts `index` names, charge what `how` costs, then
/// [`merge`] them into its catalog or only [`check`] them, resolving the
/// `ref`s of live entries through `r`'s space.
pub(crate) fn resolve<R: ReadAt + ?Sized, E>(
    r: &R,
    index: &mut IndexMeta,
    cache: &mut PartCache,
    how: Use,
    mut charge: impl FnMut(u64) -> Result<(), E>,
) -> Result<(), PartError<E>> {
    if index.parts.is_empty() {
        return Ok(());
    }
    let bodies = load(r, &index.parts, cache, &mut charge)?;
    charge(how.cost(&index.parts, &bodies)).map_err(PartError::Stopped)?;
    let a = Addrs(r.space().map(|s| &**s));
    match how {
        Use::Merge => merge(&mut index.catalog, &index.parts, &bodies, a),
        Use::Check => check(&index.catalog, &index.parts, &bodies, a),
    }
    .map_err(|m| PartError::Damaged(m.0))
}

/// A part an `Index` is to name, as its writer holds it: the source, the
/// body's log address, length and CRC, and the decoded body.
#[cfg_attr(not(any(test, feature = "write")), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
pub(crate) struct NamedPart<'a> {
    pub(crate) source_id: u32,
    pub(crate) body: Ref,
    pub(crate) content: &'a Body,
    /// Ordinals of a `Segments` part known to be dead whatever the catalog
    /// holds, as a `dead` bitmap (empty for none): the entries an `Index`
    /// a writer open read marked dead, whose `ref`s may name a region freed
    /// since.
    pub(crate) dead: &'a [u8],
}

/// Split `catalog` over `named` (§R3.1, "Frozen entries"): the inline
/// catalog and the `Parts` entries that, merged, state `catalog` again.
/// A `Segments` entry of a part that `catalog` holds with the same value
/// is live in the part and left out inline, unless the part's own `dead`
/// marks it; any other entry of the part has its `dead` bit set, and the
/// catalog's value, if any, stays inline.
/// An entry live in an earlier part of `named` is dead in a later one. A
/// metadata part's keys that `catalog` does not hold are `removed`, and the
/// inline map holds each key whose value differs from the part's or that
/// the part does not hold.
///
/// # Panics
///
/// When a part names a source `catalog` does not hold.
#[cfg_attr(not(any(test, feature = "write")), allow(dead_code))]
pub(crate) fn split(catalog: &Catalog, named: &[NamedPart<'_>]) -> (Catalog, Vec<PartRef>) {
    let mut inline = catalog.clone();
    let mut refs = Vec::with_capacity(named.len());
    for np in named {
        let held = &catalog.sources[&np.source_id];
        let source = inline
            .sources
            .get_mut(&np.source_id)
            .expect("a part names a source the catalog holds");
        let edits = match np.content {
            Body::Metadata(map) => {
                let removed = map
                    .keys()
                    .filter(|k| !held.metadata.contains_key(*k))
                    .cloned()
                    .collect();
                source.metadata = held
                    .metadata
                    .iter()
                    .filter(|(k, v)| map.get(*k) != Some(*v))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                Edits::Metadata { removed }
            }
            Body::Segments(list) => {
                let mut dead = vec![0u8; list.len().div_ceil(8)];
                let mut any = false;
                for (i, (stream_id, seq, seg)) in list.iter().enumerate() {
                    let known_dead = np.dead.get(i / 8).is_some_and(|b| b & (1 << (i % 8)) != 0);
                    let live = !known_dead
                        && held
                            .streams
                            .get(stream_id)
                            .and_then(|st| st.segments.get(seq))
                            == Some(seg);
                    let taken = live
                        && source
                            .streams
                            .get_mut(stream_id)
                            .and_then(|st| st.segments.remove(seq))
                            .is_some();
                    if !taken {
                        dead[i / 8] |= 1 << (i % 8);
                        any = true;
                    }
                }
                if !any {
                    dead.clear();
                }
                Edits::Segments {
                    entries: len32(list.len()),
                    dead,
                }
            }
        };
        refs.push(PartRef {
            source_id: np.source_id,
            body: np.body,
            edits,
        });
    }
    (inline, refs)
}
