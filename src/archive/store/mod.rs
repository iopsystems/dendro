//! The v6 container behind [`Archive`] and [`ArchiveMut`]: one append-only
//! file of checksummed records (docs/FORMAT-v6.md).
//!
//! A reader holds a view: the catalog as of one record, built by the log
//! layer's open (§4.2) and brought forward by [`Archive::refresh`] (§12.1).
//! Catalog questions are answered from memory; segment, row, caller-row and
//! document bytes are positioned reads of the ranges the catalog names,
//! checked against their CRCs (§12.2, §12.3).
//!
//! A writing handle ([`ArchiveMut`]) owns the log layer's writer, whose
//! catalog is the handle's view. Every write is one `Commit` record
//! (FORMAT-v6.md §6).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::Path;

use super::types::*;
use super::v6::catalog::{CallerRun, Catalog, Source, Stream};
use super::v6::codec::Ref;
use super::v6::io::{Capped, ReadAt};
use super::v6::log::{self, Opened};
use super::v6::ops::{decode_commit, CommitMeta, Op};
use super::v6::record::{read_framed, HeaderMeta, Kind, MAGIC, TAIL_LEN};
use super::v6::writer::LogWriter;
use super::{SegmentMeta, WalRow};
use crate::error::{Error, Result};

mod dense;
mod documents;
#[cfg(any(test, feature = "test-support"))]
mod faults;
mod mutate;
mod verify;

#[cfg(any(test, feature = "test-support"))]
pub use faults::Faults;
pub use mutate::{ArchiveMut, Transaction};

/// What the first bytes of a file say it is.
///
/// A v6 archive is recognised by its magic and the format version in its
/// header record (FORMAT-v6.md §2.3); a v4 or v5 archive by SQLite's magic
/// and the `application_id` stamp.
pub fn sniff_bytes(bytes: &[u8]) -> Sniff {
    const VERSION_AT: usize = 48;
    if bytes.len() >= MAGIC.len() && bytes[..MAGIC.len()] == MAGIC {
        return match bytes.get(VERSION_AT..VERSION_AT + 2) {
            Some(v) => Sniff::Stamped {
                version: i64::from(u16::from_le_bytes([v[0], v[1]])),
            },
            None => Sniff::NotAnArchive,
        };
    }
    super::sqlite::sniff_bytes(bytes)
}

/// [`sniff_bytes`] over the first 100 bytes of the file at `path`, or all
/// of it when it is shorter. An I/O error is an error.
pub fn sniff(path: &Path) -> Result<Sniff> {
    use std::io::Read as _;
    let file = File::open(path)
        .map_err(|e| Error::Message(format!("failed to open {}: {e}", path.display())))?;
    let mut head = Vec::with_capacity(100);
    file.take(100)
        .read_to_end(&mut head)
        .map_err(|e| Error::Message(format!("failed to read {}: {e}", path.display())))?;
    Ok(sniff_bytes(&head))
}

/// Refuse what is not a v6 archive before the log layer reads it: a v4 or
/// v5 archive names the conversion this build does not have yet (FORMAT-v6
/// §14.3), and another stamped version is unsupported.
fn refuse_older(sniffed: Sniff) -> Result<()> {
    match sniffed {
        Sniff::Stamped { version: 6 } | Sniff::NotAnArchive => Ok(()),
        Sniff::Stamped {
            version: v @ (4 | 5),
        } => Err(Error::NotYetOnV6 {
            feature: format!("opening a v{v} archive, which converts it to v6,"),
        }),
        Sniff::Stamped { version } => Err(Error::UnsupportedSchema {
            found: version,
            writes: 6,
            reads: 6,
        }),
    }
}

/// The bytes a reader reads: a file opened read-only, or an image in memory
/// (§12.4).
#[derive(Debug)]
enum Io {
    File(File),
    Bytes(Vec<u8>),
}

impl ReadAt for Io {
    fn len_now(&self) -> std::io::Result<u64> {
        match self {
            Io::File(f) => f.len_now(),
            Io::Bytes(b) => b.len_now(),
        }
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        match self {
            Io::File(f) => f.read_exact_at(buf, offset),
            Io::Bytes(b) => b.read_exact_at(buf, offset),
        }
    }
}

/// A reader's view (§12.1): the catalog as of the last record it read, and
/// how to tell whether that record is still the one at its offset.
#[derive(Debug)]
struct View {
    header: HeaderMeta,
    catalog: Catalog,
    /// The offset just past the last record of the view.
    end: u64,
    last_number: u64,
    last_kind: u8,
    /// The last record's tail as read: its length and `meta_crc`.
    last_tail: [u8; 12],
}

impl View {
    fn of(io: &Io, what: &str, o: Opened) -> Result<View> {
        let last_tail = read_tail(io, o.end).map_err(|e| read_failed(what, e))?;
        Ok(View {
            header: o.header,
            catalog: o.catalog,
            end: o.end,
            last_number: o.last_number,
            last_kind: o.last_kind,
            last_tail,
        })
    }
}

impl View {
    fn last_record(&self) -> LastRecord {
        LastRecord {
            end: self.end,
            tail: self.last_tail,
        }
    }
}

/// Where a view's last record ends and its tail as the view read it. A
/// writer whose append failed rewrites the file's last record at the same
/// offset and number (§2.4), so a read that decodes that record again
/// compares its tail first.
#[derive(Clone, Copy, Debug)]
pub(super) struct LastRecord {
    end: u64,
    tail: [u8; 12],
}

/// Bring `view` forward to what the file holds now (FORMAT-v6.md §12.1):
/// apply the records appended since, or, when the view's last record is no
/// longer at its offset, open the file again from its newest index. With
/// `synced`, only records a writer's sync has covered.
fn refresh_view(io: &Io, view: &mut View, what: &str, synced: bool) -> Result<()> {
    let len = io.len_now().map_err(|e| read_failed(what, e))?;
    // A writer whose append failed truncates and writes its next record
    // at the same offset and number (§2.4), so an unchanged length does
    // not mean an unchanged view. One 12-byte read of the last record's
    // tail tells them apart.
    if len == view.end && read_tail(io, view.end).is_ok_and(|t| t == view.last_tail) {
        return Ok(());
    }
    let still_there = len > view.end
        && read_tail(io, view.end).is_ok_and(|t| t == view.last_tail)
        && view.last_kind != Kind::Superseded as u8;
    if still_there && Archive::append_forward(io, view, len, what, synced)? {
        return Ok(());
    }
    *view = open_view(io, what, synced)?;
    Ok(())
}

/// Open the file from its newest index. With `synced`, a last record that
/// is a commit with operations and has no bytes after it is left out: the
/// open is done again over the file cut at that record's start.
fn open_view(io: &Io, what: &str, synced: bool) -> Result<View> {
    let len = io.len_now().map_err(|e| read_failed(what, e))?;
    let opened = log::open(io, what)?;
    if synced && opened.last_kind == Kind::Commit as u8 {
        let mut tail = [0u8; 8];
        io.read_exact_at(&mut tail, opened.end - TAIL_LEN)
            .map_err(|e| read_failed(what, e))?;
        let start = opened.end - u64::from_le_bytes(tail);
        let f = read_framed(io, start, opened.end)
            .map_err(|e| read_failed(what, e))?
            .ok_or_else(|| corrupt(what, format!("the last record, at {start}, does not check")))?;
        if let Ok((log::Decoded::Commit(c), _)) = log::decode(&f) {
            if unsynced(opened.end, len, &c) {
                let cut = Capped {
                    inner: io,
                    end: start,
                };
                let opened = log::open(&cut, what)?;
                return View::of(io, what, opened);
            }
        }
    }
    View::of(io, what, opened)
}

/// Whether a commit ending at `end`, in a file `len` long, may not have
/// been synced: it has operations and nothing follows it (§12.1).
fn unsynced(end: u64, len: u64, c: &CommitMeta) -> bool {
    end >= len && !c.ops.is_empty()
}

/// The record length and `meta_crc` of the record that ends at `end`.
fn read_tail<R: ReadAt + ?Sized>(r: &R, end: u64) -> std::io::Result<[u8; 12]> {
    let mut tail = [0u8; 12];
    r.read_exact_at(&mut tail, end - TAIL_LEN)?;
    Ok(tail)
}

fn read_failed(what: &str, e: std::io::Error) -> Error {
    Error::Message(format!("failed to read {what}: {e}"))
}

fn corrupt(what: &str, detail: impl Into<String>) -> Error {
    Error::Corrupt {
        what: what.to_string(),
        detail: detail.into(),
    }
}

// One per `Archive` handle and never held in a collection, so the size of
// the reader variant costs nothing worth a box.
#[allow(clippy::large_enum_variant)]
enum State {
    Reader { io: Io, view: View },
    Writer(Box<LogWriter>),
}

impl State {
    fn catalog(&self) -> &Catalog {
        match self {
            State::Reader { view, .. } => &view.catalog,
            State::Writer(w) => w.catalog(),
        }
    }

    fn header(&self) -> &HeaderMeta {
        match self {
            State::Reader { view, .. } => &view.header,
            State::Writer(w) => w.header(),
        }
    }

    fn bytes(&self) -> &dyn ReadAt {
        match self {
            State::Reader { io, .. } => io,
            State::Writer(w) => w.media(),
        }
    }

    /// A reader's last record, which is the only record a writer can
    /// rewrite under the view (§2.4); `None` for a writing handle, whose
    /// view is its own.
    fn last_record(&self) -> Option<LastRecord> {
        match self {
            State::Reader { view, .. } => Some(view.last_record()),
            State::Writer(_) => None,
        }
    }

    /// The offset just past the last record the catalog describes.
    fn end(&self) -> u64 {
        match self {
            State::Reader { view, .. } => view.end,
            State::Writer(w) => w.end(),
        }
    }
}

/// An open handle on a dendro archive.
///
/// A handle opened by [`Archive::open`] or [`Archive::open_bytes`] reads a
/// view of the file: the catalog as of one record. Every read outside
/// [`read_snapshot`](Self::read_snapshot) first brings the view forward to
/// the records a writer has appended since, then answers the whole call
/// from that one view. Inside `read_snapshot` the view is fixed.
///
/// A reader reads the file the writer writes, so it can see a commit
/// before the writer's sync returns, and a commit the writer then reports
/// as failed disappears from the next view (FORMAT-v6.md §12.1).
///
/// `Send`, not `Sync`: one thread at a time uses a handle.
pub struct Archive {
    what: String,
    state: RefCell<State>,
    /// How many `read_snapshot` calls are running on this handle. While
    /// non-zero the view is not refreshed.
    pinned: Cell<u32>,
    /// A reader's view of the synced commits only (FORMAT-v6.md §12.1), for
    /// [`read_synced`](Self::read_synced); built on its first use.
    synced: RefCell<Option<View>>,
}

impl std::fmt::Debug for Archive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Archive").field("what", &self.what).finish()
    }
}

/// A blob whose bytes did not check against their CRC.
struct Mismatch;

/// A source id from the API as the format's `u32` (FORMAT-v6.md §3.1). An
/// id outside it names no source this format can hold, and is refused
/// rather than wrapped.
pub(crate) fn source_id_u32(source_id: i64) -> Result<u32> {
    u32::try_from(source_id).map_err(|_| {
        Error::Message(format!(
            "source id {source_id} is outside the range a v6 archive holds (1 to {})",
            u32::MAX
        ))
    })
}

fn stream_of<'a>(source: &'a Source, name: &str) -> Option<&'a Stream> {
    source.streams.values().find(|s| s.name == name)
}

/// Whether a stream is listed: it has a segment or a live row
/// (FORMAT-v6.md §3.1).
fn listed(stream: &Stream) -> bool {
    !stream.segments.is_empty() || !stream.live.is_empty()
}

fn segment_meta(s: &super::v6::catalog::Segment) -> SegmentMeta {
    SegmentMeta {
        rows: s.rows,
        first_ts: s.first_ts,
        last_ts: s.last_ts,
    }
}

impl Archive {
    fn from_state(what: String, state: State) -> Archive {
        Archive {
            what,
            state: RefCell::new(state),
            pinned: Cell::new(0),
            synced: RefCell::new(None),
        }
    }

    /// Open an existing archive for reading (FORMAT-v6.md §8.2): read-only,
    /// with no lock, no write and no sidecar, so it never blocks a writer and
    /// needs no write access to the file or its directory. A finished
    /// archive and a live one open the same way.
    ///
    /// A v4 or v5 archive is refused with [`Error::NotYetOnV6`]: this build
    /// does not yet copy them forward to v6 (FORMAT-v6.md §14.3).
    pub fn open(path: &Path) -> Result<Self> {
        refuse_older(sniff(path)?)?;
        let what = path.display().to_string();
        let file =
            File::open(path).map_err(|e| Error::Message(format!("failed to open {what}: {e}")))?;
        let io = Io::File(file);
        let opened = log::open(&io, &what)?;
        let view = View::of(&io, &what, opened)?;
        Ok(Self::from_state(what, State::Reader { io, view }))
    }

    /// Open an archive image held in memory (FORMAT-v6.md §12.4): the same
    /// open as [`open`](Self::open), over the bytes. Every read is a slice
    /// of them. A v4 or v5 image is refused with [`Error::NotYetOnV6`].
    pub fn open_bytes(bytes: Vec<u8>) -> Result<Self> {
        refuse_older(sniff_bytes(&bytes))?;
        let what = "<bytes>".to_string();
        let io = Io::Bytes(bytes);
        let opened = log::open(&io, &what)?;
        let view = View::of(&io, &what, opened)?;
        Ok(Self::from_state(what, State::Reader { io, view }))
    }

    /// Bring the view forward to what the file holds now (FORMAT-v6.md
    /// §12.1): apply the records appended since the view, or, when the
    /// view's last record is no longer at its offset, open the file again
    /// from its newest index. A writing handle's view is always current.
    ///
    /// Every read outside [`read_snapshot`](Self::read_snapshot) does this
    /// first, so a caller rarely needs to.
    pub fn refresh(&self) -> Result<()> {
        if self.pinned.get() > 0 {
            return Ok(());
        }
        let mut state = self.state.borrow_mut();
        let State::Reader { io, view } = &mut *state else {
            return Ok(());
        };
        refresh_view(io, view, &self.what, false)
    }

    /// Apply the records after the view's end, up to the first that does
    /// not check. `Ok(false)` when what follows the view is not the next
    /// record of its log, so the caller opens the file again. With `synced`,
    /// a last record that is a commit with operations and has no bytes
    /// after it is left out (§12.1).
    fn append_forward(
        io: &Io,
        view: &mut View,
        len: u64,
        what: &str,
        synced: bool,
    ) -> Result<bool> {
        let mut at = view.end;
        let mut frames = Vec::new();
        while let Some(f) = read_framed(io, at, len).map_err(|e| read_failed(what, e))? {
            if f.head.number != view.last_number + 1 + frames.len() as u64 {
                return Ok(false);
            }
            at = f.end();
            let last = f.head.kind;
            frames.push(f);
            if last == Kind::Superseded as u8 {
                break;
            }
        }
        if frames.is_empty() {
            // The next record is still being written, or a torn tail the
            // next writer removes (§2.4).
            return Ok(true);
        }
        let mut decoded = Vec::with_capacity(frames.len());
        for f in &frames {
            match log::decode(f) {
                Ok((d, _)) => decoded.push(d),
                Err(_) => return Ok(false),
            }
        }
        // §2.4: only the final record's blobs need checking before its meta
        // is used; a failure is the end of the log.
        if let Some(log::Decoded::Commit(c)) = decoded.last() {
            let f = frames.last().expect("one per decoded");
            let mut ok = true;
            for op in &c.ops {
                super::v6::ops::visit_blobs(op, |b| {
                    if ok {
                        let r = b.at(f.body_start());
                        ok = read_ref(io, r).is_ok_and(|r| r.is_ok());
                    }
                });
            }
            if !ok {
                frames.pop();
                decoded.pop();
            }
        }
        if synced {
            if let (Some(f), Some(log::Decoded::Commit(c))) = (frames.last(), decoded.last()) {
                if unsynced(f.end(), len, c) {
                    frames.pop();
                    decoded.pop();
                }
            }
        }
        let mut catalog = view.catalog.clone();
        for (f, d) in frames.iter().zip(&decoded) {
            if let log::Decoded::Commit(c) = d {
                catalog
                    .apply_commit(f.offset, f.body_start(), &c.ops)
                    .map_err(|e| {
                        corrupt(
                            what,
                            format!("record {} at offset {}: {e}", f.head.number, f.offset),
                        )
                    })?;
            }
        }
        if let Some(f) = frames.last() {
            view.catalog = catalog;
            view.end = f.end();
            view.last_number = f.head.number;
            view.last_kind = f.head.kind;
            view.last_tail = read_tail(io, f.end()).map_err(|e| read_failed(what, e))?;
        }
        Ok(true)
    }

    /// Run `f` against a view of the commits whose writer sync returned
    /// success (FORMAT-v6.md §12.1), fixed for the call as in
    /// [`read_snapshot`](Self::read_snapshot). A commit is taken as synced
    /// once the file holds bytes after it, because a writer appends a
    /// record only after the previous one's sync returned, and after each
    /// commit's sync it appends an empty commit as a marker. So the view
    /// leaves out at most the last record, while its sync is running or
    /// after it failed. On a writing handle this is `read_snapshot`: its
    /// catalog takes a commit only after the sync returned.
    ///
    /// This handle's own view is put back afterwards; the synced view is
    /// kept beside it and brought forward on each call.
    pub(crate) fn read_synced<T>(&self, f: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        {
            let mut state = self.state.borrow_mut();
            let State::Reader { io, view } = &mut *state else {
                drop(state);
                return self.read_snapshot(f);
            };
            let mut slot = self.synced.borrow_mut();
            match slot.as_mut() {
                Some(s) => refresh_view(io, s, &self.what, true)?,
                None => *slot = Some(open_view(io, &self.what, true)?),
            }
            std::mem::swap(view, slot.as_mut().expect("set above"));
        }
        struct Restore<'a>(&'a Archive);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                let a = self.0;
                a.pinned.set(a.pinned.get() - 1);
                if let (State::Reader { view, .. }, Some(s)) =
                    (&mut *a.state.borrow_mut(), a.synced.borrow_mut().as_mut())
                {
                    std::mem::swap(view, s);
                }
            }
        }
        self.pinned.set(self.pinned.get() + 1);
        let _restore = Restore(self);
        f(self)
    }

    /// Answer `f` from the current view, refreshed first.
    fn with<T>(&self, f: impl FnOnce(&Catalog) -> T) -> Result<T> {
        self.refresh()?;
        Ok(f(self.state.borrow().catalog()))
    }

    /// Answer `f` from one source, or `default` when the archive has no
    /// such source.
    fn with_source<T>(
        &self,
        source_id: i64,
        default: T,
        f: impl FnOnce(&Source) -> T,
    ) -> Result<T> {
        let id = source_id_u32(source_id)?;
        self.with(|c| c.sources.get(&id).map_or(default, f))
    }

    /// Answer `f` from one stream, or `default` when there is no such
    /// source or stream.
    fn with_stream<T>(
        &self,
        source_id: i64,
        stream: &str,
        default: T,
        f: impl FnOnce(&Stream) -> T,
    ) -> Result<T> {
        let id = source_id_u32(source_id)?;
        self.with(|c| {
            c.sources
                .get(&id)
                .and_then(|s| stream_of(s, stream))
                .map_or(default, f)
        })
    }

    /// Read the blob that `locate` names in the view, checked against its
    /// CRC. A blob that fails is re-checked against a fresh open of the file
    /// (FORMAT-v6.md §12.3): gone from it, or held there at another range,
    /// is [`Error::Evicted`]; held at the same range and still failing is
    /// [`Error::Corrupt`]. The view the read answers from is not changed, so
    /// a read inside [`read_snapshot`](Self::read_snapshot) never mixes two
    /// views.
    fn fetch(&self, locate: impl Fn(&Catalog) -> Option<Ref>) -> Result<Option<Vec<u8>>> {
        let first = self.with(&locate)?;
        let Some(r) = first else { return Ok(None) };
        self.blob_at(r, locate).map(Some)
    }

    /// Read the blob at `r`, which `locate` names in the view, checked as
    /// [`fetch`](Self::fetch) checks it.
    pub(super) fn blob_at(
        &self,
        r: Ref,
        locate: impl Fn(&Catalog) -> Option<Ref>,
    ) -> Result<Vec<u8>> {
        if let Ok(bytes) = self.read_blob(r)? {
            return Ok(bytes);
        }
        let damaged = || {
            corrupt(
                &self.what,
                format!("a blob at offset {} does not match its CRC", r.offset),
            )
        };
        let Some(fresh) = self.fresh_view()? else {
            // A writing handle's view is the file.
            return Err(damaged());
        };
        if locate(&fresh.catalog) != Some(r) {
            return Err(Error::Evicted {
                what: self.what.clone(),
            });
        }
        match self.read_blob(r)? {
            Ok(bytes) => Ok(bytes),
            Err(Mismatch) => Err(damaged()),
        }
    }

    /// A view of the file as a fresh open finds it now, beside the handle's
    /// own view, which is left as it is. `None` for a writing handle.
    fn fresh_view(&self) -> Result<Option<View>> {
        let state = self.state.borrow();
        let State::Reader { io, .. } = &*state else {
            return Ok(None);
        };
        let opened = log::open(io, &self.what)?;
        Ok(Some(View::of(io, &self.what, opened)?))
    }

    /// Open the file again from its newest index, whatever the view holds.
    fn reopen(&self) -> Result<()> {
        let mut state = self.state.borrow_mut();
        if let State::Reader { io, view } = &mut *state {
            let opened = log::open(&*io, &self.what)?;
            *view = View::of(io, &self.what, opened)?;
        }
        Ok(())
    }

    /// Read one blob and check its CRC. The outer error is an I/O failure;
    /// a read past the end of the file is a mismatch (the range was
    /// truncated away).
    fn read_blob(&self, r: Ref) -> Result<std::result::Result<Vec<u8>, Mismatch>> {
        let state = self.state.borrow();
        match read_ref(state.bytes(), r) {
            Ok(v) => Ok(v),
            Err(e) => Err(read_failed(&self.what, e)),
        }
    }

    /// Run `f` against one view, refreshed once here and held until `f`
    /// returns, as [`read_snapshot`](Self::read_snapshot) does. Every public
    /// read that reads more than once goes through this, so its answer
    /// comes from one set of records.
    fn one_view<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        self.read_snapshot(|_| f())
    }

    /// The `Header` record's `lineage_uuid` (FORMAT-v6.md §2.3): minted at
    /// create, kept by a plain copy of the file and by a rebase, and new for
    /// a copy made by [`snapshot_into`](Self::snapshot_into) or
    /// [`serialize`](Self::serialize). A consumer that reopens an archive by
    /// path accepts a file whose lineage equals the one it opened.
    pub fn lineage_uuid(&self) -> [u8; 16] {
        self.state.borrow().header().lineage_uuid
    }

    /// The `Header` record's `file_uuid`: new for every physical file.
    pub fn file_uuid(&self) -> [u8; 16] {
        self.state.borrow().header().file_uuid
    }

    /// The archive's format version: 6.
    pub fn schema_version(&self) -> Result<i64> {
        Ok(i64::from(self.state.borrow().header().format_version))
    }

    /// A fresh random (version 4) UUID, in the canonical 8-4-4-4-12 form,
    /// from the OS random source. Public so a caller can name things the
    /// same way: a writer session, say.
    ///
    /// On `wasm32-unknown-unknown` the value comes from
    /// `crypto.getRandomValues` when the `wasm-js` feature is on. Without it
    /// the value is unique within the run, and the sequence repeats in every
    /// run of the same build, so do not use it there as an identity that
    /// must differ between sessions.
    pub fn mint_uuid(&self) -> Result<String> {
        mint_uuid()
    }

    /// Every source in the file, in id order. An archive can hold several
    /// (multi-host, or an A/B pair).
    pub fn read_sources(&self) -> Result<Vec<SourceRow>> {
        self.with(|c| c.sources.iter().map(|(&id, s)| source_row(id, s)).collect())
    }

    /// Every segment index for `(source_id, stream)`, in `seq` order and
    /// without the payload; see
    /// [`Segment::index`](crate::segment::Segment::index).
    ///
    /// This answers "could this stream hold what I want" from the catalog,
    /// against segments that are already sealed. It says nothing about the
    /// live tail, which has no segment yet;
    /// [`read::stream_indexes`](crate::read::stream_indexes) covers both
    /// at the cost of materializing it.
    pub fn read_segment_indexes(
        &self,
        source_id: i64,
        stream: &str,
    ) -> Result<Vec<(u64, Option<Vec<u8>>)>> {
        self.one_view(|| {
            let refs = self.with_stream(source_id, stream, Vec::new(), |s| {
                s.segments.iter().map(|(&seq, g)| (seq, g.index)).collect()
            })?;
            let mut out = Vec::with_capacity(refs.len());
            for (seq, index) in refs {
                let bytes = match index {
                    None => None,
                    Some(_) => self.fetch(|c| {
                        find_stream(c, source_id, stream)
                            .and_then(|s| s.segments.get(&seq))
                            .and_then(|g| g.index)
                    })?,
                };
                out.push((seq, bytes));
            }
            Ok(out)
        })
    }

    /// Segment metadata for one stream, `seq`, `rows` and the timestamp
    /// bounds, without the payload, in `seq` order.
    pub fn read_segment_meta(
        &self,
        source_id: i64,
        stream: &str,
    ) -> Result<Vec<(u64, SegmentMeta)>> {
        self.with_stream(source_id, stream, Vec::new(), |s| {
            s.segments
                .iter()
                .map(|(&seq, g)| (seq, segment_meta(g)))
                .collect()
        })
    }

    /// One segment's payload, by sequence number.
    pub fn read_segment_bytes(
        &self,
        source_id: i64,
        stream: &str,
        seq: u64,
    ) -> Result<Option<Vec<u8>>> {
        self.fetch(|c| {
            find_stream(c, source_id, stream)
                .and_then(|s| s.segments.get(&seq))
                .map(|g| g.data)
        })
    }

    /// Every segment for `(source_id, stream)`, in `seq` order, with its
    /// bytes and caller index.
    pub fn read_segments(&self, source_id: i64, stream: &str) -> Result<Vec<SegmentRow>> {
        self.segments_where(source_id, stream, |_| true)
    }

    fn segments_where(
        &self,
        source_id: i64,
        stream: &str,
        keep: impl Fn(&super::v6::catalog::Segment) -> bool,
    ) -> Result<Vec<SegmentRow>> {
        self.one_view(|| {
            let seqs: Vec<u64> = self.with_stream(source_id, stream, Vec::new(), |s| {
                s.segments
                    .iter()
                    .filter(|(_, g)| keep(g))
                    .map(|(&seq, _)| seq)
                    .collect()
            })?;
            let mut out = Vec::with_capacity(seqs.len());
            for seq in seqs {
                let seg = |c: &Catalog| {
                    find_stream(c, source_id, stream)
                        .and_then(|s| s.segments.get(&seq))
                        .cloned()
                };
                let Some(meta) = self.with(seg)? else {
                    return Err(Error::Evicted {
                        what: self.what.clone(),
                    });
                };
                let Some(bytes) = self.fetch(|c| seg(c).map(|g| g.data))? else {
                    return Err(Error::Evicted {
                        what: self.what.clone(),
                    });
                };
                let caller_index = match meta.index {
                    None => None,
                    Some(_) => self.fetch(|c| seg(c).and_then(|g| g.index))?,
                };
                out.push(SegmentRow {
                    seq,
                    meta: segment_meta(&meta),
                    bytes,
                    caller_index,
                });
            }
            Ok(out)
        })
    }

    /// Every segment for `(source_id, stream)` that overlaps `[start, end]`
    /// (`last_ts >= start` and `first_ts <= end`), in `seq` order.
    ///
    /// Whole segments, always: a segment is an immutable parquet blob, so
    /// selecting part of one would mean decoding and re-encoding it. A
    /// caller gets a little more than it asked for at each edge and must
    /// report the span it actually got.
    pub fn segments_overlapping(
        &self,
        source_id: i64,
        stream: &str,
        start: i64,
        end: i64,
    ) -> Result<Vec<SegmentRow>> {
        self.segments_where(source_id, stream, |g| {
            g.last_ts >= start && g.first_ts <= end
        })
    }

    /// Run `f` against one view (FORMAT-v6.md §12.1): the view is refreshed
    /// once on entry and not again until `f` returns, so every answer `f`
    /// gets comes from the same records. A blob whose record the writer
    /// removed under the view (after a failed append) fails the read inside
    /// `f` with [`Error::Evicted`] rather than mixing two views; call again.
    /// A blob damaged on disk is [`Error::Corrupt`], inside `f` or not
    /// (FORMAT-v6.md §12.3).
    ///
    /// Re-entrant: a call inside `f` keeps the outer view. A held view
    /// costs memory only.
    pub fn read_snapshot<T>(&self, f: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        self.refresh()?;
        struct Unpin<'a>(&'a Cell<u32>);
        impl Drop for Unpin<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() - 1);
            }
        }
        self.pinned.set(self.pinned.get() + 1);
        let _unpin = Unpin(&self.pinned);
        f(self)
    }

    /// Sum of `rows` across every segment for `(source_id, stream)`. Does
    /// not include live rows.
    pub fn total_rows(&self, source_id: i64, stream: &str) -> Result<u64> {
        self.with_stream(source_id, stream, 0, |s| {
            s.segments.values().map(|g| g.rows).sum()
        })
    }

    /// Every stream this source holds, alphabetically: the streams with a
    /// segment or a live row (FORMAT-v6.md §3.1). A stream that has never
    /// sealed a segment is listed by its live rows.
    pub fn all_streams(&self, source_id: i64) -> Result<Vec<String>> {
        self.with_source(source_id, Vec::new(), |s| {
            let mut names: Vec<String> = s
                .streams
                .values()
                .filter(|st| listed(st))
                .map(|st| st.name.clone())
                .collect();
            names.sort();
            names
        })
    }

    /// The live rows of `(source_id, stream)`, oldest first: the same rows
    /// as [`live_wal`](Self::live_wal). A v6 archive does not keep rows a
    /// segment covers: a seal retires them (FORMAT-v6.md §5.1).
    pub fn read_wal(&self, source_id: i64, stream: &str) -> Result<Vec<WalRow>> {
        self.live_wal(source_id, stream)
    }

    /// The live rows of `(source_id, stream)`, oldest first: the rows no
    /// segment covers (FORMAT-v6.md §5.1). A row is live when its `ts` is
    /// above the stream's floor, which a seal raises to the segment's
    /// `last_ts`, and nothing has retired it since. A stream with no
    /// segment keeps its whole history live.
    pub fn live_wal(&self, source_id: i64, stream: &str) -> Result<Vec<WalRow>> {
        self.one_view(|| {
            let rows: Vec<(i64, i64)> = self.with_stream(source_id, stream, Vec::new(), |s| {
                s.live.iter().map(|(&ts, r)| (ts, r.wall_offset)).collect()
            })?;
            let mut out = Vec::with_capacity(rows.len());
            for (ts, wall_offset) in rows {
                let Some(row) = self.fetch(|c| {
                    find_stream(c, source_id, stream)
                        .and_then(|s| s.live.get(&ts))
                        .map(|r| r.row)
                })?
                else {
                    return Err(Error::Evicted {
                        what: self.what.clone(),
                    });
                };
                out.push(WalRow {
                    stream: stream.to_string(),
                    ts,
                    wall_offset,
                    row,
                });
            }
            Ok(out)
        })
    }

    /// How many live rows a stream holds and the span they cover, from the
    /// catalog alone.
    pub fn live_wal_span(&self, source_id: i64, stream: &str) -> Result<Span> {
        self.with_stream(source_id, stream, empty_span(), |s| {
            match s.live_summary() {
                Some((rows, first, last)) => Span {
                    rows,
                    first_ts: Some(first),
                    last_ts: Some(last),
                },
                None => empty_span(),
            }
        })
    }

    /// A stream's sealed segments as the catalog sees them: how many
    /// segments, how many rows across them, and the span they cover. No
    /// segment is read.
    pub fn segment_span(&self, source_id: i64, stream: &str) -> Result<(u64, Span)> {
        self.with_stream(source_id, stream, (0, empty_span()), |s| {
            let rows = s.segments.values().map(|g| g.rows).sum();
            (
                s.segments.len() as u64,
                Span {
                    rows,
                    first_ts: s.segments.values().map(|g| g.first_ts).min(),
                    last_ts: s.segments.values().map(|g| g.last_ts).max(),
                },
            )
        })
    }

    /// Sealed segment sizes across a source, oldest first: `(last_ts,
    /// bytes)`, ordered by `last_ts`.
    pub fn segment_sizes(&self, source_id: i64) -> Result<Vec<(i64, u64)>> {
        self.with_source(source_id, Vec::new(), |s| {
            let mut v: Vec<(i64, u64)> = s
                .streams
                .values()
                .flat_map(|st| st.segments.values())
                .map(|g| (g.last_ts, u64::from(g.data.len)))
                .collect();
            v.sort();
            v
        })
    }

    /// The file's length in bytes. Records are only appended, so this is
    /// every byte a writer has written, live or not.
    pub fn archive_bytes(&self) -> Result<u64> {
        self.refresh()?;
        let state = self.state.borrow();
        state
            .bytes()
            .len_now()
            .map_err(|e| read_failed(&self.what, e))
    }

    /// The file's size in 4096-byte pages. A v6 archive has no free list,
    /// so [`free`](PageStats::free) is always 0; space held by dead records
    /// is returned by punching (FORMAT-v6.md §10.3), which this build does
    /// not do yet.
    pub fn page_stats(&self) -> Result<PageStats> {
        const PAGE: u64 = 4096;
        let len = self.archive_bytes()?;
        Ok(PageStats {
            pages: u32::try_from(len.div_ceil(PAGE)).unwrap_or(u32::MAX),
            free: 0,
            page_size: PAGE as u32,
        })
    }

    /// Write a copy of the archive as of the current view to `dest`, which
    /// must not exist: one `Commit` per 64 MiB of content holding every
    /// source, stream, segment, live row, caller row, clock observation,
    /// bound and document, then an `Index` and `Closed` (FORMAT-v6.md
    /// §11.2). Written under a temporary name and renamed without replacing.
    /// The copy has a new `file_uuid` and a new `lineage_uuid`.
    ///
    /// Runs beside a writer without pausing it.
    pub fn snapshot_into(&self, dest: &Path) -> Result<()> {
        dense::snapshot_into(self, dest)
    }

    /// The bytes [`snapshot_into`](Self::snapshot_into) writes, in memory.
    /// [`open_bytes`](Self::open_bytes) reads them.
    pub fn serialize(&self) -> Result<Vec<u8>> {
        dense::serialize(self)
    }

    /// [`snapshot_into`](Self::snapshot_into), under its v5 name.
    pub fn vacuum_into(&self, dest: &Path) -> Result<()> {
        self.snapshot_into(dest)
    }

    /// Best-effort removal of a file this crate created at `path`.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn remove_archive(path: &Path) {
        let _ = std::fs::remove_file(path);
    }

    /// The oldest and newest timestamp a source holds, across its segments
    /// and live rows.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn source_time_span(&self, source_id: i64) -> Result<(Option<i64>, Option<i64>)> {
        self.with_source(source_id, (None, None), |s| {
            let mut lo: Option<i64> = None;
            let mut hi: Option<i64> = None;
            for st in s.streams.values() {
                for g in st.segments.values() {
                    lo = Some(lo.map_or(g.first_ts, |v| v.min(g.first_ts)));
                    hi = Some(hi.map_or(g.last_ts, |v| v.max(g.last_ts)));
                }
                if let Some((_, first, last)) = st.live_summary() {
                    lo = Some(lo.map_or(first, |v| v.min(first)));
                    hi = Some(hi.map_or(last, |v| v.max(last)));
                }
            }
            (lo, hi)
        })
    }

    /// How hard [`verify`](Self::verify) looks is [`Depth`]'s; see
    /// FORMAT-v6.md §12.5.
    pub fn verify(&self, depth: Depth) -> Result<Report> {
        verify::verify(self, depth)
    }

    /// The bytes of a stream's segments, summed.
    pub fn stream_bytes(&self, source_id: i64, stream: &str) -> Result<u64> {
        self.with_stream(source_id, stream, 0, |s| {
            s.segments.values().map(|g| u64::from(g.data.len)).sum()
        })
    }

    /// The wall clock now, in nanoseconds since the epoch, at millisecond
    /// resolution, as documents record it.
    pub(crate) fn wall_now_ns(&self) -> Result<i64> {
        Ok(wall_now_ms_ns())
    }

    /// Every stream's sealed watermark, the newest `last_ts` among its
    /// segments, per source.
    pub fn sealed_watermarks(&self) -> Result<BTreeMap<i64, BTreeMap<String, i64>>> {
        self.with(|c| {
            c.sources
                .iter()
                .map(|(&id, s)| (i64::from(id), watermarks(s)))
                .filter(|(_, m)| !m.is_empty())
                .collect()
        })
    }

    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn sealed_watermarks_of(&self, source_id: i64) -> Result<BTreeMap<String, i64>> {
        self.with_source(source_id, BTreeMap::new(), watermarks)
    }

    /// Per source, each stream's newest row: the newest of its live rows,
    /// its segments' `last_ts` and its bound (FORMAT.md §3.7).
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn newest_rows(&self) -> Result<BTreeMap<i64, BTreeMap<String, i64>>> {
        self.with(|c| {
            c.sources
                .keys()
                .map(|&id| (i64::from(id), newest_of(c, id, true)))
                .filter(|(_, m)| !m.is_empty())
                .collect()
        })
    }

    /// The newest caller row a name holds, and its bound, as `(held,
    /// bound)`.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn caller_row_floor(
        &self,
        source_id: i64,
        name: &str,
    ) -> Result<(Option<i64>, Option<i64>)> {
        self.one_view(|| {
            let id = source_id_u32(source_id)?;
            let held = self.caller_rows_of(source_id, name, i64::MIN, i64::MAX)?;
            let bound = self.with(|c| {
                c.bounds
                    .get(&(id, super::v6::ops::BOUND_CALLER_ROWS, name.to_string()))
                    .copied()
            })?;
            Ok((held.iter().map(|r| r.0).max(), bound))
        })
    }

    /// The newest caller row's timestamp for a name, and how many rows it
    /// holds there.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn caller_row_position(
        &self,
        source_id: i64,
        name: &str,
    ) -> Result<Option<(i64, u64)>> {
        self.one_view(|| {
            let held = self.caller_rows_of(source_id, name, i64::MIN, i64::MAX)?;
            let Some(max) = held.iter().map(|r| r.0).max() else {
                return Ok(None);
            };
            Ok(Some((
                max,
                held.iter().filter(|r| r.0 == max).count() as u64,
            )))
        })
    }

    /// The bound recorded for one stream: the newest row it held that a
    /// deletion removed (FORMAT-v6.md §3.2, `Bound`), or `None`. A writer
    /// resuming the source refuses rows at or below it.
    pub fn stream_bound(&self, source_id: i64, stream: &str) -> Result<Option<i64>> {
        let id = source_id_u32(source_id)?;
        self.with(|c| {
            c.bounds
                .get(&(id, super::v6::ops::BOUND_STREAM, stream.to_string()))
                .copied()
        })
    }

    /// A source's newest stream bound.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn newest_bound(&self, source_id: i64) -> Result<Option<i64>> {
        let id = source_id_u32(source_id)?;
        self.with(|c| {
            c.bounds
                .iter()
                .filter(|((s, k, _), _)| *s == id && *k == super::v6::ops::BOUND_STREAM)
                .map(|(_, &ts)| ts)
                .max()
        })
    }

    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn newest_rows_of(&self, source_id: i64) -> Result<BTreeMap<String, i64>> {
        let id = source_id_u32(source_id)?;
        self.with(|c| newest_of(c, id, true))
    }

    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn held_newest_rows_of(&self, source_id: i64) -> Result<BTreeMap<String, i64>> {
        let id = source_id_u32(source_id)?;
        self.with(|c| newest_of(c, id, false))
    }

    /// Each stream's next segment `seq`: one more than its highest.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn next_seqs(&self) -> Result<BTreeMap<(i64, String), u64>> {
        self.with(|c| {
            let mut out = BTreeMap::new();
            for (&id, s) in &c.sources {
                for st in s.streams.values() {
                    if let Some((&seq, _)) = st.segments.iter().next_back() {
                        out.insert((i64::from(id), st.name.clone()), seq.saturating_add(1));
                    }
                }
            }
            out
        })
    }

    /// One source's uuid. What an encoder is told as
    /// [`EncodeContext::source_uuid`](crate::segment::EncodeContext::source_uuid).
    pub(crate) fn source_uuid(&self, source_id: i64) -> Result<Option<String>> {
        let id = source_id_u32(source_id)?;
        self.with(|c| c.sources.get(&id).map(|s| s.uuid.clone()))?
            .map(Some)
            .ok_or_else(|| Error::Message(format!("no source with id {source_id}")))
    }

    /// One source's metadata map, as stored.
    pub fn source_metadata(&self, source_id: i64) -> Result<BTreeMap<String, String>> {
        let id = source_id_u32(source_id)?;
        self.with(|c| c.sources.get(&id).map(|s| s.metadata.clone()))?
            .ok_or_else(|| Error::Message(format!("no source with id {source_id}")))
    }

    /// The source's `(ts, offset_ns)` clock observations, oldest first.
    pub fn read_clock_offsets(&self, source_id: i64) -> Result<Vec<(i64, i64)>> {
        self.with_source(source_id, Vec::new(), |s| {
            s.clock_offsets.iter().map(|(&t, &o)| (t, o)).collect()
        })
    }

    /// `(ts, ref)` of a name's caller rows with `start <= ts <= end`, in
    /// read order: by `ts`, then file order, operation order and row order
    /// (FORMAT-v6.md §5.2).
    fn caller_rows_of(
        &self,
        source_id: i64,
        name: &str,
        start: i64,
        end: i64,
    ) -> Result<Vec<(i64, Ref)>> {
        let id = source_id_u32(source_id)?;
        self.refresh()?;
        let state = self.state.borrow();
        caller_refs(
            state.catalog(),
            state.bytes(),
            state.last_record(),
            &self.what,
            id,
            name,
            start..=end,
        )
    }

    /// Read one caller row, checked against its CRC. A row that fails is
    /// re-checked against a fresh open of the file, as [`fetch`](Self::fetch)
    /// does: `Corrupt` when the fresh view still reads the row at the same
    /// range and it still fails, `Evicted` otherwise.
    pub(super) fn caller_blob(
        &self,
        source_id: i64,
        name: &str,
        ts: i64,
        r: Ref,
    ) -> Result<Vec<u8>> {
        if let Ok(b) = self.read_blob(r)? {
            return Ok(b);
        }
        let damaged = || {
            corrupt(
                &self.what,
                format!("a caller row at offset {} does not match its CRC", r.offset),
            )
        };
        let Some(fresh) = self.fresh_view()? else {
            return Err(damaged());
        };
        let held = {
            let state = self.state.borrow();
            let id = source_id_u32(source_id)?;
            caller_refs(
                &fresh.catalog,
                state.bytes(),
                Some(fresh.last_record()),
                &self.what,
                id,
                name,
                ts..=ts,
            )?
        };
        if !held.iter().any(|(_, x)| *x == r) {
            return Err(Error::Evicted {
                what: self.what.clone(),
            });
        }
        match self.read_blob(r)? {
            Ok(b) => Ok(b),
            Err(Mismatch) => Err(damaged()),
        }
    }

    /// The caller's rows for `(source_id, stream)` with `start <= ts <=
    /// end`, oldest first and in insertion order within a timestamp. See
    /// [`CallerRow`].
    pub fn read_caller_rows(
        &self,
        source_id: i64,
        stream: &str,
        start: i64,
        end: i64,
    ) -> Result<Vec<CallerRow>> {
        self.one_view(|| {
            let refs = self.caller_rows_of(source_id, stream, start, end)?;
            refs.into_iter()
                .map(|(ts, r)| {
                    Ok(CallerRow {
                        ts,
                        blob: self.caller_blob(source_id, stream, ts, r)?,
                    })
                })
                .collect()
        })
    }

    /// The newest caller row for `(source_id, stream)` with `ts <= upto`
    /// that `pred` accepts, walking back from `upto` (newest first, and
    /// last-inserted first within a timestamp).
    pub fn last_caller_row_at_or_before(
        &self,
        source_id: i64,
        stream: &str,
        upto: i64,
        mut pred: impl FnMut(&[u8]) -> bool,
    ) -> Result<Option<CallerRow>> {
        self.one_view(|| {
            let refs = self.caller_rows_of(source_id, stream, i64::MIN, upto)?;
            for (ts, r) in refs.into_iter().rev() {
                let blob = self.caller_blob(source_id, stream, ts, r)?;
                if pred(&blob) {
                    return Ok(Some(CallerRow { ts, blob }));
                }
            }
            Ok(None)
        })
    }

    /// Every name the caller's store holds rows under for `source_id`,
    /// alphabetically. Separate from [`all_streams`](Self::all_streams): a
    /// store row does not make a stream exist.
    pub fn caller_row_streams(&self, source_id: i64) -> Result<Vec<String>> {
        self.one_view(|| {
            let names: Vec<String> = self.with_source(source_id, Vec::new(), |s| {
                s.caller.keys().cloned().collect()
            })?;
            // A name whose runs are all clipped holds no readable row.
            let mut out = Vec::new();
            for n in names {
                if !self
                    .caller_rows_of(source_id, &n, i64::MIN, i64::MAX)?
                    .is_empty()
                {
                    out.push(n);
                }
            }
            Ok(out)
        })
    }

    /// [`caller_row_streams`](Self::caller_row_streams), plus the names that
    /// hold no rows any more and have a bound, in name order.
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn caller_row_names_held_or_bounded(&self, source_id: i64) -> Result<Vec<String>> {
        self.one_view(|| {
            let id = source_id_u32(source_id)?;
            let mut names: BTreeSet<String> =
                self.caller_row_streams(source_id)?.into_iter().collect();
            self.with(|c| {
                for (s, k, n) in c.bounds.keys() {
                    if *s == id && *k == super::v6::ops::BOUND_CALLER_ROWS {
                        names.insert(n.clone());
                    }
                }
            })?;
            Ok(names.into_iter().collect())
        })
    }
}

/// `(ts, ref)` of a name's caller rows in `catalog` with `start <= ts <=
/// end`, in read order: by `ts`, then file order, operation order and row
/// order (FORMAT-v6.md §5.2). Each run's rows are read from its record's
/// meta in `bytes`.
fn caller_refs(
    catalog: &Catalog,
    bytes: &dyn ReadAt,
    last: Option<LastRecord>,
    what: &str,
    source_id: u32,
    name: &str,
    span: std::ops::RangeInclusive<i64>,
) -> Result<Vec<(i64, Ref)>> {
    let (start, end) = (*span.start(), *span.end());
    let runs: Vec<CallerRun> = catalog
        .sources
        .get(&source_id)
        .and_then(|s| s.caller.get(name))
        .map(|n| {
            n.runs
                .iter()
                .filter(|r| r.last_ts >= start && r.first_ts <= end)
                .copied()
                .collect()
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    for run in runs {
        for (ts, r) in run_rows(bytes, last, what, &run)? {
            if ts >= start && ts <= end && run.reads(ts) {
                out.push((ts, r));
            }
        }
    }
    // Stable: rows at one ts keep file, operation and row order.
    out.sort_by_key(|r| r.0);
    Ok(out)
}

fn empty_span() -> Span {
    Span {
        rows: 0,
        first_ts: None,
        last_ts: None,
    }
}

fn find_stream<'a>(c: &'a Catalog, source_id: i64, name: &str) -> Option<&'a Stream> {
    let id = u32::try_from(source_id).ok()?;
    c.sources.get(&id).and_then(|s| stream_of(s, name))
}

fn watermarks(s: &Source) -> BTreeMap<String, i64> {
    s.streams
        .values()
        .filter_map(|st| {
            st.segments
                .values()
                .map(|g| g.last_ts)
                .max()
                .map(|w| (st.name.clone(), w))
        })
        .collect()
}

/// Each stream's newest row in source `id`: its newest live row and its
/// segments' `last_ts`, and with `bounds` its stream bound.
fn newest_of(c: &Catalog, id: u32, bounds: bool) -> BTreeMap<String, i64> {
    let mut out: BTreeMap<String, i64> = BTreeMap::new();
    let mut put = |name: &str, ts: i64| {
        let e = out.entry(name.to_string()).or_insert(ts);
        *e = (*e).max(ts);
    };
    if let Some(s) = c.sources.get(&id) {
        for st in s.streams.values() {
            if let Some((&ts, _)) = st.live.iter().next_back() {
                put(&st.name, ts);
            }
            if let Some(w) = st.segments.values().map(|g| g.last_ts).max() {
                put(&st.name, w);
            }
        }
    }
    if bounds {
        for ((s, k, name), &ts) in &c.bounds {
            if *s == id && *k == super::v6::ops::BOUND_STREAM {
                put(name, ts);
            }
        }
    }
    out
}

fn source_row(id: u32, s: &Source) -> SourceRow {
    SourceRow {
        id: i64::from(id),
        meta: SourceMeta {
            labels: s.labels.clone(),
            metadata: s.metadata.clone(),
            clock_anchor_wall_ns: s.clock_anchor_wall_ns,
        },
        uuid: Some(s.uuid.clone()),
        complete: s.complete,
        heartbeat: s.heartbeat.map(|h| i64::try_from(h).unwrap_or(i64::MAX)),
        heartbeat_interval_ns: s.heartbeat_interval_ns,
        origin: s.origin.clone(),
    }
}

/// Read one blob and check its CRC. A read past the end of the file is a
/// mismatch: the range was truncated away under the reader.
fn read_ref<R: ReadAt + ?Sized>(
    r: &R,
    at: Ref,
) -> std::io::Result<std::result::Result<Vec<u8>, Mismatch>> {
    let mut buf = vec![0u8; at.len as usize];
    match r.read_exact_at(&mut buf, at.offset) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(Err(Mismatch)),
        Err(e) => return Err(e),
    }
    if crc32c::crc32c(&buf) == at.crc {
        Ok(Ok(buf))
    } else {
        Ok(Err(Mismatch))
    }
}

/// The rows of a caller-row run, from its record's meta. The rows, and
/// the CRC of each row's blob, are read from the file, so when the run's
/// record is the view's last record (`last`) its tail must still be the
/// one the view read: otherwise the writer rewrote it, and the rows
/// decoded would be another commit's. That is `Evicted`.
fn run_rows<R: ReadAt + ?Sized>(
    r: &R,
    last: Option<LastRecord>,
    what: &str,
    run: &CallerRun,
) -> Result<Vec<(i64, Ref)>> {
    let len = r.len_now().map_err(|e| read_failed(what, e))?;
    let gone = || Error::Evicted {
        what: what.to_string(),
    };
    let Some(f) = read_framed(r, run.record, len).map_err(|e| read_failed(what, e))? else {
        return Err(gone());
    };
    if let Some(last) = last {
        if f.end() == last.end && !read_tail(r, last.end).is_ok_and(|t| t == last.tail) {
            return Err(gone());
        }
    }
    let c = decode_commit(&f.meta, f.head.body_len).map_err(|e| {
        corrupt(
            what,
            format!("the caller rows at offset {}: {e:?}", run.record),
        )
    })?;
    match c.ops.get(run.op_index as usize) {
        Some(Op::CallerRows { rows, .. }) => Ok(rows
            .iter()
            .map(|(ts, b)| (*ts, b.at(f.body_start())))
            .collect()),
        _ => Err(corrupt(
            what,
            format!(
                "the record at offset {} holds no caller rows at operation {}",
                run.record, run.op_index
            ),
        )),
    }
}

/// A random v4 UUID in canonical form.
pub(crate) fn mint_uuid() -> Result<String> {
    let mut b: [u8; 16] = super::v6::writer::random_bytes()?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

/// The wall clock now at millisecond resolution, in nanoseconds
/// (FORMAT-v6.md §3.2, documents).
pub(crate) fn wall_now_ms_ns() -> i64 {
    let ns = super::v6::writer::now_ns();
    ns - ns.rem_euclid(1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An encoder that never makes a segment.
    #[cfg(feature = "write")]
    struct NoSegments;

    #[cfg(feature = "write")]
    impl crate::segment::SegmentEncoder for NoSegments {
        fn encode(
            &self,
            _ctx: &crate::segment::EncodeContext<'_>,
            _rows: &[WalRow],
        ) -> crate::segment::EncodeResult {
            Ok(None)
        }
    }

    /// A v5 archive, written by the SQLite store this build keeps for the
    /// converter, is refused by every open with `NotYetOnV6`, and the open
    /// leaves the file as it was.
    #[test]
    fn every_open_of_a_v5_archive_is_refused_as_not_yet_on_v6() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v5.dendro");
        let mut db = super::super::sqlite::ArchiveMut::create(&path).unwrap();
        db.insert_source(&SourceMeta {
            labels: BTreeMap::new(),
            metadata: BTreeMap::new(),
            clock_anchor_wall_ns: 0,
        })
        .unwrap();
        drop(db);
        assert_eq!(sniff(&path).unwrap(), Sniff::Stamped { version: 5 });
        let before = std::fs::read(&path).unwrap();
        let not_yet = |what: &str, e: Error| {
            assert!(
                matches!(&e, Error::NotYetOnV6 { feature } if feature.contains("v5")),
                "{what}: {e:?}"
            );
        };
        not_yet("Archive::open", Archive::open(&path).unwrap_err());
        not_yet("ArchiveMut::open", ArchiveMut::open(&path).unwrap_err());
        not_yet(
            "Archive::open_bytes",
            Archive::open_bytes(before.clone()).unwrap_err(),
        );
        #[cfg(feature = "write")]
        not_yet(
            "Writer::open",
            crate::writer::Writer::open(&path, Box::new(NoSegments)).unwrap_err(),
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "an open changed the file"
        );
    }
}
