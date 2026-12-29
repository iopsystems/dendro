//! The synced view's open cut at an unsynced commit ([`open_view`],
//! FORMAT-v6.md §12.1): directed tests in which the file changes during
//! the cut open, at a length read of [`Io::Scripted`]. The cut open reads
//! through [`Capped`], so it cannot see the file's length move; these
//! tests check what `open_view` returns after its reopens.

use std::fs::File;
use std::path::Path;

use super::super::v6::fault::{Fault, Faults};
use super::*;

fn seed() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 0,
    }
}

fn row(ts: i64) -> WalRow {
    WalRow {
        stream: "s".to_string(),
        ts,
        wall_offset: 0,
        row: vec![ts as u8; 64],
    }
}

/// An image whose last record is a commit whose sync has not returned
/// (row 3), after an index whose `LiveRecords` names the commit of row 1,
/// and the offset of that commit. The file ends at its log.
fn image(dir: &Path) -> (Vec<u8>, u64) {
    let path = dir.join("w.dendro");
    let faults = Faults::none();
    faults.set_no_extend(true);
    let mut db = ArchiveMut::create_with(&path, faults.clone()).unwrap();
    let id = db.insert_source(&seed()).unwrap();
    db.insert_wal_rows(id, &[row(1)]).unwrap();
    db.insert_wal_rows(id, &[row(2)]).unwrap();
    drop(db);
    let mut db = ArchiveMut::open_with(&path, faults.clone()).unwrap();
    // The commit's write lands; its sync and the truncate after it fail.
    faults.set(Some(Fault::FailFrom {
        at: faults.count() + 2,
    }));
    assert!(db.insert_wal_rows(id, &[row(3)]).is_err());
    let image = std::fs::read(&path).unwrap();
    drop(db);
    let opened = log::open(&image, "image").unwrap();
    assert_eq!(opened.last_kind, Kind::Commit as u8);
    let named = opened
        .catalog
        .sources
        .values()
        .flat_map(|s| s.streams.values())
        .flat_map(|s| s.live.values())
        .map(|r| r.record)
        .filter(|&at| at < opened.newest_index)
        .min()
        .expect("the newest index's LiveRecords names a commit");
    (image, named)
}

/// `image` with the record at `at` overwritten so that it no longer frames.
fn damaged(image: &[u8], at: u64) -> Vec<u8> {
    let mut d = image.to_vec();
    let at = at as usize;
    d[at..at + 16].fill(0xa5);
    d
}

/// `image` followed by `blocks` blocks of zeros, as a writer keeps them
/// ahead of its log (§10.1): the length moves, the log does not.
fn grown(image: &[u8], blocks: usize) -> Vec<u8> {
    let mut g = image.to_vec();
    g.resize(image.len() + blocks * 4096, 0);
    g
}

fn scripted(path: &Path) -> Io {
    Io::Scripted(sys::os(File::open(path).unwrap()), Script::default())
}

fn script(io: &Io) -> &Script {
    let Io::Scripted(_, script) = io else {
        unreachable!()
    };
    script
}

/// How many length reads `f` makes through `io`.
fn len_reads(io: &Io, f: impl FnOnce()) -> u32 {
    *script(io).0.borrow_mut() = Some(Hook {
        when: When::Len {
            at: u32::MAX,
            before: false,
        },
        run: Box::new(|| {}),
    });
    f();
    let Some(Hook {
        when: When::Len { at, .. },
        ..
    }) = script(io).0.borrow_mut().take()
    else {
        panic!("the counting hook ran");
    };
    u32::MAX - at
}

/// For the file at `path` holding `image`: the length reads `open_view`
/// makes before its cut open starts, and the length reads of that cut open
/// when the file holds `bad`.
fn counts(path: &Path, image: &[u8], bad: &[u8]) -> (u32, u32) {
    std::fs::write(path, image).unwrap();
    let io = scripted(path);
    let opened = log::open(&io, "t").unwrap();
    let record_len = u64::from_le_bytes(opened.last_tail[..8].try_into().unwrap());
    let end = opened.end - record_len;
    let whole = len_reads(&io, || {
        open_view(&io, "t", true).unwrap();
    });
    let cut_ok = len_reads(&io, || {
        log::open(&Capped { inner: &io, end }, "t").unwrap();
    });
    std::fs::write(path, bad).unwrap();
    let cut_bad = len_reads(&io, || {
        let r = log::open(&Capped { inner: &io, end }, "t");
        assert!(matches!(r, Err(Error::Corrupt { .. })), "{r:?}");
    });
    std::fs::write(path, image).unwrap();
    (whole - cut_ok, cut_bad)
}

/// A hook that makes the file at `path` hold `bytes`.
fn write_at(path: &Path, bytes: Vec<u8>, when: When) -> Hook {
    let path = path.to_path_buf();
    Hook {
        when,
        run: Box::new(move || std::fs::write(&path, bytes).unwrap()),
    }
}

/// Arm `io` so that during each of `open_view`'s attempts the cut open
/// reads the record at `at` damaged, and the file holds `images[k + 1]`,
/// undamaged, from the length read after the cut open of attempt `k`.
/// For attempt `late`, the file holds `images[late + 1]` only after that
/// length read has measured, so the read sees `images[late]`'s length.
fn damage_each_cut_open(io: &Io, path: &Path, images: &[Vec<u8>], at: u64, late: Option<usize>) {
    let script = script(io);
    let mut queue = std::collections::VecDeque::new();
    for k in 0..images.len() - 1 {
        let bad = damaged(&images[k], at);
        let (before_cut, cut_bad) = counts(path, &images[k], &bad);
        // After the cut open's first length read measures.
        queue.push_back(write_at(
            path,
            bad,
            When::Len {
                at: before_cut + 1,
                before: false,
            },
        ));
        // Before `open_view`'s length read after the cut open returned.
        queue.push_back(write_at(
            path,
            images[k + 1].clone(),
            When::Len {
                at: cut_bad,
                before: late != Some(k),
            },
        ));
    }
    std::fs::write(path, &images[0]).unwrap();
    *script.0.borrow_mut() = queue.pop_front();
    *script.1.borrow_mut() = queue;
}

fn hooks_left(io: &Io) -> usize {
    let s = script(io);
    usize::from(s.0.borrow().is_some()) + s.1.borrow().len()
}

/// FORMAT-v6.md §12.1: a writer that punches during each cut open moves
/// the file's length each time. After the last reopen `open_view` returns
/// `Evicted`, which a reader retries, and not `Corrupt`: the file is not
/// damaged.
#[test]
fn a_cut_open_that_fails_while_the_length_moves_ends_in_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let (u, at) = image(dir.path());
    let path = dir.path().join("r.dendro");
    let images: Vec<_> = (0..=CUT_REOPENS + 1).map(|k| grown(&u, k)).collect();
    std::fs::write(&path, &u).unwrap();
    let io = scripted(&path);
    damage_each_cut_open(&io, &path, &images, at, None);
    let r = open_view(&io, "t", true);
    assert_eq!(
        hooks_left(&io),
        0,
        "each attempt's cut open read the damage"
    );
    assert!(
        matches!(r, Err(Error::Evicted { .. })),
        "{:?}",
        r.map(|_| ())
    );
}

/// FORMAT-v6.md §12.1: the length moves between the length read after the
/// cut open of the attempt before the last and the last attempt's first
/// open, and not during the last attempt. The result is `Evicted`.
#[test]
fn a_length_that_moved_between_the_last_two_attempts_ends_in_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let (u, at) = image(dir.path());
    let path = dir.path().join("r.dendro");
    let mut images = vec![u.clone(); CUT_REOPENS];
    images.push(grown(&u, 1));
    images.push(grown(&u, 1));
    std::fs::write(&path, &u).unwrap();
    let io = scripted(&path);
    damage_each_cut_open(&io, &path, &images, at, Some(CUT_REOPENS - 1));
    let r = open_view(&io, "t", true);
    assert_eq!(
        hooks_left(&io),
        0,
        "each attempt's cut open read the damage"
    );
    assert!(
        matches!(r, Err(Error::Evicted { .. })),
        "{:?}",
        r.map(|_| ())
    );
}

/// FORMAT-v6.md §12.1 and §12.3: when each cut open fails and the length
/// does not move, the result after the last reopen is the cut open's
/// `Corrupt`.
#[test]
fn a_cut_open_that_fails_at_an_unchanged_length_ends_in_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let (u, at) = image(dir.path());
    let path = dir.path().join("r.dendro");
    let images = vec![u.clone(); CUT_REOPENS + 2];
    std::fs::write(&path, &u).unwrap();
    let io = scripted(&path);
    damage_each_cut_open(&io, &path, &images, at, None);
    let r = open_view(&io, "t", true);
    assert_eq!(
        hooks_left(&io),
        0,
        "each attempt's cut open read the damage"
    );
    assert!(
        matches!(r, Err(Error::Corrupt { .. })),
        "{:?}",
        r.map(|_| ())
    );
}

/// FORMAT-v6.md §12.3: a record damaged between the first open and the
/// cut open, with the length unchanged, stays damaged, and `open_view`
/// reports `Corrupt`.
#[test]
fn a_record_damaged_during_the_cut_open_is_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let (u, at) = image(dir.path());
    let path = dir.path().join("r.dendro");
    let bad = damaged(&u, at);
    let (before_cut, _) = counts(&path, &u, &bad);
    let io = scripted(&path);
    *script(&io).0.borrow_mut() = Some(write_at(
        &path,
        bad,
        When::Len {
            at: before_cut + 1,
            before: false,
        },
    ));
    let r = open_view(&io, "t", true);
    assert_eq!(hooks_left(&io), 0, "the cut open read the damage");
    assert!(
        matches!(r, Err(Error::Corrupt { .. })),
        "{:?}",
        r.map(|_| ())
    );
}
