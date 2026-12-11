//! Bytes per tick of a recording's rows under four encodings, decoded from
//! its parquet segments over one hour (after skipping the first): a
//! msgpack-like estimate (each value as a msgpack integer, one head byte per
//! cell), zigzag varints, varints zstd-compressed per tick, and varints of
//! the difference from the stream's previous row, zstd-compressed per tick;
//! and both varint forms compressed row by row instead of per tick.
//!
//! Usage: rows <recording> [hours=1]
use arrow::array::*;
use arrow::datatypes::DataType;
use dendro::archive::Archive;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use std::collections::BTreeMap;

fn mp_uint(v: u64) -> usize { if v < 128 {1} else if v < 256 {2} else if v < 65536 {3} else if v < (1<<32) {5} else {9} }
fn mp_int(v: i64) -> usize { if v >= 0 { mp_uint(v as u64) } else if v >= -32 {1} else if v >= -128 {2} else if v >= -32768 {3} else if v >= i32::MIN as i64 {5} else {9} }
fn varint(v: u64) -> usize { let mut n=1; let mut x=v>>7; while x>0 {n+=1; x>>=7;} n }
fn zz(d: i64) -> u64 { ((d << 1) ^ (d >> 63)) as u64 }
fn put_varint(out: &mut Vec<u8>, mut v: u64) { while v >= 0x80 { out.push((v as u8) | 0x80); v >>= 7; } out.push(v as u8); }

fn main() {
    let p = std::env::args().nth(1).unwrap();
    let hours: f64 = std::env::args().nth(2).map(|s| s.parse().unwrap()).unwrap_or(1.0);
    let db = Archive::open(std::path::Path::new(&p)).unwrap();
    let id = 1;
    let streams = db.all_streams(id).unwrap();
    let mut t0 = i64::MAX;
    for st in &streams { for s in db.read_segment_meta(id, st).unwrap() { t0 = t0.min(s.1.first_ts); } }
    let t_from = t0 + 3600 * 1_000_000_000; // skip the first hour
    let t_to = t_from + (hours * 3600.0) as i64 * 1_000_000_000;
    // per tick (second) totals: msgpack estimate, delta-varint, and the delta bytes for zstd per tick
    let mut mp: BTreeMap<i64, usize> = BTreeMap::new();
    let mut dv: BTreeMap<i64, usize> = BTreeMap::new();
    let mut dbytes: BTreeMap<i64, Vec<u8>> = BTreeMap::new();
    let mut rbytes: BTreeMap<i64, Vec<u8>> = BTreeMap::new();
    let mut per_row_z: BTreeMap<i64, usize> = BTreeMap::new();
    let mut per_row_dz: BTreeMap<i64, usize> = BTreeMap::new();
    let mut seg_bytes = 0usize;
    for st in &streams {
        let mut prev: Vec<Vec<i128>> = Vec::new();
        for s in db.read_segments(id, st).unwrap() {
            if s.meta.last_ts < t_from || s.meta.first_ts >= t_to { continue; }
            seg_bytes += s.bytes.len();
            let r = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(s.bytes)).unwrap().build().unwrap();
            for b in r {
                let b = b.unwrap();
                let schema = b.schema();
                let tsi = schema.index_of("timestamp").ok();
                for row in 0..b.num_rows() {
                    let ts = match tsi { Some(i) => {
                        let c = b.column(i);
                        if let Some(a) = c.as_any().downcast_ref::<UInt64Array>() { a.value(row) as i64 } else { c.as_any().downcast_ref::<Int64Array>().unwrap().value(row) } }
                        None => s.meta.first_ts };
                    if ts < t_from || ts >= t_to { continue; }
                    let sec = ts / 1_000_000_000;
                    let mut m = 1usize; let mut d = 1usize; let mut out = Vec::new(); let mut raw = Vec::new();
                    let mut cur: Vec<Vec<i128>> = Vec::new();
                    for (ci, f) in schema.fields().iter().enumerate() {
                        let c = b.column(ci);
                        let vals: Vec<i128> = if c.is_null(row) { vec![] } else { match f.data_type() {
                            DataType::UInt64 => vec![c.as_any().downcast_ref::<UInt64Array>().unwrap().value(row) as i128],
                            DataType::Int64 => vec![c.as_any().downcast_ref::<Int64Array>().unwrap().value(row) as i128],
                            DataType::Utf8 => { let s = c.as_any().downcast_ref::<StringArray>().unwrap().value(row); m += s.len()+1; d += s.len()+1; out.extend_from_slice(s.as_bytes()); vec![] }
                            DataType::List(_) => { let l = c.as_any().downcast_ref::<ListArray>().unwrap().value(row); let a = l.as_any().downcast_ref::<UInt64Array>().unwrap(); m += 3; (0..a.len()).map(|i| a.value(i) as i128).collect() }
                            _ => vec![] } };
                        // msgpack: each value as an int, plus one byte per cell for its array head
                        m += 1 + vals.iter().map(|&v| if v < 0 { mp_int(v as i64) } else { mp_uint(v as u64) }).sum::<usize>();
                        for a in &vals { put_varint(&mut raw, zz(*a as i64)); }
                        let p = prev.get(ci).cloned().unwrap_or_default();
                        d += 1;
                        if p.len() == vals.len() {
                            for (a, b) in vals.iter().zip(p.iter()) { let z = zz((a - b) as i64); d += varint(z); put_varint(&mut out, z); }
                        } else {
                            for a in &vals { let z = zz(*a as i64); d += varint(z); put_varint(&mut out, z); }
                        }
                        cur.push(vals);
                    }
                    prev = cur;
                    *mp.entry(sec).or_default() += m;
                    *dv.entry(sec).or_default() += d;
                    dbytes.entry(sec).or_default().extend_from_slice(&out);
                    rbytes.entry(sec).or_default().extend_from_slice(&raw);
                    *per_row_z.entry(sec).or_default() += zstd::encode_all(raw.as_slice(), 3).unwrap().len().min(raw.len() + 1);
                    *per_row_dz.entry(sec).or_default() += zstd::encode_all(out.as_slice(), 3).unwrap().len().min(out.len() + 1);
                }
            }
        }
    }
    let n = mp.len() as f64;
    let mpt: usize = mp.values().sum(); let dvt: usize = dv.values().sum();
    let zt: usize = dbytes.values().map(|v| zstd::encode_all(v.as_slice(), 3).unwrap().len()).sum();
    println!("ticks {n}; streams {}; segment bytes in span {} ({:.0} per tick)", streams.len(), seg_bytes, seg_bytes as f64 / n);
    println!("msgpack-like values per tick {:.0}", mpt as f64 / n);
    let rz: usize = rbytes.values().map(|v| zstd::encode_all(v.as_slice(), 3).unwrap().len()).sum();
    let rr: usize = rbytes.values().map(|v| v.len()).sum();
    println!("varint, no delta {:.0}; + zstd(3) per tick {:.0}", rr as f64 / n, rz as f64 / n);
    println!("varints zstd(3) per row (or raw if smaller), summed per tick {:.0}; delta-varints the same {:.0}", per_row_z.values().sum::<usize>() as f64 / n, per_row_dz.values().sum::<usize>() as f64 / n);
    println!("delta-varint per tick {:.0}", dvt as f64 / n);
    println!("delta-varint + zstd(3) per tick {:.0}", zt as f64 / n);
}
