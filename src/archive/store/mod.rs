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
#[cfg(test)]
use std::fs::File;
use std::path::Path;

use super::types::*;
use super::v6::catalog::{CallerRun, Catalog, Source, Stream};
use super::v6::codec::FileId;
use super::v6::codec::Ref;
use super::v6::io::{Capped, ReadAt};
use super::v6::log::{self, Opened};
use super::v6::ops::{decode_commit_in, CommitMeta, Op};
use super::v6::record::{read_framed, Framed, HeaderMeta, Kind, MAGIC, TAIL_LEN};
use super::v6::region::open::Regions as RegionsOpened;
use super::v6::region::{self, Mapped, Space};
use super::v6::sys::{self, Handle, OpenHow};
use super::v6::writer::LogWriter;
use super::{SegmentMeta, WalRow};
use crate::error::{Error, Result};

mod copy_read;
mod dense;
mod documents;
#[cfg(any(test, feature = "test-support"))]
mod faults;
mod mutate;
mod space;
mod verify;

#[cfg(any(test, feature = "test-support"))]
pub use faults::Faults;
pub use mutate::{ArchiveMut, Transaction};
#[cfg(any(test, feature = "test-support"))]
pub use space::RebaseWhileWriting;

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
    super::v5_header::sniff_bytes(bytes)
}

/// [`sniff_bytes`] over the first 100 bytes of the file at `path`, or all
/// of it when it is shorter. An I/O error is an error.
///
/// While an in-place conversion of the file runs in this process
/// (FORMAT-v6.md §14.3), this waits for it, up to 5 s, then fails with
/// [`Error::InUse`]: opening and closing a descriptor on the file would
/// release the conversion's locks. While another thread's `Archive::open`
/// conversion reads the file, the descriptor stays open until that read
/// ends, for the same reason.
pub fn sniff(path: &Path) -> Result<Sniff> {
    let counted = super::registry::enter(path)?;
    let head = counted
        .with_file(
            false,
            || sys::open(path, OpenHow::Read),
            |f| super::registry::read_head(f, 100),
        )
        .map_err(|e| Error::Message(format!("failed to open {}: {e}", path.display())))?
        .map_err(|e| Error::Message(format!("failed to read {}: {e}", path.display())))?;
    Ok(sniff_bytes(&head))
}

/// What an open does with a file, from its sniff.
pub(super) enum Format {
    /// v6, or not an archive (which the log layer's open reports).
    V6,
    /// v4 or v5: copied forward (FORMAT-v6.md §14.3).
    #[cfg_attr(not(feature = "read-v5"), allow(dead_code))]
    Older(i64),
}

/// Refuse what an open cannot read: a stamped version other than 4, 5 and
/// 6, and 4 or 5 in a build without the `read-v5` feature, which has no
/// SQLite to copy them forward with ([`Error::ReadV5Disabled`]).
pub(super) fn format_of(sniffed: Sniff) -> Result<Format> {
    match sniffed {
        Sniff::Stamped { version: 6 } | Sniff::NotAnArchive => Ok(Format::V6),
        #[cfg(feature = "read-v5")]
        Sniff::Stamped {
            version: v @ (4 | 5),
        } => Ok(Format::Older(v)),
        #[cfg(not(feature = "read-v5"))]
        Sniff::Stamped {
            version: found @ (4 | 5),
        } => Err(Error::ReadV5Disabled { found }),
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
    File(Handle),
    Bytes(Vec<u8>),
    /// A file whose reads, once armed, run a closure at one of them
    /// ([`Hook`]): a writer changing the file inside a read.
    #[cfg(test)]
    Scripted(Handle, Script),
}

/// When an [`Io::Scripted`] runs its closure once armed.
#[cfg(test)]
#[derive(Clone, Copy)]
enum When {
    /// On the `at`th length read from arming (1 is the next), before it
    /// measures when `before`, else after.
    Len { at: u32, before: bool },
    /// Before the `at`th read of `n` bytes from arming. A read of 12 bytes
    /// is a read of a record's tail ([`read_tail`]); one of 8 bytes is a
    /// read of a record's length alone, as in [`log::commit_ending_at`].
    Read { n: usize, at: u32 },
}

#[cfg(test)]
struct Hook {
    when: When,
    run: Box<dyn FnOnce() + Send>,
}

/// The armed [`Hook`] of an [`Io::Scripted`], if any, and the hooks armed
/// one after another once it has run. Each queued hook counts its `at`
/// from the read after the one that ran the hook before it.
#[cfg(test)]
#[derive(Default)]
struct Script(
    RefCell<Option<Hook>>,
    RefCell<std::collections::VecDeque<Hook>>,
);

#[cfg(test)]
impl std::fmt::Debug for Script {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Script")
    }
}

#[cfg(test)]
impl Script {
    /// Count one length read; the closure, when this is its read and it
    /// runs on this side of the measurement.
    fn on_len(&self, before: bool) -> Option<Box<dyn FnOnce() + Send>> {
        let mut slot = self.0.borrow_mut();
        let hook = slot.as_mut()?;
        let When::Len { at, before: b } = &mut hook.when else {
            return None;
        };
        if *at != 1 || *b != before {
            if !before {
                *at -= 1;
            }
            return None;
        }
        let run = slot.take().map(|h| h.run);
        *slot = self.1.borrow_mut().pop_front();
        run
    }

    /// The closure, when it runs before a read of `n` bytes.
    fn on_read(&self, n: usize) -> Option<Box<dyn FnOnce() + Send>> {
        let mut slot = self.0.borrow_mut();
        let When::Read { n: size, at } = &mut slot.as_mut()?.when else {
            return None;
        };
        if n != *size {
            return None;
        }
        if *at > 1 {
            *at -= 1;
            return None;
        }
        let run = slot.take().map(|h| h.run);
        *slot = self.1.borrow_mut().pop_front();
        run
    }
}

impl ReadAt for Io {
    fn len_now(&self) -> std::io::Result<u64> {
        match self {
            Io::File(f) => f.len_now(),
            Io::Bytes(b) => b.len_now(),
            #[cfg(test)]
            Io::Scripted(f, script) => {
                // A hook queued behind one that runs before this read
                // counts from the next read.
                let ran = script.on_len(true).map(|run| run()).is_some();
                let len = f.len_now();
                if !ran {
                    if let Some(run) = script.on_len(false) {
                        run();
                    }
                }
                len
            }
        }
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        match self {
            Io::File(f) => f.read_exact_at(buf, offset),
            Io::Bytes(b) => b.read_exact_at(buf, offset),
            #[cfg(test)]
            Io::Scripted(f, script) => {
                if let Some(run) = script.on_read(buf.len()) {
                    run();
                }
                f.read_exact_at(buf, offset)
            }
        }
    }
    fn data_from(&self, offset: u64) -> std::io::Result<u64> {
        match self {
            Io::File(f) => f.data_from(offset),
            Io::Bytes(_) => Ok(offset),
            #[cfg(test)]
            Io::Scripted(f, _) => f.data_from(offset),
        }
    }
    fn block_size(&self) -> u64 {
        match self {
            Io::File(f) => ReadAt::block_size(f),
            Io::Bytes(_) => 4096,
            #[cfg(test)]
            Io::Scripted(f, _) => ReadAt::block_size(f),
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
    /// The file's length as the open that built this view read it. A
    /// writer moves the length after each `Index` before it punches
    /// (FORMAT-v6.md §10.1), so while the length is still this, no record
    /// after the view has been punched (§12.1).
    opened_len: u64,
    /// In a region file, the regions the view's offsets resolve through
    /// and the base region it was read from (FORMAT-v6-regions §R8.1).
    regions: Option<RegionsOpened>,
}

impl View {
    /// The tail comes from the open's own read of the last record, not a
    /// second read: a writer may rewrite that record between the two
    /// (§2.4), and a view must not pair one record's catalog with another
    /// record's tail.
    fn of(o: Opened) -> View {
        View {
            header: o.header,
            catalog: o.catalog,
            end: o.end,
            last_number: o.last_number,
            last_kind: o.last_kind,
            last_tail: o.last_tail,
            opened_len: o.len,
            regions: o.regions,
        }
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
    if view.regions.is_some() {
        return refresh_region_view(io, view, what, synced);
    }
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
    let fresh = open_view(io, what, synced)?;
    same_file(&view.header, &fresh.header, what)?;
    *view = fresh;
    Ok(())
}

/// Check that a fresh open of the file a reader holds read the same file as
/// its view (FORMAT-v6.md §12.1). No dendro writer changes a file's
/// `file_uuid` or `generation`: a rebase and a conversion write a new file
/// and rename it over the path. So a header that differs means another
/// archive was copied into the held file in place (`cp backup.dendro
/// a.dendro` onto an existing path), and the path still names the held
/// file, so no successor check ran. That is [`Error::Evicted`]: an open of
/// the path reads the copy. A copy of the same file, which has its
/// `file_uuid` and `generation`, is not told apart from the writer's own
/// appends and truncates; the reader reads it. In a region file
/// [`not_behind`] checks for such a copy.
fn same_file(held: &HeaderMeta, now: &HeaderMeta, what: &str) -> Result<()> {
    if now.file_uuid != held.file_uuid || now.generation != held.generation {
        return Err(Error::Evicted {
            what: what.to_string(),
        });
    }
    Ok(())
}

/// Whether `h`, the header of the file a reader's path names, is a file a
/// rebase wrote after `held`, the header of the file the reader holds
/// (FORMAT-v6.md §12.1). It has the same `lineage_uuid`, another
/// `file_uuid`, a `rebased_from`, and a larger `generation`. Each rebase
/// writes the replaced file's generation plus one, so a chain of rebases
/// the reader missed is followed whatever the wall clock did. A plain copy
/// of the file (FORMAT-v6.md §11.1) renamed over the path is refused
/// while its generation is at most the held one. Each rebase of the
/// restored copy raises its generation by one, and once it is larger than
/// the held one the copy is taken: the reader then reads the copy's
/// history, which may lack commits it already returned. A copy written
/// into the held file in place is not checked here, since the path still
/// names the held file; [`same_file`] covers it.
fn is_successor(held: &HeaderMeta, h: &HeaderMeta) -> bool {
    h.lineage_uuid == held.lineage_uuid
        && h.file_uuid != held.file_uuid
        && h.rebased_from.is_some()
        && h.generation > held.generation
}

/// Open the file from its newest index. With `synced`, a last record that
/// [`held_back`] leaves out is left out: the open is done again over the
/// file cut at that record's start. So is a last record that is no longer
/// the one the open read, which a writer rewrites only after its append
/// failed (§2.4).
///
/// The cut open reads through [`Capped`], whose length is at most the cut,
/// so it never shows the file growing past it. It cannot see the length
/// change that tells a record punched under an open from a damaged one
/// (§10.1, §4.2 "Restarts"). A writer that wrote an index past the cut and
/// punched what the cut view's index names meanwhile makes it report
/// `Corrupt`. So a `Corrupt` from the cut open is not reported at once: the
/// whole open is done again, up to [`CUT_REOPENS`] times. After the last
/// attempt the result is [`Error::Evicted`] when the file's length moved
/// during that attempt or differs from the length after the previous one,
/// and the cut open's `Corrupt` otherwise. A damaged record in a file whose
/// length does not move fails each attempt the same way and ends in
/// `Corrupt`. A record that stays damaged, and that both views name, fails
/// the next attempt's first open, which reports it by §4.2's restart
/// rules (§12.1).
fn open_view(io: &Io, what: &str, synced: bool) -> Result<View> {
    let mut prev_len = None;
    let mut attempt = 0;
    loop {
        let opened = log::open(io, what)?;
        if opened.regions.is_some() {
            return open_region_view(io, opened, what, synced);
        }
        if !synced || opened.last_kind != Kind::Commit as u8 {
            return Ok(View::of(opened));
        }
        // A read past the end of the file means the writer truncated the
        // commit after its sync failed (§2.4): it is held back.
        let framed = match log::commit_ending_at(io, opened.end) {
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => None,
            r => r.map_err(|e| read_failed(what, e))?,
        };
        let keep = match framed {
            Some((f, c)) if f.tail() == opened.last_tail => {
                !held_back(io, &f, &c).map_err(|e| read_failed(what, e))?
            }
            _ => false,
        };
        if keep {
            return Ok(View::of(opened));
        }
        let record_len = u64::from_le_bytes(opened.last_tail[..8].try_into().expect("8 bytes"));
        let cut = Capped {
            inner: io,
            end: opened.end - record_len,
        };
        match log::open(&cut, what) {
            Ok(o) => {
                let mut view = View::of(o);
                view.opened_len = opened.len;
                return Ok(view);
            }
            Err(e @ Error::Corrupt { .. }) => {
                let len = io.len_now().map_err(|e| read_failed(what, e))?;
                if attempt == CUT_REOPENS {
                    let moved = len != opened.len || prev_len.is_some_and(|p| p != opened.len);
                    return Err(if moved {
                        Error::Evicted {
                            what: what.to_string(),
                        }
                    } else {
                        e
                    });
                }
                prev_len = Some(len);
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// How many times [`open_view`] opens the file again after its cut open
/// reported `Corrupt`.
const CUT_REOPENS: usize = 3;

/// Open again a reader's view of a region file, which must be the same
/// file. The open takes the `Index` parts the view has read whose regions
/// still hold the `seq` and nonce they were read under, instead of reading
/// them again (FORMAT-v6-regions §R3.1 "Reading").
fn reopen_region_view(io: &Io, view: &mut View, what: &str, synced: bool) -> Result<()> {
    let seed = view
        .regions
        .as_ref()
        .map(|r| r.parts.clone())
        .unwrap_or_default();
    let opened = log::open_seeded(io, what, &seed).0?;
    same_file(&view.header, &opened.header, what)?;
    not_behind(view, &opened, synced, what)?;
    let fresh = if opened.regions.is_some() {
        open_region_view(io, opened, what, synced)?
    } else {
        open_view(io, what, synced)?
    };
    same_file(&view.header, &fresh.header, what)?;
    *view = fresh;
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// How many times [`not_behind`] found an open behind the view, on
    /// this thread: the simulator never writes an earlier copy over a
    /// file, so it fails a run where this is not 0.
    static NOT_BEHIND_FIRED: Cell<u64> = const { Cell::new(0) };
}

/// Take the count of [`not_behind`]'s `Evicted` on this thread since the
/// last call.
#[cfg(all(any(test, feature = "test-support"), feature = "write"))]
pub(crate) fn take_not_behind_fired() -> u64 {
    NOT_BEHIND_FIRED.with(|n| n.replace(0))
}

/// Check that `fresh`, a new open of the region file a reader holds, is
/// not behind `held`, the reader's view of it (FORMAT-v6-regions §R8.2
/// "A file overwritten in place"). `same_file` cannot tell an earlier
/// copy of the same file restored over it in place: it has the same
/// `file_uuid`, and `generation` is absent in a region file. For a synced
/// view, `fresh` is the open before its cut (`open_region_view`): a
/// failed sync can drop the marker after a synced commit, and the cut
/// then leaves that commit out too.
///
/// `fresh` is behind when:
///
/// - the newest head header it read (its change in progress, or else its
///   base) has a lower `seq` than `held`'s base;
/// - a header or tombstone in its vector holds the `seq` of `held`'s base
///   with another `nonce`;
/// - it reads `held`'s base as its base, and ends more than `slack`
///   records before `held`'s last record;
/// - a later head header in its vector names `held`'s base as its own
///   base, and the log it gives that base (to one less than its
///   `first_number`) ends more than `slack` records before `held`'s last
///   record.
///
/// None of these happens without a restore (and no view outlives a power
/// loss). `held`'s base header had synced before any record of its log
/// was written (§R6.3), and a position's durable value only increases
/// (§R2.7), so a later open finds that header or one with a higher
/// `seq`, and no writer issues its `seq` again (§R8.3). A writer leaves a
/// head region with `prev_end` after its last record whose sync returned
/// and `first_number` one more (§R6.3, §R6.4). In a head region, every
/// record but the owed marker and one failed record follows a sync that
/// returned (§R2.5, §R6.4), so at most two records at the end of a plain
/// view can be dropped pages that a later open, or the later head, does
/// not count. A synced view's last commit with operations is synced; only
/// its marker, or a failed `Index` and the marker before it, can go.
///
/// Any of these is [`Error::Evicted`]: the file holds an earlier state
/// than the one the reader has returned. A restore that drops no more
/// than that slack is read as the writer's dropped pages are. A restore
/// is not seen once the file no longer holds a trace of it: a copy whose
/// writer went on in the same head region past the view's last record (a
/// copy of a cleanly closed file), or whose regions that would show it
/// have all been freed or overwritten.
fn not_behind(held: &View, fresh: &Opened, held_synced: bool, what: &str) -> Result<()> {
    let (Some(h), Some(f)) = (&held.regions, &fresh.regions) else {
        return Ok(());
    };
    let v = h.base.seq;
    let older = f.in_progress.unwrap_or(f.base).seq < v;
    let reissued = f
        .vector
        .headers()
        .any(|x| x.seq == v && x.nonce != h.base.nonce);
    let record_len = u64::from_le_bytes(held.last_tail[..8].try_into().expect("8 bytes"));
    let is_commit = held.last_kind == Kind::Commit as u8;
    let marker = is_commit && record_len == log::MARKER_LEN;
    let slack = match (held_synced, marker, is_commit) {
        (true, false, true) => 0,
        (_, true, _) => 1,
        _ => 2,
    };
    let behind = |last: u64| last.saturating_add(slack) < held.last_number;
    let shorter = f.base.same(&h.base) && behind(fresh.last_number);
    let left_short = f.vector.headers().any(|x| {
        x.role == region::Role::Head
            && x.seq > v
            && x.prev
                .is_some_and(|p| p.seq == v && behind(p.first_number.saturating_sub(1)))
    });
    if older || reissued || shorter || left_short {
        #[cfg(any(test, feature = "test-support"))]
        NOT_BEHIND_FIRED.with(|n| n.set(n.get() + 1));
        return Err(Error::Evicted {
            what: what.to_string(),
        });
    }
    Ok(())
}

/// The log address where the log of the view's head region ends, as the
/// newest head region in `vector` that names it as its base says
/// (FORMAT-v6-regions §R2.5). `None` while no head region names it. A
/// `prev_end` that does not lie in the base gives `Some(0)`, which
/// excludes every record.
fn successor_end(r: &RegionsOpened, vector: &region::Vector) -> Option<u64> {
    let successor = vector
        .headers()
        .filter(|h| {
            h.role == region::Role::Head
                && h.seq > r.base.seq
                && h.prev.is_some_and(|p| p.seq == r.base.seq)
        })
        .max_by_key(|h| h.seq)?;
    let p = successor.prev.expect("a head region");
    Some(r.space.end_to_addr(r.base.seq, p.end).unwrap_or(0))
}

/// Whether a synced view of a region file leaves out the commit framed as
/// `f` with meta `c`, the last record it would take (FORMAT-v6-regions
/// §R2.5). A commit with operations is synced when the record after it,
/// read after it was framed, checks under its region and is numbered one
/// more (its marker, or the next commit), or when its region is not the
/// newest head and it ends at or before the `prev_end` the next head
/// region names, in `vector`. The 4 bytes after it say nothing: a reused
/// region holds an earlier use's bytes there, or zeros where it was
/// punched. A view read to a change in progress's `prev_end` holds only
/// synced commits.
fn region_held_back(
    io: &Io,
    r: &RegionsOpened,
    vector: &region::Vector,
    f: &Framed,
    c: &CommitMeta,
    what: &str,
) -> Result<bool> {
    if c.ops.is_empty() || matches!(io, Io::Bytes(_)) || r.bounded() {
        return Ok(false);
    }
    let m = Mapped {
        inner: io,
        space: &r.space,
        check_headers: false,
    };
    let limit = region::addr(r.base.seq, r.space.region_bytes);
    let next = match read_framed(&m, f.end(), limit) {
        Ok(n) => n,
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => None,
        Err(e) => return Err(read_failed(what, e)),
    };
    if next.is_some_and(|n| f.head.number.checked_add(1) == Some(n.head.number)) {
        return Ok(false);
    }
    Ok(!successor_end(r, vector).is_some_and(|end| f.end() <= end))
}

/// [`open_view`] of a region file, from its open: with `synced`, a last
/// commit that [`region_held_back`] leaves out is left out by opening again
/// with the log cut at its start, under that region's header as this open
/// read it (§R8.3: a reused region makes the capped open `Evicted`). When
/// the writer has moved to another head region meanwhile, the capped open
/// reads that region's log, and its last commit is tested again.
fn open_region_view(io: &Io, opened: Opened, what: &str, synced: bool) -> Result<View> {
    let mut view = View::of(opened);
    for _ in 0..=region::open::RESTARTS {
        if !synced || view.last_kind != Kind::Commit as u8 {
            return Ok(view);
        }
        let r = view.regions.as_ref().expect("a region view");
        let m = Mapped {
            inner: io,
            space: &r.space,
            check_headers: false,
        };
        let framed = match log::commit_ending_at(&m, view.end) {
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => None,
            r => r.map_err(|e| read_failed(what, e))?,
        };
        let held = match framed {
            Some((f, c)) if f.tail() == view.last_tail => {
                region_held_back(io, r, &r.vector, &f, &c, what)?
            }
            _ => true,
        };
        if !held {
            return Ok(view);
        }
        let record_len = u64::from_le_bytes(view.last_tail[..8].try_into().expect("8 bytes"));
        let cap = region::open::Cap {
            at: view.end - record_len,
            region: r.base,
        };
        let mut counts = log::Counts::default();
        let opened =
            region::open::open_capped(io, what, &view.header, &mut counts, Some(&cap), &r.parts)?;
        let capped = opened
            .regions
            .as_ref()
            .is_some_and(|o| o.base.same(&cap.region));
        view = View::of(opened);
        if capped {
            return Ok(view);
        }
    }
    Err(Error::Evicted {
        what: what.to_string(),
    })
}

/// How many times the refresh's probe reads again a header block that
/// does not check and differs from the view's vector (FORMAT-v6-regions
/// §R8.2 step 3).
const PROBE_RE_READS: usize = 3;

/// The refresh's probe (FORMAT-v6-regions §R8.2 step 3): the file's
/// length, then the header block of every position it holds whole, once
/// each. A block that does not check and differs from the view's vector
/// there overlapped a write (§R2.8), and is read again, up to
/// [`PROBE_RE_READS`] times, until a read checks or equals the vector's
/// bytes. `None` when none does: the view is opened again.
fn probe(
    io: &Io,
    r: &RegionsOpened,
    file_uuid: &FileId,
    what: &str,
) -> Result<Option<region::Vector>> {
    let region_bytes = r.space.region_bytes;
    let len = io.len_now().map_err(|e| read_failed(what, e))?;
    let n = region::positions(len, region_bytes);
    let mut slots = Vec::with_capacity(n.min(1 << 16) as usize);
    for p in 0..n {
        let mut reads = 0;
        let slot = loop {
            let s = match region::read_slot(io, p, region_bytes, file_uuid) {
                Ok(Ok(s)) => s,
                Ok(Err(u)) => {
                    return Err(Error::UnsupportedFeature {
                        what: what.to_string(),
                        feature: u.0,
                    })
                }
                Err(e) => return Err(read_failed(what, e)),
            };
            match s {
                region::Slot::Other(h) if Some(h) != r.vector.recorded(p) => {
                    if reads == PROBE_RE_READS {
                        return Ok(None);
                    }
                    reads += 1;
                }
                s => break s,
            }
        };
        slots.push(slot);
    }
    Ok(Some(region::Vector { slots }))
}

/// Whether the probe's vector `pv` shows the writer has moved past the
/// view (FORMAT-v6-regions §R8.2 step 4, its first two bullets):
///
/// - a value with `head_seq` above `h`, or above the bound `b` while the
///   probe took, at the bound's position, the value the bound was recorded
///   with;
/// - a header the view holds is gone: (a) the value at the view's head
///   position, or at its in-progress header's, is not that header; (b) a
///   header or tombstone with `seq` `v` or `h` and another nonce, at any
///   position.
fn probe_moved(r: &RegionsOpened, pv: &region::Vector) -> bool {
    let thr = match r.bound {
        Some(b) if b.holds(pv.slots.get(b.position as usize)) => b.b,
        _ => r.h(),
    };
    if pv.headers().any(|x| x.head_seq > thr) {
        return true;
    }
    let holds = |h: &region::RegionHeader| {
        pv.slots
            .get(h.position as usize)
            .and_then(region::Slot::header)
            .is_some_and(|x| x.same(h))
    };
    if !holds(&r.base) || r.in_progress.is_some_and(|ip| !holds(&ip)) {
        return true;
    }
    let ours =
        |x: &region::RegionHeader| x.same(&r.base) || r.in_progress.is_some_and(|ip| x.same(&ip));
    pv.headers()
        .any(|x| (x.seq == r.v() || x.seq == r.h()) && !ours(x))
}

/// §R8.2 step 4's third bullet: whether the change in progress the view
/// found has completed or its header is gone. Its `Index` is read first,
/// then that position's header **again, after** it: a free of the region
/// writes and syncs its tombstone before it punches the `Index`, so a
/// header read after an `Index` read that did not check finds the
/// tombstone if the change had completed. Reading the header first is
/// defeated by a free between the two reads.
fn in_progress_moved(io: &Io, r: &RegionsOpened, file_uuid: &FileId, what: &str) -> Result<bool> {
    let Some(ip) = r.in_progress else {
        return Ok(false);
    };
    let region_bytes = r.space.region_bytes;
    let m = Mapped {
        inner: io,
        space: &r.space,
        check_headers: false,
    };
    let index_at = region::addr(ip.seq, region::HEADER_BLOCK);
    let checks = match read_framed(&m, index_at, region::addr(ip.seq, region_bytes)) {
        Ok(f) => f.is_some_and(|f| f.head.kind == Kind::Index as u8),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => false,
        Err(e) => return Err(read_failed(what, e)),
    };
    if checks {
        return Ok(true);
    }
    let now = region::read_region_header(io, ip.position, region_bytes, file_uuid)
        .map_err(|e| read_failed(what, e))?;
    Ok(!matches!(now, Ok(Some(h)) if h.same(&ip)))
}

/// A source over one buffer read at log addresses from `at`, under one
/// region's seed: §R8.2 step 5's single re-read.
struct Window<'a> {
    at: u64,
    bytes: &'a [u8],
    seed: u32,
}

impl ReadAt for Window<'_> {
    fn len_now(&self) -> std::io::Result<u64> {
        Ok(self.at + self.bytes.len() as u64)
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        let from = offset
            .checked_sub(self.at)
            .and_then(|o| usize::try_from(o).ok())
            .filter(|&o| o + buf.len() <= self.bytes.len())
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::UnexpectedEof))?;
        buf.copy_from_slice(&self.bytes[from..from + buf.len()]);
        Ok(())
    }
    fn crc_seed(&self, _: u64) -> Option<u32> {
        Some(self.seed)
    }
}

/// §R8.2 step 5: read again, in one read, the view's last record and every
/// record step 2 found (`found`, each with the tail it was framed with);
/// whether each still checks with that tail.
fn tail_still_checks(
    io: &Io,
    r: &RegionsOpened,
    view: &View,
    found: &[(u64, u64, [u8; 12])],
    what: &str,
) -> Result<bool> {
    let record_len = u64::from_le_bytes(view.last_tail[..8].try_into().expect("8 bytes"));
    let Some(start) = view.end.checked_sub(record_len) else {
        return Ok(false);
    };
    let end = found.last().map_or(view.end, |&(_, e, _)| e);
    let m = Mapped {
        inner: io,
        space: &r.space,
        check_headers: false,
    };
    let bytes = match m.read_vec_at(start, (end - start) as usize) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
        Err(e) => return Err(read_failed(what, e)),
    };
    let w = Window {
        at: start,
        bytes: &bytes,
        seed: region::seed_crc(r.base.seq, r.base.nonce),
    };
    let records = std::iter::once((start, view.end, view.last_tail)).chain(found.iter().copied());
    for (at, until, tail) in records {
        match read_framed(&w, at, until) {
            Ok(Some(f)) if f.end() == until && f.tail() == tail => {}
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(e) => return Err(read_failed(what, e)),
        }
    }
    Ok(true)
}

/// Bring a reader's view of a region file forward (FORMAT-v6-regions
/// §R8.2):
///
/// 1. the view's head region must still hold its `seq` and `nonce`, or it
///    was freed or reused under the view, and the view is opened again;
/// 2. read forward from the view's last record, which must still be there,
///    stopping at a change in progress's `prev_end` when the view has one;
/// 3. the probe ([`probe`]);
/// 4. open again if the probe shows the writer has moved past the view
///    ([`probe_moved`]), or the change in progress has completed or its
///    header is gone ([`in_progress_moved`]);
/// 5. read the view's last record and what step 2 found again
///    ([`tail_still_checks`]);
/// 6. present what step 2 found, take the probe's values as the view's
///    vector, and keep the bound only while the probe took its value.
///
/// With `synced`, a last commit [`region_held_back`] leaves out is left out.
fn refresh_region_view(io: &Io, view: &mut View, what: &str, synced: bool) -> Result<()> {
    let r = view.regions.as_ref().expect("a region view");
    let region_bytes = r.space.region_bytes;
    let file_uuid = view.header.file_uuid;
    let base = r.base;
    // Step 1.
    // A region file never shrinks under a writer: a header block past the
    // end means the file was overwritten in place by a shorter one, which
    // the open checks (`not_behind`).
    let now = match region::read_region_header(io, base.position, region_bytes, &file_uuid) {
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return reopen_region_view(io, view, what, synced)
        }
        r => r.map_err(|e| read_failed(what, e))?,
    };
    if !matches!(now, Ok(Some(h)) if h.same(&base)) {
        return reopen_region_view(io, view, what, synced);
    }
    let space = std::sync::Arc::clone(&r.space);
    let m = Mapped {
        inner: io,
        space: &space,
        check_headers: false,
    };
    // Step 2. A view read to a `prev_end` takes nothing after it.
    let limit = if r.bounded() {
        view.end
    } else {
        region::addr(base.seq, region_bytes)
    };
    let eof = |e: &std::io::Error| e.kind() == std::io::ErrorKind::UnexpectedEof;
    if !read_tail(&m, view.end).is_ok_and(|t| t == view.last_tail) {
        return reopen_region_view(io, view, what, synced);
    }
    let mut at = view.end;
    let mut number = view.last_number;
    let mut frames: Vec<Framed> = Vec::new();
    loop {
        let f = match read_framed(&m, at, limit) {
            Ok(Some(f)) if number.checked_add(1) == Some(f.head.number) => f,
            Ok(Some(_)) => return reopen_region_view(io, view, what, synced),
            Ok(None) => match after_lost_marker(&m, view, frames.last(), at, limit) {
                Ok(Some(f)) => f,
                Ok(None) => break,
                Err(e) if eof(&e) => break,
                Err(e) => return Err(read_failed(what, e)),
            },
            Err(e) if eof(&e) => break,
            Err(e) => return Err(read_failed(what, e)),
        };
        number = f.head.number;
        at = f.end();
        frames.push(f);
    }
    // Step 2: the parts an `Index` found here names that the view has not
    // read (§R3.1), and those it has read, each followed by a read of its
    // region's header (§R8.3), and checked as a merge checks them. A part
    // that is gone, does not check or does not merge opens the view again,
    // and the open reports it. An `Index` whose `parts_check_key` equals
    // that of one checked here already is not checked again. The bodies
    // read and the checks count against the parts budget, eight times the
    // file's length plus 1 MiB; past it, the view is opened again, and the
    // open reports the parts budget.
    let mut parts_read = None;
    let mut seen = std::collections::HashSet::new();
    let mut budget = log::search_budget(io.len_now().map_err(|e| read_failed(what, e))?);
    for f in frames.iter().filter(|f| f.head.kind == Kind::Index as u8) {
        let Ok((log::Decoded::Index(mut i), _)) = log::decode(f) else {
            return reopen_region_view(io, view, what, synced);
        };
        if i.parts.is_empty() {
            continue;
        }
        let key = crate::archive::v6::index::parts_check_key(&i);
        if seen.contains(&key) {
            continue;
        }
        let checked = Mapped {
            inner: io,
            space: &space,
            check_headers: true,
        };
        let cache = parts_read.get_or_insert_with(|| r.parts.clone());
        let charge = |n: u64| match budget.checked_sub(n) {
            Some(left) => {
                budget = left;
                Ok(())
            }
            None => Err(()),
        };
        match region::parts::resolve(&checked, &mut i, cache, region::parts::Use::Check, charge) {
            Ok(()) => {}
            Err(region::parts::PartError::Io(e)) if !region::is_gone(&e) => {
                return Err(read_failed(what, e))
            }
            Err(_) => return reopen_region_view(io, view, what, synced),
        }
        seen.insert(key);
    }
    // Step 3.
    let Some(pv) = probe(io, r, &file_uuid, what)? else {
        return reopen_region_view(io, view, what, synced);
    };
    // Step 4.
    if probe_moved(r, &pv) || in_progress_moved(io, r, &file_uuid, what)? {
        return reopen_region_view(io, view, what, synced);
    }
    // Step 5.
    let found: Vec<(u64, u64, [u8; 12])> = frames
        .iter()
        .map(|f| (f.offset, f.end(), f.tail()))
        .collect();
    if !tail_still_checks(io, r, view, &found, what)? {
        return reopen_region_view(io, view, what, synced);
    }
    // An `Index` found here names items by `(seq, offset)`; one that names
    // a region the view's vector does not hold fails to decode, and the
    // view is opened again (§R8.3).
    // A `MoveBlobs` that names a region the vector does not hold, a cold
    // region opened since the view's open, decodes (a commit's `to` may
    // name a region freed since, `Space::move_to_addr`); the view is
    // opened again for it too, and the open reads that region's header.
    let mut decoded = Vec::with_capacity(frames.len());
    for f in &frames {
        match log::decode(f) {
            Ok((d, _)) => {
                if let (log::Decoded::Commit(c), Some(space)) = (&d, f.space.as_deref()) {
                    if names_a_region_outside(&c.ops, space) {
                        return reopen_region_view(io, view, what, synced);
                    }
                }
                decoded.push(d);
            }
            Err(_) => return reopen_region_view(io, view, what, synced),
        }
    }
    // §R2.4: the newest head region's final record's blobs are checked
    // before it is used; a failure is the end of the log.
    if let Some(log::Decoded::Commit(c)) = decoded.last() {
        let f = frames.last().expect("one per decoded");
        let mut ok = true;
        for op in &c.ops {
            super::v6::ops::visit_blobs(op, |b| {
                if ok {
                    ok = read_ref(&m, b.at(f.body_start())).is_ok_and(|r| r.is_ok());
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
            if region_held_back(io, r, &pv, f, c, what)? {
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
                        format!(
                            "record {} at log address {:#x}: {e}",
                            f.head.number, f.offset
                        ),
                    )
                })?;
        }
    }
    // Step 6.
    let keep_bound = r
        .bound
        .is_some_and(|b| b.holds(pv.slots.get(b.position as usize)));
    let r = view.regions.as_mut().expect("a region view");
    r.vector = pv;
    if !keep_bound {
        r.bound = None;
    }
    if let Some(p) = parts_read {
        r.parts = p;
    }
    if let Some(f) = frames.last() {
        view.catalog = catalog;
        view.end = f.end();
        view.last_number = f.head.number;
        view.last_kind = f.head.kind;
        view.last_tail = f.tail();
    }
    Ok(())
}

/// Whether a synced view leaves out the commit framed as `f`, with meta
/// `c`, as the last record it would take (FORMAT-v6.md §2.4, §12.1). A
/// writer appends a record only after the previous commit's sync returned,
/// and truncates a record whose append failed before it writes past it.
/// So a reader takes a commit with operations as synced when a non-zero
/// `sync` word follows it, read after the commit was framed, and the
/// record at its offset is still the one framed. The bytes after it are
/// read here, after the frame: bytes read before it can belong to a longer
/// record the writer has since truncated and replaced. A commit whose sync failed is
/// taken as synced when its truncate failed too and a later writer open
/// wrote its marker, or when a power loss undid a truncate
/// (FORMAT-v6.md §2.4).
///
/// An image in memory holds nothing back: no writer syncs it, and a
/// serialized image is a complete copy.
fn held_back(io: &Io, f: &Framed, c: &CommitMeta) -> std::io::Result<bool> {
    if c.ops.is_empty() || matches!(io, Io::Bytes(_)) {
        return Ok(false);
    }
    // The next record's `sync`, which is not zero. The file is longer than
    // its log while a writer runs (§10.1), so a longer file alone does not
    // show that anything was written after the commit: zeros follow it
    // until the next record.
    let mut sync = [0u8; 4];
    match io.read_exact_at(&mut sync, f.end()) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(true),
        Err(e) => return Err(e),
    }
    if sync == [0; 4] {
        return Ok(true);
    }
    Ok(!read_tail(io, f.end()).is_ok_and(|t| t == f.tail()))
}

/// The record after a lost sync marker at `at` (FORMAT-v6.md §2.4, "A
/// lost sync marker"), where nothing checks: `prev` is the record before
/// `at`, or, when `None`, the view's last record, read again and matched
/// by its tail. `None` when the bytes at `at` are not a lost marker.
fn after_lost_marker<R: ReadAt + ?Sized>(
    io: &R,
    view: &View,
    prev: Option<&Framed>,
    at: u64,
    len: u64,
) -> std::io::Result<Option<Framed>> {
    let read;
    let prev = match prev {
        Some(f) => f,
        None => match log::commit_ending_at(io, at)? {
            Some((f, _)) if f.tail() == view.last_tail => {
                read = f;
                &read
            }
            _ => return Ok(None),
        },
    };
    let Some(next_at) = at.checked_add(log::MARKER_LEN) else {
        return Ok(None);
    };
    let Some(next) = read_framed(io, next_at, len)? else {
        return Ok(None);
    };
    if !log::is_lost_marker(prev, &next) {
        return Ok(None);
    }
    // Read `at` again, now that `next` checked. A writer from 0.9.0-alpha.2
    // or earlier whose marker failed writes its next record X at `at`; if
    // X landed after the read above, `next` is bytes inside X, and X is
    // found now. A current writer writes the marker there, which this read
    // finds too; stepping over it would change nothing. Stopping leaves the view where it is, and the next refresh
    // reads on from it. No test races this: `Io` reads a real file.
    if read_framed(io, at, len)?.is_some() {
        return Ok(None);
    }
    Ok(Some(next))
}

/// The newest index the record ending at `len`, the end of the file,
/// names: itself when it is an index, else its `index_offset`. `None` when
/// the file does not end in a record that frames (a write in progress, a
/// torn tail, or the zeros a writer keeps after the log, §10.1).
fn newest_index_at_end(io: &Io, len: u64) -> std::io::Result<Option<u64>> {
    if len < TAIL_LEN {
        return Ok(None);
    }
    let mut tail = [0u8; TAIL_LEN as usize];
    io.read_exact_at(&mut tail, len - TAIL_LEN)?;
    let record_len = u64::from_le_bytes(tail[..8].try_into().expect("8 bytes"));
    let Some(start) = len.checked_sub(record_len) else {
        return Ok(None);
    };
    let Some(f) = read_framed(io, start, len)? else {
        return Ok(None);
    };
    Ok(Some(if f.head.kind == Kind::Index as u8 {
        start
    } else {
        f.head.index_offset
    }))
}

/// The record length and `meta_crc` of the record that ends at `end`.
fn read_tail<R: ReadAt + ?Sized>(r: &R, end: u64) -> std::io::Result<[u8; 12]> {
    let mut tail = [0u8; 12];
    r.read_exact_at(&mut tail, end - TAIL_LEN)?;
    Ok(tail)
}

fn read_failed(what: &str, e: std::io::Error) -> Error {
    // A region read whose region no longer holds the view's `seq` and
    // `nonce`: the item is gone (FORMAT-v6-regions §R8.3).
    if region::is_gone(&e) {
        return Error::Evicted {
            what: what.to_string(),
        };
    }
    Error::Message(format!("failed to read {what}: {e}"))
}

fn corrupt(what: &str, detail: impl Into<String>) -> Error {
    Error::Corrupt {
        what: what.to_string(),
        detail: detail.into(),
    }
}

/// What [`State::bytes`] reads through.
enum Bytes<'a> {
    Plain(&'a dyn ReadAt),
    Regions(Mapped<'a, Io>),
    /// A region file's writer: its own regions, which nothing else moves.
    Writer(Mapped<'a, super::v6::writer::Media>),
}

impl ReadAt for Bytes<'_> {
    fn len_now(&self) -> std::io::Result<u64> {
        match self {
            Bytes::Plain(r) => r.len_now(),
            Bytes::Regions(m) => m.len_now(),
            Bytes::Writer(m) => m.len_now(),
        }
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        match self {
            Bytes::Plain(r) => r.read_exact_at(buf, offset),
            Bytes::Regions(m) => m.read_exact_at(buf, offset),
            Bytes::Writer(m) => m.read_exact_at(buf, offset),
        }
    }
    fn read_vec_at(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        match self {
            Bytes::Plain(r) => r.read_vec_at(offset, len),
            Bytes::Regions(m) => m.read_vec_at(offset, len),
            Bytes::Writer(m) => m.read_vec_at(offset, len),
        }
    }
    fn data_from(&self, offset: u64) -> std::io::Result<u64> {
        match self {
            Bytes::Plain(r) => r.data_from(offset),
            Bytes::Regions(m) => m.data_from(offset),
            Bytes::Writer(m) => m.data_from(offset),
        }
    }
    fn block_size(&self) -> u64 {
        match self {
            Bytes::Plain(r) => r.block_size(),
            Bytes::Regions(m) => m.block_size(),
            Bytes::Writer(m) => m.block_size(),
        }
    }
    fn space(&self) -> Option<&std::sync::Arc<Space>> {
        match self {
            Bytes::Plain(r) => r.space(),
            Bytes::Regions(m) => m.space(),
            Bytes::Writer(m) => m.space(),
        }
    }
    fn crc_seed(&self, offset: u64) -> Option<u32> {
        match self {
            Bytes::Plain(r) => r.crc_seed(offset),
            Bytes::Regions(m) => m.crc_seed(offset),
            Bytes::Writer(m) => m.crc_seed(offset),
        }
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

    /// The source a catalog's offsets are read from: the file, or in a
    /// region file the log addresses of the view's regions, each read
    /// followed by a check of its region's header (FORMAT-v6-regions
    /// §R8.3).
    fn bytes(&self) -> Bytes<'_> {
        match self {
            State::Reader { io, view } => match &view.regions {
                Some(r) => Bytes::Regions(Mapped {
                    inner: io,
                    space: &r.space,
                    check_headers: true,
                }),
                None => Bytes::Plain(io),
            },
            State::Writer(w) => match w.region_space() {
                Some(space) => Bytes::Writer(Mapped {
                    inner: w.media(),
                    space,
                    check_headers: false,
                }),
                None => Bytes::Plain(w.media()),
            },
        }
    }

    /// The file itself, read by file offset.
    fn raw(&self) -> &dyn ReadAt {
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
    /// The path a reader opened, which it reopens when its file is
    /// superseded by a rebase (§10.6, §12.1); `None` for an image in memory
    /// and a writing handle.
    path: Option<std::path::PathBuf>,
    state: RefCell<State>,
    /// How many `read_snapshot` calls are running on this handle. While
    /// non-zero the view is not refreshed.
    pinned: Cell<u32>,
    /// A reader's view of the synced commits only (FORMAT-v6.md §12.1), for
    /// [`read_synced`](Self::read_synced); built on its first use.
    synced: RefCell<Option<View>>,
    /// The schema version of the v4 or v5 file this handle reads a v6 copy
    /// of (FORMAT-v6.md §14.3).
    converted_from: Option<i64>,
    /// What [`path_refused`](Self::path_refused) returns: set by each
    /// refresh that is not pinned, and `true` from the open of a converted
    /// path.
    refused: Cell<bool>,
    /// Blobs a copy read ahead, oldest region `seq` first, in the view
    /// pinned by the `read_snapshot` it runs in (FORMAT-v6-regions §R9), by
    /// offset: a read of the same reference returns these bytes once.
    /// Emptied when the copy's `restarting` returns and when the outermost
    /// `read_snapshot` returns.
    prefetched: RefCell<BTreeMap<u64, (Ref, Vec<u8>)>>,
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
            "source id {source_id} is outside the range a v6 archive holds (0 to {})",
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
            path: None,
            state: RefCell::new(state),
            pinned: Cell::new(0),
            synced: RefCell::new(None),
            converted_from: None,
            refused: Cell::new(false),
            prefetched: RefCell::new(BTreeMap::new()),
        }
    }

    /// A reader over `io`, the copy of a v4 or v5 file when
    /// `converted_from` is set.
    fn reader(what: String, io: Io, converted_from: Option<i64>) -> Result<Archive> {
        let opened = log::open(&io, &what)?;
        let view = View::of(opened);
        let mut db = Self::from_state(what, State::Reader { io, view });
        db.converted_from = converted_from;
        Ok(db)
    }

    /// A reader over a v6 file already open, for the copy-forward.
    #[cfg(feature = "read-v5")]
    #[cfg_attr(all(target_family = "wasm", target_os = "unknown"), allow(dead_code))]
    pub(crate) fn reader_of_file(
        what: String,
        file: Handle,
        converted_from: Option<i64>,
    ) -> Result<Archive> {
        Self::reader(what, Io::File(file), converted_from)
    }

    /// A reader over a v6 image, for the copy-forward.
    #[cfg(feature = "read-v5")]
    pub(crate) fn reader_of_bytes(
        what: String,
        bytes: Vec<u8>,
        converted_from: Option<i64>,
    ) -> Result<Archive> {
        Self::reader(what, Io::Bytes(bytes), converted_from)
    }

    /// `(kind, name, ts)` of every bound of a source, for the
    /// copy-forward's comparison (FORMAT-v6.md §14.3).
    #[cfg(feature = "read-v5")]
    pub(crate) fn bounds_of(&self, source_id: i64) -> Result<Vec<(u8, String, i64)>> {
        let id = source_id_u32(source_id)?;
        self.with(|c| {
            c.bounds
                .iter()
                .filter(|((sid, _, _), _)| *sid == id)
                .map(|((_, k, n), &ts)| (*k, n.clone(), ts))
                .collect()
        })
    }

    /// The schema version, 4 or 5, of the file this handle reads a v6 copy
    /// of: [`open`](Self::open) and [`open_bytes`](Self::open_bytes) of a v4
    /// or v5 archive copy it forward and read the copy (FORMAT-v6.md §14.3).
    /// `None` for a v6 file.
    pub fn converted_from(&self) -> Option<i64> {
        self.converted_from
    }

    /// Open an existing archive for reading (FORMAT-v6.md §8.2): read-only,
    /// with no lock, no write and no sidecar, so it never blocks a writer and
    /// needs no write access to the file or its directory. A finished
    /// archive and a live one open the same way.
    ///
    /// A v4 or v5 archive (a SQLite file, written by dendro 0.8 and
    /// earlier) is copied forward to v6 (FORMAT-v6.md §14.3), with the
    /// `read-v5` feature: into an unlinked file in
    /// [`std::env::temp_dir`], which the returned handle reads and which is
    /// gone when the handle drops. The source file gains no byte; SQLite's
    /// read-only connection may leave `-wal` and `-shm` beside it. The
    /// handle is a snapshot as of one commit of the source:
    /// [`refresh`](Self::refresh) finds nothing new, and
    /// [`converted_from`](Self::converted_from) returns 4 or 5. Within a
    /// process, and not on Windows, a reopen of an unchanged source reuses
    /// the copy ([`clear_conversion_cache`](crate::archive::clear_conversion_cache)).
    /// The source is read by the rules of FORMAT-v6.md §14.2: on a writable
    /// filesystem the reader must be able to create files beside it, and on
    /// read-only media it is read with SQLite's `immutable=1` only when no
    /// `-wal` or `-journal` is beside it and no writer holds its `-lock`.
    /// Without `read-v5`, such a file is [`Error::ReadV5Disabled`].
    pub fn open(path: &Path) -> Result<Self> {
        #[cfg(feature = "read-v5")]
        if let Format::Older(v) = format_of(sniff(path)?)? {
            if let Some(db) = super::convert::open_path(path, v, None)? {
                db.refused.set(true);
                return Ok(db);
            }
        }
        #[cfg(not(feature = "read-v5"))]
        format_of(sniff(path)?)?;
        #[cfg(feature = "read-v5")]
        super::convert::hooks::reach(super::convert::hooks::Point::AfterV6Sniff, path);
        Self::open_v6(path)
    }

    /// [`open`](Self::open), with a v4 or v5 file's copy written to
    /// `temp_dir` rather than [`std::env::temp_dir`] (FORMAT-v6.md §14.3).
    /// The conversion cache reuses only a copy an earlier call made in the
    /// same `temp_dir`. A v6 file opens as with `open`.
    #[cfg(feature = "read-v5")]
    pub fn open_converting_in(path: &Path, temp_dir: &Path) -> Result<Self> {
        if let Format::Older(v) = format_of(sniff(path)?)? {
            if let Some(db) = super::convert::open_path(path, v, Some(temp_dir))? {
                db.refused.set(true);
                return Ok(db);
            }
        }
        Self::open_v6(path)
    }

    /// The open of a v6 file.
    pub(crate) fn open_v6(path: &Path) -> Result<Self> {
        let what = path.display().to_string();
        // Counted while it opens. Between the sniff and this open the path
        // can come to name a v4 or v5 file that a conversion in this
        // process reads, and closing a descriptor on it would release that
        // conversion's SQLite locks (FORMAT-v6.md §14.3, "In the same
        // process"). So the file is opened through the registry, which keeps
        // that descriptor open while a conversion reads, and the reader
        // keeps a duplicate only of a file with a v6 header. A v6 file is
        // never converted, so the duplicate outlives the count and no
        // conversion waits on it.
        let file = {
            let counted = super::registry::enter(path)?;
            counted
                .with_file(
                    false,
                    || sys::open(path, OpenHow::Read),
                    |f| -> Result<Handle> {
                        log::read_header(f, &what)?;
                        sys::try_clone(f).map_err(|e| read_failed(&what, e))
                    },
                )
                .map_err(|e| Error::Message(format!("failed to open {what}: {e}")))??
        };
        let mut db = Self::reader(what, Io::File(file), None)?;
        // Absolute, so a later change of the working directory does not
        // send the reopen after a rebase to another file. Only a reader of
        // the file at `path` follows it; a converted copy's reader has no
        // path.
        db.path = Some(std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
        Ok(db)
    }

    /// Open an archive image held in memory (FORMAT-v6.md §12.4): the same
    /// open as [`open`](Self::open), over the bytes. Every read is a slice
    /// of them. A v4 or v5 image is copied forward in memory with the
    /// `read-v5` feature (FORMAT-v6.md §14.3), which builds on wasm32: the
    /// image is deserialized into an in-memory SQLite database, copied to a
    /// v6 image, and the SQLite database is dropped, so peak memory is the
    /// input, the SQLite image and the v6 image.
    pub fn open_bytes(bytes: Vec<u8>) -> Result<Self> {
        #[cfg(feature = "read-v5")]
        if let Format::Older(v) = format_of(sniff_bytes(&bytes))? {
            return super::convert::open_bytes(bytes, v);
        }
        #[cfg(not(feature = "read-v5"))]
        format_of(sniff_bytes(&bytes))?;
        Self::reader("<bytes>".to_string(), Io::Bytes(bytes), None)
    }

    /// Bring the view forward to what the file holds now (FORMAT-v6.md
    /// §12.1): apply the records appended since the view, or, when the
    /// view's last record is no longer at its offset, open the file again
    /// from its newest index. A writing handle's view is always current.
    ///
    /// A reader opened by path moves to the file a rebase renamed over the
    /// path (§10.6) when its file ends in `Superseded` or the path names
    /// another file. It takes that file only when it has the same
    /// `lineage_uuid`, a `rebased_from`, and a larger `generation` than
    /// this file: a chain of rebases the reader missed is followed. A plain
    /// copy of the file (FORMAT-v6.md §11.1) renamed over the path is
    /// refused while its generation is at most this file's. Each rebase of
    /// the restored copy raises its generation by one, and once it is larger
    /// than this file's the reader takes it and moves into the copy's
    /// history, which may lack commits it already returned. Otherwise the
    /// reader stays on its file and `refresh` returns `Ok`; it then sees no
    /// later commit, and the caller opens the path again to read the file
    /// there. [`path_refused`](Self::path_refused) then returns `true`,
    /// which tells this case apart from a file with no new commit.
    ///
    /// On Windows a reader moves only when its file ends in `Superseded`:
    /// it does not compare the file it holds with the file the path names,
    /// so a file renamed over the path while its own file goes on unchanged
    /// is not seen (FORMAT-v6.md §12.1).
    ///
    /// A copy written into this handle's file in place (`cp backup.dendro
    /// a.dendro` onto an existing path) leaves the path naming the same
    /// file. When the file then holds a `file_uuid` or `generation` other
    /// than the view's, `refresh` returns [`Error::Evicted`], as does every
    /// later read of the handle; the caller opens the path again to read
    /// the copy. In the linear layout, a copy of this same file is read as
    /// this file, from its newest index, and may lack commits the handle
    /// already returned. In the regions layout, such a copy returns
    /// [`Error::Evicted`] too while the file shows it is behind the
    /// handle's view: it lacks records the handle read, beyond what a
    /// writer's failed sync can drop, or holds the `seq` of the view's head
    /// region under another nonce. Once a writer has opened the copy and
    /// gone on, the file can stop showing that (FORMAT-v6-regions §R8.2,
    /// "A file overwritten in place"), and a refresh then reads the copy
    /// without an error, though it can lack commits the handle returned.
    /// So after an [`Error::Evicted`] open the path again; do not retry on
    /// the handle.
    ///
    /// Every read outside [`read_snapshot`](Self::read_snapshot) does this
    /// first, so a caller rarely needs to.
    pub fn refresh(&self) -> Result<()> {
        if self.pinned.get() > 0 {
            return Ok(());
        }
        let superseded = {
            let mut state = self.state.borrow_mut();
            let State::Reader { io, view } = &mut *state else {
                return Ok(());
            };
            refresh_view(io, view, &self.what, false)?;
            view.last_kind == Kind::Superseded as u8
        };
        if superseded || self.path_moved() {
            self.follow_rebase()?;
        } else if self.path.is_some() {
            self.refused.set(false);
        }
        Ok(())
    }

    /// Whether the last [`refresh`](Self::refresh) found that the path this
    /// handle was opened from leads to no file it follows: the path names a
    /// file that `refresh` refused, or no file. A caller that follows a
    /// live archive by path stops following when this is `true`; to read
    /// what the path names now, it opens the path again. This is not an
    /// error: the handle keeps its file, and every read returns that file's
    /// contents as before.
    ///
    /// Every read outside [`read_snapshot`](Self::read_snapshot) refreshes
    /// first, so a read updates this too. Each refresh sets it anew, so it
    /// returns to `false` once the path again names this handle's file or a
    /// file the handle follows. A `refresh` that returns an error leaves it
    /// as it was. A publisher call can return an error after it has changed
    /// this.
    /// By case:
    ///
    /// - A v6 file opened with [`open`](Self::open) or
    ///   [`open_converting_in`](Self::open_converting_in): `false` from the
    ///   open, and after a refresh that finds the path naming the handle's
    ///   own file, or that moves the handle to a rebase's file. `true` when the
    ///   path names a file the handle did not move to: a plain copy of the
    ///   archive, another archive, a file that is not an archive, or a v4
    ///   or v5 file. Also `true` when the path names no file (it was
    ///   removed, or renamed away), or a file the reader cannot open,
    ///   including for a passing reason such as too many open files; the
    ///   next refresh that opens it sets this anew. `false` when the `stat`
    ///   of the path fails other than with `NotFound` and the handle's file
    ///   does not end in `Superseded`, for example on a directory the
    ///   process cannot search: the refresh then does not compare the
    ///   files.
    ///   `true` too when the handle's own file ends in `Superseded` and the
    ///   path names it, or names a copy of a superseded file. `false`
    ///   after a refresh that opened a rebase's file from the path, found
    ///   that it ends in `Superseded`, and found that the path no longer
    ///   names it (a later rebase renamed its own file over the path in
    ///   between); the next refresh follows the file the path names, or
    ///   sets this anew.
    /// - A handle from `open` or `open_converting_in` of a v4 or v5 file,
    ///   which reads a snapshot copy ([`converted_from`](Self::converted_from)
    ///   is `Some`): `true` from the open, whatever the path names. Such a
    ///   handle never follows the path: it sees no later commit of the v4
    ///   or v5 file, and does not move when a writer converts the file in
    ///   place and rebases it. Opening the path again gives another
    ///   converted handle, also `true`, until the path names a v6 file.
    /// - A handle from [`open_bytes`](Self::open_bytes), converted or not,
    ///   and a writing handle: always `false`. They have no path.
    /// - Inside [`read_snapshot`](Self::read_snapshot) the view is fixed and
    ///   no refresh runs, so this returns what the refresh at the start of
    ///   the outermost `read_snapshot` found.
    ///
    /// On Windows a refresh does not compare the file the handle holds with
    /// the file the path names (see [`refresh`](Self::refresh)), so this is
    /// `true` only for a converted handle and once the handle's file ends
    /// in `Superseded` and the path names no file or a file the handle did
    /// not move to, other than a rebase's file that itself ends in
    /// `Superseded`.
    pub fn path_refused(&self) -> bool {
        self.refused.get()
    }

    /// Whether a reader's path names a file other than the one it holds:
    /// a rebase renamed its file over the path and stopped, or failed,
    /// before appending `Superseded` to the old one (FORMAT-v6.md §10.6,
    /// §12.1). One `fstat` and one `stat` per refresh; while it is `true`
    /// and the reader stays on its file, each refresh also tries to open
    /// the path and read its header, and, when the path names a successor
    /// that ends in `Superseded`, open that file from its newest index
    /// ([`follow_rebase`](Self::follow_rebase)).
    /// `false` for an
    /// image in memory and a writing handle, when the `fstat` fails or the
    /// `stat` fails other than with `NotFound`, and on platforms where
    /// [`super::v6::sys::is_file_at`] cannot compare files. A missing path is `true`;
    /// the reopen then fails and the reader stays on its file.
    fn path_moved(&self) -> bool {
        let Some(path) = &self.path else {
            return false;
        };
        let state = self.state.borrow();
        let file = match &*state {
            State::Reader {
                io: Io::File(f), ..
            } => f,
            #[cfg(test)]
            State::Reader {
                io: Io::Scripted(f, _),
                ..
            } => f,
            _ => return false,
        };
        super::v6::sys::is_file_at(file, path).is_ok_and(|same| !same)
    }

    /// The file this reader holds ends in `Superseded`, or the path names
    /// another file ([`path_moved`](Self::path_moved)): a rebase renamed a
    /// new file over the path (§10.6). Open the path again and read the new
    /// file from here on. The synced view is dropped with the old file and
    /// built again on its next use. A path `File::open` refuses, a file whose
    /// header does not read or names another lineage, and a path that still
    /// names the superseded file leave the handle on the old file, which
    /// holds a complete archive. So does a file a rebase did not write after
    /// the held one ([`is_successor`]), such as an older copy of the archive
    /// restored over the path, and a file that an in-place conversion in
    /// this process is converting (FORMAT-v6.md §14.3), which is not waited
    /// for. A file of this lineage whose log does not open returns the
    /// error; the next refresh tries again.
    fn follow_rebase(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        // A file at the path whose header does not read, or names another
        // lineage (an archive renamed in after the rebase), is not taken as
        // this one's successor: stay on the old file, which is complete.
        // That costs one header read per refresh. A file of this lineage
        // whose log fails to open is an error, returned to the caller.
        // Only a file a rebase wrote after the held one is taken: an older
        // plain copy of the file (FORMAT-v6.md §11.1) restored over the path
        // has the same lineage and would move the reader back. See [`is_successor`].
        //
        // The path may name a v4 or v5 file that another thread is
        // converting, and closing a descriptor on it would release that
        // conversion's SQLite locks (FORMAT-v6.md §14.3, "In the same
        // process"). So the header is read through the registry's
        // descriptor, and the reader keeps a duplicate of that descriptor
        // only when it holds a v6 successor, which no conversion opens.
        // While an in-place conversion of the file at the path runs in this
        // process, this does not wait for it: the file is v4 or v5, and the
        // file a conversion writes has a new lineage and no `rebased_from`,
        // so neither is a successor. The reader stays on its file.
        let held = self.state.borrow().header().clone();
        let Ok(counted) = super::registry::enter_within(path, std::time::Duration::ZERO) else {
            self.refused.set(true);
            return Ok(());
        };
        let what = &self.what;
        let dup = counted.with_file(
            false,
            || sys::open(path, OpenHow::Read),
            |f| match log::read_header(f, what) {
                Ok((_, h, _)) if is_successor(&held, &h) => sys::try_clone(f).ok(),
                _ => None,
            },
        );
        let Ok(Some(file)) = dup else {
            self.refused.set(true);
            return Ok(());
        };
        drop(counted);
        let io = Io::File(file);
        let opened = log::open(&io, &self.what)?;
        if opened.last_kind == Kind::Superseded as u8 {
            let Io::File(f) = &io else {
                unreachable!("opened as a file")
            };
            self.refused.set(names_superseded(f, path));
            return Ok(());
        }
        *self.state.borrow_mut() = State::Reader {
            io,
            view: View::of(opened),
        };
        *self.synced.borrow_mut() = None;
        self.refused.set(false);
        Ok(())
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
        let mut frames: Vec<Framed> = Vec::new();
        let mut number = view.last_number;
        // `len` was read before the frames. A read past the end of the file
        // means the writer has since truncated a record whose append failed
        // (§2.4): open the file again, as for any record that changed.
        let eof = |e: &std::io::Error| e.kind() == std::io::ErrorKind::UnexpectedEof;
        loop {
            let f = match read_framed(io, at, len) {
                Ok(Some(f)) if number.checked_add(1) == Some(f.head.number) => f,
                Ok(Some(_)) => return Ok(false),
                // Nothing checks here: the end of the log, or a lost sync
                // marker, which §4.2 steps over.
                Ok(None) => match after_lost_marker(io, view, frames.last(), at, len) {
                    Ok(Some(f)) => f,
                    Ok(None) => break,
                    Err(e) if eof(&e) => return Ok(false),
                    Err(e) => return Err(read_failed(what, e)),
                },
                Err(e) if eof(&e) => return Ok(false),
                Err(e) => return Err(read_failed(what, e)),
            };
            number = f.head.number;
            at = f.end();
            let last = f.head.kind;
            frames.push(f);
            if last == Kind::Superseded as u8 {
                break;
            }
        }
        if frames.is_empty() {
            // The next record is still being written, or not yet (zeros
            // the writer keeps ahead of the log, §10.1), or a torn tail
            // the next writer removes (§2.4), or it was punched (§10.3):
            // the writer punches a record only once an index after it is
            // durable, so that index lies past the view. When the file
            // ends in a record, that record names the newest index; when
            // it lies past the view, the caller opens the file again from
            // it (§12.1). When the file does not end in a record, the
            // writer moved the length after that index and before the
            // punch, so the view is current only if the length is still
            // the one its open read.
            return match newest_index_at_end(io, len) {
                Ok(Some(newest)) => Ok(newest < view.end),
                Ok(None) => Ok(len == view.opened_len),
                Err(e) if eof(&e) => Ok(false),
                Err(e) => Err(read_failed(what, e)),
            };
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
                if held_back(io, f, c).map_err(|e| read_failed(what, e))? {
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
            view.last_tail = f.tail();
        }
        Ok(true)
    }

    /// Run `f` against a view of the commits a reader takes as synced
    /// (FORMAT-v6.md §2.4, §12.1), fixed for the call as in
    /// [`read_snapshot`](Self::read_snapshot). A writer writes nothing after
    /// a commit until its sync returned, and truncates a failed record
    /// before writing past it; after each commit's sync it appends a sync
    /// marker, an empty commit and the one record written without a sync of
    /// its own (unless an index follows the commit). So a commit with
    /// operations is taken as synced once a non-zero `sync` follows it and
    /// the record at its offset is still the one framed ([`held_back`]),
    /// which §2.4 lists two exceptions to. The view leaves out at most the last
    /// record, while its sync is running, after it failed, or when its
    /// marker is missing. On a writing handle this is `read_snapshot`: its
    /// catalog takes a commit only after the sync returned.
    ///
    /// This handle's own view is put back afterwards; the synced view is
    /// kept beside it and brought forward on each call.
    pub(crate) fn read_synced<T>(&self, f: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        // Twice at most: a synced view that reaches `Superseded` follows the
        // rebase to the path's new file (which replaces the handle's own
        // view too, since its offsets name the old file) and is built again
        // there.
        for attempt in 0..2 {
            let superseded = {
                let mut state = self.state.borrow_mut();
                let State::Reader { io, view } = &mut *state else {
                    drop(state);
                    return self.read_snapshot(f);
                };
                let mut slot = self.synced.borrow_mut();
                match slot.as_mut() {
                    Some(s) => refresh_view(io, s, &self.what, true)?,
                    None => {
                        // A region file's open is checked before a synced
                        // open cuts it (`not_behind`).
                        let fresh = if view.regions.is_some() {
                            let opened = log::open(io, &self.what)?;
                            same_file(&view.header, &opened.header, &self.what)?;
                            not_behind(view, &opened, false, &self.what)?;
                            if opened.regions.is_some() {
                                open_region_view(io, opened, &self.what, true)?
                            } else {
                                open_view(io, &self.what, true)?
                            }
                        } else {
                            open_view(io, &self.what, true)?
                        };
                        same_file(&view.header, &fresh.header, &self.what)?;
                        *slot = Some(fresh);
                    }
                }
                slot.as_ref().expect("set above").last_kind == Kind::Superseded as u8
            };
            if attempt == 1 || self.pinned.get() > 0 {
                break;
            }
            if !superseded && !self.path_moved() {
                if self.path.is_some() {
                    self.refused.set(false);
                }
                break;
            }
            self.follow_rebase()?;
        }
        {
            let mut state = self.state.borrow_mut();
            let State::Reader { view, .. } = &mut *state else {
                unreachable!("a reader above");
            };
            let mut slot = self.synced.borrow_mut();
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

    /// Whether a fresh open of the file finds an index past the end of a
    /// reading handle's view: the writer may have punched what the view
    /// names (FORMAT-v6.md §10.3). `false` for a writing handle, whose view
    /// is the file, and when the fresh open fails.
    pub(super) fn index_past_view(&self) -> Result<bool> {
        let state = self.state.borrow();
        let State::Reader { io, view } = &*state else {
            return Ok(false);
        };
        Ok(log::open(io, &self.what).is_ok_and(|o| o.newest_index >= view.end))
    }

    /// A view of the file as a fresh open finds it now, beside the handle's
    /// own view, which is left as it is. `None` for a writing handle.
    fn fresh_view(&self) -> Result<Option<View>> {
        let state = self.state.borrow();
        let State::Reader { io, .. } = &*state else {
            return Ok(None);
        };
        let opened = log::open(io, &self.what)?;
        Ok(Some(View::of(opened)))
    }

    /// Open the file again from its newest index, whatever the view holds.
    fn reopen(&self) -> Result<()> {
        let mut state = self.state.borrow_mut();
        if let State::Reader { io, view } = &mut *state {
            let opened = log::open(&*io, &self.what)?;
            same_file(&view.header, &opened.header, &self.what)?;
            not_behind(view, &opened, false, &self.what)?;
            *view = View::of(opened);
        }
        Ok(())
    }

    /// Read one blob and check its CRC. The outer error is an I/O failure;
    /// a read past the end of the file is a mismatch (the range was
    /// truncated away).
    fn read_blob(&self, r: Ref) -> Result<std::result::Result<Vec<u8>, Mismatch>> {
        if let Some(bytes) = self.take_prefetched(r) {
            return Ok(Ok(bytes));
        }
        let state = self.state.borrow();
        match read_ref(&state.bytes(), r) {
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
        struct Unpin<'a>(&'a Archive);
        impl Drop for Unpin<'_> {
            fn drop(&mut self) {
                let pinned = &self.0.pinned;
                pinned.set(pinned.get() - 1);
                if pinned.get() == 0 {
                    self.0.prefetched.borrow_mut().clear();
                }
            }
        }
        self.pinned.set(self.pinned.get() + 1);
        let _unpin = Unpin(self);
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

    /// The file's length in bytes (its apparent size). Records are only
    /// appended, and punching frees blocks without shortening the file
    /// (FORMAT-v6.md §10.5), so this is every byte a writer has written
    /// since the last rebase, live or not, plus, while a writer runs, after
    /// one was killed, or after a close on a full volume that could not
    /// shorten the file (FORMAT-v6.md §4.4), the zeros it keeps after the
    /// log, which
    /// FORMAT-v6.md §10.5 bounds; after a failed append of a
    /// 16,776,824-byte record and a small commit they came to a little
    /// over 24 MiB.
    pub fn archive_bytes(&self) -> Result<u64> {
        self.refresh()?;
        let state = self.state.borrow();
        state
            .raw()
            .len_now()
            .map_err(|e| read_failed(&self.what, e))
    }

    /// The archive file's length in 4096-byte pages: live and dead records,
    /// plus, while a writer runs, after one was killed, or after a close on
    /// a full volume that could not shorten the file (FORMAT-v6.md §4.4),
    /// the zeros it keeps after the log (FORMAT-v6.md §10.1). On a writing handle,
    /// [`free`](PageStats::free) counts the pages of records that are dead
    /// or awaiting an index and not yet punched (FORMAT-v6.md §10.2,
    /// §10.7), the partial blocks a punch leaves at a run's ends included.
    /// A reader
    /// does not hold the writer's dead-record state, so for a reader it is
    /// 0.
    pub fn page_stats(&self) -> Result<PageStats> {
        const PAGE: u64 = 4096;
        let len = self.archive_bytes()?;
        let free = match &*self.state.borrow() {
            State::Writer(w) => w
                .space_report()?
                .2
                .map_or(0, |s| (s.dead_bytes + s.awaiting_index_bytes) / PAGE),
            State::Reader { .. } => 0,
        };
        Ok(PageStats {
            pages: u32::try_from(len.div_ceil(PAGE)).unwrap_or(u32::MAX),
            free: u32::try_from(free).unwrap_or(u32::MAX),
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
    /// The copy of a file in the regions layout is in the regions layout,
    /// with the same `region_bytes` (FORMAT-v6-regions §R9): rows, then
    /// segments in order of `last_ts`, then documents, each commit as long
    /// as the head region it starts in has room for, with an `Index` at
    /// each region start and before `Closed`. A reader of such a file reads
    /// the blobs ahead of the writes, oldest region first, up to 256 MiB.
    /// Such a copy is at least one whole region long.
    ///
    /// A copy of a region file can fail where the source did not: the copy
    /// writes rows, caller rows and clock offsets before the segments, so a
    /// segment is written beside an `Index` that holds all of them. A
    /// segment, a document or one row (a caller row with its name) that
    /// filled most of a region beside a small `Index` in the source does
    /// not fit once entries that stay in the `Index`, such as clock offsets
    /// or a large metadata map, have grown it; the copy is then refused,
    /// and writes no file. Several rows that do not fit together are
    /// written in smaller operations. Each caller-row operation of the
    /// copy adds an entry to the `Index`, so many small caller rows can
    /// also be refused when the `Index` leaves only a few KiB of a region.
    ///
    /// Runs beside a writer without pausing it. When a blob it needs is
    /// gone under it ([`Error::Evicted`]), it opens the file again and
    /// starts again, three runs in all, then returns that error; inside a
    /// [`read_snapshot`](Self::read_snapshot) it runs once, since opening
    /// again would move the caller's view.
    pub fn snapshot_into(&self, dest: &Path) -> Result<()> {
        dense::snapshot_into(self, dest)
    }

    /// The bytes [`snapshot_into`](Self::snapshot_into) writes, in memory.
    /// [`open_bytes`](Self::open_bytes) reads them. Of a linear file, that
    /// is exactly its log. Of a region file, it is whole regions: at least
    /// one, so an empty file of 128 MiB regions serializes to 128 MiB and
    /// 4 KiB. It fails where `snapshot_into` does.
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
    ///
    /// On a reading handle, a writer in another handle punches the records
    /// an index stops listing, so the view can name bytes that are gone.
    /// When the view has problems and the file holds an index past it, the
    /// view is refreshed and verified again, up to three times. The same
    /// problems in two views in a row are reported. Inside
    /// [`read_snapshot`](Self::read_snapshot), whose view does not move,
    /// and after three views with differing problems, the result is
    /// [`Error::Evicted`]: call again.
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
            &state.bytes(),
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
                &state.bytes(),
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
    let buf = match r.read_vec_at(at.offset, at.len as usize) {
        Ok(buf) => buf,
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(Err(Mismatch)),
        Err(e) => return Err(e),
    };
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
        // The tail as framed, not a second read: the record can be
        // rewritten between the two.
        if f.end() == last.end && f.tail() != last.tail {
            return Err(gone());
        }
    }
    let c = decode_commit_in(&f.meta, f.head.body_len, f.space.as_deref()).map_err(|e| {
        corrupt(
            what,
            format!("the caller rows at offset {}: {e:?}", run.record),
        )
    })?;
    match c.ops.get(run.op_index as usize) {
        Some(Op::CallerRows { rows, .. } | Op::CarryCallerRows { rows, .. }) => Ok(rows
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

/// Whether a `MoveBlobs` among `ops` names a region `space` does not
/// hold (FORMAT-v6-regions §R8.3).
fn names_a_region_outside(ops: &[Op<super::v6::codec::Blob>], space: &Space) -> bool {
    ops.iter().any(|op| match op {
        Op::MoveBlobs { moves } => moves.iter().any(|m| {
            space
                .region(super::v6::region::seq_of(m.to.offset))
                .is_none()
        }),
        _ => false,
    })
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

/// For a reader whose `follow_rebase` opened the path's successor `f` and
/// found that it ends in `Superseded`: whether the path still names `f`, so
/// the path is refused. A path that names a copy of the superseded file is
/// refused. When a later rebase superseded `f` after renaming its own file
/// over the path, the path names that file, which the next refresh
/// follows, so this is `false`. Where `is_file_at` cannot compare files
/// (not unix) it is `false`.
fn names_superseded(f: &Handle, path: &Path) -> bool {
    cfg!(unix) && sys::is_file_at(f, path).is_ok_and(|same| same)
}

#[cfg(test)]
mod copy_size_tests;
#[cfg(test)]
pub(super) mod copy_tests;
#[cfg(test)]
mod cut_open_tests;
#[cfg(all(test, feature = "write"))]
mod region_clean_tests;
#[cfg(all(test, feature = "write"))]
mod region_cleaner_tests;
#[cfg(test)]
mod region_overwrite_tests;
#[cfg(test)]
mod region_parts_tests;
#[cfg(test)]
mod region_tests;
#[cfg(test)]
mod region_writer_tests;
#[cfg(all(test, feature = "write"))]
mod synced_lost_marker_tests;
#[cfg(test)]
mod transaction_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn seed() -> SourceMeta {
        SourceMeta {
            labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
            metadata: BTreeMap::new(),
            clock_anchor_wall_ns: 0,
        }
    }

    fn row(ts: i64, len: usize) -> WalRow {
        WalRow {
            stream: "s".to_string(),
            ts,
            wall_offset: 0,
            row: vec![ts as u8; len],
        }
    }

    /// FORMAT-v6.md §10.1, §12.1: a writer keeps zeros after its log, so a
    /// reader whose view ends where the next record was punched reads
    /// zeros there, and the file does not end in a record that names the
    /// newest index. The writer moved the length after that index, before
    /// the punch, so the refresh opens the file again and sees the state
    /// the index holds.
    #[cfg(unix)]
    #[test]
    fn a_refresh_whose_next_record_was_punched_behind_a_zero_tail_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.dendro");
        let mut db = ArchiveMut::create(&path).unwrap();
        let id = db.insert_source(&seed()).unwrap();
        db.insert_wal_rows(id, &[row(1, 64)]).unwrap();
        let reader = Archive::open(&path).unwrap();
        assert!(!reader.read_sources().unwrap()[0].complete);
        let view_end = match &*reader.state.borrow() {
            State::Reader { view, .. } => view.end,
            State::Writer(_) => unreachable!(),
        };
        // A state-only commit (dead once an index follows it) and its
        // marker, then an index.
        db.mark_complete(id).unwrap();
        let index_at = {
            let mut state = db.db.state.borrow_mut();
            let State::Writer(w) = &mut *state else {
                unreachable!()
            };
            let at = w.end();
            w.write_index().unwrap();
            at
        };
        let len = std::fs::metadata(&path).unwrap().len();
        assert!(len > index_at, "zeros follow the log");
        // The punch of the records between the view and the index, as the
        // reader reads it: zeros.
        {
            use std::os::unix::fs::FileExt;
            let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.write_all_at(&vec![0u8; (index_at - view_end) as usize], view_end)
                .unwrap();
        }
        assert!(reader.read_sources().unwrap()[0].complete);
    }

    /// FORMAT-v6.md §10.1: a clean close truncates the file to its log, so
    /// the next writer extends from where the previous one did. Each
    /// writing handle adds its own offset to the lengths it extends to, so
    /// a reader that read the first writer's length sees the second
    /// writer's as a change and opens the file again, rather than keeping a
    /// view whose next record the close punched.
    #[cfg(unix)]
    #[test]
    fn a_reader_sees_a_second_writer_after_a_close_punched_past_its_view() {
        use super::super::v6::fault::Faults;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.dendro");
        let first = Faults::none();
        first.set_len_salt(Some(8));
        let mut db = ArchiveMut::create_with(&path, first).unwrap();
        let id = db.insert_source(&seed()).unwrap();
        db.insert_wal_rows(id, &[row(1, 64)]).unwrap();
        let reader = Archive::open(&path).unwrap();
        assert_eq!(reader.read_sources().unwrap().len(), 1);
        let view_end = match &*reader.state.borrow() {
            State::Reader { view, .. } => view.end,
            State::Writer(_) => unreachable!(),
        };
        db.mark_complete(id).unwrap();
        drop(db);
        // The close ends in its index and `Closed`; the punch of what lies
        // between the view and that index, as the reader reads it: zeros.
        let bytes = std::fs::read(&path).unwrap();
        let closed = read_tail(&bytes, bytes.len() as u64).unwrap();
        let closed_at = bytes.len() as u64 - u64::from_le_bytes(closed[..8].try_into().unwrap());
        let index_at = u64::from_le_bytes(
            bytes[closed_at as usize + 16..closed_at as usize + 24]
                .try_into()
                .unwrap(),
        );
        {
            use std::os::unix::fs::FileExt;
            let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.write_all_at(&vec![0u8; (index_at - view_end) as usize], view_end)
                .unwrap();
        }
        let second = Faults::none();
        second.set_len_salt(Some(16));
        let mut db = ArchiveMut::open_with(&path, second).unwrap();
        db.insert_source(&seed()).unwrap();
        let sources = reader.read_sources().unwrap();
        assert_eq!(sources.len(), 2);
        assert!(sources[0].complete);
        drop(db);
    }

    fn file_len(path: &Path) -> u64 {
        std::fs::metadata(path).unwrap().len()
    }

    fn one_tick_segment(ts: i64) -> SegmentMeta {
        SegmentMeta {
            rows: 1,
            first_ts: ts,
            last_ts: ts,
        }
    }

    /// FORMAT-v6.md §10.1, §10.3: on a full volume the writer cannot write
    /// the zeros that move the length after an index, but each index still
    /// moves it, so the punch after it runs and retention frees space. Two
    /// models of a full volume:
    /// - every zero write fails and a growth of the length succeeds (it
    ///   allocates no data block);
    /// - as measured on APFS: until a punch frees a block, every zero write,
    ///   growth of the length, and write over a hole or past the end fails,
    ///   so the writer first punches a block of the zeros after its log.
    ///   The volume is filled again after each round's punches, so every
    ///   round after the first writes its records and index, and punches,
    ///   after an earlier round already punched zeros after the log.
    #[cfg(unix)]
    #[test]
    fn retention_frees_space_when_the_zeros_cannot_be_written() {
        use super::super::v6::fault::Faults;
        for apfs in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("full.dendro");
            let faults = Faults::none();
            let mut db = ArchiveMut::create_with(&path, faults.clone()).unwrap();
            let id = db.insert_source(&seed()).unwrap();
            assert!(file_len(&path) > 8 << 20, "zeros follow the log");
            if !apfs {
                faults.set_fail_allocate(true);
            }
            let seg = vec![5u8; 128 << 10];
            let mut ts = 0i64;
            for round in 0..4 {
                if apfs {
                    // Full, or full again after the last round's punches.
                    faults.set_volume_full(true);
                }
                for _ in 0..8 {
                    ts += 1;
                    db.insert_wal_rows(id, &[row(ts, 8)]).unwrap();
                    db.insert_segment(id, "s", ts as u64, &one_tick_segment(ts), &seg)
                        .unwrap();
                }
                db.evict_before(id, ts + 1).unwrap();
                let len = file_len(&path);
                let freed = db.reclaim().unwrap();
                assert!(
                    freed >= 512 << 10,
                    "apfs {apfs} round {round}: freed {freed}"
                );
                assert!(
                    file_len(&path) > len,
                    "apfs {apfs} round {round}: the index moved the length"
                );
            }
            drop(db);
            let r = Archive::open(&path).unwrap();
            assert!(r.read_segment_meta(id, "s").unwrap().is_empty());
            assert!(r.verify(crate::archive::Depth::Full).unwrap().is_sound());
        }
    }

    /// FORMAT-v6.md §10.1, §12.1, §12.3: the writer punches nothing after an
    /// index until the length has moved after it. With neither zeros nor a
    /// growth of the length possible, an index after an eviction punches
    /// nothing, and a reader holding a view from before reads every segment
    /// of it. Once the length can move, the next index moves it and
    /// punches, the view's evicted segments read as `Evicted`, and the
    /// reader's next refresh takes the eviction.
    #[cfg(unix)]
    #[test]
    fn a_writer_punches_nothing_until_the_length_moved_after_its_index() {
        use super::super::v6::fault::Faults;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("held.dendro");
        let faults = Faults::none();
        let mut db = ArchiveMut::create_with(&path, faults.clone()).unwrap();
        let id = db.insert_source(&seed()).unwrap();
        let seg = |seq: u64| vec![seq as u8; 256 << 10];
        for seq in 1..=4u64 {
            let ts = seq as i64;
            db.insert_wal_rows(id, &[row(ts, 8)]).unwrap();
            db.insert_segment(id, "s", seq, &one_tick_segment(ts), &seg(seq))
                .unwrap();
        }
        let reader = Archive::open(&path).unwrap();
        reader
            .read_snapshot(|r| {
                assert_eq!(r.read_segment_meta(id, "s")?.len(), 4);
                // The length cannot move: no zeros, no growth.
                faults.set_fail_allocate(true);
                faults.set_fail_resize(true);
                db.evict_before(id, 4).unwrap();
                let len = file_len(&path);
                assert_eq!(db.reclaim().unwrap(), 0, "nothing is punched");
                assert_eq!(file_len(&path), len, "the length did not move");
                let st = db.space_stats().unwrap();
                assert_eq!(st.punched_bytes, 0, "{st:?}");
                assert!(st.punchable_bytes >= 3 * (256 << 10) - 3 * 4096, "{st:?}");
                for seq in 1..=4 {
                    assert_eq!(r.read_segment_bytes(id, "s", seq)?.unwrap(), seg(seq));
                }
                // The length can move again: the next index moves it, then
                // punches.
                faults.set_fail_allocate(false);
                faults.set_fail_resize(false);
                assert!(db.reclaim().unwrap() > 0, "the next index punches");
                assert!(file_len(&path) > len, "the length moved");
                let mut evicted = 0;
                for seq in 1..=3 {
                    match r.read_segment_bytes(id, "s", seq) {
                        Ok(b) => assert_eq!(b.unwrap(), seg(seq)),
                        Err(Error::Evicted { .. }) => evicted += 1,
                        Err(e) => panic!("{e}"),
                    }
                }
                assert!(evicted > 0, "the punched segments read as Evicted");
                Ok(())
            })
            .unwrap();
        let segs: Vec<u64> = reader
            .read_segment_meta(id, "s")
            .unwrap()
            .iter()
            .map(|(s, _)| *s)
            .collect();
        assert_eq!(segs, vec![4]);
        assert_eq!(
            reader.read_segment_bytes(id, "s", 4).unwrap().unwrap(),
            seg(4)
        );
    }

    /// Images of one file, each `base` with a record after it:
    /// - `base`: row 1 committed, synced and followed by its marker;
    /// - `x`: then a commit of row 2 (80 bytes) whose write landed and
    ///   whose sync has not returned;
    /// - `y`: that commit failed and was truncated, and a shorter commit
    ///   of row 3 (64 bytes) is at the same offset, its sync not returned;
    /// - `z`: that failed too, and a commit of row 4 (64 bytes) in a new
    ///   stream `t`, as long as `x`'s, is at the same offset, its sync not
    ///   returned.
    fn rewritten_images(dir: &Path) -> Images {
        use super::super::v6::fault::{Fault, Faults};
        let path = dir.join("w.dendro");
        let faults = Faults::none();
        // The images differ in length only when the file ends at its log:
        // no zeros kept ahead of it (FORMAT-v6.md §10.1).
        faults.set_no_extend(true);
        let mut db = ArchiveMut::create_with(&path, faults.clone()).unwrap();
        let id = db.insert_source(&seed()).unwrap();
        db.insert_wal_rows(id, &[row(1, 64)]).unwrap();
        let base = std::fs::read(&path).unwrap();
        // The commit's write lands; its sync and the truncate after it fail.
        faults.set(Some(Fault::FailFrom {
            at: faults.count() + 2,
        }));
        assert!(db.insert_wal_rows(id, &[row(2, 80)]).is_err());
        let x = std::fs::read(&path).unwrap();
        // The next append truncates (a truncate, a rewrite of row 1's sync
        // marker, which the failed sync left unwritten, and a sync),
        // writes, and its sync and truncate fail.
        faults.set(Some(Fault::FailFrom {
            at: faults.count() + 5,
        }));
        assert!(db.insert_wal_rows(id, &[row(3, 64)]).is_err());
        let y = std::fs::read(&path).unwrap();
        // Once more, with a commit of row 4 as long as row 2's.
        faults.set(Some(Fault::FailFrom {
            at: faults.count() + 4,
        }));
        let mut other = row(4, 64);
        other.stream = "t".to_string();
        assert!(db.insert_wal_rows(id, &[other]).is_err());
        let z = std::fs::read(&path).unwrap();
        assert_eq!(z.len(), x.len());
        assert_ne!(z, x);
        assert!(x.len() > y.len() && y.len() > base.len(), "{base:?}");
        assert_eq!(x[..base.len()], base[..]);
        assert_eq!(y[..base.len()], base[..]);
        // Short enough that a frame read bounded by `x`'s length finds
        // nothing after `y`'s last record.
        assert!(x.len() - y.len() < 60, "{} {}", x.len(), y.len());
        faults.set(Some(Fault::FailFrom { at: 1 }));
        Images { base, x, y, z }
    }

    struct Images {
        base: Vec<u8>,
        x: Vec<u8>,
        y: Vec<u8>,
        z: Vec<u8>,
    }

    /// A reader over `path` whose next length read, once armed with
    /// [`rewrite_after_next_len`], changes the file after it has measured.
    fn scripted(path: &Path) -> Archive {
        let what = path.display().to_string();
        let io = Io::Scripted(sys::os(File::open(path).unwrap()), Script::default());
        let opened = log::open(&io, &what).unwrap();
        let view = View::of(opened);
        Archive::from_state(what, State::Reader { io, view })
    }

    /// Arm `db`'s scripted reader: at `when`, `path` comes to hold `image`.
    fn rewrite_at(db: &Archive, path: &Path, image: Vec<u8>, when: When) {
        let State::Reader {
            io: Io::Scripted(_, script),
            ..
        } = &*db.state.borrow()
        else {
            panic!("not a scripted reader");
        };
        let path = path.to_path_buf();
        *script.0.borrow_mut() = Some(Hook {
            when,
            run: Box::new(move || std::fs::write(&path, image).unwrap()),
        });
    }

    /// Arm `db`'s scripted reader: on its `at`th length read from now,
    /// before it measures when `before` and after otherwise, `path` comes
    /// to hold `image`.
    fn rewrite_on_len(db: &Archive, path: &Path, image: Vec<u8>, at: u32, before: bool) {
        rewrite_at(db, path, image, When::Len { at, before });
    }

    /// Arm `db`'s scripted reader: after its next length read, `path`
    /// holds `image`.
    fn rewrite_after_next_len(db: &Archive, path: &Path, image: Vec<u8>) {
        rewrite_on_len(db, path, image, 1, false);
    }

    fn synced_rows(db: &Archive, id: i64) -> Vec<i64> {
        db.read_synced(|a| a.live_wal(id, "s"))
            .unwrap()
            .iter()
            .map(|r| r.ts)
            .collect()
    }

    /// The synced view's first open reads the length while a long commit
    /// whose sync has not returned is last. Before the frames are read,
    /// that commit fails, is truncated, and a shorter commit takes its
    /// offset, its own sync still running. The shorter commit ends before
    /// the length read first, but nothing follows it, so it is held back.
    #[test]
    fn a_commit_rewritten_under_a_synced_open_is_held_back() {
        let dir = tempfile::tempdir().unwrap();
        let Images { x, y, .. } = rewritten_images(dir.path());
        let path = dir.path().join("r.dendro");
        std::fs::write(&path, &x).unwrap();
        let db = scripted(&path);
        let id = db.with(|c| *c.sources.keys().next().unwrap()).unwrap() as i64;
        rewrite_after_next_len(&db, &path, y);
        assert_eq!(synced_rows(&db, id), vec![1]);
    }

    /// The same race on a refresh of a synced view that already holds
    /// row 1: the length is read with the long commit last, and the frames
    /// after the shorter commit replaced it.
    #[test]
    fn a_commit_rewritten_under_a_synced_refresh_is_held_back() {
        let dir = tempfile::tempdir().unwrap();
        let Images { base, x, y, .. } = rewritten_images(dir.path());
        let path = dir.path().join("r.dendro");
        std::fs::write(&path, &base).unwrap();
        let db = scripted(&path);
        let id = db.with(|c| *c.sources.keys().next().unwrap()).unwrap() as i64;
        assert_eq!(synced_rows(&db, id), vec![1]);
        std::fs::write(&path, &x).unwrap();
        rewrite_after_next_len(&db, &path, y);
        assert_eq!(synced_rows(&db, id), vec![1]);
    }

    /// How many reads of `n` bytes [`log::open`] makes on the file at
    /// `path`.
    fn reads_in_open(path: &Path, n: usize) -> u32 {
        let script = Script::default();
        *script.0.borrow_mut() = Some(Hook {
            when: When::Read { n, at: u32::MAX },
            run: Box::new(|| {}),
        });
        let io = Io::Scripted(sys::os(File::open(path).unwrap()), script);
        log::open(&io, "count").unwrap();
        let Io::Scripted(_, script) = &io else {
            unreachable!()
        };
        let Some(Hook {
            when: When::Read { at, .. },
            ..
        }) = &*script.0.borrow()
        else {
            panic!("the hook ran");
        };
        u32::MAX - at
    }

    /// The synced view's first open frames a commit whose sync failed (row
    /// 2) as the last record. At the 8-byte length read with which
    /// [`log::commit_ending_at`] frames that record again, the writer has
    /// replaced it with a commit of the same length (row 4) and written
    /// 64 bytes after it. The commit framed the second time is followed by
    /// bytes, so it is not held back, but it is not the record the open
    /// read: the view must not keep the open's catalog with that tail.
    #[test]
    fn a_synced_open_drops_a_last_record_replaced_before_its_second_frame() {
        let dir = tempfile::tempdir().unwrap();
        let Images { x, mut z, .. } = rewritten_images(dir.path());
        let path = dir.path().join("r.dendro");
        std::fs::write(&path, &x).unwrap();
        let db = scripted(&path);
        let id = db.with(|c| *c.sources.keys().next().unwrap()).unwrap() as i64;
        z.extend_from_slice(&[0u8; 64]);
        let at = reads_in_open(&path, 8) + 1;
        rewrite_at(&db, &path, z, When::Read { n: 8, at });
        db.read_synced(|_| Ok(())).unwrap();
        {
            let synced = db.synced.borrow();
            let view = synced.as_ref().expect("a synced view");
            let file = File::open(&path).unwrap();
            assert_eq!(read_tail(&file, view.end).unwrap(), view.last_tail);
        }
        assert_eq!(synced_rows(&db, id), vec![1]);
    }

    /// The synced view's first open frames a commit whose sync has not
    /// returned (row 2). Its sync fails and the writer truncates it before
    /// [`log::commit_ending_at`] reads its length, which then reads past
    /// the end of the file. The commit is held back, as on a refresh,
    /// instead of failing the read.
    #[test]
    fn a_commit_truncated_under_a_synced_open_is_held_back() {
        let dir = tempfile::tempdir().unwrap();
        let Images { base, x, .. } = rewritten_images(dir.path());
        let path = dir.path().join("r.dendro");
        std::fs::write(&path, &x).unwrap();
        let db = scripted(&path);
        let id = db.with(|c| *c.sources.keys().next().unwrap()).unwrap() as i64;
        let at = reads_in_open(&path, 8) + 1;
        rewrite_at(&db, &path, base, When::Read { n: 8, at });
        assert_eq!(synced_rows(&db, id), vec![1]);
    }

    /// A refresh measures the file while a commit whose sync has not
    /// returned (row 2) follows the view, and the writer truncates it
    /// before the refresh frames it. The refresh opens the file again
    /// instead of failing the read.
    #[test]
    fn a_commit_truncated_under_a_refresh_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let Images { base, x, .. } = rewritten_images(dir.path());
        let path = dir.path().join("r.dendro");
        std::fs::write(&path, &base).unwrap();
        let db = scripted(&path);
        let id = db.with(|c| *c.sources.keys().next().unwrap()).unwrap() as i64;
        assert_eq!(synced_rows(&db, id), vec![1]);
        std::fs::write(&path, &x).unwrap();
        rewrite_after_next_len(&db, &path, base.clone());
        assert_eq!(synced_rows(&db, id), vec![1]);
        std::fs::write(&path, &x).unwrap();
        rewrite_after_next_len(&db, &path, base.clone());
        db.refresh().unwrap();
        let live = || -> Vec<i64> { db.live_wal(id, "s").unwrap().iter().map(|r| r.ts).collect() };
        assert_eq!(live(), vec![1]);
        // The writer has begun its next record after the truncate: the
        // bytes after the view do not frame, and the file is shorter than
        // the length the refresh read, so the read of the record that ends
        // there (for its newest index) is past the end.
        let mut torn = base;
        torn.extend_from_slice(&[0u8; 48]);
        assert!(torn.len() < x.len());
        std::fs::write(&path, &x).unwrap();
        rewrite_after_next_len(&db, &path, torn);
        db.refresh().unwrap();
        assert_eq!(live(), vec![1]);
    }

    /// A marker whose write fails leaves the commit before it with nothing
    /// after it, so a synced view holds it back. The writer's next idle
    /// sync check writes the marker, and the commit is in the next synced
    /// view.
    #[test]
    fn a_failed_marker_is_written_by_the_next_idle_sync_check() {
        use super::super::v6::fault::{Fault, Faults};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.dendro");
        let faults = Faults::none();
        let mut db = ArchiveMut::create_with(&path, faults.clone()).unwrap();
        let id = db.insert_source(&seed()).unwrap();
        db.insert_wal_rows(id, &[row(1, 64)]).unwrap();
        // Call 1 is the commit's write, 2 its sync, 3 the marker's write,
        // and 4 the truncate after it.
        faults.set(Some(Fault::FailFrom {
            at: faults.count() + 3,
        }));
        db.insert_wal_rows(id, &[row(2, 64)]).unwrap();
        faults.set(None);
        let reader = Archive::open(&path).unwrap();
        assert_eq!(synced_rows(&reader, id), vec![1]);
        db.sync_if_due().unwrap();
        assert_eq!(synced_rows(&reader, id), vec![1, 2]);
    }

    /// A synced refresh frames a short commit whose sync has not returned.
    /// Before the length is read again, that commit fails and a longer one
    /// takes its offset, so the file is longer than the framed commit. The
    /// record at its offset is no longer the one framed, so it is held
    /// back.
    #[test]
    fn a_framed_commit_replaced_by_a_longer_one_is_held_back() {
        let dir = tempfile::tempdir().unwrap();
        let Images { base, x, y, .. } = rewritten_images(dir.path());
        let path = dir.path().join("r.dendro");
        std::fs::write(&path, &base).unwrap();
        let db = scripted(&path);
        let id = db.with(|c| *c.sources.keys().next().unwrap()).unwrap() as i64;
        assert_eq!(synced_rows(&db, id), vec![1]);
        std::fs::write(&path, &y).unwrap();
        // Length read 1 is the refresh's; read 2 is the hold-back check's.
        rewrite_on_len(&db, &path, x, 2, true);
        assert_eq!(synced_rows(&db, id), vec![1]);
    }

    /// A view keeps the last-record tail its own open read. The writer
    /// replaces the open's last record (a commit of row 2 whose sync
    /// failed) with one of the same length (row 4, in a new stream `t`)
    /// after the open has read the records, before the next read of a
    /// record's tail. The next refresh sees a different tail at the same
    /// length, opens again, and the view does not keep row 2.
    #[test]
    fn a_view_never_pairs_one_records_catalog_with_anothers_tail() {
        let dir = tempfile::tempdir().unwrap();
        let Images { x, z, .. } = rewritten_images(dir.path());
        let path = dir.path().join("r.dendro");
        std::fs::write(&path, &x).unwrap();
        let db = scripted(&path);
        let id = db.with(|c| *c.sources.keys().next().unwrap()).unwrap() as i64;
        rewrite_at(&db, &path, z, When::Read { n: 12, at: 1 });
        db.reopen().unwrap();
        let live = |stream: &str| -> Vec<i64> {
            db.live_wal(id, stream)
                .unwrap()
                .iter()
                .map(|r| r.ts)
                .collect()
        };
        // A catalog-only answer: a stale view would list `s` alone. Row
        // reads check each row's CRC and open a fresh view on a mismatch,
        // so they alone would not show it.
        assert_eq!(db.all_streams(id).unwrap(), vec!["s", "t"]);
        assert_eq!((live("s"), live("t")), (vec![1], vec![4]));
    }

    /// The same on a refresh that appends records to a view: the tail it
    /// keeps is the one framed. The writer replaces the appended record
    /// (row 2) with one of the same length (row 4, in a new stream `t`)
    /// after the refresh framed it; the next refresh opens again.
    #[test]
    fn a_refreshed_view_keeps_the_tail_it_framed() {
        let dir = tempfile::tempdir().unwrap();
        let Images { base, x, z, .. } = rewritten_images(dir.path());
        let path = dir.path().join("r.dendro");
        std::fs::write(&path, &base).unwrap();
        let db = scripted(&path);
        let id = db.with(|c| *c.sources.keys().next().unwrap()).unwrap() as i64;
        std::fs::write(&path, &x).unwrap();
        // Tail read 1 is the refresh's check of the view's last record.
        rewrite_at(&db, &path, z, When::Read { n: 12, at: 2 });
        db.refresh().unwrap();
        assert_eq!(db.all_streams(id).unwrap(), vec!["s", "t"]);
    }

    /// `verify` decodes caller rows from the record at each run's offset.
    /// When that is the view's last record and the writer rewrites it
    /// during the walk (its commit failed), the rows it would decode are
    /// another commit's. `verify` reports the run instead of checking those
    /// rows.
    #[test]
    fn verify_does_not_check_a_rewritten_last_records_caller_rows() {
        use super::super::v6::fault::{Fault, Faults};
        use crate::archive::CallerRow;
        let dir = tempfile::tempdir().unwrap();
        let w = dir.path().join("w.dendro");
        let faults = Faults::none();
        faults.set_no_extend(true);
        let mut db = ArchiveMut::create_with(&w, faults.clone()).unwrap();
        let id = db.insert_source(&seed()).unwrap();
        let rows = |b: u8| {
            [CallerRow {
                ts: 5,
                blob: vec![b; 32],
            }]
        };
        faults.set(Some(Fault::FailFrom {
            at: faults.count() + 2,
        }));
        assert!(db.insert_caller_rows(id, "c", &rows(1)).is_err());
        let x = std::fs::read(&w).unwrap();
        // A truncate, a rewrite of the sync marker the failed sync left
        // unwritten, a sync, the write, and its sync fails.
        faults.set(Some(Fault::FailFrom {
            at: faults.count() + 5,
        }));
        assert!(db.insert_caller_rows(id, "c", &rows(2)).is_err());
        let z = std::fs::read(&w).unwrap();
        assert_eq!(x.len(), z.len());
        assert_ne!(x, z);
        faults.set(Some(Fault::FailFrom { at: 1 }));

        let path = dir.path().join("r.dendro");
        std::fs::write(&path, &x).unwrap();
        let reader = scripted(&path);
        assert!(reader.verify(Depth::Quick).unwrap().problems.is_empty());
        // Length read 4 is the last verify makes, in `run_rows`, after the
        // refresh and the open of the capped view.
        rewrite_on_len(&reader, &path, z, 4, true);
        let report = reader.verify(Depth::Quick).unwrap();
        assert_eq!(report.problems.len(), 1, "{:?}", report.problems);
    }

    /// A writer's open syncs the directory (FORMAT-v6.md §8.1), of a file
    /// never rebased, in case its create's directory sync failed or never
    /// ran (§9), and of a rebased file, in case the rebasing writer's did
    /// (§10.6).
    #[cfg(unix)]
    #[test]
    fn a_writer_open_syncs_the_directory_of_a_created_and_of_a_rebased_file() {
        use super::super::v6::fault::{FaultPoint, Faults};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.dendro");
        let mut db = ArchiveMut::create(&path).unwrap();
        let id = db.insert_source(&seed()).unwrap();
        drop(db);
        let opened = |path: &Path| {
            let faults = Faults::none();
            drop(ArchiveMut::open_with(path, faults.clone()).unwrap());
            faults.calls()
        };
        assert!(opened(&path).contains(&FaultPoint::SyncDir));
        let mut db = ArchiveMut::open(&path).unwrap();
        db.insert_wal_rows(
            id,
            &[crate::archive::WalRow {
                stream: "s".into(),
                ts: 1,
                wall_offset: 0,
                row: vec![1; 8],
            }],
        )
        .unwrap();
        db.rebase().unwrap();
        drop(db);
        assert!(opened(&path).contains(&FaultPoint::SyncDir));
    }

    /// Each rule of [`is_successor`] on its own (FORMAT-v6.md §12.1).
    #[test]
    fn a_successor_is_a_later_rebase_of_the_same_lineage() {
        let header = |file: u8, from: Option<u8>, generation: u64, at: i64| HeaderMeta {
            format_version: 6,
            file_uuid: [file; 16],
            rebased_from: from.map(|f| [f; 16]),
            lineage_uuid: [9; 16],
            generation,
            created_wall_ns: at,
            created_by: "test".into(),
            region_bytes: None,
        };
        let held = header(1, None, 0, 100);
        // Rebased from the held file, with an earlier clock.
        assert!(is_successor(&held, &header(2, Some(1), 1, 50)));
        // Rebased from another file, later generation, earlier clock: a
        // chain the reader missed, written after the clock stepped back.
        assert!(is_successor(&held, &header(3, Some(2), 2, 50)));
        let held = header(3, Some(2), 2, 100);
        // Rebased from another file, earlier generation, later clock: an
        // older copy.
        assert!(!is_successor(&held, &header(4, Some(1), 1, 200)));
        // The same generation, later clock: a copy taken before the held
        // file's rebase and rebased once, alongside it.
        assert!(!is_successor(&held, &header(4, Some(1), 2, 200)));
        // The same generation, even naming the held file in `rebased_from`.
        assert!(!is_successor(&held, &header(4, Some(3), 2, 200)));
        // Never rebased, later generation and clock: not a rebase's file.
        assert!(!is_successor(&held, &header(4, None, 3, 200)));
        // The held file itself, even with a later generation and clock.
        assert!(!is_successor(&held, &header(3, Some(2), 3, 200)));
        // Another lineage.
        let mut other = header(5, Some(3), 3, 200);
        other.lineage_uuid = [8; 16];
        assert!(!is_successor(&held, &other));
    }

    /// Each rule of [`same_file`]: a fresh open of the held file that
    /// reads another `file_uuid` or another `generation` is `Evicted`.
    #[test]
    fn a_held_file_with_another_header_is_evicted() {
        let header = |file: u8, generation: u64| HeaderMeta {
            format_version: 6,
            file_uuid: [file; 16],
            rebased_from: Some([0; 16]),
            lineage_uuid: [9; 16],
            generation,
            created_wall_ns: 100,
            created_by: "test".into(),
            region_bytes: None,
        };
        let held = header(1, 2);
        assert!(same_file(&held, &header(1, 2), "f").is_ok());
        for other in [header(2, 2), header(1, 1), header(1, 3)] {
            assert!(matches!(
                same_file(&held, &other, "f"),
                Err(Error::Evicted { .. })
            ));
        }
    }

    /// `follow_rebase` does not move a reader onto a successor that itself
    /// ends in `Superseded`: that file gets no more commits, and the reader
    /// stays on its own superseded file, which follows the path again at
    /// each refresh. Here the path names a copy of the first rebase's file
    /// taken after the second rebase superseded it.
    #[test]
    fn a_reader_does_not_move_onto_a_superseded_successor() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.dendro");
        let mut db = ArchiveMut::create(&path).unwrap();
        let id = db.insert_source(&seed()).unwrap();
        db.insert_wal_rows(
            id,
            &[crate::archive::WalRow {
                stream: "s".into(),
                ts: 1,
                wall_offset: 0,
                row: vec![1; 8],
            }],
        )
        .unwrap();
        let reader = Archive::open(&path).unwrap();
        let held = reader.state.borrow().header().clone();
        db.rebase().unwrap();
        let middle = Archive::open(&path).unwrap();
        db.rebase().unwrap();
        drop(db);
        // The first rebase's file, now ending in `Superseded`.
        let mut bytes = Vec::new();
        {
            let state = middle.state.borrow();
            let State::Reader {
                io: Io::File(f), ..
            } = &*state
            else {
                panic!("a file reader");
            };
            let mut f = sys::os_ref(f).try_clone().unwrap();
            std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(0)).unwrap();
            f.read_to_end(&mut bytes).unwrap();
        }
        let copy = dir.path().join("copy.dendro");
        std::fs::write(&copy, &bytes).unwrap();
        let opened = log::open(&Io::Bytes(bytes), "copy").unwrap();
        assert!(is_successor(&held, &opened.header));
        assert_eq!(opened.last_kind, Kind::Superseded as u8);
        std::fs::rename(&copy, &path).unwrap();
        reader.refresh().unwrap();
        assert_eq!(reader.file_uuid(), held.file_uuid);
        // The path goes on naming the superseded copy, so it is refused.
        assert!(reader.path_refused());
    }

    /// `names_superseded`: `true` while the path names the superseded file
    /// the reader opened, `false` once a later rebase's file is renamed
    /// over the path between the reader's open and its check, which the
    /// next refresh follows.
    #[cfg(unix)]
    #[test]
    fn a_superseded_successor_is_refused_only_while_the_path_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p");
        let later = dir.path().join("later");
        std::fs::write(&path, b"a").unwrap();
        std::fs::write(&later, b"b").unwrap();
        let f = sys::open(&path, OpenHow::Read).unwrap();
        assert!(names_superseded(&f, &path));
        std::fs::rename(&later, &path).unwrap();
        assert!(!names_superseded(&f, &path), "the later rebase's file");
    }

    /// The end of the log at `path`: where the next record goes.
    fn log_end(path: &Path) -> u64 {
        log::open(&File::open(path).unwrap(), "m").unwrap().end
    }

    /// The kind of the record directly after the commit at `at` in `f`,
    /// and whether it is a sync marker: a `Commit` with no operations, 64
    /// bytes long.
    fn after_commit(f: &File, at: u64) -> (u8, bool) {
        let len = f.metadata().unwrap().len();
        let commit = crate::archive::v6::record::read_framed(f, at, len)
            .unwrap()
            .expect("the commit");
        assert_eq!(commit.head.kind, Kind::Commit as u8);
        let next = crate::archive::v6::record::read_framed(f, commit.end(), len)
            .unwrap()
            .expect("a record after the commit");
        let marker = next.end() - next.offset == log::MARKER_LEN
            && matches!(log::decode(&next), Ok((log::Decoded::Commit(c), _)) if c.ops.is_empty());
        (next.head.kind, marker)
    }

    /// FORMAT-v6.md §2.4: the record directly after a commit with
    /// operations is its sync marker, also when an index follows the
    /// commit. A commit large enough to make an index due is followed by
    /// its marker and then the index.
    #[test]
    fn a_marker_follows_a_commit_an_index_follows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("i.dendro");
        let mut db = ArchiveMut::create(&path).unwrap();
        let id = db.insert_source(&seed()).unwrap();
        db.insert_wal_rows(id, &[row(1, 64)]).unwrap();
        let at = log_end(&path);
        let meta = SegmentMeta {
            rows: 1,
            first_ts: 1,
            last_ts: 1,
        };
        db.insert_segment(id, "s", 1, &meta, &vec![7u8; 17 << 20])
            .unwrap();
        let f = File::open(&path).unwrap();
        assert_eq!(after_commit(&f, at), (Kind::Commit as u8, true));
        let opened = log::open(&f, "i").unwrap();
        assert_eq!(opened.last_kind, Kind::Index as u8, "the index is last");
        assert_eq!(
            opened.newest_index,
            log_end_of_commit(&f, at) + log::MARKER_LEN
        );
    }

    /// The end of the commit at `at` in `f`.
    fn log_end_of_commit(f: &File, at: u64) -> u64 {
        let len = f.metadata().unwrap().len();
        crate::archive::v6::record::read_framed(f, at, len)
            .unwrap()
            .expect("the commit")
            .end()
    }

    /// FORMAT-v6.md §10.4: a carry of many streams' single small rows
    /// writes more per stream than per row, and does not make the next
    /// carry due. 300 streams hold one 1-byte row each beside a 64 KiB row
    /// of `t`; sealing `t` leaves the tick record mostly dead, so one carry
    /// runs, and later small commits each append about one tick record.
    #[test]
    fn a_carry_of_single_small_rows_does_not_repeat() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.dendro");
        let mut db = ArchiveMut::create(&path).unwrap();
        db.set_carry_floor(8 << 10);
        let id = db.insert_source(&seed()).unwrap();
        let mut rows: Vec<WalRow> = (0..300)
            .map(|i| WalRow {
                stream: format!("s{i:03}"),
                ts: 1,
                wall_offset: 0,
                row: vec![1],
            })
            .collect();
        rows.push(WalRow {
            stream: "t".to_string(),
            ts: 1,
            wall_offset: 0,
            row: vec![9; 64 << 10],
        });
        db.insert_wal_rows(id, &rows).unwrap();
        let meta = SegmentMeta {
            rows: 1,
            first_ts: 1,
            last_ts: 1,
        };
        db.insert_segment(id, "t", 1, &meta, &[5u8; 64]).unwrap();
        for ts in 2..=5 {
            let at = log_end(&path);
            db.insert_wal_rows(id, &[row(ts, 8)]).unwrap();
            let grew = log_end(&path) - at;
            assert!(
                grew < 4096,
                "a commit of one row at {ts} appended {grew} bytes"
            );
        }
        for i in 0..300 {
            let live = db.live_wal(id, &format!("s{i:03}")).unwrap();
            assert_eq!(live.len(), 1);
            assert_eq!(live[0].row, vec![1]);
        }
    }

    /// FORMAT-v6.md §2.4, §10.4: a carry commit that follows a commit
    /// with operations comes after that commit's marker. Commit 1 holds a
    /// small row of `s` and a large row of `t`; a segment of `t` retires
    /// the large row, so commit 1 holds more dead bytes than the carry
    /// factor allows, and a carry follows the segment's commit.
    #[test]
    fn a_marker_follows_a_commit_a_carry_follows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.dendro");
        let mut db = ArchiveMut::create(&path).unwrap();
        db.set_carry_floor(0);
        let id = db.insert_source(&seed()).unwrap();
        let big = WalRow {
            stream: "t".to_string(),
            ts: 1,
            wall_offset: 0,
            row: vec![9; 4096],
        };
        db.insert_wal_rows(id, &[row(1, 8), big]).unwrap();
        let at = log_end(&path);
        let meta = SegmentMeta {
            rows: 1,
            first_ts: 1,
            last_ts: 1,
        };
        db.insert_segment(id, "t", 1, &meta, &[5u8; 64]).unwrap();
        let f = File::open(&path).unwrap();
        assert_eq!(after_commit(&f, at), (Kind::Commit as u8, true));
        // The carry is the record after the marker, and has its own marker.
        let carry = log_end_of_commit(&f, at) + log::MARKER_LEN;
        let len = f.metadata().unwrap().len();
        let framed = crate::archive::v6::record::read_framed(&f, carry, len)
            .unwrap()
            .expect("the carry");
        assert!(
            matches!(log::decode(&framed), Ok((log::Decoded::Commit(c), _))
                if matches!(c.ops.first(), Some(crate::archive::v6::ops::Op::CarryRows { .. }))),
            "a carry follows the marker"
        );
        assert_eq!(after_commit(&f, carry), (Kind::Commit as u8, true));
    }

    /// A commit whose marker failed, and the store's call that follows it.
    /// Returns the handle, the commit's offset and the fault hook.
    fn failed_marker(path: &Path) -> (ArchiveMut, i64, u64, super::super::v6::fault::Faults) {
        use super::super::v6::fault::{Fault, Faults};
        let faults = Faults::none();
        let mut db = ArchiveMut::create_with(path, faults.clone()).unwrap();
        let id = db.insert_source(&seed()).unwrap();
        db.insert_wal_rows(id, &[row(1, 64)]).unwrap();
        let at = log_end(path);
        // Call 1 is the commit's write, 2 its sync, 3 the marker's write.
        // The truncate after it succeeds.
        faults.set(Some(Fault::Fail {
            at: faults.count() + 3,
        }));
        db.insert_wal_rows(id, &[row(2, 64)]).unwrap();
        faults.set(None);
        let f = File::open(path).unwrap();
        assert_eq!(
            log::open(&f, "m").unwrap().end,
            log_end_of_commit(&f, at),
            "the marker was truncated"
        );
        (db, id, at, faults)
    }

    /// FORMAT-v6.md §2.4: after a marker's write fails, the next commit
    /// writes the marker first.
    #[test]
    fn a_commit_after_a_failed_marker_follows_the_marker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.dendro");
        let (mut db, id, at, _faults) = failed_marker(&path);
        db.insert_wal_rows(id, &[row(3, 64)]).unwrap();
        let f = File::open(&path).unwrap();
        assert_eq!(after_commit(&f, at), (Kind::Commit as u8, true));
        assert_eq!(
            synced_rows(&Archive::open(&path).unwrap(), id),
            vec![1, 2, 3]
        );
    }

    /// FORMAT-v6.md §2.4, §4.4: after a marker's write fails, the close's
    /// `Index` comes after the marker.
    #[test]
    fn a_close_after_a_failed_marker_follows_the_marker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.dendro");
        let (db, _, at, _faults) = failed_marker(&path);
        drop(db);
        let f = File::open(&path).unwrap();
        assert_eq!(after_commit(&f, at), (Kind::Commit as u8, true));
        assert_eq!(log::open(&f, "f").unwrap().last_kind, Kind::Closed as u8);
    }

    /// FORMAT-v6.md §2.4, §10.6: after a marker's write fails, a rebase's
    /// `Superseded` on the old file comes after the marker.
    #[test]
    fn a_rebase_after_a_failed_marker_supersedes_after_the_marker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.dendro");
        let (mut db, _, at, _faults) = failed_marker(&path);
        let old = File::open(&path).unwrap();
        db.rebase().unwrap();
        assert_eq!(after_commit(&old, at), (Kind::Commit as u8, true));
        assert_eq!(
            log::open(&old, "old").unwrap().last_kind,
            Kind::Superseded as u8
        );
    }

    /// FORMAT-v6.md §2.4: after a marker's write fails and the retried
    /// marker fails too, the next commit is refused and writes nothing,
    /// rather than write its record directly after the commit.
    #[test]
    fn a_commit_whose_owed_marker_fails_is_refused() {
        use super::super::v6::fault::Fault;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.dendro");
        let (mut db, id, at, faults) = failed_marker(&path);
        // Call 1 is the retried marker's write.
        faults.set(Some(Fault::Fail {
            at: faults.count() + 1,
        }));
        db.insert_wal_rows(id, &[row(3, 64)]).unwrap_err();
        faults.set(None);
        let f = File::open(&path).unwrap();
        assert_eq!(log::open(&f, "f").unwrap().end, log_end_of_commit(&f, at));
        db.insert_wal_rows(id, &[row(4, 64)]).unwrap();
        let f = File::open(&path).unwrap();
        assert_eq!(after_commit(&f, at), (Kind::Commit as u8, true));
        assert_eq!(
            synced_rows(&Archive::open(&path).unwrap(), id),
            vec![1, 2, 4]
        );
    }

    /// A rebased archive with one row, at `path`.
    fn rebased_archive(path: &Path) {
        let mut db = ArchiveMut::create(path).unwrap();
        let id = db.insert_source(&seed()).unwrap();
        db.insert_wal_rows(
            id,
            &[crate::archive::WalRow {
                stream: "s".into(),
                ts: 1,
                wall_offset: 0,
                row: vec![1; 8],
            }],
        )
        .unwrap();
        db.rebase().unwrap();
    }

    /// Through a symlink in another directory, a writer's open of a rebased
    /// file syncs the directory the rebase renamed in, the target's.
    #[cfg(unix)]
    #[test]
    fn a_writer_open_through_a_symlink_syncs_the_targets_directory() {
        use super::super::v6::fault::Faults;
        let outer = tempfile::tempdir().unwrap();
        let (a, b) = (outer.path().join("a"), outer.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        rebased_archive(&b.join("real.dendro"));
        let link = a.join("link.dendro");
        std::os::unix::fs::symlink(b.join("real.dendro"), &link).unwrap();
        let faults = Faults::none();
        drop(ArchiveMut::open_with(&link, faults.clone()).unwrap());
        let dirs: Vec<_> = faults
            .synced_dirs()
            .iter()
            .map(|p| p.parent().unwrap().to_path_buf())
            .collect();
        assert_eq!(dirs, vec![std::fs::canonicalize(&b).unwrap()]);
    }

    /// FORMAT-v6.md §7: a filesystem that refuses to sync a directory with
    /// `EINVAL` or `ENOTSUP` leaves a rebased archive writable: the rebase,
    /// the appends after it and a writer's open of the rebased file
    /// succeed. `EIO` still fails them.
    #[cfg(unix)]
    #[test]
    fn a_directory_sync_refused_by_the_filesystem_keeps_a_rebased_archive_writable() {
        use super::super::v6::fault::Faults;
        let wal = |ts| crate::archive::WalRow {
            stream: "s".into(),
            ts,
            wall_offset: 0,
            row: vec![1; 8],
        };
        let run = |code: i32| -> [bool; 3] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("e.dendro");
            let faults = Faults::none();
            let mut db = ArchiveMut::create_with(&path, faults.clone()).unwrap();
            let id = db.insert_source(&seed()).unwrap();
            db.insert_wal_rows(id, &[wal(1)]).unwrap();
            faults.set_dir_sync_errno(Some(code));
            let rebased = db.rebase().is_ok();
            let appended = db.insert_wal_rows(id, &[wal(2)]).is_ok();
            drop(db);
            let faults = Faults::none();
            faults.set_dir_sync_errno(Some(code));
            let opened = ArchiveMut::open_with(&path, faults).is_ok();
            [rebased, appended, opened]
        };
        assert_eq!(run(libc::EINVAL), [true; 3]);
        assert_eq!(run(libc::ENOTSUP), [true; 3]);
        assert_eq!(run(libc::EOPNOTSUPP), [true; 3]);
        assert_eq!(run(libc::EIO), [false; 3]);
    }

    /// A writer open whose directory sync (FORMAT-v6.md §8.1) fails with
    /// `EACCES` or `EROFS` returns that I/O error. Only the open of the
    /// file itself is read as read-only media.
    #[cfg(unix)]
    #[test]
    fn a_writer_open_whose_directory_sync_is_refused_is_not_read_only_media() {
        use super::super::v6::fault::Faults;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.dendro");
        drop(ArchiveMut::create(&path).unwrap());
        for code in [libc::EACCES, libc::EROFS] {
            let faults = Faults::none();
            faults.set_dir_sync_errno(Some(code));
            match ArchiveMut::open_with(&path, faults) {
                Err(Error::Io {
                    ref doing,
                    ref source,
                    ..
                }) if doing == "sync the directory of" && source.raw_os_error() == Some(code) => {}
                r => panic!("errno {code}: {:?}", r.map(|_| ())),
            }
        }
        assert!(ArchiveMut::open(&path).is_ok());
    }

    /// A writer's open of a rebased file fails when its directory sync
    /// fails.
    #[cfg(unix)]
    #[test]
    fn a_writer_open_of_a_rebased_file_fails_when_the_directory_sync_does() {
        use super::super::v6::fault::{Fault, FaultPoint, Faults};
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("1.dendro");
        rebased_archive(&first);
        let second = dir.path().join("2.dendro");
        std::fs::copy(&first, &second).unwrap();
        let faults = Faults::none();
        drop(ArchiveMut::open_with(&first, faults.clone()).unwrap());
        let at = faults
            .calls()
            .iter()
            .position(|p| *p == FaultPoint::SyncDir)
            .expect("the open syncs the directory") as u64
            + 1;
        let faults = Faults::new(Fault::Fail { at });
        assert!(ArchiveMut::open_with(&second, faults.clone()).is_err());
        assert!(faults.fired());
    }
}
