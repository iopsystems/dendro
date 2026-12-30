//! A reader of a region file whose file is overwritten in place under it
//! (FORMAT-v6-regions §R8.2 "A file overwritten in place"): an earlier
//! copy of the same file restored over it, taken before a region change
//! or within the same head region, and another file of the same length
//! copied over it. Each case is checked for a refresh, a synced read, a
//! reopen and a blob read under a held view.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::*;
use crate::archive::{Layout, SegmentMeta, SourceMeta, WalRow};

const S: u64 = 4 << 20;
const STREAM: &str = "w";
const SEGS: &str = "s";

fn meta() -> SourceMeta {
    SourceMeta {
        labels: [("n".to_string(), "a".to_string())].into_iter().collect(),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

fn row(ts: i64, n: usize) -> WalRow {
    WalRow {
        stream: STREAM.into(),
        ts,
        wall_offset: 0,
        row: vec![(ts % 251) as u8; n],
    }
}

fn head_seq(db: &ArchiveMut) -> u64 {
    let state = db.db.state.borrow();
    let State::Writer(w) = &*state else {
        unreachable!("an ArchiveMut holds a writer")
    };
    w.head_region().1
}

/// A writer on a new region file at `path` with one source.
fn create(path: &Path) -> (ArchiveMut, i64) {
    let mut db = ArchiveMut::create_with_layout(path, Layout::Regions { region_bytes: S }).unwrap();
    let id = db.insert_source(&meta()).unwrap();
    (db, id)
}

/// Insert rows `from..=to` of `n` bytes each, one commit each.
fn insert(db: &mut ArchiveMut, id: i64, from: i64, to: i64, n: usize) {
    for ts in from..=to {
        db.insert_wal_rows(id, &[row(ts, n)]).unwrap();
    }
}

/// Insert segment `seq`, whose bytes are a blob.
fn segment(db: &mut ArchiveMut, id: i64, seq: u64) {
    let ts0 = seq as i64 * 1000;
    let m = SegmentMeta {
        rows: 10,
        first_ts: ts0,
        last_ts: ts0 + 999,
    };
    db.insert_segment(id, SEGS, seq, &m, &vec![seq as u8 + 1; 64 << 10])
        .unwrap();
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    /// An earlier copy taken before a region change: its newest head
    /// region has a lower `seq` than the one the reader holds.
    EarlierRegion,
    /// An earlier copy taken within the reader's head region: the same
    /// head region header, a shorter log.
    SameRegion,
    /// A file of another lineage, of the same length.
    Other,
}

/// The file a reader holds, and the image to write over it in place.
struct Case {
    _dir: tempfile::TempDir,
    path: PathBuf,
    id: i64,
    image: Vec<u8>,
    /// The rows of the file the reader holds.
    held_rows: usize,
    /// The newest segment of the file the reader holds.
    held_seg: u64,
}

fn case(kind: Kind) -> Case {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("held.dendro");
    let (mut db, id) = create(&path);
    let (copy, held_rows, held_seg) = match kind {
        Kind::EarlierRegion => {
            // Rows of 64 KiB: about 60 a region.
            insert(&mut db, id, 1, 30, 64 << 10);
            segment(&mut db, id, 0);
            let before = head_seq(&db);
            let copy = std::fs::read(&path).unwrap();
            insert(&mut db, id, 31, 200, 64 << 10);
            segment(&mut db, id, 1);
            assert!(head_seq(&db) > before, "a region change since the copy");
            (copy, 200, 1)
        }
        Kind::SameRegion | Kind::Other => {
            insert(&mut db, id, 1, 10, 1 << 10);
            segment(&mut db, id, 0);
            let before = head_seq(&db);
            let copy = std::fs::read(&path).unwrap();
            insert(&mut db, id, 11, 40, 1 << 10);
            segment(&mut db, id, 1);
            insert(&mut db, id, 41, 50, 1 << 10);
            assert_eq!(head_seq(&db), before, "no region change since the copy");
            (copy, 50, 1)
        }
    };
    drop(db);
    let image = match kind {
        Kind::Other => {
            // Another file, made the same way: another `file_uuid`.
            let other = dir.path().join("other.dendro");
            let (mut db, id) = create(&other);
            insert(&mut db, id, 1, 10, 1 << 10);
            segment(&mut db, id, 0);
            insert(&mut db, id, 11, 40, 1 << 10);
            segment(&mut db, id, 1);
            insert(&mut db, id, 41, 50, 1 << 10);
            drop(db);
            let image = std::fs::read(&other).unwrap();
            assert_eq!(
                image.len() as u64,
                std::fs::metadata(&path).unwrap().len(),
                "the same length"
            );
            image
        }
        _ => copy,
    };
    Case {
        _dir: dir,
        path,
        id,
        image,
        held_rows,
        held_seg,
    }
}

impl Case {
    /// A reader that has read every row, plain and synced.
    fn reader(&self) -> Archive {
        let db = Archive::open(&self.path).unwrap();
        assert_eq!(self.rows(&db).unwrap(), self.held_rows);
        assert_eq!(self.synced_rows(&db).unwrap(), self.held_rows);
        db
    }

    /// Overwrite the file in place: the same inode, as `cp` does.
    fn overwrite(&self) {
        std::fs::write(&self.path, &self.image).unwrap();
    }

    fn rows(&self, db: &Archive) -> Result<usize> {
        Ok(db.live_wal(self.id, STREAM)?.len())
    }

    fn synced_rows(&self, db: &Archive) -> Result<usize> {
        db.read_synced(|d| Ok(d.live_wal(self.id, STREAM)?.len()))
    }

    fn blob(&self, db: &Archive) -> Result<usize> {
        Ok(db
            .read_segment_bytes(self.id, SEGS, self.held_seg)?
            .map_or(0, |b| b.len()))
    }
}

fn outcome(r: Result<usize>) -> String {
    match r {
        Ok(n) => format!("Ok({n})"),
        Err(Error::Evicted { .. }) => "Evicted".into(),
        Err(Error::Corrupt { detail, .. }) => format!("Corrupt({detail})"),
        Err(e) => format!("Err({e})"),
    }
}

/// What each read under a reader opened before the overwrite returns:
/// a refresh, a second refresh, a synced read with its synced view built before the
/// overwrite, a synced read whose synced view is first built after it, a
/// reopen, and a blob read inside `read_snapshot` (which does not refresh
/// first, so the read itself meets the overwrite).
fn outcomes(kind: Kind) -> [String; 6] {
    let c = case(kind);
    let db = c.reader();
    c.overwrite();
    let refresh = outcome(db.refresh().and_then(|()| c.rows(&db)));
    // The handle keeps its view: the next refresh fails the same way.
    let again = outcome(db.refresh().and_then(|()| c.rows(&db)));
    // An open of the path reads what was written over it.
    let fresh = Archive::open(&c.path).unwrap();
    assert!(c.rows(&fresh).unwrap() < c.held_rows || matches!(kind, Kind::Other));

    let c = case(kind);
    let db = c.reader();
    c.overwrite();
    let synced = outcome(c.synced_rows(&db));

    let c = case(kind);
    let db = Archive::open(&c.path).unwrap();
    assert_eq!(c.rows(&db).unwrap(), c.held_rows);
    c.overwrite();
    let synced_first = outcome(c.synced_rows(&db));

    let c = case(kind);
    let db = c.reader();
    c.overwrite();
    let reopen = outcome(db.reopen().and_then(|()| c.rows(&db)));

    let c = case(kind);
    let db = c.reader();
    let blob = outcome(db.read_snapshot(|d| {
        c.overwrite();
        c.blob(d)
    }));
    [refresh, again, synced, synced_first, reopen, blob]
}

const EVICTED: [&str; 6] = ["Evicted"; 6];

/// The copy's newest head region has a lower `seq` than the view's base,
/// and the file is shorter. Before the check, the refresh and the synced
/// refresh failed with an I/O error (a header read past the end), and the
/// first synced read and the reopen returned the copy's 30 rows of 200.
#[test]
fn an_earlier_copy_from_before_a_region_change_is_evicted() {
    assert_eq!(outcomes(Kind::EarlierRegion), EVICTED);
}

/// The copy holds the view's head region header, same `seq` and nonce,
/// with a shorter log. Before the check, every read but the blob read
/// returned the copy's 10 rows of 50.
#[test]
fn an_earlier_copy_within_the_same_head_region_is_evicted() {
    assert_eq!(outcomes(Kind::SameRegion), EVICTED);
}

/// Another file of the same length: its region headers hold another
/// `file_uuid`, so the view's head region reads as gone, and the open
/// that follows finds another `file_uuid` in the file's header.
#[test]
fn another_file_of_the_same_length_is_evicted() {
    assert_eq!(outcomes(Kind::Other), EVICTED);
}

/// A region file made by the test fixture, with rows 1..=`synced`, each
/// with its marker, then `unsynced` rows with no marker after the last
/// (the commit whose sync has not returned, §R2.5).
fn fixture(synced: i64, unsynced: bool) -> Vec<u8> {
    use crate::archive::v6::region::testing::RegionFixture;
    let mut f = RegionFixture::create(S);
    let source = f.add_source("source");
    let stream = f.define_stream(source, STREAM);
    for ts in 1..=synced {
        f.wal_row(source, stream, ts, b"row");
    }
    if unsynced {
        f.wal_row_unsynced(source, stream, synced + 1, b"row");
    }
    f.bytes().to_vec()
}

/// The slack the check allows: a plain view whose last record is a commit
/// with no marker after it may hold a failed commit whose pages are
/// dropped. A copy lacking only that commit is read as those dropped
/// pages would be: the refresh takes the copy. A copy lacking the commit
/// before it too is `Evicted`, and so is any copy lacking a commit the
/// synced view returned.
#[test]
fn a_copy_lacking_only_an_unsynced_last_commit_is_read_as_its_dropped_pages() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("held.dendro");
    let id = 1;
    let rows = |db: &Archive| db.live_wal(id, STREAM).map(|r| r.len());
    let synced = |db: &Archive| db.read_synced(|d| d.live_wal(id, STREAM).map(|r| r.len()));
    let held = fixture(10, true);
    for (copy, plain_want, synced_want) in [
        (fixture(10, false), "Ok(10)", "Ok(10)"),
        (fixture(9, false), "Evicted", "Evicted"),
    ] {
        std::fs::write(&path, &held).unwrap();
        let db = Archive::open(&path).unwrap();
        assert_eq!(rows(&db).unwrap(), 11);
        assert_eq!(synced(&db).unwrap(), 10);
        std::fs::write(&path, &copy).unwrap();
        assert_eq!(outcome(synced(&db)), synced_want);
        assert_eq!(outcome(db.refresh().and_then(|()| rows(&db))), plain_want);
    }
}

/// What a live writer's dropped pages leave is not taken for an earlier
/// copy. A failed sync can drop the marker after a synced commit, and
/// the commit after it. A synced open then leaves out the synced commit
/// too (§R2.5: nothing numbered one more follows it), so the check
/// compares the held view with the open before that cut.
#[test]
fn dropped_pages_after_a_synced_commit_are_not_an_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("held.dendro");
    let id = 1;
    let rows = |db: &Archive| db.live_wal(id, STREAM).map(|r| r.len());
    let synced = |db: &Archive| db.read_synced(|d| d.live_wal(id, STREAM).map(|r| r.len()));
    // Row 10 synced, its marker dropped: row 10 is left with no marker.
    let dropped = fixture(9, true);
    // A synced view that ends at row 10's marker.
    std::fs::write(&path, fixture(10, false)).unwrap();
    let db = Archive::open(&path).unwrap();
    assert_eq!(synced(&db).unwrap(), 10);
    std::fs::write(&path, &dropped).unwrap();
    assert_eq!(outcome(synced(&db)), "Ok(9)");
    assert_eq!(outcome(db.refresh().and_then(|()| rows(&db))), "Ok(10)");
    // A plain view that ends at row 11, whose sync failed; its pages and
    // row 10's marker are dropped. The first synced open is compared with
    // the plain view.
    std::fs::write(&path, fixture(10, true)).unwrap();
    let db = Archive::open(&path).unwrap();
    assert_eq!(rows(&db).unwrap(), 11);
    std::fs::write(&path, &dropped).unwrap();
    assert_eq!(outcome(synced(&db)), "Ok(9)");
    assert_eq!(outcome(db.refresh().and_then(|()| rows(&db))), "Ok(10)");
}
