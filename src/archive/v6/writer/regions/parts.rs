//! `Index` parts in the region writer (FORMAT-v6-regions §R3.1, §R7.1,
//! §R7.2): the rewrite rule, moving entries into new parts before an
//! `Index` whose inline size would exceed T, writing parts into the open
//! cold region and syncing them before the `Index` that names them, and
//! the holds that keep a part's region while anything may still read it.
//!
//! The writer keeps the parts the next `Index` names (`Regions::parts`).
//! Every `Index` it writes states, through [`split`], how its catalog
//! differs from each: the `dead` bits of entries dropped or replaced, the
//! replacements inline, the metadata overlay and `removed` (§R3.1, "Frozen
//! entries"). A part is added to that set once its write and sync have
//! returned, so a header retry after a failed header names the same parts
//! and writes none.
//!
//! A cold region is kept while the catalog names anything in it, while an
//! `Index` in the base's log or of a change in progress (written, or
//! attempted, since a failed `Index` can persist) names anything in it,
//! or while it holds a part the writer holds for the next `Index`, synced
//! and not yet named. Closed cold regions that nothing keeps are freed at
//! the end of each region change, once the new `Index` is the base's only
//! one, and after parts are written.

use std::collections::{BTreeMap, BTreeSet};

use super::{
    catalog_seqs, trace, Body, Cold, InUse, LogParts, LogWriter, Mutation, NamedPart, Plan,
    Regions, Rule, WPart, INDEX_SLACK, PART_META,
};
use crate::archive::v6::catalog::{Catalog, Segment};
use crate::archive::v6::codec::{len32, Blob, Put, Ref};
use crate::archive::v6::index::{self, encode_index_in, put_segment, Addrs, IndexMeta};
use crate::archive::v6::io::ReadAt;
use crate::archive::v6::log::{self, MARKER_LEN};
use crate::archive::v6::ops::Op;
use crate::archive::v6::record::{encode_seeded, read_framed, Kind, Layout};
use crate::archive::v6::region::parts::{
    self as rparts, Edits, PartCache, PartRef, Use, CHECK_ENTRY_BYTES, PARTS_SECTION,
};
use crate::archive::v6::region::{
    addr, seed_crc, seq_of, Mapped, RegionHeader, Role, HEADER_BLOCK,
};
use crate::archive::v6::sys::Durability;
use crate::error::Result;

/// Whether bit `i` of a `dead` bitmap is set.
fn is_set(bits: &[u8], i: usize) -> bool {
    bits.get(i / 8).is_some_and(|b| b & (1 << (i % 8)) != 0)
}

/// Whether every entry of a `Segments` part is dead under `edits`.
fn all_dead(content: &Body, edits: &Edits) -> bool {
    match (content, edits) {
        (Body::Segments(list), Edits::Segments { dead, .. }) => {
            (0..list.len()).all(|i| is_set(dead, i))
        }
        _ => false,
    }
}

/// What a reader's check of the parts `parts` of one `Index` costs
/// (§R3.1, "Reading"): [`CHECK_ENTRY_BYTES`] per `Segments` entry.
fn check_cost(parts: &[WPart]) -> u64 {
    parts
        .iter()
        .map(|p| match &p.content {
            Body::Segments(list) => (list.len() as u64).saturating_mul(CHECK_ENTRY_BYTES),
            Body::Metadata(_) => 0,
        })
        .fold(0, u64::saturating_add)
}

impl Regions {
    /// The parts the next `Index` names, as [`split`] takes them.
    fn named_parts(&self) -> Vec<NamedPart<'_>> {
        self.parts.iter().map(WPart::named).collect()
    }

    /// The meta of an `Index` of `catalog` at log address `at` in the head
    /// region at position `head`, naming `named` (§R3.1).
    pub(super) fn index_meta_naming(
        &self,
        catalog: &Catalog,
        at: u64,
        head: u32,
        named: &[NamedPart<'_>],
    ) -> Vec<u8> {
        let section = self.regions_section(head);
        let (inline, mut refs) = rparts::split(catalog, named);
        if self.mutated(Mutation::NoDeadBits) {
            for r in &mut refs {
                match &mut r.edits {
                    Edits::Segments { dead, .. } => dead.clear(),
                    Edits::Metadata { removed } => removed.clear(),
                }
            }
        }
        let mut out = encode_index_in(
            &inline,
            catalog.live_records(),
            at,
            Some((&self.space, &section)),
        );
        if !refs.is_empty() {
            let count = u32::from_le_bytes(out[..4].try_into().expect("a section count"));
            out[..4].copy_from_slice(&(count + 1).to_le_bytes());
            index::section(
                &mut out,
                PARTS_SECTION,
                rparts::encode_section(&refs, Addrs(Some(&self.space))),
            );
        }
        out
    }

    /// The meta of an `Index` naming the writer's parts.
    pub(super) fn index_meta(&self, catalog: &Catalog, at: u64, head: u32) -> Vec<u8> {
        self.index_meta_naming(catalog, at, head, &self.named_parts())
    }

    /// The length of an `Index` record of `catalog` naming `named`, written
    /// in the head region.
    fn index_len(&self, catalog: &Catalog, named: &[NamedPart<'_>]) -> u64 {
        let at = addr(self.head_in_use().seq, HEADER_BLOCK);
        let meta = self.index_meta_naming(catalog, at, self.head, named);
        u32::try_from(meta.len())
            .ok()
            .and_then(|m| Layout::of(m, 0))
            .map_or(u64::MAX, |l| l.record_len)
    }

    /// Whether a part's `Blobs` record with a body of `body_len` bytes fits
    /// half a region (§R2.1, §R3.1).
    fn part_fits(&self, body_len: u64) -> bool {
        if self.mutated(Mutation::PartFitsBodyOnly) {
            return body_len <= self.region_bytes / 2;
        }
        Layout::of(PART_META, body_len).is_some_and(|l| l.record_len <= self.region_bytes / 2)
    }

    /// §R3.1's rewrite rule for part `p`, whose `edits` in an `Index` of
    /// the catalog are `r` and whose source's inline metadata there is
    /// `overlay`: whether the next `Index` stops naming it.
    ///
    /// A `Segments` part whose every entry is dead is not named again. Of
    /// one with a live entry, its entries taken in `last_ts` order, the
    /// dead ones before the first live one are its dead prefix; it is not
    /// named again when its other dead entries are half or more of its
    /// entries. A metadata part is not named again when its `removed` keys
    /// and the inline map over it, their bytes without the counts, exceed
    /// half its body.
    fn drops(&self, p: &WPart, r: &PartRef, overlay: &BTreeMap<String, String>) -> bool {
        match (&p.content, &r.edits) {
            (Body::Segments(list), Edits::Segments { dead, .. }) => {
                let n = list.len();
                let dead_n = (0..n).filter(|&i| is_set(dead, i)).count();
                if dead_n == n {
                    return true;
                }
                let prefix = if self.mutated(Mutation::NoDeadPrefix) {
                    0
                } else {
                    let mut order: Vec<usize> = (0..n).collect();
                    order.sort_by_key(|&i| (list[i].2.last_ts, i));
                    order.iter().take_while(|&&i| is_set(dead, i)).count()
                };
                2 * (dead_n - prefix) >= n
            }
            (Body::Metadata(_), Edits::Metadata { removed }) => {
                let mut bytes = Vec::new();
                for k in removed {
                    bytes.put_str(k);
                }
                for (k, v) in overlay {
                    bytes.put_str(k);
                    bytes.put_str(v);
                }
                2 * bytes.len() as u64 > u64::from(p.body.len)
                    && !self.mutated(Mutation::NoMetadataRewrite)
            }
            _ => unreachable!("a part's edits are of its body's kind"),
        }
    }

    /// The parts the next `Index` of `catalog` names (§R3.1): the
    /// writer's parts the rewrite rule keeps, then new parts of inline
    /// entries, oldest `last_ts` first, each of one source (that of the
    /// oldest inline entry left) and at most `part_max` bytes of entries,
    /// then sources' metadata, largest first, until the `Index` is at
    /// most T less [`INDEX_SLACK`], or nothing more can move. A new part
    /// is taken only when the `Index` naming it is shorter than without
    /// it: a source whose part would not shorten it keeps those entries,
    /// or that map, inline. Writes nothing.
    pub(super) fn plan(&self, catalog: &Catalog) -> Plan {
        let mut keep: Vec<usize> = (0..self.parts.len()).collect();
        let mut died = 0;
        if !self.mutated(Mutation::NoRewrite) && !self.parts.is_empty() {
            let named = self.named_parts();
            let (inline, refs) = rparts::split(catalog, &named);
            keep.retain(|&k| {
                let p = &self.parts[k];
                let drop = self.drops(p, &refs[k], &inline.sources[&p.source_id].metadata);
                if drop && all_dead(&p.content, &refs[k].edits) {
                    died += 1;
                }
                !drop
            });
        }
        let a = Addrs(Some(&self.space));
        let placeholder = addr(self.head_in_use().seq, HEADER_BLOCK);
        let mut new: Vec<(u32, Body)> = Vec::new();
        let mut new_refs: Vec<Ref> = Vec::new();
        // Sources whose next part, of segments (`false`) or of metadata
        // (`true`), would not shorten the `Index`.
        let mut skip: BTreeSet<(bool, u32)> = BTreeSet::new();
        let mut len = self.index_len(catalog, &self.named_with(&keep, &new, &new_refs));
        loop {
            if len.saturating_add(INDEX_SLACK) <= self.part_t {
                break;
            }
            let (inline, metadata_parts) = {
                let named = self.named_with(&keep, &new, &new_refs);
                let metadata_parts: BTreeSet<u32> = named
                    .iter()
                    .filter(|p| matches!(p.content, Body::Metadata(_)))
                    .map(|p| p.source_id)
                    .collect();
                (rparts::split(catalog, &named).0, metadata_parts)
            };
            let Some((source_id, body)) = self.next_part(&inline, &metadata_parts, &skip) else {
                break;
            };
            let metadata = matches!(body, Body::Metadata(_));
            new_refs.push(Ref {
                offset: placeholder,
                len: len32(body.encode(a).len()),
                crc: 0,
            });
            new.push((source_id, body));
            let with = self.index_len(catalog, &self.named_with(&keep, &new, &new_refs));
            if with < len || self.mutated(Mutation::MoveWhateverTheSize) {
                len = with;
            } else {
                new.pop();
                new_refs.pop();
                skip.insert((metadata, source_id));
            }
        }
        Plan {
            keep,
            died,
            new,
            len,
        }
    }

    /// Whether an `Index` planned at `len` bytes fits an empty region beside
    /// a marker.
    fn planned_fits(&self, len: u64) -> bool {
        len.saturating_add(INDEX_SLACK + MARKER_LEN) <= self.region_bytes - HEADER_BLOCK
    }

    /// Whether the next `Index` of `catalog`, as planned, fits an empty
    /// region: when it does not, no region change can complete.
    pub(super) fn next_index_fits(&self, catalog: &Catalog) -> bool {
        self.planned_fits(self.plan(catalog).len)
    }

    /// The writer's parts `keep`, then the new parts `new` at `refs`.
    fn named_with<'a>(
        &'a self,
        keep: &[usize],
        new: &'a [(u32, Body)],
        refs: &[Ref],
    ) -> Vec<NamedPart<'a>> {
        keep.iter()
            .map(|&k| self.parts[k].named())
            .chain(new.iter().zip(refs).map(|((s, b), r)| NamedPart {
                source_id: *s,
                body: *r,
                content: b,
                dead: &[],
            }))
            .collect()
    }

    /// The next part to move out of `inline`, the inline sections of an
    /// `Index` (§R3.1, "Moving entries"); `None` when nothing more can
    /// move. Sources in `metadata_parts` already have a metadata part;
    /// those in `skip` are passed over (see [`Self::plan`]). A metadata map
    /// whose bytes inline are no more than its `Parts` entry would take is
    /// not a candidate.
    fn next_part(
        &self,
        inline: &Catalog,
        metadata_parts: &BTreeSet<u32>,
        skip: &BTreeSet<(bool, u32)>,
    ) -> Option<(u32, Body)> {
        let a = Addrs(Some(&self.space));
        let entry_len = |seq: u64, seg: &Segment| {
            let mut f = Vec::new();
            put_segment(&mut f, a, seq, seg);
            4 + f.len() as u64
        };
        let oldest = inline
            .sources
            .iter()
            .filter(|(id, _)| !skip.contains(&(false, **id)))
            .flat_map(|(&id, s)| {
                s.streams
                    .values()
                    .flat_map(move |st| st.segments.values().map(move |g| (g.last_ts, id)))
            });
        let oldest = if self.mutated(Mutation::NewestSourceFirst) {
            oldest.max()
        } else {
            oldest.min()
        };
        if let Some((_, source_id)) = oldest {
            let mut entries: Vec<(i64, u32, u64, &Segment)> = inline.sources[&source_id]
                .streams
                .iter()
                .flat_map(|(&sid, st)| {
                    st.segments
                        .iter()
                        .map(move |(&q, g)| (g.last_ts, sid, q, g))
                })
                .collect();
            entries.sort_by_key(|e| (e.0, e.1, e.2));
            let mut body_len = 4u64;
            let mut take = Vec::new();
            for (_, sid, q, g) in entries {
                let n = entry_len(q, g);
                let over = body_len + n - 4 > self.part_max || !self.part_fits(body_len + n);
                if over && !take.is_empty() {
                    break;
                }
                if !self.part_fits(body_len + n) {
                    break;
                }
                body_len += n;
                take.push((sid, q, g.clone()));
            }
            if !take.is_empty() {
                take.sort_by_key(|e| (e.0, e.1));
                return Some((source_id, Body::Segments(take)));
            }
        }
        let entry = self.metadata_entry_len();
        let empty = {
            let mut f = Vec::new();
            f.put_map(&BTreeMap::new());
            f.len() as u64
        };
        let mut sources: Vec<(u64, u32)> = inline
            .sources
            .iter()
            .filter(|(id, s)| {
                !metadata_parts.contains(id)
                    && !skip.contains(&(true, **id))
                    && !s.metadata.is_empty()
            })
            .map(|(&id, s)| {
                let mut f = Vec::new();
                f.put_map(&s.metadata);
                (f.len() as u64, id)
            })
            .filter(|&(len, _)| {
                len.saturating_sub(empty) > entry || self.mutated(Mutation::MoveWhateverTheSize)
            })
            .collect();
        sources.sort_by_key(|&(len, id)| (std::cmp::Reverse(len), id));
        if self.mutated(Mutation::SmallestMetadataFirst) {
            sources.reverse();
        }
        sources
            .into_iter()
            .find(|&(len, _)| self.part_fits(len))
            .map(|(_, id)| (id, Body::Metadata(inline.sources[&id].metadata.clone())))
    }

    /// The bytes a metadata part's entry takes in the `Parts` section,
    /// with no key `removed`.
    fn metadata_entry_len(&self) -> u64 {
        let p = PartRef {
            source_id: 0,
            body: Ref {
                offset: addr(self.head_in_use().seq, HEADER_BLOCK),
                len: 0,
                crc: 0,
            },
            edits: Edits::Metadata {
                removed: Vec::new(),
            },
        };
        let a = Addrs(Some(&self.space));
        (rparts::encode_section(std::slice::from_ref(&p), a).len()
            - rparts::encode_section(&[], a).len()) as u64
    }

    /// The parts cost of the base's log once one more `Index`, naming
    /// `parts`, is written there, as a reader charges it (§R3.1,
    /// "Reading"): each part record named by an `Index` of the log
    /// charged twice, once read and once merged, and each `Index`'s check
    /// of its parts. A record's whole length stands for its body's, so
    /// this is at least what an open charges.
    pub(super) fn parts_cost_with(&self, parts: &[WPart]) -> u64 {
        let mut records: BTreeMap<u64, u64> = self.log_parts.values().copied().collect();
        records.extend(parts.iter().map(|p| p.record));
        let bodies = records.values().fold(0u64, |a, &l| a.saturating_add(l));
        bodies
            .saturating_mul(2)
            .saturating_add(self.index_check_cost)
            .saturating_add(check_cost(parts))
    }

    /// The part records counted live (§R7.1): those an `Index` in the
    /// base's log or of a change in progress names, and the writer's.
    fn part_records(&self) -> BTreeMap<u64, u64> {
        let mut out: BTreeMap<u64, u64> = self.log_parts.values().copied().collect();
        out.extend(self.parts.iter().map(|p| p.record));
        out
    }

    pub(super) fn refresh_part_live(&mut self) {
        let recs = self.part_records();
        self.live.set_parts(recs);
    }

    /// An `Index` naming the writer's parts, of `catalog`, is being written
    /// in the base's log or as a change's: it holds what it names until a
    /// change completes (§R7.2, the `Index` hold, failed records included).
    pub(super) fn note_index(&mut self, catalog: &Catalog) {
        self.index_check_cost = self
            .index_check_cost
            .saturating_add(check_cost(&self.parts));
        for p in &self.parts {
            self.log_parts.insert(p.body.offset, p.record);
            self.index_named.insert(seq_of(p.body.offset));
        }
        self.index_named.extend(catalog_seqs(catalog));
        self.refresh_part_live();
    }

    /// A change completed: its `Index`, which names the writer's parts and
    /// `catalog`, is the only one in the base's log (§R6.3).
    pub(super) fn reset_index_hold(&mut self, catalog: &Catalog) {
        self.log_parts.clear();
        self.index_named.clear();
        self.index_check_cost = 0;
        self.note_index(catalog);
    }

    /// The bytes of a part's record before its body.
    fn body_start(body_len: u32) -> u64 {
        Layout::of(PART_META, u64::from(body_len))
            .expect("a part fits a record")
            .body_start
    }

    /// The writer's part for `r`, an entry of an `Index`'s `Parts` section,
    /// whose body reads as `loaded`.
    fn adopted(&self, r: &PartRef, loaded: &rparts::Loaded) -> WPart {
        let (content, dead) = loaded.to_body(Addrs(Some(&self.space)), r.dead_bits());
        let start = Self::body_start(r.body.len);
        let len = Layout::of(PART_META, u64::from(r.body.len))
            .expect("a part fits a record")
            .record_len;
        WPart {
            source_id: r.source_id,
            body: r.body,
            record: (r.body.offset - start, len),
            content,
            dead,
        }
    }
}

/// What [`LogWriter::index_names`] finds in the base's log.
pub(super) struct IndexNames {
    /// The regions an `Index` there names anything in.
    pub(super) seqs: BTreeSet<u64>,
    /// The part records they name, by body log address.
    pub(super) parts: LogParts,
    /// The cost of checking those parts (`Use::Check`).
    pub(super) check: u64,
    /// The highest `seq` a `MoveBlobs` there names, 0 when none does.
    pub(super) moved_to: u64,
}

impl LogWriter {
    /// Before an `Index`: apply the rewrite rule, and write and sync the
    /// new parts the `Index` needs (§R3.1). On error the `Index` is not
    /// written and the parts this attempt wrote are given up (§R7.4: a
    /// failed part is never named); the open cold region is closed, and
    /// counts as a region left after a failure. An error can also hold a
    /// position (a failed cold header), set a change owed (a failed sync
    /// with bytes unsynced in the head region, §R6.4), count toward the cap
    /// and stop the writer there (§R6.3), and free closed cold regions that
    /// nothing keeps. A full sync before such a free that fails, on success
    /// as on error, can set a change owed too: the caller checks for one.
    ///
    /// An `Index` that, as planned, would not fit an empty region beside a
    /// marker is refused first, with nothing written (§R2.1): what does
    /// not move (§R3.1) is too large. The change it is for stays owed.
    pub(super) fn prepare_parts(&mut self) -> Result<()> {
        let plan = self.rg().plan(&self.catalog);
        if !self.rg().planned_fits(plan.len) {
            let r = self.rg_mut();
            if r.pending.is_none() {
                r.pending = Some(super::Pending::Leave { abandoned: false });
            }
            return Err(super::index_too_large(
                plan.len.saturating_add(INDEX_SLACK),
                r.region_bytes,
            ));
        }
        let dropped = self.rg().parts.len() - plan.keep.len();
        if plan.new.is_empty() && dropped == 0 {
            return Ok(());
        }
        let closed_before = self.rg().cold.map(|c| c.seq);
        let written = if plan.new.is_empty() {
            Vec::new()
        } else {
            match self.write_parts(plan.new) {
                Ok(w) => w,
                Err(e) => {
                    trace(|| format!("parts: {e}"));
                    // The cold region a failed part was written to may now
                    // hold nothing anything keeps.
                    self.free_unkept_cold();
                    return Err(super::io(&self.path, "write Index parts in")(e));
                }
            }
        };
        let r = self.rg_mut();
        let keep: BTreeSet<usize> = plan.keep.into_iter().collect();
        let gone: Vec<u64> = r
            .parts
            .iter()
            .enumerate()
            .filter(|(k, _)| !keep.contains(k))
            .map(|(_, p)| seq_of(p.body.offset))
            .collect();
        let mut k = 0;
        r.parts.retain(|_| {
            k += 1;
            keep.contains(&(k - 1))
        });
        trace(|| format!("parts: dropped {dropped}, wrote {}", written.len()));
        for _ in 0..written.len() {
            super::note_part(super::PartNote::Written);
        }
        for _ in 0..plan.died {
            super::note_part(super::PartNote::Died);
        }
        for _ in 0..dropped - plan.died {
            super::note_part(super::PartNote::Rewritten);
        }
        r.parts.extend(written);
        r.refresh_part_live();
        if r.mutated(Mutation::FreeDroppedPartAtOnce) {
            let holding: BTreeSet<u64> = r.parts.iter().map(|p| seq_of(p.body.offset)).collect();
            let open = r.cold.map(|c| c.seq);
            let victims: Vec<u32> = r
                .in_use
                .iter()
                .filter(|(_, u)| {
                    gone.contains(&u.seq) && !holding.contains(&u.seq) && Some(u.seq) != open
                })
                .map(|(&p, _)| p)
                .collect();
            if !victims.is_empty() {
                self.free_positions(&victims);
            }
        }
        if self.rg().cold.map(|c| c.seq) != closed_before {
            // A cold region filled and was closed: free what nothing keeps.
            self.free_unkept_cold();
        }
        Ok(())
    }

    /// Write `new` as parts, each a `Blobs` record of its own with `count`
    /// 1, into the open cold region (opening one, its header synced, when
    /// there is none or the record does not fit), then sync (§R3.1).
    ///
    /// On error the parts this attempt wrote are given up with the failed
    /// one (§R7.4): none is named, and the next attempt writes what it
    /// needs again. The end of each cold region they were written to goes
    /// back to where it was before the attempt, so that no `Regions`
    /// section gives an end past a part whose write or sync failed, which
    /// a power loss may leave torn and `verify` would report (§R3, §R9).
    fn write_parts(&mut self, new: Vec<(u32, Body)>) -> std::io::Result<Vec<WPart>> {
        let mut out = Vec::with_capacity(new.len());
        let mut before = BTreeMap::new();
        match self.write_parts_into(new, &mut out, &mut before) {
            Ok(()) => Ok(out),
            Err(e) => {
                self.rg_mut().ends.extend(before);
                if self.rg().mutated(Mutation::KeepAttemptPartsAfterFailure) {
                    let r = self.rg_mut();
                    r.parts.extend(out);
                    r.refresh_part_live();
                }
                Err(e)
            }
        }
    }

    /// [`Self::write_parts`], each part pushed to `out` once written, and
    /// the end of each cold region it writes to, before its first part,
    /// put in `before` by `seq`.
    fn write_parts_into(
        &mut self,
        new: Vec<(u32, Body)>,
        out: &mut Vec<WPart>,
        before: &mut BTreeMap<u64, u64>,
    ) -> std::io::Result<()> {
        let space = std::sync::Arc::clone(&self.rg().space);
        for (source_id, body) in new {
            let bytes = body.encode(Addrs(Some(&space)));
            let blob = Blob {
                offset: 0,
                len: len32(bytes.len()),
                crc: crc32c::crc32c(&bytes),
            };
            let mut meta = Vec::new();
            meta.put_u32(1);
            meta.put_blob(blob);
            debug_assert_eq!(meta.len(), PART_META as usize);
            let layout = Layout::of(PART_META, bytes.len() as u64).expect("a part fits a record");
            debug_assert!(layout.record_len <= self.rg().region_bytes / 2);
            let fits = |c: &Cold, r: &Regions| {
                let start = r.start(c.position) + HEADER_BLOCK;
                c.next + layout.record_len <= start + r.cold_cap
            };
            if !self.rg().cold.is_some_and(|c| fits(&c, self.rg())) {
                self.rg_mut().cold = None;
                self.open_cold()?;
            }
            let c = self.rg().cold.expect("a cold region is open");
            before.entry(c.seq).or_insert(c.next);
            let rec = encode_seeded(
                Some(seed_crc(c.seq, c.nonce)),
                Kind::Blobs as u8,
                0,
                0,
                &meta,
                &bytes,
            );
            let wrote = self.media.write_at(&self.faults, &rec, c.next);
            trace(|| format!("part of source {source_id} at {:#x}: {wrote:?}", c.next));
            if let Err(e) = wrote {
                self.cold_failed(&e);
                return Err(e);
            }
            let within = c.next - self.rg().start(c.position);
            out.push(WPart {
                source_id,
                body: Ref {
                    offset: addr(c.seq, within + layout.body_start),
                    len: blob.len,
                    crc: blob.crc,
                },
                record: (addr(c.seq, within), layout.record_len),
                content: body,
                dead: Vec::new(),
            });
            let r = self.rg_mut();
            let next = c.next + layout.record_len;
            r.cold = Some(Cold { next, ..c });
            r.ends.insert(c.seq, next);
        }
        if !self.rg().mutated(Mutation::PartsNotSynced) {
            let synced = self.media.sync(&self.faults, Durability::Commit);
            trace(|| format!("parts sync: {synced:?}"));
            if let Err(e) = synced {
                self.cold_failed(&e);
                self.file_sync_failed(&e);
                return Err(e);
            }
        }
        Ok(())
    }

    /// A part's write or sync, or a cold region's growth or header,
    /// failed: the open cold region, if any, is closed (§R7.4). A cold
    /// region closed after a failure is a region left after a failure, and
    /// counts once toward the cap (§R6.3, "The cap"; §R6.4): past the
    /// limit the writer stops with this error.
    pub(super) fn cold_failed(&mut self, e: &std::io::Error) {
        let r = self.rg_mut();
        let closed = if r.mutated(Mutation::ColdStaysOpenAfterFailure) {
            r.cold.is_some()
        } else {
            r.cold.take().is_some()
        };
        if super::is_enospc(e) {
            r.enospc = true;
        }
        if closed && !r.mutated(Mutation::ColdFailuresUncounted) {
            r.regions_abandoned += 1;
            if r.count_failure() {
                r.stopped = Some(e.to_string());
            }
        }
    }

    /// A cold region's header attempt at `p` failed: the position is held
    /// until the next change completes, as a change's failed header's is,
    /// and counts once toward the cap, when it becomes held (§R6.3). A
    /// header goes only to a position not held ([`Self::take_position`]),
    /// so each failure holds a new one.
    fn cold_header_failed(&mut self, p: u32, e: &std::io::Error) {
        self.cold_failed(e);
        let r = self.rg_mut();
        let newly = r.held.insert(p);
        debug_assert!(newly, "a cold header at a held position");
        if !r.mutated(Mutation::ColdFailuresUncounted) && r.count_failure() {
            r.stopped = Some(e.to_string());
        }
    }

    /// Open a cold region (§R6.3, last paragraph): the free region with
    /// the lowest position, or the growth position, its header (`role` 1,
    /// no `Index`) synced before any record is written in it. A header
    /// whose write or sync fails holds its position until the next change
    /// completes, as a change's failed header does.
    pub(super) fn open_cold(&mut self) -> std::io::Result<()> {
        let p = self.take_position(Rule::LowestFree);
        let (start, region_bytes) = (self.rg().start(p), self.rg().region_bytes);
        if self.media.len_now()? < start + region_bytes {
            if let Err(e) = self.media.grow_to(&self.faults, start + region_bytes) {
                if !self.rg().mutated(Mutation::ColdGrowthNotCounted) {
                    self.rg_mut().clean.growth_failed = true;
                }
                self.cold_failed(&e);
                return Err(e);
            }
        }
        let n = super::nonce().map_err(|e| std::io::Error::other(e.to_string()))?;
        let r = self.rg_mut();
        r.high_seq += 1;
        let h = RegionHeader {
            seq: r.high_seq,
            nonce: n,
            position: p,
            file_uuid: r.file_uuid,
            role: Role::Cold,
            head_seq: r.high_head_seq,
            prev: None,
        };
        r.free.remove(&p);
        r.cancel_punches(p);
        let mut sync_failed = false;
        let written = self
            .media
            .write_at(&self.faults, &h.encode_block(), start)
            .and_then(|()| {
                self.media
                    .sync(&self.faults, Durability::Commit)
                    .inspect_err(|_| sync_failed = true)
            });
        trace(|| format!("cold header p{p} seq {}: {written:?}", h.seq));
        if let Err(e) = written {
            self.cold_header_failed(p, &e);
            if sync_failed {
                self.file_sync_failed(&e);
            }
            return Err(e);
        }
        let r = self.rg_mut();
        r.in_use.insert(
            p,
            InUse {
                seq: h.seq,
                nonce: n,
                role: Role::Cold,
            },
        );
        r.ends.insert(h.seq, start + HEADER_BLOCK);
        r.rebuild_space();
        r.cold = Some(Cold {
            position: p,
            seq: h.seq,
            nonce: n,
            next: start + HEADER_BLOCK,
        });
        Ok(())
    }

    /// Free the closed regions that nothing keeps (§R7.2), cold regions
    /// and left head regions alike: not named by the catalog, nor by an
    /// `Index` in the base's log or of a change in progress (the `Index`
    /// hold), nor holding a part the writer holds for the next `Index` or
    /// a blob still to name. Nothing is freed while a change is owed or in
    /// progress. A full sync first makes the commits that removed their
    /// items durable, and for a left head region the base's `Index`, which
    /// is later than it; then §R7.3.
    pub(super) fn free_unkept_cold(&mut self) {
        let r = self.rg();
        if r.pending.is_some() {
            // A change is owed or in progress: its completion frees them,
            // and a writer open's frees wait for it (§R6.4).
            return;
        }
        let mut keep = catalog_seqs(&self.catalog);
        keep.extend(r.log_parts.keys().map(|&b| seq_of(b)));
        if !r.mutated(Mutation::UnnamedPartsFree) {
            keep.extend(r.parts.iter().map(|p| seq_of(p.body.offset)));
        }
        if !r.mutated(Mutation::UnnamedBlobsFree) {
            keep.extend(r.to_name.iter().copied());
        }
        let held = |seq: &u64| r.index_named.contains(seq);
        let open = r.cold.map(|c| c.position);
        let victims: Vec<u32> = r
            .in_use
            .iter()
            .filter(|(&p, u)| {
                let kind = match u.role {
                    Role::Cold => !held(&u.seq),
                    Role::Head => {
                        r.clean.free_heads
                            && !r.mutated(Mutation::HeadsWaitForOpen)
                            && (r.mutated(Mutation::HeadIgnoresIndexHold) || !held(&u.seq))
                    }
                    Role::Tombstone => false,
                };
                kind && Some(p) != open && p != r.head && !keep.contains(&u.seq)
            })
            .map(|(&p, _)| p)
            .collect();
        if victims.is_empty() || self.full_sync().is_err() {
            return;
        }
        let heads = victims
            .iter()
            .filter(|p| {
                self.rg()
                    .in_use
                    .get(p)
                    .is_some_and(|u| u.role == Role::Head)
            })
            .count();
        trace(|| format!("free while running: {victims:?}, {heads} of them head regions"));
        for _ in 0..heads {
            super::cleaner::note(super::cleaner::CleanNote::HeadFreed);
        }
        self.free_positions(&victims);
    }

    /// The regions an `Index` in the base's log names anything in (§R7.2,
    /// the `Index` hold): the references of each one's inline sections,
    /// the records its `LiveRecords` lists, each part it names, and the
    /// references of the entries live in its `Segments` parts; and the
    /// part records they name, by body log address. An open decodes the
    /// base's first `Index`, and every later one, with their parts, before
    /// it applies the commits after them, and resolves each of their
    /// references through the header vector, so none of those regions may
    /// be freed while the base is the base, even when the catalog no
    /// longer names anything in them.
    ///
    /// A read that fails, an `Index` that does not decode, or a part that
    /// does not read or check, is an error: a writer open then fails rather
    /// than free a region such an `Index` might name.
    ///
    /// Also the highest `seq` a `MoveBlobs` in the base's log names, 0 when
    /// none does: a writer open issues no `seq` at or below it (§R8.3).
    pub(super) fn index_names(&self) -> std::io::Result<IndexNames> {
        let r = self.rg();
        let base = r.head_in_use().seq;
        let m = Mapped {
            inner: &self.media,
            space: &r.space,
            check_headers: false,
        };
        let mut seqs = BTreeSet::new();
        let mut parts = BTreeMap::new();
        let mut cache = PartCache::default();
        let mut check = 0u64;
        let mut moved_to = 0u64;
        for &at in self.region_frames(&BTreeSet::from([base]))?.keys() {
            let Some(f) = read_framed(&m, at, addr(base, r.region_bytes))? else {
                return Err(std::io::Error::other(format!(
                    "the record at {at:#x} no longer checks"
                )));
            };
            if f.head.kind == Kind::Commit as u8 {
                // The open decoded this log already; a commit that no
                // longer decodes names nothing here.
                if let Ok((log::Decoded::Commit(c), _)) = log::decode(&f) {
                    for op in &c.ops {
                        if let Op::MoveBlobs { moves } = op {
                            moved_to = moves
                                .iter()
                                .map(|m| seq_of(m.to.offset))
                                .fold(moved_to, u64::max);
                        }
                    }
                }
                continue;
            }
            if f.head.kind != Kind::Index as u8 {
                continue;
            }
            let i = crate::archive::v6::index::decode_index_in(&f.meta, Some(&r.space)).map_err(
                |e| std::io::Error::other(format!("the index at {at:#x} does not decode: {e:?}")),
            )?;
            seqs.extend(catalog_seqs(&i.catalog));
            seqs.extend(i.live_records.iter().map(|&a| seq_of(a)));
            if r.mutated(Mutation::IndexSeqsIgnoreParts) {
                continue;
            }
            let bodies = self.load_parts(&i, &mut cache)?;
            check = check.saturating_add(Use::Check.cost(&i.parts, &bodies));
            for (p, body) in i.parts.iter().zip(bodies) {
                seqs.insert(seq_of(p.body.offset));
                if !r.mutated(Mutation::IndexSeqsIgnorePartEntries) {
                    seqs.extend(body.live_seqs(p.dead_bits()));
                }
                let start = Regions::body_start(p.body.len);
                let len = Layout::of(PART_META, u64::from(p.body.len))
                    .expect("a part fits a record")
                    .record_len;
                parts.insert(p.body.offset, (p.body.offset - start, len));
            }
        }
        Ok(IndexNames {
            seqs,
            parts,
            check,
            moved_to,
        })
    }

    /// Read the bodies of the parts `index` names through the writer's
    /// file, each checked against its CRC and decoded.
    fn load_parts(
        &self,
        index: &IndexMeta,
        cache: &mut PartCache,
    ) -> std::io::Result<Vec<std::sync::Arc<rparts::Loaded>>> {
        let r = self.rg();
        let m = Mapped {
            inner: &self.media,
            space: &r.space,
            check_headers: false,
        };
        rparts::load(&m, &index.parts, cache, |_| Ok::<(), ()>(())).map_err(|e| match e {
            rparts::PartError::Io(e) => e,
            rparts::PartError::Damaged(d) => std::io::Error::other(d),
            rparts::PartError::Stopped(()) => unreachable!("nothing is charged"),
        })
    }

    /// A writer open's parts (§R6.4): those the newest `Index`, `newest`,
    /// names, less the metadata part of each source a `SetIdentity` in the
    /// log after it gave new metadata (§R3.1, "Frozen entries").
    pub(super) fn adopt_parts(&mut self, newest: &IndexMeta) -> std::io::Result<()> {
        if newest.parts.is_empty() || self.rg().mutated(Mutation::OpenDropsParts) {
            return Ok(());
        }
        let bodies = self.load_parts(newest, &mut PartCache::default())?;
        let identity = self.identities_after(self.newest_index)?;
        let r = self.rg_mut();
        r.parts = newest
            .parts
            .iter()
            .zip(&bodies)
            .map(|(p, b)| r.adopted(p, b))
            .filter(|p| !(p.is_metadata() && identity.contains(&p.source_id)))
            .collect();
        Ok(())
    }

    /// The sources a `SetIdentity` in the base's log after log address
    /// `from` names.
    fn identities_after(&self, from: u64) -> std::io::Result<BTreeSet<u32>> {
        let r = self.rg();
        if r.mutated(Mutation::IdentityKeepsPart) {
            return Ok(BTreeSet::new());
        }
        let base = r.head_in_use().seq;
        let m = Mapped {
            inner: &self.media,
            space: &r.space,
            check_headers: false,
        };
        let mut out = BTreeSet::new();
        for &at in self
            .region_frames(&BTreeSet::from([base]))?
            .range(from + 1..)
            .map(|(a, _)| a)
        {
            if at >= self.end {
                break;
            }
            let Some(f) = read_framed(&m, at, addr(base, r.region_bytes))? else {
                continue;
            };
            if let Ok((log::Decoded::Commit(c), _)) = log::decode(&f) {
                for op in &c.ops {
                    if let Op::SetIdentity { source_id, .. } = op {
                        out.insert(*source_id);
                    }
                }
            }
        }
        Ok(out)
    }

    /// A commit applied `ops`: a `SetIdentity` stops naming its source's
    /// metadata part (§R3.1, "Frozen entries").
    pub(super) fn parts_on_commit<B>(&mut self, ops: &[Op<B>]) {
        if self.rg().mutated(Mutation::IdentityKeepsPart) {
            return;
        }
        let all = self.rg().mutated(Mutation::SourceOpsDropPart);
        let ids: BTreeSet<u32> = ops
            .iter()
            .flat_map(|op| match op {
                Op::SetIdentity { source_id, .. } => vec![*source_id],
                Op::SetLabels { source_id, .. }
                | Op::SetOrigin { source_id, .. }
                | Op::SetComplete { source_id, .. }
                | Op::SetHeartbeatInterval { source_id, .. }
                    if all =>
                {
                    vec![*source_id]
                }
                Op::Beat { beats } if all => beats.iter().map(|b| b.0).collect(),
                _ => Vec::new(),
            })
            .collect();
        if ids.is_empty() {
            return;
        }
        let r = self.rg_mut();
        r.parts
            .retain(|p| !(p.is_metadata() && ids.contains(&p.source_id)));
        r.refresh_part_live();
    }

    /// The part records counted live as a rebuild from the file finds
    /// them: those an `Index` in the base's log names, and the writer's.
    #[cfg(any(test, all(feature = "test-support", feature = "write")))]
    pub(super) fn part_records_rebuilt(&self) -> std::io::Result<BTreeMap<u64, u64>> {
        let parts = self.index_names()?.parts;
        let mut out: BTreeMap<u64, u64> = parts.into_values().collect();
        out.extend(self.rg().parts.iter().map(|p| p.record));
        Ok(out)
    }

    /// The parts the next `Index` names: `(source_id, metadata?, body log
    /// address)`.
    #[cfg(test)]
    pub(crate) fn parts_held(&self) -> Vec<(u32, bool, u64)> {
        self.rg()
            .parts
            .iter()
            .map(|p| (p.source_id, p.is_metadata(), p.body.offset))
            .collect()
    }

    /// T and the most entry bytes in one part, as this writer uses them.
    #[cfg(test)]
    pub(crate) fn part_limits_used(&self) -> (u64, u64) {
        (self.rg().part_t, self.rg().part_max)
    }

    /// The entries of each `Segments` part the next `Index` names: its
    /// body's log address, and the `seq` of each entry, in body order.
    #[cfg(test)]
    pub(crate) fn part_entries_for_test(&self) -> Vec<(u64, Vec<u64>)> {
        self.rg()
            .parts
            .iter()
            .filter_map(|p| match &p.content {
                Body::Segments(list) => Some((p.body.offset, list.iter().map(|e| e.1).collect())),
                Body::Metadata(_) => None,
            })
            .collect()
    }

    /// The change owed: `none`, `leave`, `header` or `index`.
    #[cfg(test)]
    pub(crate) fn pending_for_test(&self) -> &'static str {
        match self.rg().pending {
            None => "none",
            Some(super::Pending::Leave { .. }) => "leave",
            Some(super::Pending::Header { .. }) => "header",
            Some(super::Pending::Index { .. }) => "index",
        }
    }

    /// Close the open cold region, as a full one is closed.
    #[cfg(test)]
    pub(crate) fn close_cold_for_test(&mut self) {
        self.rg_mut().cold = None;
    }
}

#[cfg(test)]
impl LogWriter {
    /// The `Parts` section of the newest `Index`, as the file holds it.
    pub(crate) fn newest_parts_for_test(&self) -> Vec<PartRef> {
        let r = self.rg();
        let m = Mapped {
            inner: &self.media,
            space: &r.space,
            check_headers: false,
        };
        let end = addr(seq_of(self.newest_index), r.region_bytes);
        let f = read_framed(&m, self.newest_index, end)
            .expect("the newest Index reads")
            .expect("the newest Index checks");
        crate::archive::v6::index::decode_index_in(&f.meta, Some(&r.space))
            .expect("the newest Index decodes")
            .parts
    }

    /// The length of the newest `Index` record written, or read at open.
    pub(crate) fn last_index_len_for_test(&self) -> u64 {
        self.rg().last_index_len
    }

    /// The positions and roles of the regions in use.
    pub(crate) fn regions_in_use_for_test(&self) -> Vec<(u32, u64, Role)> {
        self.rg()
            .in_use
            .iter()
            .map(|(&p, u)| (p, u.seq, u.role))
            .collect()
    }

    /// Set the `end` the next `Index`'s `Regions` section gives the
    /// region `seq` (a file offset), right or not.
    #[cfg(test)]
    pub(crate) fn set_region_end_for_test(&mut self, seq: u64, end: u64) {
        self.rg_mut().ends.insert(seq, end);
    }
}

#[cfg(all(test, feature = "write"))]
impl LogWriter {
    /// The planned length of the next `Index`.
    pub(crate) fn plan_len_for_test(&self) -> u64 {
        self.rg().plan(&self.catalog).len
    }
}
