//! The writing side of the log: create (FORMAT-v6.md §9), the writer's open
//! (§8.1), appending a commit and its sync (§3, §7), and index records at
//! the cadence of §4.3 and at close (§4.4).

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::catalog::Catalog;
use super::codec::FileId;
use super::fault::{FaultPoint, Faults};
use super::index::encode_index;
use super::io::ReadAt;
use super::log::{self, Opened};
use super::ops::{decode_commit, encode_commit, Op};
use super::record::{
    encode, encode_closed, HeaderMeta, Kind, Layout, FORMAT_VERSION, MAGIC, MAX_META,
};
use super::sys::{self, Durability};
use crate::error::{Error, Result};

/// The longest a writer goes without a full sync (§7) while it is appending.
/// [`LogWriter::sync_if_due`] covers a writer that stops appending; the
/// caller that owns the writer's clock calls it.
pub(crate) const DURABLE_INTERVAL: Duration = Duration::from_secs(10);

/// §4.3: an index once the records since the last one total this many
/// bytes, or four times the last index's size if that is larger.
const INDEX_EVERY_BYTES: u64 = 16 << 20;
/// §4.3: an index once this many records follow the last one.
const INDEX_EVERY_RECORDS: u64 = 4096;

/// How many times the writer's open re-opens the path when the file it
/// locked is no longer the one there (§8.1).
const REOPENS: usize = 3;

fn io(what: &Path, doing: &str) -> impl FnOnce(std::io::Error) -> Error {
    let what = what.display().to_string();
    let doing = doing.to_string();
    move |source| Error::Io {
        what,
        doing,
        source,
    }
}

/// Refuse a meta larger than a reader accepts ([`MAX_META`]).
fn check_meta(meta: &[u8]) -> Result<()> {
    if meta.len() as u64 > u64::from(MAX_META) {
        return Err(Error::Message(format!(
            "a record meta of {} bytes exceeds the {MAX_META}-byte limit",
            meta.len()
        )));
    }
    Ok(())
}

/// `N` bytes from the OS random source (§2.1).
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b)
        .map_err(|e| Error::Message(format!("the OS random source failed: {e}")))?;
    Ok(b)
}

/// `N` bytes from the browser's or Node.js's `crypto.getRandomValues`,
/// through getrandom 0.2's `js` backend (the `wasm-js` feature).
#[cfg(all(target_family = "wasm", target_os = "unknown", feature = "wasm-js"))]
pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut b = [0u8; N];
    getrandom_js::getrandom(&mut b)
        .map_err(|e| Error::Message(format!("crypto.getRandomValues failed: {e}")))?;
    Ok(b)
}

/// On `wasm32-unknown-unknown` without the `wasm-js` feature there is no
/// random source this crate can reach. These bytes come from `RandomState`
/// keys and a counter. std on that target seeds the keys from the address
/// of a stack local and of a heap allocation
/// (`std/src/sys/random/unsupported.rs`), which are the same in every run
/// of one build that reaches its first `RandomState::new` by the same path.
/// So the bytes are distinct within a run and the sequence repeats from run
/// to run: two browser sessions of one build mint the same uuids in the
/// same order, and their images share `file_uuid`, `lineage_uuid` and
/// source uuids. A consumer that reopens by lineage would accept one for
/// the other, and a copy that matches sources by uuid would treat distinct
/// sources as one. A browser build that writes archives enables `wasm-js`.
#[cfg(all(
    target_family = "wasm",
    target_os = "unknown",
    not(feature = "wasm-js")
))]
pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let state = std::collections::hash_map::RandomState::new();
    let mut b = [0u8; N];
    for chunk in b.chunks_mut(8) {
        let mut h = state.build_hasher();
        h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        let v = h.finish().to_le_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
    Ok(b)
}

/// The wall clock in nanoseconds since the Unix epoch.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) fn now_ns() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// The wall clock from `Date.now()`, at millisecond resolution (the
/// `wasm-js` feature). `SystemTime::now` panics on this target.
#[cfg(all(target_family = "wasm", target_os = "unknown", feature = "wasm-js"))]
pub(crate) fn now_ns() -> i64 {
    ms_to_ns(js_sys::Date::now())
}

/// Without the `wasm-js` feature this target has no wall clock this crate
/// can read (`SystemTime::now` panics, `std/src/sys/time/unsupported.rs`),
/// so the times a writer stamps (the header's `created_wall_ns`, a
/// document's `created_wall_ns`) are 0.
#[cfg(all(
    target_family = "wasm",
    target_os = "unknown",
    not(feature = "wasm-js")
))]
pub(crate) fn now_ns() -> i64 {
    0
}

/// Milliseconds since the epoch, as `Date.now()` gives them, in
/// nanoseconds; 0 for a value that is not finite.
#[cfg_attr(
    not(all(target_family = "wasm", target_os = "unknown", feature = "wasm-js")),
    allow(dead_code)
)]
fn ms_to_ns(ms: f64) -> i64 {
    if ms.is_finite() {
        // `as` saturates at the i64 bounds.
        (ms.trunc() as i64).saturating_mul(1_000_000)
    } else {
        0
    }
}

/// `Instant::now`, or `None` on `wasm32-unknown-unknown`, where it panics.
/// There the writer is in memory and a sync does nothing, so the full-sync
/// timer has nothing to time.
fn monotonic_now() -> Option<Instant> {
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    {
        Some(Instant::now())
    }
    #[cfg(all(target_family = "wasm", target_os = "unknown"))]
    {
        None
    }
}

/// Where a writer's records go: a locked file, or a growable buffer for an
/// in-memory archive (§11.2), which has no lock and no sync.
#[derive(Debug)]
pub(crate) enum Media {
    File(File),
    Memory(Vec<u8>),
}

impl Media {
    fn write_at(&mut self, faults: &Faults, buf: &[u8], offset: u64) -> std::io::Result<()> {
        match self {
            Media::File(f) => sys::write_at(f, faults, buf, offset),
            Media::Memory(v) => {
                faults.check(FaultPoint::Write)?;
                let start = usize::try_from(offset).map_err(std::io::Error::other)?;
                let end = start + buf.len();
                if v.len() < end {
                    v.resize(end, 0);
                }
                v[start..end].copy_from_slice(buf);
                Ok(())
            }
        }
    }

    fn sync(&self, faults: &Faults, how: Durability) -> std::io::Result<()> {
        match self {
            Media::File(f) => sys::sync(f, faults, how),
            Media::Memory(_) => Ok(()),
        }
    }

    fn truncate(&mut self, faults: &Faults, len: u64) -> std::io::Result<()> {
        match self {
            Media::File(f) => sys::truncate(f, faults, len),
            Media::Memory(v) => {
                v.truncate(usize::try_from(len).map_err(std::io::Error::other)?);
                Ok(())
            }
        }
    }
}

impl ReadAt for Media {
    fn len_now(&self) -> std::io::Result<u64> {
        match self {
            Media::File(f) => f.len_now(),
            Media::Memory(v) => v.len_now(),
        }
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        match self {
            Media::File(f) => f.read_exact_at(buf, offset),
            Media::Memory(v) => v.read_exact_at(buf, offset),
        }
    }
}

/// A writing handle on a v6 log. It holds the writer lock for its life.
#[derive(Debug)]
pub(crate) struct LogWriter {
    media: Media,
    path: PathBuf,
    faults: Faults,
    header: HeaderMeta,
    catalog: Catalog,
    /// Where the next record goes: the end of the log.
    end: u64,
    next_number: u64,
    newest_index: u64,
    last_index_len: u64,
    since_index_records: u64,
    since_index_bytes: u64,
    last_full_sync: Option<Instant>,
    /// Append a sync marker after each commit (§12.1). Set by the store's
    /// writing handle on a file; off for an in-memory archive, which has no
    /// sync and no other reader, and in this layer's own tests.
    sync_markers: bool,
    /// A write or sync failed after `end`: the bytes there are not part of
    /// the log and are truncated before the next append.
    torn_tail: bool,
    /// The last record is a commit with operations and no sync marker
    /// follows it: its marker failed, or the file was opened so. With
    /// `sync_markers`, the next idle sync check writes one
    /// ([`sync_if_due`](Self::sync_if_due)), and so does the switch that
    /// turns markers on ([`mark_synced_commits`](Self::mark_synced_commits)).
    marker_due: bool,
    /// A record was appended after the last full sync.
    unsynced: bool,
    /// `close` ran: a later `close` writes nothing.
    closed: bool,
    /// Sync the file. Off for a conversion's private copy in a temporary
    /// directory (FORMAT-v6.md §14.3), which nothing reads after a crash.
    durable: bool,
}

impl LogWriter {
    /// Create a new archive at `path` (§9): write the magic, a header and an
    /// empty index to `<path>.dendro-create-<16 hex>` under the writer lock,
    /// sync, rename it to `path` without replacing, and sync the directory.
    /// A file at `path` is [`Error::AlreadyExists`]. An error from the
    /// directory sync, after the rename, leaves a valid empty archive at
    /// `path`, and the lock is released with the returned error.
    ///
    /// Where the filesystem has no exclusive rename, the rename is a
    /// `hard_link` of the temporary file to `path` and then a `remove_file`
    /// of the temporary name ([`sys::rename_noreplace`]). If the link
    /// succeeds and the removal fails, create returns the removal's error
    /// and `path` holds a valid empty archive; create then tries once more
    /// to remove the temporary name.
    pub(crate) fn create(path: &Path, faults: Faults) -> Result<LogWriter> {
        if path.symlink_metadata().is_ok() {
            return Err(Error::AlreadyExists(path.to_path_buf()));
        }
        let suffix: [u8; 8] = random_bytes()?;
        let mut tmp = path.as_os_str().to_os_string();
        tmp.push(".dendro-create-");
        for b in suffix {
            tmp.push(format!("{b:02x}"));
        }
        let tmp = PathBuf::from(tmp);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(io(&tmp, "create"))?;
        match Self::create_in(file, &tmp, path, faults.clone()) {
            Ok(w) => Ok(w),
            Err((e, renamed)) => {
                if !renamed {
                    // Best effort: a crash fault refuses it, as a kill
                    // would, and leaves the temporary file (§9).
                    let _ = sys::remove(&tmp, &faults);
                }
                Err(e)
            }
        }
    }

    /// The steps of create after the temporary file exists. The `bool` in
    /// the error says whether the rename happened.
    fn create_in(
        file: File,
        tmp: &Path,
        path: &Path,
        faults: Faults,
    ) -> std::result::Result<LogWriter, (Error, bool)> {
        let early = |e| (e, false);
        if !sys::try_lock(&file)
            .map_err(io(tmp, "lock"))
            .map_err(early)?
        {
            return Err(early(Error::InUse {
                what: tmp.display().to_string(),
            }));
        }
        let (header, catalog, head, index) = Self::first_records().map_err(early)?;
        let index_at = head.len() as u64;
        sys::write_at(&file, &faults, &head, 0)
            .map_err(io(tmp, "write"))
            .map_err(early)?;
        sys::write_at(&file, &faults, &index, index_at)
            .map_err(io(tmp, "write"))
            .map_err(early)?;
        sys::sync(&file, &faults, Durability::Full)
            .map_err(io(tmp, "sync"))
            .map_err(early)?;
        match sys::rename_noreplace(tmp, path, &faults) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(early(Error::AlreadyExists(path.to_path_buf())));
            }
            Err(e) => return Err(early(io(tmp, "rename")(e))),
        }
        sys::sync_dir(path, &faults)
            .map_err(io(path, "sync the directory of"))
            .map_err(|e| (e, true))?;
        Ok(Self::fresh(
            Media::File(file),
            path,
            faults,
            header,
            catalog,
            index_at,
            index.len() as u64,
        ))
    }

    /// The magic and header record, and the empty index after them, of a
    /// new file (§9 step 2), with a new `file_uuid` and `lineage_uuid`.
    #[allow(clippy::type_complexity)]
    fn first_records() -> Result<(HeaderMeta, Catalog, Vec<u8>, Vec<u8>)> {
        let file_uuid: FileId = random_bytes()?;
        let header = HeaderMeta {
            format_version: FORMAT_VERSION,
            file_uuid,
            rebased_from: None,
            lineage_uuid: random_bytes()?,
            created_wall_ns: now_ns(),
            created_by: format!("dendro {}", env!("CARGO_PKG_VERSION")),
        };
        let catalog = Catalog::new(file_uuid);
        let mut head = MAGIC.to_vec();
        head.extend(encode(Kind::Header as u8, 0, 0, &header.encode(), &[]));
        let index_at = head.len() as u64;
        let index = encode(
            Kind::Index as u8,
            1,
            0,
            &encode_index(&catalog, index_at),
            &[],
        );
        Ok((header, catalog, head, index))
    }

    fn fresh(
        media: Media,
        path: &Path,
        faults: Faults,
        header: HeaderMeta,
        catalog: Catalog,
        index_at: u64,
        index_len: u64,
    ) -> LogWriter {
        LogWriter {
            media,
            path: path.to_path_buf(),
            faults,
            header,
            catalog,
            end: index_at + index_len,
            next_number: 2,
            newest_index: index_at,
            last_index_len: index_len,
            since_index_records: 0,
            since_index_bytes: 0,
            last_full_sync: monotonic_now(),
            sync_markers: false,
            marker_due: false,
            unsynced: false,
            torn_tail: false,
            closed: false,
            durable: true,
        }
    }

    /// A new archive written into `file`, which the caller created empty
    /// and holds as it needs to (FORMAT-v6.md §14.3: a conversion's copy).
    /// `name` stands in for a path in errors. With `durable` off, nothing
    /// is synced.
    #[cfg(feature = "read-v5")]
    #[cfg_attr(all(target_family = "wasm", target_os = "unknown"), allow(dead_code))]
    pub(crate) fn create_on(
        file: File,
        name: &Path,
        faults: Faults,
        durable: bool,
    ) -> Result<LogWriter> {
        let (header, catalog, head, index) = Self::first_records()?;
        let index_at = head.len() as u64;
        sys::write_at(&file, &faults, &head, 0).map_err(io(name, "write"))?;
        sys::write_at(&file, &faults, &index, index_at).map_err(io(name, "write"))?;
        let mut w = Self::fresh(
            Media::File(file),
            name,
            faults,
            header,
            catalog,
            index_at,
            index.len() as u64,
        );
        w.durable = durable;
        Ok(w)
    }

    /// The file of a writer on one, after [`close`](Self::close_in_place).
    #[cfg(feature = "read-v5")]
    #[cfg_attr(all(target_family = "wasm", target_os = "unknown"), allow(dead_code))]
    pub(crate) fn into_file(self) -> Option<File> {
        match self.media {
            Media::File(f) => Some(f),
            Media::Memory(_) => None,
        }
    }

    /// A new archive in a growable buffer (§11.2): no file, no lock, no
    /// sync. `name` stands in for a path in errors.
    pub(crate) fn create_in_memory(name: &str, faults: Faults) -> Result<LogWriter> {
        let (header, catalog, mut head, index) = Self::first_records()?;
        let index_at = head.len() as u64;
        head.extend_from_slice(&index);
        Ok(Self::fresh(
            Media::Memory(head),
            Path::new(name),
            faults,
            header,
            catalog,
            index_at,
            index.len() as u64,
        ))
    }

    /// Open the archive at `path` for writing (§8.1): open it read-write,
    /// take the writer lock, check the locked file is the one at the path
    /// and not superseded, find the end of the log, and truncate a torn
    /// tail. A held lock is [`Error::InUse`], and nothing is written.
    pub(crate) fn open(path: &Path, faults: Faults) -> Result<LogWriter> {
        let what = path.display().to_string();
        for _ in 0..REOPENS {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .map_err(io(path, "open"))?;
            if !sys::try_lock(&file).map_err(io(path, "lock"))? {
                return Err(Error::InUse { what });
            }
            faults.locked();
            match Self::adopt_locked(file, path, faults.clone())? {
                Some(w) => return Ok(w),
                None => continue,
            }
        }
        Err(Error::Message(format!(
            "{what} was replaced {REOPENS} times while opening it for writing"
        )))
    }

    /// The rest of [`open`](Self::open) once the writer lock on `file` is
    /// held: `None` when `file` is no longer the file at `path` or is
    /// superseded. An in-place conversion (FORMAT-v6.md §14.3 step 8)
    /// continues here with the lock it took on its copy.
    pub(crate) fn adopt_locked(
        file: File,
        path: &Path,
        faults: Faults,
    ) -> Result<Option<LogWriter>> {
        let what = path.display().to_string();
        {
            if !sys::is_file_at(&file, path).map_err(io(path, "stat"))? {
                return Ok(None);
            }
            let opened = log::open(&file, &what)?;
            if opened.last_kind == Kind::Superseded as u8 {
                return Ok(None);
            }
            if opened.catalog.skipped_unknown || opened.header_extra {
                return Err(Error::UnsupportedFeature {
                    what,
                    feature: "a record, operation, index section or field this build skips; \
                              a writer would drop it"
                        .into(),
                });
            }
            // Only once the file is known to be a v6 archive: beside
            // anything else, `-wal` could be live.
            sys::remove_v5_sidecars(path, &file);
            let mut w = Self::from_opened(Media::File(file), path, faults, opened);
            let len = w.media.len_now().map_err(io(path, "stat"))?;
            if len > w.end {
                // Syncs after truncating.
                w.truncate_tail()?;
            } else {
                // The previous writer may have been killed between a
                // commit's write and its sync. A reader takes every record
                // that has bytes after it as synced (§12.1), so that record
                // is made durable before anything is appended after it.
                w.media
                    .sync(&w.faults, Durability::Commit)
                    .map_err(io(path, "sync"))?;
            }
            // A commit with operations as the last record has no marker after
            // it: its writer was killed between the sync and the marker, or
            // the marker failed. Its marker goes in when markers are turned
            // on, so a publisher can ship it (§2.4).
            w.marker_due = log::commit_ending_at(&w.media, w.end)
                .map_err(io(path, "read"))?
                .is_some_and(|(_, c)| !c.ops.is_empty());
            Ok(Some(w))
        }
    }

    fn from_opened(media: Media, path: &Path, faults: Faults, o: Opened) -> LogWriter {
        LogWriter {
            media,
            path: path.to_path_buf(),
            faults,
            header: o.header,
            catalog: o.catalog,
            end: o.end,
            next_number: o.last_number + 1,
            newest_index: o.newest_index,
            last_index_len: o.newest_index_len,
            since_index_records: o.since_index_records,
            since_index_bytes: o.since_index_bytes,
            last_full_sync: monotonic_now(),
            sync_markers: false,
            marker_due: false,
            // The previous writer may have stopped before a full sync.
            unsynced: true,
            torn_tail: false,
            closed: false,
            durable: true,
        }
    }

    /// Remove bytes after the end of the log (§2.4, §8.1) and sync.
    fn truncate_tail(&mut self) -> Result<()> {
        self.media
            .truncate(&self.faults, self.end)
            .map_err(io(&self.path, "truncate"))?;
        self.media
            .sync(&self.faults, Durability::Commit)
            .map_err(io(&self.path, "sync"))?;
        self.torn_tail = false;
        Ok(())
    }

    pub(crate) fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    pub(crate) fn header(&self) -> &HeaderMeta {
        &self.header
    }

    /// The bytes the records are in, for reading blobs back.
    pub(crate) fn media(&self) -> &Media {
        &self.media
    }

    /// The bytes of an in-memory archive; `None` for a file.
    pub(crate) fn into_memory(self) -> Option<Vec<u8>> {
        match self.media {
            Media::Memory(v) => Some(v),
            Media::File(_) => None,
        }
    }

    /// The path the writer opened or created; the name it was given for an
    /// in-memory archive.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The offset just past the last record.
    pub(crate) fn end(&self) -> u64 {
        self.end
    }

    /// Append `record` (encoded with `self.next_number`) and sync it. On
    /// failure the catalog and `end` are unchanged and the bytes written are
    /// truncated at once, so a commit reported as failed is not in the file
    /// a later open reads. If that truncate fails too (a crash fault, a dead
    /// disk), the next append retries it; until then a reader or a later
    /// writer can still find the record, as after a kill between the write
    /// and its acknowledgement.
    fn append(&mut self, record: &[u8]) -> Result<()> {
        if self.torn_tail {
            self.truncate_tail()?;
        }
        let how = if self
            .last_full_sync
            .is_none_or(|t| t.elapsed() >= DURABLE_INTERVAL)
        {
            Durability::Full
        } else {
            Durability::Commit
        };
        let end = self.end;
        let durable = self.durable;
        let written = self
            .media
            .write_at(&self.faults, record, end)
            .and_then(|()| {
                if durable {
                    self.media.sync(&self.faults, how)
                } else {
                    Ok(())
                }
            });
        if let Err(e) = written {
            self.torn_tail = true;
            let _ = self.truncate_tail();
            return Err(io(&self.path, "append to")(e));
        }
        if how == Durability::Full {
            self.last_full_sync = monotonic_now();
            self.unsynced = false;
        } else {
            self.unsynced = true;
        }
        // Bytes now follow the record before this one.
        self.marker_due = false;
        self.end += record.len() as u64;
        self.next_number += 1;
        Ok(())
    }

    /// Write one commit (§3): check every operation against the catalog,
    /// append the record, sync, and only then apply it. A refused
    /// operation writes nothing. May then append an index (§4.3).
    pub(crate) fn commit<B: AsRef<[u8]>>(&mut self, ops: &[Op<B>]) -> Result<()> {
        let (meta, body) = encode_commit(ops);
        check_meta(&meta)?;
        let decoded = decode_commit(&meta, body.len() as u64).map_err(|e| {
            Error::Message(format!(
                "a commit this build encoded does not decode: {e:?}"
            ))
        })?;
        let layout = Layout::of(
            u32::try_from(meta.len())
                .map_err(|_| Error::Message("commit meta too large".into()))?,
            body.len() as u64,
        )
        .ok_or_else(|| Error::Message("commit too large".into()))?;
        let mut staged = self.catalog.clone();
        staged.apply_commit(self.end, self.end + layout.body_start, &decoded.ops)?;
        let record = encode(
            Kind::Commit as u8,
            self.next_number,
            self.newest_index,
            &meta,
            &body,
        );
        self.append(&record)?;
        self.catalog = staged;
        self.marker_due = !decoded.ops.is_empty();
        self.since_index_records += 1;
        self.since_index_bytes += record.len() as u64;
        if self.since_index_bytes >= INDEX_EVERY_BYTES.max(4 * self.last_index_len)
            || self.since_index_records >= INDEX_EVERY_RECORDS
        {
            // The commit is durable already, so a failed index does not fail
            // it. The counters still say an index is due, and the next
            // commit tries again after truncating what this one left.
            let _ = self.write_index();
        }
        if self.sync_markers && self.marker_due {
            self.mark_synced();
        }
        Ok(())
    }

    /// Append a sync marker after each later commit (§12.1), on a file, and
    /// now when the last record is a commit with operations and no marker:
    /// an open of a file whose writer was killed between a commit's sync
    /// and its marker. The open synced the file first, so that commit is
    /// durable. A failure is left for the next idle sync check.
    pub(crate) fn mark_synced_commits(&mut self) {
        self.sync_markers = matches!(self.media, Media::File(_));
        if self.sync_markers && self.marker_due {
            self.mark_synced();
        }
    }

    /// Append a sync marker (§2.4, §12.1): a `Commit` with no operations,
    /// written without a sync after a commit's sync returned. A reader
    /// takes a commit as synced only once bytes follow it, so this lets a
    /// publisher ship the commit without waiting for the next one. Its
    /// record is 64 bytes. It carries nothing, so it needs no sync of its
    /// own: lost in a crash, it only delays the commit before it until the
    /// next record. A failure is not the commit's: the marker is truncated
    /// away by the next append, as a failed append is, and written again by
    /// the next [`sync_if_due`](Self::sync_if_due) if no record follows the
    /// commit by then.
    fn mark_synced(&mut self) {
        let (meta, body) = encode_commit::<Vec<u8>>(&[]);
        let record = encode(
            Kind::Commit as u8,
            self.next_number,
            self.newest_index,
            &meta,
            &body,
        );
        if self.torn_tail && self.truncate_tail().is_err() {
            return;
        }
        if self
            .media
            .write_at(&self.faults, &record, self.end)
            .is_err()
        {
            self.torn_tail = true;
            let _ = self.truncate_tail();
            return;
        }
        self.unsynced = true;
        // Counted in bytes but not as a record toward `INDEX_EVERY_RECORDS`,
        // so markers do not halve the commits between indexes. An open
        // counts every record after the newest index, markers included,
        // which brings only the first index after it forward.
        self.since_index_bytes += record.len() as u64;
        self.end += record.len() as u64;
        self.next_number += 1;
        self.marker_due = false;
    }

    /// A full sync when records were appended since the last one and
    /// [`DURABLE_INTERVAL`] has passed (§7). The writer has no thread of its
    /// own; whatever drives it calls this at least that often.
    ///
    /// First, a sync marker whose write failed after a commit is written
    /// again (§2.4), so an idle writer's last commit becomes shippable at
    /// the next check rather than at its next commit.
    pub(crate) fn sync_if_due(&mut self) -> Result<()> {
        if self.sync_markers && self.marker_due {
            self.mark_synced();
        }
        if self.unsynced
            && self
                .last_full_sync
                .is_none_or(|t| t.elapsed() >= DURABLE_INTERVAL)
        {
            self.media
                .sync(&self.faults, Durability::Full)
                .map_err(io(&self.path, "sync"))?;
            self.last_full_sync = monotonic_now();
            self.unsynced = false;
        }
        Ok(())
    }

    /// Append an `Index` record of the catalog as of the last record (§4.1).
    pub(crate) fn write_index(&mut self) -> Result<()> {
        self.write_index_meta(encode_index(&self.catalog, self.end))
    }

    /// Append an `Index` whose `LiveRecords` also lists `extra`, as §4.1's
    /// "may be live" allows.
    #[cfg(test)]
    pub(crate) fn write_index_listing_also(&mut self, extra: &[u64]) -> Result<()> {
        let mut live = self.catalog.live_records();
        live.extend(extra.iter().copied());
        self.write_index_listing(live)
    }

    /// Append an `Index` whose `LiveRecords` is `live`, for tests of what
    /// open does with a list that is not the catalog's.
    #[cfg(test)]
    pub(crate) fn write_index_listing(
        &mut self,
        live: std::collections::BTreeSet<u64>,
    ) -> Result<()> {
        self.write_index_meta(super::index::encode_index_listing(
            &self.catalog,
            live,
            self.end,
        ))
    }

    /// Append an `Index` whose meta is the catalog's, changed by `edit`,
    /// for tests of what open does with an index this build cannot read.
    #[cfg(test)]
    pub(crate) fn write_index_with(&mut self, edit: impl FnOnce(&mut Vec<u8>)) -> Result<()> {
        let mut meta = encode_index(&self.catalog, self.end);
        edit(&mut meta);
        self.write_index_meta(meta)
    }

    fn write_index_meta(&mut self, meta: Vec<u8>) -> Result<()> {
        let at = self.end;
        check_meta(&meta)?;
        let record = encode(
            Kind::Index as u8,
            self.next_number,
            self.newest_index,
            &meta,
            &[],
        );
        self.append(&record)?;
        self.newest_index = at;
        self.last_index_len = record.len() as u64;
        self.since_index_records = 0;
        self.since_index_bytes = 0;
        Ok(())
    }

    /// Close cleanly (§4.4): an `Index`, then `Closed`, then a full sync.
    pub(crate) fn close(mut self) -> Result<()> {
        self.close_in_place()
    }

    /// [`close`](Self::close) without consuming the handle, for a `Drop`.
    /// Once it has run, a second call writes nothing.
    pub(crate) fn close_in_place(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.write_index()?;
        let finished = self.catalog.sources.values().all(|s| s.complete);
        let record = encode(
            Kind::Closed as u8,
            self.next_number,
            self.newest_index,
            &encode_closed(finished),
            &[],
        );
        self.append(&record)?;
        if !self.durable {
            return Ok(());
        }
        self.media
            .sync(&self.faults, Durability::Full)
            .map_err(io(&self.path, "sync"))
    }
}

#[cfg(test)]
mod clock_tests {
    use super::*;

    /// The `wasm-js` clock path's conversion of `Date.now()`, which this
    /// host can run: whole milliseconds to nanoseconds, the fraction
    /// dropped, and a value that is not finite as 0 rather than a panic.
    #[test]
    fn date_now_milliseconds_convert_to_nanoseconds() {
        assert_eq!(ms_to_ns(1_700_000_000_123.0), 1_700_000_000_123_000_000);
        assert_eq!(ms_to_ns(1.9), 1_000_000);
        assert_eq!(ms_to_ns(f64::NAN), 0);
        assert_eq!(ms_to_ns(f64::INFINITY), 0);
        assert_eq!(ms_to_ns(1e300), i64::MAX);
    }

    /// The writer keeps no `Instant` where it cannot read one; a missing
    /// reading counts as a full sync being due, which is harmless for the
    /// in-memory writer that target uses.
    #[test]
    fn a_writer_with_no_monotonic_reading_syncs_when_asked() {
        let mut w = LogWriter::create_in_memory("<m>", Faults::none()).unwrap();
        w.last_full_sync = None;
        w.unsynced = true;
        w.sync_if_due().unwrap();
        assert!(!w.unsynced);
    }
}
