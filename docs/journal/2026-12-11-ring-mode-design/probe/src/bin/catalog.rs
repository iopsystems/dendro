//! A recording's source metadata size (and each key's), and per stream its segments, rows and bytes.
//!
//! Usage: catalog <recording>
use dendro::archive::Archive;
fn main() {
    let p = std::env::args().nth(1).unwrap();
    let db = Archive::open(std::path::Path::new(&p)).unwrap();
    for s in db.read_sources().unwrap() {
        let id = s.id;
        let md = db.source_metadata(id).unwrap();
        let mdb: usize = md.iter().map(|(k,v)| k.len()+v.len()).sum();
        let streams = db.all_streams(id).unwrap();
        println!("source {id} metadata {} keys {mdb} bytes, {} streams", md.len(), streams.len());
        for (k, v) in &md { println!("  metadata {k}: {} bytes", k.len() + v.len()); }
        let mut tot_rows=0u64; let mut tot_bytes=0u64; let mut tot_segs=0u64;
        let mut lines=vec![];
        for st in &streams {
            let segs = db.read_segment_meta(id, st).unwrap();
            let rows: u64 = segs.iter().map(|m| m.1.rows).sum();
            let bytes = db.stream_bytes(id, st).unwrap();
            tot_rows+=rows; tot_bytes+=bytes; tot_segs+=segs.len() as u64;
            let span = segs.first().map(|m| m.1.first_ts).zip(segs.last().map(|m| m.1.last_ts));
            lines.push(format!("  {st:<40} segs {:>5} rows {:>7} bytes {:>10} span {:?}", segs.len(), rows, bytes, span));
        }
        for l in lines.iter().take(400) { println!("{l}"); }
        println!("total segs {tot_segs} rows {tot_rows} bytes {tot_bytes}");
    }
}
