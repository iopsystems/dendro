//! A v6 file divided into fixed regions (FORMAT-v6-regions): the region
//! header, the seeded record check, the header vector, and the address
//! space a reader reads a region file through.
//!
//! **Log addresses.** A region file names a record or blob by the `seq` of
//! the region that holds it and its file offset (§R3). Inside this build the
//! pair is one `u64`, the *log address* `seq << 32 | offset within the
//! region`, so the catalog keeps its `u64` offsets and `Ref`s, and they
//! order by log order, `(seq, offset)`, as §R3 requires. [`Mapped`] reads at
//! log addresses: it finds the region holding a `seq` in the header vector
//! and reads its bytes there. Every record read through it is checked under
//! its region's seed ([`ReadAt::crc_seed`]), so the forward read, the
//! catalog build and the reads of the linear layout (`log`) run unchanged
//! over a region.
//!
//! Only reading is implemented here, with a writer for tests
//! ([`testing`]). The writer of region files comes later; until then every
//! writer of this build writes the linear layout.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::codec::{FileId, Get, Malformed, Put};
use super::io::ReadAt;
use super::record::{encode, read_framed, Kind};

/// The first region's offset: the magic, the header record and zeros fill
/// the first 4,096 bytes (§R2.1).
pub(crate) const FIRST_REGION: u64 = 4096;
/// A region's header has a block of its own, and its records start after
/// it (§R2.2).
pub(crate) const HEADER_BLOCK: u64 = 4096;
/// `region_bytes` is a multiple of this, from [`MIN_REGION_BYTES`] to
/// [`MAX_REGION_BYTES`] (§R2.1).
pub(crate) const REGION_UNIT: u64 = 1 << 20;
pub(crate) const MIN_REGION_BYTES: u64 = 4 << 20;
pub(crate) const MAX_REGION_BYTES: u64 = 1 << 30;
/// The default `region_bytes` (§R2.1, choice 2).
pub(crate) const DEFAULT_REGION_BYTES: u64 = 16 << 20;
/// The largest `seq` this build reads: a log address holds it in 32 bits.
/// At one region change per 4 MiB this is 16 PiB of writes.
pub(crate) const MAX_SEQ: u64 = u32::MAX as u64;
/// The `Regions` index section's code (§R3): the high bit of its low byte
/// is set, so a build without it refuses the index.
pub(crate) const REGIONS_SECTION: u16 = 0x8a;

/// Whether `n` is a `region_bytes` the format allows.
pub(crate) fn valid_region_bytes(n: u64) -> bool {
    (MIN_REGION_BYTES..=MAX_REGION_BYTES).contains(&n) && n.is_multiple_of(REGION_UNIT)
}

/// The log address of `within` bytes into the region whose `seq` is `seq`.
pub(crate) fn addr(seq: u64, within: u64) -> u64 {
    debug_assert!(seq <= MAX_SEQ && within <= MAX_REGION_BYTES);
    (seq << 32) | within
}

/// The `seq` of a log address.
pub(crate) fn seq_of(addr: u64) -> u64 {
    addr >> 32
}

/// The offset within its region of a log address.
pub(crate) fn within(addr: u64) -> u64 {
    addr & 0xffff_ffff
}

/// The file offset where region `position` starts.
pub(crate) fn region_start(position: u32, region_bytes: u64) -> u64 {
    FIRST_REGION + u64::from(position) * region_bytes
}

/// The seed of `meta_crc` for a record of the region with this `seq` and
/// `nonce` (§R2.3): the CRC32C of their 16 little-endian bytes.
pub(crate) fn seed_crc(seq: u64, nonce: u64) -> u32 {
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&seq.to_le_bytes());
    b[8..].copy_from_slice(&nonce.to_le_bytes());
    crc32c::crc32c(&b)
}

/// A region's role (§R2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Role {
    Head = 0,
    Cold = 1,
}

impl Role {
    fn from_u8(v: u8) -> Option<Role> {
        match v {
            0 => Some(Role::Head),
            1 => Some(Role::Cold),
            _ => None,
        }
    }
}

/// The fields of a head region's header that name its base (§R2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Prev {
    /// The `seq` of the base head region; 0 for the first.
    pub(crate) seq: u64,
    /// The file offset where the base region's log ends; 0 for the first.
    pub(crate) end: u64,
    pub(crate) abandoned: bool,
    /// The number of the `Index` that follows this header.
    pub(crate) first_number: u64,
}

/// A region header's meta (§R2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct RegionHeader {
    pub(crate) seq: u64,
    pub(crate) nonce: u64,
    pub(crate) position: u32,
    pub(crate) file_uuid: FileId,
    pub(crate) role: Role,
    /// Present exactly for a head region.
    pub(crate) prev: Option<Prev>,
}

impl RegionHeader {
    pub(crate) fn encode_meta(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.put_u64(self.seq);
        out.put_u64(self.nonce);
        out.put_u32(self.position);
        out.put_fileid(&self.file_uuid);
        out.put_u8(self.role as u8);
        if let Some(p) = self.prev {
            out.put_u64(p.seq);
            out.put_u64(p.end);
            out.put_u8(u8::from(p.abandoned));
            out.put_u64(p.first_number);
        }
        out
    }

    /// Decode a region header's meta. The head fields must be present
    /// exactly for a head region, and nothing may follow them.
    pub(crate) fn decode_meta(meta: &[u8]) -> Result<RegionHeader, Malformed> {
        let mut g = Get::new(meta);
        let seq = g.u64("seq")?;
        let nonce = g.u64("nonce")?;
        let position = g.u32("position")?;
        let file_uuid = g.fileid("file_uuid")?;
        let role = Role::from_u8(g.u8("role")?)
            .ok_or_else(|| Malformed("a region role other than 0 and 1".into()))?;
        let prev = match role {
            Role::Head => Some(Prev {
                seq: g.u64("prev_seq")?,
                end: g.u64("prev_end")?,
                abandoned: g.bool("prev_abandoned")?,
                first_number: g.u64("first_number")?,
            }),
            Role::Cold => None,
        };
        g.finish("region header")?;
        Ok(RegionHeader {
            seq,
            nonce,
            position,
            file_uuid,
            role,
            prev,
        })
    }

    /// The header's block: the record, then zeros to [`HEADER_BLOCK`].
    pub(crate) fn encode_block(&self) -> Vec<u8> {
        let mut out = encode(Kind::Region as u8, 0, 0, &self.encode_meta(), &[]);
        assert!(out.len() as u64 <= HEADER_BLOCK);
        out.resize(HEADER_BLOCK as usize, 0);
        out
    }

    /// The seed of the region's records.
    pub(crate) fn seed(&self) -> u32 {
        seed_crc(self.seq, self.nonce)
    }
}

/// Why a region header that checks is refused rather than read as free.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unsupported(pub(crate) String);

/// The header of the region at `position`, or `None` when the region is
/// free (§R2.2): the header does not check, is not a `Region` record
/// numbered 0 with no body, names another file or position, or has a `seq`
/// of 0. A `seq` past [`MAX_SEQ`] is [`Unsupported`].
pub(crate) fn read_region_header<R: ReadAt + ?Sized>(
    r: &R,
    position: u32,
    region_bytes: u64,
    file_uuid: &FileId,
) -> std::io::Result<Result<Option<RegionHeader>, Unsupported>> {
    let start = region_start(position, region_bytes);
    let Some(f) = read_framed(r, start, start + HEADER_BLOCK)? else {
        return Ok(Ok(None));
    };
    if f.head.kind != Kind::Region as u8
        || f.head.number != 0
        || f.head.index_offset != 0
        || f.head.body_len != 0
        || f.head.uses_unknown_feature()
    {
        return Ok(Ok(None));
    }
    let Ok(h) = RegionHeader::decode_meta(&f.meta) else {
        return Ok(Ok(None));
    };
    if h.position != position || &h.file_uuid != file_uuid || h.seq == 0 {
        return Ok(Ok(None));
    }
    if h.seq > MAX_SEQ {
        return Ok(Err(Unsupported(format!(
            "region {position} has seq {}, past the {MAX_SEQ} this build reads",
            h.seq
        ))));
    }
    Ok(Ok(Some(h)))
}

/// The header vector (§R5 step 2): per position the file's length holds
/// whole, its header, or `None` for a free region.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Vector {
    pub(crate) slots: Vec<Option<RegionHeader>>,
}

impl Vector {
    /// Read the header of every region the file's length holds whole.
    pub(crate) fn read<R: ReadAt + ?Sized>(
        r: &R,
        region_bytes: u64,
        file_uuid: &FileId,
    ) -> std::io::Result<Result<Vector, Unsupported>> {
        let len = r.len_now()?;
        let whole = len.saturating_sub(FIRST_REGION) / region_bytes;
        let n = u32::try_from(whole).unwrap_or(u32::MAX);
        let mut slots = Vec::with_capacity(n.min(1 << 16) as usize);
        for p in 0..n {
            match read_region_header(r, p, region_bytes, file_uuid)? {
                Ok(h) => slots.push(h),
                Err(u) => return Ok(Err(u)),
            }
        }
        Ok(Ok(Vector { slots }))
    }

    /// The headers that check.
    pub(crate) fn headers(&self) -> impl Iterator<Item = &RegionHeader> {
        self.slots.iter().flatten()
    }

    /// The header holding `seq`, when exactly one does.
    pub(crate) fn by_seq(&self, seq: u64) -> Option<&RegionHeader> {
        let mut found = self.headers().filter(|h| h.seq == seq);
        let first = found.next()?;
        found.next().is_none().then_some(first)
    }

    /// The head region with the highest `seq`.
    pub(crate) fn newest_head(&self) -> Option<&RegionHeader> {
        self.headers()
            .filter(|h| h.role == Role::Head)
            .max_by_key(|h| h.seq)
    }
}

/// The error a [`Mapped`] read gives when the region it read no longer
/// holds the `seq` and `nonce` of the reader's view (§R8.3): the item is
/// gone, which a reader reports as `Evicted`.
#[derive(Debug)]
pub(crate) struct RegionGone;

impl std::fmt::Display for RegionGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the region holding the item was freed or reused")
    }
}

impl std::error::Error for RegionGone {}

/// Whether `e` is a [`RegionGone`].
pub(crate) fn is_gone(e: &std::io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<RegionGone>())
}

fn gone() -> std::io::Error {
    std::io::Error::other(RegionGone)
}

/// The regions of one header vector, by `seq`: where each is and its
/// `nonce`. Every log address a reader holds resolves through this.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Space {
    pub(crate) region_bytes: u64,
    pub(crate) file_uuid: FileId,
    /// `seq` to `(position, nonce)`. A `seq` that two headers hold is
    /// left out: neither region can be told to be the one named.
    by_seq: BTreeMap<u64, (u32, u64)>,
}

impl Space {
    pub(crate) fn new(region_bytes: u64, file_uuid: FileId, v: &Vector) -> Space {
        let mut by_seq = BTreeMap::new();
        let mut twice = Vec::new();
        for h in v.headers() {
            if by_seq.insert(h.seq, (h.position, h.nonce)).is_some() {
                twice.push(h.seq);
            }
        }
        for s in twice {
            by_seq.remove(&s);
        }
        Space {
            region_bytes,
            file_uuid,
            by_seq,
        }
    }

    /// The position and nonce of the region holding `seq`.
    pub(crate) fn region(&self, seq: u64) -> Option<(u32, u64)> {
        self.by_seq.get(&seq).copied()
    }

    /// The highest `seq` this space holds, 0 when none.
    pub(crate) fn high_seq(&self) -> u64 {
        self.by_seq.keys().next_back().copied().unwrap_or(0)
    }

    /// The log address of `(seq, file_offset)` as an index stores it
    /// (§R3). An offset outside the regions, or in a region that does not
    /// hold `seq`, is malformed: the index names an item in a region freed
    /// or reused since, or is damaged (§R5 step 5).
    pub(crate) fn to_addr(&self, seq: u64, file_offset: u64) -> Result<u64, Malformed> {
        let rel = file_offset
            .checked_sub(FIRST_REGION)
            .ok_or_else(|| Malformed(format!("offset {file_offset} is before the regions")))?;
        let position = rel / self.region_bytes;
        match self.region(seq) {
            Some((p, _)) if u64::from(p) == position => {
                Ok(addr(seq, rel % self.region_bytes))
            }
            _ => Err(Malformed(format!(
                "a reference names seq {seq} at offset {file_offset}, and no region at \
                 position {position} holds that seq"
            ))),
        }
    }

    /// [`to_addr`](Self::to_addr) for an offset where a log ends, which
    /// may be the end of its region (`prev_end`, §R2.2).
    pub(crate) fn end_to_addr(&self, seq: u64, file_offset: u64) -> Result<u64, Malformed> {
        let rel = file_offset
            .checked_sub(FIRST_REGION)
            .filter(|&r| r > 0)
            .ok_or_else(|| Malformed(format!("offset {file_offset} is before the regions")))?;
        let position = (rel - 1) / self.region_bytes;
        match self.region(seq) {
            Some((p, _)) if u64::from(p) == position => {
                Ok(addr(seq, rel - position * self.region_bytes))
            }
            _ => Err(Malformed(format!(
                "an end names seq {seq} at offset {file_offset}, and no region at position \
                 {position} holds that seq"
            ))),
        }
    }

    /// The `(seq, file_offset)` of a log address, or `None` when no region
    /// holds its `seq`.
    pub(crate) fn to_file(&self, a: u64) -> Option<(u64, u64)> {
        let (position, _) = self.region(seq_of(a))?;
        Some((
            seq_of(a),
            region_start(position, self.region_bytes) + within(a),
        ))
    }
}

/// A source read at log addresses through the regions of `space`.
///
/// A read must lie inside one region, after its header block. With
/// `check_headers`, each read is followed by a read of its region's header,
/// which must still hold the `seq` and `nonce` of `space`; otherwise the
/// read fails with [`RegionGone`] (§R8.3). A read of a `seq` the space does
/// not hold fails the same way with `check_headers`, and with
/// `UnexpectedEof` without it.
pub(crate) struct Mapped<'a, R: ReadAt + ?Sized> {
    pub(crate) inner: &'a R,
    pub(crate) space: &'a Arc<Space>,
    pub(crate) check_headers: bool,
}

impl<R: ReadAt + ?Sized> Mapped<'_, R> {
    /// The file offset of `len` bytes at the log address `a`, checked to
    /// lie in one region after its header block.
    fn locate(&self, a: u64, len: u64) -> std::io::Result<(u32, u64, u64)> {
        let eof = || std::io::Error::from(std::io::ErrorKind::UnexpectedEof);
        let Some((position, nonce)) = self.space.region(seq_of(a)) else {
            return Err(if self.check_headers { gone() } else { eof() });
        };
        let w = within(a);
        if w < HEADER_BLOCK
            || w.checked_add(len)
                .is_none_or(|e| e > self.space.region_bytes)
        {
            return Err(eof());
        }
        Ok((
            position,
            nonce,
            region_start(position, self.space.region_bytes) + w,
        ))
    }

    /// Read the header of region `position` again and compare it with the
    /// view's (§R8.3).
    fn check(&self, position: u32, seq: u64, nonce: u64) -> std::io::Result<()> {
        if !self.check_headers {
            return Ok(());
        }
        match read_region_header(
            self.inner,
            position,
            self.space.region_bytes,
            &self.space.file_uuid,
        )? {
            Ok(Some(h)) if h.seq == seq && h.nonce == nonce => Ok(()),
            _ => Err(gone()),
        }
    }
}

impl<R: ReadAt + ?Sized> ReadAt for Mapped<'_, R> {
    /// One past the highest region's addresses: reads are bounded by the
    /// region they fall in, not by this.
    fn len_now(&self) -> std::io::Result<u64> {
        Ok((self.space.high_seq() + 1) << 32)
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        let (position, nonce, at) = self.locate(offset, buf.len() as u64)?;
        self.inner.read_exact_at(buf, at)?;
        self.check(position, seq_of(offset), nonce)
    }

    fn read_vec_at(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        // Bounded by the region before allocating.
        self.locate(offset, len as u64)?;
        let mut buf = vec![0u8; len];
        self.read_exact_at(&mut buf, offset)?;
        Ok(buf)
    }

    fn block_size(&self) -> u64 {
        self.inner.block_size()
    }

    fn space(&self) -> Option<&Arc<Space>> {
        Some(self.space)
    }

    fn crc_seed(&self, offset: u64) -> Option<u32> {
        let seq = seq_of(offset);
        let (_, nonce) = self.space.region(seq)?;
        Some(seed_crc(seq, nonce))
    }
}

/// One entry of the `Regions` index section (§R3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RegionEntry {
    pub(crate) position: u32,
    pub(crate) seq: u64,
    pub(crate) role: Role,
    /// Where a head region's log ends when it is not the newest, the end
    /// of a cold region's last `Blobs` record, and 0 for the newest head.
    pub(crate) end: u64,
}

/// The `Regions` index section (§R3): every region in use as of its
/// `Index`, in `seq` order, and the highest `seq` issued.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct RegionsSection {
    pub(crate) regions: Vec<RegionEntry>,
    pub(crate) high_seq: u64,
}

impl RegionsSection {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut f = Vec::new();
        f.put_u32(super::codec::len32(self.regions.len()));
        for e in &self.regions {
            f.put_u32(e.position);
            f.put_u64(e.seq);
            f.put_u8(e.role as u8);
            f.put_u64(e.end);
        }
        f.put_u64(self.high_seq);
        f
    }

    /// Decode the section. Entries must be in strictly ascending `seq`,
    /// each at most `high_seq`.
    pub(crate) fn decode(g: &mut Get<'_>) -> Result<RegionsSection, Malformed> {
        let n = g.count("regions", 21)?;
        let mut regions = Vec::with_capacity(n);
        for _ in 0..n {
            let position = g.u32("position")?;
            let seq = g.u64("seq")?;
            let role = Role::from_u8(g.u8("role")?)
                .ok_or_else(|| Malformed("a region role other than 0 and 1".into()))?;
            let end = g.u64("end")?;
            if regions.last().is_some_and(|l: &RegionEntry| l.seq >= seq) {
                return Err(Malformed("Regions not in ascending seq".into()));
            }
            regions.push(RegionEntry {
                position,
                seq,
                role,
                end,
            });
        }
        let high_seq = g.u64("high_seq")?;
        if regions.last().is_some_and(|l| l.seq > high_seq) {
            return Err(Malformed("Regions lists a seq past high_seq".into()));
        }
        Ok(RegionsSection { regions, high_seq })
    }
}

pub(crate) mod open;
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod testing;

#[cfg(test)]
mod tests;
