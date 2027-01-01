//! Open of a region file (FORMAT-v6-regions §R5).

use std::sync::Arc;

use super::parts::PartCache;
use super::{addr, seq_of, Mapped, RegionHeader, Role, Slot, Space, Vector, HEADER_BLOCK};
use crate::archive::v6::io::ReadAt;
use crate::archive::v6::log::{region_holds_a_record, region_log, Counts, LogEnd, Opened};

/// How many times an open restarts before it reports `Evicted` (§R5 step
/// 6): eight, where a linear file's open has three, since a writer changes
/// the header vector in bursts.
pub(crate) const RESTARTS: usize = 8;

/// A view's bound (§R8.1, §R8.2 "A head that failed, and the bound"): the
/// highest `head_seq` above the view's `h` in its vector, `b`, with the
/// position and `(seq, nonce)` of one value that carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bound {
    pub(crate) b: u64,
    pub(crate) position: u32,
    pub(crate) seq: u64,
    pub(crate) nonce: u64,
}

impl Bound {
    /// The bound of a vector for a view whose `h` is `h`, if any value
    /// carries a `head_seq` above it.
    pub(crate) fn of(v: &Vector, h: u64) -> Option<Bound> {
        v.headers()
            .filter(|x| x.head_seq > h)
            .max_by_key(|x| (x.head_seq, std::cmp::Reverse(x.position)))
            .map(|x| Bound {
                b: x.head_seq,
                position: x.position,
                seq: x.seq,
                nonce: x.nonce,
            })
    }

    /// Whether `slot` is the value the bound was recorded with.
    pub(crate) fn holds(&self, slot: Option<&Slot>) -> bool {
        slot.and_then(Slot::header)
            .is_some_and(|x| x.seq == self.seq && x.nonce == self.nonce)
    }
}
use crate::archive::v6::record::{read_framed, HeaderMeta, Kind};
use crate::error::{Error, Result};

/// What an open of a region file read besides the catalog: the regions it
/// resolved addresses through, and which head region it took the log from.
#[derive(Debug, Clone)]
pub(crate) struct Regions {
    /// The regions by `seq`, as the vector read them.
    pub(crate) space: Arc<Space>,
    /// The base: the head region whose log the catalog is built from.
    pub(crate) base: RegionHeader,
    /// The newest head region when its `Index` did not check: a region
    /// change in progress (§R5 step 3). The base was then read to the
    /// `prev_end` this header names.
    pub(crate) in_progress: Option<RegionHeader>,
    /// The header vector the open read (§R5 step 2), which a refresh
    /// compares its probe with (§R8.2 step 3) and replaces (step 6).
    pub(crate) vector: Vector,
    /// The view's bound (§R8.1), if its vector holds a value whose
    /// `head_seq` is above `h`.
    pub(crate) bound: Option<Bound>,
    /// The `Index` parts the view has read, by `(seq, offset)` and the
    /// nonce of the region header they were read under (§R3.1
    /// "Reading"): a refresh, and the open a refresh makes, read only
    /// parts not here.
    pub(crate) parts: PartCache,
}

impl Regions {
    /// Whether the base is read to a `prev_end` rather than to the first
    /// span that does not check.
    pub(crate) fn bounded(&self) -> bool {
        self.in_progress.is_some()
    }

    /// `v`: the `seq` of the view's head region (§R8.2).
    pub(crate) fn v(&self) -> u64 {
        self.base.seq
    }

    /// `h`: the in-progress header's `seq` when the open found a change in
    /// progress, else `v` (§R8.2).
    pub(crate) fn h(&self) -> u64 {
        self.in_progress.map_or(self.base.seq, |h| h.seq)
    }
}

/// What a synced view's capped open (§R2.5, §R8.3) holds fixed: the log
/// address it cuts the log at, and the header of the region that address
/// lies in as the uncapped open read it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Cap {
    pub(crate) at: u64,
    pub(crate) region: RegionHeader,
}

fn corrupt(what: &str, detail: impl Into<String>) -> Error {
    Error::Corrupt {
        what: what.to_string(),
        detail: detail.into(),
    }
}

/// Read the header vector (§R5 step 2).
pub(crate) fn read_vector<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    header: &HeaderMeta,
) -> Result<Vector> {
    let region_bytes = header.region_bytes.expect("a region file");
    match Vector::read(r, region_bytes, &header.file_uuid) {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(u)) => Err(Error::UnsupportedFeature {
            what: what.to_string(),
            feature: u.0,
        }),
        Err(e) => Err(Error::Message(format!("failed to read {what}: {e}"))),
    }
}

/// Open a region file whose header is `header` (§R5): read the header
/// vector, open from it, and read the vector again. A vector that changed
/// is a writer freeing, reusing or adding a region during the open, and the
/// open starts again, at most [`RESTARTS`] times before
/// [`Error::Evicted`]. Two consecutive attempts that read the same vector
/// and fail with the same error report it ("Errors and the header
/// vector").
#[cfg(test)]
pub(crate) fn open<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    header: &HeaderMeta,
    counts: &mut Counts,
) -> Result<Opened> {
    open_capped(r, what, header, counts, None, &PartCache::default())
}

/// [`open`], with the base region's log read no further than the log
/// address `cap.at` when the base is the region it lies in: a synced view
/// that leaves out a last commit opens again cut at its start
/// (FORMAT-v6-regions §R2.5), and `verify` reads only what its view holds.
/// When that region's header is no longer the one the cap was taken
/// under, the region was reused, and the open reports `Evicted` (§R8.3:
/// a capped open that fails on a record whose region's header changed).
/// The open takes a part body `seed` holds instead of reading it, when
/// the attempt's header vector holds the body's region with the `seq` and
/// nonce it was read under; [`Regions::parts`] then holds the bodies the
/// log's `Index` records name.
pub(crate) fn open_capped<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    header: &HeaderMeta,
    counts: &mut Counts,
    cap: Option<&Cap>,
    seed: &PartCache,
) -> Result<Opened> {
    let mut last: Option<(Vector, String)> = None;
    let mut tries = 0;
    let evicted = || Error::Evicted {
        what: what.to_string(),
    };
    loop {
        let v = read_vector(r, what, header)?;
        if let Some(c) = cap {
            let p = c.region.position as usize;
            if !v
                .slots
                .get(p)
                .and_then(Slot::header)
                .is_some_and(|h| h.same(&c.region))
            {
                return Err(evicted());
            }
        }
        let result = attempt(r, what, header, &v, counts, cap.map(|c| c.at), seed);
        let again = read_vector(r, what, header)?;
        // §R5 step 6: blocks that do not check compare by their bytes.
        let moved = again != v;
        match result {
            Ok(mut o) if !moved => {
                if let Some(regions) = o.regions.as_mut() {
                    regions.bound = Bound::of(&v, regions.h());
                    regions.vector = v;
                }
                return Ok(o);
            }
            Err(e) if !moved => {
                let key = (v, e.to_string());
                if last.as_ref() == Some(&key) {
                    return Err(e);
                }
                if tries >= RESTARTS {
                    return Err(evicted());
                }
                last = Some(key);
            }
            _ => {
                last = None;
                if tries >= RESTARTS {
                    return Err(evicted());
                }
            }
        }
        tries += 1;
        counts.restarts += 1;
    }
}

/// One attempt at §R5 steps 3 to 5 over the vector `v`.
fn attempt<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    header: &HeaderMeta,
    v: &Vector,
    counts: &mut Counts,
    cap: Option<u64>,
    seed: &PartCache,
) -> Result<Opened> {
    let region_bytes = header.region_bytes.expect("a region file");
    let file_len = r
        .len_now()
        .map_err(|e| Error::Message(format!("failed to read {what}: {e}")))?;
    let space = Arc::new(Space::new(region_bytes, header.file_uuid, v));
    let m = Mapped {
        inner: r,
        space: &space,
        check_headers: false,
    };
    let Some(&newest) = v.newest_head() else {
        return Err(corrupt(
            what,
            "no region header checks: the file has no head region",
        ));
    };
    if space.region(newest.seq).is_none() {
        return Err(corrupt(
            what,
            format!("two regions hold seq {}", newest.seq),
        ));
    }
    let index_at = addr(newest.seq, HEADER_BLOCK);
    let end = addr(newest.seq, region_bytes);
    let read_err = |e: std::io::Error| Error::Message(format!("failed to read {what}: {e}"));
    let index_checks = |m: &Mapped<'_, R>| -> Result<bool> {
        Ok(read_framed(m, index_at, end)
            .map_err(read_err)?
            .is_some_and(|f| f.head.kind == Kind::Index as u8))
    };
    // §R5 step 3.
    let (base, limit, in_progress) = if index_checks(&m)? {
        (newest, end, None)
    } else {
        let prev = newest.prev.expect("a head region has prev fields");
        // Every record of an earlier use of the position is numbered at or
        // below `first_number` (§R5 step 3).
        let numbers = prev.first_number.saturating_add(1)
            ..=prev.first_number.saturating_add(region_bytes / 64);
        if region_holds_a_record(
            &m,
            what,
            header.file_uuid,
            index_at,
            end,
            numbers,
            file_len,
            counts,
        )? {
            // The writer writes nothing after the `Index` before its sync
            // returns, so a record after it means the `Index` was written
            // since the first read (the next attempt reads it), or is
            // damaged.
            return Err(corrupt(
                what,
                if index_checks(&m)? {
                    format!(
                        "the Index of head region seq {} was written during the open",
                        newest.seq
                    )
                } else {
                    format!(
                        "the first Index of head region seq {} does not check, and a record \
                         after it does",
                        newest.seq
                    )
                },
            ));
        }
        if prev.seq == 0 {
            return Err(corrupt(
                what,
                format!(
                    "the first Index of head region seq {}, the file's first, does not check",
                    newest.seq
                ),
            ));
        }
        let Some(&base) = v.by_seq(prev.seq).filter(|h| h.role == Role::Head) else {
            return Err(corrupt(
                what,
                format!(
                    "head region seq {} is a region change in progress from seq {}, which no \
                     head region holds",
                    newest.seq, prev.seq
                ),
            ));
        };
        let limit = space
            .end_to_addr(prev.seq, prev.end)
            .map_err(|m| corrupt(what, m.0))?;
        (base, limit, Some(newest))
    };
    // A cap in the base region cuts its log there; the log must then end
    // at it, since a reader caps only at a record boundary it read, or at
    // a lost marker just before it (`LogEnd::Cut`).
    let (limit, end) = match (cap, in_progress) {
        (Some(c), _) if seq_of(c) == base.seq && c <= limit => (c, LogEnd::Cut),
        (_, Some(h)) => (limit, LogEnd::PrevEnd { successor: h.seq }),
        (_, None) => (limit, LogEnd::Open),
    };
    let base_index = addr(base.seq, HEADER_BLOCK);
    let first_number = base
        .prev
        .expect("a head region has prev fields")
        .first_number;
    match read_framed(&m, base_index, limit).map_err(read_err)? {
        Some(f) if f.head.number != first_number => {
            return Err(corrupt(
                what,
                format!(
                    "the Index of head region seq {} is numbered {}, and its header says {}",
                    base.seq, f.head.number, first_number
                ),
            ))
        }
        _ => {}
    }
    // A body `seed` holds is taken only while this attempt's vector holds
    // its region's `seq` with the nonce it was read under; the vector is
    // read again after the attempt (§R5 step 6), so the region held that
    // use throughout. The cache keeps the bodies this log's `Index`
    // records name.
    let mut parts = seed.seed();
    let mut opened = region_log(
        &m, what, header, base_index, limit, end, file_len, counts, &mut parts,
    )?;
    parts.retain_used();
    debug_assert_eq!(seq_of(opened.end), base.seq);
    opened.regions = Some(Regions {
        space: Arc::clone(&space),
        base,
        in_progress,
        vector: Vector { slots: Vec::new() },
        bound: None,
        parts,
    });
    Ok(opened)
}
