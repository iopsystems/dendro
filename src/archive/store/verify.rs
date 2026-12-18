//! [`Archive::verify`] on v6 (FORMAT-v6.md §12.5).

use std::collections::BTreeMap;

use super::super::types::*;
use super::super::v6::catalog::Catalog;
use super::super::v6::codec::Ref;
use super::super::v6::io::{Capped, ReadAt};
use super::super::v6::log;
use super::super::v6::record::{Kind, HEADER_OFFSET};
use super::super::v6::space::Gap;
use super::{listed, read_ref, run_rows, Archive};
use crate::error::{Error, Result};

/// Every blob the catalog names that a read can return, with what it is.
fn live_blobs(c: &Catalog) -> Vec<(String, Ref)> {
    let mut out = Vec::new();
    for (id, s) in &c.sources {
        for st in s.streams.values() {
            for (seq, g) in &st.segments {
                out.push((
                    format!("source {id}, stream {}, segment {seq}", st.name),
                    g.data,
                ));
                if let Some(i) = g.index {
                    out.push((
                        format!("source {id}, stream {}, segment {seq}'s index", st.name),
                        i,
                    ));
                }
            }
            for (ts, r) in &st.live {
                out.push((
                    format!("source {id}, stream {}, live row {ts}", st.name),
                    r.row,
                ));
            }
        }
    }
    for (i, d) in c.documents.iter().enumerate() {
        if let Some((_, body)) = &d.content {
            out.push((format!("document revision {}", i + 1), *body));
        }
    }
    out
}

/// The rules of §5.2 and §5.1 that the catalog must hold.
fn catalog_problems(c: &Catalog, problems: &mut Vec<Problem>) {
    let mut by_uuid: BTreeMap<&str, Vec<i64>> = BTreeMap::new();
    for (&id, s) in &c.sources {
        by_uuid.entry(&s.uuid).or_default().push(i64::from(id));
        for st in s.streams.values() {
            let mut prev: Option<(u64, i64)> = None;
            for (&seq, g) in &st.segments {
                let mut bad = Vec::new();
                if g.first_ts > g.last_ts {
                    bad.push(format!(
                        "spans [{}, {}], which runs backwards",
                        g.first_ts, g.last_ts
                    ));
                }
                if g.rows == 0 {
                    bad.push("claims no rows; such a segment should not exist".to_string());
                }
                if let Some((pseq, plast)) = prev {
                    if g.first_ts <= plast {
                        bad.push(format!(
                            "starts at {}, not after segment {pseq}'s last row at {plast}",
                            g.first_ts
                        ));
                    }
                }
                prev = Some((seq, g.last_ts));
                for detail in bad {
                    problems.push(Problem::Segment {
                        source_id: i64::from(id),
                        stream: st.name.clone(),
                        seq,
                        detail,
                    });
                }
            }
            let unreadable = st
                .live
                .keys()
                .filter(|&&ts| st.wal_floor.is_some_and(|f| ts <= f))
                .count();
            if unreadable > 0 {
                problems.push(Problem::UnreadableWalRows {
                    source_id: i64::from(id),
                    stream: st.name.clone(),
                    rows: unreadable,
                });
            }
        }
    }
    for (uuid, source_ids) in by_uuid {
        if source_ids.len() > 1 {
            problems.push(Problem::DuplicateUuid {
                uuid: uuid.to_string(),
                source_ids,
            });
        }
    }
}

/// `Depth::Full`'s walk (FORMAT-v6.md §12.5): every record from the header
/// forward to the end of the log that is not punched must check and
/// decode, and each must be numbered one more than the record before it
/// unless a punched range lies between them. A range between two records
/// that does not frame is accepted as punched only when it holds at least
/// one whole block (the filesystem's, as the writer punched them) and every
/// whole block in it is a hole the filesystem reports or reads as zeros:
/// a punch frees whole blocks (§10.3), and only the partial blocks at the
/// range's two ends keep the bytes of the records a punch cut. Damage that
/// leaves a nonzero byte in a whole block of such a range is reported; a
/// damaged record whose whole blocks all read as zeros cannot be told from
/// a punched one and passes. A range that is a lost sync marker
/// ([`log::is_lost_marker`]) is reported as `LostSyncMarker`, not as damage.
fn scan_records<R: ReadAt + ?Sized>(r: &R, end: u64, problems: &mut Vec<Problem>) {
    let walked = match super::super::v6::space::walk(r, HEADER_OFFSET, end) {
        Ok(w) => w,
        Err(e) => {
            problems.push(Problem::Corrupt(format!("reading the records: {e}")));
            return;
        }
    };
    let block = r.block_size();
    for g in &walked.gaps {
        // A lost sync marker: the records on both sides check, and the
        // gap is a marker's length. Quick reports the ones after the newest
        // index; this finds those before it too.
        let i = walked.records.partition_point(|f| f.offset < g.hi);
        if let (Some(prev), Some(next)) = (
            i.checked_sub(1).and_then(|p| walked.records.get(p)),
            walked.records.get(i),
        ) {
            if prev.end() == g.lo && next.offset == g.hi && log::is_lost_marker(prev, next) {
                let p = Problem::LostSyncMarker { offset: g.lo };
                if !problems.contains(&p) {
                    problems.push(p);
                }
                continue;
            }
        }
        if g.hi >= end || !punched(r, g, block) {
            problems.push(Problem::Corrupt(format!(
                "the bytes from offset {} to {}, before the end of the log at {end}, are not \
                 a record and not punched",
                g.lo, g.hi
            )));
            return;
        }
    }
    let mut prev: Option<(u64, u64)> = None;
    for f in &walked.records {
        let at = f.offset;
        match prev {
            None => {
                if at != HEADER_OFFSET || f.head.kind != Kind::Header as u8 {
                    problems.push(Problem::Corrupt(
                        "the record after the magic is not a header".into(),
                    ));
                }
            }
            Some((end_of_prev, number)) => {
                if end_of_prev == at && f.head.number != number + 1 {
                    problems.push(Problem::Corrupt(format!(
                        "record at offset {at} is numbered {}, after record {number}",
                        f.head.number
                    )));
                }
            }
        }
        if let Err(e) = log::decode(f) {
            problems.push(Problem::Corrupt(format!(
                "record {} at offset {at} does not decode: {e:?}",
                f.head.number
            )));
        }
        prev = Some((f.end(), f.head.number));
    }
}

/// Whether `g` reads as a punched range: at least one whole `block`, and
/// every whole block either in a hole part or all zeros.
fn punched<R: ReadAt + ?Sized>(r: &R, g: &Gap, block: u64) -> bool {
    let lo = g.lo.next_multiple_of(block);
    let hi = g.hi / block * block;
    if lo >= hi {
        return false;
    }
    g.parts
        .iter()
        .filter(|&&(_, _, hole)| !hole)
        .all(|&(a, b, _)| {
            let (a, b) = (a.max(lo), b.min(hi));
            a >= b || reads_zeros(r, a, b)
        })
}

/// Whether `[lo, hi)` reads as zeros.
fn reads_zeros<R: ReadAt + ?Sized>(r: &R, lo: u64, hi: u64) -> bool {
    const CHUNK: u64 = 1 << 20;
    let mut buf = vec![0u8; CHUNK.min(hi - lo) as usize];
    let mut at = lo;
    while at < hi {
        let n = (hi - at).min(CHUNK) as usize;
        if r.read_exact_at(&mut buf[..n], at).is_err() || buf[..n].iter().any(|&b| b != 0) {
            return false;
        }
        at += n as u64;
    }
    true
}

/// How many times [`verify`] re-reads a view a writer punched under before
/// it reports [`Error::Evicted`].
const TRIES: u32 = 3;

/// [`verify_view`], re-checked as reads are (FORMAT-v6.md §12.3): a writer
/// in another handle punches the records an index stops listing, so a view
/// older than the file's newest index can name bytes that are gone. When
/// the view has problems and a fresh open finds an index past the view's
/// end, the view is refreshed and verified again. The same problems in two
/// views in a row are reported: they are damage, not a punch. Inside
/// [`read_snapshot`](Archive::read_snapshot), whose view cannot move, and
/// after [`TRIES`] views with differing problems, the result is
/// [`Error::Evicted`]. Problems in a view the file has not moved past are
/// reported, and so are problems that are all `LostSyncMarker`.
pub(super) fn verify(db: &Archive, depth: Depth) -> Result<Report> {
    let mut tries = 0;
    let mut previous: Option<Vec<Problem>> = None;
    loop {
        let report = verify_view(db, depth)?;
        // A punch since the view cannot make a lost sync marker appear (it
        // zeros whole blocks, so the records around the gap would not
        // check), so lost markers alone do not call for a newer view.
        if report
            .problems
            .iter()
            .all(|p| matches!(p, Problem::LostSyncMarker { .. }))
            || previous.as_ref() == Some(&report.problems)
            || !db.index_past_view()?
        {
            return Ok(report);
        }
        previous = Some(report.problems);
        tries += 1;
        if db.pinned.get() > 0 || tries == TRIES {
            return Err(Error::Evicted {
                what: db.what.clone(),
            });
        }
    }
}

fn verify_view(db: &Archive, depth: Depth) -> Result<Report> {
    db.refresh()?;
    let state = db.state.borrow();
    if let super::State::Reader { io, view } = &*state {
        if view.regions.is_some() {
            return regions::verify_view(db, io, view, &state, depth);
        }
    }
    // Read only the bytes of the handle's view. A writer in another handle
    // can append after the refresh above (or after a `read_snapshot`'s), and
    // an open of the whole file would then build a newer catalog than the
    // one the handle holds.
    let mapped = state.bytes();
    let capped = Capped {
        inner: &mapped,
        end: state.end(),
    };
    let bytes: &dyn ReadAt = &capped;
    let last = state.last_record();
    let mut problems = Vec::new();
    // Quick: the log from the newest index to the end checks, frame and
    // meta, and builds the catalog the handle holds.
    let opened = match log::open(bytes, &db.what) {
        Ok(o) => Some(o),
        Err(e @ (Error::Corrupt { .. } | Error::UnsupportedFeature { .. })) => {
            problems.push(Problem::Corrupt(e.to_string()));
            None
        }
        Err(e) => return Err(e),
    };
    let catalog = state.catalog();
    if let Some(o) = &opened {
        problems.extend(
            o.lost_markers
                .iter()
                .map(|&offset| Problem::LostSyncMarker { offset }),
        );
        if &o.catalog != catalog {
            problems.push(Problem::Corrupt(
                "the catalog built from the file differs from the handle's view".into(),
            ));
        }
    }
    let end = opened
        .as_ref()
        .map_or_else(|| bytes.len_now().unwrap_or(0), |o| o.end);
    // Every reference falls inside the log.
    for (what, r) in live_blobs(catalog) {
        if r.offset < HEADER_OFFSET || r.offset.saturating_add(u64::from(r.len)) > end {
            problems.push(Problem::Corrupt(format!(
                "{what} at offset {} runs past the end of the log at {end}",
                r.offset
            )));
        }
    }
    catalog_problems(catalog, &mut problems);
    // Both depths: every blob a read can return matches its CRC.
    for (what, r) in live_blobs(catalog) {
        match read_ref(bytes, r) {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => problems.push(Problem::Corrupt(format!(
                "{what} at offset {} does not match its CRC",
                r.offset
            ))),
            Err(e) => return Err(super::read_failed(&db.what, e)),
        }
    }
    for (id, s) in &catalog.sources {
        for (name, n) in &s.caller {
            for run in &n.runs {
                match run_rows(bytes, last, &db.what, run) {
                    Ok(rows) => {
                        for (ts, r) in rows {
                            if run.reads(ts) && !matches!(read_ref(bytes, r), Ok(Ok(_))) {
                                problems.push(Problem::Corrupt(format!(
                                    "source {id}, caller row {name} at {ts} does not match \
                                     its CRC"
                                )));
                            }
                        }
                    }
                    Err(e) => problems.push(Problem::Corrupt(e.to_string())),
                }
            }
        }
    }
    if depth == Depth::Full {
        scan_records(bytes, end, &mut problems);
    }
    Ok(report(catalog, problems))
}

/// The report of a catalog with `problems`.
fn report(catalog: &Catalog, problems: Vec<Problem>) -> Report {
    let streams = catalog
        .sources
        .values()
        .flat_map(|s| s.streams.values())
        .filter(|st| listed(st))
        .count();
    let segments = catalog
        .sources
        .values()
        .flat_map(|s| s.streams.values())
        .map(|st| st.segments.len())
        .sum();
    let wal_rows = catalog
        .sources
        .values()
        .flat_map(|s| s.streams.values())
        .map(|st| st.live.len())
        .sum();
    Report {
        sources: catalog.sources.len(),
        streams,
        segments,
        wal_rows,
        problems,
    }
}

/// The blobs and caller rows a read can return, each read through `bytes`
/// and checked against its CRC.
fn read_problems<R: ReadAt + ?Sized>(
    db: &Archive,
    bytes: &R,
    last: Option<super::LastRecord>,
    catalog: &Catalog,
    problems: &mut Vec<Problem>,
) -> Result<()> {
    for (what, r) in live_blobs(catalog) {
        match read_ref(bytes, r) {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => problems.push(Problem::Corrupt(format!(
                "{what} at offset {} does not match its CRC",
                r.offset
            ))),
            Err(e) => return Err(super::read_failed(&db.what, e)),
        }
    }
    for (id, s) in &catalog.sources {
        for (name, n) in &s.caller {
            for run in &n.runs {
                match run_rows(bytes, last, &db.what, run) {
                    Ok(rows) => {
                        for (ts, r) in rows {
                            if run.reads(ts) && !matches!(read_ref(bytes, r), Ok(Ok(_))) {
                                problems.push(Problem::Corrupt(format!(
                                    "source {id}, caller row {name} at {ts} does not match \
                                     its CRC"
                                )));
                            }
                        }
                    }
                    Err(e @ Error::Evicted { .. }) => return Err(e),
                    Err(e) => problems.push(Problem::Corrupt(e.to_string())),
                }
            }
        }
    }
    Ok(())
}

mod regions;
