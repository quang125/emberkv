//! Toy store: a `Machine` to run the simulator loop before the real shard exists
//! (`docs/stages/stage-1.md` T-1.8 and T-1.9).
//!
//! Two in-memory `BTreeMap`s, one per class. Requests are handled one at a
//! time in arrival order; while a durable command waits for the disk, later
//! requests queue, so there is at most one write that is not durable. A
//! durable PUT or DELETE writes one log record (own format, with CRC32C,
//! zero-padded to a multiple of `BLOCK`) at the log tail, syncs it, and only
//! then changes the map, replies `OK` and moves the tail.
//!
//! `open` reads the log back from `SEG_BASE` while `Booting`: valid records
//! are applied to the durable map; the first block that does not hold a valid
//! record (or the end of the disk) is the log tail. Still `Booting`, the store
//! then wipes the blocks from the tail that one record can cover (`Write` of
//! zeros, `Sync`, then `Trim` so they can be written again), and only then is
//! `Ready`. The cache class starts empty.
//!
//! Why the wipe: the tail may hold what a crash left of the last write, torn
//! or with holes. A later, shorter record at the tail covers only the start
//! of it; after the next crash the replay would go on into the rest, and a
//! piece of an old value that happens to form a valid record (its CRC
//! included) would be applied, maybe over confirmed data. Past the tail
//! there is nothing else: the store writes only at the tail, one record at a
//! time, so every block past the tail plus `RECORD_MAX` is still zero. A
//! crash during the wipe leaves the same tail (its first block is zero or
//! the old invalid one), so the next opening wipes again.
//!
//! `ToyConfig::bug` plants one of five bugs (`docs/sim.md` section 8). The
//! bugs that fire "sometimes" draw from the store's own `Rng`, seeded with
//! `ToyConfig::seed`; with `ToyBug::None` that `Rng` is never drawn from.

use std::collections::{BTreeMap, HashMap, VecDeque};

use emberkv_buf::AlignedBuf;
use emberkv_core::api::{
    Action, DiskView, Event, IoBuf, IoError, IoId, Machine, Op, Phase, Response,
};
use emberkv_core::consts::{BLOCK, SEG_BASE};
use emberkv_core::types::{Class, Time};
use emberkv_hash::{crc32c, KEY_MAX, VAL_MAX};

use crate::rng::Rng;

/// Planted bug of the toy store (`docs/stages/stage-1.md` T-1.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToyBug {
    None,
    /// Sometimes a GET returns the value the key had before its last
    /// overwrite since the store was opened (never one rebuilt from the log).
    StaleRead,
    /// Sometimes a GET returns the value of another key of the same class
    /// that has not expired.
    WrongKey,
    /// A durable command changes the map and replies `OK` as soon as its
    /// `Write` is issued, without waiting for `SyncDone`.
    AckBeforeSync,
    /// A GET ignores deadlines.
    IgnoreTtl,
    /// The replies emitted in one `handle` come out in the iteration order of
    /// a standard `HashMap`.
    NonDeterministic,
}

/// How a toy store is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToyConfig {
    /// The planted bug.
    pub bug: ToyBug,
    /// Seed of the store's own `Rng`, used by the bugs.
    pub seed: u64,
    /// Size of the file; the log runs from `SEG_BASE` up to here.
    pub disk_bytes: u64,
}

// Log record of the toy store, little-endian:
//   0..4   magic
//   4..8   CRC32C of bytes 8..TOY_HDR + key_len + value_len
//   8      kind (TOY_KIND_PUT or TOY_KIND_DELETE)
//   9      reserved, 0
//   10..12 key length, at most KEY_MAX
//   12..16 value length, at most VAL_MAX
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
const BLOCK_U64: u64 = BLOCK as u64;
/// Padded length of the longest record: longest key and longest value.
const RECORD_MAX: usize = (TOY_HDR + KEY_MAX + VAL_MAX).next_multiple_of(BLOCK_USIZE);
/// Bytes asked for by one `Read` while the log is read back (less at the end
/// of the disk). A whole record always fits in one such read.
const REPLAY_CHUNK: u64 = 64 * BLOCK_U64;
const _: () = assert!(RECORD_MAX as u64 <= REPLAY_CHUNK && REPLAY_CHUNK <= u32::MAX as u64);
/// A bug that fires "sometimes" fires with chance `BUG_HIT_NUM / BUG_HIT_DEN`.
const BUG_HIT_NUM: u32 = 1;
/// See `BUG_HIT_NUM`.
const BUG_HIT_DEN: u32 = 4;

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
/// key is longer than `KEY_MAX` or the value longer than `VAL_MAX`.
fn encode_record(rec: &ToyRecord) -> Option<AlignedBuf> {
    let (kind, value, deadline): (u8, &[u8], u32) = match &rec.entry {
        Some(e) => (
            TOY_KIND_PUT,
            &e.value,
            e.deadline.unwrap_or(TOY_NO_DEADLINE),
        ),
        None => (TOY_KIND_DELETE, &[], TOY_NO_DEADLINE),
    };
    if rec.key.len() > KEY_MAX || value.len() > VAL_MAX {
        return None;
    }
    let key_len = u16::try_from(rec.key.len()).ok()?;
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

/// The header fields of the record `buf` starts with: (key length, value
/// length). `None` when `buf` does not start with the magic and lengths
/// within the limits. Nothing else is checked.
fn record_header(buf: &[u8]) -> Option<(usize, usize)> {
    let field = |at: usize, len: usize| buf.get(at..at.checked_add(len)?);
    if u32::from_le_bytes(field(0, 4)?.try_into().ok()?) != TOY_MAGIC {
        return None;
    }
    let key_len = usize::from(u16::from_le_bytes(field(OFF_KEY_LEN, 2)?.try_into().ok()?));
    let value_len = usize::try_from(u32::from_le_bytes(
        field(OFF_VALUE_LEN, 4)?.try_into().ok()?,
    ))
    .ok()?;
    (key_len <= KEY_MAX && value_len <= VAL_MAX).then_some((key_len, value_len))
}

/// Padded length of the record `buf` starts with, read from its header
/// (see `record_header`); at most `RECORD_MAX`.
fn record_len(buf: &[u8]) -> Option<usize> {
    let (key_len, value_len) = record_header(buf)?;
    TOY_HDR
        .checked_add(key_len)?
        .checked_add(value_len)?
        .checked_next_multiple_of(BLOCK_USIZE)
}

/// Decodes the record at the start of `buf`: the record and its padded
/// length. `None` when `buf` does not start with a valid record.
fn decode_record(buf: &[u8]) -> Option<(ToyRecord, usize)> {
    let (key_len, value_len) = record_header(buf)?;
    let u32_at = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            buf.get(at..at.checked_add(4)?)?.try_into().ok()?,
        ))
    };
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

/// The entries of `map` under keys other than `key` that have not expired.
fn live_others<'a>(
    map: &'a BTreeMap<Vec<u8>, Entry>,
    key: &'a [u8],
    wall_s: u32,
) -> impl Iterator<Item = &'a Entry> {
    map.iter()
        .filter(move |(k, e)| k.as_slice() != key && !expired(e, wall_s))
        .map(|(_, e)| e)
}

/// Puts the `Reply` actions of `actions` back into their slots in the
/// iteration order of a standard `HashMap`; other actions keep their places.
/// This is the planted `NonDeterministic` bug, and the only place in the
/// simulator allowed to use a standard `HashMap` (`docs/sim.md` section 2):
/// each map gets its own random hash keys, so the order differs from map to
/// map, and from one run of a seed to the next.
fn scramble_replies(actions: &mut [Action]) {
    let slots: Vec<usize> = (0..actions.len())
        .filter(|&i| matches!(actions[i], Action::Reply { .. }))
        .collect();
    if slots.len() < 2 {
        return;
    }
    let mut by_slot: HashMap<usize, Action> = HashMap::new();
    for &i in &slots {
        by_slot.insert(i, std::mem::replace(&mut actions[i], Action::Stopped));
    }
    for (&slot, (_, reply)) in slots.iter().zip(by_slot) {
        actions[slot] = reply;
    }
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
    /// Already applied and answered (`ToyBug::AckBeforeSync`).
    acked: bool,
}

/// The read of the log in flight while `Booting`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BootRead {
    io: IoId,
    /// Offset the read starts at.
    at: u64,
}

/// The wipe of the blocks past the log tail, before `Ready`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Wipe {
    stage: Stage,
    len: u64,
}

/// The toy store.
#[derive(Debug, Clone)]
pub struct ToyStore {
    cfg: ToyConfig,
    phase: Phase,
    /// Maps by class code.
    maps: [BTreeMap<Vec<u8>, Entry>; 2],
    /// By class code: the value each key had before the last write in this
    /// run that replaced it. Kept for `ToyBug::StaleRead` only.
    prev: [BTreeMap<Vec<u8>, Vec<u8>>; 2],
    queue: VecDeque<Queued>,
    inflight: Option<InFlight>,
    /// Offset of the next record; always a multiple of `BLOCK`.
    tail: u64,
    next_io: u64,
    /// The read of the log in flight while `Booting`.
    boot: Option<BootRead>,
    /// The wipe past the tail in flight while `Booting`.
    wipe: Option<Wipe>,
    /// `Shutdown` arrived while `Booting`: drain as soon as `Ready`.
    shutdown_pending: bool,
    /// Draws of the bugs that fire "sometimes".
    bug_rng: Rng,
}

fn map_index(class: Class) -> usize {
    usize::from(class.code())
}

impl ToyStore {
    /// Opens the store: `Booting`, reading the log back from `SEG_BASE`.
    pub fn open(cfg: ToyConfig, now: Time, out: &mut Vec<Action>) -> ToyStore {
        let mut s = ToyStore {
            cfg,
            phase: Phase::Booting,
            maps: [BTreeMap::new(), BTreeMap::new()],
            prev: [BTreeMap::new(), BTreeMap::new()],
            queue: VecDeque::new(),
            inflight: None,
            tail: SEG_BASE,
            next_io: FIRST_IO,
            boot: None,
            wipe: None,
            shutdown_pending: false,
            bug_rng: Rng::new(cfg.seed),
        };
        s.read_log(SEG_BASE, now, out);
        s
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
        self.boot = None;
        self.wipe = None;
    }

    /// Reads the log from `at`: up to `REPLAY_CHUNK` bytes, fewer at the end
    /// of the disk. Not a whole block left: the log ends at `at`.
    fn read_log(&mut self, at: u64, now: Time, out: &mut Vec<Action>) {
        let room = self.cfg.disk_bytes.saturating_sub(at);
        let len = room.min(REPLAY_CHUNK) / BLOCK_U64 * BLOCK_U64;
        let Ok(len) = u32::try_from(len) else {
            // REPLAY_CHUNK fits in u32 (checked at compile time).
            return self.finish_boot(at, now, out);
        };
        if len == 0 {
            return self.finish_boot(at, now, out);
        }
        let io = self.io_id();
        out.push(Action::Read {
            io,
            offset: at,
            len,
        });
        self.boot = Some(BootRead { io, at });
    }

    /// A read of the log came back. Every whole valid record in it is applied
    /// to the durable map; a record cut by the end of the read is read again
    /// from its start. The first block that does not start a valid record
    /// ends the log.
    fn on_read_done(
        &mut self,
        io: IoId,
        result: Result<AlignedBuf, IoError>,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        let Some(read) = self.boot.filter(|b| b.io == io) else {
            return self.fatal(out, format!("unexpected ReadDone for {io:?}"));
        };
        self.boot = None;
        let Ok(buf) = result else {
            // Read errors are transient (docs/sim.md section 4): read again.
            return self.read_log(read.at, now, out);
        };
        let bytes = buf.as_slice();
        let mut pos = 0usize;
        loop {
            let rest = &bytes[pos..];
            // `pos` never exceeds the length of the read, which fits in u32.
            let here = read.at.saturating_add(pos as u64);
            if rest.is_empty() {
                return self.read_log(here, now, out);
            }
            let Some(len) = record_len(rest) else {
                return self.finish_boot(here, now, out);
            };
            if len > rest.len() {
                if pos == 0 {
                    // A whole record fits in a full read: this one runs past
                    // the end of the disk.
                    return self.finish_boot(here, now, out);
                }
                return self.read_log(here, now, out);
            }
            let Some((record, _)) = decode_record(&rest[..len]) else {
                return self.finish_boot(here, now, out);
            };
            self.apply(Class::Durable, record, false);
            pos += len;
        }
    }

    /// The log ends at `tail`: wipe the blocks from there that one record
    /// can cover, up to the end of the disk (see the module docs), then
    /// `Ready`. Nothing to wipe at the end of the disk.
    fn finish_boot(&mut self, tail: u64, now: Time, out: &mut Vec<Action>) {
        self.boot = None;
        self.tail = tail;
        let room = self.cfg.disk_bytes.saturating_sub(tail) / BLOCK_U64 * BLOCK_U64;
        let len = room.min(RECORD_MAX as u64);
        // `len` is at most RECORD_MAX, a usize.
        let zeros = usize::try_from(len).ok().and_then(AlignedBuf::zeroed);
        let Some(zeros) = zeros.filter(|_| len > 0) else {
            return self.ready(now, out);
        };
        let io = self.io_id();
        out.push(Action::Write {
            io,
            offset: tail,
            buf: IoBuf::Owned(zeros),
        });
        self.wipe = Some(Wipe {
            stage: Stage::Write(io),
            len,
        });
    }

    /// The wipe's write completed: sync it.
    fn on_wipe_written(&mut self, ok: bool, out: &mut Vec<Action>) {
        if !ok {
            return self.fatal(out, "wipe past the log tail failed".to_string());
        }
        let sync = self.io_id();
        if let Some(w) = self.wipe.as_mut() {
            w.stage = Stage::Sync(sync);
            out.push(Action::Sync { io: sync });
        }
    }

    /// The wipe is durable: trim it, so that the tail can be written again
    /// (INV-10), and be `Ready`. The trim needs no effect: the blocks are
    /// already zero.
    fn on_wipe_synced(&mut self, ok: bool, now: Time, out: &mut Vec<Action>) {
        if !ok {
            return self.fatal(out, "sync of the wipe past the log tail failed".to_string());
        }
        let Some(w) = self.wipe.take() else {
            return;
        };
        out.push(Action::Trim {
            offset: self.tail,
            len: w.len,
        });
        self.ready(now, out);
    }

    /// The store is `Ready` (or drains at once if a `Shutdown` came while
    /// booting).
    fn ready(&mut self, now: Time, out: &mut Vec<Action>) {
        self.phase = Phase::Ready;
        if self.shutdown_pending {
            self.phase = Phase::Draining;
            self.pump(now, out);
        }
    }

    /// One draw for a bug that fires "sometimes".
    fn bug_hits(&mut self) -> bool {
        self.bug_rng.chance(BUG_HIT_NUM, BUG_HIT_DEN)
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

    /// The reply to a GET, with the planted read bugs.
    fn get(&mut self, class: Class, key: &[u8], now: Time) -> Response {
        let i = map_index(class);
        let bug = self.cfg.bug;
        match bug {
            ToyBug::StaleRead => {
                if self.prev[i].contains_key(key) && self.bug_hits() {
                    if let Some(old) = self.prev[i].get(key) {
                        return Response::Value(old.clone());
                    }
                }
            }
            ToyBug::WrongKey => {
                // Only live entries: an expired one would be reported as
                // INV-3 or INV-5 rather than INV-2.
                let count = live_others(&self.maps[i], key, now.wall_s).count();
                if count > 0 && self.bug_hits() {
                    // `count` fits in u64, and the draw is below it.
                    let n = self.bug_rng.below(count as u64) as usize;
                    if let Some(e) = live_others(&self.maps[i], key, now.wall_s).nth(n) {
                        return Response::Value(e.value.clone());
                    }
                }
            }
            _ => {}
        }
        let ignore_ttl = self.cfg.bug == ToyBug::IgnoreTtl;
        match self.maps[i].get(key) {
            Some(e) if ignore_ttl || !expired(e, now.wall_s) => Response::Value(e.value.clone()),
            _ => Response::NotFound,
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
                let resp = self.get(class, &key, now);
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
            self.apply(class, record, true);
            Self::reply(out, conn, req_id, muted, Response::Ok);
            return;
        }
        let Some(buf) = encode_record(&record) else {
            // The workload stays within KEY_MAX and VAL_MAX.
            Self::reply(out, conn, req_id, muted, Response::ErrTooLarge);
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
        let acked = self.cfg.bug == ToyBug::AckBeforeSync;
        if acked {
            self.apply(Class::Durable, record.clone(), true);
            Self::reply(out, conn, req_id, muted, Response::Ok);
        }
        self.inflight = Some(InFlight {
            conn,
            req_id,
            muted,
            record,
            len,
            stage: Stage::Write(io),
            acked,
        });
    }

    /// Applies a record to the map of its class. `live` is false while the
    /// log is read back: those writes are not remembered for `StaleRead`.
    fn apply(&mut self, class: Class, record: ToyRecord, live: bool) {
        let i = map_index(class);
        let old = match record.entry {
            Some(e) => self.maps[i].insert(record.key.clone(), e),
            None => self.maps[i].remove(&record.key),
        };
        if live && self.cfg.bug == ToyBug::StaleRead {
            if let Some(old) = old {
                self.prev[i].insert(record.key, old.value);
            }
        }
    }

    fn on_write_done(&mut self, io: IoId, ok: bool, out: &mut Vec<Action>) {
        if self.wipe.is_some_and(|w| w.stage == Stage::Write(io)) {
            return self.on_wipe_written(ok, out);
        }
        let waiting = self
            .inflight
            .as_ref()
            .is_some_and(|f| f.stage == Stage::Write(io));
        if !waiting {
            return self.fatal(out, format!("unexpected WriteDone for {io:?}"));
        }
        if !ok {
            return self.fatal(out, format!("write {io:?} failed"));
        }
        let sync = self.io_id();
        if let Some(f) = self.inflight.as_mut() {
            f.stage = Stage::Sync(sync);
            out.push(Action::Sync { io: sync });
        }
    }

    fn on_sync_done(&mut self, io: IoId, ok: bool, now: Time, out: &mut Vec<Action>) {
        if self.wipe.is_some_and(|w| w.stage == Stage::Sync(io)) {
            return self.on_wipe_synced(ok, now, out);
        }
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
        self.tail += f.len;
        if !f.acked {
            self.apply(Class::Durable, f.record, true);
            Self::reply(out, f.conn, f.req_id, f.muted, Response::Ok);
        }
        self.pump(now, out);
    }

    fn handle_event(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        if self.phase == Phase::Stopped {
            return;
        }
        match ev {
            Event::Request { conn, req_id, op } => {
                let refusal = match self.phase {
                    Phase::Booting => Some(Response::ErrNotReady),
                    Phase::Draining | Phase::Stopped => Some(Response::ErrShuttingDown),
                    Phase::Ready => None,
                };
                if let Some(resp) = refusal {
                    out.push(Action::Reply { conn, req_id, resp });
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
            Event::ReadDone { io, result } => self.on_read_done(io, result, now, out),
            Event::Shutdown => {
                if self.phase == Phase::Booting {
                    self.shutdown_pending = true;
                    return;
                }
                self.phase = Phase::Draining;
                self.pump(now, out);
            }
        }
    }
}

impl Machine for ToyStore {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        let start = out.len();
        self.handle_event(now, ev, out);
        if self.cfg.bug == ToyBug::NonDeterministic {
            scramble_replies(&mut out[start..]);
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

    const T: Time = Time {
        mono_ns: 0,
        wall_s: 1_000,
    };
    const CFG: ToyConfig = ToyConfig {
        bug: ToyBug::None,
        seed: 0,
        disk_bytes: SEG_BASE + 4 * BLOCK as u64,
    };
    /// A disk larger than one replay read.
    const BIG_DISK: u64 = SEG_BASE + 4 * REPLAY_CHUNK;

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

    /// The (io, offset, len) of a single Read action.
    fn the_read(actions: &[Action]) -> (IoId, u64, u32) {
        match actions {
            [Action::Read { io, offset, len }] => (*io, *offset, *len),
            other => panic!("expected one Read, got {other:?}"),
        }
    }

    fn done_write(io: IoId) -> Event {
        Event::WriteDone { io, result: Ok(()) }
    }

    fn done_sync(io: IoId) -> Event {
        Event::SyncDone { io, result: Ok(()) }
    }

    /// `len` bytes of `log` from `offset` (`log` starts at `SEG_BASE`), zero past its end.
    fn window(log: &[u8], offset: u64, len: u32) -> AlignedBuf {
        let mut b = AlignedBuf::zeroed(len as usize).expect("buffer");
        let from = (offset - SEG_BASE) as usize;
        if from < log.len() {
            let n = (log.len() - from).min(len as usize);
            b.as_mut_slice()[..n].copy_from_slice(&log[from..from + n]);
        }
        b
    }

    /// Opens a store on a disk holding `log` at `SEG_BASE` and serves its
    /// reads until it is Ready; returns the store and the reads it issued.
    fn boot(cfg: ToyConfig, log: &[u8]) -> (ToyStore, Vec<(u64, u32)>) {
        let (s, reads, _) = boot_wiped(cfg, log);
        (s, reads)
    }

    /// A booted store, the reads it issued, and the (offset, length) of its
    /// wipe past the tail.
    type Booted = (ToyStore, Vec<(u64, u32)>, Option<(u64, u64)>);

    /// As `boot`, and also returns the wipe past the tail, checking its
    /// protocol: one `Write` of zeros at the tail, its `Sync`, then a `Trim`
    /// of the same range, and `Ready` with that.
    fn boot_wiped(cfg: ToyConfig, log: &[u8]) -> Booted {
        let mut out = Vec::new();
        let mut s = ToyStore::open(cfg, T, &mut out);
        let mut reads = Vec::new();
        let mut wipe = None;
        while s.phase() == Phase::Booting {
            match out.as_slice() {
                [Action::Read { .. }] => {
                    let (io, offset, len) = the_read(&out);
                    reads.push((offset, len));
                    let result = Ok(window(log, offset, len));
                    out = ev(&mut s, T, Event::ReadDone { io, result });
                }
                [Action::Write { .. }] => {
                    let (io, offset, bytes) = the_write(&out);
                    assert!(wipe.is_none(), "one wipe");
                    assert!(bytes.iter().all(|&b| b == 0), "the wipe writes zeros");
                    wipe = Some((offset, bytes.len() as u64));
                    let sync = the_sync(&ev(&mut s, T, done_write(io)));
                    assert_eq!(s.phase(), Phase::Booting, "Ready only once durable");
                    out = ev(&mut s, T, done_sync(sync));
                    let want = format!(
                        "{:?}",
                        Action::Trim {
                            offset,
                            len: bytes.len() as u64
                        }
                    );
                    assert_eq!(show(&out), vec![want]);
                    out.clear();
                }
                other => panic!("unexpected while booting: {other:?}"),
            }
        }
        assert!(out.is_empty(), "{out:?}");
        if let Some((offset, _)) = wipe {
            assert_eq!(offset, s.tail);
        }
        (s, reads, wipe)
    }

    /// A store opened on an empty disk, Ready.
    fn ready(cfg: ToyConfig) -> ToyStore {
        boot(cfg, &[]).0
    }

    fn rec(key: &[u8], value: Option<&[u8]>, deadline: Option<u32>) -> Vec<u8> {
        let entry = value.map(|v| Entry {
            value: v.to_vec(),
            deadline,
        });
        let r = ToyRecord {
            key: key.to_vec(),
            entry,
        };
        encode_record(&r).expect("fits").as_slice().to_vec()
    }

    /// Offset of the next record: where the next durable write goes.
    fn tail_of(s: &ToyStore) -> u64 {
        assert_eq!(s.phase(), Phase::Ready);
        s.tail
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
        assert_eq!(record_len(buf.as_slice()), Some(BLOCK_USIZE));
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
        assert_eq!(
            record_len(&buf.as_slice()[..BLOCK_USIZE]),
            Some(2 * BLOCK_USIZE)
        );
        // Zeros and a truncated record are not records.
        assert_eq!(decode_record(&[0; BLOCK_USIZE]), None);
        assert_eq!(record_len(&[0; BLOCK_USIZE]), None);
        assert_eq!(decode_record(&buf.as_slice()[..BLOCK_USIZE]), None);
    }

    // Lengths beyond KEY_MAX or VAL_MAX are neither written nor read.
    #[test]
    fn record_limits() {
        let at_max = ToyRecord {
            key: vec![b'k'; KEY_MAX],
            entry: Some(Entry {
                value: vec![1; VAL_MAX],
                deadline: None,
            }),
        };
        let buf = encode_record(&at_max).expect("fits");
        assert_eq!(buf.len(), RECORD_MAX);
        assert_eq!(decode_record(buf.as_slice()).map(|r| r.1), Some(RECORD_MAX));
        let long_key = ToyRecord {
            key: vec![b'k'; KEY_MAX + 1],
            entry: None,
        };
        assert!(encode_record(&long_key).is_none());
        let long_value = ToyRecord {
            key: b"k".to_vec(),
            entry: Some(Entry {
                value: vec![1; VAL_MAX + 1],
                deadline: None,
            }),
        };
        assert!(encode_record(&long_value).is_none());
        // A header claiming longer fields is not a record.
        let mut b = buf.as_slice().to_vec();
        b[OFF_VALUE_LEN..OFF_DEADLINE].copy_from_slice(&(VAL_MAX as u32 + 1).to_le_bytes());
        assert_eq!(record_len(&b), None);
        assert_eq!(decode_record(&b), None);
        let mut b = buf.as_slice().to_vec();
        b[OFF_KEY_LEN..OFF_VALUE_LEN].copy_from_slice(&(KEY_MAX as u16 + 1).to_le_bytes());
        assert_eq!(record_len(&b), None);
        assert_eq!(record_len(b"TOY1"), None);
    }

    // open: Booting, one Read from SEG_BASE of at most REPLAY_CHUNK bytes;
    // an empty log makes the store Ready with the tail at SEG_BASE.
    #[test]
    fn open_reads_the_log_back() {
        let mut out = Vec::new();
        let s = ToyStore::open(CFG, T, &mut out);
        assert_eq!(s.phase(), Phase::Booting);
        assert_eq!(the_read(&out), (IoId(FIRST_IO), SEG_BASE, 4 * BLOCK));
        assert_eq!(s.check_invariants(&NoDisk), Ok(()));

        let big = ToyConfig {
            disk_bytes: BIG_DISK,
            ..CFG
        };
        assert_eq!(REPLAY_CHUNK, 64 * BLOCK_U64);
        let (s, reads) = boot(big, &[]);
        assert_eq!(reads, vec![(SEG_BASE, REPLAY_CHUNK as u32)]);
        assert_eq!(tail_of(&s), SEG_BASE);
        // No room at all: Ready at once, without a read.
        let mut out = Vec::new();
        let s = ToyStore::open(
            ToyConfig {
                disk_bytes: SEG_BASE,
                ..CFG
            },
            T,
            &mut out,
        );
        assert!(out.is_empty());
        assert_eq!(s.phase(), Phase::Ready);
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

    // Valid records are applied in order; the first block without one is the tail.
    #[test]
    fn replay_applies_records_then_stops() {
        let mut log = rec(b"a", Some(b"a1"), None);
        log.extend(rec(b"b", Some(&[7; BLOCK_USIZE]), None)); // two blocks
        log.extend(rec(b"a", None, None));
        log.extend(rec(b"c", Some(b"c1"), Some(1_010)));
        log.extend(rec(b"d", Some(b"d1"), None));
        let blocks = 6;
        // A torn record, then a valid one that must not be reached.
        let mut torn = rec(b"x", Some(b"x1"), None);
        torn[TOY_HDR] ^= 0xFF;
        log.extend(torn);
        log.extend(rec(b"y", Some(b"y1"), None));
        let cfg = ToyConfig {
            disk_bytes: BIG_DISK,
            ..CFG
        };
        let (mut s, reads) = boot(cfg, &log);
        assert_eq!(reads.len(), 1);
        assert_eq!(tail_of(&s), SEG_BASE + blocks * BLOCK_U64);
        let out = req(&mut s, at(1_005), 1, 1, get(Class::Durable, b"a"));
        assert_eq!(show(&out), vec![reply(1, 1, Response::NotFound)]);
        let out = req(&mut s, at(1_005), 1, 2, get(Class::Durable, b"b"));
        assert_eq!(
            show(&out),
            vec![reply(1, 2, Response::Value(vec![7; BLOCK_USIZE]))]
        );
        let out = req(&mut s, at(1_009), 1, 3, get(Class::Durable, b"c"));
        assert_eq!(
            show(&out),
            vec![reply(1, 3, Response::Value(b"c1".to_vec()))]
        );
        // The deadline came back from the log.
        let out = req(&mut s, at(1_010), 1, 4, get(Class::Durable, b"c"));
        assert_eq!(show(&out), vec![reply(1, 4, Response::NotFound)]);
        for (i, key) in [&b"x"[..], b"y"].into_iter().enumerate() {
            let id = 5 + i as u32;
            let out = req(&mut s, at(1_005), 1, id, get(Class::Durable, key));
            assert_eq!(show(&out), vec![reply(1, id, Response::NotFound)]);
        }
        // The cache class starts empty.
        assert!(s.maps[map_index(Class::Cache)].is_empty());
        // The next durable write goes to the tail.
        let out = req(&mut s, T, 1, 9, put(Class::Durable, b"z", b"z", 0));
        assert_eq!(the_write(&out).1, SEG_BASE + blocks * BLOCK_U64);
    }

    // A record cut by the end of a read is read again from its start; a read
    // used up exactly goes on right after it.
    #[test]
    fn replay_reads_on_across_reads() {
        let chunk_blocks = REPLAY_CHUNK / BLOCK_U64;
        let mut log = Vec::new();
        for i in 0..chunk_blocks - 1 {
            log.extend(rec(format!("k{i}").as_bytes(), Some(b"v"), None));
        }
        // Two blocks, across the end of the first read.
        log.extend(rec(b"big", Some(&[3; BLOCK_USIZE]), None));
        // Fill the second read exactly.
        for i in 0..chunk_blocks - 2 {
            log.extend(rec(format!("m{i}").as_bytes(), Some(b"w"), None));
        }
        let cfg = ToyConfig {
            disk_bytes: BIG_DISK,
            ..CFG
        };
        let (mut s, reads) = boot(cfg, &log);
        let len = REPLAY_CHUNK as u32;
        let second = SEG_BASE + (chunk_blocks - 1) * BLOCK_U64;
        assert_eq!(
            reads,
            vec![(SEG_BASE, len), (second, len), (second + REPLAY_CHUNK, len)]
        );
        assert_eq!(tail_of(&s), second + REPLAY_CHUNK);
        assert_eq!(
            s.maps[map_index(Class::Durable)].len(),
            2 * chunk_blocks as usize - 2
        );
        let out = req(&mut s, T, 1, 1, get(Class::Durable, b"big"));
        assert_eq!(
            show(&out),
            vec![reply(1, 1, Response::Value(vec![3; BLOCK_USIZE]))]
        );
    }

    // Review 1, finding 1: before Ready the store wipes RECORD_MAX bytes from
    // the tail (fewer at the end of the disk, none there), even when they
    // look zero, and stays Booting until the wipe is durable.
    #[test]
    fn opening_wipes_past_the_tail() {
        let rm = RECORD_MAX as u64;
        let cfg = ToyConfig {
            disk_bytes: BIG_DISK,
            ..CFG
        };
        let (_, _, wipe) = boot_wiped(cfg, &[]);
        assert_eq!(wipe, Some((SEG_BASE, rm)));
        let log = rec(b"a", Some(b"a1"), None);
        let (_, _, wipe) = boot_wiped(cfg, &log);
        assert_eq!(wipe, Some((SEG_BASE + BLOCK_U64, rm)));
        // One block left on the disk.
        let mut log = Vec::new();
        for i in 0..3 {
            log.extend(rec(format!("k{i}").as_bytes(), Some(b"v"), None));
        }
        let (_, _, wipe) = boot_wiped(CFG, &log);
        assert_eq!(wipe, Some((SEG_BASE + 3 * BLOCK_U64, BLOCK_U64)));
        log.extend(rec(b"k3", Some(b"v"), None));
        let (_, _, wipe) = boot_wiped(CFG, &log);
        assert_eq!(wipe, None);
        // A failed write or sync of the wipe is fatal.
        for fail_sync in [false, true] {
            let mut out = Vec::new();
            let mut s = ToyStore::open(cfg, T, &mut out);
            let (io, offset, len) = the_read(&out);
            let result = Ok(window(&[], offset, len));
            let (w, _, _) = the_write(&ev(&mut s, T, Event::ReadDone { io, result }));
            let failed = Err(IoError::Os(5));
            let out = if fail_sync {
                let sync = the_sync(&ev(&mut s, T, done_write(w)));
                ev(
                    &mut s,
                    T,
                    Event::SyncDone {
                        io: sync,
                        result: failed,
                    },
                )
            } else {
                ev(
                    &mut s,
                    T,
                    Event::WriteDone {
                        io: w,
                        result: failed,
                    },
                )
            };
            assert!(matches!(&out[..], [Action::Fatal { .. }]), "{out:?}");
            assert_eq!(s.phase(), Phase::Stopped);
        }
    }

    // The log ends at the end of the disk: a full log, or a record that runs past it.
    #[test]
    fn replay_stops_at_the_end_of_the_disk() {
        let mut log = Vec::new();
        for i in 0..4 {
            log.extend(rec(format!("k{i}").as_bytes(), Some(b"v"), None));
        }
        let (mut s, reads) = boot(CFG, &log);
        assert_eq!(reads, vec![(SEG_BASE, 4 * BLOCK)]);
        assert_eq!(tail_of(&s), CFG.disk_bytes);
        let out = req(&mut s, T, 1, 1, put(Class::Durable, b"k", b"v", 0));
        assert_eq!(show(&out), vec![reply(1, 1, Response::ErrFull)]);

        // Three blocks of records, then a two-block record of which one block fits.
        let mut log = Vec::new();
        for i in 0..3 {
            log.extend(rec(format!("k{i}").as_bytes(), Some(b"v"), None));
        }
        log.extend(rec(b"big", Some(&[3; BLOCK_USIZE]), None));
        let (s, reads) = boot(CFG, &log);
        let last = SEG_BASE + 3 * BLOCK_U64;
        assert_eq!(reads, vec![(SEG_BASE, 4 * BLOCK), (last, BLOCK)]);
        assert_eq!(tail_of(&s), last);
        assert_eq!(s.maps[map_index(Class::Durable)].len(), 3);
    }

    // A failed read of the log is read again (read errors are transient).
    #[test]
    fn failed_replay_read_is_retried() {
        let log = rec(b"a", Some(b"a1"), None);
        let mut out = Vec::new();
        let mut s = ToyStore::open(CFG, T, &mut out);
        let (io, offset, len) = the_read(&out);
        let out = ev(
            &mut s,
            T,
            Event::ReadDone {
                io,
                result: Err(IoError::Os(5)),
            },
        );
        let (io2, offset2, len2) = the_read(&out);
        assert_ne!(io2, io);
        assert_eq!((offset2, len2), (offset, len));
        assert_eq!(s.phase(), Phase::Booting);
        // A completion for the old read is unexpected.
        let mut s2 = s.clone();
        let stale = ev(
            &mut s2,
            T,
            Event::ReadDone {
                io,
                result: Ok(window(&log, offset, len)),
            },
        );
        assert!(matches!(&stale[..], [Action::Fatal { .. }]));
        let out = ev(
            &mut s,
            T,
            Event::ReadDone {
                io: io2,
                result: Ok(window(&log, offset2, len2)),
            },
        );
        // The wipe past the tail comes next.
        assert_eq!(the_write(&out).1, SEG_BASE + BLOCK_U64);
        assert_eq!(s.tail, SEG_BASE + BLOCK_U64);
    }

    // While Booting: requests get ERR_NOT_READY; a Shutdown waits for Ready,
    // then the store drains and stops.
    #[test]
    fn booting_refuses_requests_and_defers_shutdown() {
        let mut out = Vec::new();
        let mut s = ToyStore::open(CFG, T, &mut out);
        let (io, offset, len) = the_read(&out);
        let out = req(&mut s, T, 1, 1, get(Class::Durable, b"k"));
        assert_eq!(show(&out), vec![reply(1, 1, Response::ErrNotReady)]);
        let out = req(&mut s, T, 1, 2, put(Class::Cache, b"k", b"v", 0));
        assert_eq!(show(&out), vec![reply(1, 2, Response::ErrNotReady)]);
        assert!(ev(&mut s, T, Event::Shutdown).is_empty());
        assert_eq!(s.phase(), Phase::Booting);
        let out = ev(
            &mut s,
            T,
            Event::ReadDone {
                io,
                result: Ok(window(&[], offset, len)),
            },
        );
        // Still Booting while the tail is wiped.
        let (w, _, _) = the_write(&out);
        let sync = the_sync(&ev(&mut s, T, done_write(w)));
        let out = req(&mut s, T, 1, 3, get(Class::Durable, b"k"));
        assert_eq!(show(&out), vec![reply(1, 3, Response::ErrNotReady)]);
        let out = ev(&mut s, T, done_sync(sync));
        assert!(
            matches!(&out[..], [Action::Trim { .. }, Action::Stopped]),
            "{out:?}"
        );
        assert_eq!(s.phase(), Phase::Stopped);
    }

    // Durable PUT: Write at the tail, Sync after WriteDone, map and reply after SyncDone.
    #[test]
    fn durable_put_waits_for_sync() {
        let mut s = ready(CFG);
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
        let mut s = ready(CFG);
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
        let mut s = ready(CFG);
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
        let mut s = ready(CFG);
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
        let mut s = ready(CFG);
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
        let mut s = ready(ToyConfig {
            disk_bytes: SEG_BASE + u64::from(BLOCK),
            ..CFG
        });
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
        let mut s = ready(CFG);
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
        let mut s = ready(CFG);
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
        let mut s = ready(CFG);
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
        let mut s = ready(CFG);
        assert_eq!(
            show(&ev(&mut s, T, Event::Shutdown)),
            vec!["Stopped".to_string()]
        );
    }

    // Unexpected or failed completions are fatal.
    #[test]
    fn bad_completions_are_fatal() {
        let mut s = ready(CFG);
        let out = ev(&mut s, T, done_write(IoId(99)));
        assert!(matches!(&out[..], [Action::Fatal { .. }]));
        assert_eq!(s.phase(), Phase::Stopped);

        // A ReadDone once Ready.
        let mut s = ready(CFG);
        let read = Event::ReadDone {
            io: IoId(FIRST_IO),
            result: Ok(window(&[], SEG_BASE, BLOCK)),
        };
        let out = ev(&mut s, T, read);
        assert!(matches!(&out[..], [Action::Fatal { .. }]));

        let mut s = ready(CFG);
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

        let mut s = ready(CFG);
        let (w, _, _) = the_write(&req(&mut s, T, 1, 1, put(Class::Durable, b"a", b"1", 0)));
        // SyncDone before the sync was issued.
        let out = ev(&mut s, T, done_sync(w));
        assert!(matches!(&out[..], [Action::Fatal { .. }]));

        let mut s = ready(CFG);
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

    fn with_bug(bug: ToyBug) -> ToyStore {
        ready(ToyConfig { bug, ..CFG })
    }

    /// Replies to `n` GETs of `key`.
    fn gets(s: &mut ToyStore, now: Time, class: Class, key: &[u8], n: u32) -> Vec<Response> {
        (0..n)
            .map(|i| match &req(s, now, 7, i, get(class, key))[..] {
                [Action::Reply { resp, .. }] => resp.clone(),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    fn value_of(v: &[u8]) -> Response {
        Response::Value(v.to_vec())
    }

    fn all_are(seen: &[Response], want: &Response) -> bool {
        seen.iter().all(|r| r == want)
    }

    // StaleRead: sometimes the value before the last overwrite in this run;
    // never for a key not overwritten, never from the log read back.
    #[test]
    fn stale_read_returns_the_previous_value() {
        let mut s = with_bug(ToyBug::StaleRead);
        req(&mut s, T, 1, 1, put(Class::Cache, b"k", b"v1", 0));
        req(&mut s, T, 1, 2, put(Class::Cache, b"once", b"o", 0));
        assert!(all_are(
            &gets(&mut s, T, Class::Cache, b"k", 50),
            &value_of(b"v1")
        ));
        req(&mut s, T, 1, 3, put(Class::Cache, b"k", b"v2", 0));
        let seen = gets(&mut s, T, Class::Cache, b"k", 200);
        let stale = seen.iter().filter(|&r| *r == value_of(b"v1")).count();
        let fresh = seen.iter().filter(|&r| *r == value_of(b"v2")).count();
        assert_eq!(stale + fresh, 200);
        // About BUG_HIT_NUM / BUG_HIT_DEN of the GETs.
        assert!((25..=75).contains(&stale), "{stale} stale");
        assert!(all_are(
            &gets(&mut s, T, Class::Cache, b"once", 50),
            &value_of(b"o")
        ));
        // A DELETE replaces the value too.
        let del = Op::Delete {
            class: Class::Cache,
            key: b"once".to_vec(),
        };
        req(&mut s, T, 1, 4, del);
        let seen = gets(&mut s, T, Class::Cache, b"once", 50);
        assert!(seen.contains(&value_of(b"o")) && seen.contains(&Response::NotFound));

        // Durable writes read back from the log are not remembered.
        let mut log = rec(b"d", Some(b"d1"), None);
        log.extend(rec(b"d", Some(b"d2"), None));
        let cfg = ToyConfig {
            bug: ToyBug::StaleRead,
            ..CFG
        };
        let (mut s, _) = boot(cfg, &log);
        assert!(all_are(
            &gets(&mut s, T, Class::Durable, b"d", 50),
            &value_of(b"d2")
        ));
        // Without the bug, never stale.
        let mut s = with_bug(ToyBug::None);
        req(&mut s, T, 1, 1, put(Class::Cache, b"k", b"v1", 0));
        req(&mut s, T, 1, 2, put(Class::Cache, b"k", b"v2", 0));
        assert!(all_are(
            &gets(&mut s, T, Class::Cache, b"k", 100),
            &value_of(b"v2")
        ));
    }

    // WrongKey: sometimes the value of another key of the same class.
    #[test]
    fn wrong_key_returns_another_keys_value() {
        // Only one key in the class: nothing else to return.
        let mut s = with_bug(ToyBug::WrongKey);
        req(&mut s, T, 1, 1, put(Class::Cache, b"a", b"va", 0));
        assert!(all_are(
            &gets(&mut s, T, Class::Cache, b"a", 50),
            &value_of(b"va")
        ));
        let mut s = with_bug(ToyBug::WrongKey);
        for (i, k) in [&b"a"[..], b"b", b"c"].into_iter().enumerate() {
            req(&mut s, T, 1, i as u32, put(Class::Cache, k, k, 0));
        }
        let seen = gets(&mut s, T, Class::Cache, b"a", 300);
        let own = seen.iter().filter(|&r| *r == value_of(b"a")).count();
        let b = seen.iter().filter(|&r| *r == value_of(b"b")).count();
        let c = seen.iter().filter(|&r| *r == value_of(b"c")).count();
        assert_eq!(own + b + c, 300);
        assert!(b > 10 && c > 10, "b {b}, c {c}");
        assert!((150..=270).contains(&own), "{own} right");
        // Even for a key that is absent.
        let seen = gets(&mut s, T, Class::Cache, b"zz", 100);
        assert!(seen.contains(&Response::NotFound));
        assert!(seen.iter().any(|r| *r != Response::NotFound));
        // The other class is not used.
        assert!(all_are(
            &gets(&mut s, T, Class::Durable, b"a", 50),
            &Response::NotFound
        ));
        // Without the bug, never another key.
        let mut s = with_bug(ToyBug::None);
        req(&mut s, T, 1, 1, put(Class::Cache, b"a", b"a", 0));
        req(&mut s, T, 1, 2, put(Class::Cache, b"b", b"b", 0));
        assert!(all_are(
            &gets(&mut s, T, Class::Cache, b"a", 100),
            &value_of(b"a")
        ));
    }

    // WrongKey returns only the value of another key that has not expired
    // (docs/stages/stage-1.md T-1.9): an expired one would be INV-3 or INV-5.
    #[test]
    fn wrong_key_skips_expired_keys() {
        let mut s = with_bug(ToyBug::WrongKey);
        // b expires at 1_010, c never.
        req(&mut s, T, 1, 1, put(Class::Cache, b"a", b"a", 0));
        req(&mut s, T, 1, 2, put(Class::Cache, b"b", b"b", 10));
        req(&mut s, T, 1, 3, put(Class::Cache, b"c", b"c", 0));
        let before = gets(&mut s, at(1_009), Class::Cache, b"a", 200);
        assert!(before.contains(&value_of(b"b")));
        let after = gets(&mut s, at(1_010), Class::Cache, b"a", 200);
        assert!(!after.contains(&value_of(b"b")), "an expired value");
        assert!(after.contains(&value_of(b"c")));
        assert!(after.contains(&value_of(b"a")));
        // Only expired others: the key's own state, always.
        let mut s = with_bug(ToyBug::WrongKey);
        req(&mut s, T, 1, 1, put(Class::Cache, b"a", b"a", 0));
        req(&mut s, T, 1, 2, put(Class::Cache, b"b", b"b", 5));
        assert!(all_are(
            &gets(&mut s, at(1_005), Class::Cache, b"a", 100),
            &value_of(b"a")
        ));
    }

    // AckBeforeSync: map and OK as soon as the Write is issued; the next
    // request still waits for the sync, which answers nothing more.
    #[test]
    fn ack_before_sync_answers_at_the_write() {
        let mut s = with_bug(ToyBug::AckBeforeSync);
        let out = req(&mut s, T, 1, 1, put(Class::Durable, b"k", b"v1", 0));
        let (w, offset, _) = the_write(&out[..1]);
        assert_eq!(offset, SEG_BASE);
        assert_eq!(show(&out[1..]), vec![reply(1, 1, Response::Ok)]);
        assert!(req(&mut s, T, 2, 1, get(Class::Durable, b"k")).is_empty());
        let sync = the_sync(&ev(&mut s, T, done_write(w)));
        let out = ev(&mut s, T, done_sync(sync));
        assert_eq!(
            show(&out),
            vec![reply(2, 1, Response::Value(b"v1".to_vec()))]
        );
        let out = req(&mut s, T, 1, 2, put(Class::Durable, b"k", b"v2", 0));
        assert_eq!(the_write(&out[..1]).1, SEG_BASE + BLOCK_U64);
        // ERR_FULL is unchanged.
        let mut s = ready(ToyConfig {
            bug: ToyBug::AckBeforeSync,
            disk_bytes: SEG_BASE,
            ..CFG
        });
        let out = req(&mut s, T, 1, 1, put(Class::Durable, b"k", b"v1", 0));
        assert_eq!(show(&out), vec![reply(1, 1, Response::ErrFull)]);
    }

    // IgnoreTtl: an expired entry is still returned.
    #[test]
    fn ignore_ttl_returns_expired_entries() {
        for (bug, want) in [
            (ToyBug::IgnoreTtl, value_of(b"v")),
            (ToyBug::None, Response::NotFound),
        ] {
            let mut s = with_bug(bug);
            req(&mut s, at(1_000), 1, 1, put(Class::Cache, b"c", b"v", 10));
            let out = req(&mut s, at(1_010), 1, 2, get(Class::Cache, b"c"));
            assert_eq!(show(&out), vec![reply(1, 2, want)], "{bug:?}");
        }
    }

    /// A durable PUT in flight, `n` GETs queued behind it on connections
    /// 10.., then the SyncDone: the actions of that one `handle`.
    fn burst(bug: ToyBug, n: u64) -> Vec<Action> {
        let mut s = with_bug(bug);
        let (w, _, _) = the_write(&req(&mut s, T, 1, 1, put(Class::Durable, b"k", b"v", 0)));
        for c in 0..n {
            assert!(req(&mut s, T, 10 + c, 1, get(Class::Durable, b"k")).is_empty());
        }
        let sync = the_sync(&ev(&mut s, T, done_write(w)));
        ev(&mut s, T, done_sync(sync))
    }

    // NonDeterministic: the replies of one handle are a permutation of the
    // in-order replies, and the order changes from store to store.
    #[test]
    fn non_deterministic_scrambles_replies() {
        let n = 8;
        let fifo = show(&burst(ToyBug::None, n));
        assert_eq!(fifo.len(), n as usize + 1);
        assert_eq!(show(&burst(ToyBug::None, n)), fifo);
        let mut sorted_fifo = fifo.clone();
        sorted_fifo.sort();
        let mut orders = Vec::new();
        for _ in 0..10 {
            let got = show(&burst(ToyBug::NonDeterministic, n));
            let mut sorted = got.clone();
            sorted.sort();
            assert_eq!(sorted, sorted_fifo);
            orders.push(got);
        }
        assert!(orders.iter().any(|o| *o != fifo));
        assert!(orders.iter().any(|o| *o != orders[0]));
    }

    // scramble_replies only moves replies among their own slots.
    #[test]
    fn scramble_keeps_other_actions_in_place() {
        let r = |id| Action::Reply {
            conn: 1,
            req_id: id,
            resp: Response::Ok,
        };
        for _ in 0..20 {
            let mut actions = vec![
                r(1),
                Action::Sync { io: IoId(5) },
                r(2),
                r(3),
                Action::Stopped,
            ];
            scramble_replies(&mut actions);
            assert!(matches!(actions[1], Action::Sync { io: IoId(5) }));
            assert!(matches!(actions[4], Action::Stopped));
            let mut ids: Vec<u32> = [0, 2, 3]
                .iter()
                .map(|&i| match actions[i] {
                    Action::Reply { req_id, .. } => req_id,
                    _ => panic!("not a reply at {i}"),
                })
                .collect();
            ids.sort_unstable();
            assert_eq!(ids, vec![1, 2, 3]);
        }
        let mut one = vec![Action::Stopped, r(1)];
        scramble_replies(&mut one);
        assert!(matches!(one[1], Action::Reply { req_id: 1, .. }));
    }

    // The bugs that fire sometimes are deterministic for a given seed and
    // depend on it.
    #[test]
    fn bug_draws_follow_the_seed() {
        let run = |seed| {
            let mut s = ready(ToyConfig {
                bug: ToyBug::StaleRead,
                seed,
                ..CFG
            });
            req(&mut s, T, 1, 1, put(Class::Cache, b"k", b"v1", 0));
            req(&mut s, T, 1, 2, put(Class::Cache, b"k", b"v2", 0));
            gets(&mut s, T, Class::Cache, b"k", 64)
        };
        assert_eq!(run(5), run(5));
        assert_ne!(run(5), run(6));
    }
}
