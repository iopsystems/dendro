//! The writing side of the log: create (FORMAT-v6.md §9), the writer's open
//! (§8.1), appending a commit and its sync (§3, §7), and index records at
//! the cadence of §4.3 and at close (§4.4).

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::catalog::Catalog;
use super::codec::FileId;
use super::fault::Faults;
use super::index::encode_index;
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
    move |e| Error::Message(format!("failed to {doing} {what}: {e}"))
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

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b)
        .map_err(|e| Error::Message(format!("the OS random source failed: {e}")))?;
    Ok(b)
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// A writing handle on a v6 log. It holds the writer lock for its life.
#[derive(Debug)]
pub(crate) struct LogWriter {
    file: File,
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
    last_full_sync: Instant,
    /// A write or sync failed after `end`: the bytes there are not part of
    /// the log and are truncated before the next append.
    torn_tail: bool,
    /// A record was appended after the last full sync.
    unsynced: bool,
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
        let file_uuid: FileId = random_bytes().map_err(early)?;
        let header = HeaderMeta {
            format_version: FORMAT_VERSION,
            file_uuid,
            rebased_from: None,
            lineage_uuid: random_bytes().map_err(early)?,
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
        let end = index_at + index.len() as u64;
        Ok(LogWriter {
            file,
            path: path.to_path_buf(),
            faults,
            header,
            catalog,
            end,
            next_number: 2,
            newest_index: index_at,
            last_index_len: index.len() as u64,
            since_index_records: 0,
            since_index_bytes: 0,
            last_full_sync: Instant::now(),
            unsynced: false,
            torn_tail: false,
        })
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
            if !sys::is_file_at(&file, path).map_err(io(path, "stat"))? {
                continue;
            }
            let opened = log::open(&file, &what)?;
            if opened.last_kind == Kind::Superseded as u8 {
                continue;
            }
            if opened.catalog.skipped_unknown || opened.header_extra {
                return Err(Error::UnsupportedFeature {
                    what,
                    feature: "a record, operation, index section or field this build skips; \
                              a writer would drop it"
                        .into(),
                });
            }
            let mut w = Self::from_opened(file, path, faults, opened);
            let len = std::io::Seek::seek(&mut &w.file, std::io::SeekFrom::End(0))
                .map_err(io(path, "stat"))?;
            if len > w.end {
                w.truncate_tail()?;
            }
            return Ok(w);
        }
        Err(Error::Message(format!(
            "{what} was replaced {REOPENS} times while opening it for writing"
        )))
    }

    fn from_opened(file: File, path: &Path, faults: Faults, o: Opened) -> LogWriter {
        LogWriter {
            file,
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
            last_full_sync: Instant::now(),
            // The previous writer may have stopped before a full sync.
            unsynced: true,
            torn_tail: false,
        }
    }

    /// Remove bytes after the end of the log (§2.4, §8.1) and sync.
    fn truncate_tail(&mut self) -> Result<()> {
        sys::truncate(&self.file, &self.faults, self.end).map_err(io(&self.path, "truncate"))?;
        sys::sync(&self.file, &self.faults, Durability::Commit).map_err(io(&self.path, "sync"))?;
        self.torn_tail = false;
        Ok(())
    }

    pub(crate) fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    pub(crate) fn header(&self) -> &HeaderMeta {
        &self.header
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
        let how = if self.last_full_sync.elapsed() >= DURABLE_INTERVAL {
            Durability::Full
        } else {
            Durability::Commit
        };
        let written = sys::write_at(&self.file, &self.faults, record, self.end)
            .and_then(|()| sys::sync(&self.file, &self.faults, how));
        if let Err(e) = written {
            self.torn_tail = true;
            let _ = self.truncate_tail();
            return Err(io(&self.path, "append to")(e));
        }
        if how == Durability::Full {
            self.last_full_sync = Instant::now();
            self.unsynced = false;
        } else {
            self.unsynced = true;
        }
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
        Ok(())
    }

    /// A full sync when records were appended since the last one and
    /// [`DURABLE_INTERVAL`] has passed (§7). The writer has no thread of its
    /// own; whatever drives it calls this at least that often.
    pub(crate) fn sync_if_due(&mut self) -> Result<()> {
        if self.unsynced && self.last_full_sync.elapsed() >= DURABLE_INTERVAL {
            sys::sync(&self.file, &self.faults, Durability::Full)
                .map_err(io(&self.path, "sync"))?;
            self.last_full_sync = Instant::now();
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
        sys::sync(&self.file, &self.faults, Durability::Full).map_err(io(&self.path, "sync"))
    }
}
