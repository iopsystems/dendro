//! What the fuzz targets share: a read of everything an archive's catalog
//! lists, the errors an open or a read of a damaged file may return, the
//! seed files the mutation targets start from, and the mutations.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

use dendro::archive::{Archive, ArchiveMut, CallerRow, Depth, SegmentMeta, SourceMeta, WalRow};
use dendro::Error;

/// Panics unless `e` is an error a reader may return for a damaged or
/// foreign file. Anything else is reported as a finding.
pub fn check_error(e: &Error) {
    match e {
        Error::Corrupt { .. }
        | Error::Evicted { .. }
        | Error::NotAnArchive { .. }
        | Error::UnsupportedFeature { .. }
        | Error::UnsupportedSchema { .. }
        | Error::ReadV5Disabled { .. } => {}
        // A read past the end of a short file, through `Archive::open`.
        Error::Message(m) if m.starts_with("failed to read") => {}
        other => panic!("undocumented error from a damaged file: {other:?}"),
    }
}

/// `r`, with its error checked and turned into `None`.
pub fn ok<T>(r: dendro::Result<T>) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(e) => {
            check_error(&e);
            None
        }
    }
}

/// Everything a reader returned, keyed by what was read: the `Debug` of
/// each result, or `None` where the read failed with an allowed error.
pub type Dump = BTreeMap<String, Option<String>>;

fn put<T: std::fmt::Debug>(d: &mut Dump, key: String, r: dendro::Result<T>) -> Option<T> {
    let v = ok(r);
    d.insert(key, v.as_ref().map(|v| format!("{v:?}")));
    v
}

/// Read everything `db`'s catalog lists: every source, its metadata and
/// clock offsets, every stream's segments, segment indexes and live rows,
/// every caller-row stream's rows, and every document with its history.
pub fn read_all(db: &Archive) -> Dump {
    let mut d = Dump::new();
    let sources = put(&mut d, "sources".into(), db.read_sources()).unwrap_or_default();
    put(&mut d, "watermarks".into(), db.sealed_watermarks());
    for s in &sources {
        let id = s.id;
        put(&mut d, format!("{id}/metadata"), db.source_metadata(id));
        put(
            &mut d,
            format!("{id}/clock_offsets"),
            db.read_clock_offsets(id),
        );
        put(&mut d, format!("{id}/segment_sizes"), db.segment_sizes(id));
        let streams = put(&mut d, format!("{id}/streams"), db.all_streams(id)).unwrap_or_default();
        for st in &streams {
            let k = format!("{id}/s/{st}");
            put(&mut d, format!("{k}/segments"), db.read_segments(id, st));
            put(
                &mut d,
                format!("{k}/indexes"),
                db.read_segment_indexes(id, st),
            );
            put(&mut d, format!("{k}/wal"), db.read_wal(id, st));
            put(&mut d, format!("{k}/bound"), db.stream_bound(id, st));
            put(&mut d, format!("{k}/total_rows"), db.total_rows(id, st));
        }
        let callers = put(
            &mut d,
            format!("{id}/caller_streams"),
            db.caller_row_streams(id),
        )
        .unwrap_or_default();
        for st in &callers {
            put(
                &mut d,
                format!("{id}/c/{st}"),
                db.read_caller_rows(id, st, i64::MIN, i64::MAX),
            );
        }
    }
    let kinds = put(&mut d, "doc_kinds".into(), db.document_kinds()).unwrap_or_default();
    for kind in &kinds {
        let docs = put(&mut d, format!("doc/{kind}"), db.documents(kind)).unwrap_or_default();
        for doc in &docs {
            put(
                &mut d,
                format!("doc/{kind}/{}/history", doc.name),
                db.document_history(kind, &doc.name),
            );
        }
    }
    d
}

/// Both depths of `verify`, with their errors checked. A report with
/// problems is a valid answer for a damaged file.
pub fn verify_all(db: &Archive) {
    ok(db.verify(Depth::Quick));
    ok(db.verify(Depth::Full));
}

/// Open `bytes` in memory, read everything and verify. The dump, when the
/// open succeeded.
pub fn exercise_bytes(bytes: &[u8]) -> Option<Dump> {
    let db = ok(Archive::open_bytes(bytes.to_vec()))?;
    let d = read_all(&db);
    verify_all(&db);
    Some(d)
}

/// One temporary directory per process, for the targets that open a path.
pub fn scratch() -> &'static std::path::Path {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    DIR.get_or_init(|| tempfile::tempdir().expect("tempdir"))
        .path()
}

/// The tag of a compact region image (see [`region_pieces`]).
pub const REGION_TAG: &[u8; 4] = b"RGNS";
/// The region size of a compact region image: the smallest the format
/// allows (FORMAT-v6-regions §R2.1).
pub const REGION_BYTES: u64 = 4 << 20;
/// The bytes of a region's header, and of the file's, a compact image
/// carries.
const HEADER_PIECE: usize = 256;

/// A region file is at least 4 MiB and 4 KiB long, too long for a fuzzer
/// to mutate, so the byte targets also take it in a compact form: the
/// tag, a byte `n` (giving `n % 4 + 1` regions of [`REGION_BYTES`]), the
/// file's first 256 bytes (the magic and the header), then the rest split
/// into that many equal parts. Part `p` holds region `p`'s first 256 bytes
/// (its header) and then its bytes from 4,096 on (its log). Every other
/// byte is zero. Returns the file's length and the pieces at their file
/// offsets, or `None` for input without the tag, which is the file itself.
pub fn region_pieces(data: &[u8]) -> Option<(u64, Vec<(u64, &[u8])>)> {
    let rest = data.strip_prefix(&REGION_TAG[..])?;
    let (&n, rest) = rest.split_first()?;
    let n = usize::from(n % 4) + 1;
    let file = &rest[..rest.len().min(HEADER_PIECE)];
    let rest = &rest[file.len()..];
    let len = 4096 + n as u64 * REGION_BYTES;
    let mut pieces = vec![(0, file)];
    let part = rest.len() / n;
    for p in 0..n {
        let bytes = &rest[p * part..(p + 1) * part];
        let start = 4096 + p as u64 * REGION_BYTES;
        let (header, log) = bytes.split_at(bytes.len().min(HEADER_PIECE));
        let log = &log[..log.len().min(REGION_BYTES as usize - 4096)];
        pieces.push((start, header));
        pieces.push((start + 4096, log));
    }
    Some((len, pieces))
}

/// The file `data` stands for: a compact region image expanded
/// ([`region_pieces`]), or `data` itself.
pub fn image(data: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let Some((len, pieces)) = region_pieces(data) else {
        return std::borrow::Cow::Borrowed(data);
    };
    let mut out = vec![0u8; len as usize];
    for (at, b) in pieces {
        out[at as usize..at as usize + b.len()].copy_from_slice(b);
    }
    std::borrow::Cow::Owned(out)
}

/// Write the file `data` stands for at `path`, sparse where it is zeros.
pub fn write_image(path: &std::path::Path, data: &[u8]) {
    use std::io::{Seek, SeekFrom, Write};
    let _ = std::fs::remove_file(path);
    let Some((len, pieces)) = region_pieces(data) else {
        std::fs::write(path, data).expect("write input");
        return;
    };
    let mut f = std::fs::File::create(path).expect("create input");
    f.set_len(len).expect("size input");
    for (at, b) in pieces {
        f.seek(SeekFrom::Start(at)).expect("seek");
        f.write_all(b).expect("write input");
    }
}

/// Write `bytes` to a fresh path in [`scratch`] and open it with
/// `Archive::open`. The dump, when the open succeeded.
pub fn exercise_path(bytes: &[u8]) -> Option<Dump> {
    let path = scratch().join("in.dendro");
    write_image(&path, bytes);
    let db = ok(Archive::open(&path))?;
    let d = read_all(&db);
    verify_all(&db);
    Some(d)
}

/// A seed: a valid v6 file and what its writer's own view read back.
pub struct Seed {
    pub bytes: Vec<u8>,
    pub expected: Dump,
    /// For a session with no eviction, prune or segment: the `Debug` of the
    /// live rows and caller rows it inserted, keyed as in [`Dump`], which a
    /// reader must return exactly.
    pub model: BTreeMap<String, String>,
}

/// The rows a session inserted.
#[derive(Default)]
struct Model {
    wal: BTreeMap<(i64, String), Vec<WalRow>>,
    caller: BTreeMap<(i64, String), Vec<CallerRow>>,
}

/// A small deterministic generator, so that a seed number always builds the
/// same session.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// How many distinct seeds there are.
pub const SEEDS: u8 = 64;

fn meta(n: u64) -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("host".to_string(), format!("h{n}"))]),
        metadata: BTreeMap::from([("k".to_string(), format!("v{n}"))]),
        clock_anchor_wall_ns: n as i64 * 1_000,
    }
}

/// Build seed `n`: a writer session of sources, ticks of live rows, sealed
/// segments with and without indexes, caller rows, documents, evictions,
/// prunes and rebases, chosen by `n`. The low bit of `n` chooses whether
/// the session closes (its file ends in `Index`, `Closed`) or stops without
/// closing. Cached: each seed is built once per process, and, with
/// `DENDRO_FUZZ_SEED_CACHE` set to a directory, once per directory, so that
/// the short-lived processes of libFuzzer's `-fork` mode do not each build
/// them again.
pub fn seed(n: u8) -> &'static Seed {
    static CACHE: OnceLock<Mutex<BTreeMap<u8, &'static Seed>>> = OnceLock::new();
    let n = n % SEEDS;
    let cache = CACHE.get_or_init(Default::default);
    if let Some(s) = cache.lock().unwrap().get(&n) {
        return s;
    }
    let s: &'static Seed = Box::leak(Box::new(cached_seed(n)));
    cache.lock().unwrap().insert(n, s);
    s
}

fn cached_seed(n: u8) -> Seed {
    let Some(dir) = std::env::var_os("DENDRO_FUZZ_SEED_CACHE") else {
        return build_seed(n);
    };
    let path = std::path::Path::new(&dir).join(format!("seed-{n:02}"));
    if let Ok(b) = std::fs::read(&path) {
        if let Some(s) = decode_seed(&b) {
            return s;
        }
    }
    let s = build_seed(n);
    // Written aside and renamed, so a concurrent reader sees all or none.
    let tmp = path.with_extension(format!("{}", std::process::id()));
    std::fs::write(&tmp, encode_seed(&s)).expect("write seed cache");
    std::fs::rename(&tmp, &path).expect("rename seed cache");
    s
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u64).to_le_bytes());
    out.extend_from_slice(b);
}

fn get_bytes<'a>(b: &mut &'a [u8]) -> Option<&'a [u8]> {
    let n = u64::from_le_bytes(b.get(..8)?.try_into().ok()?) as usize;
    let v = b.get(8..8 + n)?;
    *b = &b[8 + n..];
    Some(v)
}

fn encode_seed(s: &Seed) -> Vec<u8> {
    let mut out = Vec::new();
    put_bytes(&mut out, &s.bytes);
    for map in [
        &s.expected,
        &s.model
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect(),
    ] {
        out.extend_from_slice(&(map.len() as u64).to_le_bytes());
        for (k, v) in map {
            put_bytes(&mut out, k.as_bytes());
            out.push(u8::from(v.is_some()));
            put_bytes(&mut out, v.as_deref().unwrap_or("").as_bytes());
        }
    }
    out
}

fn decode_seed(mut b: &[u8]) -> Option<Seed> {
    let bytes = get_bytes(&mut b)?.to_vec();
    let mut maps = Vec::new();
    for _ in 0..2 {
        let n = u64::from_le_bytes(b.get(..8)?.try_into().ok()?);
        b = &b[8..];
        let mut map = Dump::new();
        for _ in 0..n {
            let k = String::from_utf8(get_bytes(&mut b)?.to_vec()).ok()?;
            let has = *b.first()? == 1;
            b = &b[1..];
            let v = String::from_utf8(get_bytes(&mut b)?.to_vec()).ok()?;
            map.insert(k, has.then_some(v));
        }
        maps.push(map);
    }
    let model = maps
        .pop()?
        .into_iter()
        .map(|(k, v)| (k, v.unwrap_or_default()))
        .collect();
    let expected = maps.pop()?;
    Some(Seed {
        bytes,
        expected,
        model,
    })
}

fn build_seed(n: u8) -> Seed {
    let close = n & 1 == 1;
    let mut rng = Rng(u64::from(n) + 1);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("seed.dendro");
    let mut db = ArchiveMut::create(&path).expect("create");
    let mut model = Model::default();
    let mut modelled = true;
    let sources: Vec<i64> = (0..1 + rng.below(2))
        .map(|i| db.insert_source(&meta(i)).expect("source"))
        .collect();
    let streams = ["cpu", "mem", "net"];
    let mut ts = 1_000i64;
    let mut seq: BTreeMap<(i64, &str), u64> = BTreeMap::new();
    let steps = 3 + rng.below(12);
    for _ in 0..steps {
        let id = sources[rng.below(sources.len() as u64) as usize];
        let stream = streams[rng.below(streams.len() as u64) as usize];
        match rng.below(10) {
            // A tick: live rows on one or more streams.
            0..=3 => {
                let mut rows = Vec::new();
                for s in &streams[..1 + rng.below(3) as usize] {
                    let len = rng.below(64) as usize;
                    rows.push(WalRow {
                        stream: s.to_string(),
                        ts,
                        wall_offset: rng.below(5) as i64,
                        row: vec![rng.below(256) as u8; len],
                    });
                }
                ts += 1 + rng.below(100) as i64;
                db.insert_wal_rows(id, &rows).expect("wal");
                for r in rows {
                    model.wal.entry((id, r.stream.clone())).or_default().push(r);
                }
            }
            // A sealed segment past every live row, with or without an
            // index.
            4 => {
                let first = ts;
                let last = ts + rng.below(50) as i64;
                ts = last + 1;
                let s = seq.entry((id, stream)).or_insert(0);
                let len = 1 + rng.below(300) as usize;
                let body = vec![rng.below(256) as u8; len];
                let index = (rng.below(2) == 0).then(|| vec![0xa5u8; 1 + rng.below(40) as usize]);
                // A segment over a range with live rows below it retires
                // them; it is refused when it would retire only some.
                if db
                    .insert_segment_with_index(
                        id,
                        stream,
                        *s,
                        &SegmentMeta {
                            rows: 1 + rng.below(10),
                            first_ts: first,
                            last_ts: last,
                        },
                        &body,
                        index.as_deref(),
                    )
                    .is_ok()
                {
                    *s += 1;
                    modelled = false;
                }
            }
            5 => {
                let rows: Vec<CallerRow> = (0..1 + rng.below(4))
                    .map(|i| CallerRow {
                        ts: ts + i as i64,
                        blob: vec![7; rng.below(32) as usize],
                    })
                    .collect();
                ts += rows.len() as i64;
                db.insert_caller_rows(id, "events", &rows)
                    .expect("caller rows");
                model
                    .caller
                    .entry((id, "events".to_string()))
                    .or_default()
                    .extend(rows);
            }
            6 => {
                let name = format!("d{}", rng.below(3));
                db.put_document(
                    "notes",
                    &name,
                    "v1",
                    &format!("{{\"n\":{}}}", rng.below(1000)),
                )
                .expect("document");
            }
            7 => {
                let cutoff = ts - rng.below(200) as i64;
                db.evict_before(id, cutoff).expect("evict");
                modelled = false;
            }
            8 => {
                db.prune_wal(id, stream, ts - rng.below(200) as i64)
                    .expect("prune");
                modelled = false;
            }
            _ => {
                db.rebase().expect("rebase");
            }
        }
    }
    let expected = read_all(&db);
    let bytes = if close {
        drop(db);
        std::fs::read(&path).expect("read seed")
    } else {
        let b = std::fs::read(&path).expect("read seed");
        // The file as a killed writer leaves it. The handle still closes
        // the file on disk, which is discarded with the directory.
        drop(db);
        b
    };
    let mut keyed = BTreeMap::new();
    if modelled {
        for ((id, stream), rows) in &model.wal {
            keyed.insert(format!("{id}/s/{stream}/wal"), format!("{rows:?}"));
        }
        for ((id, stream), rows) in &model.caller {
            keyed.insert(format!("{id}/c/{stream}"), format!("{rows:?}"));
        }
    }
    Seed {
        bytes,
        expected,
        model: keyed,
    }
}

/// Check that a reader of an unmutated seed returns what its writer
/// wrote.
pub fn check_seed(s: &Seed, got: &Dump) {
    assert_eq!(
        &s.expected, got,
        "a valid file did not read back as written"
    );
    for (key, rows) in &s.model {
        assert_eq!(
            got.get(key).cloned().flatten().as_ref(),
            Some(rows),
            "rows of {key}"
        );
    }
}

/// The largest size a mutation may grow a file to.
const MAX_GROWTH: usize = 1 << 20;

/// Apply the mutations `ops` describes to `file`: bit flips, truncations,
/// zeroed 4 KiB-aligned blocks (what a hole punch leaves), zeroed ranges,
/// and a range copied over another place or inserted at it.
pub fn mutate(file: &mut Vec<u8>, ops: &[u8]) {
    let (ops, _) = ops.as_chunks::<7>();
    for op in ops {
        let a = u32::from_le_bytes([op[1], op[2], op[3], 0]) as usize;
        let b = u16::from_le_bytes([op[4], op[5]]) as usize;
        let c = op[6] as usize;
        let len = file.len();
        if len == 0 {
            return;
        }
        match op[0] % 6 {
            0 => file[a % len] ^= 1 << (c % 8),
            1 => file.truncate(a % len),
            2 => {
                let block = 4096;
                let start = (a % len) / block * block;
                let end = (start + block * (1 + c % 4)).min(len);
                file[start..end].fill(0);
            }
            3 => {
                let start = a % len;
                let end = (start + b).min(len);
                file[start..end].fill(0);
            }
            4 => {
                // Overwrite: copy [src, src+n) to dst.
                let src = a % len;
                let n = (b + 1).min(len - src);
                let dst = (usize::from(op[6]) * 8 + b) % len;
                let chunk = file[src..src + n].to_vec();
                let end = (dst + n).min(len);
                file[dst..end].copy_from_slice(&chunk[..end - dst]);
            }
            _ => {
                // Insert: duplicate [src, src+n) at dst.
                let src = a % len;
                let n = (b + 1).min(len - src);
                if len + n > MAX_GROWTH {
                    continue;
                }
                let dst = (usize::from(op[6]) * 8 + b) % (len + 1);
                let chunk = file[src..src + n].to_vec();
                file.splice(dst..dst, chunk);
            }
        }
    }
}

/// Split a mutation target's input into the seed it names and the
/// mutations it applies.
///
/// With `DENDRO_FUZZ_DUMP_SEEDS` set to a directory, the first call writes
/// every seed file there, for the arbitrary-byte targets' corpus.
pub fn split(data: &[u8]) -> Option<(&'static Seed, &[u8])> {
    static DUMPED: OnceLock<()> = OnceLock::new();
    DUMPED.get_or_init(|| {
        if let Some(dir) = std::env::var_os("DENDRO_FUZZ_DUMP_SEEDS") {
            for n in 0..SEEDS {
                let p = std::path::Path::new(&dir).join(format!("seed-{n:02}.dendro"));
                std::fs::write(p, &seed(n).bytes).expect("dump seed");
            }
        }
    });
    let (&n, rest) = data.split_first()?;
    Some((seed(n), rest))
}

/// Mutate a seed's file as a mutation target's input says: its second
/// byte's low bit asks for [`reframe`] after the mutations, the rest are
/// the mutations.
pub fn mutated(seed: &Seed, rest: &[u8]) -> Vec<u8> {
    let mut file = seed.bytes.clone();
    let (flags, ops) = rest.split_first().map_or((0, rest), |(&f, o)| (f, o));
    mutate(&mut file, ops);
    if flags & 1 == 1 {
        reframe(&mut file);
    }
    // To reproduce a finding outside the fuzzer: the file the input made.
    if let Some(p) = std::env::var_os("DENDRO_FUZZ_WRITE_FILE") {
        std::fs::write(p, &file).expect("write mutated file");
    }
    file
}

const SYNC: [u8; 4] = *b"DNDR";
const END_SYNC: [u8; 4] = *b"RDND";

/// Walk the records from the header (FORMAT-v6.md §2.2) and rewrite each
/// one's `meta_crc`, in both places, and its tail, so that a mutated meta
/// passes the framing and reaches the decoders and the catalog. Stops at
/// the first offset that does not start with `sync` or whose record runs
/// past the end. Blob CRCs are left as they are.
pub fn reframe(file: &mut [u8]) {
    let mut at = 8usize;
    while at + 40 <= file.len() && file[at..at + 4] == SYNC {
        let meta_len = u32::from_le_bytes(file[at + 24..at + 28].try_into().unwrap()) as u64;
        let body_len = u64::from_le_bytes(file[at + 32..at + 40].try_into().unwrap());
        let meta_crc_at = 40 + meta_len;
        let body_start = (meta_crc_at + 4).next_multiple_of(8);
        // Checked: a mutated `body_len` can put the end past `u64::MAX`.
        let Some(record_len) = body_start
            .checked_add(body_len)
            .and_then(|e| e.checked_next_multiple_of(8))
            .and_then(|t| t.checked_add(16))
        else {
            return;
        };
        let tail_at = record_len - 16;
        if (at as u64).saturating_add(record_len) > file.len() as u64 {
            return;
        }
        let (meta_crc_at, tail_at, record_len) =
            (meta_crc_at as usize, tail_at as usize, record_len as usize);
        let crc = crc32c::crc32c(&file[at..at + meta_crc_at]);
        file[at + meta_crc_at..at + meta_crc_at + 4].copy_from_slice(&crc.to_le_bytes());
        let t = at + tail_at;
        file[t..t + 8].copy_from_slice(&(record_len as u64).to_le_bytes());
        file[t + 8..t + 12].copy_from_slice(&crc.to_le_bytes());
        file[t + 12..t + 16].copy_from_slice(&END_SYNC);
        at += record_len;
    }
}
