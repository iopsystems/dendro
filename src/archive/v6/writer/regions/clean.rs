#![cfg_attr(
    not(all(any(test, feature = "test-support"), feature = "write")),
    allow(dead_code)
)]

//! The operations a cleaning writes (FORMAT-v6-regions §R7.4 steps 3 and
//! 4, §R7.8): `MoveBlobs`, `CarryCallerRows` and `CarryDocument`, each a
//! crate-private call on the region writer, for tests, the simulation and
//! a cleaner that chooses the regions to clean.
//!
//! [`LogWriter::move_blobs`] copies segment blobs, verbatim, into the open
//! cold region as `Blobs` records, syncs them, then commits a `MoveBlobs`
//! in the head naming each copy. The cold regions it writes to are kept
//! while the blobs are still to name, and, when the `MoveBlobs` commit
//! fails, until the region change that excludes it completes (§R7.2).
//! The carries read what they restate from the file, check each row and
//! body against its CRC, and commit it.

use std::collections::BTreeMap;

use super::{io, trace, Cold, LogWriter, Mutation, Regions, HEADER_BLOCK};
use crate::archive::v6::catalog::CallerRun;
use crate::archive::v6::codec::{len32, Blob, Put, Ref};
use crate::archive::v6::io::ReadAt;
use crate::archive::v6::ops::{decode_commit_in, MoveBlob, Op, MOVE_DATA, MOVE_INDEX};
use crate::archive::v6::record::{encode_seeded, read_framed, Kind, Layout};
use crate::archive::v6::region::{addr, seed_crc, seq_of, Mapped};
use crate::archive::v6::sys::Durability;
use crate::error::{Error, Result};

/// The most bytes in one `Blobs` record of moved blobs, besides half a
/// region (§R7.4 step 3); one blob alone may be larger.
const BLOBS_RECORD_MAX: u64 = 4 << 20;

/// A blob to move, read and checked: which segment blob, and its bytes.
pub(super) struct ToMove {
    source_id: u32,
    stream_id: u32,
    seq: u64,
    which: u8,
    bytes: Vec<u8>,
}

/// The bytes a `CarryCallerRows` of the rows at `refs` adds to its commit,
/// about: 24 bytes of meta a row, its `ts` and its `blob`, and the row.
pub(super) fn caller_need(refs: &[(i64, Ref)]) -> u64 {
    refs.iter().map(|(_, at)| row_need(at)).sum()
}

/// What one caller row at `at` adds to a `CarryCallerRows`, about.
pub(super) fn row_need(at: &Ref) -> u64 {
    u64::from(at.len) + 24
}

/// A second copy of `e`, for each name whose rows lie in a record that
/// could not be read or decoded: the same kind and message.
fn same_error(e: &Error) -> Error {
    match e {
        Error::Io {
            what,
            doing,
            source,
        } => Error::Io {
            what: what.clone(),
            doing: doing.clone(),
            source: std::io::Error::new(source.kind(), source.to_string()),
        },
        Error::Corrupt { what, detail } => Error::Corrupt {
            what: what.clone(),
            detail: detail.clone(),
        },
        e => Error::Message(e.to_string()),
    }
}

/// The meta and body of a `Blobs` record holding `blobs` (§R2.6).
fn blobs_record(blobs: &[&[u8]]) -> (Vec<u8>, Vec<u8>, Vec<Blob>) {
    let mut meta = Vec::new();
    let mut body = Vec::new();
    let mut named = Vec::with_capacity(blobs.len());
    meta.put_u32(len32(blobs.len()));
    for b in blobs {
        let blob = Blob {
            offset: body.len() as u64,
            len: len32(b.len()),
            crc: crc32c::crc32c(b),
        };
        meta.put_blob(blob);
        named.push(blob);
        body.extend_from_slice(b);
    }
    (meta, body, named)
}

/// The length of a `Blobs` record of `count` blobs of `bytes` bytes.
fn blobs_record_len(count: usize, bytes: u64) -> u64 {
    Layout::of(len32(4 + 16 * count), bytes).map_or(u64::MAX, |l| l.record_len)
}

impl LogWriter {
    fn not_regions(what: &str) -> Error {
        Error::Message(format!("{what} is an operation of a region file"))
    }

    /// Move segment blobs into the open cold region (§R7.4 step 3): each
    /// `(source_id, stream_id, seq, which)` names a segment's data
    /// (`which` 0) or caller index (1). The blobs are read and checked
    /// against their CRCs, written in order as `Blobs` records of at most
    /// 4 MiB or half a region, whichever is less (one blob alone when
    /// larger), into the open cold region (opening one when there is none
    /// or a record does not fit), synced, and then named by one `MoveBlobs`
    /// committed in the head. Nothing is written for an empty list.
    ///
    /// A blob that does not exist, or that does not fit an empty cold
    /// region, is refused before anything is written. When a `Blobs`
    /// write or its sync fails, the open cold region is closed and the
    /// records are never named; when the commit fails, the open cold
    /// region is closed too, and the cold regions the `MoveBlobs` names are
    /// held until the region change that excludes it completes (§R7.4).
    pub(crate) fn move_blobs(&mut self, blobs: &[(u32, u32, u64, u8)]) -> Result<()> {
        if self.regions.is_none() {
            return Err(Self::not_regions("MoveBlobs"));
        }
        if let Some(e) = self.stopped_error() {
            return Err(e);
        }
        let items = self.read_blobs(blobs)?;
        self.move_read_blobs(blobs, items)
    }

    /// [`Self::move_blobs`] of `blobs`, read and checked as `items`.
    pub(super) fn move_read_blobs(
        &mut self,
        blobs: &[(u32, u32, u64, u8)],
        items: Vec<ToMove>,
    ) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let r = self.rg();
        let limit = BLOBS_RECORD_MAX.min(r.region_bytes / 2).min(r.cold_cap);
        if let Some(i) = items
            .iter()
            .find(|i| blobs_record_len(1, i.bytes.len() as u64) > r.cold_cap)
        {
            return Err(Error::Message(format!(
                "segment {} blob {} of {} bytes does not fit a cold region",
                i.seq,
                i.which,
                i.bytes.len()
            )));
        }
        // The commit is checked before any blob is written (§R7.8): one
        // refused after its blobs are written would leave them, and each
        // retry more, as dead copies in cold regions. A `to` has a fixed
        // width, so the commit naming each blob's present place has the
        // length of the one naming its copy.
        if !self.rg().mutated(Mutation::MoveWritesBeforeFitCheck) {
            self.check_move_fits(blobs)?;
        }
        // Records in order, each as many blobs as fit the limit.
        let mut groups: Vec<std::ops::Range<usize>> = Vec::new();
        let mut start = 0;
        let mut bytes = 0u64;
        for (n, i) in items.iter().enumerate() {
            let len = i.bytes.len() as u64;
            if n > start && blobs_record_len(n + 1 - start, bytes + len) > limit {
                groups.push(start..n);
                start = n;
                bytes = 0;
            }
            bytes += len;
        }
        groups.push(start..items.len());

        let mut before = BTreeMap::new();
        let mut written = Vec::new();
        let mut moves = Vec::with_capacity(items.len());
        if let Err(e) = self.write_blobs(&items, &groups, &mut before, &mut written, &mut moves) {
            // A failed record is never named: no `Regions` section gives an
            // end past it, and its cold region is kept by nothing this
            // call holds.
            let r = self.rg_mut();
            r.ends.extend(before);
            r.to_name.clear();
            self.free_unkept_cold();
            return Err(io(&self.path, "write moved blobs to")(e));
        }
        self.rg_mut().live.add_blobs(&written);
        let committed = self.region_commit(&[Op::<Vec<u8>>::MoveBlobs { moves }]);
        let r = self.rg_mut();
        r.to_name.clear();
        // A record none of whose blobs is read holds nothing live: every
        // record when the commit failed, or one whose blobs the list names
        // again, so that a later record holds the copy that is read.
        if !r.mutated(Mutation::MoveKeepsUnreadCopies) || committed.is_err() {
            r.live.drop_unpinned(&written);
        }
        if committed.is_err() {
            // §R7.4: the commit failed, so the writer leaves the head region
            // and closes the cold one. The cold regions the record names
            // stay in use until that change completes: no free runs while a
            // change is owed, and the change's `prev_end` excludes the
            // record, which may still become durable (§R7.2).
            if !r.mutated(Mutation::MoveCommitKeepsCold) {
                r.cold = None;
            }
        }
        trace(|| format!("MoveBlobs of {} blobs: {committed:?}", items.len()));
        committed
    }

    /// Refuse a `MoveBlobs` of `blobs` whose commit would not fit an empty
    /// region (§R6.2), measured with each blob's present place for its
    /// `to`, which has the same encoded length.
    fn check_move_fits(&self, blobs: &[(u32, u32, u64, u8)]) -> Result<()> {
        let mut moves = Vec::with_capacity(blobs.len());
        for &(source_id, stream_id, seq, which) in blobs {
            let seg = &self.catalog.sources[&source_id].streams[&stream_id].segments[&seq];
            let to = if which == MOVE_DATA {
                seg.data
            } else {
                seg.index.expect("checked by read_blobs")
            };
            moves.push(MoveBlob {
                source_id,
                stream_id,
                seq,
                which,
                to,
            });
        }
        let op = [Op::<Vec<u8>>::MoveBlobs { moves }];
        let (meta, body) = crate::archive::v6::ops::encode_commit_in(&op, Some(&self.rg().space));
        let len =
            Layout::of(len32(meta.len()), body.len() as u64).map_or(u64::MAX, |l| l.record_len);
        self.check_commit_room(len)
    }

    /// The blobs `blobs` names, read through the writer's file and checked.
    pub(super) fn read_blobs(&self, blobs: &[(u32, u32, u64, u8)]) -> Result<Vec<ToMove>> {
        let r = self.rg();
        let m = Mapped {
            inner: &self.media,
            space: &r.space,
            check_headers: false,
        };
        let mut out = Vec::with_capacity(blobs.len());
        for &(source_id, stream_id, seq, which) in blobs {
            let seg = self
                .catalog
                .sources
                .get(&source_id)
                .and_then(|s| s.streams.get(&stream_id))
                .and_then(|st| st.segments.get(&seq))
                .ok_or_else(|| {
                    Error::Message(format!(
                        "segment {seq} of stream {stream_id} of source {source_id} does not exist"
                    ))
                })?;
            let from = match which {
                MOVE_DATA => seg.data,
                MOVE_INDEX => seg.index.ok_or_else(|| {
                    Error::Message(format!("segment {seq} has no caller index to move"))
                })?,
                w => {
                    return Err(Error::Message(format!(
                        "blob {w} of a segment is not 0 or 1"
                    )))
                }
            };
            let bytes = m
                .read_vec_at(from.offset, from.len as usize)
                .map_err(io(&self.path, "read a blob to move from"))?;
            if crc32c::crc32c(&bytes) != from.crc {
                return Err(super::corrupt(
                    &self.path.display().to_string(),
                    format!("segment {seq}'s blob {which} does not match its CRC"),
                ));
            }
            out.push(ToMove {
                source_id,
                stream_id,
                seq,
                which,
                bytes,
            });
        }
        Ok(out)
    }

    /// Write `items` as the `Blobs` records `groups` gives, then sync. Each
    /// written record's log address and length goes to `written`, each
    /// blob's move to `moves`, and the end of each cold region written to,
    /// before its first record, to `before` by `seq`.
    fn write_blobs(
        &mut self,
        items: &[ToMove],
        groups: &[std::ops::Range<usize>],
        before: &mut BTreeMap<u64, u64>,
        written: &mut Vec<(u64, u64)>,
        moves: &mut Vec<MoveBlob>,
    ) -> std::io::Result<()> {
        for g in groups {
            let blobs: Vec<&[u8]> = items[g.clone()].iter().map(|i| &i.bytes[..]).collect();
            let (meta, body, named) = blobs_record(&blobs);
            let layout =
                Layout::of(len32(meta.len()), body.len() as u64).expect("a Blobs record fits");
            let fits = |c: &Cold, r: &Regions| {
                let start = r.start(c.position) + HEADER_BLOCK;
                c.next + layout.record_len <= start + r.cold_cap
            };
            if !self.rg().cold.is_some_and(|c| fits(&c, self.rg())) {
                self.rg_mut().cold = None;
                self.open_cold()?;
            }
            let c = self.rg().cold.expect("a cold region is open");
            before.entry(c.seq).or_insert(c.next);
            self.rg_mut().to_name.insert(c.seq);
            let rec = encode_seeded(
                Some(seed_crc(c.seq, c.nonce)),
                Kind::Blobs as u8,
                0,
                0,
                &meta,
                &body,
            );
            let wrote = self.media.write_at(&self.faults, &rec, c.next);
            trace(|| format!("Blobs of {} blobs at {:#x}: {wrote:?}", blobs.len(), c.next));
            if let Err(e) = wrote {
                self.cold_failed(&e);
                return Err(e);
            }
            let within = c.next - self.rg().start(c.position);
            written.push((addr(c.seq, within), layout.record_len));
            for (i, b) in items[g.clone()].iter().zip(named) {
                moves.push(MoveBlob {
                    source_id: i.source_id,
                    stream_id: i.stream_id,
                    seq: i.seq,
                    which: i.which,
                    to: Ref {
                        offset: addr(c.seq, within + layout.body_start + b.offset),
                        len: b.len,
                        crc: b.crc,
                    },
                });
            }
            let r = self.rg_mut();
            let next = c.next + layout.record_len;
            r.cold = Some(Cold { next, ..c });
            r.ends.insert(c.seq, next);
        }
        let synced = self.media.sync(&self.faults, Durability::Commit);
        trace(|| format!("Blobs sync: {synced:?}"));
        if let Err(e) = synced {
            self.cold_failed(&e);
            self.file_sync_failed(&e);
            return Err(e);
        }
        Ok(())
    }

    /// Restate the live caller rows of `name` of source `source_id` at or
    /// below `through_ts` with a `CarryCallerRows` (§R7.4 step 4, §R7.8):
    /// each run's rows that a read returns, read from the file.
    pub(crate) fn carry_caller_rows(
        &mut self,
        source_id: u32,
        name: &str,
        through_ts: i64,
    ) -> Result<()> {
        if self.regions.is_none() {
            return Err(Self::not_regions("CarryCallerRows"));
        }
        let op = self.caller_rows_op(source_id, name, through_ts)?;
        self.region_commit(&[op])
    }

    /// The bytes a `CarryCallerRows` of `name` through `through_ts` adds to
    /// its commit, about (24 bytes of meta a row: its `ts` and its `blob`),
    /// found from the framing and meta of the name's runs, with no row
    /// read.
    pub(super) fn caller_rows_need(
        &self,
        source_id: u32,
        name: &str,
        through_ts: i64,
    ) -> Result<u64> {
        Ok(caller_need(&self.caller_refs(source_id, name, through_ts)?))
    }

    /// The place of each live caller row of `name` at or below
    /// `through_ts` that a read returns, from the framing and meta of the
    /// name's runs.
    fn caller_refs(&self, source_id: u32, name: &str, through_ts: i64) -> Result<Vec<(i64, Ref)>> {
        let mut refs = Vec::new();
        let names = [(source_id, name.to_string(), through_ts)];
        match self.walk_caller_rows(&names, |_, ts, at| refs.push((ts, at))) {
            Ok(mut errors) => errors.pop().flatten().map_or(Ok(refs), Err),
            Err(e) => Err(e),
        }
    }

    /// Walk once, in file order, the records that hold the runs of
    /// `names`, each a source, a name and a `through_ts`, and pass each
    /// live caller row of name `i` at or below its `through_ts` that a read
    /// returns to `each(i, ts, place)`, reading only the framing and meta
    /// of each record (§R7.4 step 4).
    ///
    /// A name whose runs lie in a record that cannot be read or decoded
    /// gets that error in the list returned, at its index, and `each` may
    /// have seen some of its rows; the others are whole. It holds the runs
    /// of `names`, copied from the catalog, and one record's meta and
    /// decoded operations at a time: a record is read once however many of
    /// the names it holds rows of, where reading the runs of each name
    /// alone reads a record holding many names' rows once for each of them.
    pub(super) fn walk_caller_rows(
        &self,
        names: &[(u32, String, i64)],
        mut each: impl FnMut(usize, i64, Ref),
    ) -> Result<Vec<Option<Error>>> {
        let mut by_record: BTreeMap<u64, Vec<(usize, CallerRun)>> = BTreeMap::new();
        for (i, (source_id, name, through_ts)) in names.iter().enumerate() {
            let source = self
                .catalog
                .sources
                .get(source_id)
                .ok_or_else(|| Error::Message(format!("source {source_id} does not exist")))?;
            for run in source.caller.get(name).map_or(&[][..], |n| &n.runs) {
                if run.first_ts <= *through_ts {
                    by_record.entry(run.record).or_default().push((i, *run));
                }
            }
        }
        let what = self.path.display().to_string();
        let r = self.rg();
        let m = Mapped {
            inner: &self.media,
            space: &r.space,
            check_headers: false,
        };
        let mut errors: Vec<Option<Error>> = names.iter().map(|_| None).collect();
        for (record, runs) in by_record {
            let end = addr(seq_of(record), r.region_bytes);
            let decoded = read_framed(&m, record, end)
                .map_err(io(&self.path, "read caller rows from"))
                .and_then(|f| {
                    f.ok_or_else(|| {
                        super::corrupt(
                            &what,
                            format!("the caller rows at {record:#x} do not check"),
                        )
                    })
                })
                .and_then(|f| {
                    let c = decode_commit_in(&f.meta, f.head.body_len, Some(&r.space)).map_err(
                        |e| super::corrupt(&what, format!("the caller rows at {record:#x}: {e:?}")),
                    )?;
                    Ok((f.body_start(), c))
                });
            let (body_start, c) = match decoded {
                Ok(d) => d,
                Err(e) => {
                    for (i, _) in runs {
                        errors[i].get_or_insert_with(|| same_error(&e));
                    }
                    continue;
                }
            };
            for (i, run) in runs {
                let (Some(Op::CallerRows { rows: held, .. })
                | Some(Op::CarryCallerRows { rows: held, .. })) = c.ops.get(run.op_index as usize)
                else {
                    errors[i].get_or_insert_with(|| {
                        super::corrupt(
                            &what,
                            format!("the record at {record:#x} holds no caller rows there"),
                        )
                    });
                    continue;
                };
                let through_ts = names[i].2;
                for (ts, b) in held {
                    if *ts <= through_ts && run.reads(*ts) {
                        each(i, *ts, b.at(body_start));
                    }
                }
            }
        }
        Ok(errors)
    }

    /// The `CarryCallerRows` of [`Self::carry_caller_rows`], its rows read
    /// and checked. Refused before a row is read when the rows alone do not
    /// fit a commit.
    pub(super) fn caller_rows_op(
        &self,
        source_id: u32,
        name: &str,
        through_ts: i64,
    ) -> Result<Op<Vec<u8>>> {
        let refs = self.caller_refs(source_id, name, through_ts)?;
        self.caller_rows_op_at(source_id, name, through_ts, refs)
    }

    /// The `CarryCallerRows` of the rows at `refs`, which
    /// [`Self::walk_caller_rows`] found for `name` through `through_ts`:
    /// each read and checked against its CRC. Refused before a row is read
    /// when the rows alone do not fit a commit.
    pub(super) fn caller_rows_op_at(
        &self,
        source_id: u32,
        name: &str,
        through_ts: i64,
        refs: Vec<(i64, Ref)>,
    ) -> Result<Op<Vec<u8>>> {
        let what = self.path.display().to_string();
        let r = self.rg();
        let m = Mapped {
            inner: &self.media,
            space: &r.space,
            check_headers: false,
        };
        let need = caller_need(&refs);
        if !self.rg().mutated(Mutation::CarryReadsBeforeFitCheck) {
            self.check_commit_room(need)?;
        }
        let mut rows = Vec::with_capacity(refs.len());
        for (ts, at) in refs {
            let bytes = m
                .read_vec_at(at.offset, at.len as usize)
                .map_err(io(&self.path, "read caller rows from"))?;
            // Restated under a fresh CRC, a damaged row would read as
            // sound from then on, and `verify` could not see it.
            if crc32c::crc32c(&bytes) != at.crc && !self.rg().mutated(Mutation::CarryTrustsRowCrc) {
                return Err(super::corrupt(
                    &what,
                    format!(
                        "a caller row at offset {:#x} does not match its CRC",
                        at.offset
                    ),
                ));
            }
            rows.push((ts, bytes));
        }
        if self.rg().mutated(Mutation::CarryReadsBeforeFitCheck) {
            self.check_commit_room(need)?;
        }
        Ok(Op::CarryCallerRows {
            source_id,
            name: name.to_string(),
            through_ts,
            rows,
        })
    }

    /// Restate the body of document revision `uuid` with a `CarryDocument`
    /// (§R7.4 step 4, §R7.8), read from the file. The revision found is
    /// the first with that uuid, as the catalog applies the operation.
    pub(crate) fn carry_document(&mut self, uuid: &str) -> Result<()> {
        if self.regions.is_none() {
            return Err(Self::not_regions("CarryDocument"));
        }
        let op = self.document_op(uuid)?;
        self.region_commit(&[op])
    }

    /// The `CarryDocument` of [`Self::carry_document`], its body read and
    /// checked.
    pub(super) fn document_op(&self, uuid: &str) -> Result<Op<Vec<u8>>> {
        let body = self
            .catalog
            .documents
            .iter()
            .find(|d| d.uuid == uuid)
            .ok_or_else(|| Error::Message(format!("document revision {uuid} does not exist")))?
            .content
            .as_ref()
            .ok_or_else(|| Error::Message(format!("document revision {uuid} has no body")))?
            .1;
        let r = self.rg();
        let m = Mapped {
            inner: &self.media,
            space: &r.space,
            check_headers: false,
        };
        let bytes = m
            .read_vec_at(body.offset, body.len as usize)
            .map_err(io(&self.path, "read a document body from"))?;
        if crc32c::crc32c(&bytes) != body.crc {
            return Err(super::corrupt(
                &self.path.display().to_string(),
                format!("the body of document revision {uuid} does not match its CRC"),
            ));
        }
        Ok(Op::CarryDocument {
            uuid: uuid.to_string(),
            body: bytes,
        })
    }
}
