//! Record framing (FORMAT-v6.md §2.2): the 40-byte head, the meta and its
//! CRC, the body, and the 16-byte tail; and the per-kind metas that are not
//! commits or indexes (§2.3, §4.4).

use super::codec::{put_opt, FileId, Get, Malformed, Put};
use super::io::ReadAt;

/// The first 8 bytes of every v6 file (§2).
pub(crate) const MAGIC: [u8; 8] = [0x89, b'D', b'N', b'D', b'\r', b'\n', 0x1a, b'\n'];
/// `sync`, the bytes "DNDR" read as a little-endian `u32`.
pub(crate) const SYNC: u32 = 0x5244_4e44;
/// `end_sync`, the bytes "RDND".
pub(crate) const END_SYNC: u32 = 0x444e_4452;
pub(crate) const HEAD_LEN: u64 = 40;
pub(crate) const TAIL_LEN: u64 = 16;
/// The header record's offset: right after the magic.
pub(crate) const HEADER_OFFSET: u64 = MAGIC.len() as u64;
/// The format version this build reads and writes.
pub(crate) const FORMAT_VERSION: u16 = 6;

/// The largest meta this build reads. A meta is the catalog fields of one
/// record; an index of a large catalog is the biggest, and 1 GiB is far past
/// any archive the gates measure. Larger lengths are treated as damage, so
/// a flipped bit in `meta_len` cannot ask for a huge allocation.
pub(crate) const MAX_META: u32 = 1 << 30;

/// Record kinds (§2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Kind {
    Header = 1,
    Commit = 2,
    Index = 3,
    Closed = 4,
    Superseded = 5,
    /// A region header (FORMAT-v6-regions §R2.2): only at a region's start,
    /// never part of the log.
    Region = 6,
    /// Segment blobs a cleaning moved into a cold region (§R2.6).
    Blobs = 7,
}

impl Kind {
    pub(crate) fn from_u8(v: u8) -> Option<Kind> {
        Some(match v {
            1 => Kind::Header,
            2 => Kind::Commit,
            3 => Kind::Index,
            4 => Kind::Closed,
            5 => Kind::Superseded,
            6 => Kind::Region,
            7 => Kind::Blobs,
            _ => return None,
        })
    }
}

/// The high bit of a kind, operation code or index section code: set means
/// a reader that does not implement it must refuse the archive (§2.3).
pub(crate) const MUST_UNDERSTAND: u8 = 0x80;

/// The fixed-size head of a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Head {
    pub(crate) kind: u8,
    pub(crate) flags: u8,
    pub(crate) reserved16: u16,
    pub(crate) number: u64,
    pub(crate) index_offset: u64,
    pub(crate) meta_len: u32,
    pub(crate) reserved32: u32,
    pub(crate) body_len: u64,
}

/// Where each part of a record sits, from the record's first byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Layout {
    pub(crate) meta_crc_at: u64,
    pub(crate) body_start: u64,
    pub(crate) tail_at: u64,
    pub(crate) record_len: u64,
}

pub(crate) fn align8(n: u64) -> u64 {
    n.div_ceil(8) * 8
}

impl Layout {
    /// The layout for these lengths, or `None` when it overflows `u64`.
    pub(crate) fn of(meta_len: u32, body_len: u64) -> Option<Layout> {
        let meta_crc_at = HEAD_LEN + u64::from(meta_len);
        let body_start = align8(meta_crc_at + 4);
        let tail_at = body_start
            .checked_add(body_len)?
            .checked_next_multiple_of(8)?;
        let record_len = tail_at.checked_add(TAIL_LEN)?;
        Some(Layout {
            meta_crc_at,
            body_start,
            tail_at,
            record_len,
        })
    }
}

impl Head {
    fn encode(&self) -> [u8; HEAD_LEN as usize] {
        let mut out = Vec::with_capacity(HEAD_LEN as usize);
        out.put_u32(SYNC);
        out.put_u8(self.kind);
        out.put_u8(self.flags);
        out.put_u16(self.reserved16);
        out.put_u64(self.number);
        out.put_u64(self.index_offset);
        out.put_u32(self.meta_len);
        out.put_u32(self.reserved32);
        out.put_u64(self.body_len);
        out.try_into().expect("40 bytes")
    }

    /// The head in `bytes`, or `None` when `sync` does not match.
    pub(crate) fn decode(bytes: &[u8; HEAD_LEN as usize]) -> Option<Head> {
        let mut g = Get::new(bytes);
        fn field<T>(r: Result<T, Malformed>) -> T {
            r.expect("40 bytes hold the head")
        }
        if field(g.u32("sync")) != SYNC {
            return None;
        }
        Some(Head {
            kind: field(g.u8("kind")),
            flags: field(g.u8("flags")),
            reserved16: field(g.u16("reserved")),
            number: field(g.u64("number")),
            index_offset: field(g.u64("index_offset")),
            meta_len: field(g.u32("meta_len")),
            reserved32: field(g.u32("reserved")),
            body_len: field(g.u64("body_len")),
        })
    }

    /// A non-zero flag or reserved field: a feature this build does not
    /// implement, refused rather than read (§2.2).
    pub(crate) fn uses_unknown_feature(&self) -> bool {
        self.flags != 0 || self.reserved16 != 0 || self.reserved32 != 0
    }
}

/// Encode a whole record. `body` is the concatenated blob bytes the meta's
/// blob table names.
pub(crate) fn encode(
    kind: u8,
    number: u64,
    index_offset: u64,
    meta: &[u8],
    body: &[u8],
) -> Vec<u8> {
    encode_seeded(None, kind, number, index_offset, meta, body)
}

/// [`encode`], with `meta_crc` seeded by `seed` when given: the CRC32C of
/// the region's `seq` and `nonce` (FORMAT-v6-regions §R2.3), so the CRC
/// is that of the 16 seed bytes, the head and the meta.
pub(crate) fn encode_seeded(
    seed: Option<u32>,
    kind: u8,
    number: u64,
    index_offset: u64,
    meta: &[u8],
    body: &[u8],
) -> Vec<u8> {
    let meta_len = u32::try_from(meta.len()).expect("a meta fits in u32");
    assert!(
        meta_len <= MAX_META,
        "a meta of {meta_len} bytes exceeds MAX_META"
    );
    let body_len = body.len() as u64;
    let layout = Layout::of(meta_len, body_len).expect("record length fits in u64");
    let head = Head {
        kind,
        flags: 0,
        reserved16: 0,
        number,
        index_offset,
        meta_len,
        reserved32: 0,
        body_len,
    };
    let mut out = Vec::with_capacity(layout.record_len as usize);
    out.extend_from_slice(&head.encode());
    out.extend_from_slice(meta);
    let meta_crc = match seed {
        Some(seed) => crc32c::crc32c_append(seed, &out),
        None => crc32c::crc32c(&out),
    };
    out.put_u32(meta_crc);
    out.resize(layout.body_start as usize, 0);
    out.extend_from_slice(body);
    out.resize(layout.tail_at as usize, 0);
    out.put_u64(layout.record_len);
    out.put_u32(meta_crc);
    out.put_u32(END_SYNC);
    debug_assert_eq!(out.len() as u64, layout.record_len);
    out
}

/// A record whose framing and meta CRC check, with its meta read. The body
/// is not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Framed {
    pub(crate) offset: u64,
    pub(crate) head: Head,
    pub(crate) layout: Layout,
    pub(crate) meta: Vec<u8>,
    /// The `meta_crc` the framing checked.
    pub(crate) meta_crc: u32,
    /// The region address space the record was read through
    /// ([`ReadAt::space`]); `None` in a linear file. An `Index` read
    /// through one holds `(seq, offset)` references (FORMAT-v6-regions §R3).
    pub(crate) space: Option<std::sync::Arc<super::region::Space>>,
}

impl Framed {
    /// The file offset of the record's body.
    pub(crate) fn body_start(&self) -> u64 {
        self.offset + self.layout.body_start
    }
    /// The file offset just past the record.
    pub(crate) fn end(&self) -> u64 {
        self.offset + self.layout.record_len
    }
    /// The first 12 bytes of the record's tail as the framing read them:
    /// `record_len` and `meta_crc`.
    pub(crate) fn tail(&self) -> [u8; 12] {
        let mut t = [0u8; 12];
        t[..8].copy_from_slice(&self.layout.record_len.to_le_bytes());
        t[8..].copy_from_slice(&self.meta_crc.to_le_bytes());
        t
    }
}

/// A record whose framing checks, before its meta is read: `sync`,
/// `end_sync`, `record_len`, the two stored copies of `meta_crc` agree, and
/// it lies inside the file. [`Frame::verify`] reads the meta and checks it
/// against `meta_crc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) offset: u64,
    pub(crate) head: Head,
    pub(crate) layout: Layout,
    head_crc: u32,
    stored_crc: u32,
}

/// Check the framing of the record at `offset` in the first `len` bytes,
/// reading its head, its tail and the stored `meta_crc`, but not its meta.
/// `Ok(None)` is an invalid record: torn, overwritten, punched or not a
/// record at all. `Err` is a read failure.
pub(crate) fn read_frame<R: ReadAt + ?Sized>(
    r: &R,
    offset: u64,
    len: u64,
) -> std::io::Result<Option<Frame>> {
    if !offset.is_multiple_of(8)
        || offset
            .checked_add(HEAD_LEN + 4 + TAIL_LEN)
            .is_none_or(|e| e > len)
    {
        return Ok(None);
    }
    let mut head_bytes = [0u8; HEAD_LEN as usize];
    r.read_exact_at(&mut head_bytes, offset)?;
    let Some(head) = Head::decode(&head_bytes) else {
        return Ok(None);
    };
    if head.meta_len > MAX_META {
        return Ok(None);
    }
    let Some(layout) = Layout::of(head.meta_len, head.body_len) else {
        return Ok(None);
    };
    if offset
        .checked_add(layout.record_len)
        .is_none_or(|e| e > len)
    {
        return Ok(None);
    }
    let mut tail = [0u8; TAIL_LEN as usize];
    r.read_exact_at(&mut tail, offset + layout.tail_at)?;
    let mut g = Get::new(&tail);
    let tail_len = g.u64("record_len").expect("16 bytes");
    let tail_crc = g.u32("meta_crc").expect("16 bytes");
    let end_sync = g.u32("end_sync").expect("16 bytes");
    if end_sync != END_SYNC || tail_len != layout.record_len {
        return Ok(None);
    }
    // The two copies of `meta_crc` must agree before the meta is read and
    // checksummed: a cheap test that rejects most bytes that only look like
    // a record.
    let mut stored = [0u8; 4];
    r.read_exact_at(&mut stored, offset + layout.meta_crc_at)?;
    if u32::from_le_bytes(stored) != tail_crc {
        return Ok(None);
    }
    Ok(Some(Frame {
        offset,
        head,
        layout,
        head_crc: match r.crc_seed(offset) {
            Some(seed) => crc32c::crc32c_append(seed, &head_bytes),
            None => crc32c::crc32c(&head_bytes),
        },
        stored_crc: tail_crc,
    }))
}

impl Frame {
    /// The bytes [`Frame::verify`] checksums: the head and the meta.
    pub(crate) fn verified_len(&self) -> u64 {
        HEAD_LEN + u64::from(self.head.meta_len)
    }

    /// Read the meta and check `meta_crc` over the head and the meta.
    /// `Ok(None)` when it does not match.
    pub(crate) fn verify<R: ReadAt + ?Sized>(&self, r: &R) -> std::io::Result<Option<Framed>> {
        let mut meta = vec![0u8; self.head.meta_len as usize];
        r.read_exact_at(&mut meta, self.offset + HEAD_LEN)?;
        if crc32c::crc32c_append(self.head_crc, &meta) != self.stored_crc {
            return Ok(None);
        }
        Ok(Some(Framed {
            offset: self.offset,
            head: self.head,
            layout: self.layout,
            meta,
            meta_crc: self.stored_crc,
            space: r.space().cloned(),
        }))
    }
}

/// Read the record at `offset` and check its framing and its meta CRC
/// (§2.2): [`read_frame`] then [`Frame::verify`].
///
/// The rest of §2.2's validity, that every blob lies inside the body, is
/// checked when the meta is decoded ([`super::log::decode`]).
pub(crate) fn read_framed<R: ReadAt + ?Sized>(
    r: &R,
    offset: u64,
    len: u64,
) -> std::io::Result<Option<Framed>> {
    match read_frame(r, offset, len)? {
        Some(f) => f.verify(r),
        None => Ok(None),
    }
}

/// The `Header` record's meta (§2.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeaderMeta {
    pub(crate) format_version: u16,
    pub(crate) file_uuid: FileId,
    pub(crate) rebased_from: Option<FileId>,
    pub(crate) lineage_uuid: FileId,
    /// 0 at create and conversion; a rebase writes the replaced file's
    /// plus one (§2.3, §10.6). A reader follows only a larger one (§12.1).
    pub(crate) generation: u64,
    pub(crate) created_wall_ns: i64,
    pub(crate) created_by: String,
    /// `region_bytes` (FORMAT-v6-regions §R2.1): present exactly when bit
    /// 0 of the meta's `reserved` field is set, and the file is divided
    /// into regions of this size. `None` in a linear file.
    pub(crate) region_bytes: Option<u64>,
}

/// Bit 0 of the header meta's `reserved` field (file bytes 50 and 51,
/// §14.6): "regions" (FORMAT-v6-regions §R2.1, §R11).
pub(crate) const FEATURE_REGIONS: u16 = 1;

impl HeaderMeta {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.put_u16(self.format_version);
        out.put_u16(if self.region_bytes.is_some() {
            FEATURE_REGIONS
        } else {
            0
        });
        out.put_fileid(&self.file_uuid);
        put_opt(&mut out, self.rebased_from.as_ref(), |o, v| o.put_fileid(v));
        out.put_fileid(&self.lineage_uuid);
        out.put_u64(self.generation);
        out.put_i64(self.created_wall_ns);
        out.put_str(&self.created_by);
        if let Some(n) = self.region_bytes {
            out.put_u64(n);
        }
        out
    }

    /// Decode a header meta. Fields after `created_by` are a later 6.x
    /// addition (§14.6) and are skipped; the `bool` reports whether there
    /// were any, so a writer can refuse the file (§2.3).
    pub(crate) fn decode(meta: &[u8]) -> Result<(HeaderMeta, bool), Malformed> {
        let mut g = Get::new(meta);
        let format_version = g.u16("format_version")?;
        let reserved = g.u16("header reserved")?;
        if reserved & !FEATURE_REGIONS != 0 {
            return Err(Malformed("header reserved field has an unknown bit".into()));
        }
        let file_uuid = g.fileid("file_uuid")?;
        let rebased_from = g.opt("rebased_from", |g| g.fileid("rebased_from"))?;
        let lineage_uuid = g.fileid("lineage_uuid")?;
        let generation = g.u64("generation")?;
        let created_wall_ns = g.i64("created_wall_ns")?;
        let created_by = g.string("created_by")?;
        let region_bytes = if reserved & FEATURE_REGIONS != 0 {
            Some(g.u64("region_bytes")?)
        } else {
            None
        };
        Ok((
            HeaderMeta {
                format_version,
                file_uuid,
                rebased_from,
                lineage_uuid,
                generation,
                created_wall_ns,
                created_by,
                region_bytes,
            },
            g.remaining() != 0,
        ))
    }
}

/// `Closed` meta (§4.4): `finished` is true when every source was complete.
pub(crate) fn encode_closed(finished: bool) -> Vec<u8> {
    let mut out = Vec::new();
    out.put_bool(finished);
    out
}

/// `Superseded` meta (§10.6): the `file_uuid` of the file renamed over this
/// one.
pub(crate) fn encode_superseded(new_file_uuid: &FileId) -> Vec<u8> {
    let mut out = Vec::new();
    out.put_fileid(new_file_uuid);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    // A `body_len` whose end rounds up past `u64::MAX` is a layout that does
    // not fit, as a head read from damaged bytes can claim.
    #[test]
    fn a_layout_whose_end_rounds_past_u64_max_is_none() {
        let body_start = Layout::of(0, 0).unwrap().body_start;
        assert_eq!(Layout::of(0, u64::MAX - body_start), None);
        assert_eq!(Layout::of(u32::MAX, u64::MAX - 7), None);
        assert!(Layout::of(0, u64::MAX - body_start - 7 - TAIL_LEN).is_some());
    }

    fn framed(bytes: &[u8]) -> Option<Framed> {
        read_framed(bytes, 0, bytes.len() as u64).unwrap()
    }

    proptest! {
        // Any kind, number, index offset, meta and body survive encode then
        // read, and the record's length is what the layout says.
        #[test]
        fn a_record_round_trips_through_its_framing(
            kind in any::<u8>(),
            number in any::<u64>(),
            index_offset in any::<u64>(),
            meta in proptest::collection::vec(any::<u8>(), 0..300),
            body in proptest::collection::vec(any::<u8>(), 0..300),
        ) {
            let bytes = encode(kind, number, index_offset, &meta, &body);
            prop_assert_eq!(bytes.len() % 8, 0);
            let f = framed(&bytes).expect("a fresh record is valid");
            prop_assert_eq!(f.head.kind, kind);
            prop_assert_eq!(f.head.number, number);
            prop_assert_eq!(f.head.index_offset, index_offset);
            prop_assert_eq!(f.head.body_len, body.len() as u64);
            prop_assert_eq!(&f.meta, &meta);
            prop_assert_eq!(f.layout.record_len, bytes.len() as u64);
            let start = f.layout.body_start as usize;
            prop_assert_eq!(&bytes[start..start + body.len()], &body[..]);
        }

        // A record cut short anywhere is invalid, never misread.
        #[test]
        fn a_truncated_record_is_invalid(
            meta in proptest::collection::vec(any::<u8>(), 0..100),
            body in proptest::collection::vec(any::<u8>(), 0..100),
            cut in any::<prop::sample::Index>(),
        ) {
            let bytes = encode(2, 1, 0, &meta, &body);
            let cut = cut.index(bytes.len());
            prop_assert!(framed(&bytes[..cut]).is_none());
        }
    }

    #[test]
    fn the_format_version_is_at_file_bytes_48_and_49() {
        let header = HeaderMeta {
            format_version: FORMAT_VERSION,
            file_uuid: [1; 16],
            rebased_from: None,
            lineage_uuid: [2; 16],
            generation: 0,
            created_wall_ns: 0,
            created_by: "dendro test".into(),
            region_bytes: None,
        };
        let mut file = MAGIC.to_vec();
        file.extend(encode(Kind::Header as u8, 0, 0, &header.encode(), &[]));
        assert_eq!(u16::from_le_bytes([file[48], file[49]]), 6);
    }

    proptest! {
        // Every header field, `generation` included, survives encode then
        // decode, with no trailing fields reported.
        #[test]
        fn a_header_round_trips_with_its_generation(
            file_uuid in any::<[u8; 16]>(),
            rebased_from in proptest::option::of(any::<[u8; 16]>()),
            lineage_uuid in any::<[u8; 16]>(),
            generation in any::<u64>(),
            created_wall_ns in any::<i64>(),
            created_by in ".{0,40}",
            region_bytes in proptest::option::of(any::<u64>()),
        ) {
            let header = HeaderMeta {
                format_version: FORMAT_VERSION,
                file_uuid,
                rebased_from,
                lineage_uuid,
                generation,
                created_wall_ns,
                created_by,
                region_bytes,
            };
            let (back, trailing) = HeaderMeta::decode(&header.encode()).unwrap();
            prop_assert_eq!(back, header);
            prop_assert!(!trailing);
        }
    }

    /// `generation` is a little-endian u64 straight after `lineage_uuid`
    /// (§2.3), in the base layout and not a trailing 6.x field.
    #[test]
    fn the_generation_follows_the_lineage_uuid() {
        let header = HeaderMeta {
            format_version: FORMAT_VERSION,
            file_uuid: [1; 16],
            rebased_from: None,
            lineage_uuid: [2; 16],
            generation: 0x0102_0304_0506_0708,
            created_wall_ns: 0,
            created_by: String::new(),
            region_bytes: None,
        };
        let meta = header.encode();
        // u16 format_version, u16 reserved, fileid file_uuid, opt<fileid>
        // rebased_from (absent: one byte), fileid lineage_uuid.
        let at = 2 + 2 + 16 + 1 + 16;
        assert_eq!(meta[at - 16..at], [2; 16]);
        assert_eq!(
            u64::from_le_bytes(meta[at..at + 8].try_into().unwrap()),
            0x0102_0304_0506_0708
        );
    }
}
