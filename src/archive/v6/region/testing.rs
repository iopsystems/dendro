//! A writer of region files for tests (FORMAT-v6-regions §R6), in memory.
//!
//! It writes what §R6 says a writer writes, in the order it says, into a
//! byte image, and stops between any two steps a test names, so a test
//! can build every state the crash table (§R12) leaves on disk. It does
//! not sync, punch or fail: a test makes those states by editing the
//! image. It is not the writer of region files, which comes later and
//! keeps its own state; this one keeps only what the tests need.
//!
//! Without `test-support`, only the crate's own tests use it, and not all
//! of it.
#![cfg_attr(not(feature = "test-support"), allow(dead_code))]

use std::collections::{BTreeMap, BTreeSet};

use super::parts::{self, Body, NamedPart, PartRef, PARTS_SECTION};
use super::{
    addr, region_start, seed_crc, Prev, RegionEntry, RegionHeader, RegionsSection, Role, Space,
    Vector, FIRST_REGION, HEADER_BLOCK,
};
use crate::archive::v6::catalog::Catalog;
use crate::archive::v6::codec::FileId;
use crate::archive::v6::index::{self, encode_index_in, encode_index_with_parts, Addrs};
use crate::archive::v6::ops::{decode_commit_in, encode_commit, encode_commit_in, Op};
use crate::archive::v6::record::{
    encode, encode_closed, encode_seeded, HeaderMeta, Kind, FORMAT_VERSION, MAGIC,
};

/// A part the test writer has written: its source, its body's log
/// address, length and CRC, and the body.
#[derive(Debug, Clone)]
pub(crate) struct WrittenPart {
    pub(crate) source_id: u32,
    pub(crate) body: crate::archive::v6::codec::Ref,
    pub(crate) content: Body,
}

/// A region in use, as the test writer tracks it.
#[derive(Debug, Clone, Copy)]
struct InUse {
    seq: u64,
    nonce: u64,
    role: Role,
    /// Where a left head region's log ends (file offset); 0 for the head.
    end: u64,
}

/// A region file being written in memory.
#[derive(Debug, Clone)]
pub(crate) struct RegionWriter {
    pub(crate) bytes: Vec<u8>,
    pub(crate) header: HeaderMeta,
    pub(crate) region_bytes: u64,
    pub(crate) catalog: Catalog,
    /// Regions in use by position.
    regions: BTreeMap<u32, InUse>,
    /// The head region's position.
    head: u32,
    /// The file offset where the next record goes in the head region.
    pub(crate) at: u64,
    /// The next record's number.
    pub(crate) number: u64,
    /// The file offset of the head region's newest `Index`.
    index_at: u64,
    /// The highest `seq` issued, tombstones included.
    high_seq: u64,
    /// The highest `seq` of a head header written: every header and
    /// tombstone carries it as `head_seq` (§R2.2, §R2.7).
    high_head_seq: u64,
    /// Positions a failed header attempt left (§R6.3, "Held positions"):
    /// not free, and not in use, until [`free`](Self::free) frees them.
    pub(crate) held: BTreeSet<u32>,
    nonce_state: u64,
    /// A region change begun and not finished: the new header's position
    /// and `seq`.
    changing: Option<(u32, Prev)>,
    /// The end and number of the last commit with operations written, for
    /// a change that leaves its marker outside the log (§R2.5).
    last_commit: Option<(u64, u64)>,
    /// A `Regions` section the next `Index` writes in place of the true
    /// one, for tests of `verify`.
    pub(crate) regions_override: Option<RegionsSection>,
    /// A section of this type, empty, added to the next `Index`.
    pub(crate) extra_section: Option<u16>,
    /// The meta length each `Index` is padded to with a section this
    /// build skips (code 0x40), when it is shorter by 6 bytes or more.
    pub(crate) pad_index_to: Option<usize>,
    /// The parts every `Index` names, in order (§R3.1), until
    /// [`unname_part`](Self::unname_part) drops one.
    pub(crate) parts: Vec<WrittenPart>,
    /// A `Parts` section the next `Index` writes in place of the true
    /// one, for tests of damage. The inline sections are the true ones.
    pub(crate) parts_override: Option<Vec<PartRef>>,
    /// The cold region parts are written to, and the file offset where
    /// its next `Blobs` record goes.
    cold: Option<(u32, u64)>,
    /// The file offset of a commit whose write or sync failed: the head
    /// region's log ends there, and the next change leaves the region
    /// with `prev_abandoned` (§R6.4).
    pub(crate) failed_at: Option<u64>,
}

impl RegionWriter {
    /// Create a file (§R6.1): the magic, the header, zeros to 4,096,
    /// region 0's header (`seq` 1, head) and its `Index`.
    pub(crate) fn create(region_bytes: u64, file_uuid: FileId) -> RegionWriter {
        let header = HeaderMeta {
            format_version: FORMAT_VERSION,
            file_uuid,
            rebased_from: None,
            lineage_uuid: file_uuid,
            generation: 0,
            created_wall_ns: 0,
            created_by: "dendro region test writer".into(),
            region_bytes: Some(region_bytes),
        };
        let mut bytes = MAGIC.to_vec();
        bytes.extend(encode(Kind::Header as u8, 0, 0, &header.encode(), &[]));
        assert!(bytes.len() as u64 <= FIRST_REGION);
        bytes.resize(FIRST_REGION as usize, 0);
        let mut w = RegionWriter {
            bytes,
            header,
            region_bytes,
            catalog: Catalog::new(file_uuid),
            regions: BTreeMap::new(),
            head: 0,
            at: 0,
            number: 1,
            index_at: 0,
            high_seq: 0,
            high_head_seq: 0,
            held: BTreeSet::new(),
            nonce_state: u64::from_le_bytes(file_uuid[..8].try_into().expect("8 bytes")) | 1,
            changing: None,
            last_commit: None,
            failed_at: None,
            regions_override: None,
            extra_section: None,
            pad_index_to: None,
            parts: Vec::new(),
            parts_override: None,
            cold: None,
        };
        let prev = Prev {
            seq: 0,
            end: 0,
            abandoned: false,
            first_number: 1,
        };
        w.write_header(0, Role::Head, Some(prev));
        w.head = 0;
        w.at = region_start(0, region_bytes) + HEADER_BLOCK;
        w.write_index();
        w
    }

    fn next_nonce(&mut self) -> u64 {
        // xorshift64: a fresh value per header write, the same per run.
        let mut x = self.nonce_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.nonce_state = x;
        x
    }

    /// The `seq` and nonce of the head region.
    pub(crate) fn head_seq(&self) -> u64 {
        self.regions[&self.head].seq
    }

    /// The head region's position.
    pub(crate) fn head_position(&self) -> u32 {
        self.head
    }

    /// The file offset where region `p` starts.
    pub(crate) fn region_start(&self, p: u32) -> u64 {
        region_start(p, self.region_bytes)
    }

    fn grow_to(&mut self, p: u32) {
        let end = (self.region_start(p) + self.region_bytes) as usize;
        if self.bytes.len() < end {
            self.bytes.resize(end, 0);
        }
    }

    /// Write `data` at file offset `at`, growing the image.
    pub(crate) fn put(&mut self, at: u64, data: &[u8]) {
        let end = at as usize + data.len();
        if self.bytes.len() < end {
            self.bytes.resize(end, 0);
        }
        self.bytes[at as usize..end].copy_from_slice(data);
    }

    /// Write a header or tombstone block at `p` with the next `seq`, a
    /// fresh nonce and the writer's `head_seq`. Returns the header.
    fn write_block(&mut self, p: u32, role: Role, prev: Option<Prev>) -> RegionHeader {
        self.grow_to(p);
        self.high_seq += 1;
        if role == Role::Head {
            self.high_head_seq = self.high_seq;
        }
        let h = RegionHeader {
            seq: self.high_seq,
            nonce: self.next_nonce(),
            position: p,
            file_uuid: self.header.file_uuid,
            role,
            head_seq: self.high_head_seq,
            prev,
        };
        let block = h.encode_block();
        let start = self.region_start(p);
        self.put(start, &block);
        h
    }

    /// Write a region header at `p` with a new `seq` and nonce, and track
    /// it as in use. Returns its `seq`.
    fn write_header(&mut self, p: u32, role: Role, prev: Option<Prev>) -> u64 {
        let h = self.write_block(p, role, prev);
        self.regions.insert(
            p,
            InUse {
                seq: h.seq,
                nonce: h.nonce,
                role,
                end: 0,
            },
        );
        h.seq
    }

    /// The space of the regions in use, as a reader resolves addresses.
    pub(crate) fn space(&self) -> Space {
        let v = Vector::read(&self.bytes, self.region_bytes, &self.header.file_uuid)
            .expect("reads from memory")
            .expect("seqs in range");
        Space::new(self.region_bytes, self.header.file_uuid, &v)
    }

    fn regions_section(&self) -> RegionsSection {
        let mut regions: Vec<RegionEntry> = self
            .regions
            .iter()
            .map(|(&position, r)| RegionEntry {
                position,
                seq: r.seq,
                role: r.role,
                end: r.end,
            })
            .collect();
        regions.sort_by_key(|e| e.seq);
        RegionsSection {
            regions,
            high_seq: self.high_seq,
        }
    }

    fn seed(&self) -> u32 {
        let r = self.regions[&self.head];
        seed_crc(r.seq, r.nonce)
    }

    /// The log address of a file offset in the head region.
    pub(crate) fn head_addr(&self, file_offset: u64) -> u64 {
        addr(self.head_seq(), file_offset - self.region_start(self.head))
    }

    /// Room left in the head region.
    pub(crate) fn room(&self) -> u64 {
        self.region_start(self.head) + self.region_bytes - self.at
    }

    /// Write a seeded record in the head region at `self.at`; returns its
    /// file offset.
    fn record(&mut self, kind: Kind, meta: &[u8], body: &[u8]) -> u64 {
        let bytes = encode_seeded(
            Some(self.seed()),
            kind as u8,
            self.number,
            self.index_at,
            meta,
            body,
        );
        assert!(
            bytes.len() as u64 <= self.room(),
            "a record of {} bytes does not fit the head region's {} left",
            bytes.len(),
            self.room()
        );
        let at = self.at;
        self.put(at, &bytes);
        self.at += bytes.len() as u64;
        self.number += 1;
        at
    }

    /// Write an `Index` of the catalog in the head region.
    pub(crate) fn write_index(&mut self) -> u64 {
        let at = self.at;
        self.index_at = at;
        let space = self.space();
        let section = self
            .regions_override
            .take()
            .unwrap_or_else(|| self.regions_section());
        let named: Vec<NamedPart<'_>> = self
            .parts
            .iter()
            .map(|p| NamedPart {
                source_id: p.source_id,
                body: p.body,
                content: &p.content,
                dead: &[],
            })
            .collect();
        let live = self.catalog.live_records();
        let offset = self.head_addr(at);
        let mut meta = match self.parts_override.take() {
            None => encode_index_with_parts(&self.catalog, live, offset, &space, &section, &named),
            Some(refs) => {
                // A part of a source the catalog no longer holds does not
                // shape the inline sections.
                let named: Vec<NamedPart<'_>> = named
                    .into_iter()
                    .filter(|p| self.catalog.sources.contains_key(&p.source_id))
                    .collect();
                let (inline, _) = parts::split(&self.catalog, &named);
                let mut meta = encode_index_in(&inline, live, offset, Some((&space, &section)));
                let count = u32::from_le_bytes(meta[..4].try_into().unwrap());
                meta[..4].copy_from_slice(&(count + 1).to_le_bytes());
                index::section(
                    &mut meta,
                    PARTS_SECTION,
                    parts::encode_section(&refs, Addrs(Some(&space))),
                );
                meta
            }
        };
        if let Some(kind) = self.extra_section.take() {
            let count = u32::from_le_bytes(meta[..4].try_into().unwrap());
            meta[..4].copy_from_slice(&(count + 1).to_le_bytes());
            meta.extend_from_slice(&kind.to_le_bytes());
            meta.extend_from_slice(&0u32.to_le_bytes());
        }
        if let Some(n) = self.pad_index_to {
            if let Some(pad) = n.checked_sub(meta.len() + 6) {
                let count = u32::from_le_bytes(meta[..4].try_into().unwrap());
                meta[..4].copy_from_slice(&(count + 1).to_le_bytes());
                index::section(&mut meta, 0x40, vec![0; pad]);
            }
        }
        self.record(Kind::Index, &meta, &[])
    }

    /// Write `n` `Index` records of the catalog in the head region, as `n`
    /// open and close cycles that change nothing write, splitting the
    /// catalog over the named parts once. Each is the `Index`
    /// [`write_index`](Self::write_index) writes there.
    #[cfg(test)]
    pub(crate) fn write_indexes(&mut self, n: usize) {
        let space = self.space();
        let named: Vec<NamedPart<'_>> = self
            .parts
            .iter()
            .map(|p| NamedPart {
                source_id: p.source_id,
                body: p.body,
                content: &p.content,
                dead: &[],
            })
            .collect();
        let (inline, refs) = parts::split(&self.catalog, &named);
        let live = self.catalog.live_records();
        for _ in 0..n {
            let at = self.at;
            self.index_at = at;
            let section = self.regions_section();
            let mut meta = encode_index_in(
                &inline,
                live.clone(),
                self.head_addr(at),
                Some((&space, &section)),
            );
            if !refs.is_empty() {
                let count = u32::from_le_bytes(meta[..4].try_into().unwrap());
                meta[..4].copy_from_slice(&(count + 1).to_le_bytes());
                index::section(
                    &mut meta,
                    PARTS_SECTION,
                    parts::encode_section(&refs, Addrs(Some(&space))),
                );
            }
            self.record(Kind::Index, &meta, &[]);
        }
    }

    /// Write a commit of `ops` without its marker, changing region first
    /// when it does not fit (§R6.2); returns its file offset.
    pub(crate) fn commit_bare(&mut self, ops: &[Op<Vec<u8>>]) -> u64 {
        let space = self.space();
        let (meta, body) = encode_commit_in(ops, Some(&space));
        let len = encode(Kind::Commit as u8, 0, 0, &meta, &body).len() as u64;
        if len + crate::archive::v6::log::MARKER_LEN > self.room() {
            self.change_region(false);
        }
        let at = self.at;
        let rec = self.record(Kind::Commit, &meta, &body);
        if !ops.is_empty() {
            self.last_commit = Some((self.at, self.number - 1));
        }
        let a = self.head_addr(rec);
        let body_start = a + crate::archive::v6::record::Layout::of(
            crate::archive::v6::codec::len32(meta.len()),
            body.len() as u64,
        )
        .expect("fits")
        .body_start;
        let decoded = decode_commit_in(&meta, body.len() as u64, Some(&space)).expect("decodes");
        self.catalog
            .apply_commit(a, body_start, &decoded.ops)
            .expect("the test's commit applies");
        at
    }

    /// Write a commit of `ops` whose write or sync fails: its bytes are in
    /// the head region and its operations are not in the catalog. The
    /// writer writes nothing more in the region (§R6.4); the next change
    /// names the commit's start as `prev_end`.
    pub(crate) fn commit_failed(&mut self, ops: &[Op<Vec<u8>>]) -> u64 {
        let (meta, body) = encode_commit_in(ops, Some(&self.space()));
        let number = self.number;
        let at = self.record(Kind::Commit, &meta, &body);
        // The number is taken again by the next region's `Index`.
        self.number = number;
        self.failed_at = Some(at);
        at
    }

    /// Free the region at `p` with a tombstone over its header block,
    /// leaving the rest: a punch that failed (§R7.3). A held position is
    /// freed the same way.
    pub(crate) fn free_unpunched(&mut self, p: u32) {
        assert_ne!(p, self.head, "the head region is never freed");
        if !self.held.remove(&p) {
            let r = self.regions.remove(&p).expect("a region in use");
            let live: BTreeSet<u64> = self.catalog.live_records();
            assert!(
                live.iter().all(|&a| super::seq_of(a) != r.seq),
                "a freed region holds no live record"
            );
        }
        self.write_block(p, Role::Tombstone, None);
    }

    /// The header block of region `p`, as the image holds it.
    pub(crate) fn header_block(&self, p: u32) -> Vec<u8> {
        let start = self.region_start(p) as usize;
        self.bytes[start..start + HEADER_BLOCK as usize].to_vec()
    }

    /// Open a cold region (§R6.3, last paragraph) and write one `Blobs`
    /// record holding `blobs` in it (§R2.6). Returns its position.
    pub(crate) fn cold_region(&mut self, blobs: &[&[u8]]) -> u32 {
        let p = self.next_position();
        let seq = self.write_header(p, Role::Cold, None);
        let nonce = self.regions[&p].nonce;
        let mut meta = Vec::new();
        let mut body = Vec::new();
        crate::archive::v6::codec::Put::put_u32(&mut meta, blobs.len() as u32);
        for b in blobs {
            let blob = crate::archive::v6::codec::Blob {
                offset: body.len() as u64,
                len: b.len() as u32,
                crc: crc32c::crc32c(b),
            };
            crate::archive::v6::codec::Put::put_blob(&mut meta, blob);
            body.extend_from_slice(b);
        }
        let rec = encode_seeded(
            Some(seed_crc(seq, nonce)),
            Kind::Blobs as u8,
            0,
            0,
            &meta,
            &body,
        );
        let at = self.region_start(p) + HEADER_BLOCK;
        self.put(at, &rec);
        if let Some(r) = self.regions.get_mut(&p) {
            r.end = at + rec.len() as u64;
        }
        p
    }

    /// Write `body` as a part (§R2.6): a `Blobs` record of one blob in the
    /// cold region parts go to, opening one when there is none or the
    /// record does not fit. Returns the body's log address, length and
    /// CRC. Nothing names it until [`name_part`](Self::name_part).
    pub(crate) fn write_part_bytes(&mut self, body: &[u8]) -> crate::archive::v6::codec::Ref {
        use crate::archive::v6::codec::{len32, Blob, Put, Ref};
        let blob = Blob {
            offset: 0,
            len: len32(body.len()),
            crc: crc32c::crc32c(body),
        };
        let mut meta = Vec::new();
        meta.put_u32(1);
        meta.put_blob(blob);
        let len = encode(Kind::Blobs as u8, 0, 0, &meta, body).len() as u64;
        let fits = |&(p, at): &(u32, u64)| at + len <= self.region_start(p) + self.region_bytes;
        let (p, at) = match self.cold.filter(fits) {
            Some(c) => c,
            None => {
                let p = self.next_position();
                self.write_header(p, Role::Cold, None);
                (p, self.region_start(p) + HEADER_BLOCK)
            }
        };
        let r = self.regions[&p];
        let rec = encode_seeded(
            Some(seed_crc(r.seq, r.nonce)),
            Kind::Blobs as u8,
            0,
            0,
            &meta,
            body,
        );
        self.put(at, &rec);
        let end = at + rec.len() as u64;
        self.cold = Some((p, end));
        self.regions.get_mut(&p).expect("in use").end = end;
        let body_start =
            crate::archive::v6::record::Layout::of(len32(meta.len()), body.len() as u64)
                .expect("fits")
                .body_start;
        Ref {
            offset: addr(r.seq, at - self.region_start(p) + body_start),
            len: blob.len,
            crc: blob.crc,
        }
    }

    /// Write `content` as a part of `source_id` and name it in every
    /// later `Index`. Returns its index in [`parts`](Self::parts).
    pub(crate) fn write_part(&mut self, source_id: u32, content: Body) -> usize {
        let space = self.space();
        let bytes = content.encode(Addrs(Some(&space)));
        let body = self.write_part_bytes(&bytes);
        self.name_part(source_id, body, content)
    }

    /// Name the part at `body` in every later `Index`. Returns its index
    /// in [`parts`](Self::parts).
    pub(crate) fn name_part(
        &mut self,
        source_id: u32,
        body: crate::archive::v6::codec::Ref,
        content: Body,
    ) -> usize {
        self.parts.push(WrittenPart {
            source_id,
            body,
            content,
        });
        self.parts.len() - 1
    }

    /// Stop naming part `i`.
    pub(crate) fn unname_part(&mut self, i: usize) {
        self.parts.remove(i);
    }

    /// Write the header of the cold region at `p` again with its `seq`
    /// and a new nonce, as a region freed and reused under a `seq` issued
    /// again holds it (FORMAT-v6-regions §R8.3), and write each named
    /// part in it again, the same bytes at the same place, under the new
    /// seed.
    #[cfg(test)]
    pub(crate) fn reissue_cold(&mut self, p: u32) {
        use crate::archive::v6::codec::{Blob, Put};
        let old = self.regions[&p];
        assert_eq!(old.role, Role::Cold, "a cold region");
        let mut h = super::read_region_header(
            &self.bytes[..],
            p,
            self.region_bytes,
            &self.header.file_uuid,
        )
        .expect("reads from memory")
        .expect("a header this build reads")
        .expect("a header that checks");
        h.nonce = self.next_nonce();
        let start = self.region_start(p);
        self.put(start, &h.encode_block());
        self.regions.get_mut(&p).expect("in use").nonce = h.nonce;
        let seed = seed_crc(h.seq, h.nonce);
        for part in self.parts.clone() {
            if super::seq_of(part.body.offset) != h.seq {
                continue;
            }
            let mut meta = Vec::new();
            meta.put_u32(1);
            meta.put_blob(Blob {
                offset: 0,
                len: part.body.len,
                crc: part.body.crc,
            });
            let body_start =
                crate::archive::v6::record::Layout::of(meta.len() as u32, u64::from(part.body.len))
                    .expect("fits")
                    .body_start;
            let at = start + super::within(part.body.offset);
            let body = self.bytes[at as usize..at as usize + part.body.len as usize].to_vec();
            let rec = encode_seeded(Some(seed), Kind::Blobs as u8, 0, 0, &meta, &body);
            self.put(at - body_start, &rec);
        }
    }

    /// The entries of `source_id`'s segments that no named part holds
    /// live, as a `Segments` part's body orders them.
    pub(crate) fn inline_segments(
        &self,
        source_id: u32,
    ) -> Vec<(u32, u64, crate::archive::v6::catalog::Segment)> {
        let named: Vec<NamedPart<'_>> = self
            .parts
            .iter()
            .map(|p| NamedPart {
                source_id: p.source_id,
                body: p.body,
                content: &p.content,
                dead: &[],
            })
            .collect();
        let (inline, _) = parts::split(&self.catalog, &named);
        inline.sources[&source_id]
            .streams
            .iter()
            .flat_map(|(&sid, st)| st.segments.iter().map(move |(&q, s)| (sid, q, s.clone())))
            .collect()
    }

    /// The `Parts` section the next `Index` would write.
    #[cfg(test)]
    pub(crate) fn parts_section(&self) -> Vec<PartRef> {
        let named: Vec<NamedPart<'_>> = self
            .parts
            .iter()
            .map(|p| NamedPart {
                source_id: p.source_id,
                body: p.body,
                content: &p.content,
                dead: &[],
            })
            .collect();
        parts::split(&self.catalog, &named).1
    }

    /// Write a sync marker: a commit with no operations.
    pub(crate) fn marker(&mut self) -> u64 {
        let (meta, body) = encode_commit::<Vec<u8>>(&[]);
        self.record(Kind::Commit, &meta, &body)
    }

    /// Write a commit and its marker (§R6.2); returns the commit's file
    /// offset.
    pub(crate) fn commit(&mut self, ops: &[Op<Vec<u8>>]) -> u64 {
        let at = self.commit_bare(ops);
        self.marker();
        at
    }

    /// The position a region change takes (§R6.3 step 1, §R6.4 step 1):
    /// the lowest position the writer neither uses nor holds whose header
    /// block is a tombstone or does not check, or else the growth position.
    pub(crate) fn next_position(&self) -> u32 {
        let in_file = super::positions(self.bytes.len() as u64, self.region_bytes);
        (0..)
            .find(|&p| {
                !self.regions.contains_key(&p)
                    && !self.held.contains(&p)
                    && (p >= in_file
                        || super::classify(&self.header_block(p), p, &self.header.file_uuid)
                            .is_ok_and(|s| s.header().is_none_or(|h| !h.in_use())))
            })
            .expect("a position")
    }

    /// §R6.3 step 2: write the new head region's header, naming the head
    /// region as its base, with its log ending where the writer is now.
    /// Returns the new region's position. Called again before
    /// [`finish_change`](Self::finish_change), it is the retry after a
    /// failed header write or sync: the attempt's position is held, and
    /// the retry's header goes to another, with the next `seq` (§R6.3).
    pub(crate) fn begin_change(&mut self, abandoned: bool) -> u32 {
        let prev = match self.changing.take() {
            Some((held, prev)) => {
                self.regions.remove(&held);
                self.held.insert(held);
                prev
            }
            None => Prev {
                seq: self.head_seq(),
                end: self.failed_at.unwrap_or(self.at),
                abandoned: abandoned || self.failed_at.is_some(),
                first_number: self.number,
            },
        };
        self.begin_change_with(prev)
    }

    fn begin_change_with(&mut self, prev: Prev) -> u32 {
        let p = self.next_position();
        self.write_header(p, Role::Head, Some(prev));
        self.changing = Some((p, prev));
        p
    }

    /// §R6.3 step 2 after a commit whose marker the writer does not write
    /// at a region change (§R2.5): `prev_end` at the commit's end, and the
    /// number after it issued again to the new `Index`, a marker written
    /// after the commit lying outside the log.
    pub(crate) fn begin_change_after_commit(&mut self) -> u32 {
        assert!(self.changing.is_none());
        let (end, number) = self.last_commit.expect("a commit");
        let prev = Prev {
            seq: self.head_seq(),
            end,
            abandoned: false,
            first_number: number + 1,
        };
        self.begin_change_with(prev)
    }

    /// §R6.3 step 3: write the new head region's `Index`. The old head
    /// region is then left, its log ending at the `prev_end` the new
    /// header names.
    pub(crate) fn finish_change(&mut self) {
        let (p, prev) = self.changing.take().expect("a change in progress");
        let old = self.head;
        self.failed_at = None;
        self.number = prev.first_number;
        if let Some(r) = self.regions.get_mut(&old) {
            r.end = prev.end;
        }
        self.head = p;
        self.at = self.region_start(p) + HEADER_BLOCK;
        self.write_index();
    }

    /// A whole region change (§R6.3).
    pub(crate) fn change_region(&mut self, abandoned: bool) {
        self.begin_change(abandoned);
        self.finish_change();
    }

    /// A clean close (§R6.5): an `Index` and `Closed` in the head region.
    pub(crate) fn close(&mut self, finished: bool) {
        self.write_index();
        self.record(Kind::Closed, &encode_closed(finished), &[]);
    }

    /// Free the region at `p` (§R7.2, §R7.3): a tombstone over its header
    /// block, then a punch of the rest, zeros. The catalog must name
    /// nothing in it.
    pub(crate) fn free(&mut self, p: u32) {
        self.free_unpunched(p);
        let start = (self.region_start(p) + HEADER_BLOCK) as usize;
        let end = (self.region_start(p) + self.region_bytes) as usize;
        self.bytes[start..end].fill(0);
    }
}

/// A region file written in memory, for tests of the region reader
/// (FORMAT-v6-regions). Test-only: no writer of this build writes the
/// region layout yet, so this is how a test gets a region file. It writes
/// what §R6 says a writer writes, in that order, and stops between any two
/// steps; a test makes the states a sync failure, a kill or a power loss
/// leaves (§R12) by editing [`bytes_mut`](Self::bytes_mut).
///
/// Sources are numbered from 1 and streams within a source from 1, in the
/// order they are added.
#[derive(Debug, Clone)]
pub struct RegionFixture {
    pub(crate) w: RegionWriter,
}

impl RegionFixture {
    /// A new file with regions of `region_bytes`, holding region 0 with
    /// its first `Index`.
    ///
    /// # Panics
    ///
    /// When `region_bytes` is not a whole MiB from 4 MiB to 1 GiB.
    pub fn create(region_bytes: u64) -> RegionFixture {
        assert!(super::valid_region_bytes(region_bytes));
        RegionFixture {
            w: RegionWriter::create(region_bytes, [0x5a; 16]),
        }
    }

    /// Commit an `AddSource` and its marker; returns the source id.
    pub fn add_source(&mut self, uuid: &str) -> u32 {
        let source_id = self.w.catalog.next_source_id;
        self.w
            .commit(&[Op::AddSource(crate::archive::v6::ops::AddSource {
                source_id,
                uuid: uuid.into(),
                origin: None,
                labels: Default::default(),
                metadata: Default::default(),
                clock_anchor_wall_ns: 0,
                complete: false,
                heartbeat: None,
                heartbeat_interval_ns: None,
            })]);
        source_id
    }

    /// Commit an `AddSource` with `metadata` and its marker; returns the
    /// source id.
    pub fn add_source_with_metadata(&mut self, uuid: &str, metadata: &[(&str, &str)]) -> u32 {
        let source_id = self.w.catalog.next_source_id;
        self.w
            .commit(&[Op::AddSource(crate::archive::v6::ops::AddSource {
                source_id,
                uuid: uuid.into(),
                origin: None,
                labels: Default::default(),
                metadata: metadata
                    .iter()
                    .map(|&(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                clock_anchor_wall_ns: 0,
                complete: false,
                heartbeat: None,
                heartbeat_interval_ns: None,
            })]);
        source_id
    }

    /// Commit a `PatchMetadata` and its marker.
    pub fn patch_metadata(&mut self, source_id: u32, set: &[(&str, &str)], remove: &[&str]) -> u64 {
        self.w.commit(&[Op::PatchMetadata {
            source_id,
            set: set
                .iter()
                .map(|&(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            remove: remove.iter().map(|k| k.to_string()).collect(),
        }])
    }

    /// Write the segments of `source_id` that no part holds live into a
    /// new `Segments` part in a cold region (FORMAT-v6-regions §R3.1), and
    /// name it in every later `Index`. Returns the part's index among the
    /// parts named.
    ///
    /// # Panics
    ///
    /// When the file has no source `source_id`.
    pub fn move_segments_to_part(&mut self, source_id: u32) -> usize {
        let entries = self.w.inline_segments(source_id);
        self.w.write_part(source_id, Body::Segments(entries))
    }

    /// Write the metadata of `source_id` into a new metadata part in a
    /// cold region, in place of any metadata part the source has, and name
    /// it in every later `Index`. Returns the part's index among the parts
    /// named.
    ///
    /// # Panics
    ///
    /// When the file has no source `source_id`.
    pub fn move_metadata_to_part(&mut self, source_id: u32) -> usize {
        if let Some(i) = self
            .w
            .parts
            .iter()
            .position(|p| p.source_id == source_id && matches!(p.content, Body::Metadata(_)))
        {
            self.w.unname_part(i);
        }
        let map = self.w.catalog.sources[&source_id].metadata.clone();
        self.w.write_part(source_id, Body::Metadata(map))
    }

    /// Stop naming the part at index `i` among the parts named.
    ///
    /// # Panics
    ///
    /// When fewer than `i + 1` parts are named.
    pub fn unname_part(&mut self, i: usize) {
        self.w.unname_part(i)
    }

    /// Commit a `DefineStream` and its marker; returns the stream id.
    pub fn define_stream(&mut self, source_id: u32, name: &str) -> u32 {
        let stream_id = self.w.catalog.sources[&source_id]
            .next_stream_id()
            .expect("a stream id");
        self.w.commit(&[Op::DefineStream {
            source_id,
            stream_id,
            name: name.into(),
        }]);
        stream_id
    }

    fn wal_op(source_id: u32, stream_id: u32, ts: i64, row: &[u8]) -> Op<Vec<u8>> {
        Op::WalRows {
            source_id,
            rows: vec![crate::archive::v6::ops::WalRowOp {
                stream_id,
                ts,
                wall_offset: 0,
                row: row.to_vec(),
            }],
        }
    }

    /// Commit one WAL row and its marker; returns the commit's file
    /// offset.
    pub fn wal_row(&mut self, source_id: u32, stream_id: u32, ts: i64, row: &[u8]) -> u64 {
        self.w
            .commit(&[Self::wal_op(source_id, stream_id, ts, row)])
    }

    /// Commit one WAL row with no marker after it: a commit whose sync has
    /// not returned (§R2.5). Returns its file offset.
    pub fn wal_row_unsynced(&mut self, source_id: u32, stream_id: u32, ts: i64, row: &[u8]) -> u64 {
        self.w
            .commit_bare(&[Self::wal_op(source_id, stream_id, ts, row)])
    }

    /// Commit a segment of `data` with its marker; returns the commit's
    /// file offset.
    #[allow(clippy::too_many_arguments)]
    pub fn segment(
        &mut self,
        source_id: u32,
        stream_id: u32,
        seq: u64,
        rows: u64,
        first_ts: i64,
        last_ts: i64,
        data: &[u8],
    ) -> u64 {
        self.w
            .commit(&[Op::Segment(crate::archive::v6::ops::SegmentOp {
                source_id,
                stream_id,
                seq,
                rows,
                first_ts,
                last_ts,
                dropped_leading: 0,
                data: data.to_vec(),
                index: None,
            })])
    }

    /// [`segment`](Self::segment) with no marker after the commit: a
    /// commit whose sync has not returned (§R2.5). Returns its file
    /// offset.
    #[allow(clippy::too_many_arguments)]
    pub fn segment_unsynced(
        &mut self,
        source_id: u32,
        stream_id: u32,
        seq: u64,
        rows: u64,
        first_ts: i64,
        last_ts: i64,
        data: &[u8],
    ) -> u64 {
        self.w
            .commit_bare(&[Op::Segment(crate::archive::v6::ops::SegmentOp {
                source_id,
                stream_id,
                seq,
                rows,
                first_ts,
                last_ts,
                dropped_leading: 0,
                data: data.to_vec(),
                index: None,
            })])
    }

    /// Commit a `RetireRows` of a stream through `through_ts`.
    pub fn retire_rows(&mut self, source_id: u32, stream_id: u32, through_ts: i64) -> u64 {
        self.w.commit(&[Op::RetireRows {
            source_id,
            stream_id,
            through_ts,
        }])
    }

    /// Commit a `DropSegments` of one segment.
    pub fn drop_segment(&mut self, source_id: u32, stream_id: u32, seq: u64) -> u64 {
        self.w.commit(&[Op::DropSegments {
            source_id,
            segments: vec![(stream_id, seq)],
        }])
    }

    /// Commit one WAL row whose write or sync fails (§R6.4): its bytes
    /// are written, it is not in the catalog, and the next region change
    /// leaves this region with its log ending before it. Returns its file
    /// offset.
    pub fn wal_row_failed(&mut self, source_id: u32, stream_id: u32, ts: i64, row: &[u8]) -> u64 {
        self.w
            .commit_failed(&[Self::wal_op(source_id, stream_id, ts, row)])
    }

    /// Free the region at `position` with a tombstone over its header
    /// block, and leave the rest: a punch that failed (§R7.3).
    pub fn free_unpunched(&mut self, position: u32) {
        self.w.free_unpunched(position)
    }

    /// Open a cold region holding one `Blobs` record of `blobs`, which no
    /// catalog names (§R12, a cleaning whose `MoveBlobs` is not durable).
    /// Returns its position.
    pub fn cold_region(&mut self, blobs: &[&[u8]]) -> u32 {
        self.w.cold_region(blobs)
    }

    /// Write a sync marker; returns its file offset.
    pub fn marker(&mut self) -> u64 {
        self.w.marker()
    }

    /// Write an `Index` inside the head region (§R4); returns its file
    /// offset.
    pub fn index(&mut self) -> u64 {
        self.w.write_index()
    }

    /// §R6.3 step 2: write the next head region's header, synced in a
    /// real writer, and stop. Returns its position. Called again before
    /// [`finish_change`](Self::finish_change), it is the retry after a
    /// failed header write or sync: the first attempt's position is held
    /// (§R6.3, "Held positions"), and the retry's header goes to another
    /// position, with the next `seq` and a fresh nonce.
    pub fn begin_change(&mut self, abandoned: bool) -> u32 {
        self.w.begin_change(abandoned)
    }

    /// §R6.3 step 2 with `prev_end` at the end of the last commit with
    /// operations, a marker written after it lying outside the log
    /// (§R2.5). Returns the new region's position.
    pub fn begin_change_after_commit(&mut self) -> u32 {
        self.w.begin_change_after_commit()
    }

    /// Draw later nonces from `seed`: a writer that issues a `seq` again
    /// issues it with another nonce (§R8.3).
    pub fn reseed(&mut self, seed: u64) {
        self.w.nonce_state = seed | 1;
    }

    /// Make the records written from now on name the `Index` at
    /// `file_offset` as their region's newest (§R2.3): a stale or damaged
    /// `index_offset`.
    pub fn name_index(&mut self, file_offset: u64) {
        self.w.index_at = file_offset;
    }

    /// The positions a failed header attempt left and the writer holds.
    pub fn held_positions(&self) -> Vec<u32> {
        self.w.held.iter().copied().collect()
    }

    /// The header block of region `position`, as the image holds it.
    pub fn header_block(&self, position: u32) -> Vec<u8> {
        self.w.header_block(position)
    }

    /// Put `block` back as the header block of region `position`: a
    /// dropped page evicted, so a read returns an earlier value (§R2.7).
    pub fn set_header_block(&mut self, position: u32, block: &[u8]) {
        assert_eq!(block.len() as u64, HEADER_BLOCK);
        let start = self.w.region_start(position);
        self.w.put(start, block);
    }

    /// Tear the header block of region `position`: its second half is
    /// garbage, so it no longer checks (a power loss during its write).
    pub fn tear_header(&mut self, position: u32) {
        let start = self.w.region_start(position) as usize;
        for (i, b) in self.w.bytes[start + 40..start + HEADER_BLOCK as usize]
            .iter_mut()
            .enumerate()
        {
            *b ^= 0x5a ^ (i as u8);
        }
    }

    /// [`begin_change`](Self::begin_change) with `prev_end` at the file
    /// offset `prev_end`, wherever that lies: a header naming a damaged
    /// end.
    pub fn begin_change_ending_at(&mut self, prev_end: u64) -> u32 {
        self.w.failed_at = Some(prev_end);
        self.w.begin_change(true)
    }

    /// §R6.3 step 3: write the new head region's `Index`.
    pub fn finish_change(&mut self) {
        self.w.finish_change()
    }

    /// A whole region change; returns the new head region's position.
    pub fn change_region(&mut self) -> u32 {
        let p = self.w.begin_change(false);
        self.w.finish_change();
        p
    }

    /// A clean close: an `Index` and `Closed`.
    pub fn close(&mut self) {
        self.w.close(true)
    }

    /// Free the region at `position` (§R7.2, §R7.3): a tombstone over its
    /// header block, then a punch of the rest. A held position is freed
    /// the same way.
    ///
    /// # Panics
    ///
    /// When it is the head region or holds a live row.
    pub fn free(&mut self, position: u32) {
        self.w.free(position)
    }

    /// The image.
    pub fn bytes(&self) -> &[u8] {
        &self.w.bytes
    }

    /// The image, to edit.
    pub fn bytes_mut(&mut self) -> &mut Vec<u8> {
        &mut self.w.bytes
    }

    /// The file offset where region `position` starts.
    pub fn region_start(&self, position: u32) -> u64 {
        self.w.region_start(position)
    }

    /// The head region's position.
    pub fn head_position(&self) -> u32 {
        self.w.head_position()
    }

    /// The head region's `seq`.
    pub fn head_seq(&self) -> u64 {
        self.w.head_seq()
    }

    /// The file offset where the head region's log ends now.
    pub fn log_end(&self) -> u64 {
        self.w.at
    }

    /// The bytes left in the head region.
    pub fn room(&self) -> u64 {
        self.w.room()
    }

    /// The region size.
    pub fn region_bytes(&self) -> u64 {
        self.w.region_bytes
    }

    /// The file offset of the head region's first `Index`.
    pub fn first_index(&self) -> u64 {
        self.w.region_start(self.w.head_position()) + HEADER_BLOCK
    }
}
