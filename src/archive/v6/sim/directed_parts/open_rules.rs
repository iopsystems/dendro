//! Rules of a writer open (FORMAT-v6-regions §R6.4, §R8.3) that no other
//! test held: the `high_seq` it takes from the newest `Index`, and its
//! frees after a failed full sync.

use super::*;
use crate::archive::v6::region::{RegionHeader, Vector};
use crate::archive::v6::sys::Durability;

/// The headers and tombstones that check in the file at `s.path`.
fn headers(s: &Sim) -> Vec<RegionHeader> {
    let f = crate::archive::v6::sys::open(&s.path, crate::archive::v6::sys::OpenHow::Read).unwrap();
    let o = crate::archive::v6::log::open(&f, "t").unwrap();
    let r = o.regions.as_ref().unwrap();
    let v = Vector::read(&f, 4 << 20, &r.base.file_uuid)
        .unwrap()
        .unwrap();
    v.headers().copied().collect()
}

/// §R8.3: a writer open issues no `seq` at or below the `high_seq` of the
/// newest `Index`'s `Regions` section. An `Index` frees the closed cold
/// region nothing keeps ([`with_an_unkept_cold_region`]), and the
/// tombstone's write fails: it spent the highest `seq` the writer had
/// issued, the `Index` records that `seq` in `high_seq`, and no header or
/// tombstone on the disk holds it. Each counted call of the `Index` around
/// the tombstone's write fails in turn; the case is the one where the
/// `Index` returns and the old header still checks. The next writer open frees the region again,
/// since nothing names it, after its own region change: every header and
/// tombstone it writes must take a `seq` above that `high_seq`.
#[test]
fn a_writer_open_issues_no_seq_at_or_below_the_newest_index_high_seq() {
    let mut reached = 0;
    // The calls around the tombstone's write: the 18th at this code.
    for k in 12..24 {
        let (_cap, mut s, unkept) = with_an_unkept_cold_region();
        s.fail_in(k);
        let r = s.index();
        s.faults.set(None);
        if r.is_err() {
            continue;
        }
        let high = s.lw(|w| w.newest_regions_section_for_test()).high_seq;
        let on_disk = headers(&s);
        let old_checks = on_disk
            .iter()
            .any(|h| h.position == unkept && h.role == Role::Cold);
        if !old_checks || on_disk.iter().any(|h| h.seq >= high) {
            continue;
        }
        reached += 1;
        s.kill();
        s.reopen();
        let now = headers(&s);
        let t = now.iter().find(|h| h.position == unkept).unwrap();
        assert_eq!(t.role, Role::Tombstone, "call {k}: the open freed it");
        // The open's region change (the end was unclean), with its parts'
        // cold region, and its free.
        let written: Vec<&RegionHeader> = now
            .iter()
            .filter(|h| !on_disk.iter().any(|o| o.same(h)))
            .collect();
        assert!(written.len() >= 2, "call {k}: {written:?}");
        assert!(
            written.iter().all(|h| h.seq > high),
            "call {k}: high_seq {high}, the open wrote {written:?}"
        );
        let mut seqs: Vec<u64> = now.iter().map(|h| h.seq).collect();
        seqs.sort_unstable();
        seqs.dedup();
        assert_eq!(seqs.len(), now.len(), "call {k}: {now:?}");
        s.live_checks();
        drop(s.w.take());
        assert_eq!(problems(&s.path), vec![], "call {k}");
    }
    assert_eq!(reached, 1);
}

/// A file closed cleanly with a left head region that nothing names, which
/// only a writer open frees (this writer keeps left head regions for the
/// open, `set_free_heads_for_test(false)`, as writers before §R7.2's frees
/// while running did): every segment is dropped, and two region changes
/// follow, so that no `Index` in the base's log names the first head
/// region.
fn with_a_dead_head_region() -> (Sim, (u32, u64)) {
    let mut s = Sim::new();
    s.lw(|w| w.set_free_heads_for_test(false));
    let first = s.lw(|w| w.head_region());
    let all: Vec<u64> = (0..200).collect();
    s.drop_segments(&all);
    for q in [1000, 1001] {
        s.lw(|w| w.force_region_change());
        s.segment(q).unwrap();
    }
    assert!(s
        .lw(|w| w.regions_in_use_for_test())
        .iter()
        .any(|u| (u.0, u.1) == first));
    drop(s.w.take());
    s.faults = Faults::none();
    (s, first)
}

/// The regions in use (position, `seq`) by a header on the disk.
fn in_use_on_disk(s: &Sim) -> Vec<(u32, u64)> {
    headers(s)
        .into_iter()
        .filter(|h| h.role != Role::Tombstone)
        .map(|h| (h.position, h.seq))
        .collect()
}

/// A writer open of [`with_a_dead_head_region`] whose full sync before its
/// frees fails: each sync of the open fails in turn, and the case is the
/// one where the failed sync is the open's last, a full one, and the open
/// returns. The writer, and the dead head region.
fn an_open_whose_full_sync_before_its_frees_fails() -> (Sim, (u32, u64)) {
    for n in 1..6 {
        let (mut s, dead) = with_a_dead_head_region();
        s.fs.fail_nth_sync(Who::Writer, n);
        let o = ArchiveMut::open_with_layout_faults(&s.path, LAYOUT, s.faults.clone());
        let syncs = s.faults.syncs();
        let Ok(w) = o else { continue };
        if syncs.len() as u64 == n && syncs.last() == Some(&Durability::Full) {
            s.w = Some(w);
            return (s, dead);
        }
    }
    panic!("no open failed its full sync before its frees");
}

/// §R6.4, §R7.3: a writer open frees nothing when its full sync before
/// the frees fails, since the commits that removed the regions' items may
/// not be durable. The region stays in use and its header stays on the
/// disk, with no tombstone over it.
///
/// No power loss shows what such a free would cost here. The simulator
/// makes a commit's sync as durable as a full one, and the commits that
/// made the region dead were synced before this open began (the earlier
/// handle's close ran a full sync); on a real disk the open's earlier
/// syncs (`F_BARRIERFSYNC` on macOS) also order them before any later
/// tombstone. So the test checks the rule itself, the writer's state and
/// the header on the disk after the failed sync, rather than a crash.
#[test]
fn a_writer_open_frees_nothing_after_its_full_sync_fails() {
    let (s, dead) = an_open_whose_full_sync_before_its_frees_fails();
    assert!(s
        .lw(|w| w.regions_in_use_for_test())
        .iter()
        .any(|u| (u.0, u.1) == dead));
    assert!(in_use_on_disk(&s).contains(&dead), "no tombstone");
    s.live_checks();
    assert_eq!(problems(&s.path), vec![]);
}

/// §R6.4: the frees a writer open defers after a failed full sync are
/// kept, and the next completed region change makes them, so the region
/// does not stay in use until the next writer open.
#[test]
fn a_writer_opens_deferred_frees_are_made_at_the_next_change() {
    let (mut s, dead) = an_open_whose_full_sync_before_its_frees_fails();
    s.lw(|w| w.force_region_change());
    s.segment(2000).unwrap();
    assert_eq!(s.lw(|w| w.pending_for_test()), "none");
    // By position and `seq`: a cleaning after the change may reuse the
    // freed position.
    assert!(!s
        .lw(|w| w.regions_in_use_for_test())
        .iter()
        .any(|u| (u.0, u.1) == dead));
    assert!(!in_use_on_disk(&s).contains(&dead), "a tombstone");
    s.live_checks();
    let want = s.catalog();
    s.power_loss(false);
    reads_as(&s.path, &want);
}
