//! The cleaning pass (FORMAT-v6-regions §R7.4) and freeing left head
//! regions while the writer runs (§R7.2, §R7.3), through the real region
//! writer and readers. After each case the same contents read back, the
//! writer's live counters equal a rebuild, a reopen gives the same catalog,
//! and `verify(Full)` reports nothing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::*;
use crate::archive::v6::catalog::Catalog;
use crate::archive::v6::fault::{Fault, Faults};
use crate::archive::v6::ops::{Op, MOVE_DATA};
use crate::archive::v6::region::{seq_of, Role, Slot, Vector};
use crate::archive::v6::writer::regions::PassEnd;
use crate::archive::{CallerRow, Depth, Layout, SegmentMeta, SourceMeta, WalRow};

const S: u64 = 4 << 20;
const KIND: &str = "k";

fn layout() -> Layout {
    Layout::Regions { region_bytes: S }
}

/// What a reader reads of the file: the live rows of stream `w`, each
/// segment of stream `s` with its caller index, the caller rows of `c`,
/// and the documents.
#[derive(Debug, Clone, PartialEq)]
struct Snap {
    rows: Vec<(i64, Vec<u8>)>,
    segments: Vec<(u64, Vec<u8>, Option<Vec<u8>>)>,
    caller: Vec<(i64, Vec<u8>)>,
    docs: Vec<Option<String>>,
}

fn snap(db: &Archive, id: i64) -> Snap {
    let rows = db
        .live_wal(id, "w")
        .unwrap()
        .into_iter()
        .map(|r| (r.ts, r.row))
        .collect();
    let segments = db
        .read_segment_indexes(id, "s")
        .unwrap_or_default()
        .into_iter()
        .map(|(q, i)| (q, db.read_segment_bytes(id, "s", q).unwrap().unwrap(), i))
        .collect();
    let caller = db
        .read_caller_rows(id, "c", i64::MIN, i64::MAX)
        .unwrap()
        .into_iter()
        .map(|r| (r.ts, r.blob))
        .collect();
    let docs = (0..3)
        .map(|n| db.document(KIND, &format!("d{n}")).unwrap().map(|d| d.body))
        .collect();
    Snap {
        rows,
        segments,
        caller,
        docs,
    }
}

/// A region file with one source, written through `ArchiveMut`.
struct T {
    _d: tempfile::TempDir,
    path: PathBuf,
    db: Option<ArchiveMut>,
    faults: Faults,
    id: i64,
    src: u32,
}

impl T {
    fn new() -> T {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.dendro");
        let faults = Faults::none();
        let mut db =
            ArchiveMut::create_with_layout_faults(&path, layout(), faults.clone()).unwrap();
        let meta = SourceMeta {
            labels: [("n".to_string(), "a".to_string())].into_iter().collect(),
            metadata: Default::default(),
            clock_anchor_wall_ns: 0,
        };
        let id = db.insert_source(&meta).unwrap();
        let src = db.with_log_writer(|w| *w.catalog().sources.keys().next().unwrap());
        T {
            _d: dir,
            path,
            db: Some(db),
            faults,
            id,
            src,
        }
    }

    fn w<R>(&self, f: impl FnOnce(&mut LogWriter) -> R) -> R {
        self.db.as_ref().expect("a writer").with_log_writer(f)
    }

    fn db(&mut self) -> &mut ArchiveMut {
        self.db.as_mut().expect("a writer")
    }

    fn stream(&self, name: &str) -> u32 {
        self.w(|w| w.catalog().sources[&self.src].stream_id(name).unwrap())
    }

    /// Rows of `stream` at `ts`, `n` bytes each, one commit per row.
    fn rows(&mut self, stream: &str, ts: impl IntoIterator<Item = i64>, n: usize) {
        let id = self.id;
        for t in ts {
            let r = WalRow {
                stream: stream.into(),
                ts: t,
                wall_offset: 0,
                row: vec![(t % 251) as u8; n],
            };
            self.db().insert_wal_rows(id, &[r]).unwrap();
        }
    }

    /// Retire the rows of `stream` at or below `through`.
    fn retire(&self, stream: &str, through: i64) {
        let op: Op<Vec<u8>> = Op::RetireRows {
            source_id: self.src,
            stream_id: self.stream(stream),
            through_ts: through,
        };
        self.w(|w| w.commit(&[op])).unwrap();
    }

    fn segment(&mut self, seq: u64) {
        let id = self.id;
        let m = SegmentMeta {
            rows: 1,
            first_ts: seq as i64 * 10,
            last_ts: seq as i64 * 10 + 5,
        };
        let data = format!("segment {seq} {}", "d".repeat(seq as usize % 50));
        let index = format!("caller index {seq}");
        self.db()
            .insert_segment_with_index(id, "s", seq, &m, data.as_bytes(), Some(index.as_bytes()))
            .unwrap();
    }

    fn caller(&mut self, ts: impl IntoIterator<Item = i64>, n: usize) {
        let id = self.id;
        let rows: Vec<CallerRow> = ts
            .into_iter()
            .map(|t| CallerRow {
                ts: t,
                blob: vec![(t % 199) as u8; n],
            })
            .collect();
        self.db().insert_caller_rows(id, "c", &rows).unwrap();
    }

    fn doc(&mut self, n: u32, body: &str) {
        self.db()
            .put_document(KIND, &format!("d{n}"), "s", &format!("\"{body}\""))
            .unwrap();
    }

    fn change(&mut self) {
        self.w(|w| w.force_region_change());
        self.db().settle_for_test().unwrap();
    }

    fn head(&self) -> (u32, u64) {
        self.w(|w| w.head_region())
    }

    /// The `seq`s of the regions in use, by position.
    fn in_use(&self) -> BTreeMap<u32, (u64, Role)> {
        self.w(|w| w.regions_in_use_for_test())
            .into_iter()
            .map(|(p, s, r)| (p, (s, r)))
            .collect()
    }

    fn seq_in_use(&self, seq: u64) -> bool {
        self.in_use().values().any(|v| v.0 == seq)
    }

    fn stats(&self) -> crate::archive::RegionSpaceStats {
        self.db
            .as_ref()
            .unwrap()
            .space_stats()
            .unwrap()
            .regions
            .unwrap()
    }

    fn catalog(&self) -> Catalog {
        self.w(|w| w.catalog().clone())
    }

    fn snap(&self) -> Snap {
        snap(&Archive::open(&self.path).unwrap(), self.id)
    }

    fn reopen(&mut self) {
        drop(self.db.take());
        self.faults = Faults::none();
        self.db = Some(
            ArchiveMut::open_with_layout_faults(&self.path, layout(), self.faults.clone()).unwrap(),
        );
    }

    fn fail_in(&self, k: u64) {
        self.faults.set(Some(Fault::Fail {
            at: self.faults.count() + k,
        }));
    }

    fn live_checks(&self) {
        self.w(|w| assert_eq!(*w.region_live(), w.region_live_rebuilt()));
    }

    /// The checks after each case: the writer's live counters equal a
    /// rebuild; a reader opens the writer's catalog and reads `want`;
    /// `verify(Full)` reports nothing; a reopened writer has the same
    /// catalog and counters.
    fn checks(&mut self, want: &Snap) {
        self.live_checks();
        let c = self.catalog();
        assert_eq!(opened(&self.path), c);
        assert_eq!(&self.snap(), want);
        assert_eq!(&snap(&self.db.as_ref().unwrap().db, self.id), want);
        verified(&self.path);
        self.reopen();
        assert_eq!(self.catalog(), c);
        self.live_checks();
        assert_eq!(&self.snap(), want);
        verified(&self.path);
    }
}

fn opened(path: &Path) -> Catalog {
    let f = std::fs::File::open(path).unwrap();
    crate::archive::v6::log::open(&f, "t").unwrap().catalog
}

fn verified(path: &Path) {
    let rep = Archive::open(path).unwrap().verify(Depth::Full).unwrap();
    assert!(rep.problems.is_empty(), "{:?}", rep.problems);
}

fn role_at(path: &Path, p: u32) -> Option<Role> {
    let bytes = std::fs::read(path).unwrap();
    let (_, header, _) = crate::archive::v6::log::read_header(&bytes[..], "t").unwrap();
    let v = Vector::read(&bytes[..], header.region_bytes.unwrap(), &header.file_uuid)
        .unwrap()
        .unwrap();
    v.slots
        .get(p as usize)
        .and_then(Slot::header)
        .map(|h| h.role)
}

/// A file whose region at position 0 is a victim: a few live items of each
/// kind (rows of `w`, segments with caller indexes, caller rows,
/// documents) among 2.5 MiB of rows of `x`, which are then retired after
/// the writer has left the region. Returns the victim's `seq`. The commit
/// that retires `x` runs the pass that cleans it.
fn victim_fixture(t: &mut T) -> u64 {
    t.rows("w", 1..=5, 300);
    t.segment(1);
    t.segment(2);
    t.caller(100..110, 50);
    t.doc(0, "first");
    t.doc(1, "second");
    t.rows("x", 1..=40, 64 << 10);
    let (p, seq) = t.head();
    assert_eq!(p, 0);
    t.change();
    // Live items written after the change, in the new head.
    t.rows("w", 6..=7, 300);
    seq
}

/// §R7.4 and §R7.2: a closed head region at most half of whose bytes are
/// live is cleaned by the pass after a commit's sync: its rows, segment
/// blobs, caller rows and document bodies are restated elsewhere, it holds
/// nothing live, and it waits. The base's opening `Index` still names it
/// (the `Index` hold), so it stays in use until the next region change,
/// which frees it while the writer runs. Contents read the same after each
/// step.
#[test]
fn a_victim_is_cleaned_and_its_head_region_is_freed_at_the_next_change() {
    let mut t = T::new();
    let victim = victim_fixture(&mut t);
    let want = t.snap();
    assert_eq!(t.stats().cleanings, 0);
    t.retire("x", i64::MAX);
    let st = t.stats();
    assert_eq!(st.cleanings, 1, "{st:?}");
    assert!(st.bytes_cleaned > 0, "{st:?}");
    assert!(t.w(|w| w.cleaned_seqs()).contains(&victim));
    assert!(t.w(|w| w.waits_for_test(victim)));
    assert_eq!(st.regions_waiting, 1, "{st:?}");
    assert!(matches!(t.w(|w| w.last_pass()), Some((_, 1, Some(Ok(()))))));
    // Kept by the `Index` hold, though nothing in it is live.
    assert!(t.seq_in_use(victim), "the Index hold keeps the victim");
    assert_eq!(role_at(&t.path, 0), Some(Role::Head));
    assert_eq!(t.w(|w| w.region_live().by_seq_for_test(victim)), 0);
    // Nothing is read from the victim any more.
    let c = t.catalog();
    assert!(!crate::archive::v6::writer::regions::catalog_names_seq_for_test(&c, victim));
    t.checks(&want);
    // A writer open after a clean close goes on in the same region, whose
    // log still has the `Index` that names the victim; the next change
    // ends the hold and frees it while the writer runs.
    assert!(t.seq_in_use(victim));
    t.change();
    assert!(!t.seq_in_use(victim));
    assert_eq!(role_at(&t.path, 0), Some(Role::Tombstone));
    t.checks(&want);
}

/// §R7.2's `Index` hold, without a reopen between: the victim, cleaned,
/// is kept while the base's opening `Index` names it, through later
/// commits and passes, and freed at the next region change while the
/// writer runs, with the change's `Index` durable first.
#[test]
fn a_cleaned_head_region_waits_for_the_change_that_ends_the_index_hold() {
    let mut t = T::new();
    let victim = victim_fixture(&mut t);
    let want = t.snap();
    t.retire("x", i64::MAX);
    assert!(t.w(|w| w.cleaned_seqs()).contains(&victim));
    for ts in 8..20 {
        t.rows("w", [ts], 300);
        assert!(t.seq_in_use(victim), "kept by the Index hold at ts {ts}");
    }
    assert_eq!(role_at(&t.path, 0), Some(Role::Head));
    let want = Snap {
        rows: t.snap().rows,
        ..want
    };
    let freed_before = t.stats().regions_in_use;
    t.change();
    assert!(!t.seq_in_use(victim), "freed at the change, while running");
    assert_eq!(role_at(&t.path, 0), Some(Role::Tombstone));
    // One region taken by the change, one freed.
    assert_eq!(t.stats().regions_in_use, freed_before);
    t.checks(&want);
}

/// §R7.2: a left head region holding a live item is kept, through region
/// changes, until the item is removed and a change ends the `Index` hold;
/// one holding nothing live and named by no `Index` is freed at the
/// change that leaves it. The cleaner is off, so only retention empties
/// regions.
#[test]
fn a_head_region_is_kept_while_it_holds_a_live_item() {
    let _c = crate::archive::v6::writer::regions::no_cleaning();
    let mut t = T::new();
    t.rows("w", 1..=3, 1000);
    let (_, a) = t.head();
    t.change();
    // A region whose commits added nothing live: freed at the change that
    // leaves it, once the new `Index` is durable.
    let (_, b) = t.head();
    t.change();
    assert!(!t.seq_in_use(b), "an empty left region is freed at once");
    assert!(t.seq_in_use(a));
    t.change();
    assert!(t.seq_in_use(a), "its rows keep it");
    t.retire("w", 3);
    assert!(t.seq_in_use(a), "the Index hold keeps it");
    t.rows("w", [4], 10);
    let want = t.snap();
    t.change();
    assert!(!t.seq_in_use(a), "freed while the writer runs");
    t.checks(&want);
}

/// §R7.2, "durable": the full sync before a free fails. The region is not
/// freed then; a later free, after a full sync that returns, frees it.
/// The left region's tail punch, queued at the change, is still queued
/// when the full sync fails; the position is reused afterwards, and no
/// byte of the new region is lost (§R7.3).
#[test]
fn a_failed_full_sync_before_a_free_frees_nothing_and_loses_nothing() {
    let _c = crate::archive::v6::writer::regions::no_cleaning();
    let mut found = 0;
    for k in 1..12 {
        let mut t = T::new();
        t.rows("w", 1..=3, 1000);
        let (pa, a) = t.head();
        t.change();
        t.retire("w", 3);
        t.rows("w", [4], 10);
        // The change that ends the hold: its header and `Index`, then the
        // free's full sync; fail the `k`th of its calls.
        t.w(|w| w.force_region_change());
        t.fail_in(k);
        let settled = t.db().settle_for_test();
        t.faults.set(None);
        let changed = t.w(|w| w.pending_for_test()) == "none";
        if settled.is_err() || !changed || !t.seq_in_use(a) {
            continue;
        }
        // The change completed and the free's full sync failed.
        found += 1;
        // The writer goes on; a later change frees the region, and later
        // regions reuse its position.
        t.rows("w", 5..=8, 100);
        let want_rows = t.snap();
        t.change();
        assert!(
            !t.seq_in_use(a),
            "k {k}: freed after a full sync that returned"
        );
        // Reuse: changes until a head takes position `pa`, then rows in it
        // across its old tail, with full syncs.
        for _ in 0..4 {
            if t.head().0 == pa {
                break;
            }
            t.change();
        }
        assert_eq!(t.head().0, pa, "k {k}: the position is reused");
        for ts in 9..40 {
            t.w(|w| w.make_full_sync_due());
            t.rows("w", [ts], 4000);
        }
        t.w(|w| {
            w.make_full_sync_due();
            w.sync_if_due()
        })
        .unwrap();
        let want = t.snap();
        assert_eq!(want.rows.len(), want_rows.rows.len() + 31);
        t.checks(&want);
    }
    assert!(found > 0, "no k failed the full sync before the free");
}

/// §R7.3: a punch is keyed by its byte range. A left region's tail punch,
/// queued at the change, is still queued when the region is freed and the
/// free's full sync fails, so the region is free and not punched; the
/// position is then reused, and the next full sync must not run the old
/// punch over the new region's records.
#[test]
fn a_queued_tail_punch_does_not_punch_a_reused_position() {
    let _c = crate::archive::v6::writer::regions::no_cleaning();
    let mut t = T::new();
    t.w(|w| w.set_free_heads_for_test(false));
    t.rows("w", 1..=2, 100);
    t.retire("w", 2);
    let (pa, _) = t.head();
    // The change queues the left region's tail punch; no full sync runs it.
    t.change();
    // The free's full sync (after the tombstone's write) fails.
    t.fail_in(2);
    t.w(|w| w.free_for_test(&[pa]));
    t.faults.set(None);
    assert!(t.w(|w| w.free_positions_known()).contains(&(pa, false)));
    // The next head takes the position, and its records run past the old
    // log's end, under full syncs.
    t.change();
    assert_eq!(t.head().0, pa);
    for ts in 10..60 {
        t.w(|w| w.make_full_sync_due());
        t.rows("w", [ts], 4000);
    }
    t.w(|w| {
        w.make_full_sync_due();
        w.sync_if_due()
    })
    .unwrap();
    let want = t.snap();
    assert_eq!(want.rows.len(), 50);
    t.checks(&want);
}

/// The trap of §R7.4 step 3: a `MoveBlobs` whose commit does not fit is
/// refused before any blob is written: no cold region is opened, the file
/// does not grow, and the catalog is unchanged.
#[test]
fn a_move_whose_commit_does_not_fit_writes_nothing() {
    let _c = crate::archive::v6::writer::regions::no_cleaning();
    let mut t = T::new();
    t.segment(1);
    let stream = t.stream("s");
    // 120,000 entries of 41 bytes: a commit of about 4.9 MB, larger than
    // a 4 MiB region.
    let list = vec![(t.src, stream, 1u64, MOVE_DATA); 120_000];
    let len = std::fs::metadata(&t.path).unwrap().len();
    let before = t.catalog();
    let regions = t.in_use();
    let e = t.w(|w| w.move_blobs(&list)).unwrap_err();
    assert!(e.to_string().contains("does not fit"), "{e}");
    assert_eq!(std::fs::metadata(&t.path).unwrap().len(), len);
    assert_eq!(t.in_use(), regions, "no cold region opened");
    assert_eq!(t.catalog(), before);
    let want = t.snap();
    t.checks(&want);
}

/// §R7.4, a refusal: a victim's caller rows of one name, at or below the
/// carry's `through_ts`, do not fit one commit (most of them in other
/// regions). The call is refused with nothing changed; the victim is left
/// uncleaned for the pass, the pass ends, and later passes do not choose
/// it again while its live count is unchanged. Nothing is lost or freed.
#[test]
fn caller_rows_that_do_not_fit_one_commit_leave_the_victim_uncleaned() {
    let mut t = T::new();
    // The victim: a few caller rows at ts 5000, among dead rows of `x`.
    t.caller([5000], 50);
    t.rows("x", 1..=40, 64 << 10);
    let (_, victim) = t.head();
    t.change();
    // Older caller rows of the same name, 5 MiB in all, in two later
    // regions: the carry through 5000 restates them too.
    for chunk in 0..5 {
        let lo = 100 + chunk * 400;
        let id = t.id;
        let rows: Vec<CallerRow> = (lo..lo + 64)
            .map(|ts| CallerRow {
                ts,
                blob: vec![7; 16 << 10],
            })
            .collect();
        t.db().insert_caller_rows(id, "c", &rows).unwrap();
        if chunk == 2 {
            t.change();
        }
    }
    let want = t.snap();
    t.retire("x", i64::MAX);
    let st = t.stats();
    assert_eq!(st.cleanings, 0, "{st:?}");
    assert!(t.seq_in_use(victim));
    assert!(!t.w(|w| w.waits_for_test(victim)));
    assert_eq!(st.regions_uncleanable, 1, "{st:?}");
    let refused = |t: &T| t.w(|w| w.clean_passes());
    let (passes, most) = refused(&t);
    assert!(most <= 1, "one victim in the pass, refused once: {most}");
    // Later passes do not choose it again.
    let refusals_before = t.stats().regions_uncleanable;
    for ts in 1..20 {
        t.rows("w", [ts], 10);
        let (_, v) = t.w(|w| w.last_pass().map(|p| (p.0, p.1))).unwrap();
        assert_eq!(v, 0, "the refused victim is not chosen again (ts {ts})");
    }
    assert!(refused(&t).0 > passes);
    assert_eq!(t.stats().regions_uncleanable, refusals_before);
    let want = Snap {
        rows: t.snap().rows,
        ..want
    };
    t.checks(&want);
}

/// §R7.4, a refusal on damage: a live row of the victim does not match its
/// CRC. The carry is refused (`Corrupt`), the victim keeps its data and is
/// not freed, a later pass does not choose it again, and nothing else is
/// lost: every other item reads as before.
#[test]
fn a_damaged_row_leaves_the_victim_uncleaned_and_loses_nothing() {
    let mut t = T::new();
    let victim = victim_fixture(&mut t);
    let before = t.snap();
    // Damage the first live row of `w` in the victim, on disk.
    let (src, wid) = (t.src, t.stream("w"));
    let (at, len) = t.w(|w| {
        let st = &w.catalog().sources[&src].streams[&wid];
        let l = st.live.values().next().unwrap();
        let p = w
            .regions_in_use_for_test()
            .into_iter()
            .find(|u| u.1 == seq_of(l.row.offset))
            .unwrap()
            .0;
        (
            crate::archive::v6::region::region_start(p, S)
                + crate::archive::v6::region::within(l.row.offset),
            l.row.len as usize,
        )
    });
    {
        use std::os::unix::fs::FileExt;
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&t.path)
            .unwrap();
        f.write_all_at(&vec![0xee; len], at).unwrap();
        f.sync_all().unwrap();
    }
    t.retire("x", i64::MAX);
    let st = t.stats();
    assert_eq!(st.cleanings, 0, "{st:?}");
    assert_eq!(st.regions_uncleanable, 1, "{st:?}");
    assert!(t.seq_in_use(victim));
    for ts in 20..30 {
        t.rows("x", [ts], 10);
        assert_eq!(t.w(|w| w.last_pass().unwrap().1), 0, "not chosen again");
    }
    t.change();
    assert!(t.seq_in_use(victim), "not freed");
    // Everything but the damaged row reads as before.
    let db = Archive::open(&t.path).unwrap();
    assert!(
        db.live_wal(t.id, "w").is_err(),
        "the damage reads as damage"
    );
    let s = snap_without_rows(&db, t.id);
    assert_eq!(s.segments, before.segments);
    assert_eq!(s.caller, before.caller);
    assert_eq!(s.docs, before.docs);
    t.live_checks();
}

fn snap_without_rows(db: &Archive, id: i64) -> Snap {
    let segments = db
        .read_segment_indexes(id, "s")
        .unwrap()
        .into_iter()
        .map(|(q, i)| (q, db.read_segment_bytes(id, "s", q).unwrap().unwrap(), i))
        .collect();
    let caller = db
        .read_caller_rows(id, "c", i64::MIN, i64::MAX)
        .unwrap()
        .into_iter()
        .map(|r| (r.ts, r.blob))
        .collect();
    let docs = (0..3)
        .map(|n| db.document(KIND, &format!("d{n}")).unwrap().map(|d| d.body))
        .collect();
    Snap {
        rows: Vec::new(),
        segments,
        caller,
        docs,
    }
}

/// §R7.4, a refusal on a damaged document body: as for a row.
#[test]
fn a_damaged_document_leaves_the_victim_uncleaned() {
    let mut t = T::new();
    let victim = victim_fixture(&mut t);
    let (at, len) = t.w(|w| {
        let d = &w.catalog().documents[0];
        let r = d.content.as_ref().unwrap().1;
        let p = w
            .regions_in_use_for_test()
            .into_iter()
            .find(|u| u.1 == seq_of(r.offset))
            .unwrap()
            .0;
        (
            crate::archive::v6::region::region_start(p, S)
                + crate::archive::v6::region::within(r.offset),
            r.len as usize,
        )
    });
    {
        use std::os::unix::fs::FileExt;
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&t.path)
            .unwrap();
        f.write_all_at(&vec![b'z'; len], at).unwrap();
        f.sync_all().unwrap();
    }
    t.retire("x", i64::MAX);
    assert_eq!(t.stats().cleanings, 0);
    assert_eq!(t.stats().regions_uncleanable, 1);
    for ts in 20..30 {
        t.rows("x", [ts], 10);
        assert_eq!(t.w(|w| w.last_pass().unwrap().1), 0, "not chosen again");
    }
    t.change();
    assert!(t.seq_in_use(victim), "not freed");
    t.live_checks();
}

/// §R7.4, *waits*, and §R7.7's `regions_with_stream_records`: a victim
/// holding a stream's `rows_from` record is cleaned, keeps a live count
/// above 0 for that record, and waits; no later pass chooses it again,
/// and a change does not free it.
#[test]
fn a_victim_holding_rows_from_waits_and_is_not_cleaned_again() {
    let mut t = T::new();
    t.rows("r", 1..=2, 10);
    let op: Op<Vec<u8>> = Op::ResetStream {
        source_id: t.src,
        stream_id: t.stream("r"),
        floor: None,
    };
    t.w(|w| w.commit(&[op])).unwrap();
    let victim = victim_fixture(&mut t);
    let want = t.snap();
    t.retire("x", i64::MAX);
    assert!(t.w(|w| w.cleaned_seqs()).contains(&victim));
    let live = t.w(|w| w.region_live().by_seq_for_test(victim));
    assert!(live > 0, "the rows_from record stays live");
    let st = t.stats();
    assert_eq!(st.regions_with_stream_records, 1, "{st:?}");
    assert_eq!(st.regions_waiting, 1, "{st:?}");
    for ts in 20..30 {
        t.rows("x", [ts], 10);
        assert_ne!(
            t.w(|w| w.last_pass().map(|p| p.0)),
            Some(PassEnd::VictimCap),
            "a cleaned victim is not chosen again"
        );
    }
    assert_eq!(t.stats().cleanings, 1);
    t.change();
    assert!(t.seq_in_use(victim), "kept for its rows_from record");
    let want = Snap {
        rows: t.snap().rows,
        ..want
    };
    t.checks(&want);
}

/// §R7.4's loop with streams carried again and again: two streams whose
/// rows are spread over many regions, with retention making regions
/// mostly dead. Every pass ends within as many victims as regions were in
/// use at its start (never at the cap), §R7.5's bound holds at the end of
/// each pass that did not stop on a failure, and the contents read back.
#[test]
fn passes_end_within_their_victims_while_streams_are_carried_again() {
    let mut t = T::new();
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |k: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % k
    };
    t.rows("w", [1], 10);
    t.rows("v", [1], 10);
    t.rows("x", [1], 10);
    let mut ts = 1i64;
    let mut passes_with_victims = 0;
    for step in 0..300 {
        ts += 1;
        // Mostly rows of `x`, which retention retires soon after; the
        // rows of `w` and `v` stay live, spread over every region, and each
        // victim's carry restates all of them again.
        let stream = ["w", "v", "x", "x", "x", "x", "x", "x"][next(8) as usize];
        t.rows(stream, [ts], (next(64) as usize + 1) << 10);
        if step % 40 == 39 {
            t.change();
        }
        if next(5) == 0 {
            t.retire("x", ts - 3);
        }
        let (end, victims, bound) = t.w(|w| w.last_pass()).unwrap();
        assert_ne!(end, PassEnd::VictimCap, "step {step}");
        if victims > 0 {
            passes_with_victims += 1;
        }
        if let Some(b) = bound {
            b.unwrap_or_else(|e| panic!("step {step}: {e}"));
        }
        let (_, most) = t.w(|w| w.clean_passes());
        assert!(most <= t.stats().regions_in_use + 2, "step {step}: {most}");
    }
    assert!(passes_with_victims > 0);
    assert!(t.stats().cleanings > 0);
    let want = t.snap();
    t.checks(&want);
}

/// A reader holding a view across a pass and the frees after it keeps its
/// answers, or gets `Evicted`; never other bytes.
#[test]
fn a_reader_held_across_a_pass_keeps_its_answers_or_is_evicted() {
    let mut t = T::new();
    victim_fixture(&mut t);
    let reader = Archive::open(&t.path).unwrap();
    let before = snap(&reader, t.id);
    t.retire("x", i64::MAX);
    t.change();
    t.change();
    assert!(t.stats().cleanings > 0);
    let after_rows = Archive::open(&t.path).unwrap().live_wal(t.id, "w").unwrap();
    // Without a refresh: the same answers, or `Evicted`.
    match reader.read_snapshot(|db| Ok(snap(db, t.id))) {
        Ok(s) => assert_eq!(s, before),
        Err(e) => assert!(matches!(e, crate::error::Error::Evicted { .. }), "{e:?}"),
    }
    // After a refresh: the file's present contents.
    reader.refresh().unwrap();
    let s = snap(&reader, t.id);
    assert_eq!(s.segments, before.segments);
    assert_eq!(s.caller, before.caller);
    assert_eq!(s.docs, before.docs);
    assert_eq!(
        s.rows,
        after_rows
            .into_iter()
            .map(|r| (r.ts, r.row))
            .collect::<Vec<_>>()
    );
}

/// §R10: cleaning changes no data a follower sees: a publisher's stream
/// is the same, frame for frame, for two files written alike, one with
/// the cleaner on and one with it off.
#[test]
fn a_followers_stream_is_the_same_with_cleaning_on_and_off() {
    use crate::replicate::{ArchivePublisher, Frame};
    fn stream(on: bool) -> (Vec<Vec<Frame>>, Vec<Frame>, u64) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.dendro");
        let mut db = ArchiveMut::create_with_layout(&path, layout()).unwrap();
        db.with_log_writer(|w| w.set_cleaning_here(on));
        let meta = SourceMeta {
            labels: [("n".to_string(), "a".to_string())].into_iter().collect(),
            metadata: Default::default(),
            clock_anchor_wall_ns: 0,
        };
        let id = db
            .insert_source_with_uuid(&meta, Some("1b4e28ba-2fa1-41d2-883f-0016d3cca427"))
            .unwrap();
        let src = db.with_log_writer(|w| *w.catalog().sources.keys().next().unwrap());
        let reader = Archive::open(&path).unwrap();
        let (mut publisher, opening) = ArchivePublisher::catching_up(&reader, i64::MIN).unwrap();
        let mut polls = vec![opening];
        for round in 0..4i64 {
            for k in 0..30i64 {
                let ts = round * 1000 + k;
                // One commit per stream, so that a record of `x` dies
                // whole when `x` is retired.
                for s in ["w", "x"] {
                    let row = WalRow {
                        stream: s.into(),
                        ts,
                        wall_offset: 0,
                        row: vec![(ts % 251) as u8; if s == "x" { 32 << 10 } else { 100 }],
                    };
                    db.insert_wal_rows(id, &[row]).unwrap();
                }
            }
            reader.refresh().unwrap();
            polls.push(publisher.next(&reader).unwrap());
            db.with_log_writer(|w| w.force_region_change());
            db.settle_for_test().unwrap();
            let x = db.with_log_writer(|w| w.catalog().sources[&src].stream_id("x").unwrap());
            let op: Op<Vec<u8>> = Op::RetireRows {
                source_id: src,
                stream_id: x,
                through_ts: round * 1000 + 1000,
            };
            db.with_log_writer(|w| w.commit(&[op])).unwrap();
            reader.refresh().unwrap();
            polls.push(publisher.next(&reader).unwrap());
        }
        let cleanings = db.space_stats().unwrap().regions.unwrap().cleanings;
        drop(db);
        let late = Archive::open(&path).unwrap();
        let (_, opening) = ArchivePublisher::catching_up(&late, i64::MIN).unwrap();
        (polls, opening, cleanings)
    }
    let (on, on_late, cleanings) = stream(true);
    let (off, off_late, none) = stream(false);
    assert!(cleanings > 0, "the cleaner cleaned");
    assert_eq!(none, 0);
    assert_eq!(on, off);
    assert_eq!(on_late, off_late);
}

/// Small `Index` parts and cold regions for writers this thread makes,
/// until dropped.
struct SmallParts;

impl Drop for SmallParts {
    fn drop(&mut self) {
        crate::archive::v6::writer::regions::set_part_limits(None);
        crate::archive::v6::writer::regions::set_cold_cap(None);
    }
}

fn small_parts() -> SmallParts {
    crate::archive::v6::writer::regions::set_part_limits(Some((6 << 10, 1 << 10)));
    crate::archive::v6::writer::regions::set_cold_cap(Some(256 << 10));
    SmallParts
}

/// A file whose closed cold region is a victim holding `Index` parts the
/// newest `Index` names and live moved blobs, among moved blobs whose
/// segments were dropped. Returns the victim's `seq`. The cleaner is off
/// until it returns; the next commit runs the pass that cleans it.
fn parts_victim_fixture(t: &mut T) -> u64 {
    t.w(|w| w.set_cleaning_here(false));
    for q in 1..80 {
        t.segment(q);
    }
    t.w(|w| w.write_index()).unwrap();
    let cold = t
        .in_use()
        .into_iter()
        .find(|(_, v)| v.1 == Role::Cold)
        .map(|(_, v)| v.0)
        .expect("parts in a cold region");
    // Large blobs moved into the same cold region, most of them dropped.
    let stream = t.stream("s");
    let big: Vec<Op<Vec<u8>>> = (100..120)
        .map(|seq| {
            Op::Segment(crate::archive::v6::ops::SegmentOp {
                source_id: t.src,
                stream_id: stream,
                seq,
                rows: 1,
                first_ts: seq as i64 * 10,
                last_ts: seq as i64 * 10 + 5,
                dropped_leading: 0,
                data: vec![(seq % 251) as u8; 8 << 10],
                index: None,
            })
        })
        .collect();
    t.w(|w| w.commit(&big)).unwrap();
    // One `Blobs` record each, so that a dropped segment's copy dies.
    for q in 100..120 {
        t.w(|w| w.move_blobs(&[(t.src, stream, q, MOVE_DATA)]))
            .unwrap();
    }
    assert!(
        (100..120).all(|q| t.w(|w| seq_of(
            w.catalog().sources[&t.src].streams[&stream].segments[&q]
                .data
                .offset
        )) == cold),
        "the moved blobs share the parts' cold region"
    );
    let drop: Vec<(u32, u64)> = (100..117).map(|q| (stream, q)).collect();
    let op: Op<Vec<u8>> = Op::DropSegments {
        source_id: t.src,
        segments: drop,
    };
    t.w(|w| w.commit(&[op])).unwrap();
    t.w(|w| w.close_cold_for_test());
    t.change();
    t.w(|w| w.set_cleaning_here(true));
    cold
}

/// §R7.4 steps 3 and 5: a closed cold region holding `Index` parts and
/// live moved blobs is cleaned: its blobs move to another cold region, its
/// parts are written again or stated inline by the next `Index`, and it
/// waits for the change that drops its old parts, which frees it.
#[test]
fn a_cold_victim_with_parts_is_cleaned_and_freed_at_the_next_change() {
    let _p = small_parts();
    let mut t = T::new();
    let victim = parts_victim_fixture(&mut t);
    let want = t.snap();
    t.rows("w", [1], 10);
    assert!(
        t.w(|w| w.cleaned_seqs()).contains(&victim),
        "{:?}",
        t.stats()
    );
    assert!(t.seq_in_use(victim), "its old parts keep it");
    let want = Snap {
        rows: t.snap().rows,
        ..want
    };
    t.w(|w| w.write_index()).unwrap();
    t.change();
    assert!(!t.seq_in_use(victim), "freed at the change");
    t.checks(&want);
}

/// §R7.4's last paragraphs: each write or sync of a cleaning fails in turn
/// (a commit of step 2 or 4, a `Blobs` record's write or sync, the
/// `MoveBlobs` commit, a part's write or sync). The pass ends there; the
/// victim keeps what no synced commit moved and does not wait. The next
/// pass, after a later commit's sync, cleans it; contents read the same
/// throughout, and the checks hold at the end.
#[test]
fn each_failure_of_a_cleaning_ends_the_pass_and_the_next_pass_cleans_it() {
    let _p = small_parts();
    let mut seen: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    for parts in [false, true] {
        for k in 1..60 {
            let mut t = T::new();
            if parts {
                parts_victim_fixture(&mut t);
            } else {
                victim_fixture(&mut t);
            }
            let want = t.snap();
            t.fail_in(k);
            let id = t.id;
            let r = if parts {
                t.db().insert_wal_rows(
                    id,
                    &[WalRow {
                        stream: "w".into(),
                        ts: 1,
                        wall_offset: 0,
                        row: vec![1; 10],
                    }],
                )
            } else {
                let op: Op<Vec<u8>> = Op::RetireRows {
                    source_id: t.src,
                    stream_id: t.stream("x"),
                    through_ts: i64::MAX,
                };
                t.w(|w| w.commit(&[op]))
            };
            t.faults.set(None);
            if r.is_err() {
                continue;
            }
            let Some((PassEnd::Failed, _, None)) = t.w(|w| w.last_pass()) else {
                continue;
            };
            let (step, victim, e) = t.w(|w| w.last_clean_failure()).unwrap();
            // A marker written after a cleaning's synced commit fails only
            // after that cleaning completed ("after"); any other stop leaves
            // its victim uncleaned.
            assert!(
                step == "after" || !t.w(|w| w.cleaned_seqs()).contains(&victim),
                "k {k} {step}: a stopped cleaning does not make the victim wait by the first item"
            );
            seen.entry(step).or_default().push(e);
            // Readers read the same, before anything more is written.
            let mid = t.snap();
            assert_eq!(mid.segments, want.segments, "k {k} {step}");
            assert_eq!(mid.caller, want.caller, "k {k} {step}");
            assert_eq!(mid.docs, want.docs, "k {k} {step}");
            verified(&t.path);
            // The next passes.
            for ts in 200..203 {
                t.rows("w", [ts], 10);
            }
            let (end, _, bound) = t.w(|w| w.last_pass()).unwrap();
            assert_ne!(end, PassEnd::Failed, "k {k} {step}");
            assert!(bound.is_some_and(|b| b.is_ok()), "k {k} {step}");
            assert!(
                t.w(|w| w.cleaned_seqs()).contains(&victim)
                    || t.w(|w| w.region_live().by_seq_for_test(victim)) == 0
                    || !t.seq_in_use(victim),
                "k {k} {step}: the next pass cleans the victim"
            );
            let now = t.snap();
            assert_eq!(now.segments, want.segments, "k {k} {step}");
            assert_eq!(now.caller, want.caller, "k {k} {step}");
            assert_eq!(now.docs, want.docs, "k {k} {step}");
            t.checks(&now);
        }
    }
    for step in ["rows", "blobs", "caller rows", "documents", "parts"] {
        assert!(
            seen.contains_key(step),
            "no failure at step {step}: {seen:?}"
        );
    }
    let blobs = &seen["blobs"];
    assert!(
        blobs.iter().any(|e| e.contains("moved blobs"))
            && blobs.iter().any(|e| e.contains("append")),
        "a Blobs write or sync and a MoveBlobs commit both failed: {blobs:?}"
    );
}

/// §R7.4, the loop's test: a region that waits counts at its live parts'
/// bytes, here nothing. Once the first victim is cleaned the test holds,
/// and a second region, half live, is not cleaned in the same pass.
#[test]
fn the_loops_test_counts_a_waiting_region_at_its_live_parts() {
    let mut t = T::new();
    // The first victim, mostly rows of `x`.
    t.rows("w", [1], 300);
    t.rows("x", 1..=40, 64 << 10);
    let (_, a) = t.head();
    t.change();
    // The second: half rows of `y` to be retired, half rows of `v`.
    t.rows("y", 1..=8, 64 << 10);
    t.rows("v", 1..=8, 64 << 10);
    let (_, b) = t.head();
    t.change();
    // The head: 3 MiB of live rows of `u`.
    t.rows("u", 1..=48, 64 << 10);
    let want = t.snap();
    let op = |t: &T, s: &str| -> Op<Vec<u8>> {
        Op::RetireRows {
            source_id: t.src,
            stream_id: t.stream(s),
            through_ts: i64::MAX,
        }
    };
    let ops = [op(&t, "x"), op(&t, "y")];
    t.w(|w| w.commit(&ops)).unwrap();
    let cleaned = t.w(|w| w.cleaned_seqs());
    assert!(cleaned.contains(&a), "{cleaned:?}");
    assert!(
        !cleaned.contains(&b),
        "the test held after the first: {cleaned:?}"
    );
    let (in_use, live) = t.w(|w| w.clean_test_sums()).unwrap();
    assert!(in_use * 5 <= live * 6, "{in_use} {live}");
    t.checks(&want);
}

/// §R7.4: a region the pass itself closes is not a candidate in it. With
/// cold regions capped at 4 KiB, a cold region the victim's blobs fill is
/// at most half live (its header block counts among its bytes), and would
/// otherwise be chosen next, its copies moved into the next, and so on.
/// The pass ends within the regions in use at its start, and the §R7.5
/// bound, which leaves out the regions the pass closed, holds.
#[test]
fn a_pass_does_not_chase_its_own_copies() {
    crate::archive::v6::writer::regions::set_cold_cap(Some(4 << 10));
    struct Cap;
    impl Drop for Cap {
        fn drop(&mut self) {
            crate::archive::v6::writer::regions::set_cold_cap(None);
        }
    }
    let _c = Cap;
    let mut t = T::new();
    let id = t.id;
    for q in 1..40u64 {
        let m = SegmentMeta {
            rows: 1,
            first_ts: q as i64 * 10,
            last_ts: q as i64 * 10 + 5,
        };
        let data = vec![q as u8; 1500];
        t.db()
            .insert_segment_with_index(id, "s", q, &m, &data, None)
            .unwrap();
    }
    t.rows("x", 1..=40, 64 << 10);
    let (_, victim) = t.head();
    t.change();
    let want = t.snap();
    let at_start = t.stats().regions_in_use;
    let seqs_before: BTreeSet<u64> = t.in_use().values().map(|v| v.0).collect();
    t.retire("x", i64::MAX);
    let closed_by_pass = t
        .in_use()
        .into_iter()
        .filter(|(p, v)| v.1 == Role::Cold && !seqs_before.contains(&v.0) && *p != t.head().0)
        .count();
    assert!(
        closed_by_pass >= 2,
        "{closed_by_pass} cold regions closed by the pass"
    );
    let (end, victims, bound) = t.w(|w| w.last_pass()).unwrap();
    assert!(t.w(|w| w.cleaned_seqs()).contains(&victim));
    assert_ne!(end, PassEnd::VictimCap);
    assert!(victims <= at_start, "{victims} victims, {at_start} regions");
    assert!(bound.is_some_and(|b| b.is_ok()));
    assert!(t.w(|w| w.clean_violation()).is_none());
    t.checks(&want);
}

#[path = "region_cleaner_limits_tests.rs"]
mod limits;
