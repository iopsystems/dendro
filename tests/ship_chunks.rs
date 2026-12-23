// Spawns a writer and kills it, so it needs the writer and the test-support
// constructors the fixture binary uses.
#![cfg(all(feature = "write", feature = "test-support", unix))]

//! A probe of shipping a linear v6 recording to an object store while it
//! records: an uploader copies each synced byte range of the local file to
//! an immutable object named by its offset, and the concatenation of the
//! objects is a v6 file that `open` and `verify` accept. A directory stands
//! in for the bucket; nothing here touches a network.
//!
//! The design and what this probe does not show are in
//! `docs/journal/2026-12-15-shipping-a-recording-in-chunks.md`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dendro::archive::{Archive, ArchiveMut, Depth, SegmentMeta, SourceMeta, WalRow};
use dendro::segment::{EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::Writer;

// FORMAT-v6.md §2.2.
const SYNC: u32 = 0x5244_4e44;
const END_SYNC: u32 = 0x444e_4452;
const HEAD: usize = 40;
const TAIL: usize = 16;
const MAGIC: usize = 8;
/// A sync marker: a `Commit` with no operations (§2.4, "Synced records").
const KIND_COMMIT: u8 = 2;
const MARKER_LEN: u64 = 64;
const KIND_INDEX: u8 = 3;

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn align8(n: usize) -> usize {
    (n + 7) & !7
}

/// One record that frames whole at the start of `b`.
struct Framed {
    len: usize,
    kind: u8,
    number: u64,
    meta_crc: u32,
}

/// Frame the record at the start of `b` (FORMAT-v6.md §2.2): `sync`,
/// `end_sync`, `record_len` from the head's lengths, both copies of
/// `meta_crc`, and the CRC itself over head and meta. Blob CRCs are not
/// checked: that needs the meta's blob table, which only dendro decodes. The
/// journal entry says why an uploader in production must check them.
fn frame(b: &[u8]) -> Option<Framed> {
    if b.len() < HEAD || u32_at(b, 0) != SYNC {
        return None;
    }
    let kind = b[4];
    let number = u64_at(b, 8);
    let meta_len = u32_at(b, 24) as usize;
    let body_len = usize::try_from(u64_at(b, 32)).ok()?;
    let body_at = align8(HEAD.checked_add(meta_len)?.checked_add(4)?);
    let len = align8(body_at.checked_add(body_len)?).checked_add(TAIL)?;
    if b.len() < len {
        return None;
    }
    let meta_crc = u32_at(b, HEAD + meta_len);
    let tail = &b[len - TAIL..len];
    let whole = u64_at(tail, 0) == len as u64
        && u32_at(tail, 8) == meta_crc
        && u32_at(tail, 12) == END_SYNC
        && crc32c::crc32c(&b[..HEAD + meta_len]) == meta_crc;
    whole.then_some(Framed {
        len,
        kind,
        number,
        meta_crc,
    })
}

/// What one pass of the uploader did.
#[derive(Debug, PartialEq)]
enum Shipped {
    /// Put one object holding `[from, to)`.
    Chunk { from: u64, to: u64 },
    /// Nothing new is synced.
    Nothing,
    /// The file holds bytes past `at` and no record frames there: a punch
    /// got to records the uploader had not shipped. Shipping them as read
    /// would put zeros where the newest index the copy holds expects a
    /// record (FORMAT-v6.md §11.1), so the uploader stops.
    Stalled { at: u64 },
}

/// A directory standing in for a bucket. Keys are relative paths; a put
/// writes under a temporary name and renames, as a PUT is all or nothing.
struct Bucket {
    root: PathBuf,
}

impl Bucket {
    fn put(&self, key: &str, bytes: &[u8]) {
        let path = self.root.join(key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let tmp = path.with_extension("partial");
        fs::write(&tmp, bytes).unwrap();
        fs::rename(&tmp, &path).unwrap();
    }

    /// Every key under `prefix`, in byte order, as a LIST returns them.
    fn list(&self, prefix: &str) -> Vec<String> {
        let dir = self.root.join(prefix);
        let Ok(entries) = fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut keys: Vec<String> = entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| !n.ends_with(".partial"))
            .map(|n| format!("{prefix}/{n}"))
            .collect();
        keys.sort();
        keys
    }

    fn get(&self, key: &str) -> Vec<u8> {
        fs::read(self.root.join(key)).unwrap()
    }

    fn delete(&self, key: &str) {
        fs::remove_file(self.root.join(key)).unwrap();
    }
}

fn hex(id: [u8; 16]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

/// The chunk prefix of one physical file:
/// `<lineage>/files/<generation>-<file>`. `lineage_uuid` survives a rebase
/// and `file_uuid` does not (§2.3), so a rebase starts a new prefix in the
/// same lineage, and the zero-padded `generation` sorts the newest last.
fn chunk_prefix(lineage: [u8; 16], generation: u64, file: [u8; 16]) -> String {
    format!("{}/files/{generation:020}-{}", hex(lineage), hex(file))
}

/// A chunk's key: the file offsets of its first byte and of the byte after
/// its last, zero-padded so that byte order is offset order, and so that a
/// reader knows each chunk's range from a LIST alone.
fn chunk_key(prefix: &str, from: u64, to: u64) -> String {
    format!("{prefix}/{from:020}-{to:020}")
}

/// The header's `generation` (FORMAT-v6.md §2.3), which no public call
/// returns: after the magic and the 40-byte head, the meta holds
/// `format_version`, a reserved `u16`, `file_uuid`, `opt<fileid>
/// rebased_from`, `lineage_uuid`, then `generation`.
fn generation(path: &Path) -> u64 {
    let b = fs::read(path).unwrap();
    let meta = MAGIC + HEAD;
    let opt = meta + 4 + 16;
    let lineage = opt + if b[opt] == 0 { 1 } else { 17 };
    u64_at(&b, lineage + 16)
}

/// The uploader for one physical file.
struct Uploader {
    file: fs::File,
    prefix: String,
    /// Bytes `[0, shipped)` are in the bucket.
    shipped: u64,
    /// The number of the last record shipped.
    last_number: Option<u64>,
    /// An `Index` record is in the bucket. Until one is, a copy holds a
    /// header and no index, which open refuses (§4.2 step 4).
    index_shipped: bool,
    /// Called after the records are framed and before the last one is
    /// re-checked: lets a test change the file in that window, as a writer
    /// whose sync failed would.
    before_recheck: Option<Box<dyn FnMut()>>,
}

impl Uploader {
    fn new(path: &Path) -> Uploader {
        Uploader::from_reader(&Archive::open(path).unwrap(), path)
    }

    /// The uploader for the file `reader` opened at `path`.
    fn from_reader(reader: &Archive, path: &Path) -> Uploader {
        let prefix = chunk_prefix(reader.lineage_uuid(), generation(path), reader.file_uuid());
        Uploader {
            file: fs::File::open(path).unwrap(),
            prefix,
            shipped: 0,
            last_number: None,
            index_shipped: false,
            before_recheck: None,
        }
    }

    /// Ship every record from `shipped` that is synced: one followed by a
    /// nonzero `sync` word, read after the record was framed (§2.4,
    /// "Synced records"), or a trailing sync marker, which follows its
    /// commit's sync, changes no state, and is written again with the same
    /// bytes if its write fails.
    fn ship(&mut self, bucket: &Bucket) -> Shipped {
        // A stall seen once may be a read that raced the writer; it stands
        // only when a second read shows it too.
        match self.ship_once(bucket) {
            Shipped::Stalled { .. } => self.ship_once(bucket),
            other => other,
        }
    }

    fn ship_once(&mut self, bucket: &Bucket) -> Shipped {
        let len = self.file.metadata().unwrap().len();
        if len <= self.shipped {
            return Shipped::Nothing;
        }
        let mut buf = vec![0u8; (len - self.shipped) as usize];
        self.file.read_exact_at(&mut buf, self.shipped).unwrap();

        // The first chunk starts with the magic, which is not a record.
        let mut at = if self.shipped == 0 { MAGIC } else { 0 };
        // Records that frame whole, as (end in `buf`, kind, len, meta_crc).
        let mut whole: Vec<(usize, u8, usize, u32)> = Vec::new();
        let mut number = self.last_number;
        while let Some(r) = frame(&buf[at..]) {
            // Numbers are consecutive within a log with nothing punched; the
            // uploader ships nothing that a punch has reached, so a gap is
            // the end of what it can ship.
            if number.is_some_and(|n| r.number != n + 1) {
                break;
            }
            number = Some(r.number);
            at += r.len;
            whole.push((at, r.kind, r.len, r.meta_crc));
        }
        let Some(&(last_end, last_kind, last_len, last_crc)) = whole.last() else {
            // Nothing frames at `shipped`. A record in progress is followed
            // only by the zeros the writer keeps ahead of its log (§10.1):
            // the writer writes nothing after a record until its sync
            // returns. So nonzero bytes past where the record at `shipped`
            // would end mean it was punched (or damaged) after newer
            // records were written.
            let rest = &buf[at..];
            let past = if rest.len() >= HEAD && u32_at(rest, 0) == SYNC {
                let meta_len = u32_at(rest, 24) as usize;
                let body_len = u64_at(rest, 32) as usize;
                align8(align8(HEAD + meta_len + 4).saturating_add(body_len)).saturating_add(TAIL)
            } else {
                0
            };
            let newer = rest.get(past..).is_some_and(|r| r.iter().any(|&b| b != 0));
            return if newer {
                Shipped::Stalled { at: self.shipped }
            } else {
                Shipped::Nothing
            };
        };
        // §2.4's test for the last whole record, made after framing it: the
        // word after it is in the file and nonzero, and then the record at
        // its offset is still the one framed, by `record_len` and
        // `meta_crc`. Without the second half, a long commit whose sync
        // failed, truncated and replaced by a shorter commit at the same
        // offset, would pass once later bytes reached the long one's end,
        // and the uploader would ship the failed commit's stale bytes.
        if let Some(hook) = self.before_recheck.as_mut() {
            hook();
        }
        let mut after = [0u8; 4];
        let after_at = self.shipped + last_end as u64;
        let after_ok = after_at + 4 <= self.file.metadata().unwrap().len()
            && self.file.read_exact_at(&mut after, after_at).is_ok()
            && u32::from_le_bytes(after) != 0;
        let last_at = self.shipped + (last_end - last_len) as u64;
        let mut again = vec![0u8; last_len];
        let still = self.file.read_exact_at(&mut again, last_at).is_ok()
            && frame(&again).is_some_and(|r| r.len == last_len && r.meta_crc == last_crc);
        let is_marker = last_kind == KIND_COMMIT && last_len as u64 == MARKER_LEN;
        let (end, records) = if still && (after_ok || is_marker) {
            (last_end, whole.len())
        } else if whole.len() >= 2 {
            (whole[whole.len() - 2].0, whole.len() - 1)
        } else {
            return Shipped::Nothing;
        };
        if !self.index_shipped && !whole[..records].iter().any(|r| r.1 == KIND_INDEX) {
            return Shipped::Nothing;
        }
        self.index_shipped = true;
        // The number of the last record shipped.
        let shipped_number = self.last_number.map_or(0, |n| n + 1) + records as u64 - 1;
        let from = self.shipped;
        let to = from + end as u64;
        bucket.put(&chunk_key(&self.prefix, from, to), &buf[..end]);
        self.shipped = to;
        self.last_number = Some(shipped_number);
        Shipped::Chunk { from, to }
    }
}

/// The chunks under `prefix`, concatenated, after checking that each
/// starts where the one before it ended.
fn concatenate(bucket: &Bucket, prefix: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for key in bucket.list(prefix) {
        let name = key.rsplit('/').next().unwrap();
        let (from, to) = name.split_once('-').unwrap();
        let (from, to): (u64, u64) = (from.parse().unwrap(), to.parse().unwrap());
        assert_eq!(from, out.len() as u64, "chunk {key} is not contiguous");
        out.extend(bucket.get(&key));
        assert_eq!(to, out.len() as u64, "chunk {key} is not its named length");
    }
    out
}

/// What a reader of a downloaded copy finds: the copy opens from a file and
/// from memory, verifies sound at both depths, and counts `n` rows in each
/// stream: its sealed row count plus its live rows, whose timestamps run on
/// from the sealed count to `n`. It does not read the sealed segments'
/// contents. Returns `n` per stream.
fn check_copy(bytes: &[u8], scratch: &Path) -> BTreeMap<String, i64> {
    let path = scratch.join("copy.dendro");
    fs::write(&path, bytes).unwrap();
    let copy = Archive::open(&path).unwrap();
    for depth in [Depth::Quick, Depth::Full] {
        let report = copy.verify(depth).unwrap();
        assert!(report.is_sound(), "{depth:?}: {:?}", report.problems);
    }
    let image = Archive::open_bytes(bytes.to_vec()).unwrap();
    assert!(image.verify(Depth::Full).unwrap().is_sound());

    let mut rows = BTreeMap::new();
    for source in copy.read_sources().unwrap() {
        for stream in copy.all_streams(source.id).unwrap() {
            let sealed = copy.total_rows(source.id, &stream).unwrap() as i64;
            let live = copy.live_wal(source.id, &stream).unwrap();
            let n = sealed + live.len() as i64;
            let ts: Vec<i64> = live.iter().map(|r| r.ts).collect();
            assert_eq!(
                ts,
                ((sealed + 1)..=n).collect::<Vec<_>>(),
                "stream {stream}: live rows follow the sealed ones"
            );
            assert_eq!(
                image.live_wal_span(source.id, &stream).unwrap().rows as i64,
                live.len() as i64
            );
            rows.insert(stream, n);
        }
    }
    fs::remove_file(&path).unwrap();
    rows
}

struct Tags;

impl SegmentEncoder for Tags {
    fn encode(&self, _ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        if rows.is_empty() {
            return Ok(None);
        }
        let ts: Vec<String> = rows.iter().map(|r| r.ts.to_string()).collect();
        Ok(Some(Segment {
            bytes: ts.join(",").into_bytes(),
            rows: rows.len() as u64,
            first_ts: rows[0].ts,
            last_ts: rows[rows.len() - 1].ts,
            index: None,
        }))
    }
}

fn seed() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("source".to_string(), "shipped".to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 1_000,
    }
}

const STREAMS: [&str; 3] = ["a", "b", "c"];

/// A recording written the way rezolus writes one: a tick of rows for every
/// stream, a seal of each stream every 40 ticks, staggered. Every few
/// ticks the writer syncs and the uploader ships; the copy at every chunk
/// boundary opens, verifies, and holds every acknowledged row. At close the
/// finished file goes up as one object and the chunks are deleted.
#[test]
fn every_chunk_boundary_of_a_live_recording_opens_and_verifies() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let bucket = Bucket {
        root: dir.path().join("bucket"),
    };
    let path = dir.path().join("rec.dendro");
    let (archive, mut w) = Writer::single(&path, Box::new(Tags), seed()).unwrap();
    let mut up = Uploader::new(&path);
    // A created file is generation 0 (§2.3); the header parse found it.
    assert!(
        up.prefix.contains(&format!("/files/{:020}-", 0)),
        "{}",
        up.prefix
    );

    let ticks = 400i64;
    let mut chunks = 0;
    for ts in 1..=ticks {
        let rows = STREAMS
            .iter()
            .map(|s| WalRow {
                stream: s.to_string(),
                ts,
                wall_offset: 0,
                row: vec![ts as u8; 96],
            })
            .collect();
        w.wal(rows).unwrap();
        for (i, s) in STREAMS.iter().enumerate() {
            if (ts + 13 * i as i64) % 40 == 0 {
                w.seal(vec![s.to_string()]).unwrap();
            }
        }
        if ts % 7 == 0 || ts == ticks {
            // Acknowledged: every row through `ts` is synced.
            w.sync().unwrap();
            match up.ship(&bucket) {
                Shipped::Chunk { .. } => chunks += 1,
                other => panic!("tick {ts}: {other:?}"),
            }
            let rows = check_copy(&concatenate(&bucket, &up.prefix), scratch.path());
            for s in STREAMS {
                assert_eq!(rows.get(s), Some(&ts), "tick {ts}, stream {s}");
            }
        }
    }
    assert!(chunks >= 50, "{chunks} chunks");

    // Close: the writer may rebase at close, which gives a new file under a
    // new `file_uuid` (§10.6), so the finished file is read from the path,
    // not from the uploader's descriptor.
    archive.finalize_single(w, (ticks, 0)).unwrap();
    let finished = fs::read(&path).unwrap();
    let lineage = Archive::open(&path).unwrap().lineage_uuid();
    bucket.put(&format!("{}/recording.dendro", hex(lineage)), &finished);
    for key in bucket.list(&up.prefix) {
        bucket.delete(&key);
    }
    let rows = check_copy(
        &bucket.get(&format!("{}/recording.dendro", hex(lineage))),
        scratch.path(),
    );
    for s in STREAMS {
        assert_eq!(rows.get(s), Some(&ticks));
    }
}

/// A writer in its own process appends while the uploader ships, and is
/// SIGKILLed. Every chunk boundary shipped during the run, and the copy
/// after the kill, open and verify; the copy after the kill holds every row
/// the writer acknowledged.
#[test]
fn every_chunk_boundary_opens_across_a_kill() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let bucket = Bucket {
        root: dir.path().join("bucket"),
    };
    let path = dir.path().join("killed.dendro");
    let rows = 3_000i64;
    // The fixture seals once, after the last row. That seal kills every
    // tick record. Once 4 MiB of them is punchable the writer writes an
    // index and punches them (§4.3, §10.3), shipped or not, as
    // `a_seal_can_punch_ticks_the_uploader_has_not_shipped` shows; 3,000
    // one-byte rows stay under that.
    let mut child = Command::new(env!("CARGO_BIN_EXE_append-until-killed"))
        .arg(&path)
        .arg(rows.to_string())
        .arg(rows.to_string())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn the fixture writer");
    let ready = Arc::new(AtomicBool::new(false));
    let out = BufReader::new(child.stdout.take().expect("stdout"));
    let reader = {
        let ready = ready.clone();
        std::thread::spawn(move || {
            let mut out = out;
            let mut line = String::new();
            out.read_line(&mut line).expect("read readiness");
            assert_eq!(line.trim(), "ready", "the fixture writer did not commit");
            ready.store(true, Ordering::SeqCst);
        })
    };

    // A fixture that fails or hangs fails the test instead of hanging it.
    let deadline = Instant::now() + Duration::from_secs(120);
    let alive = |child: &mut Child, what: &str| {
        if let Some(status) = child.try_wait().expect("poll the fixture") {
            panic!("the fixture writer exited ({status}) {what}");
        }
        assert!(Instant::now() < deadline, "timed out {what}");
    };

    // The file exists once the writer's create has renamed it into place
    // (§9); the uploader starts then, as it would beside a new recording.
    // An open while the writer appends can be `Evicted` (§4.2,
    // "Restarts"), so the uploader starts from the first open that succeeds
    // rather than opening again.
    let mut up = loop {
        match Archive::open(&path) {
            Ok(reader) => break Uploader::from_reader(&reader, &path),
            Err(_) => {
                alive(&mut child, "before its file opened");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    };
    let mut seen = 0i64;
    let mut during = 0;
    while !ready.load(Ordering::SeqCst) {
        if reader.is_finished() {
            // The reader thread ended without setting `ready`: join it to
            // report its panic.
            if ready.load(Ordering::SeqCst) {
                break;
            }
            reader.join().expect("the fixture's readiness line");
            unreachable!("the reader ends only after `ready` or a panic");
        }
        alive(&mut child, "before it reported ready");
        if let Shipped::Chunk { .. } = up.ship(&bucket) {
            during += 1;
            let got = check_copy(&concatenate(&bucket, &up.prefix), scratch.path());
            let n = got.get("s").copied().unwrap_or(0);
            assert!(n >= seen, "rows went from {seen} to {n}");
            seen = n;
        }
    }
    reader.join().unwrap();
    child.kill().expect("kill");
    child.wait().expect("reap");

    // After the kill the writer's last commit and its marker are in the
    // file; one more pass ships them.
    let last = loop {
        match up.ship(&bucket) {
            Shipped::Chunk { .. } => continue,
            other => break other,
        }
    };
    assert_eq!(last, Shipped::Nothing);
    let got = check_copy(&concatenate(&bucket, &up.prefix), scratch.path());
    assert_eq!(got.get("s"), Some(&rows));
    eprintln!(
        "{during} chunks while writing, {} in all, {} bytes",
        bucket.list(&up.prefix).len(),
        up.shipped
    );
}

/// Write eight 256 KiB segments to `db`, evict seven, and `reclaim`.
/// Returns the bytes punched: 0 where the filesystem refuses punches.
fn punch_dead_segments(db: &mut ArchiveMut, id: i64) -> u64 {
    for seq in 1..=8u64 {
        let ts = seq as i64;
        let meta = SegmentMeta {
            rows: 1,
            first_ts: ts,
            last_ts: ts,
        };
        db.insert_segment(id, "s", seq, &meta, &vec![seq as u8; 256 << 10])
            .unwrap();
    }
    db.evict_before(id, 8).unwrap();
    let punched = db.reclaim().unwrap();
    assert!(
        punched > 0 || db.space_stats().unwrap().punches_refused > 0,
        "nothing was punched, and no punch was refused"
    );
    punched
}

/// Whether the filesystem under `dir` lets a writer punch: the race tests
/// need it, and are skipped where a punch is refused.
fn punching_works(dir: &Path) -> bool {
    let path = dir.join("punch-probe.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&seed()).unwrap();
    let works = punch_dead_segments(&mut db, id) > 0;
    drop(db);
    fs::remove_file(&path).unwrap();
    works
}

fn skip_no_punch(dir: &Path) {
    eprintln!(
        "skipped: the filesystem under {} refused a punch, so no punch can race the uploader",
        dir.display()
    );
}

/// An uploader that falls behind a punch does not ship the zeros: it stops
/// at the first record that no longer frames. The archive is written with
/// `ArchiveMut`, whose `reclaim` punches whatever is dead.
#[test]
fn an_uploader_behind_a_punch_stalls_instead_of_shipping_zeros() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let bucket = Bucket {
        root: dir.path().join("bucket"),
    };
    let path = dir.path().join("punched.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db.insert_source(&seed()).unwrap();
    let mut up = Uploader::new(&path);
    assert!(matches!(up.ship(&bucket), Shipped::Chunk { from: 0, .. }));
    let shipped = up.shipped;

    if punch_dead_segments(&mut db, id) == 0 {
        skip_no_punch(dir.path());
        return;
    }

    assert_eq!(up.ship(&bucket), Shipped::Stalled { at: shipped });
    // What was shipped before the punch is still a valid copy.
    check_copy(&concatenate(&bucket, &up.prefix), scratch.path());
}

/// The same race with the streaming writer and no outage: a seal of the
/// only stream kills every tick record before it, including those written
/// moments before. Once 4 MiB is punchable the writer writes an index and
/// punches them (FORMAT-v6.md §4.3, §10.3), whether or not the uploader
/// has shipped them. Streams that seal at staggered times keep a tick
/// alive until the slowest seals past it, so there the race needs an
/// uploader that lags by about that age.
#[test]
fn a_seal_can_punch_ticks_the_uploader_has_not_shipped() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let bucket = Bucket {
        root: dir.path().join("bucket"),
    };
    if !punching_works(dir.path()) {
        skip_no_punch(dir.path());
        return;
    }
    let path = dir.path().join("sealed.dendro");
    let (archive, mut w) = Writer::single(&path, Box::new(Tags), seed()).unwrap();
    let mut up = Uploader::new(&path);
    w.sync().unwrap();
    assert!(matches!(up.ship(&bucket), Shipped::Chunk { .. }));
    let shipped = up.shipped;
    for ts in 1..=6_000i64 {
        w.wal(vec![WalRow {
            stream: "s".to_string(),
            ts,
            wall_offset: 0,
            row: vec![ts as u8; 1024],
        }])
        .unwrap();
    }
    w.seal(vec!["s".to_string()]).unwrap();
    w.sync().unwrap();
    // The records in the partial block at the start of the punched run
    // still frame and ship; the uploader stops at the first that does not.
    let outcome = loop {
        match up.ship(&bucket) {
            Shipped::Chunk { .. } => continue,
            other => break other,
        }
    };
    let Shipped::Stalled { at } = outcome else {
        panic!("after the seal: {outcome:?}");
    };
    assert!(at >= shipped && at < fs::metadata(&path).unwrap().len());
    // What was shipped is a valid copy, short of the punched ticks.
    let got = check_copy(&concatenate(&bucket, &up.prefix), scratch.path());
    assert!(got.get("s").copied().unwrap_or(0) < 6_000, "{got:?}");
    archive.finalize_single(w, (6_000, 0)).unwrap();
}

/// §2.4's re-check of the last record: the uploader frames a long commit
/// whose sync then fails; the writer truncates it, writes a shorter record
/// at the same offset, and later bytes reach the long commit's old end. The
/// word after the long commit is now nonzero, but the record at its offset
/// is no longer the one framed, so the uploader holds it back instead of
/// shipping a commit the writer reported as failed. The file is staged by
/// hand from a real recording's records; the writer's sync never fails here.
#[test]
fn a_replaced_last_record_is_not_shipped() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Bucket {
        root: dir.path().join("bucket"),
    };
    let path = dir.path().join("rec.dendro");
    let (archive, mut w) = Writer::single(&path, Box::new(Tags), seed()).unwrap();
    let mut up = Uploader::new(&path);
    w.sync().unwrap();
    assert!(matches!(up.ship(&bucket), Shipped::Chunk { .. }));
    let shipped = up.shipped as usize;
    // A long commit, then its sync marker.
    w.wal(vec![WalRow {
        stream: "s".to_string(),
        ts: 1,
        wall_offset: 0,
        row: vec![7; 64 << 10],
    }])
    .unwrap();
    w.sync().unwrap();
    let file = fs::read(&path).unwrap();
    let long = frame(&file[shipped..]).expect("the long commit frames");
    let marker_at = shipped + long.len;
    let marker = frame(&file[marker_at..]).expect("its marker frames");
    assert_eq!(marker.len as u64, MARKER_LEN);
    archive.finalize_single(w, (1, 0)).unwrap();

    // As framed: the long commit is the last record, its sync not yet
    // returned. After its sync fails: a shorter record at its offset, and
    // nonzero bytes past the long commit's end.
    let mut framed = file[..marker_at].to_vec();
    framed.resize(marker_at + 4096, 0);
    let mut replaced = file[..shipped].to_vec();
    replaced.extend_from_slice(&file[marker_at..marker_at + marker.len]);
    replaced.resize(marker_at + 4096, 0xff);

    let staged = dir.path().join("staged.dendro");
    fs::write(&staged, &framed).unwrap();
    up.file = fs::File::open(&staged).unwrap();
    let swap = staged.clone();
    up.before_recheck = Some(Box::new(move || fs::write(&swap, &replaced).unwrap()));
    let before = bucket.list(&up.prefix);
    assert_eq!(up.ship(&bucket), Shipped::Nothing);
    assert_eq!(up.shipped as usize, shipped);
    assert_eq!(bucket.list(&up.prefix), before, "nothing was put");
}
