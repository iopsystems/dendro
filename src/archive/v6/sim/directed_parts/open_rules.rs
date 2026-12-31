//! Rules of a writer open (FORMAT-v6-regions §R6.4, §R8.3) that no other
//! test held: the `high_seq` it takes from the newest `Index`, and its
//! frees after a failed full sync.

use super::*;
use crate::archive::v6::region::{RegionHeader, Vector};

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
