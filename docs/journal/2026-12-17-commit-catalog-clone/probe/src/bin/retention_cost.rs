//! Count the heap allocations and bytes one tick commit makes at a steady
//! state of retention, for the linear layout and the region layout.
//!
//! One source with `streams` streams on a file archive. Each tick (one
//! second) commits one 64-byte row per stream. At the end of each minute
//! every stream seals the minute's rows into one segment of
//! `segment_bytes` (one commit), and `evict_before` drops the segments
//! older than `retention` seconds (one commit). The run warms up for
//! `retention + 120` seconds, so the catalog holds `retention / 60`
//! segments per stream and up to 60 live rows per stream, then counts
//! `measured` tick commits alone, and `measured` transactions that stage a
//! tick and return `Err` (nothing is written: the transaction's own cost,
//! which includes its copy of the catalog).
//!
//! Prints one line: the inputs, then the median allocations and allocated
//! bytes per call for the committed ticks, the abandoned transactions, and
//! their difference (what the writer's commit adds to a transaction).
//!
//! Usage: retention_cost <dir> <linear|regions> <retention_s> [streams=112]
//! [segment_bytes=1024] [measured=30]
use dendro::archive::{ArchiveMut, Layout, SegmentMeta, SourceMeta, WalRow};
use std::alloc::{GlobalAlloc, Layout as AllocLayout, System};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

struct Counting;

static ALLOCS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: AllocLayout) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        BYTES.fetch_add(l.size() as u64, Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: AllocLayout) {
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: AllocLayout, n: usize) -> *mut u8 {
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
    let layout_name: String = arg(2).expect("layout");
    let retention: i64 = arg(3).expect("retention_s");
    let streams: usize = arg(4).unwrap_or(112);
    let segment_bytes: usize = arg(5).unwrap_or(1024);
    let measured: i64 = arg(6).unwrap_or(30);
    let layout = match layout_name.as_str() {
        "linear" => Layout::Linear,
        "regions" => Layout::regions(),
        other => panic!("layout {other}: linear or regions"),
    };
    let path = std::path::Path::new(&dir).join(format!("retention-{layout_name}-{retention}.dendro"));
    let _ = std::fs::remove_file(&path);
    let mut db = ArchiveMut::create_with_layout(&path, layout).unwrap();
    let sid = db
        .insert_source(&SourceMeta {
            labels: BTreeMap::from([("host".into(), "h".into())]),
            metadata: BTreeMap::new(),
            clock_anchor_wall_ns: 0,
        })
        .unwrap();
    let names: Vec<String> = (0..streams).map(|s| format!("stream/{s:03}")).collect();
    let tick = |t: i64| -> Vec<WalRow> {
        names
            .iter()
            .map(|s| WalRow {
                stream: s.clone(),
                ts: t,
                wall_offset: 0,
                row: vec![(t % 251) as u8; 64],
            })
            .collect()
    };
    let segment = vec![7u8; segment_bytes];
    let mut seq = 0u64;
    let mut minute = |db: &mut ArchiveMut, t: i64| {
        seq += 1;
        db.transaction(|tx| {
            for s in &names {
                let meta = SegmentMeta {
                    rows: 60,
                    first_ts: t - 59,
                    last_ts: t,
                };
                tx.insert_segment(sid, s, seq, &meta, &segment)?;
            }
            Ok(())
        })
        .unwrap();
        db.evict_before(sid, t - retention).unwrap();
    };
    let warm = retention + 120;
    for t in 1..=warm {
        db.insert_wal_rows(sid, &tick(t)).unwrap();
        if t % 60 == 0 {
            minute(&mut db, t);
        }
    }
    let (mut ca, mut cb, mut ta, mut tb) = (vec![], vec![], vec![], vec![]);
    // The measured ticks stay inside one minute, so no seal or eviction
    // lands among them.
    for k in 0..measured {
        let t = warm + 1 + 2 * k;
        let rows = tick(t);
        let (a, b) = counted(|| db.insert_wal_rows(sid, &rows).unwrap());
        ca.push(a);
        cb.push(b);
        let rows = tick(t + 1);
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
    let (ca, cb, ta, tb) = (median(ca), median(cb), median(ta), median(tb));
    println!(
        "layout {layout_name} retention_s {retention} streams {streams} segments_held {} commit_allocs {ca} commit_bytes {cb} tx_only_allocs {ta} tx_only_bytes {tb} writer_allocs {} writer_bytes {}",
        streams as i64 * (retention / 60),
        ca as i64 - ta as i64,
        cb as i64 - tb as i64,
    );
    drop(db);
    let _ = std::fs::remove_file(&path);
}
