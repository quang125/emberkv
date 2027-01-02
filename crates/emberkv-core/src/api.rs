//! Types exchanged between the control layer and the core (`docs/architecture.md` section 4.1).
//!
//! The control layer (`emberkv-uring` or `emberkv-sim`) feeds [`Event`]s into a
//! [`Machine`] and carries out the [`Action`]s it emits, in order.

#![deny(missing_docs)]

use std::fmt;
use std::rc::Rc;

use emberkv_buf::AlignedBuf;
use emberkv_hash::Crc32c;

use crate::types::{Class, Time};

// ---------------------------------------------------------------------------
// Requests and replies
// ---------------------------------------------------------------------------

/// A client operation carried by [`Event::Request`].
#[derive(Clone, PartialEq, Eq)]
pub enum Op {
    /// Read the value of `key`.
    Get {
        /// Record group of the key.
        class: Class,
        /// Key bytes.
        key: Vec<u8>,
    },
    /// Store `value` under `key`.
    Put {
        /// Record group of the key.
        class: Class,
        /// Key bytes.
        key: Vec<u8>,
        /// Value bytes.
        value: Vec<u8>,
        /// Lifetime in seconds; 0 means no expiry.
        ttl_s: u32,
    },
    /// Remove `key`.
    Delete {
        /// Record group of the key.
        class: Class,
        /// Key bytes.
        key: Vec<u8>,
    },
    /// Return the counters as text.
    Stats,
}

/// Reply status of `docs/protocol.md` section 3, with `OK` split into `Ok`, `Value`, `Stats`.
#[derive(Clone, PartialEq, Eq)]
pub enum Response {
    /// `OK` with an empty payload.
    Ok,
    /// `OK` to a GET, carrying the value.
    Value(Vec<u8>),
    /// `NOT_FOUND`: no live value for the key.
    NotFound,
    /// `OK` to a STATS, carrying `name=value` lines.
    Stats(String),
    /// `ERR_FULL`: no room for the write.
    ErrFull,
    /// `ERR_TOO_LARGE`: key longer than `KEY_MAX` or value longer than `VAL_MAX`.
    ErrTooLarge,
    /// `ERR_BAD_REQUEST`: malformed or disallowed request.
    ErrBadRequest,
    /// `ERR_WRONG_SHARD`: the key belongs to another shard.
    ErrWrongShard,
    /// `ERR_CORRUPT`: a durable record stayed corrupt after a re-read.
    ErrCorrupt,
    /// `ERR_SHUTTING_DOWN`: the request arrived after shutdown began.
    ErrShuttingDown,
    /// `ERR_NOT_READY`: the request arrived before the shard was ready.
    ErrNotReady,
}

/// Leading bytes of a key or value shown by the `Debug` of [`Op`] and [`Response`].
const DEBUG_HEAD_BYTES: usize = 16;

/// Shows a byte string as its length and its first bytes in hex, so that the
/// text of an event or action stays short whatever it carries.
struct Brief<'a>(&'a [u8]);

impl fmt::Debug for Brief<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{{ len: {}, head: ", self.0.len())?;
        for b in self.0.iter().take(DEBUG_HEAD_BYTES) {
            write!(f, "{b:02x}")?;
        }
        write!(f, " }}")
    }
}

impl fmt::Debug for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Op::Get { class, key } => f
                .debug_struct("Get")
                .field("class", class)
                .field("key", &Brief(key))
                .finish(),
            Op::Put {
                class,
                key,
                value,
                ttl_s,
            } => f
                .debug_struct("Put")
                .field("class", class)
                .field("key", &Brief(key))
                .field("value", &Brief(value))
                .field("ttl_s", ttl_s)
                .finish(),
            Op::Delete { class, key } => f
                .debug_struct("Delete")
                .field("class", class)
                .field("key", &Brief(key))
                .finish(),
            Op::Stats => f.write_str("Stats"),
        }
    }
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Response::Ok => f.write_str("Ok"),
            Response::Value(v) => f.debug_tuple("Value").field(&Brief(v)).finish(),
            Response::NotFound => f.write_str("NotFound"),
            Response::Stats(s) => write!(f, "Stats({{ len: {} }})", s.len()),
            Response::ErrFull => f.write_str("ErrFull"),
            Response::ErrTooLarge => f.write_str("ErrTooLarge"),
            Response::ErrBadRequest => f.write_str("ErrBadRequest"),
            Response::ErrWrongShard => f.write_str("ErrWrongShard"),
            Response::ErrCorrupt => f.write_str("ErrCorrupt"),
            Response::ErrShuttingDown => f.write_str("ErrShuttingDown"),
            Response::ErrNotReady => f.write_str("ErrNotReady"),
        }
    }
}

// ---------------------------------------------------------------------------
// I/O
// ---------------------------------------------------------------------------

/// Id of an I/O action, issued by the core and echoed by its completion event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct IoId(pub u64);

/// Failure of an I/O action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IoError {
    /// Operating system error number.
    Os(i32),
    /// A read returned fewer bytes than asked for.
    ShortRead,
}

/// Bytes of a write: an owned buffer or a window into a shared one.
#[derive(Debug, Clone)]
pub enum IoBuf {
    /// The whole buffer is written.
    Owned(AlignedBuf),
    /// Only `buf[start..start + len]` is written.
    Shared {
        /// The shared buffer.
        buf: Rc<AlignedBuf>,
        /// First byte of the window.
        start: u32,
        /// Length of the window in bytes.
        len: u32,
    },
}

impl IoBuf {
    /// The bytes to write; `None` when a shared window does not fit its buffer.
    fn window(&self) -> Option<&[u8]> {
        match self {
            IoBuf::Owned(buf) => Some(buf.as_slice()),
            IoBuf::Shared { buf, start, len } => {
                let first = usize::try_from(*start).ok()?;
                let end = first.checked_add(usize::try_from(*len).ok()?)?;
                buf.as_slice().get(first..end)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Events and actions
// ---------------------------------------------------------------------------

/// Input to the core.
#[derive(Debug, Clone)]
pub enum Event {
    /// A client request.
    Request {
        /// Connection the request came on.
        conn: u64,
        /// Request id chosen by the client, echoed in the reply.
        req_id: u32,
        /// The operation.
        op: Op,
    },
    /// A connection was closed.
    ConnClosed {
        /// The closed connection.
        conn: u64,
    },
    /// Completion of [`Action::Read`].
    ReadDone {
        /// Id of the read.
        io: IoId,
        /// The bytes read, or the error.
        result: Result<AlignedBuf, IoError>,
    },
    /// Completion of [`Action::Write`].
    WriteDone {
        /// Id of the write.
        io: IoId,
        /// Success or the error.
        result: Result<(), IoError>,
    },
    /// Completion of [`Action::Sync`].
    SyncDone {
        /// Id of the sync.
        io: IoId,
        /// Success or the error.
        result: Result<(), IoError>,
    },
    /// Begin a graceful shutdown.
    Shutdown,
}

/// Output of the core, carried out by the control layer in emitted order.
#[derive(Clone)]
pub enum Action {
    /// Send a reply to a client.
    Reply {
        /// Connection to reply on.
        conn: u64,
        /// Request id being answered.
        req_id: u32,
        /// The reply.
        resp: Response,
    },
    /// Read `len` bytes at `offset` of the shard file; answered by [`Event::ReadDone`].
    Read {
        /// Id of the read.
        io: IoId,
        /// File offset, a multiple of `BLOCK`.
        offset: u64,
        /// Length, a multiple of `BLOCK`.
        len: u32,
    },
    /// Write `buf` at `offset` of the shard file; answered by [`Event::WriteDone`].
    Write {
        /// Id of the write.
        io: IoId,
        /// File offset, a multiple of `BLOCK`.
        offset: u64,
        /// The bytes; their length is a multiple of `BLOCK`.
        buf: IoBuf,
    },
    /// Make completed writes durable; answered by [`Event::SyncDone`].
    Sync {
        /// Id of the sync.
        io: IoId,
    },
    /// Discard a range of the shard file; no completion event.
    Trim {
        /// File offset.
        offset: u64,
        /// Length in bytes.
        len: u64,
    },
    /// Call `tick` again no later than this monotonic time.
    WakeAt {
        /// Monotonic deadline in nanoseconds.
        mono_ns: u64,
    },
    /// The machine has stopped after a graceful shutdown.
    Stopped,
    /// The machine hit an unrecoverable error and stopped.
    Fatal {
        /// Human-readable cause.
        reason: String,
    },
}

/// Most characters of a `Fatal` reason shown by the `Debug` of [`Action`].
const DEBUG_REASON_CHARS: usize = 200;

/// Shows a string like its own `Debug`, cut after `DEBUG_REASON_CHARS`.
struct BriefText<'a>(&'a str);

impl fmt::Debug for BriefText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = format!("{:?}", self.0);
        match text.char_indices().nth(DEBUG_REASON_CHARS) {
            None => f.write_str(&text),
            Some((cut, _)) => write!(f, "{}... ({} bytes)", &text[..cut], self.0.len()),
        }
    }
}

impl fmt::Debug for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Action::Reply { conn, req_id, resp } => f
                .debug_struct("Reply")
                .field("conn", conn)
                .field("req_id", req_id)
                .field("resp", resp)
                .finish(),
            Action::Read { io, offset, len } => f
                .debug_struct("Read")
                .field("io", io)
                .field("offset", offset)
                .field("len", len)
                .finish(),
            Action::Write { io, offset, buf } => f
                .debug_struct("Write")
                .field("io", io)
                .field("offset", offset)
                .field("buf", buf)
                .finish(),
            Action::Sync { io } => f.debug_struct("Sync").field("io", io).finish(),
            Action::Trim { offset, len } => f
                .debug_struct("Trim")
                .field("offset", offset)
                .field("len", len)
                .finish(),
            Action::WakeAt { mono_ns } => {
                f.debug_struct("WakeAt").field("mono_ns", mono_ns).finish()
            }
            Action::Stopped => f.write_str("Stopped"),
            Action::Fatal { reason } => f
                .debug_struct("Fatal")
                .field("reason", &BriefText(reason))
                .finish(),
        }
    }
}

// Tags that start each action and each response in a digest. They only need to
// be distinct within their enum and stable from run to run.
const TAG_REPLY: u8 = 0;
const TAG_READ: u8 = 1;
const TAG_WRITE: u8 = 2;
const TAG_SYNC: u8 = 3;
const TAG_TRIM: u8 = 4;
const TAG_WAKE_AT: u8 = 5;
const TAG_STOPPED: u8 = 6;
const TAG_FATAL: u8 = 7;

const TAG_RESP_OK: u8 = 0;
const TAG_RESP_VALUE: u8 = 1;
const TAG_RESP_NOT_FOUND: u8 = 2;
const TAG_RESP_STATS: u8 = 3;
const TAG_RESP_ERR_FULL: u8 = 4;
const TAG_RESP_ERR_TOO_LARGE: u8 = 5;
const TAG_RESP_ERR_BAD_REQUEST: u8 = 6;
const TAG_RESP_ERR_WRONG_SHARD: u8 = 7;
const TAG_RESP_ERR_CORRUPT: u8 = 8;
const TAG_RESP_ERR_SHUTTING_DOWN: u8 = 9;
const TAG_RESP_ERR_NOT_READY: u8 = 10;

/// Length prefix written in place of a byte string when a shared window does
/// not fit its buffer. No real byte string is this long.
const BAD_WINDOW_LEN: u64 = u64::MAX;

/// Feeds a byte string with a length prefix, so that adjacent fields cannot
/// trade bytes without changing the digest.
fn feed_bytes(h: &mut Crc32c, bytes: &[u8]) {
    // usize is at most 64 bits on every supported target.
    let len = u64::try_from(bytes.len()).unwrap_or(BAD_WINDOW_LEN);
    h.update(&len.to_le_bytes());
    h.update(bytes);
}

impl Response {
    /// Feeds the variant and its payload into `h`.
    fn digest(&self, h: &mut Crc32c) {
        let (tag, payload): (u8, Option<&[u8]>) = match self {
            Response::Ok => (TAG_RESP_OK, None),
            Response::Value(v) => (TAG_RESP_VALUE, Some(v)),
            Response::NotFound => (TAG_RESP_NOT_FOUND, None),
            Response::Stats(s) => (TAG_RESP_STATS, Some(s.as_bytes())),
            Response::ErrFull => (TAG_RESP_ERR_FULL, None),
            Response::ErrTooLarge => (TAG_RESP_ERR_TOO_LARGE, None),
            Response::ErrBadRequest => (TAG_RESP_ERR_BAD_REQUEST, None),
            Response::ErrWrongShard => (TAG_RESP_ERR_WRONG_SHARD, None),
            Response::ErrCorrupt => (TAG_RESP_ERR_CORRUPT, None),
            Response::ErrShuttingDown => (TAG_RESP_ERR_SHUTTING_DOWN, None),
            Response::ErrNotReady => (TAG_RESP_ERR_NOT_READY, None),
        };
        h.update(&[tag]);
        if let Some(bytes) = payload {
            feed_bytes(h, bytes);
        }
    }
}

impl Action {
    /// Feeds every field of the action, buffer contents included, into `h`.
    ///
    /// Integers go in little-endian, byte strings with a length prefix. A write
    /// feeds the bytes it writes: all of an owned buffer, only
    /// `[start, start + len)` of a shared one, so the digest does not depend on
    /// how the bytes are held.
    pub fn digest(&self, h: &mut Crc32c) {
        match self {
            Action::Reply { conn, req_id, resp } => {
                h.update(&[TAG_REPLY]);
                h.update(&conn.to_le_bytes());
                h.update(&req_id.to_le_bytes());
                resp.digest(h);
            }
            Action::Read { io, offset, len } => {
                h.update(&[TAG_READ]);
                h.update(&io.0.to_le_bytes());
                h.update(&offset.to_le_bytes());
                h.update(&len.to_le_bytes());
            }
            Action::Write { io, offset, buf } => {
                h.update(&[TAG_WRITE]);
                h.update(&io.0.to_le_bytes());
                h.update(&offset.to_le_bytes());
                match buf.window() {
                    Some(bytes) => feed_bytes(h, bytes),
                    None => {
                        debug_assert!(false, "shared write window outside its buffer");
                        h.update(&BAD_WINDOW_LEN.to_le_bytes());
                        if let IoBuf::Shared { start, len, .. } = buf {
                            h.update(&start.to_le_bytes());
                            h.update(&len.to_le_bytes());
                        }
                    }
                }
            }
            Action::Sync { io } => {
                h.update(&[TAG_SYNC]);
                h.update(&io.0.to_le_bytes());
            }
            Action::Trim { offset, len } => {
                h.update(&[TAG_TRIM]);
                h.update(&offset.to_le_bytes());
                h.update(&len.to_le_bytes());
            }
            Action::WakeAt { mono_ns } => {
                h.update(&[TAG_WAKE_AT]);
                h.update(&mono_ns.to_le_bytes());
            }
            Action::Stopped => h.update(&[TAG_STOPPED]),
            Action::Fatal { reason } => {
                h.update(&[TAG_FATAL]);
                feed_bytes(h, reason.as_bytes());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Machine
// ---------------------------------------------------------------------------

/// Lifecycle stage of a machine (`docs/architecture.md` section 4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Loading state from disk; requests get `ERR_NOT_READY`.
    Booting,
    /// Serving requests.
    Ready,
    /// Finishing earlier requests after `Shutdown`; new ones get `ERR_SHUTTING_DOWN`.
    Draining,
    /// Stopped; every further event is ignored.
    Stopped,
}

/// Settings a shard is opened with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardConfig {
    /// Index of this shard.
    pub shard_id: u16,
    /// Number of RAM segments.
    pub ram_segs: u32,
    /// True for a store without a file.
    pub ram_only: bool,
    /// Number of shards; used only when `ram_only` (otherwise read from the superblock).
    pub nshards: u16,
    /// Key hash seed; used only when `ram_only` (otherwise read from the superblock).
    pub hash_seed: u64,
    /// Number of index buckets; used only when `ram_only` (otherwise read from the superblock).
    pub nbuckets: u32,
    /// D0 bytes between checkpoints; default `CKPT_D0_BYTES`.
    pub ckpt_d0_bytes: u64,
    /// Longest time between checkpoints in seconds; default `CKPT_MAX_INTERVAL_S`.
    pub ckpt_max_interval_s: u32,
    /// Index pages a checkpoint writes per tick; default `CKPT_PAGES_PER_TICK`.
    pub ckpt_pages_per_tick: u32,
    /// Measurement only: every admitted cache record goes to C7. Default false.
    pub no_ttl_classes: bool,
}

/// Read-only view of the shard file, given to `check_invariants` and `check_quick`.
pub trait DiskView {
    /// The durable bytes of `[offset, offset + len)` overlaid with every completed write.
    fn read_at(&self, offset: u64, len: usize) -> Vec<u8>;
    /// True when the whole of `[offset, offset + len)` has been made durable.
    fn is_stable(&self, offset: u64, len: usize) -> bool;
}

/// A D0, D1 or D2 segment in use, as `Machine::clean_view` shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DurableSeg {
    /// Segment id.
    pub seg: u32,
    /// `seg_seq` of this use of the segment.
    pub seq: u64,
    /// In state `Sealed`.
    pub sealed: bool,
    /// In state `PendingFree`.
    pub pending: bool,
}

/// The cleaner and the durable segments at one moment (`Machine::clean_view`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanView {
    /// Bytes appended to the D1 and D2 segments in use.
    pub copy_bytes: u64,
    /// A sweep has its segment read and is not over.
    pub walking: bool,
    /// The sweep under way has asked for its segment a second time.
    pub rereading: bool,
    /// A checkpoint is under way.
    pub ckpt_running: bool,
    /// The `Sync` of the copies is in flight.
    pub copy_sync: bool,
    /// Checkpoints that took effect since the opening.
    pub checkpoints: u64,
    /// The checkpoint the machine takes to be in effect: its first segment, as
    /// its superblock names it.
    pub ckpt_first_seg: Option<u32>,
    /// The LSN mark of that checkpoint, as replay uses it.
    pub ckpt_lsn: u64,
    /// Every D0, D1 and D2 segment in use.
    pub durable: Vec<DurableSeg>,
}

/// What the control layer runs; both the real shard and the toy store implement it.
pub trait Machine {
    /// Processes one event, appending the resulting actions to `out`.
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>);
    /// Processes a batch of events in order, appending the resulting actions
    /// to `out`. Must produce the exact same actions, ordering and state as
    /// calling [`Machine::handle`] on each event in turn; implementations may
    /// issue non-binding prefetch hints before executing the batch.
    fn handle_batch(&mut self, now: Time, events: &mut Vec<Event>, out: &mut Vec<Action>) {
        for ev in events.drain(..) {
            self.handle(now, ev, out);
        }
    }
    /// Advances background work, appending the resulting actions to `out`.
    fn tick(&mut self, now: Time, out: &mut Vec<Action>);
    /// Checks the structural invariants; an error starts with the invariant id,
    /// for example `INV-7: ...`.
    fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String>;
    /// Light version of `check_invariants`: reads no value and computes no
    /// record CRC (`docs/sim.md` section 6.4). Its errors have the same form.
    fn check_quick(&self, disk: &dyn DiskView) -> Result<(), String> {
        self.check_invariants(disk)
    }
    /// Current lifecycle stage.
    fn phase(&self) -> Phase;
    /// What a simulator watches of the cleaner and of the durable segments: to
    /// aim its crashes at the steps of the sweep (`docs/sim.md` section 4) and
    /// to check what of INV-12 takes two states. Changes nothing.
    fn clean_view(&self) -> CleanView {
        CleanView::default()
    }
    /// INV-24 alone, cheap enough for a simulator to ask after every step: the
    /// state it forbids lasts only while a lock is held. A breach stays
    /// reported from then on.
    fn check_key_locks(&self) -> Result<(), String> {
        Ok(())
    }
    /// Whether both superblock copies carry the state of the opening once the
    /// machine is `Ready` (D-38): a simulator then checks the two.
    fn mirrors_superblock(&self) -> bool {
        false
    }
    /// Fault injection of a simulator: makes the `rec_live` estimate of one
    /// durable segment, chosen by `draw`, wrong. The store must stay correct.
    /// False when nothing was changed.
    fn skew_rec_live(&mut self, _draw: u64) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emberkv_buf::{AlignedBuf, ALIGN};
    use emberkv_hash::Crc32c;
    use std::rc::Rc;

    use crate::types::{Class, Time};

    fn digest_of(action: &Action) -> u32 {
        let mut h = Crc32c::new();
        action.digest(&mut h);
        h.finish()
    }

    /// A one-block buffer whose byte `i` is `(i as u8) ^ salt`.
    fn patterned(salt: u8) -> AlignedBuf {
        let mut buf = AlignedBuf::zeroed(ALIGN).expect("ALIGN is a valid length");
        for (i, b) in buf.as_mut_slice().iter_mut().enumerate() {
            *b = (i as u8) ^ salt;
        }
        buf
    }

    fn sample_actions() -> Vec<Action> {
        vec![
            Action::Reply {
                conn: 7,
                req_id: 9,
                resp: Response::Value(b"value".to_vec()),
            },
            Action::Reply {
                conn: 7,
                req_id: 9,
                resp: Response::Stats("puts=1\n".to_string()),
            },
            Action::Reply {
                conn: 7,
                req_id: 9,
                resp: Response::NotFound,
            },
            Action::Read {
                io: IoId(1),
                offset: 4096,
                len: 8192,
            },
            Action::Write {
                io: IoId(2),
                offset: 8192,
                buf: IoBuf::Owned(patterned(0)),
            },
            Action::Write {
                io: IoId(3),
                offset: 8192,
                buf: IoBuf::Shared {
                    buf: Rc::new(patterned(1)),
                    start: 512,
                    len: 1024,
                },
            },
            Action::Sync { io: IoId(4) },
            Action::Trim {
                offset: 4096,
                len: 1 << 20,
            },
            Action::WakeAt { mono_ns: 1_000_000 },
            Action::Stopped,
            Action::Fatal {
                reason: "INV-7: broken".to_string(),
            },
        ]
    }

    // Criterion 1: identical actions give the same digest.
    #[test]
    fn identical_actions_give_same_digest() {
        for (a, b) in sample_actions().iter().zip(sample_actions().iter()) {
            assert_eq!(digest_of(a), digest_of(b), "{a:?}");
        }
    }

    // Criterion 1: one different byte in the buffer changes the digest.
    #[test]
    fn one_buffer_byte_changes_digest() {
        let base = patterned(0);
        let mut changed = base.clone();
        changed.as_mut_slice()[ALIGN - 1] ^= 1;
        let write = |buf: AlignedBuf| Action::Write {
            io: IoId(2),
            offset: 8192,
            buf: IoBuf::Owned(buf),
        };
        assert_ne!(digest_of(&write(base)), digest_of(&write(changed)));

        let shared = |buf: AlignedBuf| Action::Write {
            io: IoId(2),
            offset: 8192,
            buf: IoBuf::Shared {
                buf: Rc::new(buf),
                start: 512,
                len: 1024,
            },
        };
        let base = patterned(0);
        let mut changed = base.clone();
        changed.as_mut_slice()[512 + 1023] ^= 0x80;
        assert_ne!(digest_of(&shared(base)), digest_of(&shared(changed)));
    }

    // Criterion 1 (every field is fed): changing any single field changes the digest.
    #[test]
    fn every_field_changes_digest() {
        let pairs = [
            (
                Action::Reply {
                    conn: 1,
                    req_id: 2,
                    resp: Response::Ok,
                },
                Action::Reply {
                    conn: 3,
                    req_id: 2,
                    resp: Response::Ok,
                },
            ),
            (
                Action::Reply {
                    conn: 1,
                    req_id: 2,
                    resp: Response::Ok,
                },
                Action::Reply {
                    conn: 1,
                    req_id: 4,
                    resp: Response::Ok,
                },
            ),
            (
                Action::Reply {
                    conn: 1,
                    req_id: 2,
                    resp: Response::ErrFull,
                },
                Action::Reply {
                    conn: 1,
                    req_id: 2,
                    resp: Response::ErrTooLarge,
                },
            ),
            (
                Action::Reply {
                    conn: 1,
                    req_id: 2,
                    resp: Response::Value(b"a".to_vec()),
                },
                Action::Reply {
                    conn: 1,
                    req_id: 2,
                    resp: Response::Value(b"b".to_vec()),
                },
            ),
            (
                Action::Reply {
                    conn: 1,
                    req_id: 2,
                    resp: Response::Value(b"x".to_vec()),
                },
                Action::Reply {
                    conn: 1,
                    req_id: 2,
                    resp: Response::Stats("x".to_string()),
                },
            ),
            (
                Action::Read {
                    io: IoId(1),
                    offset: 0,
                    len: 4096,
                },
                Action::Read {
                    io: IoId(2),
                    offset: 0,
                    len: 4096,
                },
            ),
            (
                Action::Read {
                    io: IoId(1),
                    offset: 0,
                    len: 4096,
                },
                Action::Read {
                    io: IoId(1),
                    offset: 4096,
                    len: 4096,
                },
            ),
            (
                Action::Read {
                    io: IoId(1),
                    offset: 0,
                    len: 4096,
                },
                Action::Read {
                    io: IoId(1),
                    offset: 0,
                    len: 8192,
                },
            ),
            (
                Action::Write {
                    io: IoId(1),
                    offset: 0,
                    buf: IoBuf::Owned(patterned(0)),
                },
                Action::Write {
                    io: IoId(2),
                    offset: 0,
                    buf: IoBuf::Owned(patterned(0)),
                },
            ),
            (
                Action::Write {
                    io: IoId(1),
                    offset: 0,
                    buf: IoBuf::Owned(patterned(0)),
                },
                Action::Write {
                    io: IoId(1),
                    offset: 4096,
                    buf: IoBuf::Owned(patterned(0)),
                },
            ),
            (Action::Sync { io: IoId(1) }, Action::Sync { io: IoId(2) }),
            (
                Action::Trim {
                    offset: 0,
                    len: 4096,
                },
                Action::Trim {
                    offset: 4096,
                    len: 4096,
                },
            ),
            (
                Action::Trim {
                    offset: 0,
                    len: 4096,
                },
                Action::Trim {
                    offset: 0,
                    len: 8192,
                },
            ),
            (Action::WakeAt { mono_ns: 1 }, Action::WakeAt { mono_ns: 2 }),
            (
                Action::Fatal {
                    reason: "a".to_string(),
                },
                Action::Fatal {
                    reason: "b".to_string(),
                },
            ),
            (Action::Stopped, Action::Sync { io: IoId(0) }),
        ];
        for (a, b) in &pairs {
            assert_ne!(digest_of(a), digest_of(b), "{a:?} vs {b:?}");
        }
    }

    // Criterion 1: the actions of a sequence are framed, so moving bytes from one
    // variable-length field to the next changes the running digest.
    #[test]
    fn variable_length_fields_are_framed() {
        let run = |actions: &[Action]| {
            let mut h = Crc32c::new();
            for a in actions {
                a.digest(&mut h);
            }
            h.finish()
        };
        let split_ab = [
            Action::Fatal {
                reason: "ab".to_string(),
            },
            Action::Fatal {
                reason: String::new(),
            },
        ];
        let split_a_b = [
            Action::Fatal {
                reason: "a".to_string(),
            },
            Action::Fatal {
                reason: "b".to_string(),
            },
        ];
        assert_ne!(run(&split_ab), run(&split_a_b));
    }

    // Criterion 2: a shared buffer feeds exactly [start, start + len).
    #[test]
    fn shared_buffer_feeds_only_its_window() {
        let start = 512usize;
        let len = 1024usize;
        let shared = |buf: AlignedBuf| Action::Write {
            io: IoId(5),
            offset: 4096,
            buf: IoBuf::Shared {
                buf: Rc::new(buf),
                start: start as u32,
                len: len as u32,
            },
        };
        let base = patterned(0);
        let base_digest = digest_of(&shared(base.clone()));

        // Bytes just outside the window, on both sides, do not count.
        let mut outside = base.clone();
        outside.as_mut_slice()[start - 1] ^= 0xFF;
        outside.as_mut_slice()[start + len] ^= 0xFF;
        outside.as_mut_slice()[0] ^= 0xFF;
        outside.as_mut_slice()[ALIGN - 1] ^= 0xFF;
        assert_eq!(digest_of(&shared(outside)), base_digest);

        // The first and the last byte of the window do count.
        for i in [start, start + len - 1] {
            let mut inside = base.clone();
            inside.as_mut_slice()[i] ^= 0xFF;
            assert_ne!(digest_of(&shared(inside)), base_digest, "byte {i}");
        }

        // The window gives the same digest as an owned buffer holding exactly
        // those bytes would: the digest sees the bytes written, not how they are held.
        let mut h = Crc32c::new();
        Action::Write {
            io: IoId(5),
            offset: 4096,
            buf: IoBuf::Shared {
                buf: Rc::new(patterned(0)),
                start: 0,
                len: ALIGN as u32,
            },
        }
        .digest(&mut h);
        assert_eq!(
            h.finish(),
            digest_of(&Action::Write {
                io: IoId(5),
                offset: 4096,
                buf: IoBuf::Owned(patterned(0)),
            })
        );
    }

    // Criterion 5: the text of a request or reply is short and shows the first
    // bytes, whatever the size of the key and value.
    #[test]
    fn debug_text_is_short() {
        const LIMIT: usize = 300;
        let value: Vec<u8> = (0..emberkv_hash::VAL_MAX).map(|i| i as u8 ^ 0xA5).collect();
        let head: String = value[..8].iter().map(|b| format!("{b:02x}")).collect();
        let put = Event::Request {
            conn: u64::MAX,
            req_id: u32::MAX,
            op: Op::Put {
                class: Class::Durable,
                key: vec![0xEE; emberkv_hash::KEY_MAX],
                value: value.clone(),
                ttl_s: u32::MAX,
            },
        };
        let text = format!("{put:?}");
        assert!(text.len() < LIMIT, "{} chars: {text}", text.len());
        assert!(text.contains(&head), "{text}");
        assert!(
            text.contains("len: 255") && text.contains("len: 8192"),
            "{text}"
        );

        let reply = |resp| Action::Reply {
            conn: u64::MAX,
            req_id: u32::MAX,
            resp,
        };
        let text = format!("{:?}", reply(Response::Value(value)));
        assert!(text.len() < LIMIT, "{} chars: {text}", text.len());
        assert!(text.contains(&head), "{text}");

        // STATS text shows only its length.
        let text = format!("{:?}", reply(Response::Stats("puts=1\n".repeat(1000))));
        assert!(text.len() < LIMIT && text.contains("len: 7000"), "{text}");
        assert!(!text.contains("puts"), "{text}");
        // A long Fatal reason is cut, a short one is shown whole.
        let fatal = |reason: &str| {
            let reason = reason.to_string();
            format!("{:?}", Action::Fatal { reason })
        };
        for long in ["r".repeat(400), "\u{1}".repeat(100), "é".repeat(400)] {
            let text = fatal(&long);
            assert!(text.chars().count() < LIMIT, "{text}");
            assert!(text.contains(&format!("({} bytes)", long.len())), "{text}");
        }
        assert_eq!(fatal("bad \"x\""), r#"Fatal { reason: "bad \"x\"" }"#);
        // A short key is shown whole.
        let get = Op::Get {
            class: Class::Cache,
            key: vec![1, 2],
        };
        assert_eq!(
            format!("{get:?}"),
            "Get { class: Cache, key: { len: 2, head: 0102 } }"
        );
    }

    // The hand-written text names every reply and action correctly.
    #[test]
    fn debug_text_names_every_variant() {
        let replies = [
            (Response::Ok, "Ok"),
            (Response::Value(vec![1]), "Value({ len: 1, head: 01 })"),
            (Response::NotFound, "NotFound"),
            (Response::Stats("ab".to_string()), "Stats({ len: 2 })"),
            (Response::ErrFull, "ErrFull"),
            (Response::ErrTooLarge, "ErrTooLarge"),
            (Response::ErrBadRequest, "ErrBadRequest"),
            (Response::ErrWrongShard, "ErrWrongShard"),
            (Response::ErrCorrupt, "ErrCorrupt"),
            (Response::ErrShuttingDown, "ErrShuttingDown"),
            (Response::ErrNotReady, "ErrNotReady"),
        ];
        for (resp, want) in replies {
            assert_eq!(format!("{resp:?}"), want);
        }
        let actions = [
            (
                Action::Reply {
                    conn: 1,
                    req_id: 2,
                    resp: Response::Ok,
                },
                "Reply { conn: 1, req_id: 2, resp: Ok }",
            ),
            (
                Action::Read {
                    io: IoId(1),
                    offset: 2,
                    len: 3,
                },
                "Read { io: IoId(1), offset: 2, len: 3 }",
            ),
            (Action::Sync { io: IoId(4) }, "Sync { io: IoId(4) }"),
            (
                Action::Trim { offset: 5, len: 6 },
                "Trim { offset: 5, len: 6 }",
            ),
            (Action::WakeAt { mono_ns: 7 }, "WakeAt { mono_ns: 7 }"),
            (Action::Stopped, "Stopped"),
        ];
        for (action, want) in actions {
            assert_eq!(format!("{action:?}"), want);
        }
        let write = Action::Write {
            io: IoId(1),
            offset: 2,
            buf: IoBuf::Owned(patterned(0)),
        };
        let text = format!("{write:?}");
        assert!(
            text.starts_with("Write { io: IoId(1), offset: 2, buf: Owned("),
            "{text}"
        );
    }

    // Criterion 3: every public type has a one-line doc comment. The module also
    // denies `missing_docs`, so the compiler enforces it for fields and variants too.
    #[test]
    fn every_public_type_has_a_doc_line() {
        let src = include_str!("api.rs");
        let lines: Vec<&str> = src.lines().collect();
        let mut seen = 0;
        for (i, line) in lines.iter().enumerate() {
            let t = line.trim_start();
            let is_type = ["pub struct ", "pub enum ", "pub trait ", "pub type "]
                .iter()
                .any(|p| t.starts_with(p));
            if !is_type {
                continue;
            }
            seen += 1;
            let doc = lines[..i]
                .iter()
                .rev()
                .map(|l| l.trim_start())
                .find(|l| !l.starts_with("#["));
            assert!(
                doc.is_some_and(|l| l.starts_with("/// ") && l.len() > "/// ".len()),
                "no doc line above: {t}"
            );
        }
        // Op, Event, Action, IoBuf, IoId, IoError, Phase, ShardConfig, DiskView,
        // Machine, Response, DurableSeg, CleanView.
        assert_eq!(seen, 13);
    }

    /// Fake disk: one flat byte image, stable up to `stable_end`.
    struct FakeDisk {
        bytes: Vec<u8>,
        stable_end: u64,
    }

    impl DiskView for FakeDisk {
        fn read_at(&self, offset: u64, len: usize) -> Vec<u8> {
            let start = usize::try_from(offset).expect("small test offset");
            self.bytes[start..start + len].to_vec()
        }

        fn is_stable(&self, offset: u64, len: usize) -> bool {
            offset + len as u64 <= self.stable_end
        }
    }

    /// Fake machine: answers every request with `Ok`, stops on `Shutdown`.
    struct FakeMachine {
        phase: Phase,
        ticks: u32,
    }

    impl Machine for FakeMachine {
        fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
            match ev {
                Event::Request { conn, req_id, .. } => out.push(Action::Reply {
                    conn,
                    req_id,
                    resp: Response::Ok,
                }),
                Event::Shutdown => {
                    self.phase = Phase::Stopped;
                    out.push(Action::Stopped);
                }
                _ => {}
            }
        }

        fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
            self.ticks += 1;
            out.push(Action::WakeAt {
                mono_ns: now.mono_ns + 1,
            });
        }

        fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String> {
            if disk.is_stable(0, 4) && disk.read_at(0, 4) == b"EMBR" {
                Ok(())
            } else {
                Err("INV-19: bad magic".to_string())
            }
        }

        fn phase(&self) -> Phase {
            self.phase
        }
    }

    fn drive(m: &mut dyn Machine, now: Time, ev: Event) -> Vec<Action> {
        let mut out = Vec::new();
        m.handle(now, ev, &mut out);
        m.tick(now, &mut out);
        out
    }

    fn observe(m: &dyn Machine, disk: &dyn DiskView) -> (Phase, Result<(), String>) {
        (m.phase(), m.check_invariants(disk))
    }

    // Criterion 4: fakes of Machine and DiskView work through trait objects.
    #[test]
    fn fakes_work_through_trait_objects() {
        let now = Time {
            mono_ns: 10,
            wall_s: 20,
        };
        let mut machine = FakeMachine {
            phase: Phase::Ready,
            ticks: 0,
        };
        let mut bytes = b"EMBR".to_vec();
        bytes.resize(ALIGN, 0);
        let good = FakeDisk {
            bytes: bytes.clone(),
            stable_end: ALIGN as u64,
        };
        let unstable = FakeDisk {
            bytes,
            stable_end: 0,
        };

        let out = drive(
            &mut machine,
            now,
            Event::Request {
                conn: 1,
                req_id: 2,
                op: Op::Get {
                    class: Class::Cache,
                    key: b"k".to_vec(),
                },
            },
        );
        assert_eq!(out.len(), 2);
        assert!(matches!(
            &out[0],
            Action::Reply {
                conn: 1,
                req_id: 2,
                resp: Response::Ok
            }
        ));
        assert!(matches!(out[1], Action::WakeAt { mono_ns: 11 }));

        assert_eq!(observe(&machine, &good), (Phase::Ready, Ok(())));
        let (_, bad) = observe(&machine, &unstable);
        assert!(bad.is_err_and(|e| e.starts_with("INV-19: ")));

        let out = drive(&mut machine, now, Event::Shutdown);
        assert!(matches!(out[0], Action::Stopped));
        assert_eq!(machine.phase(), Phase::Stopped);
        assert_eq!(machine.ticks, 2);

        let machines: Vec<Box<dyn Machine>> = vec![Box::new(machine)];
        assert_eq!(machines[0].phase(), Phase::Stopped);
    }
}
