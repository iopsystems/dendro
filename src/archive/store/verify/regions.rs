//! [`Archive::verify`] on a region file (FORMAT-v6-regions §R9).

use std::sync::Arc;

use super::super::super::types::*;

use super::super::super::v6::codec::Ref;
use super::super::super::v6::io::ReadAt;
use super::super::super::v6::log::{self, Counts, Decoded};
use super::super::super::v6::record::{read_framed, Kind};
use super::super::super::v6::region::{
    self, addr, open::Regions, seq_of, within, Mapped, RegionHeader, RegionsSection, Role, Space,
    Vector, HEADER_BLOCK,
};
use super::super::{Archive, Io, State, View};
use super::{catalog_problems, live_blobs, read_problems, report};
use crate::error::{Error, Result};

/// §R9's `verify`: §12.5's checks on the base region's log as far as the
/// view reaches, every blob a read can return with §R8.3's header check,
/// the `Regions` section against the header vector, and every header and
/// tombstone ([`headers`]). At `Depth::Full`, also every other head
/// region's log to its end, every cold region's `Blobs` records, the
/// `prev_seq` chain, and that each part an `Index` of the base's log names
/// is the one blob of a `Blobs` record of a cold region. Bytes after a
/// region's end are an earlier use's and are not checked.
pub(super) fn verify_view(
    db: &Archive,
    io: &Io,
    view: &View,
    state: &State,
    depth: Depth,
) -> Result<Report> {
    let what = &db.what;
    let r = view.regions.as_ref().expect("a region view");
    let mut problems = Vec::new();
    let mut counts = Counts::default();
    // Quick: the log from the base's newest `Index` to the view's end
    // checks and builds the catalog the handle holds.
    let cap = region::open::Cap {
        at: view.end,
        region: r.base,
    };
    let opened = match region::open::open_capped(
        io,
        what,
        &view.header,
        &mut counts,
        Some(&cap),
        &Default::default(),
    ) {
        Ok(o) => Some(o),
        Err(e @ (Error::Corrupt { .. } | Error::UnsupportedFeature { .. })) => {
            problems.push(Problem::Corrupt(e.to_string()));
            None
        }
        Err(e) => return Err(e),
    };
    let catalog = &view.catalog;
    if let Some(o) = &opened {
        let space = &o.regions.as_ref().expect("a region open").space;
        problems.extend(o.lost_markers.iter().map(|&a| Problem::LostSyncMarker {
            offset: space.to_file(a).map_or(a, |(_, off)| off),
        }));
        if &o.catalog != catalog {
            problems.push(Problem::Corrupt(
                "the catalog built from the file differs from the handle's view".into(),
            ));
        }
    }
    // Every reference lies in a region the view holds, after its header,
    // and in the base region before the view's end.
    for (what, rf) in live_blobs(catalog) {
        if let Some(p) = outside(r, view.end, rf) {
            problems.push(Problem::Corrupt(format!("{what}: {p}")));
        }
    }
    catalog_problems(catalog, &mut problems);
    // Both depths: every blob a read can return matches its CRC, read with
    // its region's header checked after it.
    read_problems(
        db,
        &state.bytes(),
        state.last_record(),
        catalog,
        &mut problems,
    )?;
    let raw = io;
    let file_len = raw
        .len_now()
        .map_err(|e| super::super::read_failed(what, e))?;
    let vector = region::open::read_vector(raw, what, &view.header)?;
    let space = Arc::new(Space::new(
        r.space.region_bytes,
        view.header.file_uuid,
        &vector,
    ));
    let m = Mapped {
        inner: raw,
        space: &space,
        check_headers: false,
    };
    let section = opened
        .as_ref()
        .and_then(|o| regions_section(&m, o.newest_index, o.end, &vector, &r.base, &mut problems));
    headers(
        raw,
        r.space.region_bytes,
        &view.header.file_uuid,
        &vector,
        &mut problems,
    )?;
    if depth == Depth::Full {
        let parts: Vec<Ref> = opened
            .iter()
            .flat_map(|o| o.regions.as_ref().expect("a region open").parts.refs())
            .collect();
        full(
            &m,
            what,
            &view.header.file_uuid,
            r,
            &vector,
            file_len,
            &parts,
            section.as_ref(),
            &mut counts,
            &mut problems,
        )?;
    }
    Ok(report(catalog, problems))
}

/// Why `rf` does not lie where a reference of the view may, or `None`.
fn outside(r: &Regions, end: u64, rf: Ref) -> Option<String> {
    let seq = seq_of(rf.offset);
    let w = within(rf.offset);
    let stop = w.saturating_add(u64::from(rf.len));
    if r.space.region(seq).is_none() {
        return Some(format!(
            "names region seq {seq}, which the view does not hold"
        ));
    }
    if w < HEADER_BLOCK || stop > r.space.region_bytes {
        return Some(format!(
            "at {w} bytes into region seq {seq} lies outside the region's records"
        ));
    }
    // A cold region is not part of the log: a `MoveBlobs` can name one
    // opened after the base (§R7.8).
    if r.space.role(seq) == Some(Role::Cold) {
        return None;
    }
    if seq > r.base.seq || (seq == r.base.seq && addr(seq, stop) > end) {
        return Some(format!(
            "at {w} bytes into region seq {seq} runs past the end of the log"
        ));
    }
    None
}

/// Check the `Regions` section of the base's newest `Index` against the
/// header vector (§R3, §R9): each region it lists whose `seq` a header
/// still holds is at that position with that role, and it lists the base
/// as the newest head region, with `end` 0. A listed region whose header
/// holds another `seq` was freed since, which is not a problem. Returns
/// the section, when it reads.
fn regions_section<R: ReadAt + ?Sized>(
    m: &Mapped<'_, R>,
    index_at: u64,
    end: u64,
    vector: &Vector,
    base: &RegionHeader,
    problems: &mut Vec<Problem>,
) -> Option<RegionsSection> {
    let section = match read_framed(m, index_at, end) {
        Ok(Some(f)) => match log::decode(&f) {
            Ok((Decoded::Index(i), _)) => i.regions,
            _ => None,
        },
        _ => None,
    };
    let Some(section) = section else {
        problems.push(Problem::Corrupt(
            "the newest Index's Regions section does not read".into(),
        ));
        return None;
    };
    let RegionsSection { regions, high_seq } = &section;
    let high_seq = *high_seq;
    for e in regions {
        if let Some(h) = vector.by_seq(e.seq) {
            if h.position != e.position || h.role != e.role {
                problems.push(Problem::Corrupt(format!(
                    "the Regions section lists seq {} at position {} as {:?}; its header is \
                     at position {} as {:?}",
                    e.seq, e.position, e.role, h.position, h.role
                )));
            }
        }
    }
    match regions.iter().find(|e| e.seq == base.seq) {
        Some(e) if e.role == Role::Head && e.end == 0 => {}
        _ => problems.push(Problem::Corrupt(format!(
            "the Regions section does not list the base, seq {}, as the newest head region",
            base.seq
        ))),
    }
    if high_seq < base.seq {
        problems.push(Problem::Corrupt(format!(
            "the Regions section's high_seq {high_seq} is below the base's seq {}",
            base.seq
        )));
    }
    Some(section)
}

/// §R9's checks of every header and tombstone, at every depth: each
/// `Region` record that checks names its own position and this file, has a
/// `role` of at most 2, and a `head_seq` equal to its own `seq` for a head
/// header and below it for a cold header or a tombstone; and no `seq` is
/// held by two headers or tombstones with one nonce.
fn headers<R: ReadAt + ?Sized>(
    raw: &R,
    region_bytes: u64,
    file_uuid: &[u8; 16],
    vector: &Vector,
    problems: &mut Vec<Problem>,
) -> Result<()> {
    for p in 0..vector.slots.len() as u32 {
        let start = region::region_start(p, region_bytes);
        let Ok(Some(f)) = read_framed(raw, start, start + HEADER_BLOCK) else {
            continue;
        };
        if f.head.kind != Kind::Region as u8 {
            continue;
        }
        let h = match RegionHeader::decode_meta(&f.meta) {
            Ok(h) => h,
            Err(region::MetaError::Role(code, ..)) => {
                problems.push(Problem::Corrupt(format!(
                    "the region header at position {p} has role {code}"
                )));
                continue;
            }
            Err(region::MetaError::Malformed(m)) => {
                problems.push(Problem::Corrupt(format!(
                    "the region header at position {p} does not decode: {}",
                    m.0
                )));
                continue;
            }
        };
        if h.position != p || &h.file_uuid != file_uuid {
            problems.push(Problem::Corrupt(format!(
                "the region header at position {p} names position {} of another or the same \
                 file",
                h.position
            )));
            continue;
        }
        let ok = match h.role {
            Role::Head => h.head_seq == h.seq,
            Role::Cold | Role::Tombstone => h.head_seq < h.seq,
        };
        if !ok {
            problems.push(Problem::Corrupt(format!(
                "the {:?} header at position {p}, seq {}, has head_seq {}",
                h.role, h.seq, h.head_seq
            )));
        }
    }
    let mut seen = std::collections::BTreeMap::new();
    for h in vector.headers() {
        if let Some(q) = seen.insert((h.seq, h.nonce), h.position) {
            problems.push(Problem::Corrupt(format!(
                "the headers at positions {q} and {} hold seq {} with one nonce",
                h.position, h.seq
            )));
        }
    }
    Ok(())
}

/// `Depth::Full`'s checks of every region (§R9), and of `parts`, each
/// distinct part `ref` (address, length and CRC) an `Index` of the
/// base's log names: each must be the one blob of a `Blobs` record that a
/// cold region's walk ([`cold`]) reached. `section` is the base's newest
/// `Index`'s `Regions` section, which gives each cold region it lists its
/// end.
#[allow(clippy::too_many_arguments)]
fn full<R: ReadAt + ?Sized>(
    m: &Mapped<'_, R>,
    what: &str,
    file_uuid: &[u8; 16],
    r: &Regions,
    vector: &Vector,
    file_len: u64,
    parts: &[Ref],
    section: Option<&RegionsSection>,
    counts: &mut Counts,
    problems: &mut Vec<Problem>,
) -> Result<()> {
    let mut singles = std::collections::BTreeSet::new();
    let region_bytes = r.space.region_bytes;
    // The `prev_seq` chain from the newest head region: each names an
    // earlier head region, or one freed since.
    let mut at = vector.newest_head().copied();
    while let Some(h) = at {
        let prev = h.prev.expect("a head region");
        if prev.seq == 0 {
            break;
        }
        if prev.seq >= h.seq {
            problems.push(Problem::Corrupt(format!(
                "head region seq {} names seq {} as its base",
                h.seq, prev.seq
            )));
            break;
        }
        at = match vector.by_seq(prev.seq) {
            Some(b) if b.role == Role::Head => Some(*b),
            Some(_) => {
                problems.push(Problem::Corrupt(format!(
                    "head region seq {} names cold region seq {} as its base",
                    h.seq, prev.seq
                )));
                None
            }
            None => None,
        };
    }
    for h in vector.headers() {
        let index_at = addr(h.seq, HEADER_BLOCK);
        match h.role {
            Role::Head => {
                // The base's log, to the view's end, was read above. A
                // change in progress has no log yet.
                if h.seq == r.base.seq || r.in_progress.is_some_and(|i| i.seq == h.seq) {
                    continue;
                }
                let Some(end) = log_end(vector, &r.space, h) else {
                    // A head region later than the base whose `Index`
                    // checks, or one no later header names: not this
                    // view's to check.
                    continue;
                };
                match log::region_records(m, what, *file_uuid, index_at, end, file_len, counts) {
                    Ok((stop, lost)) => {
                        problems.extend(lost.into_iter().map(|a| Problem::LostSyncMarker {
                            offset: r.space.to_file(a).map_or(a, |(_, off)| off),
                        }));
                        if stop != end {
                            problems.push(Problem::Corrupt(format!(
                                "the log of head region seq {} ends {} bytes into it, not at \
                                 the prev_end its successor names, {} bytes in",
                                h.seq,
                                within(stop),
                                within(end)
                            )));
                        }
                    }
                    Err(e @ (Error::Corrupt { .. } | Error::UnsupportedFeature { .. })) => {
                        problems.push(Problem::Corrupt(e.to_string()))
                    }
                    Err(e) => return Err(e),
                }
            }
            Role::Cold => {
                let listed = section.and_then(|s| {
                    s.regions.iter().find(|e| {
                        e.seq == h.seq && e.position == h.position && e.role == Role::Cold
                    })
                });
                let end = match listed {
                    Some(e) => {
                        let start = region::region_start(h.position, region_bytes);
                        let within = e
                            .end
                            .checked_sub(start)
                            .filter(|w| (HEADER_BLOCK..=region_bytes).contains(w));
                        match within {
                            Some(w) => ColdEnd::Listed(addr(h.seq, w)),
                            None => {
                                problems.push(Problem::Corrupt(format!(
                                    "the Regions section gives cold region seq {} the end {}, \
                                     outside the region",
                                    h.seq, e.end
                                )));
                                ColdEnd::Unlisted
                            }
                        }
                    }
                    None => ColdEnd::Unlisted,
                };
                cold(m, h, region_bytes, end, &mut singles, problems)
            }
            Role::Tombstone => {}
        }
    }
    for p in parts {
        if !singles.contains(&(p.offset, p.len, p.crc)) {
            problems.push(Problem::Corrupt(format!(
                "the Index part at {} bytes into region seq {} is not the one blob of a Blobs \
                 record of a cold region that checks under its region's seed",
                within(p.offset),
                seq_of(p.offset)
            )));
        }
    }
    Ok(())
}

/// Where the log of the head region `h` ends: the `prev_end` of the
/// newest head region that names it as its base.
fn log_end(vector: &Vector, space: &Space, h: &RegionHeader) -> Option<u64> {
    let successor = vector
        .headers()
        .filter(|s| s.role == Role::Head && s.prev.is_some_and(|p| p.seq == h.seq))
        .max_by_key(|s| s.seq)?;
    space
        .end_to_addr(h.seq, successor.prev.expect("a head region").end)
        .ok()
}

/// Where a cold region's `Blobs` records end, for [`cold`].
#[derive(Clone, Copy)]
enum ColdEnd {
    /// The log address the base's newest `Index`'s `Regions` section
    /// gives (§R3): every record before it must check, and bytes after it
    /// are not checked (§R9). A part written after that `Index` lies past
    /// it, and nothing this build writes names one: no `Index` that
    /// checks names it, and no commit names a blob in a cold region. Were
    /// a commit after the `Index` to name a blob there, [`read_problems`]
    /// would check it, as it checks every blob the catalog names.
    Listed(u64),
    /// A cold region the section does not list, opened after that
    /// `Index`: the first record or blob that does not check is its end,
    /// and is not a problem by itself (§R9): a blob there that a commit
    /// after that `Index` names is checked by [`read_problems`], as every
    /// blob a read can return is.
    Unlisted,
}

/// A cold region's `Blobs` records (§R2.6): from its header block to its
/// `end`, each checks under the region, is numbered 0, and every blob in
/// it matches its CRC. The log address, length and CRC of the blob of
/// each record with `count` 1 that checks go into `singles`: the records
/// a part may be.
fn cold<R: ReadAt + ?Sized>(
    m: &Mapped<'_, R>,
    h: &RegionHeader,
    region_bytes: u64,
    end: ColdEnd,
    singles: &mut std::collections::BTreeSet<(u64, u32, u32)>,
    problems: &mut Vec<Problem>,
) {
    let listed = matches!(end, ColdEnd::Listed(_));
    let limit = match end {
        ColdEnd::Listed(e) => e,
        ColdEnd::Unlisted => addr(h.seq, region_bytes),
    };
    let mut at = addr(h.seq, HEADER_BLOCK);
    while at < limit {
        let Ok(Some(f)) = read_framed(m, at, limit) else {
            if listed {
                problems.push(Problem::Corrupt(format!(
                    "the Blobs records of cold region seq {} stop checking {} bytes in, before \
                     the end the newest Index lists, {} bytes in",
                    h.seq,
                    within(at),
                    within(limit)
                )));
            }
            return;
        };
        if f.head.kind != Kind::Blobs as u8 || f.head.number != 0 || f.head.index_offset != 0 {
            problems.push(Problem::Corrupt(format!(
                "cold region seq {} holds a record of kind {} numbered {} at {} bytes in",
                h.seq,
                f.head.kind,
                f.head.number,
                within(at)
            )));
            return;
        }
        match decode_blobs(&f.meta, f.head.body_len) {
            Ok(blobs) => {
                let single = blobs.len() == 1;
                for b in blobs {
                    let ok = m
                        .read_vec_at(f.body_start() + b.offset, b.len as usize)
                        .is_ok_and(|v| crc32c::crc32c(&v) == b.crc);
                    if !ok && !listed {
                        return;
                    }
                    if !ok {
                        problems.push(Problem::Corrupt(format!(
                            "a blob of the Blobs record at {} bytes into cold region seq {} \
                             does not match its CRC",
                            within(at),
                            h.seq
                        )));
                    } else if single {
                        singles.insert((f.body_start() + b.offset, b.len, b.crc));
                    }
                }
            }
            Err(e) => problems.push(Problem::Corrupt(format!(
                "the Blobs record at {} bytes into cold region seq {} does not decode: {}",
                within(at),
                h.seq,
                e.0
            ))),
        }
        at = f.end();
    }
}

/// A `Blobs` meta: `u32 count`, then `count` blobs, each inside the body.
fn decode_blobs(
    meta: &[u8],
    body_len: u64,
) -> std::result::Result<
    Vec<super::super::super::v6::codec::Blob>,
    super::super::super::v6::codec::Malformed,
> {
    use super::super::super::v6::codec::{Get, Malformed};
    let mut g = Get::new(meta);
    let n = g.count("blobs", 16)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let b = g.blob("blob")?;
        if b.offset.saturating_add(u64::from(b.len)) > body_len {
            return Err(Malformed("a blob lies outside the body".into()));
        }
        out.push(b);
    }
    g.finish("Blobs")?;
    Ok(out)
}
