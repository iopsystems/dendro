//! What the copy-forward reads from a v4 or v5 file that the rest of this
//! module's API does not return (FORMAT-v6.md §14.3): the streams a source
//! holds, its bounds, every document revision in id order, and the opens
//! the copy-forward reads through.

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};

use super::{has_table, Archive, IndexLayout, READER_CACHE_SIZE_KIB};
use crate::archive::types::Revision;
use crate::error::{Error, Result};

impl Archive {
    /// The read open of `Archive::open`'s conversion and of
    /// `rewrite::copy_forward` (FORMAT-v6.md §14.2): one
    /// `SQLITE_OPEN_READ_ONLY` connection on `path`, or on the `immutable=1`
    /// URI when `uri` is given, with `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE` set
    /// before anything else and never cleared, so the read adds no byte to
    /// the file. The connection may create `-wal` and `-shm` beside it.
    pub(crate) fn open_for_copy(path: &std::path::Path, uri: Option<&str>) -> Result<Self> {
        let conn = match uri {
            None => Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY),
            Some(uri) => Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
            ),
        }
        .map_err(Error::sqlite(format!(
            "failed to open {} read-only",
            path.display()
        )))?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .map_err(Error::sqlite(format!("failed to open {}", path.display())))?;
        let mut db = Archive {
            conn,
            layout: IndexLayout::Absent,
            checkpoint_if_finished: false,
        };
        db.adopt_schema(&path.display().to_string())?;
        db.set_pragma("cache_size", READER_CACHE_SIZE_KIB)?;
        db.set_pragma("query_only", "1")?;
        Ok(db)
    }

    /// The open of an in-place conversion (FORMAT-v6.md §14.3 step 4): the
    /// write handle's open without its writer lock, which the conversion
    /// holds already: read-write, `locking_mode=EXCLUSIVE`, a 1 s busy
    /// timeout.
    pub(crate) fn open_for_in_place(path: &std::path::Path) -> Result<Self> {
        Self::open_with_cache(path, super::WRITER_CACHE_SIZE_KIB, true)
    }

    /// Run `sql`, for the in-place conversion's transaction and stamp.
    pub(crate) fn execute_batch(&self, sql: &str) -> Result<()> {
        self.conn
            .execute_batch(sql)
            .map_err(Error::sqlite(format!("failed to run {sql}")))
    }

    /// `PRAGMA journal_mode`, lower case.
    pub(crate) fn journal_mode(&self) -> Result<String> {
        self.conn
            .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
            .map(|m| m.to_ascii_lowercase())
            .map_err(Error::sqlite("failed to read journal_mode"))
    }

    /// `PRAGMA wal_checkpoint(TRUNCATE)`: whether it completed, that is,
    /// SQLite reported it was not blocked and copied every frame.
    pub(crate) fn checkpoint_truncate(&self) -> Result<bool> {
        let (busy, log, done): (i64, i64, i64) = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .map_err(Error::sqlite("failed to checkpoint"))?;
        Ok(busy == 0 && log == done)
    }

    /// The streams of `source_id` that hold a segment or a WAL row, by name.
    pub(crate) fn export_streams(&self, source_id: i64) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT stream FROM segments WHERE source_id = ?1 \
                 UNION SELECT stream FROM wal WHERE source_id = ?1 ORDER BY stream",
            )
            .map_err(Error::sqlite("failed to list streams"))?;
        let rows = stmt
            .query_map([source_id], |r| r.get::<_, String>(0))
            .map_err(Error::sqlite("failed to list streams"))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::sqlite("failed to list streams"))
    }

    /// `(kind, name, ts)` of every bound of `source_id` (FORMAT.md §3.7),
    /// none in a file created before the `bounds` table.
    pub(crate) fn export_bounds(&self, source_id: i64) -> Result<Vec<(i64, String, i64)>> {
        if !has_table(&self.conn, "bounds")? {
            return Ok(Vec::new());
        }
        let mut stmt = self
            .conn
            .prepare("SELECT kind, name, ts FROM bounds WHERE source_id = ?1 ORDER BY kind, name")
            .map_err(Error::sqlite("failed to read bounds"))?;
        let rows = stmt
            .query_map([source_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(Error::sqlite("failed to read bounds"))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::sqlite("failed to read bounds"))
    }

    /// Every document revision, in id order; none in a v4 file.
    pub(crate) fn export_documents(&self) -> Result<Vec<Revision>> {
        super::documents::all_revisions(&self.conn)
    }
}
