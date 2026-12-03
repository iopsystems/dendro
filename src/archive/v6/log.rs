//! Finding the log and building the catalog: FORMAT-v6.md §2.4 and §4.2.
//!
//! The log is the newest index record and the records after it. [`open`]
//! finds the last valid record from the end of the file, takes the index it
//! names, reads forward from that index, and builds the catalog from the
//! index and the commits after it. Nothing scans the file from the start:
//! records before the newest index may be punched.

use std::collections::BTreeSet;

use super::catalog::{Catalog, LiveRow};
use super::codec::{FileId, Get, Malformed};
use super::index::{check_live, decode_index, IndexError, IndexMeta};
use super::io::ReadAt;
use super::ops::{decode_commit, CommitError, CommitMeta, Op};
use super::record::{
    align8, read_framed, Framed, Head, HeaderMeta, Kind, Layout, END_SYNC, FORMAT_VERSION,
    HEADER_OFFSET, HEAD_LEN, MAGIC, MUST_UNDERSTAND, TAIL_LEN,
};
use crate::error::{Error, Result};

/// The backward search reads this much per step (§4.2 step 2).
const SEARCH_CHUNK: u64 = 4 << 20;

/// How many times open starts again from the end of the file when the file
/// changed under it (§4.2 step 4).
const RESTARTS: usize = 3;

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
    /// The meta does not hold its kind's layout, or a blob lies outside the
    /// body: by §2.2, not a valid record.
    Invalid(Malformed),
    /// A feature this build does not implement.
    Unsupported(String),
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
    let invalid = DecodeError::Invalid;
    match kind {
        Kind::Header => {
            let (h, extra) = HeaderMeta::decode(&f.meta).map_err(invalid)?;
            Ok((Decoded::Header(h), extra))
        }
        Kind::Commit => match decode_commit(&f.meta, f.head.body_len) {
            Ok(c) => {
                let skipped = c.skipped;
                Ok((Decoded::Commit(c), skipped))
            }
            Err(CommitError::Malformed(m)) => Err(invalid(m)),
            Err(CommitError::MustUnderstand(code)) => Err(DecodeError::Unsupported(format!(
                "operation code {code:#x}"
            ))),
        },
        Kind::Index => {
            if f.head.body_len != 0 {
                return Err(invalid(Malformed("an index record has a body".into())));
            }
            match decode_index(&f.meta) {
                Ok(i) => {
                    let skipped = i.catalog.skipped_unknown;
                    Ok((Decoded::Index(Box::new(i)), skipped))
                }
                Err(IndexError::Malformed(m)) => Err(invalid(m)),
                Err(IndexError::MustUnderstand(code)) => {
                    Err(DecodeError::Unsupported(format!("index section {code:#x}")))
                }
            }
        }
        Kind::Closed => {
            let mut g = Get::new(&f.meta);
            let finished = g.bool("finished").map_err(invalid)?;
            Ok((Decoded::Closed { finished }, g.remaining() != 0))
        }
        Kind::Superseded => {
            let mut g = Get::new(&f.meta);
            let new_file_uuid = g.fileid("new_file_uuid").map_err(invalid)?;
            Ok((Decoded::Superseded { new_file_uuid }, g.remaining() != 0))
        }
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
    /// The records after the newest index: how many, and their bytes.
    pub(crate) since_index_records: u64,
    pub(crate) since_index_bytes: u64,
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

/// Why one attempt at §4.2 did not finish.
enum Attempt {
    /// The file changed under the open (step 4): start again from the end.
    /// Carries the file's length and the candidate's offset, which open
    /// compares between attempts.
    Restart {
        len: u64,
        last: u64,
    },
    Failed(Error),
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
    if f.head.uses_unknown_feature() {
        return Err(Error::UnsupportedFeature {
            what: what.to_string(),
            feature: format!("header flags {:#x}", f.head.flags),
        });
    }
    // The version first: a later version's header may not have this
    // layout after it.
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
    if f.meta.get(2..4).is_some_and(|r| r != [0, 0]) {
        return Err(Error::UnsupportedFeature {
            what: what.to_string(),
            feature: "a non-zero reserved field in the header".into(),
        });
    }
    let (header, extra) =
        HeaderMeta::decode(&f.meta).map_err(|m| corrupt(what, format!("header: {}", m.0)))?;
    Ok((f, header, extra))
}

/// Open the log in `r` (§4.2) and build its catalog. `what` names the file
/// in errors.
pub(crate) fn open<R: ReadAt + ?Sized>(r: &R, what: &str) -> Result<Opened> {
    let (header_rec, header, header_extra) = read_header(r, what)?;
    let mut seen: Vec<(u64, u64)> = Vec::new();
    loop {
        match attempt(r, what, &header_rec, &header) {
            Ok(mut opened) => {
                opened.header_extra = header_extra;
                return Ok(opened);
            }
            Err(Attempt::Failed(e)) => return Err(e),
            Err(Attempt::Restart { len, last }) => {
                seen.push((len, last));
                if seen.len() > RESTARTS {
                    let n = seen.len();
                    if seen[n - 1] != seen[n - 2] {
                        return Err(Error::Evicted {
                            what: what.to_string(),
                        });
                    }
                    // The network-filesystem reopen of §4.2 belongs to the
                    // stage that opens by path for readers; this layer reads
                    // through the handle it was given.
                    return Err(corrupt(
                        what,
                        format!(
                            "the newest index, or a record between it and the last record \
                             (at {last}), does not check"
                        ),
                    ));
                }
            }
        }
    }
}

/// Open the archive at `path` for reading (§8.2): read-only, with no lock,
/// no write and no sidecar, so it never blocks a writer and needs no write
/// access to the directory.
pub(crate) fn open_path(path: &std::path::Path) -> Result<Opened> {
    let what = path.display().to_string();
    let file = std::fs::File::open(path)
        .map_err(|e| Error::Message(format!("failed to open {what}: {e}")))?;
    open(&file, &what)
}

/// Find the last valid record that ends at or before `search_end` and after
/// the header (§4.2 step 2). Returns `None` when the search reaches the
/// header.
fn find_candidate<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    len: u64,
    header_end: u64,
    search_end: u64,
    tried: &mut BTreeSet<u64>,
) -> Result<Option<Framed>> {
    let end_sync = END_SYNC.to_le_bytes();
    // Records end at multiples of 8, so a candidate's `end_sync` occupies
    // the 4 bytes before an aligned offset.
    let mut hi = search_end - search_end % 8;
    while hi > header_end {
        let lo = hi.saturating_sub(SEARCH_CHUNK).max(header_end);
        let lo = align8(lo).min(hi);
        let mut buf = vec![0u8; (hi - lo) as usize];
        r.read_exact_at(&mut buf, lo).map_err(|e| io_err(what, e))?;
        let mut e = hi;
        while e >= lo + 8 && e > header_end {
            let at = (e - lo) as usize;
            if buf[at - 4..at] == end_sync && e - header_end >= TAIL_LEN {
                let mut len_bytes = [0u8; 8];
                r.read_exact_at(&mut len_bytes, e - TAIL_LEN)
                    .map_err(|e| io_err(what, e))?;
                let record_len = u64::from_le_bytes(len_bytes);
                // A start already found invalid is not read again: hostile
                // bytes can point many `end_sync`s at one large fake head.
                if let Some(start) = e.checked_sub(record_len) {
                    // Only an invalid start is remembered: a valid record
                    // whose end is not `e` is still the candidate at its
                    // own end.
                    if record_len > 0 && start >= header_end && !tried.contains(&start) {
                        match read_framed(r, start, len).map_err(|e| io_err(what, e))? {
                            Some(f) if !meta_holds_its_layout(&f) => {
                                tried.insert(start);
                            }
                            Some(f) if f.end() == e => return Ok(Some(f)),
                            Some(_) => {}
                            None => {
                                tried.insert(start);
                            }
                        }
                    }
                }
            }
            e -= 8;
        }
        hi = lo;
    }
    Ok(None)
}

/// Read the record at `offset` and require it to be valid and numbered one
/// more than `prev` (§2.2). A record whose meta does not hold its kind's
/// layout, or names a blob outside its body, is not valid (§2.2), so a
/// forward read treats it as the end of the log, as it does a torn record.
fn read_next<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    offset: u64,
    len: u64,
    prev: u64,
) -> Result<Option<Framed>> {
    let Some(number) = prev.checked_add(1) else {
        return Ok(None);
    };
    let f = read_framed(r, offset, len).map_err(|e| io_err(what, e))?;
    Ok(f.filter(|f| f.head.number == number && meta_holds_its_layout(f)))
}

/// The rest of §2.2's validity after the framing: the meta holds its kind's
/// layout and every blob lies inside the body. A feature this build does
/// not implement is not invalid; it is refused when the record is used.
fn meta_holds_its_layout(f: &Framed) -> bool {
    !matches!(decode(f), Err(DecodeError::Invalid(_)))
}

/// Whether the bytes at `at` begin a record head whose declared extent
/// reaches past `beyond` and past the end of the file: an append cut off by
/// a crash, whose body may hold record-shaped bytes. The head is not
/// covered by a checksum until the meta is whole, so a complete record with
/// a damaged length can look the same; the caller also requires that the
/// candidate does not continue the log after `at`.
fn torn_record_spans<R: ReadAt + ?Sized>(r: &R, at: u64, len: u64, beyond: u64) -> bool {
    let mut head = [0u8; HEAD_LEN as usize];
    if at.checked_add(HEAD_LEN).is_none_or(|e| e > len) || r.read_exact_at(&mut head, at).is_err() {
        return false;
    }
    Head::decode(&head)
        .and_then(|h| Layout::of(h.meta_len, h.body_len))
        .and_then(|l| at.checked_add(l.record_len))
        .is_some_and(|end| end > beyond && end > len)
}

/// Read every blob of a commit's body and check its CRC (§2.4: the final
/// record may be torn inside its body with its tail intact).
fn blobs_check<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    f: &Framed,
    commit: &CommitMeta,
) -> Result<bool> {
    let mut blobs = Vec::new();
    for op in &commit.ops {
        visit_blobs(op, |b| blobs.push(b));
    }
    let mut buf = Vec::new();
    for b in blobs {
        buf.resize(b.len as usize, 0);
        r.read_exact_at(&mut buf, f.body_start() + b.offset)
            .map_err(|e| io_err(what, e))?;
        if crc32c::crc32c(&buf) != b.crc {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Call `f` on every blob an operation names.
pub(crate) fn visit_blobs(op: &Op<super::codec::Blob>, mut f: impl FnMut(super::codec::Blob)) {
    match op {
        Op::WalRows { rows, .. } => rows.iter().for_each(|r| f(r.row)),
        Op::CarryRows { rows, .. } => rows.iter().for_each(|r| f(r.row)),
        Op::Segment(s) => {
            f(s.data);
            s.index.iter().for_each(|&i| f(i));
        }
        Op::SegmentIndex { index, .. } => index.iter().for_each(|&i| f(i)),
        Op::CallerRows { rows, .. } => rows.iter().for_each(|r| f(r.1)),
        Op::PutDocument(d) => d.content.iter().for_each(|c| f(c.1)),
        _ => {}
    }
}

fn decode_or_fail(what: &str, f: &Framed) -> Result<(Decoded, bool)> {
    decode(f).map_err(|e| match e {
        DecodeError::Invalid(m) => corrupt(
            what,
            format!("record {} at offset {}: {}", f.head.number, f.offset, m.0),
        ),
        DecodeError::Unsupported(feature) => Error::UnsupportedFeature {
            what: what.to_string(),
            feature,
        },
    })
}

fn attempt<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    header_rec: &Framed,
    header: &HeaderMeta,
) -> std::result::Result<Opened, Attempt> {
    let len = r.len_now().map_err(|e| io_err(what, e))?;
    let header_end = header_rec.end();
    let mut search_end = len;
    let mut tried = BTreeSet::new();
    'search: loop {
        // Step 2.
        let Some(cand) = find_candidate(r, what, len, header_end, search_end, &mut tried)? else {
            return Err(corrupt(
                what,
                "no record after the header leads back to an index; a file a writer \
                 created always holds one",
            )
            .into());
        };
        // Step 3. A record's index lies before it; one that names an offset
        // at or after itself, or none, is record-shaped bytes inside a blob.
        let is_index = cand.head.kind == Kind::Index as u8;
        let index_at = if is_index {
            cand.offset
        } else {
            cand.head.index_offset
        };
        if index_at < header_end || index_at > cand.offset || (!is_index && index_at == cand.offset)
        {
            search_end = cand.end() - 8;
            continue 'search;
        }
        let restart = Attempt::Restart {
            len,
            last: cand.offset,
        };
        let index_rec = match read_framed(r, index_at, len).map_err(|e| io_err(what, e))? {
            Some(f) if f.head.kind == Kind::Index as u8 => f,
            _ => return Err(restart),
        };
        // Step 4: forward from the index to the candidate.
        let mut records = vec![index_rec];
        loop {
            let prev = records.last().expect("holds the index");
            if prev.offset == cand.offset {
                break;
            }
            let at = prev.end();
            if at > cand.offset {
                // Passed the candidate without landing on it: the candidate
                // is inside a valid record's blob. On an unchanging file the
                // search finds the containing record first, because it ends
                // later; this is reached when the file grew during the open.
                search_end = cand.end() - 8;
                continue 'search;
            }
            match read_next(r, what, at, len, prev.head.number)? {
                Some(f) => records.push(f),
                // A record cut off by the end of the file, whose body holds
                // a record-shaped candidate: the log ends before it. §4.2
                // does not name this case; restarting would fail the same way
                // on every attempt and leave the file unopenable by the
                // writer that must truncate it. A candidate that names this
                // index and a number past the missing record's is a later
                // record of this log, so the gap is damage, never a torn
                // append, and open restarts and reports it.
                None if torn_record_spans(r, at, len, cand.offset)
                    && !(cand.head.index_offset == index_at
                        && cand.head.number > prev.head.number.saturating_add(1)) =>
                {
                    search_end = at;
                    continue 'search;
                }
                None => return Err(restart),
            }
        }
        // Step 5: on past the candidate to the last record that checks.
        loop {
            let prev = records.last().expect("holds the index");
            match read_next(r, what, prev.end(), len, prev.head.number)? {
                Some(f) => records.push(f),
                None => break,
            }
        }
        return build(r, what, header, records, len);
    }
}

/// Build the catalog from the index (`records[0]`) and the records after it.
fn build<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    header: &HeaderMeta,
    records: Vec<Framed>,
    len: u64,
) -> std::result::Result<Opened, Attempt> {
    let mut decoded = Vec::with_capacity(records.len());
    for f in &records {
        decoded.push(decode_or_fail(what, f)?);
    }
    // §2.4: only the final record's blobs need checking before its meta is
    // used. A failure is the end of the log.
    if decoded.len() > 1 {
        let last = records.len() - 1;
        if let (Decoded::Commit(c), _) = &decoded[last] {
            if !blobs_check(r, what, &records[last], c)? {
                decoded.pop();
            }
        }
    }
    let records = &records[..decoded.len()];
    let mut decoded = decoded.into_iter();
    let (Decoded::Index(index), index_skipped) = decoded.next().expect("holds the index") else {
        unreachable!("records[0] is the index record");
    };
    let index_rec = &records[0];
    if index.catalog.file_uuid != header.file_uuid {
        return Err(corrupt(what, "the newest index names another file's file_uuid").into());
    }
    let mut catalog = index.catalog.clone();
    catalog.skipped_unknown |= index_skipped;
    if !rebuild_live(r, what, &index, &mut catalog, index_rec.offset, len)? {
        // A record the index lists no longer checks: punched after a newer
        // index was written (§10.3), or damaged. §4.2 step 4 starts again.
        return Err(Attempt::Restart {
            len,
            last: records.last().expect("holds the index").offset,
        });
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
    let since: Vec<_> = records[1..].iter().collect();
    Ok(Opened {
        header: header.clone(),
        header_extra: false,
        catalog,
        newest_index: index_rec.offset,
        newest_index_len: index_rec.layout.record_len,
        end: last.end(),
        last_number: last.head.number,
        last_kind: last.head.kind,
        since_index_records: since.len() as u64,
        since_index_bytes: since.iter().map(|f| f.layout.record_len).sum(),
    })
}

/// Rebuild the live rows from the metas of the `LiveRecords` entries, by
/// §5.1's rule applied to each stream's floor, reset and carry. `Ok(false)`
/// when a listed record does not check.
///
/// This reads each listed record's meta, not its body. §4.1's `Streams.live`
/// lets a reader answer `live_wal_span` without these reads; building the
/// rows at open keeps one representation of liveness for the writer and the
/// reader until the read path needs the lazier form.
fn rebuild_live<R: ReadAt + ?Sized>(
    r: &R,
    what: &str,
    index: &IndexMeta,
    catalog: &mut Catalog,
    index_at: u64,
    len: u64,
) -> Result<bool> {
    let listed: &BTreeSet<u64> = &index.live_records;
    for &at in listed {
        if at >= index_at {
            return Err(corrupt(
                what,
                format!("LiveRecords names offset {at}, not before the index at {index_at}"),
            ));
        }
        let Some(f) = read_framed(r, at, len).map_err(|e| io_err(what, e))? else {
            return Ok(false);
        };
        let Decoded::Commit(c) = decode_or_fail(what, &f)?.0 else {
            return Err(corrupt(
                what,
                format!(
                    "LiveRecords names record {} at {at}, not a commit",
                    f.head.number
                ),
            ));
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
                    ));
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
                    ));
                }
            }
        }
    }
    Ok(true)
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
    while let Some(f) = read_next(bytes, "scan", at, len, number - 1).unwrap() {
        let (d, _) = decode(&f).unwrap();
        match d {
            Decoded::Commit(c) => {
                if !blobs_check(bytes, "scan", &f, &c).unwrap() {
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
                check_live(&i, &catalog).unwrap();
            }
            _ => {}
        }
        at = f.end();
        number += 1;
    }
    catalog
}
