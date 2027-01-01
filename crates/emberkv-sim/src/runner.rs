//! Runner: the simulator loop of `docs/sim.md` section 2, with crashes and
//! reopening (sections 4 and 6.2).
//!
//! The runner owns a `SimDisk` sized by the scenario, a `Checker` with
//! its `check_every`, and a `Workload`. From `Rng::new(seed)` it forks, in this
//! order, the child streams of the workload, of the disk latencies, of the
//! injected faults and of the read faults. Each step takes the earliest event, feeds it to the
//! machine, calls `tick`, digests and carries out the emitted actions, then
//! calls `Checker::after_step` and, with the scenario's chances, crashes the
//! machine or moves `wall_s` forward.
//!
//! A crash (while the workload runs): `Checker::check_now`, `SimDisk::crash`
//! with the scenario's `CrashProfile`, the machine and every queued event are
//! dropped, `Checker::on_crash` and `Workload::reset_conns`. The next step
//! opens a new machine with the opening function; only its I/O and `WakeAt`
//! events are processed until it is `Ready` (a `Fatal` meanwhile, nothing
//! left to process, or `OPEN_STEPS` steps without `Ready`, is INV-19). Then
//! `Checker::check_now`, and a GET of every key of both classes on the
//! runner's own connection `OBSERVER_CONN`, one GET per step; each reply goes
//! to `Checker::observe_after_restart`, and the workload goes on once every
//! GET is answered (nothing left to process before that is INV-22). Since
//! every step may end in a crash, a crash may also come while reopening,
//! right after the check at `Ready`, or between the GETs: it starts over.
//!
//! A scenario with `ckpt` (stage 6) also shuts the machine down gracefully: the
//! runner sends no new request, delivers `Event::Shutdown` and runs in `Mode::Stopping`
//! until `Action::Stopped`; then `SimDisk::crash` drops what no `Sync` covers,
//! `Checker::on_clean_restart`, and a new machine is opened (section 6.3 of `sim.md`).
//! It also aims planned crashes at the steps of a checkpoint (`CkptPoint`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use emberkv_buf::AlignedBuf;
use emberkv_core::api::{
    Action, CleanView, DiskView, Event, IoBuf, IoError, IoId, Machine, Op, Phase, Response,
};
use emberkv_core::consts::{BLOCK, SB_SIZE, SEG_BASE, SEG_HDR, SEG_SIZE};
use emberkv_core::record::{self, decode_seg_header, RecordCrc, SegHeader};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{decode_superblock_at, format, FormatConfig, Superblock};
use emberkv_core::types::{Class, SegId, Stream, Time};
use emberkv_hash::Crc32c;

use crate::checker::Checker;
use crate::disk::{CrashProfile, SimDisk, SyncToken, WriteToken};
use crate::inv12::Inv12Watch;
use crate::model::{Model, ModelConfig, Violation, INV_22, INV_IDS};
use crate::queue::EventQueue;
use crate::rng::Rng;
use crate::scenario::{CkptModes, DurableModes, MachineKind, Scenario};
use crate::toy::{ToyConfig, ToyStore};
use crate::workload::{WorkItem, Workload};

/// Label of a run that failed because the machine emitted `Fatal` outside a reopen.
pub const FATAL: &str = "FATAL";
/// Label of a run that failed on a misaligned or out-of-file I/O.
pub const IO: &str = "IO";
/// Label of a run in which the machine was sent `Shutdown` and never emitted `Stopped`
/// although no reply was missing (`docs/sim.md` section 7). With replies missing it is INV-22.
pub const SHUTDOWN: &str = "SHUTDOWN";
/// Label of a run in which the machine panicked (caught by the command line, T-1.10).
pub const PANIC: &str = "PANIC";
/// Events kept in the trace of a failure.
pub const TRACE_LEN: usize = 50;
/// `wall_s` at `mono_ns == 0`, before any jump.
pub const WALL_BASE_S: u32 = 1_700_000_000;
/// Connection of the runner's own GETs after a reopen. The workload never
/// uses it: its connections start at 1.
pub const OBSERVER_CONN: u64 = 0;

const NS_PER_S: u64 = 1_000_000_000;
const INV_10: &str = INV_IDS[9];
const INV_13: &str = INV_IDS[12];
const INV_12: &str = "INV-12";
const INV_24: &str = "INV-24";
const INV_19: &str = INV_IDS[18];
/// First byte of the second superblock, and the size of each.
const SB_COPIES: [u64; 2] = [0, SB_SIZE];
/// Mixed into the seed for the stream that decides on a small store.
const SMALL_SSD_MIX: u64 = 0x5353_4453_4D41_4C4C;
/// Mixed into the seed for the stream that decides on a seed of mostly durable commands.
const HEAVY_MIX: u64 = 0x4845_4156_5944_5552;
/// Mixed into the seed for the generator of `sb_fault`.
const SB_MIX: u64 = 0x5b5b_0d38_c0de_4d38;
/// Bytes of the store id.
const STORE_ID_LEN: usize = 16;
/// Percentages are out of this.
const PCT: u32 = 100;
/// The last tenth of the steps of a seed holds no planned crash.
const PLAN_TAIL_DIV: u64 = 10;
/// A straddling batch crashes after at most this many steps, fewer if its `SyncDone` comes first.
const STRADDLE_SLACK: u64 = 4;
/// Unanswered requests listed in an INV-22 detail.
const UNANSWERED_SHOWN: usize = 8;
/// Steps one opening may take before it is INV-19, whatever the scenario's
/// steps: the reply budget at the end of a run does not cut a reopen short.
/// The toy store opens on its largest log in under 100 steps.
pub const OPEN_STEPS: u64 = 100_000;

/// A failed run.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub seed: u64,
    pub scenario: String,
    /// Step being processed when the failure was found; 0 while opening.
    pub step: u64,
    /// Invariant id, or one of the labels `FATAL`, `IO`, `PANIC`.
    pub violation: Violation,
    /// The last `TRACE_LEN` events as text, oldest first; each under 300 characters.
    pub trace: Vec<String>,
}

/// What the crashes of a run did (T-3.5): counted by the runner, so that a
/// scenario can be measured for the cases it is meant to reach (`docs/stages/stage-3.md`,
/// "Risks"). Counts of one run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunStats {
    /// Crashes, of any kind.
    pub crashes: u32,
    /// Crashes with at least one commit `Write` submitted and not completed.
    pub crash_write_in_flight: u32,
    /// Crashes with at least one `Write` of a cache segment submitted and not completed.
    pub crash_cache_write_in_flight: u32,
    /// Crashes with a commit `Sync` submitted and not completed.
    pub crash_sync_in_flight: u32,
    /// Crashes while the machine was opening or the runner was observing.
    pub crash_while_opening: u32,
    /// Crashes that tore a pending write (a prefix, or with holes).
    pub crash_torn: u32,
    /// Commit batches with `Write`s to two or more segments.
    pub straddling_batches: u32,
    /// Crashes the straddling-batch mode caused.
    pub straddle_crashes: u32,
    /// Crashes the double crash mode caused (the second crash).
    pub double_crashes: u32,
    /// Times the machine was opened again after a crash or a clean shutdown.
    pub reopens: u32,
    /// `Read`s submitted while the machine was `Booting`.
    pub reads_booting: u32,
    /// `Read`s submitted while the machine was `Ready`.
    pub reads_ready: u32,
    /// `Read`s made to fail by `read_flip`, and by `read_err`.
    pub read_flips: u32,
    /// See `read_flips`.
    pub read_errs: u32,
    /// Of those, the ones submitted while `Booting`.
    pub read_faults_booting: u32,
    /// Of those, the ones submitted while `Ready`.
    pub read_faults_ready: u32,
    /// `Read`s given the slow latency range.
    pub read_slows: u32,
    /// Checkpoints that took effect (the `SyncDone` of their superblock), seen outside `Mode::Opening`.
    pub checkpoints: u32,
    /// Of those, the ones that wrote more than one CKPT segment.
    pub checkpoints_multi: u32,
    /// Graceful shutdowns that ended in `Stopped`.
    pub shutdowns: u32,
    /// Times the machine was `Ready` again after a graceful shutdown, from a warm or a cold start.
    pub clean_reopens: u32,
    /// Crashes by `CkptPoint`, indexed by `CkptPoint::index`.
    pub crash_at: [u32; CKPT_POINTS],
    /// Crashes while the machine was `Stopping`.
    pub crash_in_stopping: u32,
    /// Crashes within `warm_crash_window` steps after a clean reopen was `Ready`. Whether that
    /// start was warm is not visible here; `stage6_runner.rs` counts it on the real shard.
    pub crash_after_warm: u32,
    /// Cache keys found (a value, not `NOT_FOUND`) by the observation after a clean reopen.
    pub cache_found_after_clean: u32,
    /// Crashes (planned or interrupting a shutdown) that were aimed at a `CkptPoint`.
    pub aimed_crashes: u32,
    /// Of those, the ones that struck away from their point, including plans
    /// that struck at the end of the run or were replaced by another crash.
    pub aims_missed: u32,
    /// The sweep; all 0 in a scenario without `sweep`.
    pub sweep: SweepHits,
}

/// Where a crash aimed at the cleaner strikes (`docs/architecture.md` section
/// 14.3 and the wait for the next checkpoint). The runner derives the points from
/// the machine's actions and `Machine::clean_view`; several can hold at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SweepPoint {
    /// The read of a whole durable segment is in flight: nothing of it is swept.
    ReadInFlight,
    /// That read completed a moment ago: the walk begins.
    ReadDone,
    /// Bytes were appended to D1 or D2 a moment ago: copying, slots repointed.
    Copying,
    /// A `Write` of D1 or D2 is in flight.
    CopyWrite,
    /// A `Write` of D1 or D2 completed that no `Sync` has covered.
    CopyUnsynced,
    /// The `Sync` of the copies is in flight.
    CopySync,
    /// A segment became `PendingFree` a moment ago.
    SweepEnd,
    /// Segments wait in `PendingFree` and no checkpoint is under way.
    SweptBeforeCkpt,
    /// Segments wait in `PendingFree` while a checkpoint is under way.
    CkptWithPending,
}

impl SweepPoint {
    /// Every point, in order.
    pub const ALL: [SweepPoint; SWEEP_POINTS] = [
        SweepPoint::ReadInFlight,
        SweepPoint::ReadDone,
        SweepPoint::Copying,
        SweepPoint::CopyWrite,
        SweepPoint::CopyUnsynced,
        SweepPoint::CopySync,
        SweepPoint::SweepEnd,
        SweepPoint::SweptBeforeCkpt,
        SweepPoint::CkptWithPending,
    ];

    /// Index in `SweepHits::reached` and `SweepHits::crashed`.
    pub fn index(self) -> usize {
        self as usize
    }

    /// Name in the summary of the command line.
    pub fn name(self) -> &'static str {
        match self {
            SweepPoint::ReadInFlight => "read-in-flight",
            SweepPoint::ReadDone => "read-done",
            SweepPoint::Copying => "copying",
            SweepPoint::CopyWrite => "copy-write",
            SweepPoint::CopyUnsynced => "copy-unsynced",
            SweepPoint::CopySync => "copy-sync",
            SweepPoint::SweepEnd => "sweep-end",
            SweepPoint::SweptBeforeCkpt => "swept-before-ckpt",
            SweepPoint::CkptWithPending => "ckpt-with-pending",
        }
    }
}

/// Number of `SweepPoint`s.
pub const SWEEP_POINTS: usize = 9;
/// Steps the points that last "a moment" hold, the step they start in included.
const SWEEP_MOMENT_STEPS: u32 = 3;
/// Numbers of a `SweepHits` as a list.
pub const SWEEP_HITS_LEN: usize = 2 * SWEEP_POINTS + 8;

/// How often a run, or several summed, came to each `SweepPoint` and crashed there.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweepHits {
    /// Runs of a scenario with `sweep`.
    pub seeds: u64,
    /// Times each point began to hold.
    pub reached: [u64; SWEEP_POINTS],
    /// Crashes that struck while each point held.
    pub crashed: [u64; SWEEP_POINTS],
    /// Crashes aimed at a point.
    pub aimed: u64,
    /// Of those, the ones that struck away from their point.
    pub missed: u64,
    /// Crashes forced when the read of a sweep was submitted.
    pub forced: u64,
    /// Times `rec_live` of a segment was set to 0.
    pub skews: u64,
    /// Durable PUTs answered `ERR_FULL`.
    pub full_puts: u64,
    /// Segments the sweep was seen to finish (`PendingFree` grew).
    pub swept: u64,
    /// Swept segments seen to be given back (`PendingFree` shrank).
    pub returned: u64,
}

impl SweepHits {
    /// The numbers in a fixed order, for the worker protocol.
    pub fn to_list(self) -> [u64; SWEEP_HITS_LEN] {
        let mut out = [0; SWEEP_HITS_LEN];
        let head = [
            self.seeds,
            self.aimed,
            self.missed,
            self.forced,
            self.skews,
            self.full_puts,
            self.swept,
            self.returned,
        ];
        let all = head.into_iter().chain(self.reached).chain(self.crashed);
        for (to, from) in out.iter_mut().zip(all) {
            *to = from;
        }
        out
    }

    /// The inverse of `to_list`.
    pub fn from_list(list: [u64; SWEEP_HITS_LEN]) -> SweepHits {
        let [seeds, aimed, missed, forced, skews, full_puts, swept, returned, ..] = list;
        let mut hits = SweepHits {
            seeds,
            aimed,
            missed,
            forced,
            skews,
            full_puts,
            swept,
            returned,
            ..SweepHits::default()
        };
        hits.reached.copy_from_slice(&list[8..8 + SWEEP_POINTS]);
        hits.crashed.copy_from_slice(&list[8 + SWEEP_POINTS..]);
        hits
    }

    /// Adds `other` to `self`.
    pub fn add(&mut self, other: SweepHits) {
        let (mut sum, more) = (self.to_list(), other.to_list());
        for (to, from) in sum.iter_mut().zip(more) {
            *to = to.saturating_add(from);
        }
        *self = SweepHits::from_list(sum);
    }
}

/// The cleaner as the runner sees it.
#[derive(Debug, Default)]
struct SweepTrack {
    /// Reads of whole durable segments in flight.
    reads: Vec<IoId>,
    /// `Write`s of D1 and D2 in flight.
    writes: Vec<IoId>,
    /// `Write`s of D1 and D2 that completed, and how many of them a `Sync`
    /// covers: any `Sync` of the file makes them durable.
    written: u64,
    synced: u64,
    /// `Sync`s in flight, each with `written` when it was submitted.
    syncs: Vec<(IoId, u64)>,
    /// `Machine::clean_view` of the last step.
    view: CleanView,
    /// False before the first view of this opening.
    seen: bool,
    /// Steps left of `ReadDone`, `Copying` and `SweepEnd`.
    read_left: u32,
    copied_left: u32,
    ended_left: u32,
    /// The points that held after the last step.
    held: [bool; SWEEP_POINTS],
    /// The durable segments, for INV-12.
    watch: Inv12Watch,
}

impl SweepTrack {
    /// `Inv12Watch::took_effect`.
    fn took_effect(&mut self, view: &CleanView) -> bool {
        self.watch.took_effect(view)
    }

    fn begin_step(&mut self) {
        self.read_left = self.read_left.saturating_sub(1);
        self.copied_left = self.copied_left.saturating_sub(1);
        self.ended_left = self.ended_left.saturating_sub(1);
    }

    fn on_read_done(&mut self, io: IoId) {
        if let Some(i) = self.reads.iter().position(|&r| r == io) {
            self.reads.swap_remove(i);
        }
    }

    fn on_write_done(&mut self, io: IoId) {
        if let Some(i) = self.writes.iter().position(|&w| w == io) {
            self.writes.swap_remove(i);
            self.written += 1;
        }
    }

    fn on_sync(&mut self, io: IoId) {
        if self.written > self.synced {
            self.syncs.push((io, self.written));
        }
    }

    fn on_sync_done(&mut self, io: IoId) {
        if let Some(i) = self.syncs.iter().position(|s| s.0 == io) {
            self.synced = self.synced.max(self.syncs.remove(i).1);
        }
    }

    /// Takes the view after a step. Returns the segments that became
    /// `PendingFree` and those that left it, or how INV-12 was broken.
    fn see(&mut self, view: CleanView) -> Result<(u64, u64), String> {
        let (swept, returned) = self.watch.see(&view)?;
        let mut moved = (0, 0);
        if self.seen {
            moved = (swept, returned);
            if swept > 0 {
                self.ended_left = SWEEP_MOMENT_STEPS;
            }
            if view.walking && !self.view.walking {
                self.read_left = SWEEP_MOMENT_STEPS;
            }
            if view.copy_bytes > self.view.copy_bytes {
                self.copied_left = SWEEP_MOMENT_STEPS;
            }
        }
        (self.view, self.seen) = (view, true);
        Ok(moved)
    }

    fn holds(&self, point: SweepPoint) -> bool {
        let pending = self.view.durable.iter().any(|d| d.pending);
        match point {
            SweepPoint::ReadInFlight => !self.reads.is_empty(),
            // Both are of a sweep that is not over.
            SweepPoint::ReadDone => self.view.walking && self.read_left > 0,
            SweepPoint::Copying => self.view.walking && self.copied_left > 0,
            SweepPoint::CopyWrite => !self.writes.is_empty(),
            SweepPoint::CopyUnsynced => self.written > self.synced,
            SweepPoint::CopySync => self.view.copy_sync,
            SweepPoint::SweepEnd => self.ended_left > 0,
            SweepPoint::SweptBeforeCkpt => pending && !self.view.ckpt_running,
            SweepPoint::CkptWithPending => pending && self.view.ckpt_running,
        }
    }
}

/// Counts of durable PUTs confirmed during one seed or summed over a run
/// (`docs/sim.md` section 7).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunCounts {
    /// Durable PUTs answered `OK`.
    pub durable_puts_ok: u64,
    /// Durable PUTs answered `OK` after the first reopen of the machine in the same seed.
    pub durable_puts_ok_after_reopen: u64,
    /// The sweep; all 0 in a scenario without `sweep`.
    pub sweep: SweepHits,
}

impl RunCounts {
    /// Adds `other` to `self`.
    pub fn add(&mut self, other: RunCounts) {
        self.durable_puts_ok = self.durable_puts_ok.saturating_add(other.durable_puts_ok);
        self.durable_puts_ok_after_reopen = self
            .durable_puts_ok_after_reopen
            .saturating_add(other.durable_puts_ok_after_reopen);
        self.sweep.add(other.sweep);
    }
}

/// Why a crash happens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CrashKind {
    /// A planned crash, or the scenario's `crash` chance.
    Planned,
    /// The straddling-batch mode.
    Straddle,
    /// The double crash mode.
    Double,
    /// A crash that interrupts a graceful shutdown.
    Shutdown,
}

/// The double crash mode after a crash of the straddling mode: a few durable
/// commands, confirmed, then a second crash.
#[derive(Debug, Clone, Copy)]
struct Double {
    /// Commands the workload still has to generate.
    to_schedule: u32,
    /// The last command has been taken from the queue.
    sent_all: bool,
}

/// What happens to a `Read`, decided when it is submitted (`docs/sim.md` section 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadFault {
    /// The buffer is what the disk holds.
    None,
    /// Bit `bit` of the buffer (counted from the first byte, low bit first) is flipped.
    Flip { bit: u64 },
    /// `ReadDone` carries `IoError::Os(EIO)`.
    Err,
}

/// `errno` of an I/O error.
const EIO: i32 = 5;

/// An event in the runner's queue.
enum Ev {
    Work(WorkItem),
    ReadDone {
        io: IoId,
        offset: u64,
        len: u32,
        fault: ReadFault,
    },
    WriteDone {
        io: IoId,
        token: WriteToken,
        /// Where the `Write` was, and how many bytes.
        offset: u64,
        len: u64,
        /// What the write was (`write_kind`).
        kind: WriteKind,
    },
    SyncDone {
        io: IoId,
        token: SyncToken,
    },
    /// A `WakeAt` deadline: only `tick` is called.
    Wake {
        at: u64,
    },
    /// Open a new machine after a crash.
    Reopen,
    /// Send the next GET of the observation after a reopen: the front of
    /// `unsent`, copied here for the trace.
    Observe {
        req_id: u32,
        class: Class,
        key: Vec<u8>,
    },
}

/// Leading bytes of a key or value kept in the trace.
const HEAD_LEN: usize = 16;

/// What the trace keeps of a key or value: its length and first bytes.
#[derive(Clone, Copy)]
struct Head {
    len: usize,
    bytes: [u8; HEAD_LEN],
}

impl Head {
    fn of(data: &[u8]) -> Head {
        let mut bytes = [0; HEAD_LEN];
        for (to, from) in bytes.iter_mut().zip(data) {
            *to = *from;
        }
        Head {
            len: data.len(),
            bytes,
        }
    }
}

impl fmt::Display for Head {
    /// The form `Op` uses in its `Debug`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{{ len: {}, head: ", self.len)?;
        for b in self.bytes.iter().take(self.len) {
            write!(f, "{b:02x}")?;
        }
        write!(f, " }}")
    }
}

/// What the trace keeps of an operation.
#[derive(Clone, Copy)]
enum SeenOp {
    Get(Class, Head),
    Put(Class, Head, Head, u32),
    Delete(Class, Head),
    Stats,
}

impl SeenOp {
    fn of(op: &Op) -> SeenOp {
        match op {
            Op::Get { class, key } => SeenOp::Get(*class, Head::of(key)),
            Op::Put {
                class,
                key,
                value,
                ttl_s,
            } => SeenOp::Put(*class, Head::of(key), Head::of(value), *ttl_s),
            Op::Delete { class, key } => SeenOp::Delete(*class, Head::of(key)),
            Op::Stats => SeenOp::Stats,
        }
    }
}

impl fmt::Display for SeenOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SeenOp::Get(class, key) => write!(f, "Get {{ class: {class:?}, key: {key} }}"),
            SeenOp::Put(class, key, value, ttl_s) => write!(
                f,
                "Put {{ class: {class:?}, key: {key}, value: {value}, ttl_s: {ttl_s} }}"
            ),
            SeenOp::Delete(class, key) => write!(f, "Delete {{ class: {class:?}, key: {key} }}"),
            SeenOp::Stats => f.write_str("Stats"),
        }
    }
}

/// What the trace keeps of an event; turned into text only when the run fails.
#[derive(Clone)]
enum Seen {
    Request {
        conn: u64,
        req_id: u32,
        op: SeenOp,
        bad: bool,
    },
    CloseConn {
        conn: u64,
    },
    ReadDone {
        io: IoId,
        offset: u64,
        len: u32,
        fault: ReadFault,
    },
    WriteDone {
        io: IoId,
    },
    SyncDone {
        io: IoId,
    },
    Wake {
        at: u64,
    },
    /// The machine crashed after this step.
    Crash,
    /// A new machine is opened after a crash or a clean shutdown.
    Reopen,
    /// `Event::Shutdown` was delivered.
    Shutdown,
    /// The machine stopped and the disk crashed: a clean shutdown is over.
    CleanStop,
}

impl fmt::Display for Seen {
    /// The `Debug` form of the event.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Seen::Request {
                conn,
                req_id,
                op,
                bad,
            } => write!(
                f,
                "Request {{ conn: {conn}, req_id: {req_id}, op: {op}, bad: {bad} }}"
            ),
            Seen::CloseConn { conn } => write!(f, "CloseConn {{ conn: {conn} }}"),
            Seen::ReadDone {
                io,
                offset,
                len,
                fault,
            } => {
                write!(f, "ReadDone {{ io: {io:?}, offset: {offset}, len: {len}")?;
                match fault {
                    ReadFault::None => {}
                    ReadFault::Flip { bit } => write!(f, ", fault: Flip {{ bit: {bit} }}")?,
                    ReadFault::Err => write!(f, ", fault: Err(EIO)")?,
                }
                write!(f, " }}")
            }
            Seen::WriteDone { io } => write!(f, "WriteDone {{ io: {io:?} }}"),
            Seen::SyncDone { io } => write!(f, "SyncDone {{ io: {io:?} }}"),
            Seen::Wake { at } => write!(f, "Wake {{ at: {at} }}"),
            Seen::Crash => write!(f, "Crash"),
            Seen::Reopen => write!(f, "Reopen"),
            Seen::Shutdown => write!(f, "Shutdown"),
            Seen::CleanStop => write!(f, "CleanStop"),
        }
    }
}

impl Ev {
    fn seen(&self) -> Seen {
        match self {
            Ev::Work(WorkItem::Request {
                conn,
                req_id,
                op,
                bad,
            }) => Seen::Request {
                conn: *conn,
                req_id: *req_id,
                op: SeenOp::of(op),
                bad: *bad,
            },
            Ev::Work(WorkItem::CloseConn { conn }) => Seen::CloseConn { conn: *conn },
            Ev::ReadDone {
                io,
                offset,
                len,
                fault,
            } => Seen::ReadDone {
                io: *io,
                offset: *offset,
                len: *len,
                fault: *fault,
            },
            Ev::WriteDone { io, .. } => Seen::WriteDone { io: *io },
            Ev::SyncDone { io, .. } => Seen::SyncDone { io: *io },
            Ev::Wake { at } => Seen::Wake { at: *at },
            Ev::Reopen => Seen::Reopen,
            Ev::Observe { req_id, class, key } => Seen::Request {
                conn: OBSERVER_CONN,
                req_id: *req_id,
                op: SeenOp::Get(*class, Head::of(key)),
                bad: false,
            },
        }
    }
}

/// Where the runner is with the current machine.
enum Mode {
    /// Waiting for the machine to be `Ready`; `reopen` after a crash.
    Opening { reopen: bool },
    /// Reopened and `Ready`: sending the GETs of every key on
    /// `OBSERVER_CONN`, one per step, and waiting for their replies.
    Observing {
        /// GETs not sent yet, in order; the next one gets `req_id` `next_id`
        /// and is queued as an `Observe` event.
        unsent: VecDeque<(Class, Vec<u8>)>,
        next_id: u32,
        /// GETs sent to the machine and not answered yet, by `req_id`.
        waiting: BTreeMap<u32, (Class, Vec<u8>)>,
    },
    /// Serving the workload.
    Running,
    /// `Shutdown` is sent; waiting for `Stopped`.
    Stopping,
}

/// The bytes a write action writes; `None` when a shared window does not fit its buffer.
pub(crate) fn io_bytes(buf: &IoBuf) -> Option<&[u8]> {
    match buf {
        IoBuf::Owned(b) => Some(b.as_slice()),
        IoBuf::Shared { buf, start, len } => {
            let first = usize::try_from(*start).ok()?;
            let end = first.checked_add(usize::try_from(*len).ok()?)?;
            buf.as_slice().get(first..end)
        }
    }
}

/// What a `Write` of the machine is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteKind {
    /// Below `SEG_BASE`.
    Superblock,
    /// A write of a commit batch: the default for a write into a segment.
    Commit,
    /// The write of a cache segment.
    Cache,
    /// A write of the checkpoint stream.
    Ckpt,
    /// A write of D1 or D2.
    Copy,
}

/// The kind of a `Write` from its offset and bytes alone: an offset below `SEG_BASE` is
/// a `Superblock`; at the start of a segment with a valid header the stream decides
/// (`C(_)` is `Cache`, `Ckpt` is `Ckpt`); anything else is a `Commit`. Replaces `is_cache_write`.
fn write_kind(offset: u64, bytes: &[u8]) -> WriteKind {
    let Some(at) = offset.checked_sub(SEG_BASE) else {
        return WriteKind::Superblock;
    };
    if !at.is_multiple_of(u64::from(SEG_SIZE)) {
        return WriteKind::Commit;
    }
    match decode_seg_header(bytes) {
        Ok(h) if matches!(h.stream, Stream::C(_)) => WriteKind::Cache,
        Ok(h) if h.stream == Stream::Ckpt => WriteKind::Ckpt,
        _ => WriteKind::Commit,
    }
}

/// Where an aimed crash strikes (`docs/stages/stage-6.md`, "Life of a checkpoint"). The
/// runner derives the point from the actions and completions of the CKPT stream and of
/// the superblock outside `Mode::Opening`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CkptPoint {
    /// A checkpoint is under way and none of its I/O is in flight: the copying goes on.
    BetweenWrites,
    /// A CKPT `Write` is in flight and its `Sync` is not emitted yet.
    BeforeSync,
    /// The CKPT `Sync` is in flight.
    SyncInFlight,
    /// The step in which the CKPT `Sync` completed: the superblock `Write` was just emitted.
    AfterSync,
    /// The superblock `Write` is in flight.
    SbWriteInFlight,
    /// The superblock `Sync` is in flight.
    SbSyncInFlight,
    /// The checkpoint took effect a moment ago (`AFTER_EFFECT_STEPS` steps).
    AfterEffect,
}

impl CkptPoint {
    /// Every point, in order.
    pub const ALL: [CkptPoint; CKPT_POINTS] = [
        CkptPoint::BetweenWrites,
        CkptPoint::BeforeSync,
        CkptPoint::SyncInFlight,
        CkptPoint::AfterSync,
        CkptPoint::SbWriteInFlight,
        CkptPoint::SbSyncInFlight,
        CkptPoint::AfterEffect,
    ];

    /// Index in `RunStats::crash_at`.
    pub fn index(self) -> usize {
        self as usize
    }
}

/// Number of `CkptPoint`s.
pub const CKPT_POINTS: usize = 7;
/// Steps `CkptPoint::AfterEffect` lasts, the step of the superblock `SyncDone` included.
const AFTER_EFFECT_STEPS: u32 = 3;
/// The crash that interrupts a shutdown comes `1 + below(span)` steps after `Shutdown`, with
/// `span = 2^k`, `k` drawn from `1..=STOP_CRASH_BITS`: every length a shutdown can have gets
/// crashes, short and long ones alike (2 to 4096 steps). The span never goes past the steps
/// the workload has left.
const STOP_CRASH_BITS: u64 = 12;

/// The checkpoint as the runner sees it, from what happens outside `Mode::Opening`.
#[derive(Debug, Default)]
struct CkptTrack {
    /// From the first CKPT `Write` to the `SyncDone` of the second superblock copy.
    active: bool,
    /// The first superblock copy of this checkpoint is durable (D-38).
    mirroring: bool,
    /// I/O of the checkpoint in flight: `Write`s of kind `Ckpt` and `Superblock`.
    writes: Vec<(IoId, WriteKind)>,
    /// `Sync`s of the checkpoint in flight, with the kind of the `Write` whose
    /// completion made the machine emit them.
    syncs: Vec<(IoId, WriteKind)>,
    /// Segments of CKPT written by this checkpoint.
    segs: BTreeSet<u64>,
    /// The step in which the CKPT `Sync` completed.
    just_synced: bool,
    /// Steps `AfterEffect` still holds.
    effect_left: u32,
}

/// What the end of a checkpoint's `Sync` was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncEnd {
    /// Not a `Sync` of the checkpoint.
    Other,
    /// The CKPT `Sync`.
    Ckpt,
    /// The second superblock `Sync`: the checkpoint took effect; it wrote this many CKPT segments.
    Effect { segs: usize },
}

impl CkptTrack {
    /// Called at the start of every step.
    fn begin_step(&mut self) {
        self.just_synced = false;
        self.effect_left = self.effect_left.saturating_sub(1);
    }

    /// A `Write` submitted outside `Mode::Opening`.
    fn on_write(&mut self, io: IoId, kind: WriteKind, seg: Option<u64>) {
        match kind {
            WriteKind::Ckpt => {
                self.active = true;
                self.effect_left = 0;
                self.segs.extend(seg);
                self.writes.push((io, kind));
            }
            WriteKind::Superblock => self.writes.push((io, kind)),
            WriteKind::Commit | WriteKind::Cache | WriteKind::Copy => {}
        }
    }

    /// A `Sync` emitted; `cause` is the kind of the `Write` whose `WriteDone` was
    /// being handled, if any.
    fn on_sync(&mut self, io: IoId, cause: Option<WriteKind>) {
        if let Some(kind) = cause {
            self.syncs.push((io, kind));
        }
    }

    /// A `WriteDone`; the kind of the checkpoint's `Write` it ends, if it is one.
    fn on_write_done(&mut self, io: IoId) -> Option<WriteKind> {
        let i = self.writes.iter().position(|w| w.0 == io)?;
        Some(self.writes.remove(i).1)
    }

    /// A `SyncDone`.
    fn on_sync_done(&mut self, io: IoId) -> SyncEnd {
        let Some(i) = self.syncs.iter().position(|s| s.0 == io) else {
            return SyncEnd::Other;
        };
        match self.syncs.remove(i).1 {
            WriteKind::Ckpt => {
                self.just_synced = true;
                SyncEnd::Ckpt
            }
            _ if !self.mirroring => {
                self.mirroring = true;
                SyncEnd::Other
            }
            _ => {
                self.mirroring = false;
                self.active = false;
                self.effect_left = AFTER_EFFECT_STEPS;
                SyncEnd::Effect {
                    segs: std::mem::take(&mut self.segs).len(),
                }
            }
        }
    }

    /// A `Trim` of CKPT segments `first..last`. A checkpoint left with no segment, and no
    /// superblock I/O in flight, was cancelled: it leaves no trace, no aim point and no
    /// segment counted for the next one.
    fn forget_segs(&mut self, first: u64, last: u64) {
        if self.segs.is_empty() {
            return;
        }
        self.segs.retain(|&seg| seg < first || seg >= last);
        let sb = |list: &[(IoId, WriteKind)]| list.iter().any(|e| e.1 == WriteKind::Superblock);
        if self.segs.is_empty() && self.active && !sb(&self.writes) && !sb(&self.syncs) {
            self.active = false;
            self.just_synced = false;
            self.writes.clear();
            self.syncs.clear();
        }
    }

    /// Where a crash now would strike, if a checkpoint is under way or has just taken effect.
    fn point(&self) -> Option<CkptPoint> {
        let in_flight = |kind, list: &[(IoId, WriteKind)]| list.iter().any(|e| e.1 == kind);
        if self.just_synced {
            Some(CkptPoint::AfterSync)
        } else if in_flight(WriteKind::Superblock, &self.syncs) {
            Some(CkptPoint::SbSyncInFlight)
        } else if in_flight(WriteKind::Superblock, &self.writes) {
            Some(CkptPoint::SbWriteInFlight)
        } else if in_flight(WriteKind::Ckpt, &self.syncs) {
            Some(CkptPoint::SyncInFlight)
        } else if in_flight(WriteKind::Ckpt, &self.writes) {
            Some(CkptPoint::BeforeSync)
        } else if self.active {
            Some(CkptPoint::BetweenWrites)
        } else if self.effect_left > 0 {
            Some(CkptPoint::AfterEffect)
        } else {
            None
        }
    }
}

/// Whether the next planned crash is aimed at a `CkptPoint`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Aim {
    /// Not aimed.
    Free,
    /// Waiting for `target`, for at most `left` more steps.
    At { target: CkptPoint, left: u32 },
    /// The same for a step of the cleaner.
    Sweep { target: SweepPoint, left: u32 },
}

/// The disk content of a checked read range, in an aligned buffer.
pub(crate) fn read_buf(disk: &SimDisk, offset: u64, len: u32) -> Option<AlignedBuf> {
    let data = disk.read(offset, len);
    let mut buf = AlignedBuf::zeroed(data.len())?;
    buf.as_mut_slice().copy_from_slice(&data);
    Some(buf)
}

/// The blocks of `offset..offset + len` are no longer "read": a `Write` to them has
/// completed, or they were trimmed.
fn forget_blocks(read_blocks: &mut BTreeSet<u64>, offset: u64, len: u64) {
    if read_blocks.is_empty() {
        return;
    }
    let block = u64::from(BLOCK);
    for b in offset / block..(offset + len).div_ceil(block) {
        read_blocks.remove(&b);
    }
}

/// Flips bit `bit` of `buf`, counted from the first byte, low bit first. A bit past the
/// end flips nothing.
fn flip_bit(buf: &mut [u8], bit: u64) {
    let byte = usize::try_from(bit / 8).unwrap_or(usize::MAX);
    if let Some(b) = buf.get_mut(byte) {
        *b ^= 1 << (bit % 8);
    }
}

/// Uniform draw from `lo..=hi`; `lo` when `hi <= lo`.
fn uniform(rng: &mut Rng, lo: u64, hi: u64) -> u64 {
    match hi.saturating_sub(lo).checked_add(1) {
        Some(span) if hi > lo => lo + rng.below(span),
        None => rng.next_u64(),
        Some(_) => lo,
    }
}

#[cfg(test)]
thread_local! {
    /// Calls of `Runner::run` on this thread, so tests can count runs.
    static RUNS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Calls of `check_pair` (the digest comparison) on this thread.
    static PAIRS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Opening function of a machine, called at the start of a run and after
/// every crash.
type OpenFn<M> = Box<dyn FnMut(Time, &mut Vec<Action>) -> M>;

/// One run of one seed of one scenario.
pub struct Runner<M: Machine> {
    sc: Scenario,
    seed: u64,
    open: OpenFn<M>,
    machine: Option<M>,
    mode: Mode,
    disk: SimDisk,
    checker: Checker,
    workload: Workload,
    lat_rng: Rng,
    fault_rng: Rng,
    /// Fate of every `Read` (T-4.4): split off after `fault_rng`, drawn only when the
    /// matching chance of the scenario is not 0, so the older scenarios keep their digests.
    read_rng: Rng,
    /// Draws of `sb_fault`, apart from the other streams.
    sb_rng: Rng,
    /// The copy whose reads fail in this boot, until the machine writes it again.
    sb_unreadable: Option<usize>,
    /// This boot lost a superblock copy: it may not start warm (D-32).
    sb_faulted: bool,
    /// Batch sizes (when `sc.batch_max > 1`): split off after `read_rng`, drawn
    /// only when batching is enabled, so all existing scenarios keep their digests.
    batch_rng: Rng,
    /// Blocks some `Read` of the machine has read since they were last written or
    /// trimmed, or since the last crash (`docs/sim.md` section 4). Kept only while the
    /// scenario injects read faults.
    read_blocks: BTreeSet<u64>,
    /// `Read`s submitted and not completed: id, offset, length. The bytes under one may
    /// not change before it completes (`docs/sim.md` section 3).
    reads_in_flight: Vec<(IoId, u64, u64)>,
    queue: EventQueue<Ev>,
    /// Deadlines of the `Wake` events in the queue.
    wakes: BTreeSet<u64>,
    now_ns: u64,
    /// Sum of the `wall_s` jumps so far.
    jump_s: u32,
    /// Steps processed so far.
    step: u64,
    /// Steps of the current opening so far (bounded by `open_steps_max`).
    open_steps: u64,
    /// Bound of one opening: `OPEN_STEPS`, smaller in some unit tests.
    open_steps_max: u64,
    /// The last step was the runner's own: an opening step or an
    /// observation GET. Those do not use the reply budget at the end of a run.
    own_step: bool,
    digest: Crc32c,
    /// The last `TRACE_LEN` events: (step, time, event).
    trace: VecDeque<(u64, u64, Seen)>,
    /// Actions being carried out.
    out: Vec<Action>,
    /// The scenario's steps are not used up: the workload produces requests
    /// (while `Running`) and crashes may happen.
    feeding: bool,
    /// The machine emitted `Stopped`.
    stopped: bool,
    started: bool,
    /// Keep every mark in `digests`.
    record: bool,
    /// The running digest after every action and at the end of every step
    /// (the opening is step 0; a crash belongs to the step after which it
    /// came; the reopening and each GET after it are steps of their own).
    digests: Vec<Mark>,
    /// Marks of an earlier run of the same seed; the first difference fails with INV-13.
    expect: Option<Vec<Mark>>,
    /// Marks made so far.
    marks: usize,
    /// Steps at which the planned crashes come, ascending (T-3.5).
    crash_plan: VecDeque<u64>,
    /// Steps a due planned crash may still wait for I/O in flight; `None` until decided.
    plan_wait: Option<u32>,
    /// The same for a crash that waits for a cache segment `Write`.
    plan_cache_wait: Option<u32>,
    /// The superblock check of INV-19 runs: the two superblocks of `format` are durable.
    sb_armed: bool,
    /// Segments (indexes) the commit `Write`s since the last `Sync` went to.
    batch_segs: BTreeSet<u64>,
    /// A straddling batch is in flight: steps left before the crash; the crash comes
    /// at once if the next event is a `SyncDone`.
    armed: Option<u32>,
    /// Crashes the straddling mode caused so far.
    straddles: u32,
    /// The double crash mode, when it is on.
    double: Option<Double>,
    /// `Write`s submitted and not completed, those of cache segments left out, and
    /// `Sync`s not completed.
    writes_in_flight: u32,
    /// `Write`s of cache segments submitted and not completed.
    cache_writes_in_flight: u32,
    /// `Write`s of CKPT segments submitted and not completed.
    ckpt_writes_in_flight: u32,
    syncs_in_flight: u32,
    stats: RunStats,
    /// The checkpoint as seen from outside the machine.
    ck: CkptTrack,
    /// Segments (indexes) whose last header write was one of the CKPT stream: a later
    /// write into one of them, from the middle of the segment, is a CKPT write too.
    ckpt_segs: BTreeSet<u64>,
    /// The same for D1 and D2.
    copy_segs: BTreeSet<u64>,
    /// The cleaner as seen from outside; kept only with `sweep`.
    sw: SweepTrack,
    /// The read of a sweep was submitted and a crash is to come at once.
    pre_sweep: bool,
    /// The `WriteDone` being handled belongs to the checkpoint: kind of its `Write`.
    cause: Option<WriteKind>,
    /// Actions of the batch being carried out that came from `handle`, not from `tick`.
    handle_n: usize,
    /// Aim of the planned crash that is due; `None` until decided.
    plan_aim: Option<Aim>,
    /// The same for the crash that interrupts a shutdown: kept apart, so that a planned
    /// crash that is due keeps its own target and wait across a shutdown.
    stop_aim: Option<Aim>,
    /// Step of the crash drawn after a clean reopen; it never waits for an aim or for I/O.
    warm_at: Option<u64>,
    /// Steps at which graceful shutdowns are planned, ascending.
    shutdown_plan: VecDeque<u64>,
    /// Step from which a crash interrupts the shutdown under way, if one does.
    stop_crash_at: Option<u64>,
    /// Steps of the shutdown under way so far (bounded by `OPEN_STEPS`).
    stop_steps: u64,
    /// The machine emitted `Stopped` while `Stopping`; the shutdown is finished at the end of the step.
    stop_done: bool,
    /// The next opening follows a graceful shutdown.
    clean_next: bool,
    /// The machine now running (or being opened) follows a graceful shutdown.
    clean_open: bool,
    /// A crash may be drawn when the machine is `Ready` after the clean reopen.
    warm_pending: bool,
    /// Last step of the window after a clean reopen was `Ready`.
    warm_until: Option<u64>,
    /// Pending durable PUTs on open connections, as `(conn, req_id)`.
    pending_durable_puts: BTreeSet<(u64, u32)>,
    /// Durable PUTs answered `OK` during this run.
    counts: RunCounts,
}

/// The running digest at one point of a run: after an action (`end` false) or
/// at the end of a step (`end` true).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mark {
    step: u64,
    end: bool,
    digest: u32,
}

impl<M: Machine> Runner<M> {
    pub fn new(
        sc: &Scenario,
        seed: u64,
        open: impl FnMut(Time, &mut Vec<Action>) -> M + 'static,
    ) -> Self {
        let mut root = Rng::new(seed);
        let workload_rng = root.fork();
        let lat_rng = root.fork();
        let fault_rng = root.fork();
        let read_rng = root.fork();
        let batch_rng = root.fork();
        // A share of the seeds send mostly durable commands.
        let mut workload_sc = sc.clone();
        if let Some(d) = sc.durable {
            if Rng::new(seed ^ HEAVY_MIX).chance(u32::from(d.heavy_pct), PCT) {
                workload_sc.durable_pct = d.heavy_durable_pct;
            }
        }
        let mut runner = Runner {
            sc: sc.clone(),
            seed,
            open: Box::new(open),
            machine: None,
            mode: Mode::Opening { reopen: false },
            disk: SimDisk::new(sc.disk_bytes),
            checker: Checker::new(
                Model::new(ModelConfig {
                    read_faults: sc.injects_read_faults(),
                    cache_lossless: sc.cache_is_lossless(),
                }),
                sc.check_every,
            )
            .full_every(sc.check_full_every),
            workload: Workload::new(&workload_sc, workload_rng),
            lat_rng,
            fault_rng,
            read_rng,
            sb_rng: Rng::new(seed ^ SB_MIX),
            sb_unreadable: None,
            sb_faulted: false,
            batch_rng,
            read_blocks: BTreeSet::new(),
            reads_in_flight: Vec::new(),
            queue: EventQueue::new(),
            wakes: BTreeSet::new(),
            now_ns: 0,
            jump_s: 0,
            step: 0,
            open_steps: 0,
            open_steps_max: OPEN_STEPS,
            own_step: false,
            digest: Crc32c::new(),
            trace: VecDeque::with_capacity(TRACE_LEN),
            out: Vec::new(),
            feeding: false,
            stopped: false,
            started: false,
            record: false,
            digests: Vec::new(),
            expect: None,
            marks: 0,
            crash_plan: VecDeque::new(),
            plan_wait: None,
            plan_cache_wait: None,
            sb_armed: false,
            batch_segs: BTreeSet::new(),
            armed: None,
            straddles: 0,
            double: None,
            writes_in_flight: 0,
            cache_writes_in_flight: 0,
            ckpt_writes_in_flight: 0,
            syncs_in_flight: 0,
            stats: RunStats::default(),
            ck: CkptTrack::default(),
            ckpt_segs: BTreeSet::new(),
            copy_segs: BTreeSet::new(),
            sw: SweepTrack::default(),
            pre_sweep: false,
            cause: None,
            handle_n: 0,
            plan_aim: None,
            stop_aim: None,
            warm_at: None,
            shutdown_plan: VecDeque::new(),
            stop_crash_at: None,
            stop_steps: 0,
            stop_done: false,
            clean_next: false,
            clean_open: false,
            warm_pending: false,
            warm_until: None,
            pending_durable_puts: BTreeSet::new(),
            counts: RunCounts::default(),
        };
        // A scenario with a file starts on a store `format` has created.
        if let (Some(mut cfg), Some(shard)) = (sc.format_config(), sc.shard_config()) {
            // A share of the seeds run the SSD reserve out. The draw has a stream of its
            // own, so that the three streams of the seed do not depend on it.
            if let Some(d) = sc.durable {
                if Rng::new(seed ^ SMALL_SSD_MIX).chance(u32::from(d.small_ssd_pct), PCT) {
                    cfg.ssd_segs = d.small_ssd_segs;
                }
            }
            let mut store_id = [0u8; STORE_ID_LEN];
            store_id[..8].copy_from_slice(&seed.to_le_bytes());
            store_id[8..].copy_from_slice(&(!seed).to_le_bytes());
            runner.format_disk(&cfg, store_id, shard.hash_seed);
        }
        runner
    }

    /// Creates the store on the simulated disk before the first opening: the actions of
    /// `format`, each carried out to its completion in turn, the `Sync` last. From then
    /// on the runner checks that a valid superblock is durable (INV-19).
    ///
    /// # Panics
    ///
    /// Panics when `format` emits an action other than a `Write` or a `Sync`, or the
    /// disk refuses one: a programming error of the scenario.
    pub fn format_disk(&mut self, cfg: &FormatConfig, store_id: [u8; 16], hash_seed: u64) {
        let now = Time {
            mono_ns: 0,
            wall_s: WALL_BASE_S,
        };
        let mut out = Vec::new();
        format(cfg, store_id, hash_seed, now, &mut out);
        for action in out {
            match action {
                Action::Write { offset, buf, .. } => {
                    let bytes =
                        io_bytes(&buf).unwrap_or_else(|| panic!("format: bad write window"));
                    let token = self
                        .disk
                        .submit_write(offset, bytes)
                        .unwrap_or_else(|e| panic!("format: {e}"));
                    self.disk.complete_write(token);
                }
                Action::Sync { .. } => {
                    let token = self.disk.submit_sync();
                    self.disk.complete_sync(token);
                }
                other => panic!("format: unexpected action {other:?}"),
            }
        }
        self.sb_armed = true;
    }

    /// Runs the scenario's steps, then lets the machine answer every request
    /// (`docs/sim.md` section 6.6); returns the digest of every action.
    ///
    /// # Panics
    ///
    /// Panics when called a second time on the same runner.
    pub fn run(&mut self) -> Result<u32, Failure> {
        assert!(!self.started, "Runner::run called twice");
        self.started = true;
        #[cfg(test)]
        RUNS.with(|runs| runs.set(runs.get() + 1));
        let steps = u64::from(self.sc.steps);

        if let Some(d) = self.sc.durable {
            self.plan_crashes(&d);
        }
        if let Some(c) = self.sc.ckpt {
            self.plan_shutdowns(&c);
        }
        // Step 0 is the opening itself.
        self.open_machine(false)?;
        self.mark(true)?;
        // `settle` bounds the opening by OPEN_STEPS.
        while matches!(self.mode, Mode::Opening { .. }) && !self.stopped {
            if !self.step_once(false)? {
                let detail = "the machine is not Ready and no event is pending".to_string();
                return Err(self.fail(INV_19, detail));
            }
        }

        self.feeding = true;
        if matches!(self.mode, Mode::Running) {
            self.schedule_work(self.now_ns);
        }
        while !self.stopped && self.step < steps {
            if !self.step_once(false)? {
                break;
            }
        }

        // Finish pending crashes, reopens, and replies under one extra-step
        // budget. Opening and sending GETs do not charge it: each open is
        // bounded by OPEN_STEPS, and each observation sends one GET per key.
        self.feeding = false;
        let mut extra = steps;
        if let Some(c) = self.sc.ckpt {
            // One step per pending plan, plus time for a warm crash from a
            // shutdown already under way. No new shutdown starts here.
            extra = extra.max(1) + self.crash_plan.len() as u64;
            if c.warm_crash_pct > 0
                && (self.warm_at.is_some()
                    || self.clean_next
                    || self.warm_pending
                    || matches!(self.mode, Mode::Stopping))
            {
                extra += u64::from(c.warm_crash_window.max(1));
            }
        }
        while !self.stopped
            && extra > 0
            && (self.draining_crashes()
                || !matches!(self.mode, Mode::Running)
                || !self.checker.unanswered().is_empty())
        {
            if !self.step_once(self.sc.ckpt.is_some())? {
                break;
            }
            if !self.own_step {
                extra -= 1;
            }
        }
        if !self.stopped {
            match &self.mode {
                Mode::Opening { .. } => {
                    let detail = format!(
                        "the machine is not Ready after {} steps of opening",
                        self.open_steps
                    );
                    return Err(self.fail(INV_19, detail));
                }
                Mode::Observing {
                    unsent, waiting, ..
                } => {
                    let detail = Self::unobserved(waiting, unsent.len(), "the end of the run");
                    return Err(self.fail(INV_22, detail));
                }
                Mode::Stopping => return Err(self.no_stopped()),
                Mode::Running => {}
            }
        }
        self.check_all_answered("the end of the run")?;
        if self.draining_crashes() {
            let detail = format!(
                "missing reopens at the end of the run: {} planned crash(es) and {} warm crash(es) pending",
                self.crash_plan.len(),
                u8::from(self.warm_at.is_some())
            );
            return Err(self.fail(INV_19, detail));
        }
        // The structure at the end of every seed, whatever the step count.
        if let Some(m) = self.machine.as_ref() {
            if let Err(v) = self.checker.check_now(m, &self.disk) {
                return Err(self.failure(v));
            }
        }
        if let Some(expect) = &self.expect {
            if expect.len() != self.marks {
                let detail = format!(
                    "the first run of this seed had {} digest marks, this one {} ({} steps)",
                    expect.len(),
                    self.marks,
                    self.step
                );
                return Err(self.fail(INV_13, detail));
            }
        }
        Ok(self.digest.finish())
    }

    /// The machine never emitted `Stopped` after `Shutdown`. It is a failure of its own
    /// (`SHUTDOWN`), unless a request is missing its reply: then INV-22, as before.
    fn no_stopped(&self) -> Failure {
        let detail = format!(
            "no Stopped after Shutdown, {} steps into the shutdown",
            self.stop_steps
        );
        let missing = self.checker.unanswered().len();
        if missing == 0 {
            self.fail(SHUTDOWN, detail)
        } else {
            self.fail(
                INV_22,
                format!("{missing} request(s) without a reply, and {detail}"),
            )
        }
    }

    /// `ckpt` scenarios still deliver planned and warm crashes after feeding ends.
    fn draining_crashes(&self) -> bool {
        self.sc.ckpt.is_some() && (!self.crash_plan.is_empty() || self.warm_at.is_some())
    }

    /// Opens a machine with the opening function and carries out what it
    /// emits; then `settle`.
    fn open_machine(&mut self, reopen: bool) -> Result<(), Failure> {
        if reopen {
            self.stats.reopens += 1;
            if std::mem::take(&mut self.clean_next) {
                self.clean_open = true;
                self.warm_pending = true;
            }
        }
        self.mode = Mode::Opening { reopen };
        self.sb_unreadable = None;
        self.sb_faulted = false;
        if reopen {
            self.fault_superblock();
        }
        let now = self.time();
        let mut out = std::mem::take(&mut self.out);
        let machine = (self.open)(now, &mut out);
        self.machine = Some(machine);
        self.out = out;
        self.execute(now)?;
        self.settle()
    }

    /// With the chance of `sb_fault`, loses one of the two superblock copies for this
    /// boot: one bit of it is flipped on the disk, or its reads fail. Only after a
    /// completed checkpoint, and only while the other copy is durable and valid: one
    /// failure at a time.
    fn fault_superblock(&mut self) {
        let chance = self.sc.sb_fault;
        if chance.num == 0 {
            return;
        }
        let copies = [0, 1].map(|i| durable_copy(&self.disk, i).ok());
        let newest = copies.iter().flatten().max_by_key(|sb| sb.sb_seq);
        if newest.is_none_or(|sb| sb.ckpt_first_seg.is_none()) || !chance.hit(&mut self.sb_rng) {
            return;
        }
        let lost = self.sb_rng.below(2) as usize;
        // A copy that is already unreadable or torn cannot be lost once more.
        if copies.iter().any(Option::is_none) {
            return;
        }
        if self.sb_rng.chance(1, 2) {
            self.sb_unreadable = Some(lost);
        } else {
            let mut bytes = self.disk.read_at(SB_COPIES[lost], SB_SIZE as usize);
            let bit = self.sb_rng.below(SB_SIZE * 8);
            flip_bit(&mut bytes, bit);
            self.disk.poke(SB_COPIES[lost], &bytes);
        }
        self.sb_faulted = true;
    }

    /// Moves on from opening and observing as far as the machine allows:
    /// `Ready` after the first opening starts the workload; `Ready` after a
    /// reopen is checked (`check_now`) and starts the observation (GET of
    /// every key, one per step); every GET answered resumes the workload. A
    /// reopening or an observation that can make no more progress, or an
    /// opening past `OPEN_STEPS` steps, fails (INV-19, INV-22).
    fn settle(&mut self) -> Result<(), Failure> {
        match &self.mode {
            Mode::Running => Ok(()),
            Mode::Stopping => {
                if self.stop_done {
                    return Ok(());
                }
                if self.stop_steps >= self.open_steps_max {
                    return Err(self.no_stopped());
                }
                Ok(())
            }
            Mode::Opening { reopen } => {
                let reopen = *reopen;
                if self.stopped {
                    if reopen {
                        let detail = "the machine stopped while reopening".to_string();
                        return Err(self.fail(INV_19, detail));
                    }
                    return Ok(());
                }
                if self.phase() != Some(Phase::Ready) {
                    if self.queue.is_empty() {
                        let detail = "the machine is not Ready and no event is pending".to_string();
                        return Err(self.fail(INV_19, detail));
                    }
                    if self.open_steps >= self.open_steps_max {
                        let detail = format!(
                            "the machine is not Ready after {} steps of opening",
                            self.open_steps
                        );
                        return Err(self.fail(INV_19, detail));
                    }
                    return Ok(());
                }
                // The newest superblock is durable before the machine is `Ready`.
                if self.sb_armed {
                    if let Err(detail) = superblock_ready_problem(&self.disk, self.sb_unreadable) {
                        return Err(self.fail(INV_19, detail));
                    }
                    if self.machine.as_ref().is_some_and(M::mirrors_superblock) {
                        if let Err(detail) = superblock_mirror_problem(&self.disk) {
                            return Err(self.fail(INV_19, detail));
                        }
                    }
                }
                if !reopen {
                    self.mode = Mode::Running;
                    return Ok(());
                }
                if let Some(m) = self.machine.as_ref() {
                    if let Err(v) = self.checker.check_now(m, &self.disk) {
                        return Err(self.failure(v));
                    }
                }
                // Without both copies the start is cold: no cache key may be found.
                if std::mem::take(&mut self.sb_faulted) {
                    self.checker.on_crash();
                    self.clean_open = false;
                }
                self.on_warm_ready();
                self.start_observation();
                self.settle()
            }
            Mode::Observing {
                unsent, waiting, ..
            } => {
                if unsent.is_empty() && waiting.is_empty() {
                    self.mode = Mode::Running;
                    if self.feeding {
                        self.schedule_work(self.now_ns);
                    }
                    return Ok(());
                }
                // While GETs are left to send, the next one is queued.
                if self.stopped || self.queue.is_empty() {
                    let when = if self.stopped {
                        "Stopped"
                    } else {
                        "an empty event queue"
                    };
                    let detail = Self::unobserved(waiting, unsent.len(), when);
                    return Err(self.fail(INV_22, detail));
                }
                Ok(())
            }
        }
    }

    /// Starts the observation after a reopen: every key of both classes is
    /// to be read on `OBSERVER_CONN`; the first GET is queued for the next
    /// step, so a crash may come right after the check at `Ready`.
    fn start_observation(&mut self) {
        let mut unsent = VecDeque::new();
        for class in [Class::Durable, Class::Cache] {
            unsent.extend(self.workload.keys(class).into_iter().map(|k| (class, k)));
        }
        self.mode = Mode::Observing {
            unsent,
            next_id: 0,
            waiting: BTreeMap::new(),
        };
        self.queue_observation();
    }

    /// Queues the next GET of the observation for the next step, if one is left.
    fn queue_observation(&mut self) {
        let Mode::Observing {
            unsent, next_id, ..
        } = &self.mode
        else {
            return;
        };
        if let Some((class, key)) = unsent.front() {
            let ev = Ev::Observe {
                req_id: *next_id,
                class: *class,
                key: key.clone(),
            };
            self.queue.push(self.now_ns, ev);
        }
    }

    /// The next GET of the observation, now counted as sent and waiting for
    /// its reply; `None` when no GET is left (never: an `Observe` event is
    /// queued only for a GET left to send).
    fn next_observation(&mut self) -> Option<(u32, Class, Vec<u8>)> {
        let Mode::Observing {
            unsent,
            next_id,
            waiting,
        } = &mut self.mode
        else {
            return None;
        };
        let (class, key) = unsent.pop_front()?;
        let req_id = *next_id;
        // A scenario has far fewer than u32::MAX keys.
        *next_id = next_id.saturating_add(1);
        waiting.insert(req_id, (class, key.clone()));
        Some((req_id, class, key))
    }

    /// INV-22 detail for observation GETs without a reply.
    fn unobserved(waiting: &BTreeMap<u32, (Class, Vec<u8>)>, unsent: usize, when: &str) -> String {
        let shown: Vec<u32> = waiting.keys().take(UNANSWERED_SHOWN).copied().collect();
        let more = if waiting.len() > shown.len() {
            ", ..."
        } else {
            ""
        };
        format!(
            "{} GET(s) after the reopen without a reply at {when}, as req_id on conn {OBSERVER_CONN}: {shown:?}{more}; {unsent} not sent yet",
            waiting.len()
        )
    }

    /// Crash (`docs/sim.md` section 4): check the machine and the superblocks, crash
    /// the disk, drop the machine and every queued event, tell the checker and the
    /// workload; the next step reopens.
    fn crash(&mut self, kind: CrashKind) -> Result<(), Failure> {
        if let Some(m) = self.machine.as_ref() {
            if let Err(v) = self.checker.check_now(m, &self.disk) {
                return Err(self.failure(v));
            }
        }
        if let Err(detail) = superblock_problem(&self.disk, self.sb_armed, self.sb_unreadable) {
            return Err(self.fail(INV_19, detail));
        }
        if matches!(kind, CrashKind::Straddle | CrashKind::Double)
            && self.crash_plan.pop_back().is_some()
        {
            let aim = if self.crash_plan.is_empty() {
                self.plan_aim.take().or_else(|| self.draw_aim(false))
            } else {
                self.draw_aim(false)
            };
            self.count_aim(aim);
        }
        self.stats.crashes += 1;
        self.stats.crash_write_in_flight += u32::from(self.writes_in_flight > 0);
        self.stats.crash_cache_write_in_flight += u32::from(self.cache_writes_in_flight > 0);
        self.stats.crash_sync_in_flight += u32::from(self.syncs_in_flight > 0);
        self.stats.crash_while_opening += u32::from(matches!(
            self.mode,
            Mode::Opening { .. } | Mode::Observing { .. }
        ));
        if let Some(point) = self.ck.point() {
            self.stats.crash_at[point.index()] += 1;
        }
        self.stats.crash_in_stopping += u32::from(matches!(self.mode, Mode::Stopping));
        for point in SweepPoint::ALL {
            self.stats.sweep.crashed[point.index()] += u64::from(self.sw.holds(point));
        }
        if self.warm_until.is_some_and(|until| self.step <= until) {
            self.stats.crash_after_warm += 1;
        }
        let fates = self.disk.crash(&mut self.fault_rng, &self.sc.crash_profile);
        self.stats.crash_torn += u32::from(fates.torn_prefix + fates.torn_holes > 0);
        self.read_blocks.clear();
        self.reads_in_flight.clear();
        self.machine = None;
        self.queue.clear();
        self.wakes.clear();
        // D-36 covers a crash before the store is `Ready` or while it stops. In any other mode
        // the dirty superblock must be durable (INV-20), so a warm start is a bug to report.
        let may_be_warm = matches!(self.mode, Mode::Stopping | Mode::Opening { .. });
        if may_be_warm && disk_permits_warm_start(&self.disk) {
            self.checker.on_warm_crash();
        } else {
            self.checker.on_crash();
        }
        self.workload.reset_conns();
        self.note(Seen::Crash);
        self.mode = Mode::Opening { reopen: true };
        self.open_steps = 0;
        self.queue.push(self.now_ns, Ev::Reopen);
        self.armed = None;
        self.double = None;
        self.batch_segs.clear();
        self.writes_in_flight = 0;
        self.cache_writes_in_flight = 0;
        self.ckpt_writes_in_flight = 0;
        self.syncs_in_flight = 0;
        self.forget_checkpoint();
        self.pending_durable_puts.clear();
        let Some(d) = self.sc.durable else {
            return Ok(());
        };
        match kind {
            CrashKind::Straddle => {
                self.straddles += 1;
                self.stats.straddle_crashes += 1;
                if !self.crash_plan.is_empty() && d.double.hit(&mut self.fault_rng) {
                    let n = uniform(
                        &mut self.fault_rng,
                        u64::from(d.double_cmds_min),
                        u64::from(d.double_cmds_max),
                    );
                    self.double = Some(Double {
                        to_schedule: u32::try_from(n).unwrap_or(u32::MAX).max(1),
                        sent_all: false,
                    });
                }
            }
            CrashKind::Double => self.stats.double_crashes += 1,
            CrashKind::Planned | CrashKind::Shutdown => {
                // Now and then the next planned crash comes while opening.
                if d.reopen_crash.hit(&mut self.fault_rng) {
                    let soon = self
                        .step
                        .saturating_add(1 + self.fault_rng.below(u64::from(d.reopen_window)));
                    if let Some(next) = self.crash_plan.front_mut() {
                        *next = (*next).min(soon);
                    }
                }
            }
        }
        Ok(())
    }

    /// The kind of crash that is due after this step, if any: a straddling batch
    /// whose countdown is over, the end of the double crash mode, a planned crash.
    fn due_crash(&mut self) -> Option<CrashKind> {
        if !self.feeding {
            return match self.warm_at {
                Some(at) if at <= self.step => Some(self.warm_crash()),
                None if matches!(self.mode, Mode::Running) && !self.crash_plan.is_empty() => {
                    self.force_planned_crash();
                    Some(CrashKind::Planned)
                }
                _ => None,
            };
        }
        if self.crash_plan.is_empty() {
            self.armed = None;
            self.double = None;
        }
        if let Some(left) = self.armed {
            if left == 0 {
                return Some(CrashKind::Straddle);
            }
            self.armed = Some(left - 1);
        }
        if let Some(d) = self.double {
            let quiet = matches!(self.mode, Mode::Running) && self.checker.unanswered().is_empty();
            if d.sent_all && quiet {
                return Some(CrashKind::Double);
            }
        }
        if self.warm_at.is_some_and(|at| at <= self.step) {
            return Some(self.warm_crash());
        }
        if std::mem::take(&mut self.pre_sweep) && !self.crash_plan.is_empty() {
            self.stats.sweep.forced += 1;
            self.force_planned_crash();
            return Some(CrashKind::Planned);
        }
        if matches!(self.mode, Mode::Stopping)
            && self.stop_crash_at.is_some_and(|at| at <= self.step)
        {
            // A crash interrupts the shutdown: aimed at a `CkptPoint` now and then.
            if self.aim_gate(true) == Some(false) {
                return None;
            }
            self.stop_aim = None;
            self.stop_crash_at = None;
            return Some(CrashKind::Shutdown);
        }
        if self.crash_plan.front().is_some_and(|&at| at <= self.step) {
            let gate = self.aim_gate(false);
            if gate == Some(false) {
                return None;
            }
            if gate == Some(true) {
                self.pop_planned_crash();
                return Some(CrashKind::Planned);
            }
            if self.cache_writes_in_flight == 0 && self.wait_for_cache_write() {
                return None;
            }
            let waited = self.plan_cache_wait.is_some_and(|left| left > 0);
            let hit = waited && self.cache_writes_in_flight > 0;
            let busy = hit || self.writes_in_flight + self.syncs_in_flight > 0;
            if !busy && self.wait_for_io() {
                return None;
            }
            self.pop_planned_crash();
            return Some(CrashKind::Planned);
        }
        None
    }

    /// A selected warm crash takes the next plan's place at its deadline.
    fn warm_crash(&mut self) -> CrashKind {
        self.warm_at = None;
        if !self.crash_plan.is_empty() {
            self.force_planned_crash();
        }
        CrashKind::Planned
    }

    /// Consume the next plan immediately, with the same aim draw as at its
    /// ordinary due step. An aim only hits if this step reaches its point.
    fn force_planned_crash(&mut self) {
        let aim = self.plan_aim.or_else(|| self.draw_aim(false));
        self.count_aim(aim);
        self.pop_planned_crash();
    }

    fn pop_planned_crash(&mut self) {
        self.crash_plan.pop_front();
        self.plan_aim = None;
        self.plan_wait = None;
        self.plan_cache_wait = None;
    }

    /// The aim of the next planned crash; `stop` for one that is to interrupt a
    /// shutdown, during which the cleaner does not run.
    fn draw_aim(&mut self, stop: bool) -> Option<Aim> {
        let sweep = self.sc.sweep.filter(|s| s.aim_pct > 0);
        if let Some(s) = sweep.filter(|_| !stop) {
            if self.fault_rng.chance(u32::from(s.aim_pct), PCT) {
                let i = self.fault_rng.below(SWEEP_POINTS as u64);
                return Some(Aim::Sweep {
                    target: SweepPoint::ALL[usize::try_from(i).unwrap_or(0)],
                    left: s.aim_wait,
                });
            }
        }
        let Some(c) = self.sc.ckpt.filter(|c| c.aim_pct > 0) else {
            return sweep.map(|_| Aim::Free);
        };
        if self.fault_rng.chance(u32::from(c.aim_pct), PCT) {
            // Narrow checkpoints fit in one segment. Only the wide seeds can
            // target the gap between two checkpoint writes.
            let last = CKPT_POINTS as u64;
            let i = match self.sc.machine {
                MachineKind::ShardFile { nbuckets, .. } if c.wide_pct > 0 => {
                    if nbuckets < c.wide_nbuckets {
                        1 + self.fault_rng.below(last - 1)
                    } else {
                        // Give the point that only wide seeds can hit extra chances.
                        self.fault_rng.below(last + 2) % last
                    }
                }
                _ => self.fault_rng.below(last),
            };
            Some(Aim::At {
                target: CkptPoint::ALL[i as usize],
                left: c.aim_wait,
            })
        } else {
            Some(Aim::Free)
        }
    }

    fn count_aim(&mut self, aim: Option<Aim>) {
        match aim {
            Some(Aim::At { target, .. }) => {
                self.stats.aimed_crashes += 1;
                self.stats.aims_missed += u32::from(self.ck.point() != Some(target));
            }
            Some(Aim::Sweep { target, .. }) => {
                self.stats.sweep.aimed += 1;
                self.stats.sweep.missed += u64::from(!self.sw.holds(target));
            }
            Some(Aim::Free) | None => {}
        }
    }

    /// Whether a due crash is aimed at a `CkptPoint`: `None` when it is not (and nothing
    /// is drawn when the scenario has no `ckpt` or no aimed crashes), `Some(false)` while it
    /// waits for its point, `Some(true)` when it strikes: the point is reached, or it has
    /// waited `aim_wait` steps. The draw is made once per crash, from the stream of the faults.
    fn aim_gate(&mut self, stop: bool) -> Option<bool> {
        let cur = if stop { self.stop_aim } else { self.plan_aim };
        let aim = cur.or_else(|| self.draw_aim(stop))?;
        let (left, there, later) = match aim {
            Aim::Free => {
                self.set_aim(stop, aim);
                return None;
            }
            Aim::At { target, left } => (
                left,
                self.ck.point() == Some(target),
                Aim::At {
                    target,
                    left: left.saturating_sub(1),
                },
            ),
            Aim::Sweep { target, left } => (
                left,
                self.sw.holds(target),
                Aim::Sweep {
                    target,
                    left: left.saturating_sub(1),
                },
            ),
        };
        if left == 0 || there {
            self.count_aim(Some(aim));
            return Some(true);
        }
        self.set_aim(stop, later);
        Some(false)
    }

    /// Stores the aim of the crash that is due: of the shutdown's, or of the planned one.
    fn set_aim(&mut self, stop: bool, aim: Aim) {
        if stop {
            self.stop_aim = Some(aim);
        } else {
            self.plan_aim = Some(aim);
        }
    }

    /// Forgets what the runner knows of the checkpoint and of a shutdown: the machine is gone.
    fn forget_checkpoint(&mut self) {
        self.ck = CkptTrack::default();
        self.ckpt_segs.clear();
        self.copy_segs.clear();
        self.sw = SweepTrack::default();
        self.pre_sweep = false;
        self.cause = None;
        self.handle_n = 0;
        // `plan_aim` stays: a planned crash that is still due keeps its target and its wait.
        self.stop_aim = None;
        self.stop_crash_at = None;
        self.stop_done = false;
        self.clean_next = false;
        self.clean_open = false;
        self.warm_pending = false;
        self.warm_until = None;
        self.warm_at = None;
    }

    /// Draws the steps of the graceful shutdowns of the seed (`CkptModes`), like the planned crashes.
    fn plan_shutdowns(&mut self, c: &CkptModes) {
        let n = uniform(
            &mut self.fault_rng,
            u64::from(c.shutdowns_min),
            u64::from(c.shutdowns_max),
        );
        let span = u64::from(self.sc.steps)
            .saturating_sub(u64::from(self.sc.steps) / PLAN_TAIL_DIV)
            .max(2);
        let mut at: Vec<u64> = (0..n).map(|_| 1 + self.fault_rng.below(span - 1)).collect();
        at.sort_unstable();
        self.shutdown_plan = at.into();
    }

    /// A planned shutdown is due and the machine can take it: the workload runs and
    /// nothing else is under way.
    fn shutdown_due(&self) -> bool {
        self.feeding
            && !self.stopped
            && matches!(self.mode, Mode::Running)
            && self.double.is_none()
            && self.phase() == Some(Phase::Ready)
            && self
                .shutdown_plan
                .front()
                .is_some_and(|&at| at <= self.step)
    }

    /// Starts a graceful shutdown: no new request from now on; `Event::Shutdown` goes to
    /// the machine, and the run goes on in `Mode::Stopping` until `Stopped`.
    fn begin_shutdown(&mut self) -> Result<(), Failure> {
        self.shutdown_plan.pop_front();
        self.note(Seen::Shutdown);
        self.mode = Mode::Stopping;
        self.stop_steps = 0;
        self.stop_done = false;
        self.stop_crash_at = None;
        self.stop_aim = None;
        if let Some(c) = self.sc.ckpt {
            if self.fault_rng.chance(u32::from(c.shutdown_crash_pct), PCT) {
                let bits = 1 + self.fault_rng.below(STOP_CRASH_BITS);
                let left = u64::from(self.sc.steps).saturating_sub(self.step).max(1);
                let span = (1u64 << bits).min(left);
                let after = 1 + self.fault_rng.below(span);
                self.stop_crash_at = Some(self.step.saturating_add(after));
            }
        }
        let now = self.time();
        self.deliver(now, Event::Shutdown)?;
        self.settle()
    }

    /// The machine emitted `Stopped` while `Stopping`: what no `Sync` covers is dropped
    /// (everything the next run needs is durable by now, and this proves it), the checker
    /// takes it as a clean shutdown, and a new machine is opened.
    fn finish_shutdown(&mut self) -> Result<(), Failure> {
        if !self.stop_done {
            return Ok(());
        }
        self.check_all_answered("Stopped")?;
        if let Some(m) = self.machine.as_ref() {
            if let Err(v) = self.checker.check_now(m, &self.disk) {
                return Err(self.failure(v));
            }
        }
        if let Err(detail) = superblock_problem(&self.disk, self.sb_armed, self.sb_unreadable) {
            return Err(self.fail(INV_19, detail));
        }
        self.stats.shutdowns += 1;
        // Whatever the scenario's crashes keep, a clean stop keeps what a `Sync` covers and
        // nothing else: the reopening then proves the machine made it durable.
        let lose_all = CrashProfile {
            lose_pct: 100,
            torn_pct: 0,
            holes_pct: 0,
        };
        self.disk.crash(&mut self.fault_rng, &lose_all);
        self.read_blocks.clear();
        self.reads_in_flight.clear();
        self.machine = None;
        self.queue.clear();
        self.wakes.clear();
        self.checker.on_clean_restart();
        self.workload.reset_conns();
        self.note(Seen::CleanStop);
        self.mode = Mode::Opening { reopen: true };
        self.open_steps = 0;
        self.queue.push(self.now_ns, Ev::Reopen);
        self.armed = None;
        self.double = None;
        self.batch_segs.clear();
        self.writes_in_flight = 0;
        self.cache_writes_in_flight = 0;
        self.ckpt_writes_in_flight = 0;
        self.syncs_in_flight = 0;
        self.forget_checkpoint();
        self.pending_durable_puts.clear();
        self.clean_next = true;
        Ok(())
    }

    /// The machine is `Ready` after a clean reopen: a crash may be planned within the
    /// window of `warm_crash_window` steps, and crashes in the window are counted.
    fn on_warm_ready(&mut self) {
        if !std::mem::take(&mut self.warm_pending) {
            return;
        }
        self.stats.clean_reopens += 1;
        let Some(c) = self.sc.ckpt else {
            return;
        };
        self.warm_until = Some(self.step.saturating_add(u64::from(c.warm_crash_window)));
        if self.fault_rng.chance(u32::from(c.warm_crash_pct), PCT) {
            let soon = self
                .step
                .saturating_add(1 + self.fault_rng.below(u64::from(c.warm_crash_window.max(1))));
            self.warm_at = Some(soon);
        }
    }

    /// Draws how many crashes the seed plans and the steps they come at.
    fn plan_crashes(&mut self, d: &DurableModes) {
        let n = uniform(
            &mut self.fault_rng,
            u64::from(d.crashes_min),
            u64::from(d.crashes_max),
        );
        // The last tenth of the steps is left for the last reopening and its observation.
        let span = u64::from(self.sc.steps)
            .saturating_sub(u64::from(self.sc.steps) / PLAN_TAIL_DIV)
            .max(2);
        let mut at: Vec<u64> = (0..n).map(|_| 1 + self.fault_rng.below(span - 1)).collect();
        at.sort_unstable();
        self.crash_plan = at.into();
    }

    /// True while a due planned crash should wait for a cache segment `Write` in flight.
    /// Decided once per crash, like `wait_for_io`; `inflight_cache_pct = 0` draws nothing.
    fn wait_for_cache_write(&mut self) -> bool {
        let Some(d) = self.sc.durable.filter(|d| d.inflight_cache_pct > 0) else {
            return false;
        };
        let left = match self.plan_cache_wait {
            Some(left) => left,
            None => {
                let pct = u32::from(d.inflight_cache_pct);
                if self.fault_rng.chance(pct, PCT) {
                    d.inflight_cache_wait
                } else {
                    0
                }
            }
        };
        self.plan_cache_wait = Some(left.saturating_sub(1));
        left > 0
    }

    /// True while a due planned crash should wait for I/O in flight: decides once, per
    /// crash, whether it waits and for how many steps, then counts them down.
    fn wait_for_io(&mut self) -> bool {
        let Some(d) = self.sc.durable else {
            return false;
        };
        let left = match self.plan_wait {
            Some(left) => left,
            None => {
                if self.fault_rng.chance(u32::from(d.inflight_pct), PCT) {
                    d.inflight_wait
                } else {
                    0
                }
            }
        };
        self.plan_wait = Some(left.saturating_sub(1));
        left > 0
    }

    /// A commit batch now has `Write`s to two segments.
    fn on_straddle(&mut self) {
        self.stats.straddling_batches += 1;
        let Some(d) = self.sc.durable else {
            return;
        };
        if self.armed.is_none()
            && !self.crash_plan.is_empty()
            && self.straddles < d.straddle_max
            && d.straddle.hit(&mut self.fault_rng)
        {
            self.armed = Some(u32::try_from(self.fault_rng.below(STRADDLE_SLACK)).unwrap_or(0));
        }
    }

    /// What the runner counted about the crashes of the run so far.
    pub fn stats(&self) -> RunStats {
        self.stats
    }

    /// Durable PUTs answered `OK` during the run so far.
    pub fn counts(&self) -> RunCounts {
        let mut sweep = self.stats.sweep;
        sweep.seeds = u64::from(self.sc.sweep.is_some());
        RunCounts {
            sweep,
            ..self.counts
        }
    }

    /// Looks at the cleaner after a step and counts the points that began to hold;
    /// now and then makes an estimate of the machine wrong.
    /// Looks at the durable segments after a step, for INV-12 and for the
    /// points of the sweep.
    fn watch_segments(&mut self) -> Result<(), Failure> {
        let Some(m) = self.machine.as_ref() else {
            return Ok(());
        };
        // Replay takes the same locks during boot.
        if let Err(detail) = m.check_key_locks() {
            return Err(self.fail(INV_24, detail));
        }
        if m.phase() == Phase::Booting {
            return Ok(());
        }
        let view = m.clean_view();
        // Also in the call that stops the machine.
        if self.sw.took_effect(&view) && self.sb_armed && m.mirrors_superblock() {
            if let Err(detail) =
                superblock_effect_problem(&self.disk, view.ckpt_first_seg, view.ckpt_lsn)
            {
                return Err(self.fail(INV_12, format!("INV-12: {detail}")));
            }
        }
        if !matches!(m.phase(), Phase::Ready | Phase::Draining) {
            return Ok(());
        }
        match self.sw.see(view) {
            Ok((swept, returned)) => {
                if self.sc.sweep.is_some() {
                    self.stats.sweep.swept += swept;
                    self.stats.sweep.returned += returned;
                }
                Ok(())
            }
            Err(detail) => Err(self.fail(INV_12, detail)),
        }
    }

    fn watch_sweep(&mut self) {
        let Some(modes) = self.sc.sweep else {
            return;
        };
        let Some(m) = self.machine.as_mut() else {
            return;
        };
        if self.feeding
            && matches!(self.mode, Mode::Running)
            && modes.skew.num > 0
            && modes.skew.hit(&mut self.fault_rng)
        {
            let draw = self.fault_rng.next_u64();
            self.stats.sweep.skews += u64::from(m.skew_rec_live(draw));
        }
        for point in SweepPoint::ALL {
            let holds = self.sw.holds(point);
            let i = point.index();
            self.stats.sweep.reached[i] += u64::from(holds && !self.sw.held[i]);
            self.sw.held[i] = holds;
        }
    }

    /// A `Read` was submitted: in a scenario with `sweep`, note one of a whole
    /// durable segment, the first step of a sweep (`docs/architecture.md` 14.3).
    fn on_sweep_read(&mut self, io: IoId, offset: u64, len: u32) {
        let Some(modes) = self.sc.sweep else {
            return;
        };
        let segment = offset
            .checked_sub(SEG_BASE)
            .is_some_and(|at| at.is_multiple_of(u64::from(SEG_SIZE)));
        if len != SEG_SIZE || !segment || matches!(self.mode, Mode::Opening { .. }) {
            return;
        }
        let durable = decode_seg_header(&self.disk.read(offset, BLOCK))
            .is_ok_and(|h| matches!(h.stream, Stream::D0 | Stream::D1 | Stream::D2));
        if durable {
            self.sw.reads.push(io);
            let again = self
                .machine
                .as_ref()
                .is_some_and(|m| m.clean_view().rereading);
            if !again
                && modes.pre_sweep.num > 0
                && self.feeding
                && modes.pre_sweep.hit(&mut self.fault_rng)
            {
                self.pre_sweep = true;
            }
        }
    }

    fn phase(&self) -> Option<Phase> {
        self.machine.as_ref().map(|m| m.phase())
    }

    /// The clock: `mono_ns` is the time of the current event; `wall_s` is
    /// `WALL_BASE_S` plus the whole seconds of `mono_ns` plus every jump.
    fn time(&self) -> Time {
        let secs = u32::try_from(self.now_ns / NS_PER_S).unwrap_or(u32::MAX);
        Time {
            mono_ns: self.now_ns,
            wall_s: WALL_BASE_S.saturating_add(secs).saturating_add(self.jump_s),
        }
    }

    fn schedule_work(&mut self, after_ns: u64) {
        let (gap, item) = match &mut self.double {
            // The double crash mode: a few durable commands, then nothing more.
            Some(d) if d.to_schedule == 0 => return,
            Some(d) => {
                d.to_schedule -= 1;
                self.workload.next_durable_item()
            }
            None => self.workload.next_item(),
        };
        self.queue
            .push(after_ns.saturating_add(gap), Ev::Work(item));
    }

    /// Decides the fate of a `Read` submitted now (`docs/sim.md` section 4) and records its
    /// blocks as read. A `Read` with at least one block that has not been read since it
    /// was written, trimmed or the last crash draws `read_err`, then `read_flip`; a chance
    /// of 0 draws nothing. The same range read again has no such block (D-30).
    /// Nothing is kept or drawn in a scenario without read faults.
    fn read_fate(&mut self, offset: u64, len: u32) -> ReadFault {
        // The unreadable copy fails in every scenario, whatever the read chances are.
        let lost = self.sb_unreadable.is_some_and(|i| {
            offset < SB_COPIES[i] + SB_SIZE && SB_COPIES[i] < offset + u64::from(len)
        });
        if !self.sc.injects_read_faults() {
            return if lost {
                ReadFault::Err
            } else {
                ReadFault::None
            };
        }
        let block = u64::from(BLOCK);
        let blocks = offset / block..(offset + u64::from(len)).div_ceil(block);
        let fresh = blocks.clone().any(|b| !self.read_blocks.contains(&b));
        self.read_blocks.extend(blocks);
        let mut fault = ReadFault::None;
        if lost {
            fault = ReadFault::Err;
        } else if fresh {
            if self.sc.read_err.num > 0 && self.sc.read_err.hit(&mut self.read_rng) {
                fault = ReadFault::Err;
                self.stats.read_errs += 1;
            } else if self.sc.read_flip.num > 0
                && len > 0
                && self.sc.read_flip.hit(&mut self.read_rng)
            {
                let bit = self.read_rng.below(u64::from(len) * 8);
                fault = ReadFault::Flip { bit };
                self.stats.read_flips += 1;
            }
        }
        match self.phase() {
            Some(Phase::Booting) => {
                self.stats.reads_booting += 1;
                self.stats.read_faults_booting += u32::from(fault != ReadFault::None);
            }
            Some(Phase::Ready) => {
                self.stats.reads_ready += 1;
                self.stats.read_faults_ready += u32::from(fault != ReadFault::None);
            }
            _ => {}
        }
        fault
    }

    /// The oldest `Read` in flight that shares a byte with `offset..offset + len`, as the
    /// end of a failure message.
    fn read_under(&self, offset: u64, len: u64) -> Option<String> {
        let end = offset.saturating_add(len);
        let under = |r: &&(IoId, u64, u64)| r.1 < end && offset < r.1.saturating_add(r.2);
        let (io, at, n) = self.reads_in_flight.iter().filter(under).min()?;
        Some(format!(
            "while the read {io:?} of {n} bytes at {at} is in flight"
        ))
    }

    /// Completion time of a `Read` submitted now: the slow range with the chance `read_slow`,
    /// else the usual one.
    fn read_done_at(&mut self) -> u64 {
        let at = self.complete_at();
        if self.sc.read_slow.num > 0 && self.sc.read_slow.hit(&mut self.read_rng) {
            self.stats.read_slows += 1;
            let lat = uniform(
                &mut self.read_rng,
                self.sc.slow_lat_min_ns,
                self.sc.slow_lat_max_ns,
            );
            return self.now_ns.saturating_add(lat);
        }
        at
    }

    /// Completion time of an I/O submitted now.
    fn complete_at(&mut self) -> u64 {
        let lat = uniform(
            &mut self.lat_rng,
            self.sc.io_lat_min_ns,
            self.sc.io_lat_max_ns,
        );
        self.now_ns.saturating_add(lat)
    }

    /// Adds an entry to the trace, under the current step and time.
    fn note(&mut self, seen: Seen) {
        if self.trace.len() == TRACE_LEN {
            self.trace.pop_front();
        }
        self.trace.push_back((self.step, self.now_ns, seen));
    }

    /// Pops the next event to process, skipping un-sent workload items when no
    /// longer feeding and scheduling the next workload item when one is taken.
    fn pop_runnable(&mut self) -> Option<(u64, Ev)> {
        loop {
            let (at, ev) = self.queue.pop()?;
            if let Ev::Work(_) = ev {
                if !self.feeding || matches!(self.mode, Mode::Stopping) {
                    // Generated before the workload stopped, or before the shutdown
                    // began: never sent. The chain is started again after the reopen.
                    continue;
                }
                self.schedule_work(at);
                if let Some(d) = &mut self.double {
                    d.sent_all = d.to_schedule == 0;
                }
            }
            return Some((at, ev));
        }
    }

    /// One step (or one batch of up to `batch_max` events while `Running` and
    /// feeding). `Ok(false)` when there is no event or crash deadline to process.
    fn step_once(&mut self, draining: bool) -> Result<bool, Failure> {
        if self.sc.batch_max > 1
            && matches!(self.mode, Mode::Running)
            && self.feeding
            && !self.stopped
        {
            return self.step_batch();
        }
        let (at, ev) = match self.pop_runnable() {
            Some((at, ev)) => (at, Some(ev)),
            // A quiet machine can still reach a crash deadline without an event.
            None if draining && self.draining_crashes() && matches!(self.mode, Mode::Running) => {
                (self.now_ns, None)
            }
            None => return Ok(false),
        };
        self.now_ns = self.now_ns.max(at);
        self.step += 1;
        self.ck.begin_step();
        self.sw.begin_step();
        let opening = matches!(self.mode, Mode::Opening { .. });
        if opening {
            self.open_steps += 1;
        }
        if matches!(self.mode, Mode::Stopping) {
            self.stop_steps += 1;
        }
        self.own_step = opening || matches!(ev, Some(Ev::Observe { .. }));
        if let Some(ev) = &ev {
            self.note(ev.seen());
        }
        let now = self.time();
        // The crashes of a seed are those it planned: a forced crash takes the place
        // of the last of them, and none comes when they are used up.
        if self.crash_plan.is_empty() {
            self.armed = None;
        }
        if self.armed.is_some() && self.feeding && !self.stopped {
            if let Some(Ev::SyncDone { .. }) = ev {
                // The straddling batch is not durable yet: the crash comes first.
                self.crash(CrashKind::Straddle)?;
                self.mark(true)?;
                return Ok(true);
            }
        }

        match ev {
            Some(Ev::Reopen) => self.open_machine(true)?,
            Some(Ev::Observe { .. }) => {
                let Some((req_id, class, key)) = self.next_observation() else {
                    return Ok(false);
                };
                let ev = Event::Request {
                    conn: OBSERVER_CONN,
                    req_id,
                    op: Op::Get { class, key },
                };
                self.deliver(now, ev)?;
                self.queue_observation();
                self.settle()?;
            }
            Some(ev) => {
                self.process(now, ev)?;
                // Before the periodic check: after a reopen, check_invariants
                // runs as soon as the machine is Ready.
                self.settle()?;
            }
            None => {}
        }

        if let Some(m) = self.machine.as_ref() {
            if let Err(v) = self.checker.after_step(m, &self.disk) {
                return Err(self.failure(v));
            }
        }
        self.after_step_faults(draining)?;
        self.finish_shutdown()?;
        self.mark(true)?;
        Ok(true)
    }

    /// Feeds up to `limit` ready events (drawn uniformly from `1..=sc.batch_max`)
    /// through `handle` before a single `tick` (`docs/architecture.md` section 4.3).
    ///
    /// Actions emitted by each `handle` are executed immediately so a later
    /// `ConnClosed` in the same batch cannot hide an earlier `Reply` and I/O
    /// state stays exact. A `Wake`, a phase change, leaving `Mode::Running`,
    /// reaching `sc.steps`, or emptying the queue ends the batch and runs `tick`
    /// once. `Checker::after_step`, crash checks, and clock jumps run after
    /// every event; a crash skips `tick` and the rest of the batch.
    fn step_batch(&mut self) -> Result<bool, Failure> {
        let limit = 1 + self.batch_rng.below(u64::from(self.sc.batch_max));
        let steps = u64::from(self.sc.steps);
        let mut ran = 0u64;
        while ran < limit {
            let Some((at, ev)) = self.pop_runnable() else {
                break;
            };
            self.now_ns = self.now_ns.max(at);
            self.step += 1;
            self.ck.begin_step();
            self.sw.begin_step();
            ran += 1;
            self.own_step = false;
            self.note(ev.seen());
            let now = self.time();
            if self.crash_plan.is_empty() {
                self.armed = None;
            }
            if self.armed.is_some() && self.feeding && !self.stopped {
                if let Ev::SyncDone { .. } = ev {
                    self.crash(CrashKind::Straddle)?;
                    self.mark(true)?;
                    return Ok(true);
                }
            }

            let phase_before = self.phase();
            let is_wake = matches!(ev, Ev::Wake { .. });
            self.process_no_tick(now, ev)?;
            self.settle()?;
            let phase_changed = self.phase() != phase_before;
            let end_of_batch = ran == limit
                || is_wake
                || phase_changed
                || !matches!(self.mode, Mode::Running)
                || !self.feeding
                || self.stopped
                || self.step >= steps
                || self.queue.is_empty();

            if end_of_batch && !self.stopped && self.phase() != Some(Phase::Stopped) {
                self.tick_machine(now)?;
                self.settle()?;
            }
            if let Some(m) = self.machine.as_ref() {
                if let Err(v) = self.checker.after_step(m, &self.disk) {
                    return Err(self.failure(v));
                }
            }
            let crashed = self.after_step_faults(false)?;
            self.finish_shutdown()?;
            self.mark(true)?;
            if crashed || end_of_batch {
                return Ok(true);
            }
        }
        Ok(ran > 0)
    }

    /// Post-step crash or `wall_s` jump from `fault_rng`. Returns `true` when a
    /// crash happened.
    fn after_step_faults(&mut self, draining: bool) -> Result<bool, Failure> {
        let (jump_chance, jump_max_s) = self
            .workload
            .clock_jump()
            .unwrap_or((self.sc.clock_jump, self.sc.clock_jump_max_s));
        self.watch_segments()?;
        self.watch_sweep();
        // The shutdown that is under way may be interrupted by a crash.
        // A shutdown whose `Stopped` is out is completed: no crash takes its place.
        let can_crash = self.machine.is_some() && !self.stopped && !self.stop_done;
        let due = if can_crash && (self.feeding || draining) {
            self.due_crash()
        } else {
            None
        };
        if let Some(kind) = due {
            self.crash(kind)?;
            return Ok(true);
        } else if can_crash
            && self.feeding
            && self.sc.crash.num > 0
            && self.sc.crash.hit(&mut self.fault_rng)
        {
            self.crash(CrashKind::Planned)?;
            return Ok(true);
        } else if self.shutdown_due() {
            self.begin_shutdown()?;
            return Ok(true);
        } else if jump_chance.hit(&mut self.fault_rng) {
            let max = u64::from(jump_max_s.max(1));
            let jump = 1 + self.fault_rng.below(max);
            let jump = u32::try_from(jump).unwrap_or(u32::MAX);
            self.jump_s = self.jump_s.saturating_add(jump);
        }
        Ok(false)
    }

    /// Calls `tick` on the machine and carries out its actions.
    fn tick_machine(&mut self, now: Time) -> Result<(), Failure> {
        let mut out = std::mem::take(&mut self.out);
        if let Some(m) = self.machine.as_mut() {
            m.tick(now, &mut out);
        }
        self.out = out;
        self.execute(now)
    }

    /// Feeds `ev` to the machine, calls `tick`, and carries out the actions.
    fn deliver(&mut self, now: Time, ev: Event) -> Result<(), Failure> {
        let mut out = std::mem::take(&mut self.out);
        if let Some(m) = self.machine.as_mut() {
            m.handle(now, ev, &mut out);
            m.tick(now, &mut out);
        }
        self.out = out;
        self.execute(now)
    }

    /// Feeds a workload, I/O or wake event to the machine, calls `tick`, and
    /// carries out the actions.
    fn process(&mut self, now: Time, ev: Ev) -> Result<(), Failure> {
        self.handle_event(now, ev, true)
    }

    /// Feeds a workload, I/O or wake event to the machine and carries out its
    /// actions without calling `tick`.
    fn process_no_tick(&mut self, now: Time, ev: Ev) -> Result<(), Failure> {
        self.handle_event(now, ev, false)
    }

    /// Shared body of `process` and `process_no_tick`.
    fn handle_event(&mut self, now: Time, ev: Ev, tick: bool) -> Result<(), Failure> {
        let mut out = std::mem::take(&mut self.out);
        let Some(m) = self.machine.as_mut() else {
            self.out = out;
            return Ok(());
        };
        match ev {
            Ev::Work(WorkItem::Request {
                conn,
                req_id,
                op,
                bad,
            }) => {
                if matches!(
                    op,
                    Op::Put {
                        class: Class::Durable,
                        ..
                    }
                ) {
                    self.pending_durable_puts.insert((conn, req_id));
                } else {
                    self.pending_durable_puts.remove(&(conn, req_id));
                }
                self.checker
                    .on_request(conn, req_id, &op, now, m.phase(), bad);
                m.handle(now, Event::Request { conn, req_id, op }, &mut out);
            }
            Ev::Work(WorkItem::CloseConn { conn }) => {
                self.pending_durable_puts.retain(|&(c, _)| c != conn);
                self.checker.on_conn_closed(conn);
                m.handle(now, Event::ConnClosed { conn }, &mut out);
            }
            Ev::ReadDone {
                io,
                offset,
                len,
                fault,
            } => {
                let ended = (io, offset, u64::from(len));
                if let Some(i) = self.reads_in_flight.iter().position(|r| *r == ended) {
                    self.reads_in_flight.swap_remove(i);
                }
                self.sw.on_read_done(io);
                let result = match fault {
                    ReadFault::Err => Err(IoError::Os(EIO)),
                    ReadFault::None | ReadFault::Flip { .. } => {
                        let Some(mut buf) = read_buf(&self.disk, offset, len) else {
                            let detail = format!("read {io:?}: no buffer of {len} bytes");
                            return Err(self.fail(IO, detail));
                        };
                        if let ReadFault::Flip { bit } = fault {
                            flip_bit(buf.as_mut_slice(), bit);
                        }
                        Ok(buf)
                    }
                };
                m.handle(now, Event::ReadDone { io, result }, &mut out);
            }
            Ev::WriteDone {
                io,
                token,
                offset,
                len,
                kind,
            } => {
                self.disk.complete_write(token);
                forget_blocks(&mut self.read_blocks, offset, len);
                let in_flight = match kind {
                    WriteKind::Cache => &mut self.cache_writes_in_flight,
                    WriteKind::Ckpt => &mut self.ckpt_writes_in_flight,
                    WriteKind::Commit | WriteKind::Superblock | WriteKind::Copy => {
                        &mut self.writes_in_flight
                    }
                };
                self.sw.on_write_done(io);
                *in_flight = in_flight.saturating_sub(1);
                // A `Sync` the machine emits in this handle belongs to the checkpoint when
                // the `Write` was one of its own.
                self.cause = self.ck.on_write_done(io);
                m.handle(now, Event::WriteDone { io, result: Ok(()) }, &mut out);
                self.handle_n = out.len();
            }
            Ev::SyncDone { io, token } => {
                self.disk.complete_sync(token);
                self.sw.on_sync_done(io);
                self.syncs_in_flight = self.syncs_in_flight.saturating_sub(1);
                // After every `SyncDone` a valid superblock is durable (INV-19).
                if let Err(detail) =
                    superblock_problem(&self.disk, self.sb_armed, self.sb_unreadable)
                {
                    return Err(self.fail(INV_19, detail));
                }
                match self.ck.on_sync_done(io) {
                    SyncEnd::Effect { segs } => {
                        self.stats.checkpoints += 1;
                        self.stats.checkpoints_multi += u32::from(segs > 1);
                    }
                    SyncEnd::Ckpt | SyncEnd::Other => {}
                }
                m.handle(now, Event::SyncDone { io, result: Ok(()) }, &mut out);
            }
            Ev::Wake { at } => {
                self.wakes.remove(&at);
            }
            // Handled by `step_once`.
            Ev::Reopen | Ev::Observe { .. } => {}
        }
        if tick {
            m.tick(now, &mut out);
        }
        self.out = out;
        self.execute(now)
    }

    /// Records the running digest (`record`) and compares it with the earlier
    /// run of the same seed (`expect`): the first difference is INV-13.
    fn mark(&mut self, end: bool) -> Result<(), Failure> {
        let mark = Mark {
            step: self.step,
            end,
            digest: self.digest.finish(),
        };
        let i = self.marks;
        self.marks += 1;
        if self.record {
            self.digests.push(mark);
        }
        if let Some(expect) = &self.expect {
            let want = expect.get(i).copied();
            if want != Some(mark) {
                let detail = format!(
                    "the actions of step {} differ from the first run of this seed: {mark:?}, then {want:?}",
                    self.step
                );
                return Err(self.fail(INV_13, detail));
            }
        }
        Ok(())
    }

    /// Handles a batch of actions one by one, in emitted order: checks the
    /// action, feeds it to the digest, compares the digest with the earlier
    /// run, carries it out. Stops at the first failure. The end-of-step mark
    /// is made by the caller, once per step.
    fn execute(&mut self, now: Time) -> Result<(), Failure> {
        let mut out = std::mem::take(&mut self.out);
        let from_handle = std::mem::take(&mut self.handle_n);
        let cause = self.cause.take();
        for (i, a) in out.drain(..).enumerate() {
            // A shared window outside its buffer has no bytes to digest.
            if let Action::Write { io, buf, .. } = &a {
                if io_bytes(buf).is_none() {
                    let detail = format!("IO: write {io:?}: shared window outside its buffer");
                    return Err(self.fail(IO, detail));
                }
            }
            a.digest(&mut self.digest);
            self.mark(false)?;
            match a {
                Action::Reply { conn, req_id, resp } => {
                    let is_ok = matches!(resp, Response::Ok);
                    let observed = match &mut self.mode {
                        Mode::Observing { waiting, .. } if conn == OBSERVER_CONN => {
                            Some(waiting.remove(&req_id))
                        }
                        _ => None,
                    };
                    let is_observed = observed.is_some();
                    if self.clean_open && matches!(observed, Some(Some((Class::Cache, _)))) {
                        self.stats.cache_found_after_clean +=
                            u32::from(matches!(resp, Response::Value(_)));
                    }
                    let judged = match observed {
                        Some(Some((class, key))) => {
                            self.checker.observe_after_restart(class, &key, &resp, now)
                        }
                        Some(None) => {
                            let detail = format!(
                                "reply {resp:?} on conn {conn} req_id {req_id}: no such GET after the reopen is waiting"
                            );
                            return Err(self.fail(INV_22, detail));
                        }
                        None => self.checker.on_reply(conn, req_id, &resp, now),
                    };
                    if let Err(v) = judged {
                        return Err(self.failure(v));
                    }
                    let durable_put =
                        !is_observed && self.pending_durable_puts.remove(&(conn, req_id));
                    if durable_put && self.sc.sweep.is_some() && resp == Response::ErrFull {
                        self.stats.sweep.full_puts += 1;
                    }
                    if durable_put && is_ok {
                        self.counts.durable_puts_ok += 1;
                        if self.stats.reopens > 0 {
                            self.counts.durable_puts_ok_after_reopen += 1;
                        }
                    }
                }
                Action::Read { io, offset, len } => {
                    if let Err(e) = self.disk.check_range(offset, u64::from(len)) {
                        return Err(self.disk_failure(e));
                    }
                    self.reads_in_flight.push((io, offset, u64::from(len)));
                    self.on_sweep_read(io, offset, len);
                    let fault = self.read_fate(offset, len);
                    let at = self.read_done_at();
                    self.queue.push(
                        at,
                        Ev::ReadDone {
                            io,
                            offset,
                            len,
                            fault,
                        },
                    );
                }
                Action::Write { io, offset, buf } => {
                    let Some(bytes) = io_bytes(&buf) else {
                        let detail = format!("IO: write {io:?}: shared window outside its buffer");
                        return Err(self.fail(IO, detail));
                    };
                    if let Some(read) = self.read_under(offset, bytes.len() as u64) {
                        let detail = format!("IO: write {io:?} at {offset} {read}");
                        return Err(self.fail(IO, detail));
                    }
                    if self.sb_armed {
                        if let Err(detail) = superblock_write_problem(
                            &self.disk,
                            offset,
                            bytes.len(),
                            self.sb_unreadable,
                        ) {
                            let detail = format!("write {io:?} at {offset}: {detail}");
                            return Err(self.fail(INV_19, detail));
                        }
                    }
                    // A whole copy written anew can be read again.
                    let end = offset + bytes.len() as u64;
                    if self
                        .sb_unreadable
                        .is_some_and(|i| offset <= SB_COPIES[i] && SB_COPIES[i] + SB_SIZE <= end)
                    {
                        self.sb_unreadable = None;
                    }
                    let token = match self.disk.submit_write(offset, bytes) {
                        Ok(token) => token,
                        Err(e) => return Err(self.disk_failure(e)),
                    };
                    // A cache or CKPT segment is no part of a commit: counted here, it would
                    // look like a batch over two segments and draw the crash modes
                    // away from the commits.
                    let kind = self.classify(offset, bytes);
                    match kind {
                        WriteKind::Cache => self.cache_writes_in_flight += 1,
                        WriteKind::Ckpt => self.ckpt_writes_in_flight += 1,
                        WriteKind::Commit | WriteKind::Superblock => self.writes_in_flight += 1,
                        WriteKind::Copy => {
                            self.writes_in_flight += 1;
                            self.sw.writes.push(io);
                        }
                    }
                    let seg = offset
                        .checked_sub(SEG_BASE)
                        .map(|at| at / u64::from(SEG_SIZE));
                    if kind == WriteKind::Commit {
                        if let Some(seg) = seg {
                            if self.batch_segs.insert(seg) && self.batch_segs.len() == 2 {
                                self.on_straddle();
                            }
                        }
                    }
                    if !matches!(self.mode, Mode::Opening { .. }) {
                        self.ck.on_write(io, kind, seg);
                    }
                    let at = self.complete_at();
                    let len = bytes.len() as u64;
                    self.queue.push(
                        at,
                        Ev::WriteDone {
                            io,
                            token,
                            offset,
                            len,
                            kind,
                        },
                    );
                }
                Action::Sync { io } => {
                    let token = self.disk.submit_sync();
                    self.syncs_in_flight += 1;
                    self.sw.on_sync(io);
                    if i < from_handle && !matches!(self.mode, Mode::Opening { .. }) {
                        self.ck.on_sync(io, cause);
                    }
                    self.batch_segs.clear();
                    let at = self.complete_at();
                    self.queue.push(at, Ev::SyncDone { io, token });
                }
                Action::Trim { offset, len } => {
                    if let Err(e) = self.disk.check_range(offset, len) {
                        return Err(self.disk_failure(e));
                    }
                    if let Some(read) = self.read_under(offset, len) {
                        let detail = format!("IO: trim of {len} bytes at {offset} {read}");
                        return Err(self.fail(IO, detail));
                    }
                    // A `Trim` that does nothing, now and then (`docs/sim.md` section 4).
                    let noop =
                        self.sc.trim_noop.num > 0 && self.sc.trim_noop.hit(&mut self.fault_rng);
                    if noop {
                        self.disk.trim_noop(offset, len);
                    } else {
                        self.disk.trim(offset, len);
                    }
                    forget_blocks(&mut self.read_blocks, offset, len);
                    self.forget_ckpt_segs(offset, len);
                }
                Action::WakeAt { mono_ns } => {
                    let at = mono_ns.max(self.now_ns);
                    if self.wakes.insert(at) {
                        self.queue.push(at, Ev::Wake { at });
                    }
                }
                Action::Stopped => {
                    self.check_all_answered("Stopped")?;
                    if matches!(self.mode, Mode::Stopping) {
                        // A graceful shutdown: the run goes on with a new machine.
                        self.stop_done = true;
                    } else {
                        self.stopped = true;
                    }
                }
                Action::Fatal { reason } => {
                    // The store must reopen from what is durable (INV-19).
                    let inv = if matches!(self.mode, Mode::Opening { reopen: true }) {
                        INV_19
                    } else {
                        FATAL
                    };
                    return Err(self.fail(inv, reason));
                }
            }
        }
        self.out = out;
        Ok(())
    }

    /// `write_kind`, with the memory of which segments hold a CKPT stream: a write into the
    /// middle of such a segment is a CKPT write, whatever its first bytes are.
    fn classify(&mut self, offset: u64, bytes: &[u8]) -> WriteKind {
        let mut kind = write_kind(offset, bytes);
        let Some(at) = offset.checked_sub(SEG_BASE) else {
            return kind;
        };
        let seg = at / u64::from(SEG_SIZE);
        if at.is_multiple_of(u64::from(SEG_SIZE)) {
            // A segment of D1 or D2 is no part of a commit either.
            if decode_seg_header(bytes).is_ok_and(|h| matches!(h.stream, Stream::D1 | Stream::D2)) {
                kind = WriteKind::Copy;
            }
            self.ckpt_segs.remove(&seg);
            self.copy_segs.remove(&seg);
            match kind {
                WriteKind::Ckpt => {
                    self.ckpt_segs.insert(seg);
                }
                WriteKind::Copy => {
                    self.copy_segs.insert(seg);
                }
                WriteKind::Superblock | WriteKind::Commit | WriteKind::Cache => {}
            }
            kind
        } else if kind == WriteKind::Commit && self.ckpt_segs.contains(&seg) {
            WriteKind::Ckpt
        } else if kind == WriteKind::Commit && self.copy_segs.contains(&seg) {
            WriteKind::Copy
        } else {
            kind
        }
    }

    /// A `Trim`: the segments it covers hold no CKPT stream any more.
    fn forget_ckpt_segs(&mut self, offset: u64, len: u64) {
        let seg_len = u64::from(SEG_SIZE);
        let first = offset.saturating_sub(SEG_BASE) / seg_len;
        let last = offset
            .saturating_add(len)
            .saturating_sub(SEG_BASE)
            .div_ceil(seg_len);
        self.ck.forget_segs(first, last);
        self.copy_segs.retain(|&seg| seg < first || seg >= last);
        if self.ckpt_segs.is_empty() {
            return;
        }
        self.ckpt_segs.retain(|&seg| seg < first || seg >= last);
    }

    /// INV-22: every request on an open connection has its reply.
    fn check_all_answered(&self, when: &str) -> Result<(), Failure> {
        let unanswered = self.checker.unanswered();
        if unanswered.is_empty() {
            return Ok(());
        }
        let shown = &unanswered[..unanswered.len().min(UNANSWERED_SHOWN)];
        let more = if unanswered.len() > shown.len() {
            ", ..."
        } else {
            ""
        };
        let detail = format!(
            "{} request(s) without a reply at {when}, as (conn, req_id): {shown:?}{more}",
            unanswered.len()
        );
        Err(self.fail(INV_22, detail))
    }

    /// A `SimDisk` refusal: `INV-10: …` is INV-10, anything else (`IO: …`) is `IO`.
    fn disk_failure(&self, e: String) -> Failure {
        let inv = if e.starts_with("INV-10:") { INV_10 } else { IO };
        self.fail(inv, e)
    }

    fn failure(&self, violation: Violation) -> Failure {
        Failure {
            seed: self.seed,
            scenario: self.sc.name.to_string(),
            step: self.step,
            violation,
            trace: self
                .trace
                .iter()
                .map(|(step, t, ev)| format!("step={step} t={t} {ev}"))
                .collect(),
        }
    }

    fn fail(&self, inv: &'static str, detail: String) -> Failure {
        self.failure(Violation { inv, detail })
    }
}

/// `None` when at least one of the two superblocks is valid and durable, or the
/// check has not begun (`armed` is false: `format` has not made them durable yet);
/// otherwise what the two copies look like. A copy counts when its 4096 bytes are
/// all durable and it decodes (`docs/sim.md` section 3), and it is not `unreadable`.
fn superblock_problem(
    disk: &SimDisk,
    armed: bool,
    unreadable: Option<usize>,
) -> Result<(), String> {
    if !armed {
        return Ok(());
    }
    let mut seen = Vec::new();
    for (i, &at) in SB_COPIES.iter().enumerate() {
        let len = SB_SIZE as usize;
        let state = if unreadable == Some(i) {
            "unreadable".to_string()
        } else if !disk.is_stable(at, len) {
            "not durable".to_string()
        } else {
            match decode_superblock_at(&disk.read_at(at, len), at) {
                Ok(_) => return Ok(()),
                Err(e) => format!("durable but invalid ({e:?})"),
            }
        };
        seen.push(format!("copy {} at {at}: {state}", i + 1));
    }
    Err(format!("no valid superblock: {}", seen.join("; ")))
}

/// A superblock copy as the disk holds it: what it decodes to when all of its bytes are
/// durable, otherwise why it does not count.
fn durable_copy(disk: &SimDisk, i: usize) -> Result<Superblock, String> {
    let (at, len) = (SB_COPIES[i], SB_SIZE as usize);
    if !disk.is_stable(at, len) {
        return Err("not durable".to_string());
    }
    decode_superblock_at(&disk.read_at(at, len), at)
        .map_err(|e| format!("durable but invalid ({e:?})"))
}

/// D-32 and D-36, checked on the disk after SimDisk has applied the crash.
fn disk_permits_warm_start(disk: &SimDisk) -> bool {
    if disk.size() < 2 * SB_SIZE {
        return false;
    }
    let (Ok(a), Ok(b)) = (durable_copy(disk, 0), durable_copy(disk, 1)) else {
        return false;
    };
    if a.store_id != b.store_id
        || a.shard_id != b.shard_id
        || a.nshards != b.nshards
        || a.hash_seed != b.hash_seed
        || a.ssd_segs != b.ssd_segs
        || a.d0_first_seg != b.d0_first_seg
        || a.nbuckets != b.nbuckets
    {
        return false;
    }
    let sb = if a.sb_seq >= b.sb_seq { a } else { b };
    if !sb.clean {
        return false;
    }
    let store_id = u64::from_le_bytes(sb.store_id[..8].try_into().unwrap());
    warm_checkpoint_tail(disk, &sb, store_id)
        .is_some_and(|tail| !d0_has_replay_record(disk, &sb, store_id, tail))
}

#[derive(Clone, Copy)]
struct ReplayPoint {
    seg: SegId,
    off: u32,
    chain_seq: u64,
}

/// Scan the checkpoint entry framing and its state record (formats.md §9).
/// Index and segment-table consistency are checked separately at reopen.
fn warm_checkpoint_tail(disk: &SimDisk, sb: &Superblock, store_id: u64) -> Option<ReplayPoint> {
    const ENTRY_HEADER: usize = 16;
    let mut next = sb.ckpt_first_seg;
    let mut tail = None;
    for chain_seq in 1..=u64::from(sb.ssd_segs) {
        let (header, image) = read_segment(disk, sb, next?, Stream::Ckpt, store_id, chain_seq)?;
        next = header.next_seg;
        let mut bytes = &image[SEG_HDR as usize..];
        while let Some(hdr) = bytes.first_chunk::<ENTRY_HEADER>() {
            if *hdr == [0; ENTRY_HEADER] {
                break;
            }
            let len = le_u32(&hdr[4..]) as usize;
            let body = bytes.get(ENTRY_HEADER..ENTRY_HEADER + len)?;
            let mut crc = Crc32c::new();
            crc.update(&hdr[..12]);
            crc.update(body);
            if crc.finish() != le_u32(&hdr[12..]) || hdr[1..4] != [0; 3] {
                return None;
            }
            match hdr[0] {
                1..=3 if tail.is_none() => {}
                4 if len == 64 && tail.is_none() => {
                    let lsn = u64::from_le_bytes(body[..8].try_into().unwrap());
                    let off = le_u32(&body[28..]);
                    let seg = SegId(le_u32(&body[24..]));
                    if body[48] != 1
                        || le_u32(&body[52..]) != sb.epoch
                        || lsn != sb.ckpt_lsn
                        || seg.0 >= sb.ssd_segs
                        || !(SEG_HDR..=SEG_SIZE).contains(&off)
                        || !off.is_multiple_of(8)
                    {
                        return None;
                    }
                    tail = Some(ReplayPoint {
                        seg,
                        off,
                        chain_seq: u64::from_le_bytes(body[56..64].try_into().unwrap()),
                    });
                }
                5 if len == 0 => return tail,
                _ => return None,
            }
            bytes = bytes.get(ENTRY_HEADER + len.next_multiple_of(8)..)?;
        }
    }
    None
}

fn le_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

fn read_segment(
    disk: &SimDisk,
    sb: &Superblock,
    seg: SegId,
    stream: Stream,
    store_id: u64,
    chain_seq: u64,
) -> Option<(SegHeader, Vec<u8>)> {
    if seg.0 >= sb.ssd_segs {
        return None;
    }
    let at = SEG_BASE + u64::from(seg.0) * u64::from(SEG_SIZE);
    disk.check_range(at, u64::from(SEG_SIZE)).ok()?;
    let image = disk.read(at, SEG_SIZE);
    let header = decode_seg_header(&image).ok()?;
    (header.seg_id == seg
        && header.stream == stream
        && header.store_id == store_id
        && header.chain_seq == chain_seq)
        .then_some((header, image))
}

/// Only the first accepted record matters. Before that record, the replay
/// rule can try the replay point, the next block boundary and next_seg.
fn d0_has_replay_record(disk: &SimDisk, sb: &Superblock, store_id: u64, tail: ReplayPoint) -> bool {
    let Some((header, image)) =
        read_segment(disk, sb, tail.seg, Stream::D0, store_id, tail.chain_seq)
    else {
        return false;
    };
    let crc = RecordCrc::new(store_id);
    let accepts = |image: &[u8], off: u32| {
        record::decode(&image[off as usize..], SEG_SIZE - off, &crc).is_ok_and(|rec| {
            rec.class == Class::Durable
                && Some(rec.lsn) == sb.ckpt_lsn.checked_add(1)
                && rec.epoch >= sb.epoch
        })
    };
    if accepts(&image, tail.off) {
        return true;
    }
    // With no record before the replay point, recovery looks no further.
    if tail.off == SEG_HDR {
        return false;
    }
    if !tail.off.is_multiple_of(BLOCK) && accepts(&image, tail.off.next_multiple_of(BLOCK)) {
        return true;
    }
    header
        .next_seg
        .zip(tail.chain_seq.checked_add(1))
        .and_then(|(seg, seq)| read_segment(disk, sb, seg, Stream::D0, store_id, seq))
        .is_some_and(|(_, image)| accepts(&image, SEG_HDR))
}

/// `Ok` unless a `Write` of `len` bytes at `offset` breaks the rule of `formats.md`
/// section 8.1 (INV-19, `docs/sim.md` section 3): a write that touches one copy needs the
/// other to be durable, valid, and not older than the copy it overwrites, so that the
/// durable valid copy with the highest `sb_seq` survives it. A write that touches both
/// copies leaves none. An `unreadable` copy does not count as valid: a write over it alone
/// is not compared with its `sb_seq`, and the other copy must not be written.
fn superblock_write_problem(
    disk: &SimDisk,
    offset: u64,
    len: usize,
    unreadable: Option<usize>,
) -> Result<(), String> {
    let end = offset.saturating_add(len as u64);
    let hit: Vec<usize> = (0..SB_COPIES.len())
        .filter(|&i| offset < SB_COPIES[i] + SB_SIZE && SB_COPIES[i] < end)
        .collect();
    let target = match hit[..] {
        [] => return Ok(()),
        [one] => one,
        _ => return Err("it touches both superblock copies at once".to_string()),
    };
    let other = 1 - target;
    if unreadable == Some(other) {
        return Err(format!(
            "it touches superblock copy {} while copy {} is unreadable",
            target + 1,
            other + 1
        ));
    }
    let kept = durable_copy(disk, other).map_err(|why| {
        format!(
            "it touches superblock copy {} while copy {} is {why}",
            target + 1,
            other + 1
        )
    })?;
    if unreadable == Some(target) {
        return Ok(());
    }
    if let Ok(old) = durable_copy(disk, target) {
        if old.sb_seq > kept.sb_seq {
            return Err(format!(
                "it overwrites superblock copy {} (sb_seq {}), the newest durable one, while copy {} has sb_seq {}",
                target + 1,
                old.sb_seq,
                other + 1,
                kept.sb_seq
            ));
        }
    }
    Ok(())
}

/// `Ok` unless the machine is `Ready` while the copy with the highest `sb_seq` on the
/// disk, as a read would return it, is not durable (INV-19, `docs/sim.md` section 3).
/// A disk with no readable copy is not judged here. An `unreadable` copy that the machine
/// has not written again by then is a breach too.
fn superblock_ready_problem(disk: &SimDisk, unreadable: Option<usize>) -> Result<(), String> {
    if let Some(i) = unreadable {
        return Err(format!(
            "the machine is Ready but it has not repaired superblock copy {}, which is unreadable",
            i + 1
        ));
    }
    let len = SB_SIZE as usize;
    let seen: Vec<(usize, u64)> = (0..SB_COPIES.len())
        .filter_map(|i| {
            let at = SB_COPIES[i];
            let sb = decode_superblock_at(&disk.read_at(at, len), at).ok()?;
            Some((i, sb.sb_seq))
        })
        .collect();
    let Some(newest) = seen.iter().map(|&(_, seq)| seq).max() else {
        return Ok(());
    };
    for &(i, seq) in seen.iter().filter(|&&(_, seq)| seq == newest) {
        if !disk.is_stable(SB_COPIES[i], len) {
            return Err(format!(
                "the machine is Ready but superblock copy {} (sb_seq {seq}), the newest on the disk, is not durable",
                i + 1
            ));
        }
    }
    Ok(())
}

/// For a machine that mirrors its superblock (D-38), as a checkpoint takes effect and
/// so before anything it frees may be trimmed or used again: both copies are durable and
/// valid and name that checkpoint, the one at `first_seg` with the mark `ckpt_lsn`.
fn superblock_effect_problem(
    disk: &SimDisk,
    first_seg: Option<u32>,
    ckpt_lsn: u64,
) -> Result<(), String> {
    for i in 0..SB_COPIES.len() {
        let named = match durable_copy(disk, i) {
            Ok(sb) => (sb.ckpt_first_seg.map(|s| s.0), sb.ckpt_lsn),
            Err(why) => {
                return Err(format!(
                    "a checkpoint is in effect but superblock copy {} is {why}",
                    i + 1
                ))
            }
        };
        if named != (first_seg, ckpt_lsn) {
            return Err(format!(
                "the checkpoint (first segment, ckpt_lsn) {:?} is in effect but superblock copy {} names {named:?}",
                (first_seg, ckpt_lsn),
                i + 1
            ));
        }
    }
    Ok(())
}

/// For a machine that mirrors its superblock (D-38): `Ok` only when, as it becomes `Ready`
/// after an opening, both copies are durable and valid, name one epoch and one checkpoint,
/// and say that the store is not clean.
fn superblock_mirror_problem(disk: &SimDisk) -> Result<(), String> {
    let copy = |i: usize| {
        durable_copy(disk, i).map_err(|why| {
            format!(
                "the machine is Ready but superblock copy {} is {why}",
                i + 1
            )
        })
    };
    let (a, b) = (copy(0)?, copy(1)?);
    let state = |sb: &Superblock| (sb.epoch, sb.ckpt_first_seg, sb.ckpt_lsn, sb.clean);
    if state(&a) != state(&b) || a.clean {
        return Err(format!(
            "the machine is Ready but the superblock copies are (epoch, checkpoint, ckpt_lsn, clean) {:?} and {:?}",
            state(&a),
            state(&b)
        ));
    }
    Ok(())
}

/// The runner of one seed of a toy store scenario.
fn toy_runner(sc: &Scenario, seed: u64) -> Runner<ToyStore> {
    let cfg = ToyConfig {
        bug: sc.toy_bug,
        seed,
        disk_bytes: sc.disk_bytes,
    };
    Runner::new(sc, seed, move |now, out| ToyStore::open(cfg, now, out))
}

/// The runner of one seed of a scenario of the real shard; its opening
/// function is `Shard::open`. `None` when the scenario runs the toy store.
pub fn shard_runner(sc: &Scenario, seed: u64) -> Option<Runner<Shard>> {
    let sc = &sc.for_seed(seed);
    let cfg = sc.shard_config()?;
    Some(Runner::new(sc, seed, move |now, out| {
        Shard::open(cfg.clone(), now, out)
    }))
}

/// Builds the scenario's machine and runs the seed once; returns the digest
/// and the confirmed durable PUT counts.
pub fn run_seed(sc: &Scenario, seed: u64) -> Result<(u32, RunCounts), Failure> {
    match shard_runner(sc, seed) {
        Some(mut runner) => runner.run().map(|digest| (digest, runner.counts())),
        None => {
            let mut runner = toy_runner(sc, seed);
            runner.run().map(|digest| (digest, runner.counts()))
        }
    }
}

/// Runs the seed twice; different digests or counts are a failure with INV-13.
pub fn check_seed(sc: &Scenario, seed: u64) -> Result<RunCounts, Failure> {
    match (shard_runner(sc, seed), shard_runner(sc, seed)) {
        (Some(first), Some(second)) => check_pair(first, second),
        _ => check_with(|| toy_runner(sc, seed)),
    }
}

/// Builds two runners of one seed with `make` and checks them with `check_pair`.
fn check_with<M: Machine>(mut make: impl FnMut() -> Runner<M>) -> Result<RunCounts, Failure> {
    let first = make();
    let second = make();
    check_pair(first, second)
}

/// Runs `first`, then `second` against the running digests of `first`: the
/// first action whose digest differs, or different counts, fails with INV-13.
pub(crate) fn check_pair<M: Machine>(
    mut first: Runner<M>,
    mut second: Runner<M>,
) -> Result<RunCounts, Failure> {
    #[cfg(test)]
    PAIRS.with(|pairs| pairs.set(pairs.get() + 1));
    first.record = true;
    let a = first.run()?;
    let ca = first.counts();
    second.expect = Some(std::mem::take(&mut first.digests));
    let b = second.run()?;
    let cb = second.counts();
    if a != b {
        let detail = format!("digest {a:#010x} then {b:#010x}");
        return Err(second.fail(INV_13, detail));
    }
    if ca != cb {
        let detail = format!("counts {ca:?} then {cb:?}");
        return Err(second.fail(INV_13, detail));
    }
    Ok(ca)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use emberkv_core::api::{DiskView, Op};
    use emberkv_core::consts::{BLOCK, SEG_BASE};

    use super::*;
    use crate::checker::{CHECK_EVERY, CHECK_FULL_EVERY};
    use crate::scenario::{scenario, Chance};

    const SEED: u64 = 11;
    const STEPS: u32 = 200;
    const BLOCK_USIZE: usize = BLOCK as usize;

    /// The toy parameters with only STATS requests, no closing, no crash and
    /// no clock jump, so that a fake replying `Stats` to everything is correct.
    fn stats_sc() -> Scenario {
        Scenario {
            name: "unit",
            steps: STEPS,
            get_pct: 0,
            put_pct: 0,
            delete_pct: 0,
            close_conn: Chance::NEVER,
            crash: Chance::NEVER,
            clock_jump: Chance::NEVER,
            ..scenario("toy").expect("toy exists")
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Mode {
        /// Replies `Stats` to every request.
        Stats,
        NeverReply,
        /// `Fatal` while handling request n.
        FatalAt(u32),
        /// A `Write` at an odd offset while handling request n.
        OddWriteAt(u32),
        /// A `Read` of a length that is not a multiple of BLOCK at request n.
        BadReadAt(u32),
        /// A misaligned `Trim` at request n.
        BadTrimAt(u32),
        /// Writes block SEG_BASE at requests 1 and 2.
        SameBlockTwice,
        /// `Stopped` at request n, without replying.
        StopAt(u32),
        /// Replies 5 ms late, through `WakeAt`.
        Delayed,
        /// Never replies; asks for a tick every nanosecond.
        WakeForever,
        /// Booting until n wake-ups; a request while booting is fatal.
        Booting(u32),
        /// Booting forever with nothing pending.
        StuckBooting,
        /// Replies with the number of machines opened so far by this mode.
        Counter,
        /// Write, sync and read back a block at request 1; replies `Stats`.
        IoEcho,
        /// Replies `Stats`; `check_invariants` reports an INV-7 error.
        Broken,
        /// The opening emits a write whose shared window lies outside its buffer.
        BadWindowAtOpen,
        /// Two `WakeAt` for the same time at request 1; replies `Stats`; logs ticks.
        DoubleWake,
        /// Write, Trim, Write on block SEG_BASE at requests 1, 2, 3; replies `Stats`.
        WriteTrimWrite,
        /// The opening reads two blocks from SEG_BASE and emits, at once or (`true`) when
        /// the read is done, a `Trim` or a `Write` of one block, `block` blocks further.
        UnderRead {
            trim: bool,
            block: u64,
            wait: bool,
        },
        /// Replies `Stats`; in the second run (`true`) the reply to request n differs.
        DifferAt(bool, u32),
        /// The opening emits `Fatal`, then a write with a window outside its buffer.
        FatalThenBadWindowAtOpen,
        /// The opening writes block SEG_BASE twice, then a write with a bad window.
        RewriteThenBadWindowAtOpen,
        /// The opening emits a `Write` then a `Sync`; replies `Stats`.
        WriteSyncAtOpen,
        /// The opening emits a `WakeAt`; replies `Stats`.
        WakeAtOpen,
        /// The opening emits a valid `Write`, then `Fatal`.
        WriteFatalAtOpen,
    }

    const DELAY_NS: u64 = 5_000_000;
    const DOUBLE_WAKE_NS: u64 = 1_001;
    const BOOT_WAKE_NS: u64 = 1_000;
    static OPENED: AtomicU32 = AtomicU32::new(0);

    #[derive(Default)]
    struct Shared {
        /// (time, what) of every handled event.
        seen: RefCell<Vec<(Time, &'static str)>>,
        read_back: Cell<bool>,
    }

    struct Fake {
        mode: Mode,
        phase: Phase,
        requests: u32,
        wakes: u32,
        instance: u32,
        delayed: Vec<(u64, u64, u32)>,
        shared: Rc<Shared>,
    }

    fn pattern() -> AlignedBuf {
        let mut b = AlignedBuf::zeroed(BLOCK_USIZE).expect("one block");
        for (i, x) in b.as_mut_slice().iter_mut().enumerate() {
            *x = (i % 251) as u8;
        }
        b
    }

    /// A write at SEG_BASE whose shared window starts at the end of its one-block buffer.
    fn bad_window_write() -> Action {
        Action::Write {
            io: IoId(9),
            offset: SEG_BASE,
            buf: IoBuf::Shared {
                buf: Rc::new(pattern()),
                start: BLOCK,
                len: BLOCK,
            },
        }
    }

    /// A valid one-block write at SEG_BASE.
    fn block_write(io: u64) -> Action {
        Action::Write {
            io: IoId(io),
            offset: SEG_BASE,
            buf: IoBuf::Owned(pattern()),
        }
    }

    fn write_then_sync() -> Vec<Action> {
        vec![block_write(1), Action::Sync { io: IoId(2) }]
    }

    fn stats(conn: u64, req_id: u32, text: String) -> Action {
        Action::Reply {
            conn,
            req_id,
            resp: Response::Stats(text),
        }
    }

    /// The `Trim` or `Write` of `Mode::UnderRead`.
    fn over_read(trim: bool, block: u64) -> Action {
        let offset = SEG_BASE + block * u64::from(BLOCK);
        if trim {
            let len = u64::from(BLOCK);
            return Action::Trim { offset, len };
        }
        Action::Write {
            io: IoId(2),
            offset,
            buf: IoBuf::Owned(pattern()),
        }
    }

    impl Fake {
        fn open(mode: Mode, shared: Rc<Shared>, now: Time, out: &mut Vec<Action>) -> Fake {
            let phase = match mode {
                Mode::Booting(_) => {
                    out.push(Action::WakeAt {
                        mono_ns: now.mono_ns + BOOT_WAKE_NS,
                    });
                    Phase::Booting
                }
                Mode::StuckBooting => Phase::Booting,
                Mode::BadWindowAtOpen => {
                    out.push(bad_window_write());
                    Phase::Ready
                }
                Mode::FatalThenBadWindowAtOpen => {
                    out.push(Action::Fatal {
                        reason: "first".to_string(),
                    });
                    out.push(bad_window_write());
                    Phase::Ready
                }
                Mode::RewriteThenBadWindowAtOpen => {
                    out.push(block_write(1));
                    out.push(block_write(2));
                    out.push(bad_window_write());
                    Phase::Ready
                }
                Mode::WriteSyncAtOpen => {
                    out.extend(write_then_sync());
                    Phase::Ready
                }
                Mode::UnderRead { trim, block, wait } => {
                    out.push(Action::Read {
                        io: IoId(1),
                        offset: SEG_BASE,
                        len: 2 * BLOCK,
                    });
                    if !wait {
                        out.push(over_read(trim, block));
                    }
                    Phase::Ready
                }
                Mode::WakeAtOpen => {
                    out.push(Action::WakeAt {
                        mono_ns: now.mono_ns + BOOT_WAKE_NS,
                    });
                    Phase::Ready
                }
                Mode::WriteFatalAtOpen => {
                    out.push(block_write(1));
                    out.push(Action::Fatal {
                        reason: "after the write".to_string(),
                    });
                    Phase::Ready
                }
                _ => Phase::Ready,
            };
            let instance = if mode == Mode::Counter {
                OPENED.fetch_add(1, Ordering::SeqCst)
            } else {
                0
            };
            Fake {
                mode,
                phase,
                requests: 0,
                wakes: 0,
                instance,
                delayed: Vec::new(),
                shared,
            }
        }
    }

    impl Machine for Fake {
        fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
            let what = match &ev {
                Event::Request { .. } => "request",
                Event::WriteDone { .. } => "write-done",
                Event::SyncDone { .. } => "sync-done",
                Event::ReadDone { .. } => "read-done",
                _ => "other",
            };
            self.shared.seen.borrow_mut().push((now, what));
            match ev {
                Event::Request { conn, req_id, op } => {
                    self.requests += 1;
                    let n = self.requests;
                    if self.phase != Phase::Ready {
                        out.push(Action::Fatal {
                            reason: "request while not Ready".to_string(),
                        });
                        return;
                    }
                    assert_eq!(op, Op::Stats);
                    let block = SEG_BASE + u64::from(n) * u64::from(BLOCK);
                    match self.mode {
                        Mode::Stats
                        | Mode::Booting(_)
                        | Mode::Broken
                        | Mode::WriteSyncAtOpen
                        | Mode::UnderRead { .. }
                        | Mode::WakeAtOpen => out.push(stats(conn, req_id, String::new())),
                        Mode::Counter => out.push(stats(conn, req_id, self.instance.to_string())),
                        Mode::NeverReply | Mode::WakeForever => {}
                        Mode::FatalAt(k) if k == n => out.push(Action::Fatal {
                            reason: "boom".to_string(),
                        }),
                        Mode::OddWriteAt(k) if k == n => out.push(Action::Write {
                            io: IoId(1),
                            offset: block + 1,
                            buf: IoBuf::Owned(pattern()),
                        }),
                        Mode::BadReadAt(k) if k == n => out.push(Action::Read {
                            io: IoId(1),
                            offset: block,
                            len: BLOCK - 1,
                        }),
                        Mode::BadTrimAt(k) if k == n => out.push(Action::Trim {
                            offset: block + 512,
                            len: u64::from(BLOCK),
                        }),
                        Mode::SameBlockTwice if n <= 2 => out.push(Action::Write {
                            io: IoId(u64::from(n)),
                            offset: SEG_BASE,
                            buf: IoBuf::Owned(pattern()),
                        }),
                        Mode::StopAt(k) if k == n => {
                            self.phase = Phase::Stopped;
                            out.push(Action::Stopped);
                        }
                        Mode::Delayed => {
                            let due = now.mono_ns + DELAY_NS;
                            self.delayed.push((due, conn, req_id));
                            out.push(Action::WakeAt { mono_ns: due });
                        }
                        Mode::IoEcho => {
                            if n == 1 {
                                out.push(Action::Write {
                                    io: IoId(1),
                                    offset: SEG_BASE,
                                    buf: IoBuf::Shared {
                                        buf: Rc::new(pattern()),
                                        start: 0,
                                        len: BLOCK,
                                    },
                                });
                            }
                            out.push(stats(conn, req_id, String::new()));
                        }
                        Mode::DoubleWake => {
                            if n == 1 {
                                for _ in 0..2 {
                                    out.push(Action::WakeAt {
                                        mono_ns: now.mono_ns + DOUBLE_WAKE_NS,
                                    });
                                }
                            }
                            out.push(stats(conn, req_id, String::new()));
                        }
                        Mode::WriteTrimWrite => {
                            match n {
                                1 | 3 => out.push(Action::Write {
                                    io: IoId(u64::from(n)),
                                    offset: SEG_BASE,
                                    buf: IoBuf::Owned(pattern()),
                                }),
                                2 => out.push(Action::Trim {
                                    offset: SEG_BASE,
                                    len: u64::from(BLOCK),
                                }),
                                _ => {}
                            }
                            out.push(stats(conn, req_id, String::new()));
                        }
                        Mode::DifferAt(second, k) => {
                            let text = if second && n == k { "x" } else { "" };
                            out.push(stats(conn, req_id, text.to_string()));
                        }
                        _ => {}
                    }
                }
                Event::WriteDone { io, .. } if self.mode == Mode::IoEcho => {
                    out.push(Action::Sync { io: IoId(io.0 + 1) })
                }
                Event::SyncDone { .. } if self.mode == Mode::IoEcho => out.push(Action::Read {
                    io: IoId(3),
                    offset: SEG_BASE,
                    len: BLOCK,
                }),
                Event::ReadDone { result, .. } if self.mode == Mode::IoEcho => {
                    let same = result.is_ok_and(|b| b.as_slice() == pattern().as_slice());
                    if same {
                        self.shared.read_back.set(true);
                    } else {
                        out.push(Action::Fatal {
                            reason: "read back other bytes".to_string(),
                        });
                    }
                }
                Event::ReadDone { .. } => {
                    if let Mode::UnderRead {
                        trim,
                        block,
                        wait: true,
                    } = self.mode
                    {
                        out.push(over_read(trim, block));
                    }
                }
                _ => {}
            }
        }

        fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
            match self.mode {
                Mode::Delayed => {
                    let (due, later): (Vec<_>, Vec<_>) =
                        self.delayed.drain(..).partition(|d| d.0 <= now.mono_ns);
                    self.delayed = later;
                    for (_, conn, req_id) in due {
                        out.push(stats(conn, req_id, String::new()));
                    }
                }
                Mode::WakeForever => out.push(Action::WakeAt {
                    mono_ns: now.mono_ns + 1,
                }),
                Mode::DoubleWake => self.shared.seen.borrow_mut().push((now, "tick")),
                Mode::Booting(k) if self.phase == Phase::Booting => {
                    if now.mono_ns >= BOOT_WAKE_NS * u64::from(self.wakes + 1) {
                        self.wakes += 1;
                    }
                    if self.wakes >= k {
                        self.phase = Phase::Ready;
                    } else {
                        out.push(Action::WakeAt {
                            mono_ns: now.mono_ns + BOOT_WAKE_NS,
                        });
                    }
                }
                _ => {}
            }
        }

        fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
            if self.mode == Mode::Broken {
                Err("INV-7: broken slot".to_string())
            } else {
                Ok(())
            }
        }

        fn phase(&self) -> Phase {
            self.phase
        }
    }

    fn runner(sc: &Scenario, mode: Mode) -> (Runner<Fake>, Rc<Shared>) {
        let shared = Rc::new(Shared::default());
        let s = shared.clone();
        let r = Runner::new(sc, SEED, move |now, out| {
            Fake::open(mode, s.clone(), now, out)
        });
        (r, shared)
    }

    fn run(mode: Mode) -> Result<u32, Failure> {
        runner(&stats_sc(), mode).0.run()
    }

    fn fail(mode: Mode) -> Failure {
        match run(mode) {
            Ok(d) => panic!("{mode:?} passed with digest {d:#x}"),
            Err(f) => f,
        }
    }

    fn assert_failure(f: &Failure, inv: &str, step: u64) {
        assert_eq!(f.violation.inv, inv, "{f:?}");
        assert_eq!(f.seed, SEED);
        assert_eq!(f.scenario, "unit");
        assert_eq!(f.step, step, "{f:?}");
        assert!(f.trace.len() <= TRACE_LEN);
        assert_eq!(f.trace.len() as u64, step.min(TRACE_LEN as u64));
        if step > 0 {
            let last = f.trace.last().expect("a trace");
            assert!(last.starts_with(&format!("step={step} ")), "{last}");
        }
    }

    // The Sync of the copies is what the machine says it is; a Sync of a commit
    // makes the written copies durable and is none.
    #[test]
    fn the_copy_points_follow_the_machine_and_any_sync() {
        let mut t = SweepTrack::default();
        t.writes.push(IoId(1));
        t.on_write_done(IoId(1));
        assert!(t.holds(SweepPoint::CopyUnsynced) && !t.holds(SweepPoint::CopySync));
        t.on_sync(IoId(2));
        t.writes.push(IoId(3));
        t.on_write_done(IoId(3));
        t.on_sync_done(IoId(2));
        assert!(
            t.holds(SweepPoint::CopyUnsynced),
            "the second write is not covered"
        );
        t.on_sync(IoId(4));
        t.on_sync_done(IoId(4));
        assert!(!t.holds(SweepPoint::CopyUnsynced));
        let view = CleanView {
            copy_sync: true,
            ..CleanView::default()
        };
        assert!(t.see(view).is_ok());
        assert!(t.holds(SweepPoint::CopySync));
    }

    // The cleaner does not run during a shutdown: a crash that is to interrupt
    // one never waits for a step of the sweep.
    #[test]
    fn a_shutdown_crash_does_not_aim_at_the_sweep() {
        let mut r = shard_runner(&crate::scenario::scenario("cleaner").expect("exists"), 0)
            .expect("a shard");
        let swept = |aim: Option<Aim>| matches!(aim, Some(Aim::Sweep { .. }));
        assert!((0..200).all(|_| !swept(r.draw_aim(true))));
        assert!((0..200).any(|_| swept(r.draw_aim(false))));
    }

    #[test]
    fn correct_machine_passes() {
        let a = run(Mode::Stats).expect("passes");
        assert_eq!(run(Mode::Stats), Ok(a));
        let other = Runner::new(&stats_sc(), SEED + 1, |now, out| {
            Fake::open(Mode::Stats, Rc::new(Shared::default()), now, out)
        })
        .run();
        assert_ne!(other, Ok(a));
    }

    // Acceptance 5: a machine that never replies fails with INV-22 at the end.
    #[test]
    fn never_reply_is_inv_22() {
        let f = fail(Mode::NeverReply);
        assert_failure(&f, INV_22, u64::from(STEPS));
        assert_eq!(f.trace.len(), TRACE_LEN);
        assert!(f.trace[0].starts_with(&format!("step={} ", STEPS - 49)));
        assert!(f.violation.detail.contains("without a reply"));
    }

    // Acceptance 5: Fatal fails with FATAL at the step it was emitted.
    #[test]
    fn fatal_is_fatal() {
        let f = fail(Mode::FatalAt(5));
        assert_failure(&f, FATAL, 5);
        assert_eq!(f.violation.detail, "boom");
        assert!(f.trace[4].contains("Request"), "{}", f.trace[4]);
    }

    // Acceptance 5: a Write at an odd offset fails with IO.
    #[test]
    fn odd_write_is_io() {
        let f = fail(Mode::OddWriteAt(3));
        assert_failure(&f, IO, 3);
        assert!(f.violation.detail.starts_with("IO:"), "{f:?}");
    }

    #[test]
    fn bad_read_and_trim_are_io() {
        assert_failure(&fail(Mode::BadReadAt(4)), IO, 4);
        assert_failure(&fail(Mode::BadTrimAt(2)), IO, 2);
    }

    // SimDisk's INV-10 refusal fails the run with INV-10.
    #[test]
    fn rewrite_of_a_block_is_inv_10() {
        let f = fail(Mode::SameBlockTwice);
        assert_eq!(f.violation.inv, "INV-10", "{f:?}");
        assert!(f.violation.detail.starts_with("INV-10:"));
        let last = f.trace.last().expect("a trace");
        assert!(last.contains("Request"), "{last}");
    }

    // Stopped with requests still waiting: INV-22 at once.
    #[test]
    fn stopped_with_pending_requests_is_inv_22() {
        let f = fail(Mode::StopAt(3));
        assert_failure(&f, INV_22, 3);
        assert!(f.violation.detail.contains("Stopped"));
    }

    // Section 7: a trace line stays under 300 characters and shows what the
    // `Debug` of the event shows, for the largest key and value.
    #[test]
    fn trace_lines_are_short() {
        let item = WorkItem::Request {
            conn: u64::MAX,
            req_id: u32::MAX,
            op: Op::Put {
                class: Class::Durable,
                key: vec![0xEE; emberkv_core::consts::KEY_MAX],
                value: vec![0xA5; emberkv_core::consts::VAL_MAX],
                ttl_s: u32::MAX,
            },
            bad: false,
        };
        let line = format!(
            "step={} t={} {}",
            u32::MAX,
            u64::MAX,
            Ev::Work(item.clone()).seen()
        );
        assert!(line.len() < 300, "{} chars: {line}", line.len());
        for op in [
            Op::Get {
                class: Class::Cache,
                key: b"short".to_vec(),
            },
            Op::Delete {
                class: Class::Durable,
                key: vec![7; 40],
            },
            Op::Stats,
        ] {
            let item = WorkItem::Request {
                conn: 1,
                req_id: 2,
                op,
                bad: true,
            };
            assert_eq!(
                Ev::Work(item.clone()).seen().to_string(),
                format!("{item:?}")
            );
        }
        assert_eq!(
            Ev::Work(item.clone()).seen().to_string(),
            format!("{item:?}")
        );
        let close = WorkItem::CloseConn { conn: 3 };
        assert_eq!(
            Ev::Work(close.clone()).seen().to_string(),
            format!("{close:?}")
        );
    }

    // The scenario sets how often the checker looks at the machine.
    #[test]
    fn check_every_comes_from_the_scenario() {
        let sc = Scenario {
            check_every: 10,
            ..stats_sc()
        };
        let f = runner(&sc, Mode::Broken).0.run().expect_err("INV-7");
        assert_failure(&f, "INV-7", 10);
    }

    // The checker looks at the machine every CHECK_EVERY steps by default.
    #[test]
    fn full_checks_run_every_check_full_every_steps() {
        for (name, every) in [("durable-basic", CHECK_FULL_EVERY), ("cold-read", 32_768)] {
            assert_eq!(
                scenario(name).expect(name).check_full_every,
                every,
                "{name}"
            );
        }
    }

    // Finding 3 of review-T-4.4: Runner::new must wire sc.check_full_every into
    // Checker::full_every. Dropping `.full_every(sc.check_full_every)` falls back
    // to CHECK_FULL_EVERY (4096) and this test fails.
    #[test]
    fn runner_wires_check_full_every_into_checker() {
        struct Counting {
            full: Rc<Cell<u32>>,
            quick: Rc<Cell<u32>>,
        }
        impl Machine for Counting {
            fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
                if let Event::Request { conn, req_id, op } = ev {
                    let resp = match op {
                        Op::Get { .. } => Response::NotFound,
                        _ => Response::Stats(String::new()),
                    };
                    out.push(Action::Reply { conn, req_id, resp });
                }
            }
            fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}
            fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
                self.full.set(self.full.get() + 1);
                Ok(())
            }
            fn check_quick(&self, _disk: &dyn DiskView) -> Result<(), String> {
                self.quick.set(self.quick.get() + 1);
                Ok(())
            }
            fn phase(&self) -> Phase {
                Phase::Ready
            }
        }
        let sc = Scenario {
            steps: 30,
            check_every: 1_000,
            check_full_every: 7,
            ..stats_sc()
        };
        let full = Rc::new(Cell::new(0));
        let quick = Rc::new(Cell::new(0));
        let (f, q) = (full.clone(), quick.clone());
        Runner::new(&sc, SEED, move |_now, _out| Counting {
            full: f.clone(),
            quick: q.clone(),
        })
        .run()
        .expect("ok");
        // Steps 7, 14, 21, 28 plus the end-of-run check.
        assert_eq!(full.get(), 5);
        assert_eq!(quick.get(), 0);
    }

    // Batching: feeds multiple events through `handle` before one `tick`.
    #[test]
    fn batch_feeds_multiple_events_before_one_tick() {
        struct BatchSpy {
            run: Rc<Cell<u32>>,
            max_run: Rc<Cell<u32>>,
            ticks: Rc<Cell<u32>>,
            handles: Rc<Cell<u32>>,
        }
        impl Machine for BatchSpy {
            fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
                let r = self.run.get() + 1;
                self.run.set(r);
                self.max_run.set(self.max_run.get().max(r));
                self.handles.set(self.handles.get() + 1);
                if let Event::Request { conn, req_id, op } = ev {
                    let resp = match op {
                        Op::Get { .. } => Response::NotFound,
                        _ => Response::Stats(String::new()),
                    };
                    out.push(Action::Reply { conn, req_id, resp });
                }
            }
            fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {
                self.run.set(0);
                self.ticks.set(self.ticks.get() + 1);
            }
            fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
                Ok(())
            }
            fn phase(&self) -> Phase {
                Phase::Ready
            }
        }
        let sc = Scenario {
            steps: 60,
            batch_max: 8,
            ..stats_sc()
        };
        let (run, max_run, ticks, handles) = (
            Rc::new(Cell::new(0)),
            Rc::new(Cell::new(0)),
            Rc::new(Cell::new(0)),
            Rc::new(Cell::new(0)),
        );
        let (r, m, t, h) = (run.clone(), max_run.clone(), ticks.clone(), handles.clone());
        Runner::new(&sc, SEED, move |_now, _out| BatchSpy {
            run: r.clone(),
            max_run: m.clone(),
            ticks: t.clone(),
            handles: h.clone(),
        })
        .run()
        .expect("ok");
        assert_eq!(handles.get(), 60);
        assert!(max_run.get() > 1, "expected multi-event batches");
        assert!(
            ticks.get() < handles.get(),
            "expected fewer ticks than handles"
        );
    }

    // Batching: a check due mid-batch runs at its exact step, and a crash due
    // mid-batch stops the batch and reopens cleanly.
    #[test]
    fn batch_checks_and_crashes_mid_batch() {
        struct CrashCheckSpy {
            instance: u32,
            checks: Rc<RefCell<Vec<u32>>>,
            handles_in_instance: Rc<Cell<u32>>,
        }
        impl Machine for CrashCheckSpy {
            fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
                if self.instance == 0 {
                    self.handles_in_instance
                        .set(self.handles_in_instance.get() + 1);
                }
                if let Event::Request { conn, req_id, op } = ev {
                    let resp = match op {
                        Op::Get { .. } => Response::NotFound,
                        _ => Response::Stats(String::new()),
                    };
                    out.push(Action::Reply { conn, req_id, resp });
                }
            }
            fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}
            fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
                self.checks.borrow_mut().push(self.instance);
                Ok(())
            }
            fn phase(&self) -> Phase {
                Phase::Ready
            }
        }
        let sc = Scenario {
            steps: 50,
            batch_max: 16,
            check_every: 1000,
            check_full_every: 5,
            crash: Chance { num: 1, den: 10 },
            ..stats_sc()
        };
        let checks = Rc::new(RefCell::new(Vec::new()));
        let first_handles = Rc::new(Cell::new(0));
        let opened = Rc::new(Cell::new(0));
        let (c, fh, o) = (checks.clone(), first_handles.clone(), opened.clone());
        let mut r = Runner::new(&sc, 3, move |_now, _out| {
            let instance = o.get();
            o.set(instance + 1);
            CrashCheckSpy {
                instance,
                checks: c.clone(),
                handles_in_instance: fh.clone(),
            }
        });
        r.run().expect("ok");
        assert!(r.stats().crashes >= 1);
        assert!(checks.borrow().len() >= 10);

        // A check failing at step 5 inside a larger batch reports step 5.
        let fail_sc = Scenario {
            steps: 50,
            batch_max: 16,
            check_every: 5,
            check_full_every: 1000,
            ..stats_sc()
        };
        let f = runner(&fail_sc, Mode::Broken).0.run().expect_err("INV-7");
        assert_failure(&f, "INV-7", 5);
    }

    // Batching: a phase change (e.g. Shutdown -> Draining) ends the batch and
    // calls `tick` right away; `Fatal` stops the batch immediately.
    #[test]
    fn batch_ends_on_phase_change_and_close_conn_keeps_prior_reply() {
        struct PhaseSpy {
            phase: Phase,
            run: Rc<Cell<u32>>,
            ticks: Rc<Cell<u32>>,
            reqs: u32,
        }
        impl Machine for PhaseSpy {
            fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
                self.run.set(self.run.get() + 1);
                if let Event::Request { conn, req_id, .. } = ev {
                    self.reqs += 1;
                    if self.reqs == 3 {
                        self.phase = Phase::Draining;
                    }
                    out.push(Action::Reply {
                        conn,
                        req_id,
                        resp: Response::Stats(String::new()),
                    });
                }
            }
            fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {
                if self.phase == Phase::Draining {
                    // Record the tick right after the phase change.
                    self.ticks.set(self.ticks.get() + 1);
                    self.phase = Phase::Ready;
                }
                self.run.set(0);
            }
            fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
                Ok(())
            }
            fn phase(&self) -> Phase {
                self.phase
            }
        }
        let sc = Scenario {
            steps: 30,
            batch_max: 16,
            ..stats_sc()
        };
        let (run, ticks) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let (rn, tk) = (run.clone(), ticks.clone());
        Runner::new(&sc, 1, move |_now, _out| PhaseSpy {
            phase: Phase::Ready,
            run: rn.clone(),
            ticks: tk.clone(),
            reqs: 0,
        })
        .run()
        .expect("ok");
        assert_eq!(ticks.get(), 1);

        // Fatal at request 2 stops inside the batch at step 2.
        let fatal_sc = Scenario {
            steps: 30,
            batch_max: 16,
            ..stats_sc()
        };
        let f = runner(&fatal_sc, Mode::FatalAt(2))
            .0
            .run()
            .expect_err("fatal");
        assert_failure(&f, FATAL, 2);

        // A Request returning ERR_CORRUPT followed by ConnClosed in the same
        // batch must still be caught as INV-23 (replies execute before the
        // next event is popped).
        struct CorruptThenClose;
        impl Machine for CorruptThenClose {
            fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
                if let Event::Request { conn, req_id, .. } = ev {
                    out.push(Action::Reply {
                        conn,
                        req_id,
                        resp: Response::ErrCorrupt,
                    });
                }
            }
            fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}
            fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
                Ok(())
            }
            fn phase(&self) -> Phase {
                Phase::Ready
            }
        }
        let cc_sc = Scenario {
            steps: 40,
            batch_max: 16,
            conns: 1,
            close_conn: Chance { num: 1, den: 2 },
            ..stats_sc()
        };
        let f = Runner::new(&cc_sc, 1, |_now, _out| CorruptThenClose)
            .run()
            .expect_err("INV-23");
        assert_eq!(f.violation.inv, "INV-23");
    }

    #[test]
    fn structural_checks_run_every_check_every_steps() {
        let f = fail(Mode::Broken);
        assert_failure(&f, "INV-7", u64::from(CHECK_EVERY));
        assert_eq!(f.violation.detail, "INV-7: broken slot");
    }

    // T-2.6 review, finding 5: the structure is checked in full once more at
    // the end of every seed, however few steps it has and however rare the
    // periodic checks are.
    #[test]
    fn the_structure_is_checked_at_the_end_of_the_run() {
        let sc = Scenario {
            check_every: 1_000_000,
            ..stats_sc()
        };
        assert!(u64::from(sc.steps) < u64::from(CHECK_FULL_EVERY));
        assert!(runner(&sc, Mode::Stats).0.run().is_ok());
        let f = runner(&sc, Mode::Broken).0.run().expect_err("INV-7");
        assert_eq!(f.violation.inv, "INV-7");
        assert!(f.step >= u64::from(sc.steps), "{f:?}");
    }

    // After the scenario's steps the runner keeps processing events until
    // every request has its reply.
    #[test]
    fn late_replies_are_waited_for() {
        assert!(run(Mode::Delayed).is_ok());
    }

    // ... but for at most as many steps again.
    #[test]
    fn waiting_is_bounded() {
        let f = fail(Mode::WakeForever);
        assert_failure(&f, INV_22, 2 * u64::from(STEPS));
    }

    // Requests go in only once the machine is Ready.
    #[test]
    fn requests_wait_for_ready() {
        let (mut r, shared) = runner(&stats_sc(), Mode::Booting(3));
        assert!(r.run().is_ok());
        let seen = shared.seen.borrow();
        let first = seen.iter().find(|s| s.1 == "request").expect("requests");
        assert!(first.0.mono_ns >= 3 * BOOT_WAKE_NS);
        // The digest covers the opening's WakeAt: it differs from Mode::Stats
        // only by the actions of the boot.
        assert_ne!(run(Mode::Booting(3)), run(Mode::Stats));
    }

    #[test]
    fn stuck_while_opening_is_inv_19() {
        let f = fail(Mode::StuckBooting);
        assert_failure(&f, "INV-19", 0);
    }

    // Write, WriteDone, Sync, SyncDone, Read, ReadDone through SimDisk.
    #[test]
    fn io_reaches_the_disk() {
        let (mut r, shared) = runner(&stats_sc(), Mode::IoEcho);
        assert!(r.run().is_ok());
        assert!(shared.read_back.get());
        let seen = shared.seen.borrow();
        let kinds: Vec<&str> = seen
            .iter()
            .map(|s| s.1)
            .filter(|&k| k != "request")
            .collect();
        assert_eq!(kinds, vec!["write-done", "sync-done", "read-done"]);
    }

    // Child streams are forked in the order workload, latency, faults; the
    // clock is the event time and wall_s = base + whole seconds of mono_ns.
    #[test]
    fn clock_and_streams() {
        let sc = stats_sc();
        let (mut r, shared) = runner(&sc, Mode::IoEcho);
        assert!(r.run().is_ok());
        let seen = shared.seen.borrow();

        let mut root = Rng::new(SEED);
        let mut w = Workload::new(&sc, root.fork());
        let mut lat = root.fork();
        let (gap, _) = w.next_item();
        assert_eq!(seen[0], (time(gap, 0), "request"));
        let lat0 = uniform(&mut lat, sc.io_lat_min_ns, sc.io_lat_max_ns);
        let done = seen.iter().find(|s| s.1 == "write-done").expect("done");
        assert_eq!(done.0.mono_ns, gap + lat0);

        let mut last = 0;
        for (t, _) in seen.iter() {
            assert!(t.mono_ns >= last);
            last = t.mono_ns;
            assert_eq!(*t, time(t.mono_ns, 0));
        }
    }

    fn time(mono_ns: u64, jumps: u32) -> Time {
        Time {
            mono_ns,
            wall_s: WALL_BASE_S + (mono_ns / NS_PER_S) as u32 + jumps,
        }
    }

    // wall_s jumps by 1..=clock_jump_max_s after a step, with the scenario's chance.
    #[test]
    fn wall_clock_jumps() {
        let sc = Scenario {
            clock_jump: Chance::ALWAYS,
            clock_jump_max_s: 10,
            ..stats_sc()
        };
        let (mut r, shared) = runner(&sc, Mode::Stats);
        assert!(r.run().is_ok());
        let seen = shared.seen.borrow();
        let offset = |t: &Time| t.wall_s - WALL_BASE_S - (t.mono_ns / NS_PER_S) as u32;
        assert_eq!(offset(&seen[0].0), 0);
        let mut big = false;
        for pair in seen.windows(2) {
            let d = offset(&pair[1].0) - offset(&pair[0].0);
            assert!((1..=10).contains(&d), "jump of {d}");
            big |= d > 1;
        }
        assert!(big);
        assert_eq!(seen.len(), STEPS as usize);
    }

    // check_pair: same machine, same digests: Ok. A machine that differs from
    // run to run fails with INV-13 at the first step that differs.
    #[test]
    fn determinism_check() {
        let sc = stats_sc();
        assert_eq!(
            check_pair(runner(&sc, Mode::Stats).0, runner(&sc, Mode::Stats).0),
            Ok(RunCounts::default())
        );
        let f = check_pair(runner(&sc, Mode::Counter).0, runner(&sc, Mode::Counter).0)
            .expect_err("differs");
        assert_failure(&f, INV_13, 1);
        // A first-run failure is returned as is.
        let f = check_pair(runner(&sc, Mode::FatalAt(2)).0, runner(&sc, Mode::Stats).0)
            .expect_err("fails");
        assert_eq!(f.violation.inv, FATAL);
        // A second run that differs only at the end: INV-13 at its last step.
        let f = check_pair(runner(&sc, Mode::Stats).0, runner(&sc, Mode::Delayed).0)
            .expect_err("differs");
        assert_eq!(f.violation.inv, INV_13);
    }

    // Review 1, finding 2: a shared window outside its buffer is IO, before
    // the digest touches it, in debug and release builds alike.
    #[test]
    fn shared_window_outside_its_buffer_is_io() {
        let f = fail(Mode::BadWindowAtOpen);
        assert_failure(&f, IO, 0);
        assert!(f.violation.detail.starts_with("IO:"), "{f:?}");
    }

    // Review 2, finding 2: actions are handled in emitted order and the first
    // failure wins, in debug and release builds alike.
    #[test]
    fn first_failure_in_emitted_order_wins() {
        let f = fail(Mode::FatalThenBadWindowAtOpen);
        assert_failure(&f, FATAL, 0);
        assert_eq!(f.violation.detail, "first");
        let f = fail(Mode::RewriteThenBadWindowAtOpen);
        assert_failure(&f, "INV-10", 0);
        assert!(f.violation.detail.starts_with("INV-10:"), "{f:?}");
    }

    // Review 2, finding 4: the digest takes the actions of a batch in emitted order.
    #[test]
    fn digest_follows_emitted_order() {
        let (mut r, _) = runner(&stats_sc(), Mode::WriteSyncAtOpen);
        r.record = true;
        assert!(r.run().is_ok());
        let mut h = Crc32c::new();
        let actions = write_then_sync();
        actions[0].digest(&mut h);
        let after_write = h.finish();
        actions[1].digest(&mut h);
        let after_sync = h.finish();
        let marks = |end: bool| -> Vec<u32> {
            r.digests
                .iter()
                .filter(|m| m.step == 0 && m.end == end)
                .map(|m| m.digest)
                .collect()
        };
        assert_eq!(marks(false), vec![after_write, after_sync]);
        assert_eq!(marks(true), vec![after_sync]);
        // The other order gives another digest.
        let mut rev = Crc32c::new();
        actions[1].digest(&mut rev);
        actions[0].digest(&mut rev);
        assert_ne!(rev.finish(), after_sync);
    }

    // Review 2, finding 5: the jumps of wall_s come from the third child
    // stream: one `hit` draw, then `1 + below(clock_jump_max_s)`, after each step.
    #[test]
    fn clock_jumps_come_from_the_fault_stream() {
        const MAX_S: u32 = 10;
        let sc = Scenario {
            clock_jump: Chance::ALWAYS,
            clock_jump_max_s: MAX_S,
            ..stats_sc()
        };
        let (mut r, shared) = runner(&sc, Mode::Stats);
        assert!(r.run().is_ok());
        let seen = shared.seen.borrow();
        assert_eq!(seen.len(), STEPS as usize);

        let mut root = Rng::new(SEED);
        let _workload = root.fork();
        let _latency = root.fork();
        let mut faults = root.fork();
        let mut jumps = 0u32;
        for (t, _) in seen.iter() {
            assert_eq!(*t, time(t.mono_ns, jumps));
            assert!(Chance::ALWAYS.hit(&mut faults));
            jumps += 1 + faults.below(u64::from(MAX_S)) as u32;
        }
    }

    // Review 1, finding 3: wall_s carries the whole seconds of mono_ns.
    #[test]
    fn wall_clock_counts_whole_seconds() {
        let sc = Scenario {
            gap_min_ns: 400_000_000,
            gap_max_ns: 900_000_000,
            ..stats_sc()
        };
        let (mut r, shared) = runner(&sc, Mode::Stats);
        assert!(r.run().is_ok());
        let seen = shared.seen.borrow();
        for (t, _) in seen.iter() {
            assert_eq!(*t, time(t.mono_ns, 0));
        }
        let last = seen.last().expect("events").0;
        assert!(last.mono_ns >= 50 * NS_PER_S, "{last:?}");
        assert!(last.wall_s >= WALL_BASE_S + 50, "{last:?}");
    }

    // Review 1, finding 3: two WakeAt for the same time give one tick.
    #[test]
    fn duplicate_wake_at_gives_one_tick() {
        let (mut r, shared) = runner(&stats_sc(), Mode::DoubleWake);
        assert!(r.run().is_ok());
        let seen = shared.seen.borrow();
        // A tick right after a tick is a step without event: a wake-up.
        let lone: Vec<Time> = (1..seen.len())
            .filter(|&i| seen[i].1 == "tick" && seen[i - 1].1 == "tick")
            .map(|i| seen[i].0)
            .collect();
        let first = seen.iter().find(|s| s.1 == "request").expect("requests").0;
        assert_eq!(lone.len(), 1, "{lone:?}");
        assert_eq!(lone[0].mono_ns, first.mono_ns + DOUBLE_WAKE_NS);
    }

    // Review 1, finding 3: a valid Trim is carried out, so the block may be
    // written again (Write, Trim, Write on one block).
    #[test]
    fn trim_allows_writing_a_block_again() {
        assert!(run(Mode::WriteTrimWrite).is_ok());
    }

    // Review of T-5.3: the bytes under a `Read` in flight may not change. Next to it, or
    // once it is done, a `Trim` and a `Write` are fine.
    #[test]
    fn a_trim_or_write_under_a_read_in_flight_is_io() {
        for trim in [true, false] {
            for block in 0..3 {
                for wait in [true, false] {
                    let mode = Mode::UnderRead { trim, block, wait };
                    if wait || block == 2 {
                        assert!(run(mode).is_ok(), "{mode:?}");
                        continue;
                    }
                    let f = fail(mode);
                    assert_failure(&f, IO, 0);
                    let what = if trim { "IO: trim" } else { "IO: write" };
                    assert!(f.violation.detail.starts_with(what), "{f:?}");
                    let read = "while the read IoId(1) of 8192 bytes";
                    assert!(f.violation.detail.contains(read), "{f:?}");
                }
            }
        }
    }

    // Review 1 and 2, finding 4/3: check_seed runs the seed twice through the
    // comparing helper check_pair; run_seed runs it once. check_pair itself is
    // shown to compare by second_run_differing_at_step_7_is_inv_13.
    #[test]
    fn check_seed_runs_twice_and_compares() {
        let sc = scenario("toy").expect("toy exists");
        let runs = || RUNS.with(|r| r.get());
        let pairs = || PAIRS.with(|p| p.get());
        let (runs0, pairs0) = (runs(), pairs());
        let checked = check_seed(&sc, 0).expect("passes");
        assert!(checked.durable_puts_ok > 0 && checked.durable_puts_ok_after_reopen > 0);
        assert_eq!(runs() - runs0, 2);
        assert_eq!(pairs() - pairs0, 1);
        let (_, once) = run_seed(&sc, 0).expect("passes");
        assert_eq!(once, checked);
        assert_eq!(runs() - runs0, 3);
        assert_eq!(pairs() - pairs0, 1);
    }

    // Review 1, finding 4: the two runners check_seed builds are compared; a
    // reply that differs at step 7 of the second run is INV-13 at step 7.
    // Review 3, finding 1: check_seed hands the failure of its runs back to
    // the caller. Seven steps, every request a durable PUT, no closing, no
    // crash, all at once, fixed disk latency. Steps 1 to 3 open the toy
    // (T-1.9): the read of its empty log, then the wipe past the tail (its
    // WriteDone, its SyncDone). Steps 4 to 7 are four PUTs, each queued
    // behind the one before. The wait after the run allows seven more steps,
    // a WriteDone and a SyncDone per PUT, so the last WriteDone is at step
    // 14 and the fourth PUT is left without reply (INV-22 at step 14).
    #[test]
    fn check_seed_returns_the_failure() {
        let sc = Scenario {
            steps: 7,
            durable_pct: 100,
            get_pct: 0,
            put_pct: 100,
            delete_pct: 0,
            close_conn: Chance::NEVER,
            gap_min_ns: 0,
            gap_max_ns: 0,
            io_lat_min_ns: 10_000,
            io_lat_max_ns: 10_000,
            crash: Chance::NEVER,
            ..scenario("toy").expect("toy exists")
        };
        let f = check_seed(&sc, SEED).expect_err("the PUT has no reply");
        assert_eq!(f.violation.inv, INV_22, "{f:?}");
        assert_eq!((f.seed, f.scenario.as_str(), f.step), (SEED, "toy", 14));
        assert_eq!(run_seed(&sc, SEED), Err(f));
    }

    // Review 3, finding 2: each action is compared as soon as it is digested,
    // before it is carried out. The second run writes where the first asked
    // for a wake-up: INV-13 at that Write, not the FATAL that follows it.
    #[test]
    fn differing_action_is_caught_before_it_runs() {
        let sc = stats_sc();
        let f = check_pair(
            runner(&sc, Mode::WakeAtOpen).0,
            runner(&sc, Mode::WriteFatalAtOpen).0,
        )
        .expect_err("differs");
        assert_failure(&f, INV_13, 0);
        assert!(f.violation.detail.contains("end: false"), "{f:?}");
    }

    // Review 3, finding 2: the end of every step is compared too. The second
    // run emits nothing where the first emitted a WakeAt: INV-13 at the end
    // of step 0, not later.
    #[test]
    fn missing_action_is_caught_at_the_end_of_its_step() {
        let sc = stats_sc();
        let f = check_pair(runner(&sc, Mode::WakeAtOpen).0, runner(&sc, Mode::Stats).0)
            .expect_err("differs");
        assert_failure(&f, INV_13, 0);
        assert!(f.violation.detail.contains("end: true"), "{f:?}");
    }

    #[test]
    fn second_run_differing_at_step_7_is_inv_13() {
        let sc = stats_sc();
        let mut built = 0;
        let f = check_with(|| {
            built += 1;
            runner(&sc, Mode::DifferAt(built == 2, 7)).0
        })
        .expect_err("differs");
        assert_failure(&f, INV_13, 7);
        assert_eq!(built, 2);
        assert_eq!(
            check_with(|| runner(&sc, Mode::DifferAt(false, 7)).0),
            Ok(RunCounts::default())
        );
    }

    // INV-13 covers RunCounts too: differing counts between the two runs are
    // reported with INV-13 like a digest difference.
    #[test]
    fn check_pair_reports_count_mismatch_as_inv_13() {
        let sc = stats_sc();
        let (mut first, _) = runner(&sc, Mode::Stats);
        let (second, _) = runner(&sc, Mode::Stats);
        first.counts.durable_puts_ok = 1;
        let f = check_pair(first, second).expect_err("counts differ");
        assert_eq!(f.violation.inv, INV_13, "{f:?}");
        assert!(f.violation.detail.contains("counts"), "{f:?}");
    }

    // Runner counts durable PUTs answered OK overall and after the first reopen,
    // ignoring cache PUTs and durable DELETEs.
    #[test]
    fn counts_durable_puts_overall_and_after_reopen() {
        let sc = scenario("toy").expect("toy exists");
        let mut sum = RunCounts::default();
        for seed in 0..5 {
            let (_, c) = run_seed(&sc, seed).expect("passes");
            assert!(c.durable_puts_ok >= c.durable_puts_ok_after_reopen);
            sum.add(c);
        }
        assert!(sum.durable_puts_ok > sum.durable_puts_ok_after_reopen);
        assert!(sum.durable_puts_ok_after_reopen > 0);

        // No crashes -> after_reopen stays 0 while total is > 0.
        let no_crash = Scenario {
            crash: Chance::NEVER,
            ..sc.clone()
        };
        let (_, nc) = run_seed(&no_crash, 0).expect("passes");
        assert!(nc.durable_puts_ok > 0);
        assert_eq!(nc.durable_puts_ok_after_reopen, 0);

        // Cache-only -> both counts are 0.
        let cache_only = Scenario {
            durable_pct: 0,
            ..sc.clone()
        };
        let (_, cc) = run_seed(&cache_only, 0).expect("passes");
        assert_eq!(cc, RunCounts::default());

        // Durable DELETEs without PUTs -> both counts are 0.
        let deletes_only = Scenario {
            put_pct: 0,
            delete_pct: 50,
            ..sc
        };
        let (_, dc) = run_seed(&deletes_only, 0).expect("passes");
        assert_eq!(dc, RunCounts::default());
    }

    #[test]
    #[should_panic(expected = "called twice")]
    fn run_twice_panics() {
        let (mut r, _) = runner(&stats_sc(), Mode::Stats);
        let _ = r.run();
        let _ = r.run();
    }

    #[test]
    fn io_bytes_windows() {
        let b = pattern();
        assert_eq!(io_bytes(&IoBuf::Owned(b.clone())), Some(b.as_slice()));
        let rc = Rc::new(b.clone());
        let shared = IoBuf::Shared {
            buf: rc.clone(),
            start: 512,
            len: 1024,
        };
        assert_eq!(io_bytes(&shared), Some(&b.as_slice()[512..1536]));
        let outside = IoBuf::Shared {
            buf: rc,
            start: BLOCK - 1,
            len: 2,
        };
        assert_eq!(io_bytes(&outside), None);
    }

    #[test]
    fn labels() {
        assert_eq!((FATAL, IO, PANIC), ("FATAL", "IO", "PANIC"));
        assert_eq!((INV_10, INV_13, INV_19), ("INV-10", "INV-13", "INV-19"));
        assert_eq!(TRACE_LEN, 50);
    }

    /// Gets Ready after `BOOT_WAKES` wake-ups; answers every GET `NotFound`.
    struct SlowBoot {
        phase: Phase,
        wakes: u32,
    }

    const BOOT_WAKES: u32 = 2;

    impl Machine for SlowBoot {
        fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
            if let Event::Request { conn, req_id, .. } = ev {
                out.push(Action::Reply {
                    conn,
                    req_id,
                    resp: Response::NotFound,
                });
            }
        }
        fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
            if self.phase != Phase::Booting {
                return;
            }
            if self.wakes == BOOT_WAKES {
                self.phase = Phase::Ready;
            } else {
                self.wakes += 1;
                out.push(Action::WakeAt {
                    mono_ns: now.mono_ns + 1_000,
                });
            }
        }
        fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
            Ok(())
        }
        fn phase(&self) -> Phase {
            self.phase
        }
    }

    // Review 2, finding 5: the step count of an opening starts over at each
    // crash. A reopening takes BOOT_WAKES + 2 steps (the reopen, then
    // BOOT_WAKES + 1 wake-ups), and the bound lets exactly that pass. With a
    // crash after one step in three, many openings are cut short; if their
    // steps added up, the bound would be reached.
    #[test]
    fn opening_steps_start_over_at_each_crash() {
        let sc = Scenario {
            name: "unit",
            steps: 400,
            get_pct: 100,
            put_pct: 0,
            delete_pct: 0,
            keys_per_class: 2,
            collide_tags: false,
            close_conn: Chance::NEVER,
            crash: Chance { num: 1, den: 3 },
            ..scenario("toy").expect("toy exists")
        };
        let mut r = Runner::new(&sc, SEED, |_now, out| {
            out.push(Action::WakeAt { mono_ns: 0 });
            SlowBoot {
                phase: Phase::Booting,
                wakes: 0,
            }
        });
        r.open_steps_max = u64::from(BOOT_WAKES) + 2;
        assert_eq!(r.run().map(|_| ()), Ok(()));
    }
}

/// The superblock rules of INV-19 (`docs/sim.md` section 3), with a fake machine that
/// writes superblocks as a script says.
#[cfg(test)]
mod superblock_tests {
    use emberkv_core::superblock::{encode_superblock, pick_superblock, superblock_offset};
    use emberkv_core::types::SegId;

    use super::*;
    use crate::disk::CrashProfile;
    use crate::scenario::{scenario, Chance};

    const SEED: u64 = 5;
    const STORE_ID: [u8; 16] = [7; 16];
    const COPY_B: u64 = 4096;

    fn sc() -> Scenario {
        Scenario {
            name: "unit",
            steps: 50,
            get_pct: 0,
            put_pct: 0,
            delete_pct: 0,
            close_conn: Chance::NEVER,
            crash: Chance::NEVER,
            clock_jump: Chance::NEVER,
            ..scenario("toy").expect("toy exists")
        }
    }

    fn cfg() -> FormatConfig {
        FormatConfig {
            shard_id: 0,
            nshards: 1,
            ssd_segs: 4,
            nbuckets: 640,
        }
    }

    fn sb(sb_seq: u64) -> Superblock {
        Superblock {
            shard_id: 0,
            nshards: 1,
            store_id: STORE_ID,
            hash_seed: 1,
            ssd_segs: 4,
            nbuckets: 640,
            sb_seq,
            clean: false,
            ckpt_first_seg: None,
            d0_first_seg: SegId(0),
            ckpt_lsn: 0,
            wall_floor: 0,
            epoch: 0,
        }
    }

    fn sb_bytes(sb_seq: u64) -> Vec<u8> {
        let mut raw = [0u8; 4096];
        encode_superblock(&sb(sb_seq), &mut raw);
        raw.to_vec()
    }

    /// A write of superblock number `sb_seq` at `at`.
    fn write_at(at: u64, sb_seq: u64) -> Action {
        let mut buf = AlignedBuf::zeroed(4096).expect("one superblock");
        buf.as_mut_slice().copy_from_slice(&sb_bytes(sb_seq));
        Action::Write {
            io: IoId(100 + sb_seq),
            offset: at,
            buf: IoBuf::Owned(buf),
        }
    }

    /// Superblock number `sb_seq` where `formats.md` 8.1 puts it.
    fn write_sb(sb_seq: u64) -> Action {
        write_at(superblock_offset(sb_seq), sb_seq)
    }

    #[derive(Clone, Copy)]
    enum ReadyOn {
        Open,
        WriteDone,
        SyncDone,
    }

    /// Emits `open` at the opening, and a `Sync` after each `WriteDone`; `Ready` as `ready` says; after that, the first
    /// of `on_request` at its first request, and one of `on_sync` at each `SyncDone`.
    struct SbFake {
        phase: Phase,
        ready: ReadyOn,
        on_request: VecDeque<Vec<Action>>,
        on_sync: VecDeque<Vec<Action>>,
    }

    struct Script {
        open: Vec<Action>,
        ready: ReadyOn,
        on_request: Vec<Vec<Action>>,
        on_sync: Vec<Vec<Action>>,
    }

    impl Machine for SbFake {
        fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
            match ev {
                Event::Request { conn, req_id, .. } => {
                    out.push(Action::Reply {
                        conn,
                        req_id,
                        resp: Response::Stats(String::new()),
                    });
                    out.extend(self.on_request.pop_front().into_iter().flatten());
                }
                Event::WriteDone { io, .. } => {
                    // Every write is synced once it is done, as the core does.
                    out.push(Action::Sync {
                        io: IoId(io.0 + 100),
                    });
                    if matches!(self.ready, ReadyOn::WriteDone) {
                        self.phase = Phase::Ready;
                    }
                }
                Event::SyncDone { .. } => {
                    if matches!(self.ready, ReadyOn::SyncDone) && self.phase != Phase::Ready {
                        self.phase = Phase::Ready;
                    } else {
                        out.extend(self.on_sync.pop_front().into_iter().flatten());
                    }
                }
                _ => {}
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

    /// Runs the script on a disk `format` made, after `prepare` has had its turn.
    fn run(script: Script, prepare: impl FnOnce(&mut SimDisk)) -> Result<u32, Failure> {
        let mut script = Some(script);
        let mut r = Runner::new(&sc(), SEED, move |_now, out| {
            let s = script.take().expect("opened once");
            out.extend(s.open);
            SbFake {
                phase: if matches!(s.ready, ReadyOn::Open) {
                    Phase::Ready
                } else {
                    Phase::Booting
                },
                ready: s.ready,
                on_request: s.on_request.into(),
                on_sync: s.on_sync.into(),
            }
        });
        r.format_disk(&cfg(), STORE_ID, 1);
        prepare(&mut r.disk);
        r.run()
    }

    fn script(open: Vec<Action>, ready: ReadyOn) -> Script {
        Script {
            open,
            ready,
            on_request: Vec::new(),
            on_sync: Vec::new(),
        }
    }

    fn breach(result: Result<u32, Failure>, text: &str) {
        let f = result.expect_err("a breach of INV-19");
        assert_eq!(f.violation.inv, INV_19, "{f:?}");
        assert!(f.violation.detail.contains(text), "{f:?}");
    }

    // Legal: first opening after `format`, and copies alternating, each synced first.
    #[test]
    fn alternating_synced_writes_pass() {
        let mut s = script(vec![write_sb(3)], ReadyOn::SyncDone);
        s.on_request = vec![vec![write_sb(4)]];
        s.on_sync = vec![vec![write_sb(5)], vec![write_sb(6)]];
        assert_eq!(run(s, |_| {}).map(|_| ()), Ok(()));
    }

    #[test]
    fn ready_at_once_on_a_fresh_store_passes() {
        assert!(run(script(Vec::new(), ReadyOn::Open), |_| {}).is_ok());
    }

    // Legal: a copy damaged on purpose. Either the damaged copy is the one to write
    // next, or it was the newest and the older one is the highest valid.
    #[test]
    fn a_damaged_copy_is_written_over_without_alarm() {
        let damage = |disk: &mut SimDisk| disk.poke(COPY_B + 100, &[0xFF; 8]);
        let s = script(vec![write_sb(2)], ReadyOn::SyncDone);
        assert_eq!(run(s, damage).map(|_| ()), Ok(()));
        assert!(run(script(Vec::new(), ReadyOn::Open), damage).is_ok());
    }

    #[test]
    fn writing_the_only_valid_copy_is_a_breach() {
        let damage = |disk: &mut SimDisk| disk.poke(COPY_B + 100, &[0xFF; 8]);
        let s = script(vec![write_sb(3)], ReadyOn::SyncDone);
        breach(run(s, damage), "durable but invalid");
    }

    // Breach (a): the newest copy is overwritten instead of the older one.
    #[test]
    fn overwriting_the_newest_copy_is_a_breach() {
        let s = script(vec![write_at(COPY_B, 3)], ReadyOn::SyncDone);
        breach(run(s, |_| {}), "the newest durable one");
    }

    // Breach (a) again: the other copy is still in flight.
    #[test]
    fn writing_while_the_other_copy_is_in_flight_is_a_breach() {
        let s = script(vec![write_sb(3), write_sb(4)], ReadyOn::SyncDone);
        breach(run(s, |_| {}), "copy 1 is not durable");
    }

    #[test]
    fn a_write_over_both_copies_is_a_breach() {
        let mut buf = AlignedBuf::zeroed(8192).expect("two superblocks");
        buf.as_mut_slice()[..4096].copy_from_slice(&sb_bytes(3));
        let both = Action::Write {
            io: IoId(7),
            offset: 0,
            buf: IoBuf::Owned(buf),
        };
        breach(
            run(script(vec![both], ReadyOn::SyncDone), |_| {}),
            "both superblock copies",
        );
    }

    // Breach (b): `Ready` before the new superblock is synced.
    #[test]
    fn ready_before_the_sync_is_a_breach() {
        let open = vec![write_sb(3)];
        breach(
            run(script(open, ReadyOn::WriteDone), |_| {}),
            "the newest on the disk, is not durable",
        );
    }

    // The check at a crash and after a `SyncDone`: one durable valid copy is enough,
    // and a copy being overwritten does not count.
    #[test]
    fn one_durable_valid_copy_is_enough_at_a_crash() {
        let mut disk = SimDisk::new(SEG_BASE);
        for (at, seq) in [(0, 1), (COPY_B, 2)] {
            let token = disk.submit_write(at, &sb_bytes(seq)).expect("inside");
            disk.complete_write(token);
        }
        let token = disk.submit_sync();
        disk.complete_sync(token);
        assert_eq!(superblock_problem(&disk, true, None), Ok(()));
        // Copy A is being overwritten: copy B counts.
        disk.submit_write(0, &sb_bytes(3)).expect("inside");
        assert_eq!(superblock_problem(&disk, true, None), Ok(()));
        // Copy B too: none is durable.
        disk.submit_write(COPY_B, &sb_bytes(4)).expect("inside");
        assert!(superblock_problem(&disk, true, None).is_err());
        assert_eq!(superblock_problem(&disk, false, None), Ok(()));
    }

    // Legal: a crash in the middle of a superblock write, whatever its fate.
    #[test]
    fn a_crash_during_the_write_gives_no_alarm() {
        let profiles = [(100, 0, 0), (0, 100, 0), (0, 0, 100), (0, 0, 0)];
        for (seed, (lose_pct, torn_pct, holes_pct)) in profiles.into_iter().enumerate() {
            let mut disk = SimDisk::new(SEG_BASE);
            for (at, seq) in [(0, 1), (COPY_B, 2)] {
                let token = disk
                    .submit_write(at, &sb_bytes(seq))
                    .expect("inside the file");
                disk.complete_write(token);
            }
            let token = disk.submit_sync();
            disk.complete_sync(token);
            // Number 3 goes to copy A: allowed, copy B is durable and the newest.
            assert_eq!(superblock_write_problem(&disk, 0, 4096, None), Ok(()));
            let token = disk.submit_write(0, &sb_bytes(3)).expect("inside the file");
            disk.complete_write(token);
            assert!(superblock_ready_problem(&disk, None).is_err());
            let profile = CrashProfile {
                lose_pct,
                torn_pct,
                holes_pct,
            };
            disk.crash(&mut Rng::new(seed as u64), &profile);
            assert_eq!(superblock_ready_problem(&disk, None), Ok(()), "{profile:?}");
            // The reopened machine takes the newest valid copy and writes the next number.
            let best = pick_superblock(&disk.read(0, 4096), &disk.read(COPY_B, 4096))
                .expect("a valid copy");
            let next = superblock_offset(best.sb_seq + 1);
            assert_eq!(
                superblock_write_problem(&disk, next, 4096, None),
                Ok(()),
                "{profile:?}"
            );
        }
    }

    /// A disk with superblock number 5 in copy A and 6 in copy B, both durable.
    fn two_copies() -> SimDisk {
        let mut disk = SimDisk::new(SEG_BASE);
        for (at, seq) in [(0, 5), (COPY_B, 6)] {
            let token = disk
                .submit_write(at, &sb_bytes(seq))
                .expect("inside the file");
            disk.complete_write(token);
        }
        let token = disk.submit_sync();
        disk.complete_sync(token);
        disk
    }

    // The lost copy is injected also in a scenario with no other read fault, and for
    // every read that covers a byte of it.
    #[test]
    fn the_unreadable_copy_fails_without_other_read_faults() {
        let mut r = toy_runner(&sc(), SEED);
        assert!(!r.sc.injects_read_faults());
        r.sb_unreadable = Some(1);
        assert_eq!(r.read_fate(COPY_B, 4096), ReadFault::Err);
        assert_eq!(r.read_fate(0, 8192), ReadFault::Err);
        assert_eq!(r.read_fate(0, 4096), ReadFault::None);
    }

    // Only the comparison with the unreadable copy's number is dropped for its repair.
    #[test]
    fn a_repair_keeps_the_rest_of_the_write_check() {
        let mut disk = two_copies();
        let lost = Some(1);
        assert_eq!(superblock_write_problem(&disk, COPY_B, 4096, lost), Ok(()));
        assert!(superblock_write_problem(&disk, COPY_B, 4096, None).is_err());
        assert!(superblock_write_problem(&disk, 0, 8192, Some(0)).is_err());
        // The other copy is not durable.
        disk.submit_write(0, &sb_bytes(7)).expect("inside the file");
        assert!(superblock_write_problem(&disk, COPY_B, 4096, lost).is_err());
    }

    #[test]
    fn an_unreadable_copy_does_not_count_as_valid() {
        let mut disk = two_copies();
        // Over the only readable copy, which is older than the unreadable one.
        assert_eq!(superblock_write_problem(&disk, 0, 4096, None), Ok(()));
        assert!(superblock_write_problem(&disk, 0, 4096, Some(1)).is_err());
        assert!(superblock_ready_problem(&disk, Some(1)).is_err());
        disk.submit_write(0, &sb_bytes(7)).expect("inside the file");
        assert_eq!(superblock_problem(&disk, true, None), Ok(()));
        assert!(superblock_problem(&disk, true, Some(1)).is_err());
    }

    #[test]
    fn a_checkpoint_in_effect_wants_both_copies_to_name_it() {
        let mut disk = two_copies();
        let named = durable_copy(&disk, 0).expect("copy A");
        let (first, lsn) = (named.ckpt_first_seg.map(|s| s.0), named.ckpt_lsn);
        assert_eq!(superblock_effect_problem(&disk, first, lsn), Ok(()));
        // One copy still names the checkpoint before.
        assert!(superblock_effect_problem(&disk, first, lsn + 1).is_err());
        let mut newer = named.clone();
        newer.ckpt_lsn += 1;
        newer.sb_seq += 2;
        let mut bytes = [0; SB_SIZE as usize];
        encode_superblock(&newer, &mut bytes);
        let at = superblock_offset(newer.sb_seq);
        let token = disk.submit_write(at, &bytes).expect("inside the file");
        disk.complete_write(token);
        let token = disk.submit_sync();
        disk.complete_sync(token);
        let e = superblock_effect_problem(&disk, first, lsn + 1).expect_err("one copy");
        assert!(e.contains("names"), "{e}");
    }

    #[test]
    fn a_mirrored_store_is_ready_with_two_agreeing_copies() {
        let mut disk = two_copies();
        assert_eq!(superblock_mirror_problem(&disk), Ok(()));
        disk.poke(COPY_B + 100, &[0xFF; 8]);
        assert!(superblock_mirror_problem(&disk).is_err());
    }
}

#[cfg(test)]
mod ckpt_tests {
    use emberkv_core::consts::{SEG_BASE, SEG_SIZE};
    use emberkv_core::record::{encode_seg_header, SegHeader};
    use emberkv_core::types::SegId;

    use super::*;
    use crate::scenario::scenario;

    /// A segment's first block: a valid header of `stream`, then zeros.
    fn first_block(stream: Stream) -> Vec<u8> {
        let head = SegHeader {
            stream,
            seg_id: SegId(0),
            created_s: 1,
            seg_seq: 1,
            first_lsn: 1,
            next_seg: None,
            epoch: 1,
            store_id: 7,
            chain_seq: 0,
        };
        let mut bytes = vec![0u8; BLOCK as usize];
        encode_seg_header(&head, &mut bytes);
        bytes
    }

    fn seg_at(n: u64) -> u64 {
        SEG_BASE + n * u64::from(SEG_SIZE)
    }

    // The five cases of `write_kind`.
    #[test]
    fn write_kind_of_each_kind() {
        let blank = vec![0u8; BLOCK as usize];
        assert_eq!(write_kind(0, &blank), WriteKind::Superblock);
        assert_eq!(write_kind(SB_SIZE, &blank), WriteKind::Superblock);
        assert_eq!(
            write_kind(SEG_BASE - 4096, &first_block(Stream::Ckpt)),
            WriteKind::Superblock
        );
        assert_eq!(
            write_kind(seg_at(1), &first_block(Stream::Ckpt)),
            WriteKind::Ckpt
        );
        assert_eq!(
            write_kind(seg_at(1), &first_block(Stream::C(3))),
            WriteKind::Cache
        );
        assert_eq!(
            write_kind(seg_at(2), &first_block(Stream::D0)),
            WriteKind::Commit
        );
        assert_eq!(
            write_kind(seg_at(2), &first_block(Stream::D1)),
            WriteKind::Commit
        );
        assert_eq!(
            write_kind(seg_at(2), &first_block(Stream::RamNew)),
            WriteKind::Commit
        );
        // No valid header at the start of a segment: a commit.
        assert_eq!(write_kind(seg_at(2), &blank), WriteKind::Commit);
        // A header in the middle of a segment is no header.
        let at = seg_at(2) + u64::from(BLOCK);
        assert_eq!(
            write_kind(at, &first_block(Stream::Ckpt)),
            WriteKind::Commit
        );
        assert_eq!(
            write_kind(at, &first_block(Stream::C(0))),
            WriteKind::Commit
        );
        // A header with a flipped bit is no header.
        let mut bad = first_block(Stream::Ckpt);
        bad[10] ^= 1;
        assert_eq!(write_kind(seg_at(2), &bad), WriteKind::Commit);
    }

    fn runner() -> Runner<ToyStore> {
        let sc = scenario("toy").expect("toy exists");
        toy_runner(&sc, 1)
    }

    // A CKPT segment written in several pieces: the later pieces are CKPT writes too, until
    // the segment is trimmed or written again as something else.
    #[test]
    fn later_writes_into_a_ckpt_segment_are_ckpt_writes() {
        let mut r = runner();
        let mid = seg_at(4) + u64::from(BLOCK);
        let blank = vec![0u8; BLOCK as usize];
        assert_eq!(r.classify(mid, &blank), WriteKind::Commit);
        assert_eq!(
            r.classify(seg_at(4), &first_block(Stream::Ckpt)),
            WriteKind::Ckpt
        );
        assert_eq!(r.classify(mid, &blank), WriteKind::Ckpt);
        // Another segment is not affected.
        assert_eq!(
            r.classify(seg_at(5) + u64::from(BLOCK), &blank),
            WriteKind::Commit
        );
        // A trim of a neighbour changes nothing; a trim of the segment does.
        r.forget_ckpt_segs(seg_at(5), u64::from(SEG_SIZE));
        assert_eq!(r.classify(mid, &blank), WriteKind::Ckpt);
        r.forget_ckpt_segs(seg_at(3), 2 * u64::from(SEG_SIZE));
        assert_eq!(r.classify(mid, &blank), WriteKind::Commit);
        // Written again from its start as a D0 segment: a commit.
        assert_eq!(
            r.classify(seg_at(4), &first_block(Stream::Ckpt)),
            WriteKind::Ckpt
        );
        assert_eq!(
            r.classify(seg_at(4), &first_block(Stream::D0)),
            WriteKind::Commit
        );
        assert_eq!(r.classify(mid, &blank), WriteKind::Commit);
    }

    const A: IoId = IoId(1);
    const B: IoId = IoId(2);
    const C: IoId = IoId(3);
    const D: IoId = IoId(4);

    // The steps of "Life of a checkpoint", in the order of the table.
    #[test]
    fn the_points_follow_the_life_of_a_checkpoint() {
        let mut t = CkptTrack::default();
        assert_eq!(t.point(), None);
        // `Fill` before the first write: nothing is known yet.
        t.begin_step();
        t.on_write(A, WriteKind::Ckpt, Some(3));
        assert_eq!(t.point(), Some(CkptPoint::BeforeSync));
        // `Wait` -> `Fill`: nothing in flight, the checkpoint goes on.
        t.begin_step();
        assert_eq!(t.on_write_done(A), Some(WriteKind::Ckpt));
        assert_eq!(t.point(), Some(CkptPoint::BetweenWrites));
        // The second segment: the last write.
        t.begin_step();
        t.on_write(B, WriteKind::Ckpt, Some(4));
        assert_eq!(t.point(), Some(CkptPoint::BeforeSync));
        // Its `WriteDone` emits the CKPT `Sync` in the same handle.
        t.begin_step();
        let cause = t.on_write_done(B);
        t.on_sync(C, cause);
        assert_eq!(t.point(), Some(CkptPoint::SyncInFlight));
        // Its `SyncDone` emits the superblock `Write` in the same handle.
        t.begin_step();
        assert_eq!(t.on_sync_done(C), SyncEnd::Ckpt);
        t.on_write(D, WriteKind::Superblock, None);
        assert_eq!(t.point(), Some(CkptPoint::AfterSync));
        t.begin_step();
        assert_eq!(t.point(), Some(CkptPoint::SbWriteInFlight));
        // The superblock `WriteDone` emits its `Sync`.
        t.begin_step();
        let cause = t.on_write_done(D);
        assert_eq!(cause, Some(WriteKind::Superblock));
        t.on_sync(IoId(5), cause);
        assert_eq!(t.point(), Some(CkptPoint::SbSyncInFlight));
        // Its `SyncDone` emits the mirror `Write`, and that one its `Sync`.
        t.begin_step();
        assert_eq!(t.on_sync_done(IoId(5)), SyncEnd::Other);
        t.on_write(D, WriteKind::Superblock, None);
        assert_eq!(t.point(), Some(CkptPoint::SbWriteInFlight));
        t.begin_step();
        let cause = t.on_write_done(D);
        t.on_sync(IoId(6), cause);
        assert_eq!(t.point(), Some(CkptPoint::SbSyncInFlight));
        // It takes effect after two CKPT segments.
        t.begin_step();
        assert_eq!(t.on_sync_done(IoId(6)), SyncEnd::Effect { segs: 2 });
        assert_eq!(t.point(), Some(CkptPoint::AfterEffect));
        for _ in 1..AFTER_EFFECT_STEPS {
            t.begin_step();
            assert_eq!(t.point(), Some(CkptPoint::AfterEffect));
        }
        t.begin_step();
        assert_eq!(t.point(), None);
    }

    // A `Sync` of a commit, an unknown `IoId` and a superblock `Write` of the opening are
    // no part of a checkpoint, even when they come in a step of one.
    #[test]
    fn what_is_not_the_checkpoint_is_not_tracked() {
        let mut t = CkptTrack::default();
        t.on_write(A, WriteKind::Commit, Some(1));
        t.on_write(B, WriteKind::Cache, Some(2));
        assert_eq!(t.point(), None);
        assert_eq!(t.on_write_done(A), None);
        assert_eq!(t.on_write_done(IoId(99)), None);
        // A `Sync` emitted in the handle of a commit `WriteDone`: no cause.
        t.on_sync(C, None);
        assert_eq!(t.on_sync_done(C), SyncEnd::Other);
        assert_eq!(t.on_sync_done(IoId(98)), SyncEnd::Other);
        assert_eq!(t.point(), None);
        // A superblock write of the checkpoint alone (no CKPT write) still counts.
        t.on_write(D, WriteKind::Superblock, None);
        assert_eq!(t.point(), Some(CkptPoint::SbWriteInFlight));
    }

    #[test]
    fn only_a_completed_shutdown_can_keep_the_latest_cache_value() {
        for clean in [true, false] {
            let mut r = runner();
            let now = r.time();
            let key = b"cache key".to_vec();
            let value = 1u64.to_le_bytes().to_vec();
            let put = Op::Put {
                class: Class::Cache,
                key: key.clone(),
                value: value.clone(),
                ttl_s: 0,
            };
            r.checker.on_request(1, 1, &put, now, Phase::Ready, false);
            r.checker.on_reply(1, 1, &Response::Ok, now).unwrap();
            r.mode = Mode::Stopping;

            if clean {
                r.out.push(Action::Stopped);
                r.execute(now).unwrap();
                r.finish_shutdown().unwrap();
                r.open_machine(true).unwrap();
            } else {
                r.crash(CrashKind::Shutdown).unwrap();
            }
            let resp = Response::Value(value);
            let result = r
                .checker
                .observe_after_restart(Class::Cache, &key, &resp, now);
            if clean {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err().inv, "INV-4");
            }
        }
    }

    #[test]
    fn a_queued_request_is_not_delivered_after_shutdown() {
        let mut r = runner();
        r.mode = Mode::Stopping;
        r.feeding = true;
        r.queue.push(
            r.now_ns,
            Ev::Work(WorkItem::Request {
                conn: 1,
                req_id: 1,
                op: Op::Stats,
                bad: false,
            }),
        );

        assert!(r.pop_runnable().is_none());
    }

    #[test]
    fn a_crash_due_on_the_stopped_step_does_not_interrupt_shutdown() {
        struct StopOnTick(Phase);

        impl Machine for StopOnTick {
            fn handle(&mut self, _now: Time, _ev: Event, _out: &mut Vec<Action>) {}

            fn tick(&mut self, _now: Time, out: &mut Vec<Action>) {
                self.0 = Phase::Stopped;
                out.push(Action::Stopped);
            }

            fn check_invariants(
                &self,
                _disk: &dyn emberkv_core::api::DiskView,
            ) -> Result<(), String> {
                Ok(())
            }

            fn phase(&self) -> Phase {
                self.0
            }
        }

        let sc = scenario("toy").unwrap();
        let mut r = Runner::new(&sc, 0, |_, _| StopOnTick(Phase::Draining));
        r.machine = Some(StopOnTick(Phase::Draining));
        r.mode = Mode::Stopping;
        r.feeding = true;
        r.stop_crash_at = Some(1);
        r.queue.push(r.now_ns, Ev::Wake { at: r.now_ns });

        assert!(r.step_once(false).unwrap());
        assert_eq!(r.stats.shutdowns, 1);
        assert_eq!(r.stats.crash_in_stopping, 0);
    }

    #[test]
    fn clean_stop_discards_unsynced_writes_even_if_crashes_keep_them() {
        let mut r = runner();
        r.sc.crash_profile = crate::disk::CrashProfile {
            lose_pct: 0,
            torn_pct: 0,
            holes_pct: 0,
        };
        let bytes = vec![0x5a; BLOCK as usize];
        let offset = seg_at(1);
        let stable = r.disk.submit_write(offset, &bytes).unwrap();
        r.disk.complete_write(stable);
        let sync = r.disk.submit_sync();
        r.disk.complete_sync(sync);
        let pending_offset = offset + u64::from(BLOCK);
        let pending = r.disk.submit_write(pending_offset, &bytes).unwrap();
        r.disk.complete_write(pending);

        r.mode = Mode::Stopping;
        r.out.push(Action::Stopped);
        r.execute(r.time()).unwrap();
        r.finish_shutdown().unwrap();

        assert_eq!(r.disk.read(offset, BLOCK), bytes);
        assert!(r
            .disk
            .read(pending_offset, BLOCK)
            .iter()
            .all(|&byte| byte == 0));
    }

    #[test]
    fn cancelled_checkpoint_is_not_an_aim_point_or_part_of_the_next_checkpoint() {
        let mut r = runner();
        r.mode = Mode::Running;
        let kind = r.classify(seg_at(3), &first_block(Stream::Ckpt));
        r.ck.on_write(A, kind, Some(3));
        assert_eq!(r.ck.on_write_done(A), Some(WriteKind::Ckpt));
        assert_eq!(r.ck.point(), Some(CkptPoint::BetweenWrites));

        r.out.push(Action::Trim {
            offset: seg_at(3),
            len: u64::from(SEG_SIZE),
        });
        r.execute(r.time()).unwrap();
        assert_eq!(
            r.ck.point(),
            None,
            "the only segment of the attempt was freed"
        );

        r.ck.on_write(A, WriteKind::Ckpt, Some(4));
        let cause = r.ck.on_write_done(A);
        r.ck.on_sync(B, cause);
        assert_eq!(r.ck.on_sync_done(B), SyncEnd::Ckpt);
        r.ck.on_write(C, WriteKind::Superblock, None);
        let cause = r.ck.on_write_done(C);
        r.ck.on_sync(D, cause);
        assert_eq!(r.ck.on_sync_done(D), SyncEnd::Other);
        // The mirror copy (D-38).
        r.ck.on_write(C, WriteKind::Superblock, None);
        let cause = r.ck.on_write_done(C);
        r.ck.on_sync(D, cause);
        assert_eq!(r.ck.on_sync_done(D), SyncEnd::Effect { segs: 1 });
    }

    #[test]
    fn a_shutdown_that_never_ends_is_no_missing_reply() {
        let mut r = runner();
        r.mode = Mode::Stopping;
        let f = r.no_stopped();
        assert_eq!(f.violation.inv, SHUTDOWN);
        let now = r.time();
        r.checker
            .on_request(1, 1, &Op::Stats, now, Phase::Ready, false);
        let f = r.no_stopped();
        assert_eq!(f.violation.inv, "INV-22");
        assert!(f.violation.detail.contains("without a reply"));
    }

    #[test]
    fn a_clean_restart_keeps_the_aim_of_a_planned_crash_that_is_due() {
        let mut r = runner();
        let aim = Aim::At {
            target: CkptPoint::SyncInFlight,
            left: 7,
        };
        r.plan_aim = Some(aim);
        r.stop_aim = Some(aim);
        r.forget_checkpoint();
        assert_eq!(r.plan_aim, Some(aim));
        assert_eq!(r.stop_aim, None);
    }

    #[test]
    fn the_shutdown_crash_comes_at_any_length_of_a_shutdown() {
        let mut r = runner();
        r.sc.steps = 100_000;
        r.sc.ckpt = Some(crate::scenario::CkptModes {
            d0_bytes: 48 * 1024,
            max_interval_s: 1,
            pages_per_tick: 1,
            wide_pct: 0,
            wide_nbuckets: 16_384,
            aim_pct: 0,
            aim_wait: 0,
            shutdowns_min: 0,
            shutdowns_max: 0,
            shutdown_crash_pct: 100,
            warm_crash_pct: 0,
            warm_crash_window: 30,
        });
        let mut after = Vec::new();
        for _ in 0..400 {
            r.begin_shutdown().unwrap();
            after.push(r.stop_crash_at.expect("drawn") - r.step);
        }
        assert!(after.iter().all(|&a| a >= 1));
        let longest = after.iter().max().copied().unwrap_or(0);
        assert!(longest > 1_000, "the longest was {longest}");
        assert!(after.iter().filter(|&&a| a <= 48).count() > 100);
        // Never past the end of the workload.
        r.sc.steps = 10;
        r.begin_shutdown().unwrap();
        assert!(r.stop_crash_at.expect("drawn") <= 10);
    }

    // Every point has an index of its own, in the order of `ALL`.
    #[test]
    fn point_indexes() {
        for (i, p) in CkptPoint::ALL.iter().enumerate() {
            assert_eq!(p.index(), i);
        }
        assert_eq!(CkptPoint::ALL.len(), CKPT_POINTS);
        assert!(CkptPoint::ALL.windows(2).all(|w| w[0] < w[1]));
    }
}
