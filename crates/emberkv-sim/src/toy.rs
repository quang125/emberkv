//! Toy store: a `Machine` to run the simulator loop before the real shard exists
//! (`docs/stages/stage-1.md` T-1.8).
//!
//! Two in-memory `BTreeMap`s, one per class. Requests are handled one at a
//! time in arrival order; while a durable command waits for the disk, later
//! requests queue, so there is at most one write that is not durable. A
//! durable PUT or DELETE writes one log record (own format, with CRC32C,
//! zero-padded to a multiple of `BLOCK`) at the log tail, syncs it, and only
//! then changes the map, replies `OK` and moves the tail.

use std::collections::{BTreeMap, VecDeque};

use emberkv_buf::AlignedBuf;
use emberkv_core::api::{Action, DiskView, Event, IoBuf, IoId, Machine, Op, Phase, Response};
use emberkv_core::consts::{BLOCK, SEG_BASE};
use emberkv_core::types::{Class, Time};
use emberkv_hash::crc32c;

/// Planted bug of the toy store (`docs/stages/stage-1.md` T-1.9). In T-1.8
/// every value behaves like `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToyBug {
    None,
    StaleRead,
    WrongKey,
    AckBeforeSync,
    IgnoreTtl,
    NonDeterministic,
}

/// How a toy store is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToyConfig {
    /// The planted bug.
    pub bug: ToyBug,
    /// Seed of the store's own `Rng` (used by the bugs, from T-1.9).
    pub seed: u64,
    /// Size of the file; the log runs from `SEG_BASE` up to here.
    pub disk_bytes: u64,
}

// Log record of the toy store, little-endian:
//   0..4   magic
//   4..8   CRC32C of bytes 8..TOY_HDR + key_len + value_len
//   8      kind (TOY_KIND_PUT or TOY_KIND_DELETE)
//   9      reserved, 0
//   10..12 key length
//   12..16 value length
//   16..20 deadline in wall seconds, TOY_NO_DEADLINE for none
//   20..   key, then value; then zeros up to a multiple of BLOCK.
/// First bytes of every record: "TOY1".
const TOY_MAGIC: u32 = u32::from_le_bytes(*b"TOY1");
/// Header length of a record.
const TOY_HDR: usize = 20;
const TOY_KIND_PUT: u8 = 1;
const TOY_KIND_DELETE: u8 = 2;
/// Deadline field of a record that never expires. A real deadline is
/// `wall_s + ttl_s` with `ttl_s >= 1`, so it is never 0.
const TOY_NO_DEADLINE: u32 = 0;
const OFF_CRC: usize = 4;
const OFF_KIND: usize = 8;
const OFF_KEY_LEN: usize = 10;
const OFF_VALUE_LEN: usize = 12;
const OFF_DEADLINE: usize = 16;
/// `ttl_s` of a PUT that never expires.
const NO_TTL: u32 = 0;
/// First IoId the store issues.
const FIRST_IO: u64 = 1;

const BLOCK_USIZE: usize = BLOCK as usize;

/// A live entry of a map.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    value: Vec<u8>,
    /// Wall second at which the entry expires; `None` never.
    deadline: Option<u32>,
}

/// One decoded log record.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ToyRecord {
    key: Vec<u8>,
    /// `None` for a DELETE.
    entry: Option<Entry>,
}

/// Encodes a record, zero-padded to a multiple of `BLOCK`. `None` when the
/// key or the value is too long for the record's length fields.
fn encode_record(rec: &ToyRecord) -> Option<AlignedBuf> {
    let key_len = u16::try_from(rec.key.len()).ok()?;
    let (kind, value, deadline): (u8, &[u8], u32) = match &rec.entry {
        Some(e) => (
            TOY_KIND_PUT,
            &e.value,
            e.deadline.unwrap_or(TOY_NO_DEADLINE),
        ),
        None => (TOY_KIND_DELETE, &[], TOY_NO_DEADLINE),
    };
    let value_len = u32::try_from(value.len()).ok()?;
    let body = TOY_HDR
        .checked_add(rec.key.len())?
        .checked_add(value.len())?;
    let padded = body.checked_next_multiple_of(BLOCK_USIZE)?;
    let mut buf = AlignedBuf::zeroed(padded)?;
    let b = buf.as_mut_slice();
    b[..OFF_CRC].copy_from_slice(&TOY_MAGIC.to_le_bytes());
    b[OFF_KIND] = kind;
    b[OFF_KEY_LEN..OFF_VALUE_LEN].copy_from_slice(&key_len.to_le_bytes());
    b[OFF_VALUE_LEN..OFF_DEADLINE].copy_from_slice(&value_len.to_le_bytes());
    b[OFF_DEADLINE..TOY_HDR].copy_from_slice(&deadline.to_le_bytes());
    let key_end = TOY_HDR + rec.key.len();
    b[TOY_HDR..key_end].copy_from_slice(&rec.key);
    b[key_end..body].copy_from_slice(value);
    let crc = crc32c(&b[OFF_KIND..body]);
    b[OFF_CRC..OFF_KIND].copy_from_slice(&crc.to_le_bytes());
    Some(buf)
}

/// Decodes the record at the start of `buf`: the record and its padded
/// length. `None` when `buf` does not start with a valid record.
#[allow(dead_code)] // T-1.9: the log replay decodes records with it.
fn decode_record(buf: &[u8]) -> Option<(ToyRecord, usize)> {
    let field = |at: usize, len: usize| buf.get(at..at.checked_add(len)?);
    let u32_at =
        |at: usize| -> Option<u32> { Some(u32::from_le_bytes(field(at, 4)?.try_into().ok()?)) };
    if u32_at(0)? != TOY_MAGIC {
        return None;
    }
    let key_len = usize::from(u16::from_le_bytes(field(OFF_KEY_LEN, 2)?.try_into().ok()?));
    let value_len = usize::try_from(u32_at(OFF_VALUE_LEN)?).ok()?;
    let body = TOY_HDR.checked_add(key_len)?.checked_add(value_len)?;
    let bytes = buf.get(..body)?;
    if crc32c(&bytes[OFF_KIND..]) != u32_at(OFF_CRC)? {
        return None;
    }
    let key = bytes[TOY_HDR..TOY_HDR + key_len].to_vec();
    let deadline = u32_at(OFF_DEADLINE)?;
    let entry = match bytes[OFF_KIND] {
        TOY_KIND_PUT => Some(Entry {
            value: bytes[TOY_HDR + key_len..].to_vec(),
            deadline: (deadline != TOY_NO_DEADLINE).then_some(deadline),
        }),
        TOY_KIND_DELETE => None,
        _ => return None,
    };
    Some((
        ToyRecord { key, entry },
        body.checked_next_multiple_of(BLOCK_USIZE)?,
    ))
}

/// The entry has expired once its deadline is not greater than `wall_s`.
fn expired(e: &Entry, wall_s: u32) -> bool {
    e.deadline.is_some_and(|d| d <= wall_s)
}

/// A request waiting for its turn.
#[derive(Debug, Clone)]
struct Queued {
    conn: u64,
    req_id: u32,
    op: Op,
    /// `wall_s` when the request arrived; a TTL counts from here.
    arrival_wall_s: u32,
    /// The connection closed: the request is still carried out, but its reply is dropped.
    muted: bool,
}

/// Disk step a durable command waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Write(IoId),
    Sync(IoId),
}

/// The durable command that waits for the disk.
#[derive(Debug, Clone)]
struct InFlight {
    conn: u64,
    req_id: u32,
    muted: bool,
    record: ToyRecord,
    /// Padded length of the record on disk.
    len: u64,
    stage: Stage,
}

/// The toy store.
#[derive(Debug, Clone)]
pub struct ToyStore {
    cfg: ToyConfig,
    phase: Phase,
    /// Maps by class code.
    maps: [BTreeMap<Vec<u8>, Entry>; 2],
    queue: VecDeque<Queued>,
    inflight: Option<InFlight>,
    /// Offset of the next record; always a multiple of `BLOCK`.
    tail: u64,
    next_io: u64,
}

fn map_index(class: Class) -> usize {
    usize::from(class.code())
}

impl ToyStore {
    /// Opens the store. In T-1.8 the disk is taken as empty and the store is
    /// `Ready` at once, emitting nothing.
    pub fn open(cfg: ToyConfig, now: Time, out: &mut Vec<Action>) -> ToyStore {
        let _ = (now, out);
        ToyStore {
            cfg,
            phase: Phase::Ready,
            maps: [BTreeMap::new(), BTreeMap::new()],
            queue: VecDeque::new(),
            inflight: None,
            tail: SEG_BASE,
            next_io: FIRST_IO,
        }
    }

    fn io_id(&mut self) -> IoId {
        let io = IoId(self.next_io);
        self.next_io += 1;
        io
    }

    fn reply(out: &mut Vec<Action>, conn: u64, req_id: u32, muted: bool, resp: Response) {
        if !muted {
            out.push(Action::Reply { conn, req_id, resp });
        }
    }

    /// Unrecoverable error: emit `Fatal` and stop without `Stopped`.
    fn fatal(&mut self, out: &mut Vec<Action>, reason: String) {
        out.push(Action::Fatal { reason });
        self.phase = Phase::Stopped;
        self.queue.clear();
        self.inflight = None;
    }

    /// Serves queued requests until one waits for the disk or none is left;
    /// then finishes a shutdown if one is under way.
    fn pump(&mut self, now: Time, out: &mut Vec<Action>) {
        while self.inflight.is_none() && self.phase != Phase::Stopped {
            let Some(q) = self.queue.pop_front() else {
                break;
            };
            self.serve(q, now, out);
        }
        if self.phase == Phase::Draining && self.queue.is_empty() && self.inflight.is_none() {
            self.phase = Phase::Stopped;
            out.push(Action::Stopped);
        }
    }

    fn serve(&mut self, q: Queued, now: Time, out: &mut Vec<Action>) {
        let Queued {
            conn,
            req_id,
            op,
            arrival_wall_s,
            muted,
        } = q;
        let (class, record) = match op {
            Op::Get { class, key } => {
                let resp = match self.maps[map_index(class)].get(&key) {
                    Some(e) if !expired(e, now.wall_s) => Response::Value(e.value.clone()),
                    _ => Response::NotFound,
                };
                Self::reply(out, conn, req_id, muted, resp);
                return;
            }
            Op::Stats => {
                let text = format!(
                    "cache_keys={}\ndurable_keys={}\n",
                    self.maps[map_index(Class::Cache)].len(),
                    self.maps[map_index(Class::Durable)].len()
                );
                Self::reply(out, conn, req_id, muted, Response::Stats(text));
                return;
            }
            Op::Put {
                class,
                key,
                value,
                ttl_s,
            } => {
                let deadline = (ttl_s != NO_TTL).then(|| arrival_wall_s.saturating_add(ttl_s));
                let entry = Some(Entry { value, deadline });
                (class, ToyRecord { key, entry })
            }
            Op::Delete { class, key } => (class, ToyRecord { key, entry: None }),
        };
        if class == Class::Cache {
            self.apply(class, record);
            Self::reply(out, conn, req_id, muted, Response::Ok);
            return;
        }
        let Some(buf) = encode_record(&record) else {
            // Keys and values within the protocol limits always fit.
            Self::reply(out, conn, req_id, muted, Response::ErrFull);
            return;
        };
        let len = buf.len() as u64;
        let fits = self
            .tail
            .checked_add(len)
            .is_some_and(|end| end <= self.cfg.disk_bytes);
        if !fits {
            Self::reply(out, conn, req_id, muted, Response::ErrFull);
            return;
        }
        let io = self.io_id();
        out.push(Action::Write {
            io,
            offset: self.tail,
            buf: IoBuf::Owned(buf),
        });
        self.inflight = Some(InFlight {
            conn,
            req_id,
            muted,
            record,
            len,
            stage: Stage::Write(io),
        });
    }

    fn apply(&mut self, class: Class, record: ToyRecord) {
        let map = &mut self.maps[map_index(class)];
        match record.entry {
            Some(e) => {
                map.insert(record.key, e);
            }
            None => {
                map.remove(&record.key);
            }
        }
    }

    fn on_write_done(&mut self, io: IoId, ok: bool, out: &mut Vec<Action>) {
        let sync = self.io_id();
        match self.inflight.as_mut() {
            Some(f) if f.stage == Stage::Write(io) && ok => {
                f.stage = Stage::Sync(sync);
                out.push(Action::Sync { io: sync });
            }
            Some(f) if f.stage == Stage::Write(io) => {
                self.fatal(out, format!("write {io:?} failed"));
            }
            _ => self.fatal(out, format!("unexpected WriteDone for {io:?}")),
        }
    }

    fn on_sync_done(&mut self, io: IoId, ok: bool, now: Time, out: &mut Vec<Action>) {
        let matches = self
            .inflight
            .as_ref()
            .is_some_and(|f| f.stage == Stage::Sync(io));
        if !matches {
            return self.fatal(out, format!("unexpected SyncDone for {io:?}"));
        }
        if !ok {
            return self.fatal(out, format!("sync {io:?} failed"));
        }
        let Some(f) = self.inflight.take() else {
            return;
        };
        self.apply(Class::Durable, f.record);
        self.tail += f.len;
        Self::reply(out, f.conn, f.req_id, f.muted, Response::Ok);
        self.pump(now, out);
    }
}

impl Machine for ToyStore {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        if self.phase == Phase::Stopped {
            return;
        }
        match ev {
            Event::Request { conn, req_id, op } => {
                if self.phase == Phase::Draining {
                    out.push(Action::Reply {
                        conn,
                        req_id,
                        resp: Response::ErrShuttingDown,
                    });
                    return;
                }
                self.queue.push_back(Queued {
                    conn,
                    req_id,
                    op,
                    arrival_wall_s: now.wall_s,
                    muted: false,
                });
                self.pump(now, out);
            }
            Event::ConnClosed { conn } => {
                for q in self.queue.iter_mut().filter(|q| q.conn == conn) {
                    q.muted = true;
                }
                if let Some(f) = self.inflight.as_mut().filter(|f| f.conn == conn) {
                    f.muted = true;
                }
            }
            Event::WriteDone { io, result } => self.on_write_done(io, result.is_ok(), out),
            Event::SyncDone { io, result } => self.on_sync_done(io, result.is_ok(), now, out),
            Event::ReadDone { io, .. } => {
                self.fatal(out, format!("unexpected ReadDone for {io:?}"));
            }
            Event::Shutdown => {
                self.phase = Phase::Draining;
                self.pump(now, out);
            }
        }
    }

    fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}

    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        Ok(())
    }

    fn phase(&self) -> Phase {
        self.phase
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emberkv_core::api::IoError;

    const T: Time = Time {
        mono_ns: 0,
        wall_s: 1_000,
    };
    const CFG: ToyConfig = ToyConfig {
        bug: ToyBug::None,
        seed: 0,
        disk_bytes: SEG_BASE + 4 * BLOCK as u64,
    };

    fn at(wall_s: u32) -> Time {
        Time {
            mono_ns: u64::from(wall_s),
            wall_s,
        }
    }

    fn req(s: &mut ToyStore, now: Time, conn: u64, req_id: u32, op: Op) -> Vec<Action> {
        let mut out = Vec::new();
        s.handle(now, Event::Request { conn, req_id, op }, &mut out);
        out
    }

    fn ev(s: &mut ToyStore, now: Time, e: Event) -> Vec<Action> {
        let mut out = Vec::new();
        s.handle(now, e, &mut out);
        out
    }

    fn put(class: Class, key: &[u8], value: &[u8], ttl_s: u32) -> Op {
        Op::Put {
            class,
            key: key.to_vec(),
            value: value.to_vec(),
            ttl_s,
        }
    }

    fn get(class: Class, key: &[u8]) -> Op {
        Op::Get {
            class,
            key: key.to_vec(),
        }
    }

    fn reply(conn: u64, req_id: u32, resp: Response) -> String {
        format!("{:?}", Action::Reply { conn, req_id, resp })
    }

    fn show(actions: &[Action]) -> Vec<String> {
        actions.iter().map(|a| format!("{a:?}")).collect()
    }

    /// The (io, offset, bytes) of a single Write action.
    fn the_write(actions: &[Action]) -> (IoId, u64, Vec<u8>) {
        match actions {
            [Action::Write {
                io,
                offset,
                buf: IoBuf::Owned(b),
            }] => (*io, *offset, b.as_slice().to_vec()),
            other => panic!("expected one Write, got {other:?}"),
        }
    }

    fn the_sync(actions: &[Action]) -> IoId {
        match actions {
            [Action::Sync { io }] => *io,
            other => panic!("expected one Sync, got {other:?}"),
        }
    }

    fn done_write(io: IoId) -> Event {
        Event::WriteDone { io, result: Ok(()) }
    }

    fn done_sync(io: IoId) -> Event {
        Event::SyncDone { io, result: Ok(()) }
    }

    #[test]
    fn record_roundtrip_and_crc() {
        let rec = ToyRecord {
            key: b"key".to_vec(),
            entry: Some(Entry {
                value: b"0123456789".to_vec(),
                deadline: Some(77),
            }),
        };
        let buf = encode_record(&rec).expect("fits");
        assert_eq!(buf.len(), BLOCK_USIZE);
        assert_eq!(&buf.as_slice()[..4], b"TOY1");
        assert_eq!(
            decode_record(buf.as_slice()),
            Some((rec.clone(), BLOCK_USIZE))
        );
        // Every byte of the body is covered: flipping any one breaks the record.
        for i in 0..TOY_HDR + 3 + 10 {
            let mut bad = buf.as_slice().to_vec();
            bad[i] ^= 1;
            assert_eq!(decode_record(&bad), None, "byte {i}");
        }
        // The padding is zero.
        assert!(buf.as_slice()[TOY_HDR + 13..].iter().all(|&b| b == 0));
        // DELETE and no deadline.
        let del = ToyRecord {
            key: b"k".to_vec(),
            entry: None,
        };
        let buf = encode_record(&del).expect("fits");
        assert_eq!(decode_record(buf.as_slice()), Some((del, BLOCK_USIZE)));
        let forever = ToyRecord {
            key: b"k".to_vec(),
            entry: Some(Entry {
                value: vec![9; BLOCK_USIZE],
                deadline: None,
            }),
        };
        let buf = encode_record(&forever).expect("fits");
        assert_eq!(buf.len(), 2 * BLOCK_USIZE);
        assert_eq!(
            decode_record(buf.as_slice()),
            Some((forever, 2 * BLOCK_USIZE))
        );
        // Zeros and a truncated record are not records.
        assert_eq!(decode_record(&[0; BLOCK_USIZE]), None);
        assert_eq!(decode_record(&buf.as_slice()[..BLOCK_USIZE]), None);
    }

    #[test]
    fn open_is_ready_and_silent() {
        let mut out = Vec::new();
        let s = ToyStore::open(CFG, T, &mut out);
        assert!(out.is_empty());
        assert_eq!(s.phase(), Phase::Ready);
        assert_eq!(s.check_invariants(&NoDisk), Ok(()));
    }

    struct NoDisk;
    impl DiskView for NoDisk {
        fn read_at(&self, _offset: u64, len: usize) -> Vec<u8> {
            vec![0; len]
        }
        fn is_stable(&self, _offset: u64, _len: usize) -> bool {
            true
        }
    }

    // Durable PUT: Write at the tail, Sync after WriteDone, map and reply after SyncDone.
    #[test]
    fn durable_put_waits_for_sync() {
        let mut s = ToyStore::open(CFG, T, &mut Vec::new());
        let (w, offset, bytes) =
            the_write(&req(&mut s, T, 1, 1, put(Class::Durable, b"k", b"v1", 0)));
        assert_eq!(offset, SEG_BASE);
        let (rec, _) = decode_record(&bytes).expect("a record");
        assert_eq!(rec.key, b"k");
        // A GET queues behind the PUT.
        assert!(req(&mut s, T, 2, 1, get(Class::Durable, b"k")).is_empty());
        let sync = the_sync(&ev(&mut s, T, done_write(w)));
        assert_ne!(sync, w);
        let out = ev(&mut s, T, done_sync(sync));
        assert_eq!(
            show(&out),
            vec![
                reply(1, 1, Response::Ok),
                reply(2, 1, Response::Value(b"v1".to_vec()))
            ]
        );
        // The next durable write goes one block further.
        let (_, offset, _) = the_write(&req(&mut s, T, 1, 2, put(Class::Durable, b"k", b"v2", 0)));
        assert_eq!(offset, SEG_BASE + u64::from(BLOCK));
    }

    // GET and cache commands are answered as soon as their turn comes.
    #[test]
    fn cache_commands_answer_at_once() {
        let mut s = ToyStore::open(CFG, T, &mut Vec::new());
        let out = req(&mut s, T, 1, 1, put(Class::Cache, b"k", b"c", 0));
        assert_eq!(show(&out), vec![reply(1, 1, Response::Ok)]);
        let out = req(&mut s, T, 1, 2, get(Class::Cache, b"k"));
        assert_eq!(
            show(&out),
            vec![reply(1, 2, Response::Value(b"c".to_vec()))]
        );
        // The classes are separate.
        let out = req(&mut s, T, 1, 3, get(Class::Durable, b"k"));
        assert_eq!(show(&out), vec![reply(1, 3, Response::NotFound)]);
        let out = req(
            &mut s,
            T,
            1,
            4,
            Op::Delete {
                class: Class::Cache,
                key: b"k".to_vec(),
            },
        );
        assert_eq!(show(&out), vec![reply(1, 4, Response::Ok)]);
        let out = req(&mut s, T, 1, 5, get(Class::Cache, b"k"));
        assert_eq!(show(&out), vec![reply(1, 5, Response::NotFound)]);
        let out = req(&mut s, T, 1, 6, Op::Stats);
        assert!(matches!(
            &out[..],
            [Action::Reply {
                resp: Response::Stats(_),
                ..
            }]
        ));
    }

    // Durable DELETE goes through the log too.
    #[test]
    fn durable_delete_is_logged() {
        let mut s = ToyStore::open(CFG, T, &mut Vec::new());
        let (w, _, _) = the_write(&req(&mut s, T, 1, 1, put(Class::Durable, b"k", b"v", 0)));
        let sync = the_sync(&ev(&mut s, T, done_write(w)));
        ev(&mut s, T, done_sync(sync));
        let del = Op::Delete {
            class: Class::Durable,
            key: b"k".to_vec(),
        };
        let (w, offset, bytes) = the_write(&req(&mut s, T, 1, 2, del));
        assert_eq!(offset, SEG_BASE + u64::from(BLOCK));
        assert_eq!(decode_record(&bytes).map(|r| r.0.entry), Some(None));
        // Not deleted before the sync.
        req(&mut s, T, 1, 3, get(Class::Durable, b"k"));
        let sync = the_sync(&ev(&mut s, T, done_write(w)));
        let out = ev(&mut s, T, done_sync(sync));
        assert_eq!(
            show(&out),
            vec![reply(1, 2, Response::Ok), reply(1, 3, Response::NotFound)]
        );
    }

    // TTL: deadline = arrival wall_s + ttl_s; expired once deadline <= wall_s of the reply.
    #[test]
    fn ttl_counts_from_arrival() {
        let mut s = ToyStore::open(CFG, T, &mut Vec::new());
        req(&mut s, at(1_000), 1, 1, put(Class::Cache, b"c", b"v", 10));
        let out = req(&mut s, at(1_009), 1, 2, get(Class::Cache, b"c"));
        assert_eq!(
            show(&out),
            vec![reply(1, 2, Response::Value(b"v".to_vec()))]
        );
        let out = req(&mut s, at(1_010), 1, 3, get(Class::Cache, b"c"));
        assert_eq!(show(&out), vec![reply(1, 3, Response::NotFound)]);

        // A durable PUT that waits for the disk still counts from its arrival,
        // and a GET is judged at the time of its reply.
        let (w, _, bytes) = the_write(&req(
            &mut s,
            at(2_000),
            1,
            4,
            put(Class::Durable, b"d", b"v", 5),
        ));
        assert_eq!(
            decode_record(&bytes)
                .and_then(|r| r.0.entry)
                .and_then(|e| e.deadline),
            Some(2_005)
        );
        req(&mut s, at(2_001), 1, 5, get(Class::Durable, b"d"));
        let sync = the_sync(&ev(&mut s, at(2_003), done_write(w)));
        let out = ev(&mut s, at(2_005), done_sync(sync));
        assert_eq!(
            show(&out),
            vec![reply(1, 4, Response::Ok), reply(1, 5, Response::NotFound)]
        );
        // Saturating deadline; ttl 0 never expires.
        req(
            &mut s,
            at(u32::MAX - 1),
            1,
            6,
            put(Class::Cache, b"s", b"v", 10),
        );
        let out = req(&mut s, at(u32::MAX - 1), 1, 7, get(Class::Cache, b"s"));
        assert_eq!(
            show(&out),
            vec![reply(1, 7, Response::Value(b"v".to_vec()))]
        );
        req(&mut s, at(1), 1, 8, put(Class::Cache, b"z", b"v", 0));
        let out = req(&mut s, at(u32::MAX), 1, 9, get(Class::Cache, b"z"));
        assert_eq!(
            show(&out),
            vec![reply(1, 9, Response::Value(b"v".to_vec()))]
        );
    }

    // No room left in disk_bytes: ERR_FULL, and the queue keeps moving.
    #[test]
    fn full_log_gets_err_full() {
        let mut s = ToyStore::open(CFG, T, &mut Vec::new());
        // CFG holds 4 blocks after SEG_BASE.
        for i in 0..4u32 {
            let (w, offset, _) =
                the_write(&req(&mut s, T, 1, i, put(Class::Durable, b"k", b"v", 0)));
            assert_eq!(offset, SEG_BASE + u64::from(i) * u64::from(BLOCK));
            let sync = the_sync(&ev(&mut s, T, done_write(w)));
            ev(&mut s, T, done_sync(sync));
        }
        let out = req(&mut s, T, 1, 10, put(Class::Durable, b"k", b"v", 0));
        assert_eq!(show(&out), vec![reply(1, 10, Response::ErrFull)]);
        let out = req(&mut s, T, 1, 11, put(Class::Cache, b"k", b"v", 0));
        assert_eq!(show(&out), vec![reply(1, 11, Response::Ok)]);
        // A two-block record does not fit in one free block either.
        let mut s = ToyStore::open(
            ToyConfig {
                disk_bytes: SEG_BASE + u64::from(BLOCK),
                ..CFG
            },
            T,
            &mut Vec::new(),
        );
        let out = req(
            &mut s,
            T,
            1,
            1,
            put(Class::Durable, b"k", &[1; BLOCK_USIZE], 0),
        );
        assert_eq!(show(&out), vec![reply(1, 1, Response::ErrFull)]);
    }

    // ConnClosed: queued requests of that connection are carried out, only
    // their replies are dropped. Other connections are unaffected.
    #[test]
    fn closed_connection_drops_replies_only() {
        let mut s = ToyStore::open(CFG, T, &mut Vec::new());
        let (w, _, _) = the_write(&req(&mut s, T, 1, 1, put(Class::Durable, b"a", b"1", 0)));
        req(&mut s, T, 2, 1, put(Class::Durable, b"b", b"2", 0));
        req(&mut s, T, 3, 1, get(Class::Durable, b"a"));
        assert!(ev(&mut s, T, Event::ConnClosed { conn: 1 }).is_empty());
        assert!(ev(&mut s, T, Event::ConnClosed { conn: 2 }).is_empty());
        let sync = the_sync(&ev(&mut s, T, done_write(w)));
        let (w2, _, _) = the_write(&ev(&mut s, T, done_sync(sync)));
        let sync = the_sync(&ev(&mut s, T, done_write(w2)));
        // conn 2's OK is dropped; conn 3's GET is answered when its turn comes.
        let out = ev(&mut s, T, done_sync(sync));
        assert_eq!(
            show(&out),
            vec![reply(3, 1, Response::Value(b"1".to_vec()))]
        );
        // Both writes took effect.
        let out = req(&mut s, T, 4, 1, get(Class::Durable, b"b"));
        assert_eq!(
            show(&out),
            vec![reply(4, 1, Response::Value(b"2".to_vec()))]
        );
        // A new request on a closed connection id is answered again.
        let out = req(&mut s, T, 1, 9, get(Class::Durable, b"a"));
        assert_eq!(
            show(&out),
            vec![reply(1, 9, Response::Value(b"1".to_vec()))]
        );
    }

    #[test]
    fn closed_connection_keeps_order_for_others() {
        let mut s = ToyStore::open(CFG, T, &mut Vec::new());
        let (w, _, _) = the_write(&req(&mut s, T, 1, 1, put(Class::Durable, b"a", b"1", 0)));
        req(&mut s, T, 3, 1, get(Class::Durable, b"a"));
        ev(&mut s, T, Event::ConnClosed { conn: 1 });
        let sync = the_sync(&ev(&mut s, T, done_write(w)));
        let out = ev(&mut s, T, done_sync(sync));
        assert_eq!(
            show(&out),
            vec![reply(3, 1, Response::Value(b"1".to_vec()))]
        );
    }

    // Shutdown: new requests get ERR_SHUTTING_DOWN, the queue is finished, then Stopped.
    #[test]
    fn shutdown_drains_then_stops() {
        let mut s = ToyStore::open(CFG, T, &mut Vec::new());
        let (w, _, _) = the_write(&req(&mut s, T, 1, 1, put(Class::Durable, b"a", b"1", 0)));
        req(&mut s, T, 1, 2, get(Class::Durable, b"a"));
        assert!(ev(&mut s, T, Event::Shutdown).is_empty());
        assert_eq!(s.phase(), Phase::Draining);
        let out = req(&mut s, T, 2, 1, get(Class::Durable, b"a"));
        assert_eq!(show(&out), vec![reply(2, 1, Response::ErrShuttingDown)]);
        let sync = the_sync(&ev(&mut s, T, done_write(w)));
        let out = ev(&mut s, T, done_sync(sync));
        assert_eq!(
            show(&out),
            vec![
                reply(1, 1, Response::Ok),
                reply(1, 2, Response::Value(b"1".to_vec())),
                "Stopped".to_string()
            ]
        );
        assert_eq!(s.phase(), Phase::Stopped);
        // Stopped ignores everything.
        assert!(req(&mut s, T, 3, 1, get(Class::Durable, b"a")).is_empty());
        // Shutdown with nothing pending stops at once.
        let mut s = ToyStore::open(CFG, T, &mut Vec::new());
        assert_eq!(
            show(&ev(&mut s, T, Event::Shutdown)),
            vec!["Stopped".to_string()]
        );
    }

    // Unexpected or failed completions are fatal.
    #[test]
    fn bad_completions_are_fatal() {
        let mut s = ToyStore::open(CFG, T, &mut Vec::new());
        let out = ev(&mut s, T, done_write(IoId(99)));
        assert!(matches!(&out[..], [Action::Fatal { .. }]));
        assert_eq!(s.phase(), Phase::Stopped);

        let mut s = ToyStore::open(CFG, T, &mut Vec::new());
        let (w, _, _) = the_write(&req(&mut s, T, 1, 1, put(Class::Durable, b"a", b"1", 0)));
        let out = ev(
            &mut s,
            T,
            Event::WriteDone {
                io: w,
                result: Err(IoError::Os(5)),
            },
        );
        assert!(matches!(&out[..], [Action::Fatal { .. }]));

        let mut s = ToyStore::open(CFG, T, &mut Vec::new());
        let (w, _, _) = the_write(&req(&mut s, T, 1, 1, put(Class::Durable, b"a", b"1", 0)));
        // SyncDone before the sync was issued.
        let out = ev(&mut s, T, done_sync(w));
        assert!(matches!(&out[..], [Action::Fatal { .. }]));

        let mut s = ToyStore::open(CFG, T, &mut Vec::new());
        let (w, _, _) = the_write(&req(&mut s, T, 1, 1, put(Class::Durable, b"a", b"1", 0)));
        let sync = the_sync(&ev(&mut s, T, done_write(w)));
        let out = ev(
            &mut s,
            T,
            Event::SyncDone {
                io: sync,
                result: Err(IoError::Os(5)),
            },
        );
        assert!(matches!(&out[..], [Action::Fatal { .. }]));
    }
}
