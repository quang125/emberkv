//! Streaming replay of Twitter cache-trace CSV files (`docs/stages/stage-5.md`
//! T-5.6).
//!
//! Reads an uncompressed CSV file line by line with bounded memory (`BufReader`
//! and a reusable byte buffer), maps `get`/`gets`, `set`, and `delete` into
//! cache-class requests, skips unsupported, malformed, or oversized records
//! while reporting bad lines with their 1-based line number, and paces replay
//! against virtual timestamps scaled by `--speed`.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use emberkv_client::Client;
use emberkv_hash::{Class, KEY_MAX, KEY_MIN, VAL_MAX};
use emberkv_proto::Status;

use crate::workload::value_for;
use crate::{failed, usage, BenchError};

/// Default replay speed multiplier (`1.0` = real time).
pub const DEFAULT_SPEED: f64 = 1.0;
/// Default virtual-time limit in seconds (`86 400` = 24 hours; `0` = EOF).
pub const DEFAULT_MAX_SECONDS: u64 = 86_400;
/// Maximum requests pipelined together in one batch. Strictly below
/// `CONN_PENDING_MAX` (1 024, `docs/protocol.md` section 5).
pub const TRACE_BATCH: usize = 256;

/// Mapped cache operation from one trace line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceOp {
    Get,
    Put { value_len: usize, ttl_s: u32 },
    Delete,
}

/// One parsed record from a Twitter cache-trace CSV line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceRecord {
    pub ts_s: u64,
    pub key: Vec<u8>,
    pub op: TraceOp,
}

/// Outcome of parsing a single trace line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedLine {
    Record(TraceRecord),
    Skip,
}

/// Configuration for [`replay_trace`].
#[derive(Debug, Clone, PartialEq)]
pub struct TraceCfg {
    pub host: String,
    pub port: u16,
    pub file: PathBuf,
    /// Replay speedup factor on the timestamp column (`> 0.0`, default `1.0`).
    pub speed: f64,
    /// Virtual duration limit from the first valid record (seconds; `0` = EOF).
    pub max_seconds: u64,
}

/// Counters returned after replaying a trace.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TraceSummary {
    pub total: u64,
    pub sent: u64,
    pub skipped: u64,
    pub err_full: u64,
    /// Trace time from the first to the last replayed record, in seconds.
    pub span_s: u64,
    /// Largest wall-clock seconds the replay fell behind its schedule. The
    /// server's `--wall-scale` clock does not wait for a late replay.
    pub behind_s: f64,
}

impl TraceSummary {
    /// Percentage of processed lines that were skipped (`0.0` if `total == 0`).
    pub fn skipped_pct(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            100.0 * self.skipped as f64 / self.total as f64
        }
    }
}

enum SkipReason {
    Malformed(&'static str),
    OversizedKey(usize),
    OversizedValue(usize),
    UnsupportedOp,
}

/// Parses one CSV line of the Twitter cache-trace format:
/// `timestamp,anonymized_key,key_size,value_size,client_id,operation,ttl`.
pub fn parse_trace_line(line: &str) -> ParsedLine {
    match parse_trace_line_detail(line) {
        Ok(record) => ParsedLine::Record(record),
        Err(_) => ParsedLine::Skip,
    }
}

fn parse_trace_line_detail(line: &str) -> Result<TraceRecord, SkipReason> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.is_empty() {
        return Err(SkipReason::Malformed("empty line"));
    }

    let mut cols = line.split(',');
    let ts_str = cols
        .next()
        .ok_or(SkipReason::Malformed("missing timestamp column"))?;
    let key_str = cols
        .next()
        .ok_or(SkipReason::Malformed("missing key column"))?;
    let key_size_str = cols
        .next()
        .ok_or(SkipReason::Malformed("missing key_size column"))?;
    let val_size_str = cols
        .next()
        .ok_or(SkipReason::Malformed("missing value_size column"))?;
    let client_id = cols
        .next()
        .ok_or(SkipReason::Malformed("missing client_id column"))?;
    let op_str = cols
        .next()
        .ok_or(SkipReason::Malformed("missing operation column"))?;
    let ttl_str = cols
        .next()
        .ok_or(SkipReason::Malformed("missing ttl column"))?;
    if cols.next().is_some() {
        return Err(SkipReason::Malformed("expected 7 columns, found more"));
    }

    let ts_s: u64 = ts_str
        .parse()
        .map_err(|_| SkipReason::Malformed("invalid timestamp"))?;
    let key_bytes = key_str.as_bytes();
    if key_bytes.len() < KEY_MIN {
        return Err(SkipReason::Malformed("empty key"));
    }
    if key_bytes.len() > KEY_MAX {
        return Err(SkipReason::OversizedKey(key_bytes.len()));
    }
    let _key_size: usize = key_size_str
        .parse()
        .map_err(|_| SkipReason::Malformed("invalid key_size"))?;
    let value_len: usize = val_size_str
        .parse()
        .map_err(|_| SkipReason::Malformed("invalid value_size"))?;
    if client_id.is_empty() {
        return Err(SkipReason::Malformed("empty client_id"));
    }
    if op_str.is_empty() {
        return Err(SkipReason::Malformed("empty operation"));
    }
    let ttl_s: u32 = ttl_str
        .parse()
        .map_err(|_| SkipReason::Malformed("invalid ttl"))?;

    let op = match op_str {
        "get" | "gets" => TraceOp::Get,
        "set" => {
            if value_len > VAL_MAX {
                return Err(SkipReason::OversizedValue(value_len));
            }
            TraceOp::Put { value_len, ttl_s }
        }
        "delete" => TraceOp::Delete,
        _ => return Err(SkipReason::UnsupportedOp),
    };

    Ok(TraceRecord {
        ts_s,
        key: key_bytes.to_vec(),
        op,
    })
}

struct Pending {
    line_no: u64,
    record: TraceRecord,
}

enum SentOp {
    Get,
    Put,
    Delete,
}

fn pace(ts_s: u64, t0: u64, start: Instant, speed: f64) -> Result<(), BenchError> {
    // Use saturating_sub so timestamps that go backwards never underflow or
    // trigger a spurious long sleep / max_seconds stop.
    let wait_s = ts_s.saturating_sub(t0) as f64 / speed;
    if !wait_s.is_finite() {
        return failed("computed replay delay is not finite");
    }
    if wait_s <= 0.0 {
        return Ok(());
    }
    let target = Duration::try_from_secs_f64(wait_s)
        .map_err(|_| BenchError::Failed("computed replay delay overflows Duration".into()))?;
    let elapsed = start.elapsed();
    if target > elapsed {
        thread::sleep(target - elapsed);
    }
    Ok(())
}

fn flush_batch(
    client: &mut Client,
    batch_ts: u64,
    batch: &mut Vec<Pending>,
    t0: u64,
    start: Instant,
    speed: f64,
    summary: &mut TraceSummary,
) -> Result<(), BenchError> {
    if batch.is_empty() {
        return Ok(());
    }
    pace(batch_ts, t0, start, speed)?;

    let mut sent_ops = Vec::with_capacity(batch.len());
    let mut pipe = client.pipeline();
    for item in batch.iter() {
        match item.record.op {
            TraceOp::Get => {
                pipe.get(Class::Cache, &item.record.key);
                sent_ops.push(SentOp::Get);
            }
            TraceOp::Put { value_len, ttl_s } => {
                // Synthetic deterministic value (law R11).
                let value = value_for(item.line_no, value_len);
                pipe.put(Class::Cache, &item.record.key, &value, ttl_s);
                sent_ops.push(SentOp::Put);
            }
            TraceOp::Delete => {
                pipe.delete(Class::Cache, &item.record.key);
                sent_ops.push(SentOp::Delete);
            }
        }
    }
    let replies = pipe
        .finish()
        .map_err(|e| BenchError::Failed(format!("trace batch at timestamp {batch_ts}: {e}")))?;

    for ((item, op), reply) in batch.iter().zip(sent_ops).zip(&replies) {
        match (op, reply.status) {
            (SentOp::Get, Status::Ok | Status::NotFound) => {}
            (SentOp::Put, Status::Ok) => {}
            (SentOp::Put, Status::ErrFull) => {
                summary.err_full += 1;
            }
            (SentOp::Delete, Status::Ok) => {}
            (kind, status) => {
                let op_name = match kind {
                    SentOp::Get => "GET",
                    SentOp::Put => "PUT",
                    SentOp::Delete => "DELETE",
                };
                return failed(format!(
                    "trace line {}: {op_name} answered {status:?}",
                    item.line_no
                ));
            }
        }
        summary.sent += 1;
    }

    let due = batch_ts.saturating_sub(t0) as f64 / speed;
    let lag = (start.elapsed().as_secs_f64() - due).max(0.0);
    if lag > summary.behind_s {
        summary.behind_s = lag;
    }

    batch.clear();
    Ok(())
}

fn report_bad_line(diag: &mut dyn Write, line_no: u64, reason: &SkipReason) {
    match reason {
        SkipReason::Malformed(msg) => {
            let _ = writeln!(diag, "emberkv-bench: trace line {line_no}: skipped ({msg})");
        }
        SkipReason::OversizedKey(len) => {
            let _ = writeln!(
                diag,
                "emberkv-bench: trace line {line_no}: skipped (key length {len} exceeds KEY_MAX {KEY_MAX})"
            );
        }
        SkipReason::OversizedValue(len) => {
            let _ = writeln!(
                diag,
                "emberkv-bench: trace line {line_no}: skipped (value_size {len} exceeds VAL_MAX {VAL_MAX})"
            );
        }
        SkipReason::UnsupportedOp => {}
    }
}

/// Streams a CSV trace file and replays supported operations against the cache
/// class of `cfg.host:cfg.port`. Bad lines are reported to stderr with their
/// 1-based line number.
pub fn replay_trace(cfg: &TraceCfg) -> Result<TraceSummary, BenchError> {
    let mut stderr = io::stderr().lock();
    replay_trace_with_diag(cfg, &mut stderr)
}

pub(crate) fn replay_trace_with_diag(
    cfg: &TraceCfg,
    diag: &mut dyn Write,
) -> Result<TraceSummary, BenchError> {
    if !(cfg.speed.is_finite() && cfg.speed > 0.0) {
        return usage("--speed must be a finite positive number");
    }
    if cfg.port == 0 {
        return usage("--port must not be 0");
    }
    let file = File::open(&cfg.file)
        .map_err(|e| BenchError::Failed(format!("cannot open {}: {e}", cfg.file.display())))?;
    let mut client = Client::connect(&cfg.host, cfg.port).map_err(|e| {
        BenchError::Failed(format!("cannot connect to {}:{}: {e}", cfg.host, cfg.port))
    })?;

    let mut reader = BufReader::new(file);
    let mut raw_line = Vec::new();
    let mut line_no = 0u64;
    let mut summary = TraceSummary::default();
    let mut batch: Vec<Pending> = Vec::with_capacity(TRACE_BATCH);
    let mut batch_ts: Option<u64> = None;
    let mut t0: Option<u64> = None;
    let mut start: Option<Instant> = None;

    loop {
        raw_line.clear();
        let n = reader.read_until(b'\n', &mut raw_line).map_err(|e| {
            BenchError::Failed(format!(
                "reading {} at line {}: {e}",
                cfg.file.display(),
                line_no + 1
            ))
        })?;
        if n == 0 {
            break;
        }
        line_no += 1;

        let trimmed = raw_line.strip_suffix(b"\n").unwrap_or(&raw_line);
        let Ok(line) = std::str::from_utf8(trimmed) else {
            summary.total += 1;
            summary.skipped += 1;
            report_bad_line(diag, line_no, &SkipReason::Malformed("invalid UTF-8"));
            continue;
        };

        let record = match parse_trace_line_detail(line) {
            Ok(r) => r,
            Err(reason) => {
                summary.total += 1;
                summary.skipped += 1;
                report_bad_line(diag, line_no, &reason);
                continue;
            }
        };

        let (origin, started_at) = match (t0, start) {
            (Some(o), Some(s)) => (o, s),
            _ => {
                let s = Instant::now();
                t0 = Some(record.ts_s);
                start = Some(s);
                (record.ts_s, s)
            }
        };

        if cfg.max_seconds > 0 && record.ts_s.saturating_sub(origin) >= cfg.max_seconds {
            if let Some(ts) = batch_ts {
                flush_batch(
                    &mut client,
                    ts,
                    &mut batch,
                    origin,
                    started_at,
                    cfg.speed,
                    &mut summary,
                )?;
            }
            break;
        }

        summary.total += 1;
        if batch_ts.is_some_and(|ts| ts != record.ts_s) || batch.len() >= TRACE_BATCH {
            if let Some(ts) = batch_ts {
                flush_batch(
                    &mut client,
                    ts,
                    &mut batch,
                    origin,
                    started_at,
                    cfg.speed,
                    &mut summary,
                )?;
            }
        }
        batch_ts = Some(record.ts_s);
        summary.span_s = summary.span_s.max(record.ts_s.saturating_sub(origin));
        batch.push(Pending { line_no, record });
    }

    if let (Some(ts), Some(origin), Some(started_at)) = (batch_ts, t0, start) {
        flush_batch(
            &mut client,
            ts,
            &mut batch,
            origin,
            started_at,
            cfg.speed,
            &mut summary,
        )?;
    }

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use emberkv_proto::{
        encode_response, parse_request, Hello, Opcode, Parsed, RequestFrame, ResponseFrame,
        PROTO_VER,
    };
    use std::fs;
    use std::io::Read;
    use std::net::TcpListener;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    struct TempFile(PathBuf);

    impl TempFile {
        fn new(name: &str, contents: &[u8]) -> Self {
            let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target");
            fs::create_dir_all(&dir).expect("create target dir");
            let path = dir.join(format!("emberkv-trace-test-{}-{name}", std::process::id()));
            fs::write(&path, contents).expect("write temp trace");
            TempFile(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    #[derive(Default)]
    struct FakeTraceServer {
        requests: Mutex<Vec<RequestFrame>>,
        get_status: Mutex<Option<Status>>,
        put_status: Mutex<Option<Status>>,
        biggest_burst: AtomicU64,
        first_get_delay_ms: AtomicU64,
    }

    fn start_server(fake: &Arc<FakeTraceServer>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let fake = Arc::clone(fake);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { return };
                let fake = Arc::clone(&fake);
                thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 65536];
                    loop {
                        let mut burst = 0u64;
                        while let Parsed::Frame { frame, consumed } = parse_request(&buf) {
                            buf.drain(..consumed);
                            let req = frame.expect("valid request");
                            let mut resp = ResponseFrame {
                                status: Status::Ok,
                                req_id: req.req_id,
                                payload: Vec::new(),
                            };
                            match req.opcode {
                                Opcode::Hello => {
                                    Hello {
                                        proto_ver: PROTO_VER,
                                        shard_id: 0,
                                        nshards: 1,
                                        hash_seed: 0,
                                        key_max: KEY_MAX as u16,
                                        val_max: VAL_MAX as u32,
                                    }
                                    .encode(&mut resp.payload);
                                }
                                Opcode::Get => {
                                    let delay = fake.first_get_delay_ms.swap(0, Ordering::Relaxed);
                                    thread::sleep(Duration::from_millis(delay));
                                    burst += 1;
                                    fake.requests.lock().expect("lock").push(req);
                                    if let Some(st) = *fake.get_status.lock().expect("lock") {
                                        resp.status = st;
                                    } else {
                                        resp.status = Status::NotFound;
                                    }
                                }
                                Opcode::Put => {
                                    burst += 1;
                                    fake.requests.lock().expect("lock").push(req);
                                    if let Some(st) = *fake.put_status.lock().expect("lock") {
                                        resp.status = st;
                                    }
                                }
                                Opcode::Delete => {
                                    burst += 1;
                                    fake.requests.lock().expect("lock").push(req);
                                }
                                Opcode::Stats => {
                                    resp.payload = b"get_cache=0\n".to_vec();
                                }
                            }
                            let mut out = Vec::new();
                            encode_response(&resp, &mut out);
                            if s.write_all(&out).is_err() {
                                return;
                            }
                        }
                        fake.biggest_burst.fetch_max(burst, Ordering::SeqCst);
                        match s.read(&mut chunk) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                });
            }
        });
        port
    }

    fn trace_cfg(port: u16, file: &Path) -> TraceCfg {
        TraceCfg {
            host: "127.0.0.1".into(),
            port,
            file: file.to_path_buf(),
            speed: 1.0,
            max_seconds: DEFAULT_MAX_SECONDS,
        }
    }

    #[test]
    fn parse_trace_line_maps_get_gets_set_delete_and_skips_others() {
        assert_eq!(
            parse_trace_line("100,abc,16,0,7,get,0"),
            ParsedLine::Record(TraceRecord {
                ts_s: 100,
                key: b"abc".to_vec(),
                op: TraceOp::Get,
            })
        );
        assert_eq!(
            parse_trace_line("101,def,3,64,7,gets,0\r"),
            ParsedLine::Record(TraceRecord {
                ts_s: 101,
                key: b"def".to_vec(),
                op: TraceOp::Get,
            })
        );
        assert_eq!(
            parse_trace_line("102,ghi,3,128,9,set,3600"),
            ParsedLine::Record(TraceRecord {
                ts_s: 102,
                key: b"ghi".to_vec(),
                op: TraceOp::Put {
                    value_len: 128,
                    ttl_s: 3600,
                },
            })
        );
        assert_eq!(
            parse_trace_line("103,jkl,3,0,9,set,0"),
            ParsedLine::Record(TraceRecord {
                ts_s: 103,
                key: b"jkl".to_vec(),
                op: TraceOp::Put {
                    value_len: 0,
                    ttl_s: 0,
                },
            })
        );
        assert_eq!(
            parse_trace_line("104,mno,3,0,2,delete,0"),
            ParsedLine::Record(TraceRecord {
                ts_s: 104,
                key: b"mno".to_vec(),
                op: TraceOp::Delete,
            })
        );
        for op in ["add", "replace", "cas", "append", "prepend", "incr", "decr"] {
            let line = format!("105,key,3,10,1,{op},60");
            assert_eq!(parse_trace_line(&line), ParsedLine::Skip, "op={op}");
        }
    }

    #[test]
    fn parse_trace_line_rejects_malformed_and_oversized_records() {
        let max_key = "k".repeat(KEY_MAX);
        let over_key = "k".repeat(KEY_MAX + 1);
        assert!(matches!(
            parse_trace_line(&format!("10,{max_key},{KEY_MAX},{VAL_MAX},1,set,60")),
            ParsedLine::Record(TraceRecord {
                op: TraceOp::Put {
                    value_len: VAL_MAX,
                    ttl_s: 60,
                },
                ..
            })
        ));
        // GET ignores recorded value_size > VAL_MAX because GET sends no value.
        assert!(matches!(
            parse_trace_line(&format!("10,k,1,{},1,get,0", VAL_MAX + 1)),
            ParsedLine::Record(TraceRecord {
                op: TraceOp::Get,
                ..
            })
        ));
        // Anonymized key length may differ from original key_size.
        assert!(matches!(
            parse_trace_line("10,short,64,12,1,set,10"),
            ParsedLine::Record(_)
        ));

        let bad_lines = [
            "".to_string(),
            "10,k,1,4,1,get".to_string(),
            "10,k,1,4,1,get,0,extra".to_string(),
            "not_a_ts,k,1,4,1,get,0".to_string(),
            "-1,k,1,4,1,get,0".to_string(),
            "10,,0,4,1,get,0".to_string(),
            format!("10,{over_key},256,4,1,get,0"),
            "10,k,bad,4,1,get,0".to_string(),
            "10,k,1,bad,1,set,0".to_string(),
            format!("10,k,1,{},1,set,0", VAL_MAX + 1),
            "10,k,1,4,,get,0".to_string(),
            "10,k,1,4,1,,0".to_string(),
            "10,k,1,4,1,set,bad".to_string(),
            "10,k,1,4,1,set,-5".to_string(),
        ];
        for line in bad_lines {
            assert_eq!(parse_trace_line(&line), ParsedLine::Skip, "line={line:?}");
        }
    }

    #[test]
    fn replay_trace_empty_file_returns_zero_summary() {
        let fake = Arc::new(FakeTraceServer::default());
        let port = start_server(&fake);
        let file = TempFile::new("empty.csv", b"");
        let mut diag = Vec::new();
        let summary = replay_trace_with_diag(&trace_cfg(port, file.path()), &mut diag).unwrap();
        assert_eq!(
            summary,
            TraceSummary {
                total: 0,
                sent: 0,
                skipped: 0,
                err_full: 0,
                ..TraceSummary::default()
            }
        );
        assert_eq!(summary.skipped_pct(), 0.0);
        assert!(diag.is_empty());
        assert!(fake.requests.lock().expect("lock").is_empty());
    }

    #[test]
    fn replay_trace_sends_ops_skips_and_reports_bad_line_numbers() {
        let over_key = "x".repeat(KEY_MAX + 1);
        let mut data = Vec::new();
        data.extend_from_slice(b"10,k1,2,0,1,get,0\n"); // line 1: ok (get)
        data.extend_from_slice(b"10,k2,2,0,1,gets,0\n"); // line 2: ok (gets -> get)
        data.extend_from_slice(b"bad,line\n"); // line 3: malformed
        data.extend_from_slice(b"10,k3,2,32,1,set,120\n"); // line 4: ok (set)
        data.extend_from_slice(b"10,k4,2,10,1,add,60\n"); // line 5: unsupported op
        data.extend_from_slice(b"10,k5,2,0,1,delete,0\n"); // line 6: ok (delete)
        data.extend_from_slice(format!("10,k6,2,{},1,set,60\n", VAL_MAX + 1).as_bytes()); // line 7: oversized value
        data.extend_from_slice(b"10,\xff\xfe,2,0,1,get,0\n"); // line 8: invalid UTF-8
        data.extend_from_slice(format!("10,{over_key},256,0,1,get,0\n").as_bytes()); // line 9: oversized key
        data.extend_from_slice(b"10,k7,2,10,1,cas,60\n"); // line 10: unsupported op

        let fake = Arc::new(FakeTraceServer::default());
        let port = start_server(&fake);
        let file = TempFile::new("mixed.csv", &data);
        let mut diag = Vec::new();
        let summary = replay_trace_with_diag(&trace_cfg(port, file.path()), &mut diag).unwrap();
        assert_eq!(
            (
                summary.total,
                summary.sent,
                summary.skipped,
                summary.err_full,
                summary.span_s
            ),
            (10, 4, 6, 0, 0)
        );
        assert!(summary.behind_s.is_finite() && summary.behind_s >= 0.0);
        assert!((summary.skipped_pct() - 60.0).abs() < 1e-9);

        let diag_text = String::from_utf8(diag).expect("utf8 diag");
        assert!(diag_text.contains("line 3:"), "{diag_text}");
        assert!(diag_text.contains("line 7:"), "{diag_text}");
        assert!(diag_text.contains("line 8:"), "{diag_text}");
        assert!(diag_text.contains("line 9:"), "{diag_text}");
        assert!(!diag_text.contains("line 5:"), "{diag_text}");
        assert!(!diag_text.contains("line 10:"), "{diag_text}");

        let reqs = fake.requests.lock().expect("lock");
        assert_eq!(reqs.len(), 4);
        assert_eq!((reqs[0].opcode, reqs[0].class), (Opcode::Get, Class::Cache));
        assert_eq!(reqs[0].key, b"k1");
        assert_eq!((reqs[1].opcode, reqs[1].class), (Opcode::Get, Class::Cache));
        assert_eq!(reqs[1].key, b"k2");
        assert_eq!((reqs[2].opcode, reqs[2].class), (Opcode::Put, Class::Cache));
        assert_eq!(reqs[2].key, b"k3");
        assert_eq!(reqs[2].ttl_s, 120);
        assert_eq!(reqs[2].value, value_for(4, 32));
        assert_eq!(
            (reqs[3].opcode, reqs[3].class),
            (Opcode::Delete, Class::Cache)
        );
        assert_eq!(reqs[3].key, b"k5");
    }

    #[test]
    fn replay_trace_handles_timestamps_going_backwards() {
        let data = b"\
100,a,1,0,1,get,0
105,b,1,0,1,get,0
102,c,1,0,1,get,0
90,d,1,0,1,get,0
95,e,1,0,1,get,0
";
        let fake = Arc::new(FakeTraceServer::default());
        let port = start_server(&fake);
        let file = TempFile::new("backwards.csv", data);
        let mut cfg = trace_cfg(port, file.path());
        cfg.speed = 1000.0;
        cfg.max_seconds = 10;
        let mut diag = Vec::new();
        let summary = replay_trace_with_diag(&cfg, &mut diag).expect("no panic or stop");
        assert_eq!(summary.total, 5);
        assert_eq!(summary.sent, 5);
        assert_eq!(summary.skipped, 0);
        let keys: Vec<Vec<u8>> = fake
            .requests
            .lock()
            .expect("lock")
            .iter()
            .map(|r| r.key.clone())
            .collect();
        assert_eq!(
            keys,
            vec![
                b"a".to_vec(),
                b"b".to_vec(),
                b"c".to_vec(),
                b"d".to_vec(),
                b"e".to_vec(),
            ]
        );
    }

    #[test]
    fn replay_trace_respects_speed_and_max_seconds() {
        let data = b"\
50,first,5,0,1,get,0
52,second,6,0,1,get,0
60,third,5,0,1,get,0
";
        let fake = Arc::new(FakeTraceServer::default());
        let port = start_server(&fake);
        let file = TempFile::new("pacing.csv", data);
        let mut cfg = trace_cfg(port, file.path());
        cfg.speed = 20.0; // 2s virtual gap -> 100ms real time
        cfg.max_seconds = 10; // stops before ts=60
        let t = Instant::now();
        let summary = replay_trace_with_diag(&cfg, &mut Vec::new()).expect("paced");
        let elapsed = t.elapsed();
        assert!(elapsed >= Duration::from_millis(80), "elapsed={elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "elapsed={elapsed:?}");
        assert_eq!(summary.total, 2);
        assert_eq!(summary.sent, 2);
        let keys: Vec<Vec<u8>> = fake
            .requests
            .lock()
            .expect("lock")
            .iter()
            .map(|r| r.key.clone())
            .collect();
        assert_eq!(keys, vec![b"first".to_vec(), b"second".to_vec()]);

        // max_seconds = 0 replays until EOF.
        let fake2 = Arc::new(FakeTraceServer::default());
        let port2 = start_server(&fake2);
        let mut cfg2 = trace_cfg(port2, file.path());
        cfg2.speed = 1000.0;
        cfg2.max_seconds = 0;
        let summary2 = replay_trace_with_diag(&cfg2, &mut Vec::new()).expect("all");
        assert_eq!(summary2.total, 3);
        assert_eq!(summary2.sent, 3);
    }

    #[test]
    fn replay_reports_subsecond_lag_even_if_it_catches_up() {
        let fake = Arc::new(FakeTraceServer::default());
        fake.first_get_delay_ms.store(200, Ordering::Relaxed);
        let port = start_server(&fake).to_string();
        let file = TempFile::new("lag.csv", b"1,k1,2,0,1,get,0\n13,k2,2,0,1,get,0\n");
        let args = [
            "trace",
            "--port",
            &port,
            "--file",
            file.path().to_str().expect("path"),
            "--speed",
            "20",
        ]
        .map(String::from);
        let mut out = Vec::new();
        crate::run(&args, &mut out).expect("replay");
        let out = String::from_utf8(out).expect("output");
        let lag: f64 = out
            .lines()
            .find_map(|line| line.strip_prefix("behind_s="))
            .expect("lag")
            .parse()
            .expect("seconds");
        assert!(lag >= 0.15, "{out}");
    }

    #[test]
    fn replay_trace_counts_err_full_and_fails_on_unexpected_status() {
        let data = b"\
1,k1,2,8,1,set,60
1,k2,2,0,1,get,0
1,k3,2,8,1,set,60
";
        let fake = Arc::new(FakeTraceServer::default());
        *fake.put_status.lock().expect("lock") = Some(Status::ErrFull);
        let port = start_server(&fake);
        let file = TempFile::new("err_full.csv", data);
        let summary = replay_trace_with_diag(&trace_cfg(port, file.path()), &mut Vec::new())
            .expect("err_full continues");
        assert_eq!(
            (
                summary.total,
                summary.sent,
                summary.skipped,
                summary.err_full,
                summary.span_s
            ),
            (3, 3, 0, 2, 0)
        );
        assert!(summary.behind_s.is_finite() && summary.behind_s >= 0.0);

        let fake2 = Arc::new(FakeTraceServer::default());
        *fake2.get_status.lock().expect("lock") = Some(Status::ErrCorrupt);
        let port2 = start_server(&fake2);
        let err = replay_trace_with_diag(&trace_cfg(port2, file.path()), &mut Vec::new())
            .expect_err("err_corrupt stops");
        assert!(
            matches!(err, BenchError::Failed(ref m) if m.contains("ErrCorrupt")),
            "{err}"
        );
    }

    #[test]
    fn replay_trace_batches_same_timestamp_within_trace_batch() {
        let mut data = String::new();
        for i in 0..600u64 {
            data.push_str(&format!("1,k{i},4,0,1,get,0\n"));
        }
        let fake = Arc::new(FakeTraceServer::default());
        let port = start_server(&fake);
        let file = TempFile::new("batch.csv", data.as_bytes());
        let summary = replay_trace_with_diag(&trace_cfg(port, file.path()), &mut Vec::new())
            .expect("batched");
        assert_eq!(summary.total, 600);
        assert_eq!(summary.sent, 600);
        const { assert!(TRACE_BATCH < 1024) };
        let burst = fake.biggest_burst.load(Ordering::SeqCst);
        assert!(burst <= TRACE_BATCH as u64, "burst={burst}");
    }
}
