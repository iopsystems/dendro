//! A reader of a region file racing a writer (FORMAT-v6-regions §R5,
//! §R8): directed tests in which the file changes between two reads of
//! one open or refresh, at the read a rule depends on. Each names the rule
//! it checks; the test fails when the rule is removed or reordered.

use std::fs::File;
use std::path::Path;

use super::*;
use crate::archive::v6::region::parts_tests::large_segments_part;
use crate::archive::v6::region::testing::RegionFixture;

const S: u64 = 4 << 20;
const SOURCE: u32 = 1;
const STREAM: u32 = 1;

fn with_rows(n: i64) -> RegionFixture {
    let mut f = RegionFixture::create(S);
    assert_eq!(f.add_source("source"), SOURCE);
    assert_eq!(f.define_stream(SOURCE, "s"), STREAM);
    for ts in 1..=n {
        f.wal_row(SOURCE, STREAM, ts, format!("row {ts}").as_bytes());
    }
    f
}

fn rows(db: &Archive) -> Result<Vec<i64>> {
    Ok(db
        .live_wal(i64::from(SOURCE), "s")?
        .into_iter()
        .map(|r| r.ts)
        .collect())
}

/// A reader of the file at `path` whose reads run a hook once armed.
fn scripted(path: &Path) -> Archive {
    let what = path.display().to_string();
    let io = Io::Scripted(sys::os(File::open(path).unwrap()), Script::default());
    let opened = log::open(&io, &what).unwrap();
    let view = View::of(opened);
    Archive::from_state(what, State::Reader { io, view })
}

fn arm(db: &Archive, when: When, run: Box<dyn FnOnce() + Send>) {
    let State::Reader {
        io: Io::Scripted(_, script),
        ..
    } = &*db.state.borrow()
    else {
        panic!("not a scripted reader");
    };
    *script.0.borrow_mut() = Some(Hook { when, run });
}

/// Arm `db` so that at `when`, `path` comes to hold `image`.
fn rewrite_at(db: &Archive, path: &Path, image: Vec<u8>, when: When) {
    let path = path.to_path_buf();
    arm(
        db,
        when,
        Box::new(move || std::fs::write(&path, image).unwrap()),
    );
}

/// Whether the armed hook has run.
fn hook_ran(db: &Archive) -> bool {
    let State::Reader {
        io: Io::Scripted(_, script),
        ..
    } = &*db.state.borrow()
    else {
        panic!("not a scripted reader");
    };
    let ran = script.0.borrow().is_none();
    ran
}

/// How many reads of `n` bytes `f` makes through `db`.
fn reads_of(db: &Archive, n: usize, f: impl FnOnce()) -> u32 {
    arm(db, When::Read { n, at: u32::MAX }, Box::new(|| {}));
    f();
    let State::Reader {
        io: Io::Scripted(_, script),
        ..
    } = &*db.state.borrow()
    else {
        panic!("not a scripted reader");
    };
    let Some(Hook {
        when: When::Read { at, .. },
        ..
    }) = script.0.borrow_mut().take()
    else {
        panic!("the hook ran");
    };
    u32::MAX - at
}

fn regions(db: &Archive) -> RegionsOpened {
    let State::Reader { view, .. } = &*db.state.borrow() else {
        panic!("a reader");
    };
    view.regions.clone().expect("a region view")
}

fn streams(db: &Archive) -> usize {
    db.with(|c| c.sources[&SOURCE].streams.len()).unwrap()
}

const BLOCK: usize = 4096;

/// How many length reads [`log::open`] makes on the file at `path`.
fn lens_in_open(path: &Path) -> u32 {
    let script = Script::default();
    *script.0.borrow_mut() = Some(Hook {
        when: When::Len {
            at: u32::MAX,
            before: true,
        },
        run: Box::new(|| {}),
    });
    let io = Io::Scripted(sys::os(File::open(path).unwrap()), script);
    log::open(&io, "count").unwrap();
    let Io::Scripted(_, script) = &io else {
        unreachable!()
    };
    let Some(Hook {
        when: When::Len { at, .. },
        ..
    }) = &*script.0.borrow()
    else {
        panic!("the hook ran");
    };
    u32::MAX - at
}

/// §R8.2 step 4, third bullet: the in-progress header's `Index` is read
/// first, then that position's header again, after it. Here the view's
/// change in progress completed (its `Index` synced and a commit after
/// it), and between the probe and the `Index` read the writer moved on to
/// a new head beyond the probe's length and freed the region. The `Index`
/// then reads punched, and only a header read after it finds the
/// tombstone. Read before the `Index`, the header is still the view's, and
/// the refresh would stay on the base without the commit.
#[test]
fn the_in_progress_header_is_read_again_after_its_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut f = with_rows(2);
    f.begin_change(false);
    std::fs::write(&path, f.bytes()).unwrap();
    let db = scripted(&path);
    assert_eq!(rows(&db).unwrap(), vec![1, 2]);
    assert!(regions(&db).in_progress.is_some());
    // The change completes; a commit in the new head region.
    f.finish_change();
    f.define_stream(SOURCE, "t");
    std::fs::write(&path, f.bytes()).unwrap();
    // The writer grows the file, changes into the new position, and
    // frees the region of the view's change: a tombstone, a punch.
    let mut g = f.clone();
    g.change_region();
    g.free(1);
    // The refresh's 40-byte reads: the view's last record, framed again
    // in step 2, then the head of the in-progress `Index`.
    rewrite_at(&db, &path, g.bytes().to_vec(), When::Read { n: 40, at: 2 });
    assert_eq!(streams(&db), 2);
    assert!(hook_ran(&db));
}

/// The view's vector holding a value X whose `head_seq` is above `h`: a
/// head header that failed its sync and was evicted, after a cold header
/// with its `head_seq` became durable. A bound files a reader's view
/// with X: the refresh compares with `b` while X stays at its position.
fn bound_images() -> (RegionFixture, Vec<u8>) {
    let base = with_rows(2);
    let mut f = base.clone();
    let p = f.begin_change(false);
    f.cold_region(&[b"moved"]);
    f.set_header_block(p, &[0; BLOCK]);
    (base, f.bytes().to_vec())
}

/// §R8.2, "A head that failed, and the bound": while the probe takes X at
/// the bound's position, the refresh compares with `b` and does not open
/// again. Without the bound every refresh would open again for as long as
/// X stays.
#[test]
fn a_bound_spares_the_reopen_while_its_value_stays() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let (_, image) = bound_images();
    std::fs::write(&path, &image).unwrap();
    let db = scripted(&path);
    let r = regions(&db);
    let b = r.bound.expect("a bound");
    assert_eq!((r.h(), b.b, b.position), (1, 2, 2));
    // One header read in step 1 and one per position in the probe: no
    // open's vector reads.
    let reads = reads_of(&db, BLOCK, || db.refresh().unwrap());
    assert_eq!(reads, 1 + 3);
    assert_eq!(rows(&db).unwrap(), vec![1, 2]);
    assert!(regions(&db).bound.is_some());
}

/// §R8.2 step 4, first bullet: the bound applies only while the probe
/// takes, at its position, the value it was recorded with. Here X's page
/// was evicted too, and a writer that saw neither issued the failed
/// head's `seq` again, with another nonce, completed the change,
/// committed, and opened a cold region at X's position. Nothing it wrote
/// has a `head_seq` above `b`, so a bound applied without the position
/// check would keep the view behind a synced head. (X's position holds a
/// header that checks, so the probe takes it without reading it again.)
#[test]
fn a_bound_applies_only_while_its_value_stays() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let (base, image) = bound_images();
    std::fs::write(&path, &image).unwrap();
    let db = scripted(&path);
    let b = regions(&db).bound.expect("a bound");
    let mut g = base.clone();
    g.reseed(0x1234_5678);
    assert_eq!(g.begin_change(false), 1);
    g.finish_change();
    g.wal_row(SOURCE, STREAM, 3, b"row 3");
    assert_eq!(g.cold_region(&[b"other"]), b.position);
    let next = g.bytes().to_vec();
    assert_eq!(next.len(), image.len());
    std::fs::write(&path, &next).unwrap();
    assert_eq!(rows(&db).unwrap(), vec![1, 2, 3]);
    assert!(regions(&db).bound.is_none());
}

/// §R8.2 step 4, second bullet, check (a): the value the probe takes at
/// the view's head position must be the view's head. Here it changes
/// after step 1 read it, to a value no other condition catches: not a
/// head, with a `head_seq` of `v` and a `seq` other than `v`. The state
/// is made for the test: a writer frees the base only after a later head,
/// whose `seq` the tombstone's `head_seq` would carry. The refresh must
/// open again, which here finds no head region.
#[test]
fn the_view_head_changed_after_step_1_opens_again() {
    use crate::archive::v6::region::{RegionHeader, Role};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let f = with_rows(2);
    std::fs::write(&path, f.bytes()).unwrap();
    let db = scripted(&path);
    let head = regions(&db).base;
    let other = RegionHeader {
        seq: head.seq + 5,
        nonce: head.nonce ^ 1,
        role: Role::Tombstone,
        head_seq: head.seq,
        prev: None,
        ..head
    };
    let mut g = f.bytes().to_vec();
    let at = f.region_start(0) as usize;
    g[at..at + BLOCK].copy_from_slice(&other.encode_block());
    // Step 1's header read is the first 4,096-byte read; the probe's of
    // position 0 the second.
    rewrite_at(&db, &path, g, When::Read { n: BLOCK, at: 2 });
    let got = rows(&db);
    assert!(hook_ran(&db));
    assert!(matches!(got, Err(Error::Corrupt { .. })), "{got:?}");
}

/// §R8.2 step 3 and §R2.8: a probe read that does not check and differs
/// from the view's vector there overlapped a write, and is read again;
/// still mixed after three re-reads, the view opens again. The view
/// opened on one region; the writer then left it after a failed commit
/// X, changed into position 1 (a growth position, zeros in the view's
/// vector), and, after the probe's length read, grew the file, changed
/// into position 2 and freed position 1: its tombstone write is what the
/// probe reads mixed with the header it replaces. Taking the mix as a free
/// region, as a rule that reads again only where the vector held a header
/// would, presents X, which the change into position 1 excluded.
#[test]
fn a_mixed_header_read_at_the_probe_is_read_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut f = with_rows(2);
    std::fs::write(&path, f.bytes()).unwrap();
    let db = scripted(&path);
    assert_eq!(rows(&db).unwrap(), vec![1, 2]);
    f.wal_row_failed(SOURCE, STREAM, 3, b"row 3");
    f.change_region();
    f.change_region();
    let header = f.header_block(1);
    f.free(1);
    let tombstone = f.header_block(1);
    let mut mix = tombstone.clone();
    mix[..60].copy_from_slice(&header[..60]);
    f.set_header_block(1, &mix);
    let whole = f.bytes().to_vec();
    let two = whole[..(f.region_start(2) as usize)].to_vec();
    std::fs::write(&path, &two).unwrap();
    rewrite_at(
        &db,
        &path,
        whole,
        When::Len {
            at: 1,
            before: false,
        },
    );
    assert_eq!(rows(&db).unwrap(), vec![1, 2]);
    assert!(hook_ran(&db));
}

/// §R8.2 step 4, first bullet, by `head_seq`: a later head whose own
/// position the probe does not see as a head is still found through the
/// `head_seq` of a tombstone. The view is on position 0; at the probe's
/// length read position 1 holds a later head; then the writer grows the
/// file, changes into position 2, and frees position 1. The probe takes
/// the tombstone there, whose `head_seq` is the newest head's `seq`.
/// Comparing only head headers' `seq`s misses the move.
#[test]
fn a_tombstones_head_seq_opens_a_view_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut f = with_rows(2);
    std::fs::write(&path, f.bytes()).unwrap();
    let db = scripted(&path);
    assert_eq!(rows(&db).unwrap(), vec![1, 2]);
    f.change_region();
    let two = f.bytes().to_vec();
    f.change_region();
    f.free(1);
    f.wal_row(SOURCE, STREAM, 3, b"row 3");
    std::fs::write(&path, &two).unwrap();
    rewrite_at(
        &db,
        &path,
        f.bytes().to_vec(),
        When::Len {
            at: 1,
            before: false,
        },
    );
    assert_eq!(rows(&db).unwrap(), vec![1, 2, 3]);
    assert!(hook_ran(&db));
}

/// A later `Index` inside the head region is part of its log (§R2.4): one
/// appended between the open's reads does not fail the open.
#[test]
fn an_index_appended_during_the_open_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut f = with_rows(2);
    std::fs::write(&path, f.bytes()).unwrap();
    f.index();
    f.wal_row(SOURCE, STREAM, 3, b"row 3");
    for at in 1..=3 {
        std::fs::write(&path, with_rows(2).bytes()).unwrap();
        let script = Script::default();
        let image = f.bytes().to_vec();
        let p = path.clone();
        *script.0.borrow_mut() = Some(Hook {
            when: When::Len { at, before: false },
            run: Box::new(move || std::fs::write(&p, image).unwrap()),
        });
        let io = Io::Scripted(sys::os(File::open(&path).unwrap()), script);
        let opened = log::open(&io, "r").unwrap();
        let n = opened.catalog.sources[&SOURCE].streams[&STREAM].live.len();
        assert!(n == 2 || n == 3, "after length read {at}: {n} rows");
    }
}

/// A capped (synced) open whose region was reused after the cap was taken
/// reports `Evicted`, not `Corrupt` and not another region's log (§R8.3).
/// The synced view's first open finds a last commit with no record after
/// it, and opens again capped at its start; before that open reads the
/// header vector, the writer has retired the rows, left the region, freed
/// it and reused it.
#[test]
fn a_capped_open_over_a_reused_region_is_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut f = with_rows(2);
    f.wal_row_unsynced(SOURCE, STREAM, 3, b"row 3");
    std::fs::write(&path, f.bytes()).unwrap();
    let db = scripted(&path);
    f.marker();
    f.retire_rows(SOURCE, STREAM, 3);
    f.change_region();
    f.free(0);
    assert_eq!(f.change_region(), 0);
    // The capped open's first length read is the one after the synced
    // open's own.
    let at = lens_in_open(&path) + 1;
    rewrite_at(
        &db,
        &path,
        f.bytes().to_vec(),
        When::Len { at, before: true },
    );
    let got = db.read_synced(|a| a.live_wal(i64::from(SOURCE), "s"));
    assert!(hook_ran(&db));
    assert!(matches!(got, Err(Error::Evicted { .. })), "{got:?}");
}

/// §R5 step 6 and §R2.8: blocks that do not check compare by their
/// bytes. A free position's block that changes between the open's two
/// vector reads, from one value that does not check to another, overlapped
/// a write, and the open restarts.
#[test]
fn an_open_restarts_when_a_block_that_does_not_check_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let f = with_rows(2);
    let mut a = f.bytes().to_vec();
    let start = a.len();
    a.resize(start + S as usize, 0x11);
    let mut b = a.clone();
    b[start..start + BLOCK].fill(0x22);
    std::fs::write(&path, &a).unwrap();
    // The last length read of an open that does not restart is its
    // second vector's.
    let at = lens_in_open(&path);
    let script = Script::default();
    let p = path.clone();
    *script.0.borrow_mut() = Some(Hook {
        when: When::Len { at, before: true },
        run: Box::new(move || std::fs::write(&p, b).unwrap()),
    });
    let io = Io::Scripted(sys::os(File::open(&path).unwrap()), script);
    let (got, counts) = log::open_counting(&io, "r");
    got.unwrap();
    assert_eq!(counts.restarts, 1);
}

/// §R8.2 step 5: the view's last record and every record step 2 found are
/// read again after the probe, and a refresh opens again if one no longer
/// checks. Here step 2 found a commit and the record after it, and the
/// commit's pages were dropped and evicted during the probe.
#[test]
fn a_record_dropped_during_the_probe_is_not_presented() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut f = with_rows(2);
    std::fs::write(&path, f.bytes()).unwrap();
    let db = scripted(&path);
    assert_eq!(rows(&db).unwrap(), vec![1, 2]);
    let at = f.log_end() as usize;
    f.wal_row(SOURCE, STREAM, 3, b"row 3");
    std::fs::write(&path, f.bytes()).unwrap();
    let mut dropped = f.bytes().to_vec();
    dropped[at..at + 48].fill(0);
    rewrite_at(
        &db,
        &path,
        dropped,
        When::Len {
            at: 1,
            before: false,
        },
    );
    assert_eq!(rows(&db).unwrap(), vec![1, 2]);
    assert!(hook_ran(&db));
}

/// A source whose metadata is one key holding `n` bytes, moved into a
/// metadata part: a part whose body is a length no other read of a
/// refresh has.
fn add_part_source(f: &mut RegionFixture, uuid: &str, n: usize) -> (u32, u32) {
    let value = "m".repeat(n);
    let id = f.add_source_with_metadata(uuid, &[("k", &value)]);
    let i = f.move_metadata_to_part(id);
    (id, f.w.parts[i].body.len)
}

/// §R3.1 "Reading" and §R8.2 step 2: "a refresh reads only parts it has
/// not seen". The view opened on an `Index` naming two parts. A first
/// refresh meets an `Index` naming the same two; a second meets one
/// naming them and a third. Counted by the length of each part's body,
/// the first refresh reads no part and the second reads the third part
/// once and the other two not at all. A refresh that read every part an
/// `Index` names, or an open, would read the first two again.
#[test]
fn a_refresh_reads_only_the_parts_it_has_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut f = with_rows(1);
    let (_, l1) = add_part_source(&mut f, "one", 300);
    let (_, l2) = add_part_source(&mut f, "two", 500);
    f.index();
    let state0 = f.bytes().to_vec();
    f.wal_row(SOURCE, STREAM, 2, b"row 2");
    f.index();
    let state1 = f.bytes().to_vec();
    let (three, l3) = add_part_source(&mut f, "three", 700);
    f.wal_row(SOURCE, STREAM, 3, b"row 3");
    f.index();
    let state2 = f.bytes().to_vec();
    let lens = [l1, l2, l3].map(|l| l as usize);
    let mut counts = Vec::new();
    for n in lens {
        std::fs::write(&path, &state0).unwrap();
        let db = scripted(&path);
        assert_eq!(regions(&db).parts.addresses().len(), 2);
        std::fs::write(&path, &state1).unwrap();
        let first = reads_of(&db, n, || db.refresh().unwrap());
        assert_eq!(rows(&db).unwrap(), vec![1, 2]);
        std::fs::write(&path, &state2).unwrap();
        let second = reads_of(&db, n, || db.refresh().unwrap());
        assert_eq!(rows(&db).unwrap(), vec![1, 2, 3]);
        assert_eq!(regions(&db).parts.addresses().len(), 3);
        counts.push((first, second));
    }
    assert_eq!(counts, vec![(0, 0), (0, 0), (0, 1)]);
    // The control: an open of the same file reads each of the three parts
    // once, so a read of a part's length is seen.
    let opened: Vec<u32> = lens.iter().map(|&n| reads_in_open(&state2, n)).collect();
    assert_eq!(opened, vec![1, 1, 1]);
    let db = scripted(&path);
    let src = db.read_sources().unwrap();
    let meta = |id: u32| {
        src.iter()
            .find(|s| s.id == i64::from(id))
            .map(|s| s.meta.metadata.clone())
    };
    assert_eq!(meta(three).unwrap().get("k").map(String::len), Some(700));
}

/// How many reads of `n` bytes [`log::open`] makes of a file holding
/// `image`.
fn reads_in_open(image: &[u8], n: usize) -> u32 {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("count.dendro");
    std::fs::write(&path, image).unwrap();
    let script = Script::default();
    *script.0.borrow_mut() = Some(Hook {
        when: When::Read { n, at: u32::MAX },
        run: Box::new(|| {}),
    });
    let io = Io::Scripted(sys::os(File::open(&path).unwrap()), script);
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

/// §R5 step 4: "a part already read is not read again". Two `Index`
/// records of the log name one part, and the open reads its body once.
#[test]
fn an_open_reads_a_part_two_index_records_name_once() {
    let mut f = with_rows(1);
    let (_, l1) = add_part_source(&mut f, "one", 300);
    f.index();
    f.wal_row(SOURCE, STREAM, 2, b"row 2");
    f.index();
    assert_eq!(reads_in_open(f.bytes(), l1 as usize), 1);
}

/// §R3.1 "Reading": a part never changes, so the open a refresh makes
/// takes the parts the view has read instead of reading them again, while
/// their regions hold the `seq` and nonce they were read under. The view
/// opened on an `Index` naming two parts; the writer changed region, and
/// the new head's `Index` names the same two. The refresh opens again and
/// reads neither body.
#[test]
fn the_open_a_refresh_makes_takes_the_parts_the_view_has_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut f = with_rows(1);
    let (_, l1) = add_part_source(&mut f, "one", 300);
    let (_, l2) = add_part_source(&mut f, "two", 500);
    f.index();
    let state0 = f.bytes().to_vec();
    let base0 = {
        std::fs::write(&path, &state0).unwrap();
        regions(&scripted(&path)).base
    };
    f.change_region();
    f.wal_row(SOURCE, STREAM, 2, b"row 2");
    let state1 = f.bytes().to_vec();
    let mut counts = Vec::new();
    for n in [l1, l2] {
        std::fs::write(&path, &state0).unwrap();
        let db = scripted(&path);
        std::fs::write(&path, &state1).unwrap();
        counts.push(reads_of(&db, n as usize, || db.refresh().unwrap()));
        let r = regions(&db);
        assert!(!r.base.same(&base0), "opened again on the new head");
        assert_eq!(r.parts.addresses().len(), 2);
        assert_eq!(rows(&db).unwrap(), vec![1, 2]);
    }
    assert_eq!(counts, vec![0, 0]);
    // The control: an open of the same file reads each body once.
    assert_eq!(reads_in_open(&state1, l1 as usize), 1);
}

/// The negative: the parts' cold region was freed and reused under the
/// same `seq` (a `seq` issued again, §R8.3), and holds the same part
/// bytes at the same addresses under another nonce. The open a refresh
/// makes does not take the bodies it holds, and reads each again.
#[test]
fn the_open_a_refresh_makes_reads_again_a_part_whose_region_was_reused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut f = with_rows(1);
    let (_, l1) = add_part_source(&mut f, "one", 300);
    let (_, l2) = add_part_source(&mut f, "two", 500);
    f.index();
    let state0 = f.bytes().to_vec();
    let cold = crate::archive::v6::region::seq_of(f.w.parts[0].body.offset);
    let (p, nonce) = f.w.space().region(cold).unwrap();
    f.w.reissue_cold(p);
    let (q, again) = f.w.space().region(cold).unwrap();
    assert_eq!(p, q);
    assert_ne!(nonce, again);
    f.change_region();
    f.wal_row(SOURCE, STREAM, 2, b"row 2");
    let state1 = f.bytes().to_vec();
    let mut counts = Vec::new();
    for n in [l1, l2] {
        std::fs::write(&path, &state0).unwrap();
        let db = scripted(&path);
        std::fs::write(&path, &state1).unwrap();
        counts.push(reads_of(&db, n as usize, || db.refresh().unwrap()));
        assert_eq!(rows(&db).unwrap(), vec![1, 2]);
    }
    assert_eq!(counts, vec![1, 1]);
}

/// §R8.3: a part's `ref` that a refresh read names a `seq` the view's
/// vector does not hold, a cold region opened after the view's open. The
/// `Index` naming it does not decode under the view's regions, and the
/// refresh opens again (§R8.3 extends the vector instead; the outcome, a
/// view that holds the part, is the same).
#[test]
fn a_refresh_over_a_part_in_a_cold_region_opened_after_the_view_opens_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut f = with_rows(1);
    f.index();
    std::fs::write(&path, f.bytes()).unwrap();
    let db = scripted(&path);
    let before = regions(&db);
    let (id, _) = add_part_source(&mut f, "one", 300);
    let cold = crate::archive::v6::region::seq_of(f.w.parts[0].body.offset);
    assert!(
        before.space.region(cold).is_none(),
        "a region the view does not hold"
    );
    f.index();
    f.wal_row(SOURCE, STREAM, 2, b"row 2");
    std::fs::write(&path, f.bytes()).unwrap();
    db.refresh().unwrap();
    let r = regions(&db);
    assert!(r.space.region(cold).is_some());
    assert_eq!(r.parts.addresses(), vec![f.w.parts[0].body.offset]);
    assert_eq!(rows(&db).unwrap(), vec![1, 2]);
    let src = db.read_sources().unwrap();
    let meta = &src
        .iter()
        .find(|s| s.id == i64::from(id))
        .unwrap()
        .meta
        .metadata;
    assert_eq!(meta.get("k").map(String::len), Some(300));
}

/// A refresh charges the parts it reads and checks to the parts budget,
/// eight times the file's length plus 1 MiB (§R3.1 "Reading"), and opens
/// again past it; the open reports the parts budget. Here an `Index` the
/// refresh finds names one `Segments` body, every entry dead, three
/// hundred times: each check of it is charged per entry.
#[test]
fn a_refresh_past_its_parts_budget_opens_again_and_reports_it() {
    use crate::archive::v6::region::parts::{Body, Edits, PartRef};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut f = with_rows(1);
    f.segment(SOURCE, STREAM, 1, 1, 10, 10, b"seg");
    // The body is written, in a cold region the view's vector holds,
    // before the view opens; only the later `Index` names it.
    let seg = f.w.catalog.sources[&SOURCE].streams[&STREAM].segments[&1].clone();
    let n = 20_000u64;
    let entries: Vec<_> = (100..100 + n).map(|q| (STREAM, q, seg.clone())).collect();
    let space = f.w.space();
    let bytes = Body::Segments(entries).encode(crate::archive::v6::index::Addrs(Some(&space)));
    let body = f.w.write_part_bytes(&bytes);
    f.index();
    std::fs::write(&path, f.bytes()).unwrap();
    let db = scripted(&path);
    assert!(regions(&db)
        .space
        .region(crate::archive::v6::region::seq_of(body.offset))
        .is_some());
    let dead = vec![0xff; n.div_ceil(8) as usize];
    let refs: Vec<PartRef> = (0..300)
        .map(|_| PartRef {
            source_id: SOURCE,
            body,
            edits: Edits::Segments {
                entries: n as u32,
                dead: dead.clone(),
            },
        })
        .collect();
    f.w.parts_override = Some(refs);
    f.index();
    f.wal_row(SOURCE, STREAM, 2, b"row 2");
    let len = f.bytes().len() as u64;
    // Three hundred checks of 16 bytes an entry are more than the budget.
    assert!(300 * n * 16 > log::search_budget(len));
    std::fs::write(&path, f.bytes()).unwrap();
    let got = db.refresh();
    assert!(
        matches!(&got, Err(Error::Corrupt { detail, .. }) if detail.contains("cost more than")),
        "{got:?}"
    );
}

/// §R8.3: when a part's `ref` that a refresh read names a region whose
/// header no longer holds that `seq`, "the region was already freed or
/// reused, and the refresh opens again (§R5)". Here the writer wrote a
/// part into the view's cold region and an `Index` naming it, then an
/// `Index` naming no part, changed region and freed the cold region. The
/// refresh opens again, and the open, whose log names no part, succeeds.
#[test]
fn a_refresh_over_a_part_whose_region_was_freed_opens_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut f = with_rows(1);
    add_part_source(&mut f, "one", 300);
    f.index();
    std::fs::write(&path, f.bytes()).unwrap();
    let db = scripted(&path);
    let base = regions(&db).base;
    let cold = crate::archive::v6::region::seq_of(f.w.parts[0].body.offset);
    let (_, l2) = add_part_source(&mut f, "two", 500);
    assert_eq!(
        crate::archive::v6::region::seq_of(f.w.parts[1].body.offset),
        cold
    );
    f.index();
    f.unname_part(1);
    f.unname_part(0);
    f.index();
    f.change_region();
    let p =
        f.w.space()
            .region(cold)
            .map(|(p, _)| p)
            .expect("the cold region");
    f.free(p);
    f.wal_row(SOURCE, STREAM, 2, b"row 2");
    std::fs::write(&path, f.bytes()).unwrap();
    // Step 2 takes the part the view holds, after a read of its region's
    // header, which holds another `seq`: the refresh opens again before it
    // reads the new part.
    let reads = reads_of(&db, l2 as usize, || db.refresh().unwrap());
    assert_eq!(reads, 0);
    let r = regions(&db);
    assert!(!r.base.same(&base), "opened again on the new head");
    assert!(r.parts.is_empty());
    assert_eq!(rows(&db).unwrap(), vec![1, 2]);
}

/// The same rule in a file that does not change: the newest `Index`
/// names a part in a region freed under it, which no writer does. The
/// refresh opens again, and the open reports `Corrupt` (§R5 step 5:
/// "a reader whose two consecutive attempts read the same header vector
/// and meet the same mismatch reports `Corrupt`").
#[test]
fn a_refresh_over_a_part_in_a_freed_region_reports_the_opens_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut f = with_rows(1);
    add_part_source(&mut f, "one", 300);
    f.index();
    std::fs::write(&path, f.bytes()).unwrap();
    let db = scripted(&path);
    let cold = crate::archive::v6::region::seq_of(f.w.parts[0].body.offset);
    add_part_source(&mut f, "two", 500);
    f.index();
    let p = f.w.space().region(cold).map(|(p, _)| p).unwrap();
    f.free_unpunched(p);
    std::fs::write(&path, f.bytes()).unwrap();
    let got = db.refresh();
    assert!(
        matches!(&got, Err(Error::Corrupt { detail, .. }) if detail.contains(&format!("names seq {cold}"))),
        "{got:?}"
    );
}

/// A refresh across ordinary retention: the part names segments 1 and 2
/// in head region A, an `Index` sets their `dead` bits, the writer
/// changes region and frees A. The refresh opens again (the head
/// changed), and the open neither resolves the dead entries' `ref`s from
/// the part it holds nor from one it reads: the view holds segment 3.
#[test]
fn a_refresh_over_dead_entries_naming_a_freed_region_succeeds() {
    for opened_with_part in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.dendro");
        let mut f = RegionFixture::create(S);
        assert_eq!(f.add_source("source"), SOURCE);
        assert_eq!(f.define_stream(SOURCE, "s"), STREAM);
        f.segment(SOURCE, STREAM, 1, 1, 10, 10, b"one");
        f.segment(SOURCE, STREAM, 2, 1, 20, 20, b"two");
        let a = f.head_position();
        let mut db = None;
        if !opened_with_part {
            std::fs::write(&path, f.bytes()).unwrap();
            db = Some(scripted(&path));
        }
        f.change_region();
        f.segment(SOURCE, STREAM, 3, 1, 30, 30, b"three");
        f.move_segments_to_part(SOURCE);
        f.index();
        if opened_with_part {
            std::fs::write(&path, f.bytes()).unwrap();
            let d = scripted(&path);
            assert!(!regions(&d).parts.is_empty());
            db = Some(d);
        }
        let db = db.unwrap();
        f.drop_segment(SOURCE, STREAM, 1);
        f.drop_segment(SOURCE, STREAM, 2);
        f.index();
        f.change_region();
        f.free(a);
        std::fs::write(&path, f.bytes()).unwrap();
        db.refresh()
            .unwrap_or_else(|e| panic!("opened with the part: {opened_with_part}: {e}"));
        let segs: Vec<u64> = db
            .read_segments(i64::from(SOURCE), "s")
            .unwrap()
            .iter()
            .map(|s| s.seq)
            .collect();
        assert_eq!(segs, vec![3], "opened with the part: {opened_with_part}");
    }
}

/// A refresh's step 2 checks the parts of an `Index` whose `Sources`,
/// `Streams`, `Segments` and `Parts` sections equal those of one it has
/// checked already once: here a thousand such `Index` records naming a
/// `Segments` part of 12,000 entries, whose checks would cost more than
/// the parts budget, refresh without an open. An open reads the meta of
/// the base's first `Index`, and the refresh reads it 0 times.
#[test]
fn a_refresh_over_equal_index_records_checks_their_parts_once() {
    use crate::archive::v6::ops::{Op, SegmentOp};
    const N: u64 = 12_000;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut f = with_rows(1);
    let ops: Vec<Op<Vec<u8>>> = (1..=N)
        .map(|seq| {
            Op::Segment(SegmentOp {
                source_id: SOURCE,
                stream_id: STREAM,
                seq,
                rows: 1,
                first_ts: seq as i64,
                last_ts: seq as i64,
                dropped_leading: 0,
                data: vec![1],
                index: None,
            })
        })
        .collect();
    f.w.commit(&ops);
    f.move_segments_to_part(SOURCE);
    f.index();
    std::fs::write(&path, f.bytes()).unwrap();
    let db = scripted(&path);
    let first = f.first_index();
    let r = regions(&db);
    let m = crate::archive::v6::region::Mapped {
        inner: f.bytes(),
        space: &r.space,
        check_headers: false,
    };
    let at = r.space.to_addr(r.base.seq, first).unwrap();
    let meta_len = crate::archive::v6::record::read_framed(&m, at, u64::MAX)
        .unwrap()
        .unwrap()
        .meta
        .len();
    let seq = f.head_seq();
    f.w.write_indexes(1_000);
    f.wal_row(SOURCE, STREAM, 2, b"row 2");
    assert_eq!(f.head_seq(), seq, "one head log");
    let len = f.bytes().len() as u64;
    assert!(1_000 * N * 16 > log::search_budget(len));
    std::fs::write(&path, f.bytes()).unwrap();
    let reads = reads_of(&db, meta_len, || db.refresh().unwrap());
    assert_eq!(reads, 0, "the refresh opened again");
    assert_eq!(
        db.read_segments(i64::from(SOURCE), "s").unwrap().len(),
        N as usize
    );
}

/// A refresh over 1,000 `Index` records, each written after `cycle`, all
/// naming the parts of `f`, among them a `Segments` part of 12,000
/// entries, which the view has read: the records' parts check the same
/// way, so the refresh checks them once, stays within the parts budget,
/// and does not open the view again.
fn refreshes_over_cycles(mut f: RegionFixture, mut cycle: impl FnMut(&mut RegionFixture, i64)) {
    const N: usize = 12_000;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    f.wal_row(SOURCE, STREAM, 100_000, b"row");
    f.index();
    std::fs::write(&path, f.bytes()).unwrap();
    let db = scripted(&path);
    let r = regions(&db);
    let m = crate::archive::v6::region::Mapped {
        inner: f.bytes(),
        space: &r.space,
        check_headers: false,
    };
    let at = r.space.to_addr(r.base.seq, f.first_index()).unwrap();
    let meta_len = crate::archive::v6::record::read_framed(&m, at, u64::MAX)
        .unwrap()
        .unwrap()
        .meta
        .len();
    let first = f.head_seq();
    for c in 1..=1_000 {
        cycle(&mut f, c);
        f.index();
    }
    f.wal_row(SOURCE, STREAM, 200_000, b"last");
    assert_eq!(f.head_seq(), first, "one head log");
    std::fs::write(&path, f.bytes()).unwrap();
    let reads = reads_of(&db, meta_len, || db.refresh().unwrap());
    assert_eq!(reads, 0, "the refresh opened again");
    assert_eq!(rows(&db).unwrap().last(), Some(&200_000));
    assert_eq!(db.read_segments(i64::from(SOURCE), "s").unwrap().len(), N);
}

/// [`refreshes_over_cycles`] where each cycle appends one WAL row and
/// retires the one before it: the `Streams` section differs in every
/// record.
#[test]
fn a_refresh_over_index_records_each_after_an_appended_row_succeeds() {
    refreshes_over_cycles(large_segments_part(12_000), |f, c| {
        f.wal_row(SOURCE, STREAM, 100_000 + c, b"row");
        f.retire_rows(SOURCE, STREAM, 100_000 + c - 1);
    });
}

/// [`refreshes_over_cycles`] where each cycle patches one metadata key:
/// the `Sources` section differs in every record.
#[test]
fn a_refresh_over_index_records_each_after_a_metadata_patch_succeeds() {
    refreshes_over_cycles(large_segments_part(12_000), |f, c| {
        f.patch_metadata(SOURCE, &[("k", &c.to_string())], &[]);
    });
}

/// [`refreshes_over_cycles`] over a metadata part of 1,000 keys, where
/// each cycle removes one of them: the metadata part's `removed` edits
/// differ in every record, and the check does not read them.
#[test]
fn a_refresh_over_index_records_each_after_a_metadata_part_key_removal_succeeds() {
    use crate::archive::v6::region::parts_tests::large_segments_and_metadata_parts;
    refreshes_over_cycles(large_segments_and_metadata_parts(), |f, c| {
        f.patch_metadata(SOURCE, &[], &[&format!("k{:04}", c - 1)]);
    });
}

/// A refresh that finds a valid `Index` and then one whose `Segments`
/// part states 6 entries over a body of 1 checks both, and is `Corrupt`.
#[test]
fn a_refresh_checks_each_index_it_finds_after_a_valid_one() {
    use crate::archive::v6::region::parts::Edits;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.dendro");
    let mut f = with_rows(1);
    f.segment(SOURCE, STREAM, 1, 1, 10, 10, b"one");
    f.move_segments_to_part(SOURCE);
    std::fs::write(&path, f.bytes()).unwrap();
    let db = scripted(&path);
    f.index();
    let mut refs = f.w.parts_section();
    refs[0].edits = Edits::Segments {
        entries: 6,
        dead: vec![],
    };
    f.w.parts_override = Some(refs);
    f.index();
    f.wal_row(SOURCE, STREAM, 200, b"after");
    std::fs::write(&path, f.bytes()).unwrap();
    let e = db.refresh().unwrap_err();
    assert!(matches!(e, Error::Corrupt { .. }), "{e:?}");
    assert!(
        e.to_string()
            .contains("has 6 entries in the Parts section and 1 in its body"),
        "{e}"
    );
}
