//! The copy-forward of a v4 or v5 archive to v6 (FORMAT-v6.md §14.2,
//! §14.3), reached four ways: [`Archive::open`] into an unlinked temporary
//! file ([`open_path`]), `ArchiveMut::open` and `Writer::open` in place
//! ([`in_place`]), [`Archive::open_bytes`] in memory ([`open_bytes`]), and
//! `rewrite::copy_forward` to a named destination ([`to_path`]).
//!
//! Every one reads the source in one SQLite read transaction, writes the
//! snapshot layout (one `Commit` per 64 MiB of blobs, then an `Index` and
//! `Closed`), and, in the same transaction, compares the copy with the
//! source before the copy is used.

// On wasm32 there is no filesystem: only `open_bytes` converts, and the
// file paths below are compiled for their types alone.
#![cfg_attr(all(target_family = "wasm", target_os = "unknown"), allow(dead_code))]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use super::sqlite;
use super::store::{mint_uuid, Archive};
use super::types::{Revision, SourceRow};
use super::v6::fault::Faults;
use super::v6::ops::{halve_rows, op_lens, AddSource, Op, PutDocument, SegmentOp, WalRowOp};
use super::v6::writer::regions::{commit_record_len, RowOps};
use super::v6::writer::LogWriter;
use crate::error::{Error, Result};

mod cache;
pub(crate) mod hooks;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod in_place;
mod source;
mod temp;
#[cfg(test)]
mod tests;

pub use cache::clear_conversion_cache;
#[cfg(feature = "test-support")]
pub use hooks::test_hooks;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) use in_place::in_place;

/// The in-place conversion, which has no filesystem to run on here.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) fn in_place(
    path: &Path,
    _v: i64,
    _faults: Faults,
    _layout: super::v6::writer::LayoutChoice,
) -> Result<Option<LogWriter>> {
    Err(Error::Message(format!(
        "{}: converting a v4 or v5 archive in place needs a filesystem",
        path.display()
    )))
}

/// The most blob bytes one commit of a copy holds, unless one blob is
/// larger (§10.6 step 2).
const BATCH_BYTES: usize = 64 << 20;

/// Commits ops in batches of about [`BATCH_BYTES`] of blobs; into a region
/// file, in commits as long as the head region each starts in has room
/// for, so that head regions fill in order (FORMAT-v6-regions §R9).
struct Batcher<'a> {
    w: &'a mut LogWriter,
    ops: Vec<Op<Vec<u8>>>,
    bytes: usize,
    /// Into a region file: the meta and body lengths of the ops pushed so
    /// far, and the longest record the commit may be.
    room: Option<(u64, u64, u64)>,
}

impl Batcher<'_> {
    fn push(&mut self, mut op: Op<Vec<u8>>, bytes: usize) -> Result<()> {
        if self.w.region_room().is_some() {
            let (m, b) = op_lens(&op);
            if let Some((meta, body, room)) = self.room {
                if !self.ops.is_empty() && commit_record_len(meta + m, body + b) > room {
                    self.flush()?;
                }
            }
            if self.ops.is_empty() {
                let room = self.w.region_batch_room(m, b).expect("a region file");
                if commit_record_len(4 + m, b) > room {
                    // A row operation too long for the room beside a large
                    // `Index` is halved, since its rows may each fit.
                    op = match halve_rows(op) {
                        Ok((first, rest)) => {
                            self.push(first, bytes / 2)?;
                            return self.push(rest, bytes - bytes / 2);
                        }
                        Err(op) => op,
                    };
                }
                self.room = Some((4, 0, room));
            }
            if let Some((meta, body, _)) = &mut self.room {
                *meta += m;
                *body += b;
            }
        } else if !self.ops.is_empty() && self.bytes + bytes > BATCH_BYTES {
            self.flush()?;
        }
        self.bytes += bytes;
        self.ops.push(op);
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if !self.ops.is_empty() {
            self.w.commit(&self.ops)?;
            self.ops.clear();
            self.bytes = 0;
        }
        Ok(())
    }
}

/// Which v6 source id each v4 or v5 source got, in the source's id order.
/// v6 ids are assigned from 1 without gaps (FORMAT-v6.md §3.1), so a file
/// whose ids have no gaps keeps them.
type Ids = Vec<(i64, u32)>;

/// One stream's caller indexes by segment `seq`.
type Indexes = BTreeMap<u64, Option<Vec<u8>>>;

fn differs(what: &str, detail: impl std::fmt::Display) -> Error {
    Error::Message(format!(
        "copying {what} forward to v6: the copy differs from the source: {detail}"
    ))
}

/// Write every source, stream, segment, live row, caller row, clock
/// observation, bound and document of `src` into `w`, inside the caller's
/// read transaction. `on_segment` runs after each segment is committed
/// to the batch.
fn copy(src: &sqlite::Archive, w: &mut LogWriter, mut on_segment: impl FnMut()) -> Result<Ids> {
    let sources = src.read_sources()?;
    let mut ids = Ids::new();
    let regions = w.region_room().is_some();
    let mut b = Batcher {
        w,
        ops: Vec::new(),
        bytes: 0,
        room: None,
    };
    let mut streams_of: Vec<Vec<String>> = Vec::new();
    let mut seen = HashSet::new();
    for (i, s) in sources.iter().enumerate() {
        let id = u32::try_from(i + 1)
            .map_err(|_| Error::Message("more sources than a v6 archive holds".into()))?;
        ids.push((s.id, id));
        let (uuid, origin) = match &s.uuid {
            // A file written before the `UNIQUE` index `sources_by_uuid`
            // can repeat a uuid (FORMAT.md §3.1). The first source with it
            // keeps it; a later one gets a fresh uuid, with the repeated
            // one as its origin unless it has an origin of its own, as
            // `rewrite::copy_sources_into_as_copies` keeps a copy
            // (FORMAT-v6.md §14.3).
            Some(u) if !seen.insert(u.as_str()) => (
                mint_uuid()?,
                Some(s.origin.clone().unwrap_or_else(|| u.clone())),
            ),
            Some(u) => (u.clone(), s.origin.clone()),
            // A copy mints a uuid for a source from before the column
            // (FORMAT-v6.md §14.3).
            None => (mint_uuid()?, s.origin.clone()),
        };
        let heartbeat = s
            .heartbeat
            .map(|h| {
                u64::try_from(h).map_err(|_| {
                    Error::Message(format!("source {} has a negative heartbeat {h}", s.id))
                })
            })
            .transpose()?;
        b.push(
            Op::AddSource(AddSource {
                source_id: id,
                uuid,
                origin,
                labels: s.meta.labels.clone(),
                metadata: s.meta.metadata.clone(),
                clock_anchor_wall_ns: s.meta.clock_anchor_wall_ns,
                complete: s.complete,
                heartbeat,
                heartbeat_interval_ns: s.heartbeat_interval_ns,
            }),
            0,
        )?;
        let streams = src.export_streams(s.id)?;
        for (j, name) in streams.iter().enumerate() {
            b.push(
                Op::DefineStream {
                    source_id: id,
                    stream_id: stream_id(j)?,
                    name: name.clone(),
                },
                0,
            )?;
        }
        for (ts, offset_ns) in src.read_clock_offsets(s.id)? {
            b.push(
                Op::ClockOffset {
                    source_id: id,
                    ts,
                    offset_ns,
                },
                0,
            )?;
        }
        for (kind, name, ts) in src.export_bounds(s.id)? {
            let kind = u8::try_from(kind)
                .map_err(|_| Error::Message(format!("source {}: bound kind {kind}", s.id)))?;
            b.push(
                Op::Bound {
                    source_id: id,
                    kind,
                    name,
                    ts,
                },
                0,
            )?;
        }
        // Live rows before segments, as a dense copy orders them (§11.2).
        for (j, name) in streams.iter().enumerate() {
            let live = src.live_wal(s.id, name)?;
            if live.is_empty() {
                continue;
            }
            let stid = stream_id(j)?;
            let mut ops = RowOps::new(regions);
            let mut groups = Vec::new();
            for r in live {
                let n = r.row.len();
                let op = WalRowOp {
                    stream_id: stid,
                    ts: r.ts,
                    wall_offset: r.wall_offset,
                    row: r.row,
                };
                groups.extend(ops.add(op, n));
            }
            groups.extend(ops.finish());
            for (rows, n) in groups {
                b.push(
                    Op::WalRows {
                        source_id: id,
                        rows,
                    },
                    n,
                )?;
            }
        }
        for name in src.caller_row_streams(s.id)? {
            let mut ops = RowOps::new(regions);
            let mut groups = Vec::new();
            for r in src.read_caller_rows(s.id, &name, i64::MIN, i64::MAX)? {
                let n = r.blob.len();
                groups.extend(ops.add((r.ts, r.blob), n));
            }
            groups.extend(ops.finish());
            for (rows, n) in groups {
                b.push(
                    Op::CallerRows {
                        source_id: id,
                        name: name.clone(),
                        rows,
                    },
                    n,
                )?;
            }
        }
        streams_of.push(streams);
    }
    // Each stream's segments together, in `seq` order (§11.2); into a
    // region file, every segment in order of `last_ts` (FORMAT-v6-regions
    // §R9), stable so that a stream's keep `seq` order.
    let mut order = Vec::new();
    for ((v5, id), streams) in ids.iter().zip(&streams_of) {
        for (j, name) in streams.iter().enumerate() {
            for (seq, meta) in src.read_segment_meta(*v5, name)? {
                order.push((meta.last_ts, *v5, *id, j, seq, meta));
            }
        }
    }
    if regions {
        order.sort_by_key(|g| g.0);
    }
    // Each stream's caller indexes, read at its first segment and dropped
    // after its last, with how many of its segments are still to copy.
    let mut left: HashMap<(i64, usize), usize> = HashMap::new();
    for g in &order {
        *left.entry((g.1, g.3)).or_default() += 1;
    }
    let mut indexes: HashMap<(i64, usize), Indexes> = HashMap::new();
    for (_, v5, id, j, seq, meta) in order {
        let name = &streams_of[usize::try_from(id - 1).expect("a source id from 1")][j];
        if let std::collections::hash_map::Entry::Vacant(e) = indexes.entry((v5, j)) {
            e.insert(src.read_segment_indexes(v5, name)?.into_iter().collect());
        }
        let data = src.read_segment_bytes(v5, name, seq)?.ok_or_else(|| {
            Error::Message(format!("segment {seq} of {name} vanished during the copy"))
        })?;
        let index = indexes
            .get_mut(&(v5, j))
            .and_then(|m| m.remove(&seq))
            .flatten();
        let n_left = left.get_mut(&(v5, j)).expect("counted above");
        *n_left -= 1;
        if *n_left == 0 {
            indexes.remove(&(v5, j));
        }
        let n = data.len() + index.as_ref().map_or(0, Vec::len);
        b.push(
            Op::Segment(SegmentOp {
                source_id: id,
                stream_id: stream_id(j)?,
                seq,
                rows: meta.rows,
                first_ts: meta.first_ts,
                last_ts: meta.last_ts,
                dropped_leading: 0,
                data,
                index,
            }),
            n,
        )?;
        on_segment();
    }
    let revisions = src.export_documents()?;
    let uuid_of: HashMap<i64, String> = revisions
        .iter()
        .map(|r| (r.id(), revision_uuid(r).to_string()))
        .collect();
    for r in revisions {
        let (uuid, kind, name, content, created, supersedes) = match r {
            Revision::Put(d) => (
                d.uuid,
                d.kind,
                d.name,
                Some((d.schema, d.body.into_bytes())),
                d.created_wall_ns,
                d.supersedes,
            ),
            Revision::Delete(d) => (
                d.uuid,
                d.kind,
                d.name,
                None,
                d.created_wall_ns,
                d.supersedes,
            ),
        };
        let supersedes = match supersedes {
            Some(id) => Some(uuid_of.get(&id).cloned().ok_or_else(|| {
                Error::Message(format!(
                    "document revision {uuid} supersedes revision {id}, which the file does not hold"
                ))
            })?),
            None => None,
        };
        let n = content
            .as_ref()
            .map_or(0, |c: &(String, Vec<u8>)| c.1.len());
        b.push(
            Op::PutDocument(PutDocument {
                uuid,
                kind,
                name,
                content,
                created_wall_ns: created,
                supersedes,
            }),
            n,
        )?;
    }
    b.flush()?;
    Ok(ids)
}

fn stream_id(j: usize) -> Result<u32> {
    u32::try_from(j + 1).map_err(|_| Error::Message("more streams than a v6 source holds".into()))
}

fn revision_uuid(r: &Revision) -> &str {
    match r {
        Revision::Put(d) => &d.uuid,
        Revision::Delete(d) => &d.uuid,
    }
}

/// Compare the copy with the source, inside the copy's read transaction
/// (FORMAT-v6.md §14.3): every source's identity (its uuid and origin as
/// `copy` derives them from the source's) and state, per stream
/// every segment's `(seq, rows, first_ts, last_ts)`, bytes and index, the
/// live rows, the caller rows, clock observations, bounds and documents.
fn compare(src: &sqlite::Archive, copy: &Archive, ids: &Ids, what: &str) -> Result<()> {
    let theirs = src.read_sources()?;
    let ours = copy.read_sources()?;
    if theirs.len() != ours.len() || ours.len() != ids.len() {
        return Err(differs(
            what,
            format!("{} sources, the copy has {}", theirs.len(), ours.len()),
        ));
    }
    let mut seen = HashSet::new();
    for ((s, o), (v5, v6)) in theirs.iter().zip(&ours).zip(ids) {
        let repeated = s.uuid.as_deref().is_some_and(|u| !seen.insert(u));
        if s.id != *v5 || o.id != i64::from(*v6) || !same_source(s, o, repeated) {
            return Err(differs(what, format!("source {}", s.id)));
        }
        if src.read_clock_offsets(*v5)? != copy.read_clock_offsets(o.id)? {
            return Err(differs(what, format!("source {}'s clock offsets", s.id)));
        }
        let mut bounds = src.export_bounds(*v5)?;
        bounds.sort();
        let mut copied: Vec<(i64, String, i64)> = copy
            .bounds_of(o.id)?
            .into_iter()
            .map(|(k, n, t)| (i64::from(k), n, t))
            .collect();
        copied.sort();
        if bounds != copied {
            return Err(differs(what, format!("source {}'s bounds", s.id)));
        }
        for name in src.export_streams(*v5)? {
            let metas = src.read_segment_meta(*v5, &name)?;
            if metas != copy.read_segment_meta(o.id, &name)? {
                return Err(differs(what, format!("the segments of {name}")));
            }
            if src.read_segment_indexes(*v5, &name)? != copy.read_segment_indexes(o.id, &name)? {
                return Err(differs(what, format!("the segment indexes of {name}")));
            }
            for (seq, _) in &metas {
                if src.read_segment_bytes(*v5, &name, *seq)?
                    != copy.read_segment_bytes(o.id, &name, *seq)?
                {
                    return Err(differs(what, format!("segment {seq} of {name}")));
                }
            }
            if src.live_wal(*v5, &name)? != copy.live_wal(o.id, &name)? {
                return Err(differs(what, format!("the live rows of {name}")));
            }
        }
        let names = src.caller_row_streams(*v5)?;
        if names != copy.caller_row_streams(o.id)? {
            return Err(differs(what, format!("source {}'s caller-row names", s.id)));
        }
        for name in names {
            if src.read_caller_rows(*v5, &name, i64::MIN, i64::MAX)?
                != copy.read_caller_rows(o.id, &name, i64::MIN, i64::MAX)?
            {
                return Err(differs(what, format!("the caller rows of {name}")));
            }
        }
    }
    let theirs = documents_by_uuid(src.export_documents()?);
    let ours = documents_by_uuid(copy.document_revisions()?);
    if theirs != ours {
        return Err(differs(what, "the documents"));
    }
    Ok(())
}

/// Whether `o` is the copy of `s`. `repeated` when an earlier source of the
/// file has `s`'s uuid, so `o` has a fresh uuid and `s`'s uuid as its
/// origin unless `s` has one.
fn same_source(s: &SourceRow, o: &SourceRow, repeated: bool) -> bool {
    let identity = match (&s.uuid, repeated) {
        (Some(u), true) => {
            o.uuid.is_some()
                && o.uuid != s.uuid
                && o.origin.as_ref() == Some(s.origin.as_ref().unwrap_or(u))
        }
        (Some(_), false) => o.uuid == s.uuid && o.origin == s.origin,
        (None, _) => o.uuid.is_some() && o.origin == s.origin,
    };
    identity
        && s.meta == o.meta
        && s.complete == o.complete
        && s.heartbeat == o.heartbeat
        && s.heartbeat_interval_ns == o.heartbeat_interval_ns
}

/// The revisions in order, with each file's ids replaced by uuids.
#[allow(clippy::type_complexity)]
fn documents_by_uuid(
    revs: Vec<Revision>,
) -> Vec<(
    String,
    String,
    String,
    Option<(String, String)>,
    i64,
    Option<String>,
)> {
    let uuid_of: HashMap<i64, String> = revs
        .iter()
        .map(|r| (r.id(), revision_uuid(r).to_string()))
        .collect();
    revs.into_iter()
        .map(|r| match r {
            Revision::Put(d) => (
                d.uuid,
                d.kind,
                d.name,
                Some((d.schema, d.body)),
                d.created_wall_ns,
                d.supersedes.and_then(|i| uuid_of.get(&i).cloned()),
            ),
            Revision::Delete(d) => (
                d.uuid,
                d.kind,
                d.name,
                None,
                d.created_wall_ns,
                d.supersedes.and_then(|i| uuid_of.get(&i).cloned()),
            ),
        })
        .collect()
}

/// Copy `src` into `w`, close it, and compare a reader of the result with
/// `src`, all in one read transaction of `src`. `reader` builds the reader
/// from the closed writer.
fn copy_and_compare<T>(
    src: &sqlite::Archive,
    mut w: LogWriter,
    what: &str,
    on_segment: impl FnMut(),
    reader: impl FnOnce(LogWriter) -> Result<(Archive, T)>,
) -> Result<(Archive, T)> {
    src.read_snapshot(|src| {
        let ids = copy(src, &mut w, on_segment)?;
        w.close_in_place()?;
        let (copy, extra) = reader(w)?;
        compare(src, &copy, &ids, what)?;
        Ok((copy, extra))
    })
}

/// [`Archive::open_bytes`] of a v4 or v5 image (FORMAT-v6.md §14.3): the
/// image deserialized into an in-memory SQLite database, copied forward
/// into an in-memory v6 image, and the SQLite database dropped.
pub(crate) fn open_bytes(bytes: Vec<u8>, version: i64) -> Result<Archive> {
    let src = sqlite::Archive::open_bytes(bytes)?;
    let w = LogWriter::create_in_memory("<bytes>", Faults::none())?.index_at_close_only();
    let (db, ()) = copy_and_compare(
        &src,
        w,
        "<bytes>",
        || {},
        |w| {
            let image = w.into_memory().expect("an in-memory writer");
            Ok((
                Archive::reader_of_bytes("<bytes>".into(), image, Some(version))?,
                (),
            ))
        },
    )?;
    Ok(db)
}

/// [`Archive::open`] of a v4 or v5 file (FORMAT-v6.md §14.3): a copy in an
/// unlinked temporary file, through the conversion cache. `None` when the
/// path turned out to hold a v6 file (an in-place conversion renamed one
/// over it), which the caller then opens.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) fn open_path(path: &Path, version: i64, dir: Option<&Path>) -> Result<Option<Archive>> {
    let what = path.display().to_string();
    let counted = super::registry::enter(path)?;
    let observed = cache::observe(path).map(|k| k.in_dir(dir));
    if let Some(key) = &observed {
        if let Some(file) = cache::lookup(key) {
            return Ok(Some(Archive::reader_of_file(
                what,
                super::v6::sys::os(file),
                Some(version),
            )?));
        }
    }
    let _inflight = observed.as_ref().map(cache::begin);
    if let Some(key) = &observed {
        // Another thread's conversion of the same source finished while
        // this one waited.
        if let Some(file) = cache::lookup(key) {
            return Ok(Some(Archive::reader_of_file(
                what,
                super::v6::sys::os(file),
                Some(version),
            )?));
        }
    }
    let reading = counted.reading();
    let src = match source::open(path) {
        Ok(s) => s,
        // An in-place conversion holds the file, or renamed a v6 file over
        // the path between the sniff and this open (§14.3): sniff again.
        Err(Error::InUse { .. } | Error::NotAnArchive { .. }) => {
            drop(reading);
            drop(counted);
            return match super::store::sniff(path)? {
                super::types::Sniff::Stamped { version: 6 } => Ok(None),
                _ => Err(Error::InUse { what }),
            };
        }
        Err(e) => return Err(e),
    };
    let (file, name) = temp::create(&dir.map_or_else(std::env::temp_dir, Path::to_path_buf))?;
    let w = LogWriter::create_on(super::v6::sys::os(file), &name, Faults::none(), false)?
        .index_at_close_only();
    let mut first = true;
    let (db, file) = copy_and_compare(
        &src.db,
        w,
        &what,
        || {
            if std::mem::take(&mut first) {
                hooks::reach(hooks::Point::AfterFirstSegment, path);
            }
        },
        |w| {
            let file = w.into_file().expect("a writer on a file");
            let ours = super::v6::sys::try_clone(&file)
                .map_err(|e| Error::Message(format!("failed to reopen the copy of {what}: {e}")))?;
            Ok((
                Archive::reader_of_file(what.clone(), ours, Some(version))?,
                file,
            ))
        },
    )?;
    // The SQLite connection closes, and the shared lock of §14.2's fallback
    // is released, only once the copy is compared.
    drop(src);
    drop(reading);
    hooks::converted(path);
    if let Some(key) = observed {
        // Cached only when nothing changed while the copy was made
        // (FORMAT-v6.md §14.3).
        if cache::observe(path).map(|k| k.in_dir(dir)).as_ref() == Some(&key) {
            cache::insert(key, super::v6::sys::into_os(file));
        }
    }
    drop(counted);
    Ok(Some(db))
}

/// No filesystem on this target.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) fn open_path(path: &Path, _v: i64, _dir: Option<&Path>) -> Result<Option<Archive>> {
    Err(Error::Message(format!(
        "{}: this target has no filesystem; use Archive::open_bytes",
        path.display()
    )))
}

/// `rewrite::copy_forward(src, dest)` (FORMAT-v6.md §14.3): `src` read as
/// [`Archive::open`] reads it (§14.2), and `dest` written under a temporary
/// name in its directory, synced, and renamed without replacing. A v6
/// `src` is copied by [`Archive::snapshot_into`].
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) fn to_path(src_path: &Path, dest: &Path) -> Result<()> {
    use super::store::{format_of, sniff, Format};
    let version = match format_of(sniff(src_path)?)? {
        Format::V6 => return Archive::open_v6(src_path)?.snapshot_into(dest),
        Format::Older(v) => v,
    };
    if dest.symlink_metadata().is_ok() {
        return Err(Error::AlreadyExists(dest.to_path_buf()));
    }
    let what = src_path.display().to_string();
    let counted = super::registry::enter(src_path)?;
    let reading = counted.reading();
    let src = source::open(src_path)?;
    let tmp = temp::sibling(dest, "dendro-copy")?;
    let result = (|| {
        let w = LogWriter::create(&tmp, Faults::none())?.index_at_close_only();
        let mut first = true;
        copy_and_compare(
            &src.db,
            w,
            &what,
            || {
                if std::mem::take(&mut first) {
                    hooks::reach(hooks::Point::AfterFirstSegment, src_path);
                }
            },
            |w| {
                let file = w.into_file().expect("a writer on a file");
                Ok((
                    Archive::reader_of_file(what.clone(), file, Some(version))?,
                    (),
                ))
            },
        )?;
        drop(src);
        let faults = Faults::none();
        super::v6::sys::rename_noreplace(&tmp, dest, &faults).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                Error::AlreadyExists(dest.to_path_buf())
            } else {
                Error::Io {
                    what: dest.display().to_string(),
                    doing: "rename to".into(),
                    source: e,
                }
            }
        })?;
        super::v6::sys::sync_dir(dest, &faults).map_err(|e| Error::Io {
            what: dest.display().to_string(),
            doing: "sync the directory of".into(),
            source: e,
        })
    })();
    // After the closure, which owns `src`, has closed the connection.
    drop(reading);
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// No filesystem on this target.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) fn to_path(src: &Path, _dest: &Path) -> Result<()> {
    Err(Error::Message(format!(
        "{}: this target has no filesystem",
        src.display()
    )))
}
