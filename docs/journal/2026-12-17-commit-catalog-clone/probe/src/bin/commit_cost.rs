//! Count the heap allocations and bytes one v6 commit makes, against the
//! size of the source's metadata and the live rows the catalog holds.
//!
//! One source with `streams` streams and about `metadata_bytes` of metadata
//! (keys of 16 bytes, values of 112) on a file archive. `live` tick commits
//! of one 64-byte row per stream are written first and never sealed, so
//! the catalog holds `streams * live` live rows. Then `measured` more tick
//! commits are each counted alone, and `measured` transactions that stage
//! the same rows and return `Err` (nothing is written: the transaction's
//! own cost).
//!
//! Prints one line: the inputs, then for the committed ticks and the
//! abandoned transactions the median allocations and allocated bytes per
//! call.
//!
//! Usage: commit_cost <dir> <metadata_bytes> <streams> <live> [measured=50]
use dendro::archive::{ArchiveMut, SourceMeta, WalRow};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

struct Counting;

static ALLOCS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        BYTES.fetch_add(l.size() as u64, Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        BYTES.fetch_add(n as u64, Relaxed);
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static A: Counting = Counting;

fn counted(f: impl FnOnce()) -> (u64, u64) {
    let (a, b) = (ALLOCS.load(Relaxed), BYTES.load(Relaxed));
    f();
    (ALLOCS.load(Relaxed) - a, BYTES.load(Relaxed) - b)
}

fn median(mut v: Vec<u64>) -> u64 {
    v.sort_unstable();
    v[v.len() / 2]
}

fn arg<T: std::str::FromStr>(n: usize) -> Option<T> {
    std::env::args().nth(n).map(|s| s.parse().ok().expect("argument"))
}

fn main() {
    let dir: String = arg(1).expect("dir");
    let metadata_bytes: usize = arg(2).expect("metadata_bytes");
    let streams: usize = arg(3).expect("streams");
    let live: i64 = arg(4).expect("live");
    let measured: i64 = arg(5).unwrap_or(50);

    let mut metadata = BTreeMap::new();
    for i in 0..metadata_bytes / 128 {
        metadata.insert(format!("key-{i:011}"), "v".repeat(112));
    }
    let path = std::path::Path::new(&dir).join(format!("cost-{metadata_bytes}-{streams}-{live}.dendro"));
    let _ = std::fs::remove_file(&path);
    let mut db = ArchiveMut::create(&path).unwrap();
    let sid = db
        .insert_source(&SourceMeta {
            labels: BTreeMap::from([("host".into(), "h".into())]),
            metadata,
            clock_anchor_wall_ns: 0,
        })
        .unwrap();
    let tick = |t: i64| -> Vec<WalRow> {
        (0..streams)
            .map(|s| WalRow {
                stream: format!("stream/{s:03}"),
                ts: t,
                wall_offset: 0,
                row: vec![(t % 251) as u8; 64],
            })
            .collect()
    };
    for t in 1..=live {
        db.insert_wal_rows(sid, &tick(t)).unwrap();
    }
    let (mut ca, mut cb, mut ta, mut tb) = (vec![], vec![], vec![], vec![]);
    for k in 0..measured {
        let t = live + 1 + k;
        let rows = tick(t);
        let (a, b) = counted(|| db.insert_wal_rows(sid, &rows).unwrap());
        ca.push(a);
        cb.push(b);
        let rows = tick(t + measured + 1);
        let (a, b) = counted(|| {
            let r: dendro::Result<()> = db.transaction(|tx| {
                tx.insert_wal_rows(sid, &rows)?;
                Err(dendro::Error::Message("abandoned".into()))
            });
            assert!(r.is_err());
        });
        ta.push(a);
        tb.push(b);
    }
    println!(
        "metadata_bytes {metadata_bytes} streams {streams} live_rows {} commit_allocs {} commit_bytes {} tx_only_allocs {} tx_only_bytes {}",
        streams as i64 * (live + measured),
        median(ca),
        median(cb),
        median(ta),
        median(tb),
    );
    drop(db);
    let _ = std::fs::remove_file(&path);
}
