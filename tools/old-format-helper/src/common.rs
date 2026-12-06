// Included once per dendro version, inside a module that has put that
// version's crate in scope as `dendro`. Everything here must compile against
// both APIs; a difference between them goes in `main.rs`, not here.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::Arc;

use arrow::array::{ArrayRef, BinaryArray, Int64Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use dendro::archive::{Archive, SourceMeta, WalRow};
use dendro::read::stream_segments;
use dendro::segment::{encode_batch, EncodeContext, EncodeResult, Segment, SegmentEncoder};
use dendro::writer::{SourceWriter, Writer};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

/// Metadata key recording how many streams (`s0`, `s1`, ...) a source has.
const STREAMS_KEY: &str = "helper.streams";

/// A segment is one parquet file: `ts` (Int64) and `payload` (Binary).
struct Cols;

fn schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("ts", DataType::Int64, false),
        Field::new("payload", DataType::Binary, false),
    ]))
}

impl SegmentEncoder for Cols {
    fn encode(&self, _ctx: &EncodeContext<'_>, rows: &[WalRow]) -> EncodeResult {
        if rows.is_empty() {
            return Ok(None);
        }
        let ts: ArrayRef = Arc::new(Int64Array::from_iter_values(rows.iter().map(|r| r.ts)));
        let payload: ArrayRef = Arc::new(BinaryArray::from_iter_values(
            rows.iter().map(|r| r.row.as_slice()),
        ));
        let batch = RecordBatch::try_new(schema(), vec![ts, payload])
            .map_err(|e| format!("batch: {e}"))?;
        let bytes = encode_batch(schema(), &batch)?;
        Ok(Some(Segment {
            bytes,
            rows: rows.len() as u64,
            first_ts: rows[0].ts,
            last_ts: rows[rows.len() - 1].ts,
            index: None,
        }))
    }
}

fn encoder() -> Box<dyn SegmentEncoder + Send> {
    Box::new(Cols)
}

fn stream_name(j: usize) -> String {
    format!("s{j}")
}

/// The payload of the row a tick writes: `<source>:<stream>:<ts>` in ASCII.
fn payload(source: i64, stream: &str, ts: i64) -> Vec<u8> {
    format!("{source}:{stream}:{ts}").into_bytes()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(1)
}

#[derive(Clone, Copy)]
struct Src {
    id: i64,
    streams: usize,
}

/// Every source in the archive, read before any writer opens.
fn sources(path: &Path) -> Result<Vec<Src>, String> {
    let db = Archive::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let rows = db.read_sources().map_err(|e| format!("read sources: {e}"))?;
    Ok(rows
        .into_iter()
        .map(|r| Src {
            id: r.id,
            streams: r
                .meta
                .metadata
                .get(STREAMS_KEY)
                .and_then(|s| s.parse().ok())
                .unwrap_or(1),
        })
        .collect())
}

/// (source, stream, ts, payload)
type RowTuple = (i64, String, i64, Vec<u8>);

/// Every row of every stream: (source, stream, ts, payload), sorted.
fn read_rows(path: &Path) -> Result<Vec<RowTuple>, String> {
    let db = Archive::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let enc = Cols;
    let mut out = Vec::new();
    for src in db.read_sources().map_err(|e| format!("read sources: {e}"))? {
        for stream in db
            .all_streams(src.id)
            .map_err(|e| format!("streams of {}: {e}", src.id))?
        {
            let segs = stream_segments(&db, src.id, &stream, &enc)
                .map_err(|e| format!("segments of {}/{stream}: {e}", src.id))?;
            for bytes in segs {
                let reader = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes))
                    .and_then(|b| b.build())
                    .map_err(|e| format!("parquet: {e}"))?;
                for batch in reader {
                    let batch = batch.map_err(|e| format!("parquet batch: {e}"))?;
                    let ts = batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .ok_or("ts column is not Int64")?;
                    let pl = batch
                        .column(1)
                        .as_any()
                        .downcast_ref::<BinaryArray>()
                        .ok_or("payload column is not Binary")?;
                    for i in 0..batch.num_rows() {
                        out.push((src.id, stream.clone(), ts.value(i), pl.value(i).to_vec()));
                    }
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

fn max_ts(path: &Path) -> Result<i64, String> {
    Ok(read_rows(path)?.iter().map(|r| r.2).max().unwrap_or(0))
}

/// A writer plus what a tick needs: the archive's path, the sources it
/// writes to, the next timestamp, and any `SourceWriter`s kept alive.
struct Session {
    path: std::path::PathBuf,
    w: Writer,
    srcs: Vec<Src>,
    next_ts: i64,
    live: Vec<SourceWriter>,
}

impl Session {
    /// Open the archive's writer for `srcs`. `resume` calls `resume_source`
    /// for each (clearing `complete` and recording a session) and returns the
    /// handles in `live`; the caller decides whether to keep them.
    fn open(path: &Path, srcs: Vec<Src>, resume: bool) -> Result<Self, String> {
        let mut next_ts = max_ts(path)? + 1;
        let mut w = Writer::open(path, encoder()).map_err(|e| format!("Writer::open: {e}"))?;
        let mut live = Vec::new();
        if resume {
            for s in &srcs {
                let (sw, last) = w
                    .resume_source(s.id, now_ns())
                    .map_err(|e| format!("resume_source {}: {e}", s.id))?;
                if let Some(l) = last {
                    next_ts = next_ts.max(l + 1);
                }
                live.push(sw);
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            w,
            srcs,
            next_ts,
            live,
        })
    }

    /// Append one tick (one row per stream of each source) in one commit and
    /// return the `ACK` lines once it has committed.
    ///
    /// Acknowledged means the writer's commit count advanced across the
    /// barrier and its error slot is empty. Neither version returns an error
    /// for a dropped tick: it logs a warning and the count does not advance.
    /// A fatal writer error sets the error slot. While a source is beating, a heartbeat that
    /// commits between the two barriers also advances the count, so then an
    /// `ACK` does not prove the tick committed.
    ///
    /// After a tick that did not commit, the next timestamp is read from the
    /// file again, in case another writer took this one.
    fn tick(&mut self) -> Result<Vec<String>, String> {
        let ts = self.next_ts;
        let mut batch = Vec::new();
        let mut acks = Vec::new();
        for s in &self.srcs {
            let mut rows = Vec::new();
            for j in 0..s.streams {
                let stream = stream_name(j);
                rows.push(WalRow {
                    stream: stream.clone(),
                    ts,
                    wall_offset: 0,
                    row: payload(s.id, &stream, ts),
                });
                acks.push(format!("ACK {} {} {}", s.id, stream, ts));
            }
            batch.push((s.id, rows));
        }
        let before = self.w.commits_for_test();
        self.w.wal_tick(batch).map_err(|e| e.to_string())?;
        let after = self.w.commits_for_test();
        self.w.wal_tick(Vec::new()).map_err(|e| e.to_string())?;
        if after <= before {
            let reread = match max_ts(&self.path) {
                Ok(newest) => {
                    self.next_ts = self.next_ts.max(newest + 1);
                    String::new()
                }
                Err(e) => format!("; re-reading the newest timestamp failed: {e}"),
            };
            return Err(format!(
                "tick {ts} not committed: commit count {before} -> {after}{reread}"
            ));
        }
        self.next_ts += 1;
        Ok(acks)
    }
}

fn say(out: &mut impl Write, line: &str) {
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// Parsed `--flag value` / `--switch` arguments after the positionals.
struct Opts(Vec<String>);

impl Opts {
    fn value(&self, flag: &str) -> Result<Option<i64>, String> {
        match self.0.iter().position(|a| a == flag) {
            None => Ok(None),
            Some(i) => self
                .0
                .get(i + 1)
                .and_then(|v| v.parse().ok())
                .map(Some)
                .ok_or(format!("{flag} needs an integer")),
        }
    }
    fn has(&self, flag: &str) -> bool {
        self.0.iter().any(|a| a == flag)
    }
    /// Reject anything that is not one of `flags` (or a value after one).
    fn check(&self, valued: &[&str], switches: &[&str]) -> Result<(), String> {
        let mut i = 0;
        while i < self.0.len() {
            let a = self.0[i].as_str();
            if valued.contains(&a) {
                i += 2;
            } else if switches.contains(&a) {
                i += 1;
            } else {
                return Err(format!("unknown argument {a}"));
            }
        }
        Ok(())
    }
}

pub fn run(args: &[String]) -> Result<(), String> {
    let mut out = std::io::stdout();
    let Some((cmd, rest)) = args.split_first() else {
        return Err("missing command".into());
    };
    let path_arg = |n: usize| -> Result<&Path, String> {
        rest.get(n)
            .map(|p| Path::new(p.as_str()))
            .ok_or_else(|| format!("{cmd}: missing path"))
    };
    match cmd.as_str() {
        "create" => {
            let path = path_arg(0)?;
            let o = Opts(rest[1..].to_vec());
            o.check(&["--sources", "--streams"], &[])?;
            let n = o.value("--sources")?.unwrap_or(1);
            let m = o.value("--streams")?.unwrap_or(1);
            let mut w = Writer::create(path, encoder()).map_err(|e| format!("create: {e}"))?;
            let mut handles = Vec::new();
            for i in 0..n {
                let seed = SourceMeta {
                    labels: BTreeMap::from([("source".to_string(), format!("src{i}"))]),
                    metadata: BTreeMap::from([(STREAMS_KEY.to_string(), m.to_string())]),
                    clock_anchor_wall_ns: now_ns(),
                };
                let sw = w.add_source(seed).map_err(|e| format!("add_source: {e}"))?;
                say(&mut out, &format!("SOURCE {} {m}", sw.source_id()));
                handles.push(sw);
            }
            // Dropped without finalizing: the sources stay incomplete.
            drop(handles);
            w.join().map_err(|e| format!("join: {e}"))
        }
        "write" => {
            let path = path_arg(0)?;
            let o = Opts(rest[1..].to_vec());
            o.check(&["--ticks", "--seal-every"], &["--finish"])?;
            let ticks = o.value("--ticks")?.ok_or("write needs --ticks N")?;
            let seal_every = o.value("--seal-every")?.unwrap_or(0);
            let mut s = Session::open(path, sources(path)?, true)?;
            for t in 1..=ticks {
                for line in s.tick()? {
                    say(&mut out, &line);
                }
                if seal_every > 0 && t % seal_every == 0 {
                    for (sw, src) in s.live.iter_mut().zip(&s.srcs) {
                        let streams = (0..src.streams).map(stream_name).collect();
                        sw.seal(streams).map_err(|e| format!("seal: {e}"))?;
                        sw.sync().map_err(|e| format!("sync after seal: {e}"))?;
                    }
                }
            }
            if o.has("--finish") {
                for sw in std::mem::take(&mut s.live) {
                    sw.finalize((0, 0)).map_err(|e| format!("finalize: {e}"))?;
                }
            }
            s.live.clear();
            s.w.join().map_err(|e| format!("join: {e}"))
        }
        "writer-first" => {
            // `Writer::open` before any read-only open, for a test whose
            // subject is what that open does (FORMAT-v6 §15 conversion case
            // (l)). The sources and their stream counts come from the
            // command line, since reading them would open the file first.
            let path = path_arg(0)?;
            let o = Opts(rest[1..].to_vec());
            o.check(&["--sources", "--streams", "--ticks"], &[])?;
            let n = o.value("--sources")?.unwrap_or(1);
            let m = o.value("--streams")?.unwrap_or(1) as usize;
            let ticks = o.value("--ticks")?.unwrap_or(1);
            let mut w = Writer::open(path, encoder()).map_err(|e| format!("Writer::open: {e}"))?;
            say(&mut out, "OPENED");
            let mut next_ts = 1;
            let mut live = Vec::new();
            for id in 1..=n {
                let (sw, last) = w
                    .resume_source(id, now_ns())
                    .map_err(|e| format!("resume_source {id}: {e}"))?;
                if let Some(l) = last {
                    next_ts = i64::max(next_ts, l + 1);
                }
                live.push(sw);
            }
            let srcs: Vec<Src> = (1..=n).map(|id| Src { id, streams: m }).collect();
            let mut s = Session {
                path: path.to_path_buf(),
                w,
                srcs,
                next_ts,
                live,
            };
            for _ in 0..ticks {
                for line in s.tick()? {
                    say(&mut out, &line);
                }
            }
            s.live.clear();
            s.w.join().map_err(|e| format!("join: {e}"))
        }
        "hold" | "resume" => {
            let path = path_arg(0)?;
            let o = Opts(rest[1..].to_vec());
            o.check(&["--source"], &["--beat"])?;
            let only = o.value("--source")?;
            let mut srcs = sources(path)?;
            if cmd == "resume" && only.is_none() {
                return Err("resume needs --source ID".into());
            }
            if let Some(id) = only {
                srcs.retain(|s| s.id == id);
                if srcs.is_empty() {
                    return Err(format!("no source {id}"));
                }
            }
            let beat = o.has("--beat");
            let mut s = Session::open(path, srcs, cmd == "resume" || beat)?;
            if !beat {
                // No live SourceWriter between ticks, so 0.8.3 commits no
                // heartbeat. 0.7.1 keeps beating a resumed source anyway.
                s.live.clear();
            }
            say(&mut out, "READY");
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                let line = line.map_err(|e| format!("stdin: {e}"))?;
                match line.trim() {
                    "tick" => match s.tick() {
                        Ok(acks) => acks.iter().for_each(|a| say(&mut out, a)),
                        Err(e) => say(&mut out, &format!("ERR {}", e.replace('\n', " "))),
                    },
                    "commits" => {
                        let n = s.w.commits_for_test();
                        say(&mut out, &format!("COMMITS {n}"));
                    }
                    "quit" => break,
                    "" => {}
                    other => say(&mut out, &format!("ERR unknown line {other}")),
                }
            }
            // Dropped without finalizing.
            s.live.clear();
            s.w.join().map_err(|e| format!("join: {e}"))
        }
        "vacuum-into" => {
            let (src, dest) = (path_arg(0)?, path_arg(1)?);
            let db = Archive::open(src).map_err(|e| format!("open: {e}"))?;
            db.vacuum_into(dest).map_err(|e| format!("vacuum_into: {e}"))
        }
        "read" => {
            for (src, stream, ts, p) in read_rows(path_arg(0)?)? {
                say(&mut out, &format!("ROW {src} {stream} {ts} {}", hex(&p)));
            }
            Ok(())
        }
        other => Err(format!("unknown command {other}")),
    }
}
