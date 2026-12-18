//! Open of a region file (FORMAT-v6-regions §R5).

use std::sync::Arc;

use super::{addr, seq_of, Mapped, RegionHeader, Role, Space, Vector, HEADER_BLOCK};
use crate::archive::v6::io::ReadAt;
use crate::archive::v6::log::{region_holds_a_record, region_log, Counts, Opened, RESTARTS};
use crate::archive::v6::record::{read_framed, HeaderMeta, Kind};
use crate::error::{Error, Result};

/// What an open of a region file read besides the catalog: the regions it
/// resolved addresses through, and which head region it took the log from.
#[derive(Debug, Clone)]
pub(crate) struct Regions {
    /// The regions by `seq`, as the vector read them.
    pub(crate) space: Arc<Space>,
    /// The header vector the open read, before and after its attempt.
    pub(crate) vector: Vector,
    /// The base: the head region whose log the catalog is built from.
    pub(crate) base: RegionHeader,
    /// The newest head region when its `Index` did not check: a region
    /// change in progress (§R5 step 3). The base was then read to the
    /// `prev_end` this header names.
    pub(crate) in_progress: Option<RegionHeader>,
}

impl Regions {
    /// Whether the base is read to a `prev_end` rather than to the first
    /// span that does not check.
    pub(crate) fn bounded(&self) -> bool {
        self.in_progress.is_some()
    }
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
pub(crate) fn open<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    header: &HeaderMeta,
    counts: &mut Counts,
) -> Result<Opened> {
    open_capped(r, what, header, counts, None)
}

/// [`open`], with the base region's log read no further than the log
/// address `cap` when the base is the region `cap` lies in: a synced view
/// that leaves out a last commit opens again cut at its start
/// (FORMAT-v6-regions §R2.5), and `verify` reads only what its view holds.
pub(crate) fn open_capped<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    header: &HeaderMeta,
    counts: &mut Counts,
    cap: Option<u64>,
) -> Result<Opened> {
    let mut last: Option<(Vector, String)> = None;
    let mut tries = 0;
    loop {
        let v = read_vector(r, what, header)?;
        let result = attempt(r, what, header, &v, counts, cap);
        let again = read_vector(r, what, header)?;
        let moved = again != v;
        match result {
            Ok(o) if !moved => return Ok(o),
            Err(e) if !moved => {
                let key = (v, e.to_string());
                if last.as_ref() == Some(&key) || tries >= RESTARTS {
                    return Err(e);
                }
                last = Some(key);
            }
            _ => {
                last = None;
                if tries >= RESTARTS {
                    return Err(Error::Evicted {
                        what: what.to_string(),
                    });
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
        return Err(corrupt(what, "no region header checks: the file has no head region"));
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
        if region_holds_a_record(&m, what, header.file_uuid, index_at, end, file_len, counts)? {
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
        let prev = newest.prev.expect("a head region has prev fields");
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
    // exactly at it, since a reader caps only at a record boundary it read.
    let (limit, exact) = match cap {
        Some(c) if seq_of(c) == base.seq && c <= limit => (c, true),
        _ => (limit, in_progress.is_some()),
    };
    let base_index = addr(base.seq, HEADER_BLOCK);
    let first_number = base.prev.expect("a head region has prev fields").first_number;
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
    let mut opened = region_log(
        &m,
        what,
        header,
        base_index,
        limit,
        exact,
        file_len,
        counts,
    )?;
    debug_assert_eq!(seq_of(opened.end), base.seq);
    opened.regions = Some(Regions {
        space: Arc::clone(&space),
        vector: v.clone(),
        base,
        in_progress,
    });
    Ok(opened)
}
