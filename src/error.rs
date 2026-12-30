//! Errors returned by archive operations.
//!
//! Every fallible operation used to return `Result<_, String>`. That is fine
//! inside one program and costs a library consumer real things: the errors
//! cannot be the `source()` of anything, they cannot be boxed without a
//! wrapper, and — the expensive one — a caller who wants to *behave*
//! differently has to match on message text. "This file is held by another
//! connection" and "the disk is full" were the same type and distinguishable
//! only by substring.
//!
//! The enum is `#[non_exhaustive]`: adding variants is not a breaking change, and
//! a caller that matches must keep a `_` arm.

use std::fmt;
use std::path::PathBuf;

/// The start of an [`Error::UnsupportedFeature`] `feature` about a file's
/// layout: what follows it is the whole explanation, remedy included.
pub(crate) const LAYOUT: &str = "layout: ";

/// This crate's result type.
pub type Result<T> = std::result::Result<T, Error>;

/// An error from an archive operation.
#[non_exhaustive]
#[derive(Debug)]
pub enum Error {
    /// The archive exists already. `create` refuses rather than appending or
    /// truncating, so a caller that wants the next free name can act on this
    /// without parsing the OS's wording.
    AlreadyExists(PathBuf),

    /// The handle cannot write, and this says which kind of cannot.
    ReadOnly(ReadOnly),

    /// The file is a version 4 or 5 archive and this build was compiled
    /// without the `read-v5` feature, which copies such a file forward. A
    /// crate that depends on dendro with `default-features = false` enables
    /// `read-v5` to open these files. Carries the version found.
    ReadV5Disabled {
        /// The version the file is stamped with: 4 or 5.
        found: i64,
    },

    /// The file's schema is one this build does not know. Carries the version
    /// found, so a caller can tell "too new, upgrade dendro" from "too old".
    UnsupportedSchema {
        /// The `user_version` the file carries.
        found: i64,
        /// The schema version this build writes.
        writes: i64,
        /// The oldest schema version this build reads.
        reads: i64,
    },

    /// The archive says its rows were written by one encoder version and the
    /// caller is reading with another. The bytes are the encoder's, so
    /// nothing else can say whether the two agree; refusing is the only
    /// answer that is never silently wrong.
    EncoderMismatch {
        /// The `sources` row the mismatch was found on.
        source_id: i64,
        /// The encoder version recorded when the source was written.
        wrote: String,
        /// The version the reading encoder reports now.
        reading: String,
    },

    /// A resumed source was handed rows at or before the newest row the
    /// source has held, or a resume anchor at or before it: the
    /// wall clock went backwards across the restart, and writing would make
    /// a timeline that runs backwards or collides with itself.
    TimelineBackwards {
        /// The resumed source.
        source_id: i64,
        /// The timestamp that was refused.
        ts: i64,
        /// The newest row the source has held, including one a delete
        /// removed (FORMAT.md §3.7). Every row this session commits must be
        /// stamped after it.
        floor: i64,
    },

    /// A WAL row inserted through
    /// [`ArchiveMut::insert_wal_rows`](crate::archive::ArchiveMut::insert_wal_rows)
    /// or [`Transaction::insert_wal_rows`](crate::archive::Transaction::insert_wal_rows)
    /// at or below its stream's newest row, sealed or live, as the archive
    /// held it before the commit (FORMAT-v6.md §5.1). None of the rows of
    /// that call was written. `ArchiveMut::insert_wal_rows` and
    /// `insert_wal_rows_batch` then write nothing; a transaction is
    /// abandoned if its closure returns the error, and commits the rest of
    /// its work if the closure goes on and returns `Ok`. A reader that tails
    /// a stream by timestamp, such as a replication publisher, has already
    /// passed such a row and would never ship it as a live row.
    OutOfOrder {
        /// The source the row was for.
        source_id: i64,
        /// The row's stream.
        stream: String,
        /// The row's timestamp.
        ts: i64,
        /// The stream's newest row before the commit.
        newest: i64,
    },

    /// A source with this uuid is already in the archive. A uuid is a
    /// source's identity (FORMAT.md §3.1), so a second source with it would
    /// claim to be the first: an insert, a plain copy and a replication
    /// subscriber refuse one; `rewrite::copy_sources_into_as_copies` mints
    /// the copy a fresh uuid instead.
    DuplicateSource {
        /// The uuid.
        uuid: String,
    },

    /// Another connection holds the file and this open needed it to itself,
    /// a [`ArchiveMut::open`](crate::archive::ArchiveMut::open) holds it exclusively and
    /// this open needed any access at all, or another writing handle (a
    /// `Writer` or an `ArchiveMut`) holds the archive's `-lock` file. `what`
    /// names the file.
    InUse {
        /// The file, as the caller named it.
        what: String,
    },

    /// A writing open of a v4 or v5 archive, which converts it in place
    /// (FORMAT-v6.md §14.3), refused because another name links to the
    /// same file: the conversion replaces the file at one name and would
    /// leave the others on the old one. Not retryable.
    /// [`rewrite::copy_forward`](crate::rewrite::copy_forward) to a writable
    /// destination converts it to a new name.
    HardLinked {
        /// The file, as the caller named it.
        what: String,
        /// How many names the file has.
        links: u64,
    },

    /// The file is not a dendro archive: it lacks the v6 magic, or is a
    /// SQLite database without dendro's `application_id`. `what` names the
    /// file (or `<bytes>`), `reason` says which.
    NotAnArchive {
        /// The file, or `<bytes>` for an archive opened from memory.
        what: String,
        /// Which of the three it is.
        reason: String,
    },

    /// The caller's [`SegmentEncoder`](crate::segment::SegmentEncoder) failed.
    /// Its own error is preserved rather than stringified, so a caller can
    /// downcast back to it.
    Encoder {
        /// The stream whose rows it was encoding.
        stream: String,
        /// The encoder's own error, downcastable back to its concrete type.
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    /// The encoder returned a segment that does not describe the rows it was
    /// given. An encoder may drop rows; it may not invent coverage.
    EncoderContract {
        /// The stream whose rows it was encoding.
        stream: String,
        /// What the segment claimed against what the rows hold.
        detail: String,
    },

    /// Not returned by this release: every write goes to a version 6
    /// archive, which holds documents. Earlier releases returned it for a
    /// document written into a version 4 archive.
    SchemaTooOld {
        /// The `user_version` the archive carries.
        found: i64,
        /// The schema version the write needs.
        needs: i64,
    },

    /// A conditional document write found a different current revision
    /// from the one the caller expected: another revision landed after the
    /// caller read the document. See
    /// [`ArchiveMut::put_document_if_current`](crate::archive::ArchiveMut::put_document_if_current).
    DocumentConflict {
        /// The document's kind.
        kind: String,
        /// The document's name.
        name: String,
        /// The uuid of the current revision the caller expected; `None` for
        /// "no current document".
        expected: Option<String>,
        /// The uuid of the current revision the archive holds; `None` when
        /// the document is absent or deleted.
        current: Option<String>,
    },

    /// The writer thread failed, and this is what it failed with.
    ///
    /// Shared rather than owned because every handle on the archive reports the
    /// same failure, and the error is not `Clone` — a caller that wants the
    /// cause can match through it or use [`Error::root`].
    Writer(std::sync::Arc<Error>),

    /// The writer thread is gone and left no error. Usually a handle used after
    /// the archive was joined.
    WriterGone,

    /// SQLite returned an error. `context` names the statement that failed; `source`
    /// keeps SQLite's own error, and with it the result code — which is what
    /// lets a caller (the writer thread, mostly) tell a lock that will clear
    /// from a constraint that will not from a corrupt file that is fatal. See
    /// [`Error::is_retryable`] and [`Error::is_constraint`]. Present with the
    /// `read-v5` feature, which reads v4 and v5 archives to copy them
    /// forward (FORMAT-v6.md §14.2).
    #[cfg(feature = "read-v5")]
    Sqlite {
        /// What was being done, for the message. Empty for a bare conversion.
        context: String,
        /// SQLite's own error, and with it the result code.
        source: rusqlite::Error,
    },

    /// The archive is damaged: a record whose checksums match holds an
    /// operation that is invalid against the catalog before it, or open
    /// found no consistent log. `what` names the file; `detail` says where
    /// and what (FORMAT-v6.md §3, §4.2).
    Corrupt {
        /// The file, or `<bytes>` for an archive opened from memory.
        what: String,
        /// Where the damage is and what it is.
        detail: String,
    },

    /// The archive uses a feature this build does not implement: a record
    /// kind, operation or index section whose code has the high bit set, a
    /// non-zero flag or reserved field, or, for a writing handle, any content
    /// this build would skip (FORMAT-v6.md §2.3). A newer dendro reads it.
    ///
    /// Also a file in a layout the handle was not opened to write
    /// ([`Layout`](crate::archive::Layout)), or an operation a region file
    /// does not take; the message then says what to do instead.
    UnsupportedFeature {
        /// The file, or `<bytes>`.
        what: String,
        /// Which feature, by kind, code or field.
        feature: String,
    },

    /// The file changed under the open or read. An open returns it after
    /// four attempts when the file changed during either of the last two,
    /// or its length or last record differed between the last two
    /// (FORMAT-v6.md §4.2 "Restarts"). A writer that appends, or that
    /// truncates a failed append, restarts an open's attempt in the cases
    /// §4.2 step 6 and "Errors and the length" list; four in a row give
    /// this error.
    ///
    /// A read returns it when a blob fails its CRC and a fresh open of the
    /// file no longer holds the item at the same range (§12.3). In this
    /// build that happens only when the writer removed the record holding
    /// the blob (after a failed write or sync) or punched it, between the
    /// view's refresh and the read. Retryable: refresh or open again.
    ///
    /// A synced read returns it when its open cut at an unsynced commit
    /// failed in four attempts and the file's length moved in the last
    /// (FORMAT-v6.md §12.1). Retryable on the same handle.
    ///
    /// A refresh returns it when another archive was copied into the file
    /// a reader holds, in place (FORMAT-v6.md §12.1): the file then holds
    /// another `file_uuid` or `generation`. In a file of the regions layout
    /// it also returns it when an earlier copy of the same file was written
    /// over it in place and lacks records the handle had read, beyond what
    /// a writer's failed sync can drop (FORMAT-v6-regions §R8.2, "A file
    /// overwritten in place"). So does a synced read, and a blob read of an
    /// item the copy does not hold. Open the path again: a later read of
    /// the same handle can return it again, or, in the regions layout once
    /// a writer has opened the copy and gone on, read the copy's history,
    /// which can lack records the handle returned.
    Evicted {
        /// The file.
        what: String,
    },

    /// [`SourceWriter::sync`](crate::writer::SourceWriter::sync) returns it when
    /// `count` ticks of the source were dropped since the previous `sync` on
    /// that handle, or since the handle was created: each tick's commit
    /// failed after the writer's retries, and the tick is not in the file.
    /// The writer goes on, and the next `sync` reports only ticks dropped
    /// after this one. Not retryable: a second `sync` returns `Ok` without
    /// putting the ticks in the file.
    DroppedTicks {
        /// The source.
        source_id: i64,
        /// The ticks dropped.
        count: u64,
    },

    /// An operation this build does not implement on archive format v6 yet,
    /// named by `feature`: retiring a stream's live rows while keeping
    /// older live rows of the same stream. The archive is unchanged. No
    /// public call returns it: segment adoption refuses a live row at or
    /// below the adopted range first, and a seal retires every live row up
    /// to its `last_ts`.
    #[doc(hidden)]
    NotYetOnV6 {
        /// The operation.
        feature: String,
    },

    /// A writing handle's write, sync, truncate, rename or lock of the
    /// archive file failed. After a failed append the writer truncates the
    /// record back to the end of the log. If that truncate fails too, the
    /// record stays in the file until the writer's next append or the next
    /// writer's open truncates it (FORMAT-v6.md §2.4); meanwhile a reader can
    /// see it, and it disappears from the reader's next view (§12.1). A
    /// failure to read an archive is [`Error::Message`], not this. Retryable
    /// unless the file or media refuses writes; see [`Error::is_retryable`].
    Io {
        /// The file.
        what: String,
        /// The call, for the message: "append to", "sync", "rename".
        doing: String,
        /// The OS's error, and with it the [`std::io::ErrorKind`].
        source: std::io::Error,
    },

    /// Anything else, with the sentence that described it.
    ///
    /// The long tail is deliberately not enumerated: a variant nobody matches
    /// on is a maintenance cost with no benefit, and the ones above are the
    /// ones a caller was observed to need.
    Message(String),
}

/// Why a handle will not write.
///
/// Variants are added without a major version; match with a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReadOnly {
    /// The file is write-protected, or the media is. `Archive::open` reads it.
    Media,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::AlreadyExists(p) => {
                write!(f, "{} already exists", p.display())
            }
            Error::ReadOnly(ReadOnly::Media) => write!(
                f,
                "this archive is on read-only media; open it with `Archive::open` to read it"
            ),
            Error::ReadV5Disabled { found } => write!(
                f,
                "this file is a version {found} archive, which this build cannot open: enable \
                 dendro's read-v5 feature to open v4 and v5 archives"
            ),
            Error::UnsupportedSchema {
                found,
                writes,
                reads,
            } => write!(
                f,
                "unsupported archive schema version {found}: this build writes \
                 v{writes} and reads v{reads}"
            ),
            Error::EncoderMismatch {
                source_id,
                wrote,
                reading,
            } => write!(
                f,
                "source {source_id} was written with encoder version {wrote:?} and is being \
                 read with {reading:?}; the rows are the encoder's bytes, so a different \
                 version is not guaranteed to decode them the same way"
            ),
            Error::TimelineBackwards {
                source_id,
                ts,
                floor,
            } => write!(
                f,
                "source {source_id}: timestamp {ts} is not after the newest row its previous \
                 writer session left ({floor}); the clock went backwards across the restart, \
                 and rows would collide or run backwards"
            ),
            Error::OutOfOrder {
                source_id,
                stream,
                ts,
                newest,
            } => write!(
                f,
                "source {source_id}, stream {stream:?}: a row at {ts} is at or below the \
                 stream's newest row ({newest}); rows of a stream are inserted in timestamp \
                 order across commits"
            ),
            Error::DuplicateSource { uuid } => write!(
                f,
                "a source with uuid {uuid} is already in the archive; a uuid names one source"
            ),
            Error::HardLinked { what, links } => write!(
                f,
                "{what} is a v4 or v5 archive with {links} hard links; a writing open converts \
                 it in place, which would leave the other names on the old file. Remove the \
                 other names, or convert it to a new file with rewrite::copy_forward"
            ),
            Error::InUse { what } => write!(
                f,
                "{what} is held by another connection: an exclusive open needs the file to \
                 itself, nothing can open a file an exclusive handle holds, and one writing \
                 handle at a time holds its -lock file"
            ),
            Error::NotAnArchive { what, reason } => {
                write!(f, "{what}: not a dendro archive: {reason}")
            }
            Error::Encoder { stream, source } => {
                write!(f, "failed to encode a {stream} segment: {source}")
            }
            Error::EncoderContract { stream, detail } => write!(
                f,
                "the encoder returned a segment for {stream} that does not \
                 describe the rows it was given: {detail}"
            ),
            Error::SchemaTooOld { found, needs } => write!(
                f,
                "this archive is schema v{found}, and the write needs v{needs}; an archive is \
                 never migrated in place, so copy it into a new archive (which is v{needs}) \
                 and write there"
            ),
            Error::DocumentConflict {
                kind,
                name,
                expected,
                current,
            } => write!(
                f,
                "document {kind}/{name}: expected current revision {expected:?}, the archive \
                 holds {current:?}; another revision was written after it was read"
            ),
            Error::Corrupt { what, detail } => {
                write!(f, "{what}: the archive is damaged: {detail}")
            }
            Error::UnsupportedFeature { what, feature } => match feature.strip_prefix(LAYOUT) {
                // A layout this handle does not write: the remedy is in
                // the text, and is not a newer dendro.
                Some(detail) => write!(f, "{what}: {detail}"),
                None => write!(
                    f,
                    "{what} uses a feature this build of dendro does not implement \
                     ({feature}); a newer dendro reads it"
                ),
            },
            Error::Evicted { what } => {
                write!(f, "{what} changed under the read; open or refresh it again")
            }
            Error::DroppedTicks { source_id, count } => write!(
                f,
                "{count} tick(s) of source {source_id} were dropped: their commits failed \
                 after the writer's retries, and they are not in the file"
            ),
            Error::Io {
                what,
                doing,
                source,
            } => write!(f, "failed to {doing} {what}: {source}"),
            Error::NotYetOnV6 { feature } => {
                write!(f, "{feature} is not yet implemented on archive format v6")
            }
            Error::Writer(e) => write!(f, "{e}"),
            Error::WriterGone => write!(
                f,
                "the archive writer thread exited before the source finished"
            ),
            #[cfg(feature = "read-v5")]
            Error::Sqlite { context, source } if context.is_empty() => write!(f, "{source}"),
            #[cfg(feature = "read-v5")]
            Error::Sqlite { context, source } => write!(f, "{context}: {source}"),
            Error::Message(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Encoder { source, .. } => Some(&**source),
            Error::Writer(e) => Some(&**e),
            Error::Io { source, .. } => Some(source),
            #[cfg(feature = "read-v5")]
            Error::Sqlite { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// So the long tail of `format!`-built messages keeps working: `?` applies
/// `From`, so an existing `.map_err(|e| format!(...))?` converts on its own.
impl From<String> for Error {
    fn from(m: String) -> Self {
        Error::Message(m)
    }
}

impl From<&str> for Error {
    fn from(m: &str) -> Self {
        Error::Message(m.to_string())
    }
}

#[cfg(feature = "read-v5")]
impl From<rusqlite::Error> for Error {
    fn from(source: rusqlite::Error) -> Self {
        Error::Sqlite {
            context: String::new(),
            source,
        }
    }
}

impl Error {
    /// `map_err` adapter for a SQLite call: `context` names what was being
    /// done, and the result code travels with it.
    #[cfg(feature = "read-v5")]
    pub fn sqlite(context: impl Into<String>) -> impl FnOnce(rusqlite::Error) -> Error {
        let context = context.into();
        move |source| Error::Sqlite { context, source }
    }

    /// SQLite's primary result code, when this error (or the writer failure
    /// it wraps) is SQLite's. `None` for everything else, including a SQLite
    /// error that rusqlite raised without a code.
    #[cfg(feature = "read-v5")]
    pub fn sqlite_code(&self) -> Option<rusqlite::ErrorCode> {
        match self.root() {
            Error::Sqlite {
                source: rusqlite::Error::SqliteFailure(e, _),
                ..
            } => Some(e.code),
            _ => None,
        }
    }

    /// A condition that can clear on its own — a full disk, an I/O error,
    /// an interrupted call, memory pressure, a file that changed under an
    /// open or a read ([`Error::Evicted`]) — so a retry before giving up on
    /// the work can succeed. An [`Error::Io`] is retryable unless the OS
    /// said the file or media refuses writes, or that the call is not
    /// supported. The SQLite codes listed in the source are retryable too;
    /// a v6 archive does not produce them.
    ///
    /// Without the `read-v5` feature only [`Error::Evicted`] and
    /// [`Error::Io`] can be retryable.
    ///
    /// An [`Error::Evicted`] from a refresh of a file that had another
    /// archive copied into it in place, or, in the regions layout, an
    /// earlier copy of the same file, is not one to retry on the same
    /// handle: a retry must open the path again. A retry on the handle
    /// returns it again, or, in the regions layout once a writer has
    /// opened the copy and gone on, reads the copy's history without an
    /// error (FORMAT-v6-regions §R8.2).
    pub fn is_retryable(&self) -> bool {
        match self.root() {
            Error::Evicted { .. } => return true,
            Error::Io { source, .. } => {
                use std::io::ErrorKind::*;
                return !matches!(
                    source.kind(),
                    PermissionDenied | ReadOnlyFilesystem | Unsupported | NotFound
                );
            }
            _ => {}
        }
        #[cfg(not(feature = "read-v5"))]
        return false;
        #[cfg(feature = "read-v5")]
        use rusqlite::ErrorCode::*;
        #[cfg(feature = "read-v5")]
        matches!(
            self.sqlite_code(),
            Some(
                DatabaseBusy
                    | DatabaseLocked
                    | DiskFull
                    | SystemIoFailure
                    | OutOfMemory
                    | OperationInterrupted
                    | SchemaChanged
            )
        )
    }

    /// Whether this is a SQLite constraint violation. This release returns
    /// SQLite errors only from reading a version 4 or 5 file to convert it,
    /// which writes no row, so it is false in practice and for every error a
    /// version 6 archive produces. Always false without the `read-v5`
    /// feature.
    pub fn is_constraint(&self) -> bool {
        #[cfg(not(feature = "read-v5"))]
        return false;
        #[cfg(feature = "read-v5")]
        matches!(
            self.sqlite_code(),
            Some(rusqlite::ErrorCode::ConstraintViolation)
        )
    }

    /// The underlying failure, looking through [`Error::Writer`].
    ///
    /// A failure on the writer thread reaches every handle wrapped, so matching
    /// on the variant a caller cares about would otherwise mean unwrapping by
    /// hand at each site.
    pub fn root(&self) -> &Error {
        match self {
            Error::Writer(inner) => inner.root(),
            other => other,
        }
    }
}

/// Kept so a caller that was matching on text, or storing errors as strings,
/// is not broken by the change.
impl From<Error> for String {
    fn from(e: Error) -> String {
        e.to_string()
    }
}

#[cfg(all(test, feature = "read-v5"))]
mod tests {
    use super::*;
    use std::error::Error as _;

    fn sqlite(code: i32) -> Error {
        Error::from(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code),
            None,
        ))
    }

    /// The writer's whole recovery policy rests on this classification: what
    /// to retry, what to isolate to one source, what to stop on.
    #[test]
    fn classifies_sqlite_result_codes() {
        for code in [
            rusqlite::ffi::SQLITE_BUSY,
            rusqlite::ffi::SQLITE_LOCKED,
            rusqlite::ffi::SQLITE_FULL,
            rusqlite::ffi::SQLITE_IOERR,
            rusqlite::ffi::SQLITE_NOMEM,
            rusqlite::ffi::SQLITE_INTERRUPT,
            rusqlite::ffi::SQLITE_SCHEMA,
        ] {
            let e = sqlite(code);
            assert!(e.is_retryable(), "{code}: {e}");
            assert!(!e.is_constraint(), "{code}: {e}");
        }
        let constraint = sqlite(rusqlite::ffi::SQLITE_CONSTRAINT);
        assert!(constraint.is_constraint() && !constraint.is_retryable());
        // The extended code narrows it and the primary code still classifies.
        let pk = sqlite(rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY);
        assert!(pk.is_constraint());
        for code in [
            rusqlite::ffi::SQLITE_CORRUPT,
            rusqlite::ffi::SQLITE_READONLY,
            rusqlite::ffi::SQLITE_MISUSE,
            rusqlite::ffi::SQLITE_NOTADB,
        ] {
            let e = sqlite(code);
            assert!(!e.is_retryable() && !e.is_constraint(), "{code}: {e}");
        }
        // Not SQLite's at all: never retried.
        assert!(!Error::Message("bad json".into()).is_retryable());
        assert_eq!(Error::Message("x".into()).sqlite_code(), None);
    }

    /// Context wraps keep the code, and the writer's shared wrapper is looked
    /// through — every handle sees the thread's failure wrapped, and must be
    /// able to classify it without unwrapping by hand.
    #[test]
    fn context_and_writer_wrapping_keep_the_code() {
        let wrapped = Error::sqlite("inserting a row")(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        ));
        assert!(wrapped.is_retryable());
        assert!(
            wrapped.to_string().starts_with("inserting a row: "),
            "{wrapped}"
        );
        assert!(wrapped.source().is_some(), "the SQLite error is the source");

        let via_writer = Error::Writer(std::sync::Arc::new(wrapped));
        assert!(via_writer.is_retryable());
        assert_eq!(
            via_writer.sqlite_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );

        // A bare conversion has no context and prints SQLite's message alone.
        let bare = sqlite(rusqlite::ffi::SQLITE_FULL);
        assert!(!bare.to_string().starts_with(": "), "{bare}");
    }
}
