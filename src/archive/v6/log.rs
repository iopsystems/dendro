//! Finding the log and building the catalog: FORMAT-v6.md §2.4 and §4.2.
//!
//! The log is the newest index record and the records after it. [`open`]
//! finds the last valid record from the end of the file, takes the index it
//! names, reads forward from that index, and builds the catalog from the
//! index and the commits after it. Nothing scans the file from the start:
//! records before the newest index may be punched.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use super::catalog::{Catalog, LiveRow};
use super::codec::{FileId, Get, Malformed};
use super::index::{archive_identity, check_live, decode_index_in, IndexError, IndexMeta};
use super::io::ReadAt;
use super::ops::{decode_commit_in, visit_blobs, CommitError, CommitMeta, Op};
use super::record::{
    align8, read_frame, read_framed, Framed, Head, HeaderMeta, Kind, Layout, END_SYNC,
    FEATURE_REGIONS, FORMAT_VERSION, HEADER_OFFSET, HEAD_LEN, MAGIC, MUST_UNDERSTAND, TAIL_LEN,
};
use super::region::parts::{self, PartCache, PartError};
use crate::error::{Error, Result};

/// The backward search reads this much per step (§4.2 step 2).
const SEARCH_CHUNK: u64 = 4 << 20;

/// How many times open starts again from the end of the file when the file
/// changed under it (§4.2 step 4).
pub(crate) const RESTARTS: usize = 3;

/// The length of a sync marker, a `Commit` with no operations (§2.4). A
/// `Commit` with an operation is at least 72 bytes.
pub(crate) const MARKER_LEN: u64 = 64;

/// A record's meta, decoded by kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decoded {
    Header(HeaderMeta),
    Commit(CommitMeta),
    Index(Box<IndexMeta>),
    Closed {
        finished: bool,
    },
    Superseded {
        new_file_uuid: FileId,
    },
    /// A kind this build does not implement, with the high bit clear.
    Unknown,
}

/// Why a framed record's meta does not decode.
#[derive(Debug)]
pub(crate) enum DecodeError {
    /// The meta decodes and names a blob outside the body, so by §2.2 the
    /// record is not valid. As the last record a forward read reaches it is
    /// the end of the log, as a torn body is (§2.4); anywhere else it is
    /// damage.
    BlobOutside(Malformed),
    /// The record is valid (§2.2: framing and checksums) and its meta does
    /// not hold its kind's layout: damage, reported as `Corrupt` (§3).
    Malformed(Malformed),
    /// A feature this build does not implement.
    Unsupported(String),
}

/// The record that ends at `end`, when it frames and its meta checks.
/// `None` for a record that does not check.
pub(crate) fn record_ending_at<R: ReadAt + ?Sized>(
    r: &R,
    end: u64,
) -> std::io::Result<Option<Framed>> {
    if end < HEADER_OFFSET + TAIL_LEN {
        return Ok(None);
    }
    let mut len = [0u8; 8];
    r.read_exact_at(&mut len, end - TAIL_LEN)?;
    let Some(start) = end.checked_sub(u64::from_le_bytes(len)) else {
        return Ok(None);
    };
    if start < HEADER_OFFSET {
        return Ok(None);
    }
    let Some(f) = read_framed(r, start, end)? else {
        return Ok(None);
    };
    Ok((f.end() == end).then_some(f))
}

/// Where the bytes a killed writer may have kept without a successful sync
/// begin, in a log ending at `end`: the start of its last record and of the
/// sync markers (commits with no operations) immediately before it (§2.4).
/// `end` when the last record does not check.
pub(crate) fn unsynced_tail<R: ReadAt + ?Sized>(r: &R, end: u64) -> std::io::Result<u64> {
    let Some(last) = record_ending_at(r, end)? else {
        return Ok(end);
    };
    let mut from = last.offset;
    while let Some((f, c)) = commit_ending_at(r, from)? {
        if !c.ops.is_empty() {
            break;
        }
        from = f.offset;
    }
    Ok(from)
}

/// Whether the bytes between `prev` and `next`, two records that check
/// and between which nothing checks, are a lost sync marker (§2.4, "A lost
/// sync marker"): `prev` is a `Commit` with an operation, `next` starts
/// [`MARKER_LEN`] bytes after it ends, is numbered two more and names the
/// same index. [`open`] steps over such a gap by the same rule.
pub(crate) fn is_lost_marker(prev: &Framed, next: &Framed) -> bool {
    prev.head.kind == Kind::Commit as u8
        && prev.end().checked_add(MARKER_LEN) == Some(next.offset)
        && prev.head.number.checked_add(2) == Some(next.head.number)
        && prev.head.index_offset == next.head.index_offset
        && matches!(decode(prev), Ok((Decoded::Commit(c), _)) if !c.ops.is_empty())
}

/// The record that ends at `end`, when it is a `Commit` that frames and
/// decodes: its frame and meta. `None` for another kind or a record that
/// does not check.
pub(crate) fn commit_ending_at<R: ReadAt + ?Sized>(
    r: &R,
    end: u64,
) -> std::io::Result<Option<(Framed, CommitMeta)>> {
    let Some(f) = record_ending_at(r, end)? else {
        return Ok(None);
    };
    Ok(match decode(&f) {
        Ok((Decoded::Commit(c), _)) => Some((f, c)),
        _ => None,
    })
}

/// Decode a framed record's meta by its kind. Fields after the known ones,
/// an unknown operation or an unknown section set the catalog's
/// `skipped_unknown` once applied; here they are reported in the decoded
/// value.
pub(crate) fn decode(f: &Framed) -> std::result::Result<(Decoded, bool), DecodeError> {
    if f.head.uses_unknown_feature() {
        return Err(DecodeError::Unsupported(format!(
            "record {} has flags {:#x} or a non-zero reserved field",
            f.head.number, f.head.flags
        )));
    }
    let Some(kind) = Kind::from_u8(f.head.kind) else {
        if f.head.kind & MUST_UNDERSTAND != 0 {
            return Err(DecodeError::Unsupported(format!(
                "record kind {:#x}",
                f.head.kind
            )));
        }
        return Ok((Decoded::Unknown, true));
    };
    let malformed = DecodeError::Malformed;
    match kind {
        Kind::Header => {
            let (h, extra) = HeaderMeta::decode(&f.meta).map_err(malformed)?;
            Ok((Decoded::Header(h), extra))
        }
        Kind::Commit => match decode_commit_in(&f.meta, f.head.body_len, f.space.as_deref()) {
            Ok(c) => {
                let skipped = c.skipped;
                Ok((Decoded::Commit(c), skipped))
            }
            Err(CommitError::Malformed(m)) => Err(malformed(m)),
            Err(CommitError::BlobOutside(m)) => Err(DecodeError::BlobOutside(m)),
            Err(CommitError::MustUnderstand(code)) => Err(DecodeError::Unsupported(format!(
                "operation code {code:#x}"
            ))),
        },
        Kind::Index => {
            if f.head.body_len != 0 {
                return Err(malformed(Malformed("an index record has a body".into())));
            }
            match decode_index_in(&f.meta, f.space.as_deref()) {
                Ok(i) => {
                    let skipped = i.catalog.skipped_unknown;
                    Ok((Decoded::Index(Box::new(i)), skipped))
                }
                Err(IndexError::Malformed(m)) => Err(malformed(m)),
                Err(IndexError::MustUnderstand(code)) => {
                    Err(DecodeError::Unsupported(format!("index section {code:#x}")))
                }
                Err(IndexError::UnknownPart(what)) => Err(DecodeError::Unsupported(format!(
                    "an Index part of kind (`what`) {what}"
                ))),
            }
        }
        Kind::Closed => {
            let mut g = Get::new(&f.meta);
            let finished = g.bool("finished").map_err(malformed)?;
            Ok((Decoded::Closed { finished }, g.remaining() != 0))
        }
        Kind::Superseded => {
            let mut g = Get::new(&f.meta);
            let new_file_uuid = g.fileid("new_file_uuid").map_err(malformed)?;
            Ok((Decoded::Superseded { new_file_uuid }, g.remaining() != 0))
        }
        // Kinds 6 and 7 are not records of a log (FORMAT-v6-regions §R2.2,
        // §R2.6). A linear file reads them as before this build knew them:
        // unknown kinds with the high bit clear.
        Kind::Region | Kind::Blobs if f.space.is_none() => Ok((Decoded::Unknown, true)),
        Kind::Region | Kind::Blobs => Err(malformed(Malformed(format!(
            "record {} in a region's log is a {}",
            f.head.number,
            if kind == Kind::Region {
                "region header"
            } else {
                "Blobs record"
            }
        )))),
    }
}

/// The result of an open: the catalog as of the last record of the log, and
/// where the log ends.
#[derive(Debug, Clone)]
pub(crate) struct Opened {
    pub(crate) header: HeaderMeta,
    /// The header record held fields after the ones this build reads.
    pub(crate) header_extra: bool,
    pub(crate) catalog: Catalog,
    /// The offset of the newest index record.
    pub(crate) newest_index: u64,
    /// The newest index record's length.
    pub(crate) newest_index_len: u64,
    /// The offset just past the last record of the log. Bytes after it are
    /// a torn write (§2.4).
    pub(crate) end: u64,
    /// The last record's number and kind.
    pub(crate) last_number: u64,
    pub(crate) last_kind: u8,
    /// The last record's `record_len` and `meta_crc` as this open read
    /// them, so a reader can tell whether the record at `end` is still the
    /// one the catalog was built from.
    pub(crate) last_tail: [u8; 12],
    /// The records after the newest index: how many, and their bytes.
    pub(crate) since_index_records: u64,
    pub(crate) since_index_bytes: u64,
    /// The offsets of the sync markers the forward read stepped over as
    /// lost (§2.4, "A lost sync marker"), each before a record it kept;
    /// in a region log cut at a record boundary a reader read, also the
    /// lost marker just before the cut that the log ends at
    /// ([`LogEnd::Cut`]).
    pub(crate) lost_markers: Vec<u64>,
    /// The file's length as the attempt that found this log read it (§4.2
    /// step 2). A writer keeps the file longer than its log (§10.1), so it
    /// can be past `end`. In a region file, the log address one past the
    /// last byte the base region's log may reach.
    pub(crate) len: u64,
    /// In a region file, the regions the open read (FORMAT-v6-regions
    /// §R5); `None` in a linear file.
    pub(crate) regions: Option<super::region::open::Regions>,
}

fn corrupt(what: &str, detail: impl Into<String>) -> Error {
    Error::Corrupt {
        what: what.to_string(),
        detail: detail.into(),
    }
}

fn io_err(what: &str, e: std::io::Error) -> Error {
    Error::Message(format!("failed to read {what}: {e}"))
}

/// The `last` value open records for a changed attempt (see
/// [`Attempt::Changed`]). It differs from a short read's `u64::MAX`, so a
/// changed attempt never compares equal to a short read.
const CHANGED: u64 = u64::MAX - 1;

/// A read error inside one attempt: end of file is [`Attempt::Short`].
fn read_err(what: &str, e: std::io::Error) -> Attempt {
    if e.kind() == std::io::ErrorKind::UnexpectedEof {
        Attempt::Short(io_err(what, e), 0)
    } else {
        Attempt::Failed(io_err(what, e))
    }
}

/// A record an attempt restarted on because it does not check: one
/// `LiveRecords` names, or the record at the end of the log that a later
/// record of the log follows.
#[derive(Debug, Clone, Copy)]
struct Damaged {
    /// The record's offset.
    at: u64,
    /// The offset of the next record the attempt needs: the newest index,
    /// for a record `LiveRecords` names, or the later record of the log.
    /// The record ends at or before it.
    before: u64,
}

/// Why one attempt at §4.2 did not finish.
enum Attempt {
    /// Start again from the end (§4.2 steps 4 and 5): a candidate was set
    /// aside and none landed, a record of the log after its end was set
    /// aside, or a record `LiveRecords` names does not check. The file may
    /// have changed under the open, or a record may be damaged in a file
    /// that does not change. Carries the file's length and the candidate's
    /// offset, which open compares between attempts, and, when the restart
    /// is on a record that does not check, that record (see [`Damaged`]).
    Restart {
        len: u64,
        last: u64,
        damaged: Option<Damaged>,
    },
    Failed(Error),
    /// A read inside the length the attempt read met end of file. Carries
    /// the read error and the length the attempt read (`attempt` fills it
    /// in). Open restarts. If the length read after the short read differs
    /// from the attempt's length, a writer changed the file during the
    /// attempt and open treats it as [`Attempt::Changed`]; if it is equal
    /// in the last two attempts at the restart limit, open reports the read
    /// error.
    Short(Error, u64),
    /// The file changed during the attempt, and what the attempt found does
    /// not stand. One of:
    ///
    /// - its length changed and the log ends before the attempt's length
    ///   at step 6;
    /// - its length changed and the attempt found a `Corrupt` or
    ///   `UnsupportedFeature` error that differs from the previous attempt's,
    ///   or the search budget's error (see `attempt`);
    /// - a record of the chain differs when `build` reads it again, which
    ///   needs no change of length;
    /// - its length changed and the attempt restarted on a record that does
    ///   not check and reads as punched (see `attempt`).
    ///
    /// Open restarts; at the restart limit it reports
    /// [`Error::Evicted`]. A short read whose length read again differs is
    /// [`Attempt::Short`]; open counts it as a changed attempt too.
    Changed {
        len: u64,
    },
    /// The search verified more bytes than its budget allows. `attempt`
    /// reports it when the file's length has not changed, and restarts
    /// otherwise, whatever the attempt before found.
    OverBudget(Error),
}

impl From<Error> for Attempt {
    fn from(e: Error) -> Self {
        Attempt::Failed(e)
    }
}

/// Read the magic and the header record (§4.2 step 1).
pub(crate) fn read_header<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
) -> Result<(Framed, HeaderMeta, bool)> {
    let len = r.len_now().map_err(|e| io_err(what, e))?;
    let not_archive = |reason: &str| Error::NotAnArchive {
        what: what.to_string(),
        reason: reason.to_string(),
    };
    let mut magic = [0u8; 8];
    if len < 8 {
        return Err(not_archive("shorter than the v6 magic"));
    }
    r.read_exact_at(&mut magic, 0)
        .map_err(|e| io_err(what, e))?;
    if magic != MAGIC {
        return Err(not_archive("no v6 magic"));
    }
    let Some(f) = read_framed(r, HEADER_OFFSET, len).map_err(|e| io_err(what, e))? else {
        return Err(corrupt(what, "the header record does not check"));
    };
    if f.head.kind != Kind::Header as u8 || f.head.number != 0 {
        return Err(corrupt(what, "the record after the magic is not a header"));
    }
    // The version first: a later version may set head flags or lay out
    // the rest of its header differently.
    let version = Get::new(&f.meta)
        .u16("format_version")
        .map_err(|m| corrupt(what, format!("header: {}", m.0)))?;
    if version != FORMAT_VERSION {
        return Err(Error::UnsupportedSchema {
            found: i64::from(version),
            writes: i64::from(FORMAT_VERSION),
            reads: i64::from(FORMAT_VERSION),
        });
    }
    // The reserved header fields (§14.6): a later 6.x may set a bit of the
    // meta's `reserved` field and lay out everything after the header
    // differently, so these are refused before any byte after the header
    // record is read, never ignored.
    if f.head.uses_unknown_feature() {
        return Err(Error::UnsupportedFeature {
            what: what.to_string(),
            feature: format!(
                "header flags {:#x}, head reserved fields {:#x} and {:#x}",
                f.head.flags, f.head.reserved16, f.head.reserved32
            ),
        });
    }
    if let Some(&[lo, hi]) = f.meta.get(2..4) {
        let bits = u16::from_le_bytes([lo, hi]);
        if bits & !FEATURE_REGIONS != 0 {
            return Err(Error::UnsupportedFeature {
                what: what.to_string(),
                feature: format!("a non-zero reserved field in the header ({bits:#06x})"),
            });
        }
    }
    let (header, extra) =
        HeaderMeta::decode(&f.meta).map_err(|m| corrupt(what, format!("header: {}", m.0)))?;
    if let Some(n) = header.region_bytes {
        if !super::region::valid_region_bytes(n) {
            return Err(corrupt(
                what,
                format!("the header's region_bytes {n} is not a whole MiB from 4 MiB to 1 GiB"),
            ));
        }
        // The header and the zeros after it fill the first 4,096 bytes
        // (FORMAT-v6-regions §R2.1).
        if f.end() > super::region::FIRST_REGION {
            return Err(corrupt(what, "the header runs into the first region"));
        }
    }
    Ok((f, header, extra))
}

/// Open the log in `r` (§4.2) and build its catalog. `what` names the file
/// in errors.
pub(crate) fn open<R: ReadAt + ?Sized>(r: &R, what: &str) -> Result<Opened> {
    open_counting(r, what).0
}

/// What an open did, summed over every attempt: the meta and blob bytes it
/// verified, the records the forward reads of §4.2 steps 4 and 5 stepped
/// onto, and how many times it restarted.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Counts {
    pub(crate) verified: u64,
    pub(crate) steps: u64,
    pub(crate) restarts: u64,
}

/// [`open`], and what it did.
pub(crate) fn open_counting<R: ReadAt + ?Sized>(r: &R, what: &str) -> (Result<Opened>, Counts) {
    open_seeded(r, what, &PartCache::default())
}

/// [`open_counting`], where a region file's open takes the `Index` parts
/// `seed` holds instead of reading them again, when their regions still
/// hold the `seq` and nonce they were read under
/// ([`super::region::open::open_capped`]).
pub(crate) fn open_seeded<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    seed: &PartCache,
) -> (Result<Opened>, Counts) {
    let mut counts = Counts::default();
    let result = (|| {
        let (header_rec, header, header_extra) = read_header(r, what)?;
        if header.region_bytes.is_some() {
            let mut opened =
                super::region::open::open_capped(r, what, &header, &mut counts, None, seed)?;
            opened.header_extra = header_extra;
            return Ok(opened);
        }
        let mut seen: Vec<(u64, u64)> = Vec::new();
        let mut prev = None;
        // The record that did not check in the previous attempt, when that
        // attempt restarted on one, with the length and the last candidate
        // it read.
        let mut prev_damaged: Option<(u64, u64, u64)> = None;
        loop {
            let (len, last, short, changed, damaged) =
                match attempt(r, what, &header_rec, &header, &mut counts, &mut prev) {
                    Ok(mut opened) => {
                        opened.header_extra = header_extra;
                        return Ok(opened);
                    }
                    Err(Attempt::Failed(e) | Attempt::OverBudget(e)) => return Err(e),
                    // A read inside the attempt's length met end of file.
                    // If the length is now different from the attempt's, a
                    // writer changed the file during the attempt: record it
                    // as a changed attempt.
                    Err(Attempt::Short(e, read)) => {
                        let len = r.len_now().map_err(|e| io_err(what, e))?;
                        if len == read {
                            (len, u64::MAX, Some(e), false, None)
                        } else {
                            (len, CHANGED, None, true, None)
                        }
                    }
                    Err(Attempt::Changed { len }) => (len, CHANGED, None, true, None),
                    Err(Attempt::Restart { len, last, damaged }) => {
                        (len, last, None, false, damaged.map(|d| d.at))
                    }
                };
            counts.restarts += 1;
            // §4.2, "Restarts": two consecutive attempts that restart on the
            // same record not checking, and that differ in the length or in
            // the last candidate they read, report it as damage. `attempt`
            // names no record when the file's length changed during the
            // attempt and the record reads as punched (`may_be_punched`), so
            // a record punched under the open is not counted, however many
            // indexes the writer punches during the open. Apart from
            // punching, the writer changes bytes only past the end of its
            // log, after every record whose append returned (`sync_log`'s
            // rewrite writes earlier bytes again, as they read), and a named
            // record is one that the newest index lists or that a later
            // record of the log follows, so the writer never replaces a
            // named record.
            // Without this rule a damaged record in a file a writer keeps
            // appending to gives `Evicted` on every open while the writer
            // runs, because each attempt reads a different log. The last
            // candidate is part of the key because a writer that extends the
            // file ahead of its log (§10.1) appends into zeros inside one
            // length: the length stays the same between extensions while the
            // last record moves.
            if let (Some(at), Some((prev_at, prev_len, prev_last))) = (damaged, prev_damaged) {
                if at == prev_at && (len != prev_len || last != prev_last) {
                    return Err(damaged_record(what, at));
                }
            }
            prev_damaged = damaged.map(|at| (at, len, last));
            seen.push((len, last));
            if seen.len() > RESTARTS {
                let n = seen.len();
                if changed || seen[n - 1] != seen[n - 2] {
                    return Err(Error::Evicted {
                        what: what.to_string(),
                    });
                }
                // The last two attempts read short, each time with the
                // file's length equal to the length the attempt read:
                // report the read error.
                if let Some(e) = short {
                    return Err(e);
                }
                // §4.2's reopen on a network filesystem is not
                // implemented: this function reads through the
                // handle it is given and cannot reopen it.
                if let Some(at) = damaged {
                    return Err(damaged_record(what, at));
                }
                return Err(corrupt(
                    what,
                    format!(
                        "the newest index, or a record between it and the last record \
                         (at {last}), does not check"
                    ),
                ));
            }
        }
    })();
    (result, counts)
}

/// The `Corrupt` of an open that restarted on the record at `at` not
/// checking: the record after the end of the log that a later record of
/// the log follows, or one `LiveRecords` lists.
fn damaged_record(what: &str, at: u64) -> Error {
    corrupt(
        what,
        format!(
            "the record at offset {at}, which the log or the newest index's LiveRecords \
             names, does not check"
        ),
    )
}

/// Open the archive at `path` for reading (§8.2): read-only, with no lock,
/// no write and no sidecar, so it never blocks a writer and needs no write
/// access to the directory.
#[cfg(test)]
pub(crate) fn open_path(path: &std::path::Path) -> Result<Opened> {
    let what = path.display().to_string();
    let file = std::fs::File::open(path)
        .map_err(|e| Error::Message(format!("failed to open {what}: {e}")))?;
    open(&file, &what)
}

/// The most meta and blob bytes one attempt at §4.2 verifies before it
/// fails with `Corrupt`: `BUDGET_FACTOR` times the file's length plus
/// `BUDGET_CONST`. An open of an undamaged file verifies each record's meta
/// at most three times and the final record's blobs once, so it stays
/// under the bound; hostile bytes (record-shaped blobs nested inside each
/// other) would otherwise cost the product of the nesting depth and the
/// file's length.
pub(crate) fn search_budget(len: u64) -> u64 {
    len.saturating_mul(BUDGET_FACTOR)
        .saturating_add(BUDGET_CONST)
}
const BUDGET_FACTOR: u64 = 8;
const BUDGET_CONST: u64 = 1 << 20;

#[cfg(test)]
thread_local! {
    /// The most bytes of `Index` parts an attempt on this thread charged
    /// since the last reset: tests compare it with [`search_budget`].
    pub(crate) static PARTS_CHARGED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// What one attempt learned about a record that checks: enough to walk the
/// log without keeping its meta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Info {
    offset: u64,
    end: u64,
    number: u64,
    kind: u8,
    index_offset: u64,
}

impl Info {
    fn of(f: &Framed) -> Info {
        Info {
            offset: f.offset,
            end: f.end(),
            number: f.head.number,
            kind: f.head.kind,
            index_offset: f.head.index_offset,
        }
    }

    /// The index a record names: itself for an index record (§4.2 step 3).
    fn anchor(&self) -> u64 {
        if self.kind == Kind::Index as u8 {
            self.offset
        } else {
            self.index_offset
        }
    }
}

/// What a candidate's index turned out to be (§4.2 step 3).
#[derive(Debug, Clone, Copy)]
enum Anchor {
    /// An index record of this file.
    Index(Info),
    /// No index record checks there.
    Absent,
    /// An index record of another file: its `Archive.file_uuid` is another
    /// file's, or its `Archive.index_offset` is not the offset it was read
    /// at, or its `Archive` section does not decode.
    OtherFile,
    /// An index record of this file whose meta does not decode: its
    /// `Archive` section names this file and the offset it was read at.
    /// The error is in `Search::unreadable`.
    Unreadable,
}

/// How the forward read from an index met a candidate (§4.2 step 4).
enum Walk {
    Lands,
    /// Passed the candidate's offset without landing on it: the candidate
    /// is inside a valid record's body.
    Passes,
    /// Met an invalid record before the candidate.
    Stops,
}

/// A candidate whose index did not check, or whose forward read stopped
/// before it, kept until the end of the log is found.
#[derive(Debug, Clone, Copy)]
struct Failed {
    info: Info,
    /// The candidate is not a record of this file's log: its index is
    /// another file's.
    other_file: bool,
}

/// The state of one attempt: the file's length, the bytes verified, and
/// what is known about each offset so nothing is verified twice.
struct Search<'a, R: ?Sized> {
    r: &'a R,
    what: &'a str,
    len: u64,
    header_end: u64,
    file_uuid: FileId,
    limit: u64,
    counts: &'a mut Counts,
    used: u64,
    /// What reading, checking and merging `Index` parts has cost
    /// (FORMAT-v6-regions §R3.1), against a budget of its own, also
    /// `limit`.
    parts_used: u64,
    frames: HashMap<u64, Option<Info>>,
    anchors: HashMap<u64, Anchor>,
    /// For each index of this file whose meta does not decode, by offset,
    /// the error decoding it gave (`Anchor::Unreadable`).
    unreadable: HashMap<u64, Error>,
    /// The forward reads done so far, so each record is stepped onto once
    /// per attempt (§4.2, "The bound on the search").
    runs: Vec<Run>,
    /// Which run holds the record at an offset, and its sequence number
    /// there.
    on_run: HashMap<u64, (usize, i64)>,
    /// The last chunk the backward search read, and its offset.
    chunk: (u64, Vec<u8>),
}

/// The 8-aligned offset in `buf` (whose start is 8-aligned in the file)
/// just past its last 8-byte word that is not zero; 0 when every byte is
/// zero. Blocks of 4 KiB are compared with zeros first (a `memcmp`), so a
/// run of zeros is cheap in any build.
fn last_nonzero_end(buf: &[u8]) -> u64 {
    const BLOCK: usize = 4096;
    static ZEROS: [u8; BLOCK] = [0; BLOCK];
    // The backward search passes a buffer from one 8-aligned offset to
    // another, so its length is a multiple of 8.
    let mut end = buf.len() & !7;
    if end < buf.len() && buf[end..].iter().any(|&b| b != 0) {
        return align8(buf.len() as u64);
    }
    while end > 0 {
        let lo = end.saturating_sub(BLOCK);
        if buf[lo..end] != ZEROS[..end - lo] {
            break;
        }
        end = lo;
    }
    while end >= 8 {
        if buf[end - 8..end] != ZEROS[..8] {
            return end as u64;
        }
        end -= 8;
    }
    0
}

impl<R: ReadAt + ?Sized> Search<'_, R> {
    fn charge(&mut self, n: u64) -> std::result::Result<(), Attempt> {
        self.used = self.used.saturating_add(n);
        self.counts.verified = self.counts.verified.saturating_add(n);
        if self.used > self.limit {
            return Err(Attempt::OverBudget(corrupt(
                self.what,
                format!(
                    "finding the end of the log verified more than {BUDGET_FACTOR} times the \
                     file's length plus {BUDGET_CONST} bytes of meta and blobs: the bytes after \
                     the last record hold record-shaped data nested too deep to search"
                ),
            )));
        }
        Ok(())
    }

    /// Charge `n` bytes of reading, checking or merging `Index` parts.
    fn charge_parts(&mut self, n: u64) -> std::result::Result<(), Attempt> {
        self.parts_used = self.parts_used.saturating_add(n);
        #[cfg(test)]
        PARTS_CHARGED.with(|c| c.set(c.get().max(self.parts_used)));
        if self.parts_used > self.limit {
            return Err(Attempt::OverBudget(corrupt(
                self.what,
                format!(
                    "the parts the Index records of the log name cost more than {BUDGET_FACTOR} \
                     times the file's length plus {BUDGET_CONST} bytes to read, check and merge"
                ),
            )));
        }
        Ok(())
    }

    /// The record at `at`, if it checks, verified once per attempt.
    fn frame(&mut self, at: u64) -> std::result::Result<Option<Info>, Attempt> {
        if let Some(known) = self.frames.get(&at) {
            return Ok(*known);
        }
        let info = self.framed(at)?.map(|f| Info::of(&f));
        self.frames.insert(at, info);
        Ok(info)
    }

    /// Read and verify the record at `at`, charging its meta.
    fn framed(&mut self, at: u64) -> std::result::Result<Option<Framed>, Attempt> {
        let Some(frame) = read_frame(self.r, at, self.len).map_err(|e| read_err(self.what, e))?
        else {
            return Ok(None);
        };
        self.charge(frame.verified_len())?;
        frame.verify(self.r).map_err(|e| read_err(self.what, e))
    }

    /// The little-endian `u32` or `u64` (`n` = 4 or 8) at `at`, from the
    /// chunk the backward search holds, reading a new chunk that ends at
    /// the next multiple of 8 when it does not cover `at`.
    fn word(&mut self, at: u64, n: usize) -> std::result::Result<u64, Attempt> {
        let (lo, buf) = &self.chunk;
        let covered = at >= *lo && at + n as u64 <= lo + buf.len() as u64;
        if !covered {
            let hi = align8(at + n as u64).min(self.len);
            let lo = hi.saturating_sub(SEARCH_CHUNK).max(self.header_end.min(at));
            let mut buf = vec![0u8; (hi - lo) as usize];
            self.r
                .read_exact_at(&mut buf, lo)
                .map_err(|e| read_err(self.what, e))?;
            self.chunk = (lo, buf);
        }
        let (lo, buf) = &self.chunk;
        let i = (at - lo) as usize;
        let mut word = [0u8; 8];
        word[..n].copy_from_slice(&buf[i..i + n]);
        Ok(u64::from_le_bytes(word))
    }

    /// The last record that checks and ends at or before `search_end`
    /// (§4.2 step 2), or `None` when the search reaches the header.
    fn find_candidate(&mut self, search_end: u64) -> std::result::Result<Option<Info>, Attempt> {
        // Records end at multiples of 8, so a candidate's `end_sync`
        // occupies the 4 bytes before an aligned offset.
        let mut e = search_end - search_end % 8;
        while e >= self.header_end + TAIL_LEN {
            if self.word(e - 4, 4)? != u64::from(END_SYNC) {
                // Step over zeros at once: a writer keeps zeros after the
                // log (§10.1; §10.5 bounds them), and `end_sync`'s last
                // byte is not zero, so no candidate ends inside a run of
                // them.
                let (lo, buf) = &self.chunk;
                let next = lo + last_nonzero_end(&buf[..(e - lo) as usize]);
                if next < e {
                    e = next;
                    continue;
                }
            } else {
                let record_len = self.word(e - TAIL_LEN, 8)?;
                if let Some(start) = e.checked_sub(record_len) {
                    if record_len > 0 && start >= self.header_end {
                        // A start that checks but ends elsewhere is the
                        // candidate at its own end, not this one.
                        if let Some(info) = self.frame(start)? {
                            if info.end == e {
                                return Ok(Some(info));
                            }
                        }
                    }
                }
            }
            e -= 8;
        }
        Ok(None)
    }

    /// The record the forward read steps onto after `prev`: the record at
    /// its end, numbered one more, or the record after a lost sync marker.
    fn step(&mut self, prev: Info) -> std::result::Result<Option<Info>, Attempt> {
        if let Some(i) = self.next(prev.end, prev.number)? {
            return Ok(Some(i));
        }
        self.after_lost_marker(prev)
    }

    /// The record after a lost sync marker that follows `prev` (§2.4, "A
    /// lost sync marker"): `prev` is a `Commit` with an operation, nothing
    /// checks at its end, and the record `MARKER_LEN` bytes after its end
    /// checks, is numbered two more than `prev` and names `prev`'s index.
    /// The only record of `MARKER_LEN` bytes a writer writes after a
    /// `Commit` with an operation is a marker, which changes no state.
    /// `None` when any condition fails.
    fn after_lost_marker(&mut self, prev: Info) -> std::result::Result<Option<Info>, Attempt> {
        if prev.kind != Kind::Commit as u8 || self.frame(prev.end)?.is_some() {
            return Ok(None);
        }
        let (Some(at), Some(number)) =
            (prev.end.checked_add(MARKER_LEN), prev.number.checked_add(2))
        else {
            return Ok(None);
        };
        let Some(next) = self
            .frame(at)?
            .filter(|i| i.number == number && i.index_offset == prev.index_offset)
        else {
            return Ok(None);
        };
        let has_ops = match self.framed(prev.offset)? {
            Some(f) => matches!(decode(&f), Ok((Decoded::Commit(c), _)) if !c.ops.is_empty()),
            None => false,
        };
        if !has_ops {
            return Ok(None);
        }
        // The frame at `prev.end` may be cached from before a writer
        // appended the marker and `next`. A writer writes the marker
        // before the record after it, so a read now, after `next` checked,
        // finds the marker if it was written. Then the read is not past a
        // lost marker, and the walk stops at `prev`. The attempt goes on
        // as for any walk that stops there: it can return the log ending
        // at `prev`, or restart when it set `next` aside as a candidate.
        if self.framed(prev.end)?.is_some() {
            return Ok(None);
        }
        Ok(Some(next))
    }

    /// The record at `at` if it checks and is numbered one more than
    /// `prev` (§2.2, §4.2 step 4).
    fn next(&mut self, at: u64, prev: u64) -> std::result::Result<Option<Info>, Attempt> {
        self.counts.steps += 1;
        let Some(number) = prev.checked_add(1) else {
            return Ok(None);
        };
        Ok(self.frame(at)?.filter(|i| i.number == number))
    }

    /// Step 3: what the index at `at` is. When its meta does not decode,
    /// only its `Archive` section is decoded: if that names this file and
    /// `at`, it is this file's index and the decode error is kept for open
    /// to report; otherwise it is bytes inside a blob, set aside as another
    /// file's.
    fn anchor(&mut self, at: u64) -> std::result::Result<Anchor, Attempt> {
        if let Some(known) = self.anchors.get(&at) {
            return Ok(*known);
        }
        let anchor = match self.frame(at)? {
            Some(info) if info.kind == Kind::Index as u8 => match self.framed(at)? {
                Some(f) => match decode_or_fail(self.what, &f) {
                    Ok((Decoded::Index(i), _))
                        if i.catalog.file_uuid == self.file_uuid && i.offset == at =>
                    {
                        Anchor::Index(info)
                    }
                    Ok(_) => Anchor::OtherFile,
                    Err(e) => {
                        if archive_identity(&f.meta, f.space.as_deref())
                            == Some((self.file_uuid, at))
                        {
                            self.unreadable.insert(at, e);
                            Anchor::Unreadable
                        } else {
                            Anchor::OtherFile
                        }
                    }
                },
                None => Anchor::Absent,
            },
            _ => Anchor::Absent,
        };
        self.anchors.insert(at, anchor);
        Ok(anchor)
    }

    /// The forward read from `start`: the run holding it and its position
    /// there. The records after it on the run are the ones that check with
    /// consecutive numbers, each starting where the one before ends, up to
    /// the first that does not, except that the read steps over a lost sync
    /// marker ([`Search::step`]). Records already on a run are not stepped
    /// onto again.
    fn forward(&mut self, start: Info) -> std::result::Result<(usize, usize), Attempt> {
        if let Some(&(run, seq)) = self.on_run.get(&start.offset) {
            return Ok((run, (seq - self.runs[run].base) as usize));
        }
        let mut fresh = vec![start];
        let joined = loop {
            let prev = *fresh.last().expect("holds start");
            match self.step(prev)? {
                None => break None,
                Some(i) => match self.on_run.get(&i.offset) {
                    Some(&at) => break Some(at),
                    None => fresh.push(i),
                },
            }
        };
        match joined {
            // The read reached the first record of an earlier run, as the
            // read from an older index reaches a newer one: put the new
            // records in front of it.
            Some((run, seq)) if seq == self.runs[run].base => {
                let r = &mut self.runs[run];
                for info in fresh.into_iter().rev() {
                    r.base -= 1;
                    r.nodes.push_front(info);
                    self.on_run.insert(info.offset, (run, r.base));
                }
                Ok((run, 0))
            }
            // The read reached a record inside an earlier run. Two records
            // that check cannot end at one offset (the tail there gives the
            // record's length), so when both reads stepped onto it from the
            // record ending at its offset, the record before it on that run
            // is the last fresh one, which is not on a run. One read can
            // reach it across a lost sync marker and the other from a record
            // ending at its offset, in bytes holding records nested inside
            // other records' blobs. Copying the rest of the run keeps the
            // walk right.
            Some((run, seq)) => {
                let r = &self.runs[run];
                let rest: Vec<Info> = r
                    .nodes
                    .iter()
                    .skip((seq - r.base) as usize)
                    .copied()
                    .collect();
                Ok((self.new_run(fresh, rest), 0))
            }
            None => Ok((self.new_run(fresh, Vec::new()), 0)),
        }
    }

    /// A run of `fresh` followed by `rest`; only `fresh` is registered, as
    /// `rest` is on an earlier run.
    fn new_run(&mut self, fresh: Vec<Info>, rest: Vec<Info>) -> usize {
        let run = self.runs.len();
        for (seq, info) in fresh.iter().enumerate() {
            self.on_run.insert(info.offset, (run, seq as i64));
        }
        let mut nodes: VecDeque<Info> = fresh.into();
        nodes.extend(rest);
        self.runs.push(Run { nodes, base: 0 });
        run
    }

    /// Step 4: read forward from `index` towards the record at `target`.
    fn walk(&mut self, index: Info, target: u64) -> std::result::Result<Walk, Attempt> {
        let (run, _) = self.forward(index)?;
        // The run's records are in file order, each starting at or after
        // the end of the one before (a lost sync marker leaves a gap), and
        // `target` is not before `index`, so the first record ending past
        // `target` is the one the read meets it in, or lies after it when
        // `target` is in a gap: a candidate there is bytes inside a blob,
        // as for a read that passes it.
        let nodes = &self.runs[run].nodes;
        let k = nodes.partition_point(|n| n.end <= target);
        Ok(match nodes.get(k) {
            None => Walk::Stops,
            Some(n) if n.offset == target => Walk::Lands,
            Some(_) => Walk::Passes,
        })
    }

    /// Step 5: the records from `index` to the last one that checks with
    /// consecutive numbers.
    fn chain(&mut self, index: Info) -> std::result::Result<Vec<Info>, Attempt> {
        let (run, at) = self.forward(index)?;
        Ok(self.runs[run].nodes.iter().skip(at).copied().collect())
    }
}

/// A forward read of §4.2 step 4: records that check, numbered
/// consecutively, each starting where the one before ends, or after a lost
/// sync marker ([`Search::after_lost_marker`]). `base` is the
/// sequence number of `nodes[0]`; it falls as records are put in front.
struct Run {
    nodes: VecDeque<Info>,
    base: i64,
}

/// Whether a candidate that failed at step 3 or 4 is a later record of the
/// log that ends at `end` after the record numbered `last`, whose index is
/// at `index_at`, rather than bytes inside a torn final record (§4.2, "The
/// end of the log"). A later record of this log is numbered past `last + 1`
/// (the record at `end` would be `last + 1`, and it did not check) and names
/// either the log's own index or an index in the gap between `end` and
/// itself, which is where an index punched under the open lies.
fn continues_the_log(f: &Failed, end: u64, last: u64, index_at: u64) -> bool {
    let a = f.info.anchor();
    !f.other_file
        && f.info.offset >= end
        && last.checked_add(1).is_some_and(|n| f.info.number > n)
        && (a == index_at || (end <= a && a <= f.info.offset))
}

/// The decode error of the index of the first of `failed` whose index is
/// this file's and does not decode (`Anchor::Unreadable`).
fn unreadable_index<R: ReadAt + ?Sized>(s: &mut Search<'_, R>, failed: &[Failed]) -> Option<Error> {
    failed
        .iter()
        .find_map(|f| s.unreadable.remove(&f.info.anchor()))
}

/// Whether the log in `opened`, which ends before `len`, the length the
/// attempt read, ends where a record was being written when `len` was
/// read, or was written after it (§4.2 step 6): the bytes at its end, read
/// against the length now, are a head of a record that reaches past `len`.
/// The head of a record that ended at or before `len` can survive a punch
/// (§10.3 keeps the partial block at the start of a punched run), so a head
/// alone does not show that the record was being written; its length does.
/// The head's number and `index_offset` are not checked: a writer writes at
/// the log's end only the log's next record, and a punch writes nothing.
fn being_written<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    opened: &Opened,
    len: u64,
    now: u64,
) -> std::result::Result<bool, Attempt> {
    let at = opened.end;
    if at.checked_add(HEAD_LEN).is_none_or(|e| e > now) {
        return Ok(false);
    }
    let mut bytes = [0u8; HEAD_LEN as usize];
    match r.read_exact_at(&mut bytes, at) {
        Ok(()) => {}
        // A writer truncated the file below the head since the length was
        // read: not a record being written, so the open restarts.
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
        Err(e) => return Err(io_err(what, e).into()),
    }
    let Some(head) = Head::decode(&bytes) else {
        return Ok(false);
    };
    let Some(layout) = Layout::of(head.meta_len, head.body_len) else {
        return Ok(false);
    };
    Ok(at.checked_add(layout.record_len).is_none_or(|e| e > len))
}

/// Whether the record at the end of the log in `opened`, whose last record
/// is `last`, now checks whole inside the length the attempt read: its
/// frame, its meta and every blob, numbered one more than `last` (§4.2
/// step 6). The search found no record there that checked. A punch only
/// zeros bytes, and the writer writes at the log's end only the log's next
/// record, so a record that checks there now was written after the search
/// read those bytes, and the log the search read was the file's log then.
/// A punched record does not check: §10.3 punches only whole blocks, and
/// each lies in the meta, which its CRC covers, or in the body, whose blobs
/// theirs do. A search over its budget here gives `false`, so the open
/// restarts.
fn written_after<R: ReadAt + ?Sized>(
    s: &mut Search<'_, R>,
    opened: &Opened,
    last: &Info,
) -> std::result::Result<bool, Attempt> {
    if opened.end != last.end {
        return Ok(false);
    }
    let checked = (|| {
        let Some(f) = s.framed(last.end)? else {
            return Ok(false);
        };
        if f.head.number != last.number + 1 {
            return Ok(false);
        }
        match decode(&f) {
            Ok((Decoded::Commit(c), _)) => blobs_check(s, &f, &c),
            Ok(_) => Ok(true),
            Err(_) => Ok(false),
        }
    })();
    match checked {
        Err(Attempt::OverBudget(_)) => Ok(false),
        other => other,
    }
}

/// Read every blob of a commit's body and check its CRC (§2.4: the final
/// record may be torn inside its body with its tail intact).
fn blobs_check<R: ReadAt + ?Sized>(
    s: &mut Search<'_, R>,
    f: &Framed,
    commit: &CommitMeta,
) -> std::result::Result<bool, Attempt> {
    let mut blobs = Vec::new();
    for op in &commit.ops {
        visit_blobs(op, |b| blobs.push(b));
    }
    let mut buf = Vec::new();
    for b in blobs {
        s.charge(u64::from(b.len))?;
        buf.resize(b.len as usize, 0);
        s.r.read_exact_at(&mut buf, f.body_start() + b.offset)
            .map_err(|e| read_err(s.what, e))?;
        if crc32c::crc32c(&buf) != b.crc {
            return Ok(false);
        }
    }
    Ok(true)
}

fn decode_or_fail(what: &str, f: &Framed) -> Result<(Decoded, bool)> {
    decode(f).map_err(|e| match e {
        DecodeError::Malformed(m) | DecodeError::BlobOutside(m) => corrupt(
            what,
            format!("record {} at offset {}: {}", f.head.number, f.offset, m.0),
        ),
        DecodeError::Unsupported(feature) => Error::UnsupportedFeature {
            what: what.to_string(),
            feature,
        },
    })
}

/// The smallest block a writer punches: §10.3 punches whole blocks of a
/// power of two from this to [`PUNCH_BLOCK_MAX`] (`sys::block_size_os`).
pub(crate) const PUNCH_BLOCK_MIN: u64 = 512;

/// The largest block a writer punches.
pub(crate) const PUNCH_BLOCK_MAX: u64 = 1 << 20;

/// How many bytes `may_be_punched` reads at a time.
const PUNCH_SCAN_CHUNK: u64 = 64 << 10;

/// Whether the record `d`, which an attempt restarted on because it does
/// not check, could be one a writer punched, read against the length `now`
/// (§4.2, "Restarts"). §10.3 punches `[round_up(s, bs), round_down(e, bs))`
/// for a run of dead records `[s, e)` and a block size `bs` that is a power
/// of two from 512 bytes to 1 MiB. A record the punch reached, at `at` and
/// ending at `end`, has `s <= at` and `e >= end`, so one of these reads all
/// zeros:
///
/// - the 512-byte-aligned block holding its first byte, when that block
///   ends at or before `now`. Records start on 8-byte boundaries, so a
///   punch that ends inside the 40-byte head zeros `sync` and this block;
/// - a head of all zeros;
/// - the 512-byte-aligned block holding the last byte of its extent, from
///   its offset to the end its head gives, cut at `d.before`;
/// - all of `[round_up(at, bs), round_down(end, bs))`, for a punch that
///   covers neither end. These ranges nest as `bs` grows, so the function
///   reads only the one for the largest `bs` that leaves it non-empty. A
///   punch that starts inside the head keeps `sync` and zeros whole 8-byte
///   fields, so the end it gives still reaches the zeroed range.
///
/// The cut at `d.before` keeps a damaged length field from reaching the
/// zeros a writer keeps after its log (§10.1). Blocks and ranges are cut
/// at `now` rounded down to 512 bytes. A head that reaches past `now`, or a
/// read that meets the file's end, is read as punched: the length moved
/// below the record during the attempt.
///
/// Zeros inside a record that neither reach its first or last block nor
/// fill that range, such as rows holding runs of zeros shorter than the
/// range, do not make it read as punched. A long run of zeros in a row can
/// fill the range whatever the record's size or number of rows: with `bs`
/// unknown, a damaged record like that cannot be told from one a punch
/// reached.
fn may_be_punched<R: ReadAt + ?Sized>(r: &R, d: Damaged, now: u64) -> std::io::Result<bool> {
    const B: u64 = PUNCH_BLOCK_MIN;
    let Damaged { at, before } = d;
    let first = at / B * B;
    if first + B <= now && all_zero(r, first, first + B)? != Some(false) {
        return Ok(true);
    }
    if at.checked_add(HEAD_LEN).is_none_or(|e| e > now) {
        return Ok(true);
    }
    let mut bytes = [0u8; HEAD_LEN as usize];
    match r.read_exact_at(&mut bytes, at) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(true),
        Err(e) => return Err(e),
    }
    // A punch that zeros the head also zeros the block holding the first
    // byte, checked above. This covers a head whose damage zeroed it.
    if bytes.iter().all(|&b| b == 0) {
        return Ok(true);
    }
    let Some(head) = Head::decode(&bytes) else {
        return Ok(false);
    };
    let Some(layout) = Layout::of(head.meta_len, head.body_len) else {
        return Ok(false);
    };
    let end = at.saturating_add(layout.record_len).min(before);
    let lim = now / B * B;
    // The block holding the extent's last byte.
    if end > at {
        let last = (end - 1) / B * B;
        if last + B <= lim && all_zero(r, last, last + B)? != Some(false) {
            return Ok(true);
        }
    }
    // A punch that covers neither end of the extent zeros, for its block
    // size bs, all of [round_up(at, bs), round_down(end, bs)); that range
    // for the largest bs that leaves it non-empty lies inside every other.
    let mut bs: u64 = PUNCH_BLOCK_MAX;
    while bs >= B {
        let p = at.div_ceil(bs).saturating_mul(bs);
        let q = (end / bs * bs).min(lim);
        if p < q {
            return Ok(all_zero(r, p, q)?.unwrap_or(true));
        }
        bs /= 2;
    }
    Ok(false)
}

/// Whether `[from, to)` reads all zeros; `None` when a read met the file's
/// end.
fn all_zero<R: ReadAt + ?Sized>(r: &R, from: u64, to: u64) -> std::io::Result<Option<bool>> {
    let mut buf = Vec::new();
    let mut b = from;
    while b < to {
        let n = (to - b).min(PUNCH_SCAN_CHUNK);
        buf.resize(n as usize, 0);
        match r.read_exact_at(&mut buf, b) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        if buf.iter().any(|&x| x != 0) {
            return Ok(Some(false));
        }
        b += n;
    }
    Ok(Some(true))
}

/// One attempt at §4.2 steps 2 to 6. A `Corrupt` or `UnsupportedFeature`
/// it finds is reported if the file's length is still the length the
/// attempt read, or if the attempt before this one restarted on an equal
/// error (same variant and text; `prev` holds it). Otherwise the attempt
/// stores the error in `prev` and restarts. A punch under the open follows
/// a newer index and then a move of the file's length (§10.1), so the
/// length differs, and what
/// the attempt found may be what the punch left: an older index this build
/// cannot decode, now the newest that survives, or a record half read. The
/// next attempt reads a length that holds the newer index, and, unless that
/// index is punched under it in turn, finds a different log or a different
/// error; a file that is only appended to
/// gives the same error again. The search budget's `Corrupt`
/// (`Attempt::OverBudget`) is not subject to the equal-error rule: it is
/// reported only when the length has not changed, and restarts otherwise.
fn attempt<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    header_rec: &Framed,
    header: &HeaderMeta,
    counts: &mut Counts,
    prev: &mut Option<(std::mem::Discriminant<Error>, String)>,
) -> std::result::Result<Opened, Attempt> {
    let len = r.len_now().map_err(|e| io_err(what, e))?;
    let result = attempt_at(r, what, header_rec, header, counts, len);
    let last = prev.take();
    match result {
        Err(Attempt::Failed(e @ (Error::Corrupt { .. } | Error::UnsupportedFeature { .. }))) => {
            let now = r.len_now().map_err(|e| io_err(what, e))?;
            let key = (std::mem::discriminant(&e), e.to_string());
            if now == len || last.as_ref() == Some(&key) {
                Err(Attempt::Failed(e))
            } else {
                *prev = Some(key);
                Err(Attempt::Changed { len: now })
            }
        }
        // Not subject to the equal-error rule: a record still being
        // written can hold record-shaped bytes that exceed the budget on
        // every attempt while it grows.
        Err(Attempt::OverBudget(e)) => {
            let now = r.len_now().map_err(|e| io_err(what, e))?;
            if now == len {
                Err(Attempt::Failed(e))
            } else {
                Err(Attempt::Changed { len: now })
            }
        }
        Err(Attempt::Short(e, _)) => Err(Attempt::Short(e, len)),
        // A restart on a record that does not check counts towards open's
        // repeated-damaged-record rule unless the file's length changed during
        // the attempt and the record reads as one a punch could have left
        // (§4.2, "Restarts"). A writer punches a record only after a newer
        // index is in the file and the writer has then moved the length: past
        // every length it has had, or, at a writer's open, down by its truncate
        // of the tail (§8.1, §10.1). When the attempt read `len`, the newest
        // index ending at or before `len`, the records after it up to `len` and
        // the records its `LiveRecords` lists were not punched: punching any of
        // them needs a newer index and then a length other than `len`. So a
        // record this attempt found punched was punched after `len` was read,
        // after a move of the length that a read now sees, however many indexes
        // the writer wrote and punched during the open. A length that returned
        // to `len` (§4.2's residual cases) defeats this, as it does step 6. A
        // moved length alone does not show a punch, since a writer appending to
        // a file with a damaged record moves it too, so `may_be_punched` also
        // looks for the all-zero block a punch leaves.
        Err(
            restart @ Attempt::Restart {
                damaged: Some(d), ..
            },
        ) => {
            let now = r.len_now().map_err(|e| io_err(what, e))?;
            if now == len || !may_be_punched(r, d, now).map_err(|e| io_err(what, e))? {
                Err(restart)
            } else {
                Err(Attempt::Changed { len: now })
            }
        }
        other => other,
    }
}

fn attempt_at<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    header_rec: &Framed,
    header: &HeaderMeta,
    counts: &mut Counts,
    len: u64,
) -> std::result::Result<Opened, Attempt> {
    let mut s = Search {
        r,
        what,
        len,
        header_end: header_rec.end(),
        file_uuid: header.file_uuid,
        limit: search_budget(len),
        counts,
        used: 0,
        parts_used: 0,
        frames: HashMap::new(),
        anchors: HashMap::new(),
        unreadable: HashMap::new(),
        runs: Vec::new(),
        on_run: HashMap::new(),
        chunk: (0, Vec::new()),
    };
    let mut failed: Vec<Failed> = Vec::new();
    let mut search_end = len;
    loop {
        // Step 2.
        let Some(cand) = s.find_candidate(search_end)? else {
            // A candidate whose index is this file's and does not decode
            // reports that index's error (`attempt` restarts instead if the
            // file's length changed). Any other candidate that
            // failed may be a record of this log whose index was punched
            // under the open: start again.
            if let Some(e) = unreadable_index(&mut s, &failed) {
                return Err(e.into());
            }
            if let Some(f) = failed.first() {
                return Err(Attempt::Restart {
                    len,
                    last: f.info.offset,
                    damaged: None,
                });
            }
            return Err(corrupt(
                what,
                "no record after the header leads back to an index; a file a writer \
                 created always holds one",
            )
            .into());
        };
        search_end = cand.end - 8;
        // Step 3. A record's index lies before it; one that names an offset
        // at or after itself, or none, is record-shaped bytes inside a blob.
        let index_at = cand.anchor();
        if index_at < s.header_end
            || index_at > cand.offset
            || (cand.kind != Kind::Index as u8 && index_at == cand.offset)
        {
            continue;
        }
        let index = match s.anchor(index_at)? {
            Anchor::Index(info) => info,
            Anchor::Absent => {
                failed.push(Failed {
                    info: cand,
                    other_file: false,
                });
                continue;
            }
            Anchor::OtherFile => {
                failed.push(Failed {
                    info: cand,
                    other_file: true,
                });
                continue;
            }
            Anchor::Unreadable => {
                failed.push(Failed {
                    info: cand,
                    other_file: false,
                });
                continue;
            }
        };
        // Step 4.
        match s.walk(index, cand.offset)? {
            Walk::Lands => {}
            Walk::Passes => continue,
            Walk::Stops => {
                failed.push(Failed {
                    info: cand,
                    other_file: false,
                });
                continue;
            }
        }
        // Step 5: on past the candidate to the last record that checks.
        let chain = s.chain(index)?;
        let last = *chain.last().expect("holds the index");
        // A failed candidate after the end of this log is either inside a
        // torn final record, and the log ends here, or a later record of
        // this log beyond a record that no longer checks. A later record
        // whose index is this file's and does not decode reports that
        // index's error; any other restarts.
        let later: Vec<Failed> = failed
            .iter()
            .filter(|f| continues_the_log(f, last.end, last.number, index_at))
            .copied()
            .collect();
        if let Some(e) = unreadable_index(&mut s, &later) {
            return Err(e.into());
        }
        // The record at the end of the log, numbered one more than its last
        // record, is the one that does not check.
        if let Some(f) = later.first() {
            return Err(Attempt::Restart {
                len,
                last: f.info.offset,
                damaged: Some(Damaged {
                    at: last.end,
                    before: f.info.offset,
                }),
            });
        }
        let opened = build(&mut s, header, &chain, None)?;
        // §4.2 step 6. A writer punches records only after it has written
        // the index that made them dead and then moved the file's length
        // (§10.1), so a punch after this attempt read the length changes
        // it. Records punched before the
        // search read them leave a log that ends before that length and
        // checks, with nothing set aside. So a log that ends before the
        // length read, in a file whose length has since changed, restarts,
        // unless the bytes at its end are the head of a record reaching past
        // the length read: that record was being written when the length was
        // read, or the writer truncated back to the log's end after a failed
        // append and wrote it there. Either way the log read was the file's
        // log at some instant during the open. Also unless the record at
        // its end now checks whole, blobs included, numbered one more than
        // its last record: that record was written after the search read
        // the bytes there (see `written_after`).
        if opened.end != len {
            let now = r.len_now().map_err(|e| io_err(what, e))?;
            // The length changed during the attempt: a changed attempt.
            if now != len
                && !being_written(r, what, &opened, len, now)?
                && !written_after(&mut s, &opened, &last)?
            {
                return Err(Attempt::Changed { len: now });
            }
        }
        return Ok(opened);
    }
}

/// Read the parts `index`, the `Index` at `at`, names, and merge them into
/// its catalog or check them, as `how` says (FORMAT-v6-regions §R3.1, §R5
/// step 4), taking those already read from `cache`. Each body read, and
/// what `how` costs ([`parts::Use`]), is charged to the attempt's parts
/// budget.
fn resolve_parts<R: ReadAt + ?Sized>(
    s: &mut Search<'_, R>,
    index: &mut IndexMeta,
    at: u64,
    cache: &mut PartCache,
    how: parts::Use,
) -> std::result::Result<(), Attempt> {
    let r = s.r;
    let what = s.what;
    parts::resolve(r, index, cache, how, |n| s.charge_parts(n)).map_err(|e| match e {
        PartError::Stopped(a) => a,
        PartError::Io(e) => read_err(what, e),
        PartError::Damaged(m) => Attempt::Failed(corrupt(
            what,
            format!("the Index at log address {at:#x}: {m}"),
        )),
    })
}

/// Build the catalog from the index (`chain[0]`) and the records after it.
/// In a region file, `parts` holds the parts read so far, and the index's
/// parts are merged into its catalog.
fn build<R: ReadAt + ?Sized>(
    s: &mut Search<'_, R>,
    header: &HeaderMeta,
    chain: &[Info],
    parts: Option<&mut PartCache>,
) -> std::result::Result<Opened, Attempt> {
    let what = s.what;
    let len = s.len;
    let last = chain.last().expect("holds the index").offset;
    let restart = |damaged: Option<Damaged>| Attempt::Restart { len, last, damaged };
    let mut records = Vec::with_capacity(chain.len());
    let mut decoded = Vec::with_capacity(chain.len());
    for (i, info) in chain.iter().enumerate() {
        let f = match s.framed(info.offset)? {
            Some(f) if Info::of(&f) == *info => f,
            // The walk framed this record in this attempt, reading the same
            // length, so a frame that differs or no longer checks means a
            // writer changed the bytes since. A writer whose append failed
            // truncates it away and writes its next record at the same
            // offset with the same number, which can be another kind (a
            // sync marker where an `Index` was) or longer than the length
            // this attempt read. The record is not damaged and the file
            // changed, so the attempt is a changed one, and the restart
            // limit reports `Evicted`.
            _ => return Err(Attempt::Changed { len }),
        };
        match decode(&f) {
            Ok(d) => decoded.push(d),
            // §2.2: not a valid record. As the last record it is the end of
            // the log, as a torn body is (§2.4).
            Err(DecodeError::BlobOutside(_)) if i > 0 && i == chain.len() - 1 => break,
            Err(_) => return Err(decode_or_fail(what, &f).expect_err("decode failed").into()),
        }
        records.push(f);
    }
    // §2.4: only the final record's blobs need checking before its meta is
    // used. A failure is the end of the log.
    if decoded.len() > 1 && decoded.len() == chain.len() {
        let last = records.len() - 1;
        if let (Decoded::Commit(c), _) = &decoded[last] {
            if !blobs_check(s, &records[last], c)? {
                decoded.pop();
                records.pop();
            }
        }
    }
    let mut decoded = decoded.into_iter();
    // `chain[0]` is the walk's index, and the frame read above matched its
    // kind, so this holds an `Index`. Restart rather than panic if not.
    let Some((Decoded::Index(mut index), index_skipped)) = decoded.next() else {
        return Err(restart(None));
    };
    let index_rec = &records[0];
    if let Some(cache) = parts {
        resolve_parts(s, &mut index, index_rec.offset, cache, parts::Use::Merge)?;
    }
    let mut catalog = index.catalog.clone();
    catalog.skipped_unknown |= index_skipped;
    if let Some(at) = rebuild_live(s, &index, &mut catalog, index_rec.offset)? {
        // A record the index lists no longer checks: punched after a newer
        // index was written (§10.3), or damaged. §4.2 step 4 starts again.
        return Err(restart(Some(Damaged {
            at,
            before: index_rec.offset,
        })));
    }
    check_live(&index, &catalog).map_err(|m| corrupt(what, m.0))?;

    for (f, (d, skipped)) in records[1..].iter().zip(decoded) {
        catalog.skipped_unknown |= skipped;
        match d {
            Decoded::Commit(c) => catalog
                .apply_commit(f.offset, f.body_start(), &c.ops)
                .map_err(|e| {
                    corrupt(
                        what,
                        format!("record {} at offset {}: {e}", f.head.number, f.offset),
                    )
                })?,
            Decoded::Header(_) | Decoded::Index(_) => {
                return Err(corrupt(
                    what,
                    format!(
                        "record {} after the newest index is a {}",
                        f.head.number,
                        if f.head.kind == Kind::Header as u8 {
                            "header"
                        } else {
                            "second index"
                        }
                    ),
                )
                .into());
            }
            Decoded::Closed { .. } | Decoded::Superseded { .. } | Decoded::Unknown => {}
        }
    }
    let last = records.last().expect("holds the index");
    let since = &records[1..];
    // A record that starts past the end of the one before follows a lost
    // sync marker (the forward read steps over nothing else).
    let lost_markers = records
        .windows(2)
        .filter(|w| w[1].offset != w[0].end())
        .map(|w| w[0].end())
        .collect();
    Ok(Opened {
        header: header.clone(),
        header_extra: false,
        catalog,
        newest_index: index_rec.offset,
        newest_index_len: index_rec.layout.record_len,
        end: last.end(),
        last_number: last.head.number,
        last_kind: last.head.kind,
        last_tail: last.tail(),
        since_index_records: since.len() as u64,
        since_index_bytes: since.iter().map(|f| f.layout.record_len).sum(),
        lost_markers,
        len: s.len,
        regions: None,
    })
}

/// Rebuild the live rows from the metas of the `LiveRecords` entries, by
/// §5.1's rule applied to each stream's floor, reset and carry.
/// `Ok(Some(offset))` names a listed record that does not check.
///
/// This reads each listed record's meta, not its body (§4.2 step 5). A
/// listed record whose meta does not decode makes the open `Corrupt`.
fn rebuild_live<R: ReadAt + ?Sized>(
    s: &mut Search<'_, R>,
    index: &IndexMeta,
    catalog: &mut Catalog,
    index_at: u64,
) -> std::result::Result<Option<u64>, Attempt> {
    let what = s.what;
    let listed: &BTreeSet<u64> = &index.live_records;
    for &at in listed {
        if at >= index_at {
            return Err(corrupt(
                what,
                format!("LiveRecords names offset {at}, not before the index at {index_at}"),
            )
            .into());
        }
        let Some(f) = s.framed(at)? else {
            return Ok(Some(at));
        };
        let Decoded::Commit(c) = decode_or_fail(what, &f)?.0 else {
            return Err(corrupt(
                what,
                format!(
                    "LiveRecords names record {} at {at}, not a commit",
                    f.head.number
                ),
            )
            .into());
        };
        for op in &c.ops {
            let (source_id, rows): (u32, Vec<(u32, i64, i64, super::codec::Blob)>) = match op {
                Op::WalRows { source_id, rows } => (
                    *source_id,
                    rows.iter()
                        .map(|r| (r.stream_id, r.ts, r.wall_offset, r.row))
                        .collect(),
                ),
                Op::CarryRows {
                    source_id,
                    stream_id,
                    rows,
                    ..
                } => (
                    *source_id,
                    rows.iter()
                        .map(|r| (*stream_id, r.ts, r.wall_offset, r.row))
                        .collect(),
                ),
                _ => continue,
            };
            for (stream_id, ts, wall_offset, row) in rows {
                let Some(stream) = catalog
                    .sources
                    .get_mut(&source_id)
                    .and_then(|s| s.streams.get_mut(&stream_id))
                else {
                    return Err(corrupt(
                        what,
                        format!(
                            "record at {at} holds a row of stream {stream_id} of source \
                             {source_id}, which the index does not hold"
                        ),
                    )
                    .into());
                };
                if !stream.admits(at, ts) {
                    continue;
                }
                let live = LiveRow {
                    record: at,
                    wall_offset,
                    row: row.at(f.body_start()),
                };
                if stream.live.insert(ts, live).is_some() {
                    return Err(corrupt(
                        what,
                        format!("two live rows at ts {ts} on stream {stream_id}"),
                    )
                    .into());
                }
            }
        }
    }
    Ok(None)
}

/// The error of an attempt that did not finish, as an [`Error`]: the
/// region open (FORMAT-v6-regions §R5) decides whether to restart by its
/// header vector, not by what the attempt found.
fn attempt_error(what: &str, a: Attempt) -> Error {
    match a {
        Attempt::Failed(e) | Attempt::OverBudget(e) | Attempt::Short(e, _) => e,
        Attempt::Restart {
            damaged: Some(d), ..
        } => damaged_record(what, d.at),
        Attempt::Restart { last, .. } => corrupt(
            what,
            format!("the log does not check up to the record at log address {last:#x}"),
        ),
        Attempt::Changed { .. } => corrupt(what, "a record of the log changed during the open"),
    }
}

fn region_search<'a, R: ReadAt + ?Sized>(
    r: &'a R,
    what: &'a str,
    file_uuid: FileId,
    limit: u64,
    file_len: u64,
    counts: &'a mut Counts,
) -> Search<'a, R> {
    Search {
        r,
        what,
        len: limit,
        header_end: 0,
        file_uuid,
        limit: search_budget(file_len),
        counts,
        used: 0,
        parts_used: 0,
        frames: HashMap::new(),
        anchors: HashMap::new(),
        unreadable: HashMap::new(),
        runs: Vec::new(),
        on_run: HashMap::new(),
        chunk: (0, Vec::new()),
    }
}

/// Read a head region's log and build the catalog (FORMAT-v6-regions
/// §R2.4, §R5 step 4). `r` reads at log addresses
/// ([`super::region::Mapped`]); the log starts at the `Index` at
/// `index_at` and is read forward, each record checking under the region
/// with consecutive numbers and §2.4's lost-marker rule, up to `limit`.
/// `end` says where the log must end ([`LogEnd`]). An `Index` inside
/// the log is part of it; the catalog is built from the last one, as a
/// linear file's from its newest. `file_len` sizes the search budget.
/// The parts every `Index` of the log names are read once each and kept in
/// `parts` (§R3.1). Those of the `Index` the catalog is built from are
/// merged into it; those of an earlier `Index` are checked as a merge
/// would check them ([`parts::check`]). A body `parts` already holds,
/// read under the nonce the space now holds for its region, is not read
/// again.
#[allow(clippy::too_many_arguments)]
pub(crate) fn region_log<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    header: &HeaderMeta,
    index_at: u64,
    limit: u64,
    end: LogEnd,
    file_len: u64,
    counts: &mut Counts,
    parts: &mut PartCache,
) -> Result<Opened> {
    let mut s = region_search(r, what, header.file_uuid, limit, file_len, counts);
    let run = (|| -> std::result::Result<Opened, Attempt> {
        let first = match s.anchor(index_at)? {
            Anchor::Index(i) => i,
            Anchor::Unreadable => {
                return Err(Attempt::Failed(
                    s.unreadable
                        .remove(&index_at)
                        .expect("kept for an unreadable index"),
                ))
            }
            Anchor::Absent | Anchor::OtherFile => {
                return Err(Attempt::Failed(corrupt(
                    what,
                    format!("the Index at log address {index_at:#x} does not check"),
                )))
            }
        };
        // Every record of a head region names the newest `Index` in the
        // region by its file offset, an `Index` itself included (§R2.3).
        let file_of = |a: u64| r.space().and_then(|sp| sp.to_file(a)).map(|(_, o)| o);
        let names = |i: &Info, index: u64| -> std::result::Result<(), Attempt> {
            if file_of(index) == Some(i.index_offset) {
                return Ok(());
            }
            Err(Attempt::Failed(corrupt(
                what,
                format!(
                    "record {} at log address {:#x} names the index at file offset {}, not the \
                     newest index of its region, at log address {index:#x}",
                    i.number, i.offset, i.index_offset
                ),
            )))
        };
        names(&first, first.offset)?;
        let mut chain = vec![first];
        let mut newest = 0;
        while let Some(next) = s.step(*chain.last().expect("holds the index"))? {
            let index = if next.kind == Kind::Index as u8 {
                next.offset
            } else {
                chain[newest].offset
            };
            names(&next, index)?;
            if next.kind == Kind::Index as u8 {
                match s.anchor(next.offset)? {
                    Anchor::Index(_) => newest = chain.len(),
                    Anchor::Unreadable => {
                        return Err(Attempt::Failed(
                            s.unreadable
                                .remove(&next.offset)
                                .expect("kept for an unreadable index"),
                        ))
                    }
                    Anchor::Absent | Anchor::OtherFile => {
                        return Err(Attempt::Failed(corrupt(
                            what,
                            format!(
                                "record {} at log address {:#x} is an Index of another file",
                                next.number, next.offset
                            ),
                        )))
                    }
                }
            }
            chain.push(next);
        }
        // §R5 step 4: the parts of every `Index` of the log are read, those
        // of an `Index` a later one replaces included. A later `Index`
        // replaces this one's catalog, so its parts are checked and not
        // merged. An `Index` whose `parts_check_key` equals that of one
        // checked already checks the same way, and is not checked again;
        // `checked` holds each distinct key once, and a key is no larger
        // than its meta, so it is no larger than the metas of the log.
        let mut checked: HashSet<Vec<u8>> = HashSet::new();
        for info in chain[..newest]
            .iter()
            .filter(|i| i.kind == Kind::Index as u8)
        {
            let Some(f) = s.framed(info.offset)? else {
                return Err(Attempt::Changed { len: s.len });
            };
            if let (Decoded::Index(mut i), _) = decode_or_fail(what, &f)? {
                if i.parts.is_empty() {
                    continue;
                }
                let key = crate::archive::v6::index::parts_check_key(&i);
                if checked.contains(&key) {
                    continue;
                }
                resolve_parts(&mut s, &mut i, info.offset, parts, parts::Use::Check)?;
                checked.insert(key);
            }
        }
        let mut opened = build(&mut s, header, &chain[newest..], Some(parts))?;
        // §R5 step 5 for a commit's references: a `MoveBlobs` after the
        // newest `Index` can name a cold region the header vector does not
        // hold (`Space::move_to_addr`), harmless while the segment it moved
        // is dropped later in the log, and damage while it is live.
        if let Some(space) = r.space() {
            if let Some(m) = moved_out_of_space(&opened.catalog, space) {
                return Err(Attempt::Failed(corrupt(what, m)));
            }
        }
        let seq = super::region::seq_of(index_at);
        match end {
            LogEnd::Open => {}
            LogEnd::PrevEnd { successor } if opened.end != limit => {
                return Err(Attempt::Failed(corrupt(
                    what,
                    format!(
                        "the log of region seq {seq} ends at log address {:#x}, not at the \
                         prev_end {limit:#x} that head region seq {successor} names",
                        opened.end
                    ),
                )));
            }
            LogEnd::PrevEnd { .. } => {}
            LogEnd::Cut if opened.end == limit => {}
            LogEnd::Cut if cut_after_lost_marker(r, what, header, &opened, limit)? => {
                // Reported as the forward read reports a marker it steps
                // over: the offset where the lost marker starts.
                opened.lost_markers.push(opened.end);
            }
            LogEnd::Cut => {
                return Err(Attempt::Failed(corrupt(
                    what,
                    format!(
                        "the log of region seq {seq}, cut at log address {limit:#x}, ends at \
                         log address {:#x}",
                        opened.end
                    ),
                )));
            }
        }
        Ok(opened)
    })();
    run.map_err(|a| attempt_error(what, a))
}

/// Where a head region's log, read up to a bound `limit`, must end
/// (FORMAT-v6-regions §R2.4, §R8.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogEnd {
    /// The newest head region, with no cut in it: at the first span that
    /// does not check, or at `limit`.
    Open,
    /// A head region that is not the newest, read to the `prev_end` that
    /// head region seq `successor` names: exactly at `limit`.
    PrevEnd { successor: u64 },
    /// A cut at a record boundary a reader read, `limit`: at the cut,
    /// or [`MARKER_LEN`] bytes before it when those bytes are a lost
    /// marker after the log's last record, which the record at the cut
    /// shows ([`cut_after_lost_marker`]). The forward read cannot step
    /// over that marker: the record after it lies at the cut, outside the
    /// log it reads. The marker is listed in [`Opened::lost_markers`].
    Cut,
}

/// Whether the log `opened`, read up to a cut at a record boundary a
/// reader read, `cut`, ends [`MARKER_LEN`] bytes before the cut at a
/// lost marker (§2.4, "A lost sync marker"; FORMAT-v6-regions §R8.1): it
/// ends exactly
/// [`MARKER_LEN`] bytes before `cut`, nothing checks at its end, and its
/// last record and the record at the cut, read up to the end of the
/// region, are the two sides of a lost marker ([`is_lost_marker`]). `r`
/// reads at log addresses.
fn cut_after_lost_marker<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    header: &HeaderMeta,
    opened: &Opened,
    cut: u64,
) -> std::result::Result<bool, Attempt> {
    let Some(region_bytes) = header.region_bytes else {
        return Ok(false);
    };
    if opened.end.checked_add(MARKER_LEN) != Some(cut) {
        return Ok(false);
    }
    let region_end = super::region::addr(super::region::seq_of(opened.end), region_bytes);
    let read = |at: u64| match read_framed(r, at, region_end) {
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        f => f.map_err(|e| read_err(what, e)),
    };
    if read(opened.end)?.is_some() {
        return Ok(false);
    }
    let Some(next) = read(cut)? else {
        return Ok(false);
    };
    let Some(prev) = record_ending_at(r, opened.end).map_err(|e| read_err(what, e))? else {
        return Ok(false);
    };
    let lost = is_lost_marker(&prev, &next);
    #[cfg(test)]
    if lost {
        CUT_AT_LOST_MARKER.with(|n| n.set(n.get() + 1));
    }
    Ok(lost)
}

#[cfg(test)]
thread_local! {
    /// How many cut logs, on this thread, ended at a lost marker before
    /// the cut ([`cut_after_lost_marker`]).
    static CUT_AT_LOST_MARKER: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Take the count of cut logs that ended at a lost marker before the cut,
/// on this thread, since the last call.
#[cfg(all(test, feature = "write"))]
pub(crate) fn take_cut_at_lost_marker() -> u64 {
    CUT_AT_LOST_MARKER.with(|n| n.replace(0))
}

/// A segment blob of `catalog` that lies in a region `space` does not
/// hold, described; `None` when every one lies in a region it holds. Only
/// a `MoveBlobs` gives a segment such a blob: an `Index` that names one is
/// refused as it is decoded, and a commit's own blobs lie in its record.
pub(crate) fn moved_out_of_space(
    catalog: &Catalog,
    space: &super::region::Space,
) -> Option<String> {
    for (source_id, source) in &catalog.sources {
        for (stream_id, stream) in &source.streams {
            for (seq, seg) in &stream.segments {
                for r in std::iter::once(seg.data).chain(seg.index) {
                    let region = super::region::seq_of(r.offset);
                    if space.region(region).is_none() {
                        return Some(format!(
                            "segment {seq} of stream {stream_id} of source {source_id} is \
                             read from region seq {region}, which no region in use holds"
                        ));
                    }
                }
            }
        }
    }
    None
}

/// The records of a head region's log, read forward from its first
/// `Index` at `index_at` as [`region_log`] reads them, without building a
/// catalog: for `verify`, over a region that is not the base, whose
/// indexes may name items in regions freed since. Every `Commit` must
/// decode; an `Index` is framed and not decoded. Returns where the log
/// ends and the lost markers the read stepped over.
pub(crate) fn region_records<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    file_uuid: FileId,
    index_at: u64,
    limit: u64,
    file_len: u64,
    counts: &mut Counts,
) -> Result<(u64, Vec<u64>)> {
    let mut s = region_search(r, what, file_uuid, limit, file_len, counts);
    let run = (|| -> std::result::Result<(u64, Vec<u64>), Attempt> {
        let Some(first) = s.frame(index_at)?.filter(|i| i.kind == Kind::Index as u8) else {
            return Err(Attempt::Failed(corrupt(
                what,
                format!("the Index at log address {index_at:#x} does not check"),
            )));
        };
        let mut prev = first;
        let mut lost = Vec::new();
        while let Some(next) = s.step(prev)? {
            if next.offset != prev.end {
                lost.push(prev.end);
            }
            if next.kind == Kind::Commit as u8 {
                if let Some(f) = s.framed(next.offset)? {
                    decode_or_fail(what, &f)?;
                }
            }
            prev = next;
        }
        Ok((prev.end, lost))
    })();
    run.map_err(|a| attempt_error(what, a))
}

/// Whether any 8-aligned record from `from` up to `limit` checks under its
/// region with a `number` in `numbers` (FORMAT-v6-regions §R5 step 3): the
/// search of a head region whose first `Index` does not check. `r` reads
/// at log addresses.
#[allow(clippy::too_many_arguments)]
pub(crate) fn region_holds_a_record<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    file_uuid: FileId,
    from: u64,
    limit: u64,
    numbers: std::ops::RangeInclusive<u64>,
    file_len: u64,
    counts: &mut Counts,
) -> Result<bool> {
    const CHUNK: u64 = 1 << 20;
    let mut s = region_search(r, what, file_uuid, limit, file_len, counts);
    let mut at = from;
    let mut buf = Vec::new();
    while at < limit {
        let n = (limit - at).min(CHUNK);
        buf.resize(n as usize, 0);
        r.read_exact_at(&mut buf, at).map_err(|e| io_err(what, e))?;
        for i in (0..n as usize).step_by(8) {
            if buf.get(i..i + 4) != Some(&super::record::SYNC.to_le_bytes()[..]) {
                continue;
            }
            match s.framed(at + i as u64) {
                Ok(Some(f)) if numbers.contains(&f.head.number) => return Ok(true),
                Ok(_) => {}
                Err(a) => return Err(attempt_error(what, a)),
            }
        }
        at += n;
    }
    Ok(false)
}

/// [`may_be_punched`] for the record at `at` that ends at or before
/// `before`, for tests.
#[cfg(test)]
pub(crate) fn may_be_punched_at<R: ReadAt + ?Sized>(
    r: &R,
    at: u64,
    before: u64,
    now: u64,
) -> std::io::Result<bool> {
    may_be_punched(r, Damaged { at, before }, now)
}

/// Every operation of every commit from the header forward, in file order,
/// for tests that check the order a writer committed them in.
#[cfg(test)]
pub(crate) fn ops_from_start(
    bytes: &[u8],
) -> Vec<crate::archive::v6::ops::Op<crate::archive::v6::codec::Blob>> {
    let len = bytes.len() as u64;
    let (header_rec, _, _) = read_header(bytes, "scan").unwrap();
    let mut at = header_rec.end();
    let mut ops = Vec::new();
    while let Some(f) = read_framed(bytes, at, len).unwrap() {
        if let (Decoded::Commit(c), _) = decode(&f).unwrap() {
            ops.extend(c.ops);
        }
        at = f.end();
    }
    ops
}

/// Build the catalog by applying every record from the header forward, for
/// tests that compare it with [`open`]'s. Only valid on a file nothing has
/// punched. Each index met on the way must equal the catalog it follows.
#[cfg(test)]
pub(crate) fn scan_from_start(bytes: &[u8]) -> Catalog {
    let len = bytes.len() as u64;
    let (header_rec, header, _) = read_header(bytes, "scan").unwrap();
    let mut catalog = Catalog::new(header.file_uuid);
    let mut at = header_rec.end();
    let mut number = 1;
    while let Some(f) = read_framed(bytes, at, len)
        .unwrap()
        .filter(|f| f.head.number == number)
    {
        let (d, _) = decode(&f).unwrap();
        match d {
            Decoded::Commit(c) => {
                let blobs_ok = c.ops.iter().all(|op| {
                    let mut ok = true;
                    visit_blobs(op, |b| {
                        let at = (f.body_start() + b.offset) as usize;
                        ok &= crc32c::crc32c(&bytes[at..at + b.len as usize]) == b.crc;
                    });
                    ok
                });
                if !blobs_ok {
                    break;
                }
                catalog
                    .apply_commit(f.offset, f.body_start(), &c.ops)
                    .unwrap();
            }
            Decoded::Index(i) => {
                let mut bare = catalog.clone();
                for st in bare
                    .sources
                    .values_mut()
                    .flat_map(|s| s.streams.values_mut())
                {
                    st.live.clear();
                }
                assert_eq!(
                    i.catalog, bare,
                    "index {} differs from the scan",
                    f.head.number
                );
                assert_eq!(i.live_records, catalog.live_records());
                assert_eq!(i.offset, f.offset);
                check_live(&i, &catalog).unwrap();
            }
            _ => {}
        }
        at = f.end();
        number += 1;
    }
    catalog
}
