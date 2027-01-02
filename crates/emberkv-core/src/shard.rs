//! The shard state machine (`docs/architecture.md` sections 4.1 and 4.2).
//!
//! `handle` routes requests to `ops` and I/O completions to the D0 log and to the
//! checkpoint; `tick` starts commits, runs eviction from RAM and goes on with the
//! checkpoint (`sched`, `ram`, `ckpt`). After `Shutdown` the shard is `Draining`
//! until every operation that arrived before has been answered and a running
//! checkpoint is over. It flushes the C streams and takes a clean checkpoint
//! before `Stopped`. An I/O error on the write path is `Fatal`.

use std::cell::OnceCell;
use std::collections::{BTreeMap, VecDeque};

use emberkv_buf::AlignedBuf;

use crate::api::{
    Action, CleanView, DiskView, Event, IoError, IoId, Machine, Phase, Response, ShardConfig,
};
use crate::check;
use crate::check_cleaner;
use crate::ckpt::Checkpointer;
use crate::cleaner::Cleaner;
use crate::commit::{D0Log, InstallMark};
use crate::consts::{RAM_SEGS_MIN, RAM_SEGS_MIN_SSD, RAM_SEG_BASE, SEG_ID_BITS};
use crate::cstream::CacheStreams;
use crate::drain::Drain;
use crate::dstream::CopyStreams;
use crate::index::Index;
use crate::io::{IoPurpose, IoTable};
use crate::ops::{Ghost, KeyLocks, OpId, OpTable};
use crate::ram::Evictor;
use crate::recover::Boot;
use crate::segtab::{Fifo, SegTab};
use crate::space::SpaceWait;
use crate::stats::Stats;
use crate::superblock::Superblock;
use crate::types::{Addr, Class, KeyHash, Lsn, SegId, Time};

/// Number of events prefetched together in [`Shard::handle_batch`].
const PREFETCH_CHUNK: usize = 32;

/// Most RAM segments a shard can address: RAM segment ids, from
/// `RAM_SEG_BASE` up, must fit in the `SEG_ID_BITS` bits of an address.
/// `SegTab::new` refuses more, so `open` turns a larger `ram_segs` into `Fatal`.
const RAM_SEGS_ADDRESSABLE: u32 = (1 << SEG_ID_BITS) - RAM_SEG_BASE;

/// Epoch of every record and segment header of a RAM-only shard.
const RAM_ONLY_EPOCH: u32 = 0;

/// Which completion event an I/O came back with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Done {
    Write,
    Sync,
}

/// One shard: the index, the segment table and the RAM areas, driven by
/// `handle` and `tick`.
pub struct Shard {
    pub(crate) cfg: ShardConfig,
    pub(crate) phase: Phase,
    /// Largest store time seen; store time is `max(now.wall_s, wall_floor)`.
    pub(crate) wall_floor: u32,
    /// The opening of the store in progress, while `Booting`.
    pub(crate) boot: Option<Boot>,
    /// `Shutdown` came while `Booting`.
    pub(crate) shutdown_seen: bool,
    /// Some only while `Draining` in a shard with a file.
    pub(crate) drain: Option<Drain>,
    /// Epoch of this run, written into new cache records. `segs` and `d0` hold
    /// the same value for the segment headers and the durable records.
    pub(crate) epoch: u32,
    pub(crate) index: Index,
    pub(crate) segs: SegTab,
    /// The open `RAM_NEW` segment, if any.
    pub(crate) open_new: Option<SegId>,
    /// The new area, oldest first: sealed `RAM_NEW` segments, and the images of
    /// sealed D0 segments that are durable.
    pub(crate) new_area: Fifo,
    /// The open `RAM_HOT` segment, if any.
    pub(crate) open_hot: Option<SegId>,
    /// Sealed `RAM_HOT` segments, oldest first: the hot area.
    pub(crate) hot_area: Fifo,
    /// Eviction from RAM in progress.
    pub(crate) evict: Evictor,
    pub(crate) locks: KeyLocks,
    /// Operations that wait for I/O or for a key lock.
    pub(crate) ops: OpTable,
    /// The waiting operation that holds each key lock, so that the INV-24 check
    /// finds it without walking `ops`.
    pub(crate) holders: BTreeMap<u64, OpId>,
    /// Durable writes waiting for a free SSD segment (`space.rs`).
    pub(crate) wait: SpaceWait,
    /// The first breach of INV-24 seen where it happened.
    pub(crate) lock_violation: OnceCell<String>,
    /// Durable writes whose commit is not over, in LSN order.
    pub(crate) committing: VecDeque<(Lsn, OpId)>,
    /// I/O actions in flight.
    pub(crate) io: IoTable,
    /// The D0 log; `None` in a RAM-only shard.
    pub(crate) d0: Option<D0Log>,
    /// The superblock in effect. `None` in a RAM-only shard and while `Booting`.
    pub(crate) sb: Option<Superblock>,
    /// The checkpoint in effect and the one being written.
    pub(crate) ckpt: Checkpointer,
    /// `ckpt_lsn` of the checkpoint in effect; 0 while there is none.
    pub(crate) ckpt_lsn: Lsn,
    /// The segment that holds the replay point of the checkpoint in effect, or
    /// of the replay that opened the store. INV-11: it stays in the D0 chain.
    pub(crate) ckpt_replay: Option<SegId>,
    /// Install mark and uninstalled D0 LSNs (`docs/architecture.md` section 12.2).
    pub(crate) install: InstallMark,
    /// The first segment of the D0 chain.
    pub(crate) d0_first: SegId,
    /// Where `check_chain` starts to count LSNs: a D0 segment, and the LSN before
    /// its first record. `(d0_first, 0)` without a checkpoint: with one, the LSNs
    /// of the segments before the replay segment are not known.
    pub(crate) d0_base: (SegId, Lsn),
    /// `mono_ns` of `open`.
    pub(crate) opened_ns: u64,
    /// D0 segments that are sealed and not durable yet, in chain order.
    pub(crate) d0_closing: VecDeque<SegId>,
    /// D0 records not submitted yet.
    pub(crate) d0_unsubmitted: u64,
    pub(crate) ghost: Ghost,
    pub(crate) cstreams: CacheStreams,
    /// D1 and D2, the streams of the cleaner.
    pub(crate) copies: CopyStreams,
    /// The sweep in progress.
    pub(crate) cleaner: Cleaner,
    pub(crate) stats: Stats,
    /// Scratch buffer for copying a record between segments.
    pub(crate) copy_buf: Vec<u8>,
    /// Cache slots pointing into RAM_NEW or RAM_HOT.
    pub(crate) cache_ram_slots: u64,
    /// Set when a PUT (or durable write) is refused with `ERR_FULL` for lack of
    /// RAM right after `urgent_victim` returned a victim (a bug in urgent
    /// eviction). Not in `Stats`; `check_quick` and `check_invariants` report it.
    pub(crate) urgent_evict_failed: Option<String>,
}

impl Shard {
    /// Opens a shard. A RAM-only shard is `Ready` on return and emits nothing.
    /// A shard with a file is `Booting` and reads its superblocks (`recover`).
    /// A configuration the shard cannot run emits `Fatal` and leaves it
    /// `Stopped`: `ram_segs` below `RAM_SEGS_MIN` (`RAM_SEGS_MIN_SSD` with a
    /// file) or above what an address can name.
    pub fn open(cfg: ShardConfig, now: Time, out: &mut Vec<Action>) -> Shard {
        let (least, name) = if cfg.ram_only {
            (RAM_SEGS_MIN, "RAM_SEGS_MIN")
        } else {
            (RAM_SEGS_MIN_SSD, "RAM_SEGS_MIN_SSD")
        };
        let fatal = if cfg.ram_segs < least {
            Some(format!("ram_segs {} below {name} {least}", cfg.ram_segs))
        } else if cfg.ram_segs > RAM_SEGS_ADDRESSABLE {
            Some(format!(
                "ram_segs {} above {RAM_SEGS_ADDRESSABLE}, the most an address can name",
                cfg.ram_segs
            ))
        } else {
            None
        };
        let (phase, index, segs) = match fatal {
            Some(reason) => {
                out.push(Action::Fatal { reason });
                (Phase::Stopped, Index::new(0), SegTab::new(0, 0, 0))
            }
            // The superblock says how large both are.
            None if !cfg.ram_only => (Phase::Booting, Index::new(0), SegTab::new(0, 0, 0)),
            None => (
                Phase::Ready,
                Index::new(cfg.nbuckets),
                SegTab::new(cfg.ram_segs, 0, 0),
            ),
        };
        let area = || {
            if phase != Phase::Stopped {
                Fifo::for_ram(cfg.ram_segs)
            } else {
                Fifo::new()
            }
        };
        let (new_area, hot_area) = (area(), area());
        let mut shard = Shard {
            cfg,
            phase,
            wall_floor: 0,
            boot: None,
            shutdown_seen: false,
            drain: None,
            epoch: RAM_ONLY_EPOCH,
            index,
            segs,
            open_new: None,
            new_area,
            open_hot: None,
            hot_area,
            evict: Evictor::new(),
            locks: KeyLocks::new(),
            ops: OpTable::new(),
            holders: BTreeMap::new(),
            wait: SpaceWait::default(),
            lock_violation: OnceCell::new(),
            committing: VecDeque::new(),
            io: IoTable::new(),
            d0: None,
            sb: None,
            ckpt: Checkpointer::default(),
            ckpt_lsn: 0,
            ckpt_replay: None,
            install: InstallMark::new(0),
            d0_first: SegId(0),
            d0_base: (SegId(0), 0),
            opened_ns: now.mono_ns,
            d0_closing: VecDeque::new(),
            d0_unsubmitted: 0,
            ghost: Ghost::new(),
            cstreams: CacheStreams::default(),
            copies: CopyStreams::default(),
            cleaner: Cleaner::default(),
            stats: Stats::default(),
            copy_buf: Vec::new(),
            cache_ram_slots: 0,
            urgent_evict_failed: None,
        };
        shard.advance_wall(now);
        if shard.phase == Phase::Booting {
            shard.start_boot(out);
        }
        shard.refresh_gauges();
        shard
    }

    /// A `Ready` shard with a file of `ssd_segs` segments and an empty D0 log,
    /// as opening a new store leaves it, without the I/O of the start.
    #[cfg(test)]
    pub(crate) fn ready_with_d0(cfg: ShardConfig, ssd_segs: u32, epoch: u32, now: Time) -> Shard {
        let ram_only = ShardConfig {
            ram_only: true,
            ..cfg
        };
        let mut out = Vec::new();
        let mut shard = Shard::open(ram_only, now, &mut out);
        assert!(out.is_empty(), "open emitted {out:?}");
        shard.cfg.ram_only = false;
        shard.epoch = epoch;
        shard.segs = SegTab::new(shard.cfg.ram_segs, ssd_segs, 0xABCD);
        shard.segs.set_epoch(epoch);
        let first = shard
            .segs
            .reserve_ssd(crate::types::Stream::D0)
            .expect("enough SSD segments");
        shard.d0 = Some(D0Log::new(first, epoch));
        shard.d0_first = first;
        shard.d0_base = (first, 0);
        shard.sb = Some(Superblock {
            shard_id: shard.cfg.shard_id,
            nshards: shard.cfg.nshards,
            store_id: 0xABCDu128.to_le_bytes(),
            hash_seed: shard.cfg.hash_seed,
            ssd_segs,
            nbuckets: shard.cfg.nbuckets,
            // `format` writes 1 and 2, the opening 3.
            sb_seq: 3,
            clean: false,
            ckpt_first_seg: None,
            d0_first_seg: first,
            ckpt_lsn: 0,
            wall_floor: now.wall_s,
            epoch,
        });
        shard.ckpt.last_ns = now.mono_ns;
        shard.refresh_gauges();
        shard
    }

    /// Processes one event.
    pub fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        self.handle_event(now, ev, None, true, out);
        self.audit_departed();
    }

    /// Processes a batch of events in order, issuing non-binding two-stage CPU
    /// prefetch hints (index buckets, then candidate records) across chunks of
    /// ready requests before executing them. Produces identical actions,
    /// ordering, and state to calling [`Shard::handle`] on each event in turn.
    pub fn handle_batch(&mut self, now: Time, events: &mut Vec<Event>, out: &mut Vec<Action>) {
        if events.len() <= 1 || self.phase != Phase::Ready {
            for ev in events.drain(..) {
                self.handle(now, ev, out);
            }
            return;
        }
        let mut drain = events.drain(..);
        let mut hashes: [Option<(KeyHash, Class, bool)>; PREFETCH_CHUNK] = [None; PREFETCH_CHUNK];
        while !drain.as_slice().is_empty() {
            let chunk_len = drain.as_slice().len().min(PREFETCH_CHUNK);
            if self.phase == Phase::Ready && chunk_len > 1 {
                // Stage 1: hash keys once and prefetch primary index buckets
                // (and ghost slots for cache PUTs).
                for (i, ev) in drain.as_slice()[..chunk_len].iter().enumerate() {
                    hashes[i] = match ev {
                        Event::Request { op, .. } => self.prefetch_op_stage1(op),
                        _ => None,
                    };
                }
                // Stage 2: inspect primary buckets and prefetch overflow
                // buckets and candidate RAM records.
                for item in hashes[..chunk_len].iter().flatten() {
                    self.prefetch_op_stage2(item.0, item.1, item.2);
                }
            } else {
                hashes[..chunk_len].fill(None);
            }
            for pre in hashes[..chunk_len].iter().copied() {
                let Some(ev) = drain.next() else {
                    break;
                };
                let prehashed = (self.phase == Phase::Ready)
                    .then(|| pre.map(|(h, class, _)| (h, class)))
                    .flatten();
                self.handle_event(now, ev, prehashed, false, out);
                self.audit_departed();
            }
        }
        drop(drain);
        self.refresh_gauges();
    }

    fn handle_event(
        &mut self,
        now: Time,
        ev: Event,
        prehashed: Option<(KeyHash, Class)>,
        refresh_gauges: bool,
        out: &mut Vec<Action>,
    ) {
        if self.phase == Phase::Stopped {
            return;
        }
        match ev {
            Event::Request { conn, req_id, op } => {
                // Store time when the request reached the shard.
                let now = self.store_time(now);
                let refused = match self.phase {
                    Phase::Booting => Some(Response::ErrNotReady),
                    Phase::Draining | Phase::Stopped => Some(Response::ErrShuttingDown),
                    Phase::Ready => None,
                };
                match refused {
                    Some(resp) => out.push(Action::Reply { conn, req_id, resp }),
                    None => {
                        if self.wait.is_full() {
                            self.wake_waiting(now, out);
                        }
                        self.submit_request_with_hash(conn, req_id, op, prehashed, now, out);
                    }
                }
            }
            Event::Shutdown => match self.phase {
                Phase::Booting => self.shutdown_seen = true,
                Phase::Ready => self.begin_draining(),
                Phase::Draining | Phase::Stopped => {}
            },
            Event::ConnClosed { conn } => self.forget_conn(conn),
            Event::ReadDone { io, result } => self.read_done(io, result, now, out),
            Event::WriteDone { io, result } => self.io_done(Done::Write, io, result, now, out),
            Event::SyncDone { io, result } => self.io_done(Done::Sync, io, result, now, out),
        }
        if !self.wait.is_empty() {
            self.wake_waiting_now(now, out);
        }
        if self.phase == Phase::Draining {
            self.drain_step(now, out);
        }
        if refresh_gauges {
            self.refresh_gauges();
        }
    }

    /// A `Read` completed. An id this shard is not waiting for is ignored.
    fn read_done(
        &mut self,
        io: IoId,
        result: Result<AlignedBuf, IoError>,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        let Some(purpose) = self.io.take(io) else {
            return;
        };
        let now = self.store_time(now);
        match purpose {
            IoPurpose::BootRead { item, reread } => {
                self.boot_read_done(item, reread, result, now, out);
            }
            IoPurpose::GetRead { op } => self.get_read_done(op, result, now, out),
            IoPurpose::VerifyRead {
                op,
                addr,
                span,
                reread,
            } => self.verify_read_done(op, addr, span, reread, result, now, out),
            IoPurpose::CacheRead {
                seg,
                seg_seq,
                reread,
            } => self.cache_read_done(seg, seg_seq, reread, result, out),
            IoPurpose::CleanRead { seg, seg_seq } => {
                self.clean_read_done(seg, seg_seq, result, out);
            }
            _ => self.fail(&format!("{purpose:?} completed as a read"), out),
        }
    }

    /// A `Write` or `Sync` completed. An id this shard is not waiting for is
    /// ignored. An error stops the shard: nothing is retried (section 18).
    fn io_done(
        &mut self,
        done: Done,
        io: IoId,
        result: Result<(), IoError>,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        let Some(purpose) = self.io.take(io) else {
            return;
        };
        if let Err(e) = result {
            return self.fail(&format!("{purpose:?} failed: {e:?}"), out);
        }
        let now = self.store_time(now);
        match (done, purpose, self.d0.as_mut()) {
            (Done::Write, IoPurpose::CommitWrite, Some(d0)) => d0.on_write_done(io, out),
            (Done::Sync, IoPurpose::CommitSync, Some(d0)) => {
                let durable_lsn = d0.on_sync_done(io, &mut self.segs);
                self.queue_durable_d0();
                self.complete_durable(durable_lsn, now, out);
                if self.phase != Phase::Stopped {
                    // The next commit starts at once (section 10.2 step 5).
                    self.pump_commit(out);
                }
            }
            (Done::Write, IoPurpose::CacheWrite { seg, seg_seq }, _) => {
                self.cache_write_done(seg, seg_seq);
            }
            // Two things write a superblock, and never both: the opening, which is
            // over before `Ready`, and the checkpoint.
            (Done::Write, IoPurpose::SbWrite, _) if self.boot.is_some() => {
                self.superblock_written(out);
            }
            (Done::Sync, IoPurpose::SbSync, _) if self.boot.is_some() => {
                self.superblock_synced(now, out);
            }
            (Done::Write, IoPurpose::CkptWrite { seg, seg_seq }, _) => {
                self.ckpt_write_done(seg, seg_seq, now, out);
            }
            (Done::Write, IoPurpose::CopyWrite { seg, seg_seq }, _) => {
                self.copy_write_done(seg, seg_seq);
                self.ckpt_copies_step(now, out);
            }
            (Done::Sync, IoPurpose::CopySync, _) => {
                self.copies_synced();
                self.ckpt_copies_step(now, out);
            }
            // The `Sync` of a checkpoint never touches the D0 log, even when it
            // happened to cover the writes of the commit in flight.
            (Done::Sync, IoPurpose::CkptSync, _) => self.ckpt_synced(now, out),
            (Done::Write, IoPurpose::SbWrite, _) => self.ckpt_sb_written(out),
            (Done::Sync, IoPurpose::SbSync, _) => self.ckpt_sb_synced(now, out),
            _ => self.fail(&format!("{purpose:?} completed as {done:?}"), out),
        }
    }

    /// Stops the shard for good, without `Stopped` (section 4.2).
    pub(crate) fn fail(&mut self, reason: &str, out: &mut Vec<Action>) {
        self.drain = None;
        self.phase = Phase::Stopped;
        out.push(Action::Fatal {
            reason: reason.to_string(),
        });
    }

    /// Advances background work (`docs/architecture.md` section 15), in a
    /// `Ready` or `Draining` shard.
    pub fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        if matches!(self.phase, Phase::Ready | Phase::Draining) {
            let now = self.store_time(now);
            // Before the background jobs, whose first one commits what this appends.
            self.wake_waiting(now, out);
            self.run_background(now, out);
            self.drain_step(now, out);
            self.wake_background(now, out);
            self.refresh_gauges();
        }
        self.audit_departed();
    }

    /// INV-24 for the slots that left their address in this call: none was one
    /// that the holder of its key lock has saved.
    fn audit_departed(&mut self) {
        if !self.locks.queues.is_empty() {
            if let Some(detail) = self.departed_violation() {
                let _ = self.lock_violation.set(detail);
            }
        }
        self.index.clear_departed();
    }

    pub(crate) fn departed_violation(&self) -> Option<String> {
        if self.locks.queues.is_empty() {
            return None;
        }
        self.index.departed().iter().find_map(|&(lock, addr)| {
            if !self.locks.is_held(lock) {
                return None;
            }
            let id = *self.holders.get(&lock)?;
            let pending = self.ops.get(id)?;
            let (probe, mut saved) = check::saved_addrs(pending)?;
            saved.extend(self.io.iter().filter_map(|p| match *p {
                IoPurpose::VerifyRead { op, addr, .. } if op == id => Some(addr),
                _ => None,
            }));
            let gone = saved.contains(&addr) && self.index.find_slot(probe, addr).is_none();
            gone.then(|| format!("INV-24: missing slot at {addr:?} for key lock {lock:#x}"))
        })
    }

    /// Checks the structural invariants, reading every record whole (`check.rs`).
    pub fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String> {
        check::check_invariants(self, disk)
    }

    /// The same invariants, reading only the header and key of each record (`check.rs`).
    pub fn check_quick(&self, disk: &dyn DiskView) -> Result<(), String> {
        check::check_quick(self, disk)
    }

    /// Current lifecycle stage.
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// The counters, current values included.
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// The segment table, for tests and tools that look at the store.
    pub fn segtab(&self) -> &SegTab {
        &self.segs
    }

    /// Largest LSN such that every durable command up to it has been installed.
    pub fn install_mark(&self) -> Lsn {
        self.install.mark()
    }

    /// Issued durable LSNs not yet installed, mapped to their D0 record address.
    pub fn uninstalled_lsns(&self) -> &BTreeMap<Lsn, Addr> {
        self.install.uninstalled()
    }

    /// `ckpt_lsn` of the checkpoint in effect; 0 while there is none.
    pub fn ckpt_lsn(&self) -> Lsn {
        self.ckpt_lsn
    }

    /// Open cache streams, for tests and tools that look at the store.
    pub fn cstreams(&self) -> &CacheStreams {
        &self.cstreams
    }

    /// Store time at `now`: `max(now.wall_s, wall_floor)`, which also becomes
    /// the new `wall_floor` (`docs/architecture.md` section 4.1).
    pub(crate) fn advance_wall(&mut self, now: Time) -> u32 {
        self.wall_floor = self.wall_floor.max(now.wall_s);
        self.wall_floor
    }

    /// `now` with store time in `wall_s` (`advance_wall`).
    pub(crate) fn store_time(&mut self, now: Time) -> Time {
        Time {
            mono_ns: now.mono_ns,
            wall_s: self.advance_wall(now),
        }
    }

    /// Copies the current-value counters from the structures they describe.
    pub(crate) fn refresh_gauges(&mut self) {
        self.stats.segs_free = u64::from(self.segs.ssd_free());
        self.stats.ram_segs_used = u64::from(self.segs.ram_used());
        self.stats.segs_pending = u64::from(self.segs.pending_free_count());
        self.stats.index_used_slots = self.index.used_slots();
        self.stats.index_overflow_buckets = u64::from(self.index.overflow_buckets());
        self.stats.index_bytes = self.index.memory_bytes();
    }
}

impl Machine for Shard {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        Shard::handle(self, now, ev, out);
    }

    fn handle_batch(&mut self, now: Time, events: &mut Vec<Event>, out: &mut Vec<Action>) {
        Shard::handle_batch(self, now, events, out);
    }

    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        Shard::tick(self, now, out);
    }

    fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String> {
        Shard::check_invariants(self, disk)
    }

    fn check_quick(&self, disk: &dyn DiskView) -> Result<(), String> {
        Shard::check_quick(self, disk)
    }

    fn phase(&self) -> Phase {
        Shard::phase(self)
    }

    fn clean_view(&self) -> CleanView {
        check_cleaner::clean_view(self)
    }

    fn check_key_locks(&self) -> Result<(), String> {
        // What `handle` and `tick` found, and what no call has audited yet.
        match self.lock_violation.get().cloned() {
            Some(detail) => Err(detail),
            None => self.departed_violation().map_or(Ok(()), Err),
        }
    }

    fn mirrors_superblock(&self) -> bool {
        true
    }

    fn skew_rec_live(&mut self, draw: u64) -> bool {
        check_cleaner::skew_rec_live(self, draw)
    }
}

/// Helpers shared by the unit tests of the shard modules.
#[cfg(test)]
pub(crate) mod testkit {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use crate::api::{IoBuf, Op};
    use crate::consts::{
        BLOCK, CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD, SB_SIZE,
        SEG_BASE, SEG_SIZE, VAL_MAX,
    };
    use crate::ops::{key_hash_of, lock_key};
    use crate::segtab::SegState;
    use crate::superblock::{encode_superblock, superblock_offset};
    use crate::types::{Class, Stream};

    /// Hash seed of the test configurations.
    pub const SEED: u64 = 0x5EED;
    /// Connection every test request comes on.
    pub const CONN: u64 = 3;

    /// A RAM-only, single-shard configuration.
    pub fn cfg(ram_segs: u32) -> ShardConfig {
        ShardConfig {
            shard_id: 0,
            ram_segs,
            ram_only: true,
            nshards: 1,
            hash_seed: SEED,
            nbuckets: 64,
            ckpt_d0_bytes: CKPT_D0_BYTES,
            ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
            ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
            no_ttl_classes: false,
        }
    }

    /// A time with wall clock `wall_s` and a monotonic clock derived from it.
    pub fn at(wall_s: u32) -> Time {
        Time {
            mono_ns: u64::from(wall_s) * 1_000_000_000,
            wall_s,
        }
    }

    /// Epoch of the shards of `D0Rig`.
    pub const EPOCH: u32 = 5;
    /// SSD segments of the shards of `D0Rig`.
    pub const SSD_SEGS: u32 = 64;
    /// `BLOCK` as a file offset.
    const BLOCK_U64: u64 = BLOCK as u64;

    /// What a block of the file belongs to.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Kind {
        Superblock,
        D0,
        /// D1 or D2.
        Copy,
        Cache,
        Ckpt,
    }

    /// A disk for unit tests: what completed writes left, and what is synced.
    #[derive(Default)]
    pub struct MemDisk {
        blocks: BTreeMap<u64, Vec<u8>>,
        /// Blocks submitted for writing and not synced yet.
        pub unsynced: BTreeSet<u64>,
    }

    impl MemDisk {
        /// Changes one byte in place.
        pub fn flip(&mut self, offset: u64) {
            let block = self.blocks.get_mut(&(offset / BLOCK_U64));
            block.expect("written")[(offset % BLOCK_U64) as usize] ^= 0xFF;
        }

        /// Puts whole blocks straight on the disk: what an earlier use left there.
        pub fn poke(&mut self, offset: u64, data: &[u8]) {
            assert!(offset.is_multiple_of(BLOCK_U64) && data.len().is_multiple_of(BLOCK as usize));
            for (b, block) in (offset / BLOCK_U64..).zip(data.chunks(BLOCK as usize)) {
                self.blocks.insert(b, block.to_vec());
            }
        }
    }

    impl DiskView for MemDisk {
        fn read_at(&self, offset: u64, len: usize) -> Vec<u8> {
            (offset..offset + len as u64)
                .map(|at| match self.blocks.get(&(at / BLOCK_U64)) {
                    Some(b) => b[(at % BLOCK_U64) as usize],
                    None => 0,
                })
                .collect()
        }

        fn is_stable(&self, offset: u64, len: usize) -> bool {
            let last = (offset + len as u64 - 1) / BLOCK_U64;
            let mut hit = self.unsynced.range(offset / BLOCK_U64..=last);
            hit.next().is_none()
        }
    }

    /// An I/O the shard waits for.
    #[derive(Debug, Clone)]
    pub enum Io {
        Write {
            io: IoId,
            offset: u64,
            data: Vec<u8>,
        },
        Sync {
            io: IoId,
            covers: BTreeSet<u64>,
        },
        Read {
            io: IoId,
            offset: u64,
            len: u32,
        },
    }

    /// A shard with a D0 log on a `MemDisk`. I/O completes only when the test
    /// says so; both structural checks run after every event unless `unchecked`.
    pub struct D0Rig {
        pub shard: Shard,
        pub now: Time,
        pub disk: MemDisk,
        /// I/O in submission order.
        pub io: VecDeque<Io>,
        /// Replies not taken yet: connection, request, response.
        pub replies: Vec<(u64, u32, Response)>,
        /// Everything else the shard emitted, `WakeAt` left out.
        pub others: Vec<Action>,
        pub unchecked: bool,
        /// Blocks ever submitted: none may be submitted twice (INV-10).
        submitted: BTreeSet<u64>,
        /// Whether the shard has emitted a `WakeAt` not yet answered by `tick`.
        pub wake_pending: bool,
        next_req: u32,
    }

    impl D0Rig {
        pub fn new() -> D0Rig {
            D0Rig::with(cfg(RAM_SEGS_MIN_SSD), SSD_SEGS)
        }

        pub fn with(cfg: ShardConfig, ssd_segs: u32) -> D0Rig {
            use crate::consts::SB_SIZE;
            use crate::superblock::{encode_superblock, superblock_offset};

            let now = at(1000);
            let shard = Shard::ready_with_d0(cfg, ssd_segs, EPOCH, now);
            let sb = shard.sb.as_ref().expect("ready superblock");
            let mut bytes = [0; SB_SIZE as usize];
            encode_superblock(sb, &mut bytes);
            let mut disk = MemDisk::default();
            disk.poke(superblock_offset(sb.sb_seq), &bytes);
            D0Rig {
                shard,
                now,
                disk,
                io: VecDeque::new(),
                replies: Vec::new(),
                others: Vec::new(),
                unchecked: false,
                submitted: BTreeSet::new(),
                wake_pending: false,
                next_req: 1,
            }
        }

        pub fn take_actions(&mut self, out: Vec<Action>) {
            for action in out {
                match action {
                    Action::Reply { conn, req_id, resp } => self.replies.push((conn, req_id, resp)),
                    Action::Write { io, offset, buf } => {
                        let data = match buf {
                            IoBuf::Owned(buf) => buf.as_slice().to_vec(),
                            IoBuf::Shared { buf, start, len } => {
                                buf.as_slice()[start as usize..(start + len) as usize].to_vec()
                            }
                        };
                        for b in blocks_of(offset, data.len()) {
                            // The superblocks may be written again (INV-10).
                            let again = !self.submitted.insert(b);
                            let twice = again && self.kind_of(b) != Kind::Superblock;
                            assert!(!twice, "block {b} submitted twice");
                            self.disk.unsynced.insert(b);
                        }
                        self.io.push_back(Io::Write { io, offset, data });
                    }
                    Action::Read { io, offset, len } => {
                        let aligned = offset % BLOCK_U64 == 0 && len % BLOCK == 0;
                        assert!(aligned, "Read of {len} bytes at {offset} is not aligned");
                        self.io.push_back(Io::Read { io, offset, len });
                    }
                    Action::Sync { io } => {
                        // A sync covers the writes that are complete, whoever
                        // made them; the shard may not issue one while a write
                        // it is meant for is still out. A cache write has no part
                        // in it: it never counts as synced.
                        let kind = match self.shard.io.purpose(io) {
                            Some(IoPurpose::CommitSync) => Kind::D0,
                            Some(IoPurpose::CopySync) => Kind::Copy,
                            Some(IoPurpose::CkptSync) => Kind::Ckpt,
                            Some(IoPurpose::SbSync) => Kind::Superblock,
                            other => panic!("a Sync for {other:?}"),
                        };
                        let mut writing = BTreeSet::new();
                        for i in &self.io {
                            if let Io::Write { offset, data, .. } = i {
                                writing.extend(blocks_of(*offset, data.len()));
                            }
                        }
                        let early = writing.iter().any(|&b| self.kind_of(b) == kind);
                        assert!(!early, "Sync with a Write in flight");
                        let unsynced = self.disk.unsynced.difference(&writing).copied();
                        let covers = unsynced
                            .filter(|&b| self.kind_of(b) != Kind::Cache)
                            .collect();
                        self.io.push_back(Io::Sync { io, covers });
                    }
                    Action::WakeAt { .. } => self.wake_pending = true,
                    Action::Trim { offset, len } => {
                        self.trimmed(offset, len);
                        self.others.push(Action::Trim { offset, len });
                    }
                    other => self.others.push(other),
                }
            }
            if !self.unchecked {
                self.check();
            }
        }

        /// A `Trim` is carried out at once: its range reads as 0 and may be
        /// written again. The shard may not trim under an I/O of its own
        /// (`docs/architecture.md` section 7.3).
        fn trimmed(&mut self, offset: u64, len: u64) {
            let end = offset + len;
            assert!(offset.is_multiple_of(BLOCK_U64) && len.is_multiple_of(BLOCK_U64));
            for io in &self.io {
                let (at, n) = match io {
                    Io::Write { offset, data, .. } => (*offset, data.len() as u64),
                    Io::Read { offset, len, .. } => (*offset, u64::from(*len)),
                    Io::Sync { .. } => continue,
                };
                assert!(at >= end || at + n <= offset, "Trim under {at}+{n} bytes");
            }
            let range = offset / BLOCK_U64..end / BLOCK_U64;
            self.submitted.retain(|b| !range.contains(b));
            self.disk.unsynced.retain(|b| !range.contains(b));
            self.disk.blocks.retain(|b, _| !range.contains(b));
        }

        /// What block `b` of the file belongs to now.
        pub fn kind_of(&self, b: u64) -> Kind {
            let Some(at) = (b * BLOCK_U64).checked_sub(SEG_BASE) else {
                return Kind::Superblock;
            };
            let seg = SegId((at / u64::from(SEG_SIZE)) as u32);
            match self.shard.segs.meta(seg).map(|m| m.stream) {
                Some(Stream::C(_)) => Kind::Cache,
                Some(Stream::Ckpt) => Kind::Ckpt,
                Some(Stream::D1 | Stream::D2) => Kind::Copy,
                _ => Kind::D0,
            }
        }

        /// Both structural checks, plus that every C segment in use sits in
        /// exactly one place (`docs/stages/stage-5.md`, "Life of a C segment").
        pub fn check(&self) {
            assert_eq!(self.shard.check_invariants(&self.disk), Ok(()));
            assert_eq!(self.shard.check_quick(&self.disk), Ok(()));
            self.check_cstreams();
            self.check_ckpt_segs();
        }

        /// Every CKPT segment in use is in exactly one place: the chain of the
        /// checkpoint in effect, or that of the one being written.
        fn check_ckpt_segs(&self) {
            let (ckpt, segs) = (&self.shard.ckpt, &self.shard.segs);
            let taken = ckpt.run.as_ref().map_or(&[][..], |run| &run.segs[..]);
            let mut placed: Vec<SegId> = ckpt.live.iter().chain(taken).copied().collect();
            placed.sort_unstable();
            let is_ckpt = |s: &SegId| segs.meta(*s).is_some_and(|m| m.stream == Stream::Ckpt);
            let in_use: Vec<SegId> = segs.ssd_ids_in_use().into_iter().filter(is_ckpt).collect();
            assert_eq!(in_use, placed, "CKPT segments in use, and their places");
            let held = segs.ssd_free_counted() - segs.ssd_free();
            assert_eq!(held as usize, taken.len(), "segments held");
        }

        /// Takes free segments, as the chain of a checkpoint in effect, until
        /// only `left` are free.
        pub fn leave_free(&mut self, left: u32) {
            while self.shard.segs.ssd_free() > left {
                let seg = self.shard.segs.reserve_ssd(Stream::Ckpt).expect("free");
                self.shard.ckpt.live.push(seg);
            }
            self.shard.refresh_gauges();
        }

        fn check_cstreams(&self) {
            let c = &self.shard.cstreams;
            let segs = &self.shard.segs;
            // The state of a segment in each place, and whether it has an image.
            let mut placed: BTreeMap<SegId, (SegState, bool)> = BTreeMap::new();
            let mut place = |seg: SegId, state, image| {
                let twice = placed.insert(seg, (state, image)).is_some();
                assert!(!twice, "C segment {} is in two places", seg.0);
            };
            for (class, seg) in c.open.iter().enumerate() {
                if let Some(seg) = *seg {
                    place(seg, SegState::Open, true);
                    let meta = segs.meta(seg).expect("open C segment must be in use");
                    assert_eq!(meta.stream, Stream::C(class as u8));
                    assert!(meta.rec_total > 0, "an open buffer without a record");
                }
            }
            for &seg in &c.writing {
                place(seg, SegState::Sealed, true);
            }
            let mut expiry = BTreeSet::new();
            for (&seq, &seg) in &c.closed {
                place(seg, SegState::Sealed, false);
                let meta = segs.meta(seg).expect("closed C segment must be in use");
                assert_eq!(meta.seg_seq, seq);
                if meta.stream != Stream::C(7) && meta.max_expire != 0 {
                    expiry.insert((meta.max_expire, seq, seg));
                }
            }
            assert_eq!(c.expiry, expiry);
            if let Some(r) = &c.reclaim {
                place(r.seg, SegState::Sealed, false);
                let meta = segs.meta(r.seg).expect("reclaimed segment must be in use");
                assert_eq!(meta.seg_seq, r.seg_seq);
            }

            // `rec_live` is exact for a C segment: no slot reaches it but directly.
            let mut live: BTreeMap<SegId, u32> = BTreeMap::new();
            self.shard
                .index
                .for_each_slot(|_, s| *live.entry(s.addr().seg()).or_default() += 1);
            let mut in_use = BTreeMap::new();
            for seg in segs.ssd_ids_in_use() {
                let meta = segs.meta(seg).expect("in use");
                if matches!(meta.stream, Stream::C(_)) {
                    in_use.insert(seg, (meta.state, meta.image.is_some()));
                    let live = live.get(&seg).copied().unwrap_or(0);
                    assert_eq!(meta.rec_live, live, "rec_live of C segment {}", seg.0);
                }
            }
            assert_eq!(in_use, placed, "C segments in use, and their places");
        }

        /// `handle` alone.
        pub fn event(&mut self, ev: Event) {
            let mut out = Vec::new();
            Machine::handle(&mut self.shard, self.now, ev, &mut out);
            self.take_actions(out);
        }

        /// Step 1 of `tick` alone.
        pub fn tick_commit(&mut self) {
            let mut out = Vec::new();
            self.shard.pump_commit(&mut out);
            self.take_actions(out);
        }

        pub fn tick(&mut self) {
            self.wake_pending = false;
            let mut out = Vec::new();
            Machine::tick(&mut self.shard, self.now, &mut out);
            self.take_actions(out);
        }

        /// Sends `op` on `conn` through `handle` alone; returns the request id.
        pub fn send_on(&mut self, conn: u64, op: Op) -> u32 {
            let req_id = self.next_req;
            self.next_req += 1;
            self.event(Event::Request { conn, req_id, op });
            req_id
        }

        pub fn send(&mut self, op: Op) -> u32 {
            self.send_on(CONN, op)
        }

        /// What the disk holds at `offset`, as a read buffer of `len` bytes.
        pub fn disk_buf(&self, offset: u64, len: u32) -> AlignedBuf {
            let mut buf = AlignedBuf::zeroed(len as usize).expect("a buffer");
            buf.as_mut_slice()
                .copy_from_slice(&self.disk.read_at(offset, len as usize));
            buf
        }

        /// The event that completes `io` the way the disk would.
        pub fn complete(&mut self, io: Io) -> Event {
            match io {
                Io::Write { io, offset, data } => {
                    for (i, block) in data.chunks(BLOCK as usize).enumerate() {
                        let b = offset / BLOCK_U64 + i as u64;
                        self.disk.blocks.insert(b, block.to_vec());
                    }
                    Event::WriteDone { io, result: Ok(()) }
                }
                Io::Sync { io, covers } => {
                    self.disk.unsynced.retain(|b| !covers.contains(b));
                    Event::SyncDone { io, result: Ok(()) }
                }
                Io::Read { io, offset, len } => Event::ReadDone {
                    io,
                    result: Ok(self.disk_buf(offset, len)),
                },
            }
        }

        /// Completes the oldest I/O, then ticks. False when there is none.
        pub fn step(&mut self) -> bool {
            self.step_at(0)
        }

        /// Completes the I/O at position `at` of the queue, then ticks. False
        /// when there is none there.
        pub fn step_at(&mut self, at: usize) -> bool {
            let Some(io) = self.io.remove(at) else {
                return false;
            };
            let ev = self.complete(io);
            self.event(ev);
            self.tick();
            true
        }

        /// The reads in flight, in submission order: id, offset, length.
        pub fn reads(&self) -> Vec<(IoId, u64, u32)> {
            let reads = self.io.iter().filter_map(|io| match io {
                Io::Read { io, offset, len } => Some((*io, *offset, *len)),
                _ => None,
            });
            reads.collect()
        }

        /// Ends the read in flight at position `at` of the queue with `result`,
        /// which the test made up, then ticks.
        pub fn read_done_at(&mut self, at: usize, result: Result<AlignedBuf, IoError>) {
            let Some(Io::Read { io, .. }) = self.io.remove(at) else {
                panic!("no read at position {at} of the queue");
            };
            self.event(Event::ReadDone { io, result });
            self.tick();
        }

        /// Ticks, then completes I/O until none is left.
        pub fn settle(&mut self) {
            self.tick();
            // A write that waits for space can need ticks that no I/O brings
            // (`WakeAt`); only tick when the shard actually asked to be woken.
            for _ in 0..100_000 {
                if !self.step() {
                    if self.shard.wait.is_empty() {
                        return;
                    }
                    assert!(
                        self.wake_pending,
                        "parked write left with no I/O and no WakeAt"
                    );
                    self.tick();
                }
            }
            panic!("I/O or a parked write did not settle");
        }

        pub fn take_replies(&mut self) -> Vec<(u32, Response)> {
            let replies = std::mem::take(&mut self.replies);
            replies
                .into_iter()
                .map(|(_, id, resp)| (id, resp))
                .collect()
        }

        /// Loses power and opens the store again: a block written and not synced
        /// reads as 0 from now on.
        pub fn crash_and_reopen(&mut self) {
            for b in std::mem::take(&mut self.disk.unsynced) {
                self.disk.blocks.remove(&b);
            }
            // The one in effect: `ready_with_d0` has written none.
            let sb = self.shard.sb.as_ref().expect("a superblock");
            let mut bytes = [0; SB_SIZE as usize];
            encode_superblock(sb, &mut bytes);
            self.disk.poke(superblock_offset(sb.sb_seq), &bytes);
            self.io.clear();
            self.replies.clear();
            self.submitted.clear();
            self.wake_pending = false;
            let mut out = Vec::new();
            self.shard = Shard::open(self.shard.cfg.clone(), self.now, &mut out);
            self.take_actions(out);
            self.settle();
            assert_eq!(self.shard.phase(), Phase::Ready, "{:?}", self.others);
        }

        /// Sends `op`, runs everything to the end and returns its one reply.
        pub fn req(&mut self, op: Op) -> Response {
            assert!(self.replies.is_empty(), "{:?}", self.replies);
            let id = self.send(op);
            self.settle();
            let mut replies = self.take_replies();
            assert_eq!(replies.len(), 1, "{replies:?}");
            let (of, resp) = replies.remove(0);
            assert_eq!(of, id);
            resp
        }

        pub fn next_lsn(&self) -> Lsn {
            self.shard.d0.as_ref().expect("D0 log").next_lsn()
        }

        /// Writes durable PUTs of full-size values, under the keys `fill0000`,
        /// `fill0001`, ..., until the first D0 segment is sealed and durable,
        /// which puts it in the new area.
        pub fn fill_first_segment(&mut self) {
            let unchecked = std::mem::replace(&mut self.unchecked, true);
            let value = vec![9u8; VAL_MAX];
            let mut i = 0;
            while self.shard.new_area.is_empty() {
                let key = format!("fill{i:04}");
                assert_eq!(self.req(dput(key.as_bytes(), &value, 0)), Response::Ok);
                i += 1;
            }
            self.unchecked = unchecked;
            if !unchecked {
                self.check();
            }
        }

        /// Makes the records of the durable segment `seg` cold: drops its image
        /// and takes it out of the new area, as eviction will.
        pub fn go_cold(&mut self, seg: SegId) {
            assert!(
                self.shard.segs.drop_image(seg),
                "segment {seg:?} keeps its image"
            );
            self.shard.new_area.remove(seg);
            if !self.unchecked {
                self.check();
            }
        }
    }

    /// The blocks a `Write` of `len` bytes at `offset` covers.
    fn blocks_of(offset: u64, len: usize) -> std::ops::Range<u64> {
        offset / BLOCK_U64..(offset + len as u64) / BLOCK_U64
    }

    /// The operations of the durable group.
    pub fn dput(key: &[u8], value: &[u8], ttl_s: u32) -> Op {
        Op::Put {
            class: Class::Durable,
            key: key.to_vec(),
            value: value.to_vec(),
            ttl_s,
        }
    }

    pub fn dget(key: &[u8]) -> Op {
        Op::Get {
            class: Class::Durable,
            key: key.to_vec(),
        }
    }

    pub fn ddel(key: &[u8]) -> Op {
        Op::Delete {
            class: Class::Durable,
            key: key.to_vec(),
        }
    }

    /// A shard driven through `Machine`, one request at a time.
    //
    // The tests that need only replies run through `Harness` in
    // `crates/emberkv-sim/tests/stage2_ops.rs`. `Rig` stays for the ones that read
    // private state (`index`, `segs`, `locks`, the queues) or call `handle` without
    // `tick` (`req_no_tick`), which a `Harness` round does not allow.
    pub struct Rig {
        pub shard: Shard,
        pub now: Time,
        next_req: u32,
    }

    impl Rig {
        /// Opens a shard with `cfg` at wall time 1000; asserts it emits nothing.
        pub fn new(cfg: ShardConfig) -> Rig {
            let now = at(1000);
            let mut out = Vec::new();
            let shard = Shard::open(cfg, now, &mut out);
            assert!(out.is_empty(), "open emitted {out:?}");
            assert_eq!(shard.phase(), Phase::Ready);
            Rig {
                shard,
                now,
                next_req: 1,
            }
        }

        /// One `handle` plus one `tick`, as the simulator does; returns every action.
        pub fn step(&mut self, ev: Event) -> Vec<Action> {
            let mut out = Vec::new();
            Machine::handle(&mut self.shard, self.now, ev, &mut out);
            Machine::tick(&mut self.shard, self.now, &mut out);
            out
        }

        /// Sends `op` and returns its reply; asserts that the step emitted
        /// exactly one `Reply`, to this request, followed by at most the
        /// tick's `WakeAt`.
        pub fn req(&mut self, op: Op) -> Response {
            let req_id = self.next_req;
            self.next_req += 1;
            let mut out = Vec::new();
            self.give(req_id, op, &mut out);
            Machine::tick(&mut self.shard, self.now, &mut out);
            match out.as_slice() {
                [Action::Reply {
                    conn: CONN,
                    req_id: r,
                    resp,
                }]
                | [Action::Reply {
                    conn: CONN,
                    req_id: r,
                    resp,
                }, Action::WakeAt { .. }]
                    if *r == req_id =>
                {
                    resp.clone()
                }
                other => panic!("request {req_id}: expected one reply, got {other:?}"),
            }
        }

        /// Gives `op` to the shard. A lock with nothing behind it was taken by
        /// the test itself, as no operation of a RAM-only shard takes one:
        /// the request runs past it.
        fn give(&mut self, req_id: u32, op: Op, out: &mut Vec<Action>) {
            let lock = match &op {
                Op::Stats => None,
                Op::Get { class, key } | Op::Put { class, key, .. } | Op::Delete { class, key } => {
                    let h = key_hash_of(SEED, *class, key);
                    let bucket = h.bucket(self.shard.cfg.nbuckets);
                    Some(lock_key(bucket, h.tag(), *class))
                }
            };
            if lock.is_some_and(|l| self.shard.locks.is_held(l)) {
                self.shard.run_past_lock(CONN, req_id, op, self.now, out);
            } else {
                let ev = Event::Request {
                    conn: CONN,
                    req_id,
                    op,
                };
                Machine::handle(&mut self.shard, self.now, ev, out);
            }
        }

        /// Sends `op` through `handle` only, without the tick; returns the reply.
        pub fn req_no_tick(&mut self, op: Op) -> Response {
            let req_id = self.next_req;
            self.next_req += 1;
            let mut out = Vec::new();
            self.give(req_id, op, &mut out);
            match out.as_slice() {
                [Action::Reply {
                    conn: CONN,
                    req_id: r,
                    resp,
                }] if *r == req_id => resp.clone(),
                other => panic!("request {req_id}: expected one reply, got {other:?}"),
            }
        }

        /// One tick alone; returns its actions.
        pub fn tick(&mut self) -> Vec<Action> {
            let mut out = Vec::new();
            Machine::tick(&mut self.shard, self.now, &mut out);
            out
        }

        pub fn put(&mut self, key: &[u8], value: &[u8], ttl_s: u32) -> Response {
            self.req(Op::Put {
                class: Class::Cache,
                key: key.to_vec(),
                value: value.to_vec(),
                ttl_s,
            })
        }

        pub fn get(&mut self, key: &[u8]) -> Response {
            self.req(Op::Get {
                class: Class::Cache,
                key: key.to_vec(),
            })
        }

        pub fn del(&mut self, key: &[u8]) -> Response {
            self.req(Op::Delete {
                class: Class::Cache,
                key: key.to_vec(),
            })
        }

        /// A cache PUT through `handle` only, without the tick.
        pub fn put_no_tick(&mut self, key: &[u8], value: &[u8], ttl_s: u32) -> Response {
            self.req_no_tick(Op::Put {
                class: Class::Cache,
                key: key.to_vec(),
                value: value.to_vec(),
                ttl_s,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::*;
    use super::*;
    use crate::api::{IoError, IoId, Op};
    use crate::types::{Class, Slot};
    use emberkv_buf::{AlignedBuf, ALIGN};

    /// Disk view for `check_invariants`; stage 2 never reads it.
    struct NoDisk;

    impl DiskView for NoDisk {
        fn read_at(&self, _offset: u64, len: usize) -> Vec<u8> {
            vec![0; len]
        }

        fn is_stable(&self, _offset: u64, _len: usize) -> bool {
            false
        }
    }

    /// Everything about a shard that an event could change.
    fn fingerprint(s: &Shard) -> String {
        let mut slots: Vec<(u32, Slot)> = Vec::new();
        s.index.for_each_slot(|b, slot| slots.push((b, slot)));
        let metas: Vec<_> = (0..s.cfg.ram_segs)
            .map(|i| s.segs.meta(SegId(RAM_SEG_BASE + i)).cloned())
            .collect();
        format!(
            "{:?} {} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?}",
            s.phase,
            s.wall_floor,
            s.open_new,
            s.new_area,
            s.open_hot,
            s.hot_area,
            s.evict,
            s.locks,
            s.ghost,
            s.stats,
            slots,
            metas
        )
    }

    // Acceptance 12.
    #[test]
    fn open_below_ram_segs_min_is_fatal() {
        let mut out = Vec::new();
        let shard = Shard::open(cfg(RAM_SEGS_MIN - 1), at(1000), &mut out);
        assert!(
            matches!(out.as_slice(), [Action::Fatal { reason }] if reason.contains("RAM_SEGS_MIN")),
            "{out:?}"
        );
        assert_eq!(shard.phase(), Phase::Stopped);
    }

    // Acceptance 12.
    #[test]
    fn open_at_ram_segs_min_is_ready_without_actions() {
        let mut out = Vec::new();
        let shard = Shard::open(cfg(RAM_SEGS_MIN), at(1000), &mut out);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(shard.phase(), Phase::Ready);
        assert_eq!(Machine::phase(&shard), Phase::Ready);
        assert_eq!(shard.check_invariants(&NoDisk), Ok(()));
    }

    #[test]
    fn open_past_addressable_ram_segs_is_fatal_not_a_panic() {
        let mut out = Vec::new();
        let shard = Shard::open(cfg(RAM_SEGS_ADDRESSABLE + 1), at(1000), &mut out);
        assert!(matches!(out.as_slice(), [Action::Fatal { .. }]), "{out:?}");
        assert_eq!(shard.phase(), Phase::Stopped);
    }

    // T-3.4, acceptance 24.
    #[test]
    fn open_with_a_file_needs_ram_segs_min_ssd() {
        let mut c = cfg(RAM_SEGS_MIN_SSD - 1);
        c.ram_only = false;
        let mut out = Vec::new();
        let shard = Shard::open(c.clone(), at(1000), &mut out);
        assert!(
            matches!(out.as_slice(), [Action::Fatal { reason }] if reason.contains("RAM_SEGS_MIN_SSD")),
            "{out:?}"
        );
        assert_eq!(shard.phase(), Phase::Stopped);
        c.ram_segs = RAM_SEGS_MIN_SSD;
        out.clear();
        let shard = Shard::open(c, at(1000), &mut out);
        assert!(
            matches!(
                out.as_slice(),
                [
                    Action::Read {
                        offset: 0,
                        len: 4096,
                        ..
                    },
                    Action::Read {
                        offset: 4096,
                        len: 4096,
                        ..
                    }
                ]
            ),
            "{out:?}"
        );
        assert_eq!(shard.phase(), Phase::Booting);
    }

    #[test]
    fn fatal_shard_ignores_every_event() {
        let mut out = Vec::new();
        let mut shard = Shard::open(cfg(RAM_SEGS_MIN - 1), at(1000), &mut out);
        out.clear();
        shard.handle(
            at(1001),
            Event::Request {
                conn: CONN,
                req_id: 1,
                op: Op::Stats,
            },
            &mut out,
        );
        shard.handle(at(1001), Event::Shutdown, &mut out);
        shard.tick(at(1001), &mut out);
        assert!(out.is_empty(), "{out:?}");
    }

    // Acceptance 10.
    #[test]
    fn shutdown_stops_at_once_and_later_requests_get_nothing() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"k", b"v", 0), Response::Ok);
        // The `handle` call that takes Shutdown, with no tick, emits Stopped
        // and finishes the phase change.
        let mut out = Vec::new();
        Machine::handle(&mut rig.shard, rig.now, Event::Shutdown, &mut out);
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(matches!(out[0], Action::Stopped));
        assert_eq!(Machine::phase(&rig.shard), Phase::Stopped);
        // The next tick adds nothing.
        let mut out = Vec::new();
        Machine::tick(&mut rig.shard, rig.now, &mut out);
        assert!(out.is_empty(), "{out:?}");

        let before = fingerprint(&rig.shard);
        for op in [
            Op::Get {
                class: Class::Cache,
                key: b"k".to_vec(),
            },
            Op::Stats,
        ] {
            let out = rig.step(Event::Request {
                conn: CONN,
                req_id: 99,
                op,
            });
            assert!(out.is_empty(), "{out:?}");
        }
        // A second Shutdown is ignored too: no second Stopped.
        assert!(rig.step(Event::Shutdown).is_empty());
        assert_eq!(rig.shard.phase(), Phase::Stopped);
        assert_eq!(fingerprint(&rig.shard), before);
    }

    // Acceptance 11.
    #[test]
    fn conn_closed_and_io_completions_change_nothing() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(rig.put(b"a", b"1", 10), Response::Ok);
        assert_eq!(rig.put(b"b", b"2", 0), Response::Ok);
        assert_eq!(rig.get(b"a"), Response::Value(b"1".to_vec()));
        let before = fingerprint(&rig.shard);

        // Events at a later time must not move the store clock either.
        rig.now = at(5000);
        let buf = AlignedBuf::zeroed(ALIGN).expect("ALIGN is a valid length");
        let events = [
            Event::ConnClosed { conn: CONN },
            Event::ReadDone {
                io: IoId(1),
                result: Ok(buf),
            },
            Event::ReadDone {
                io: IoId(2),
                result: Err(IoError::ShortRead),
            },
            Event::WriteDone {
                io: IoId(3),
                result: Ok(()),
            },
            Event::WriteDone {
                io: IoId(4),
                result: Err(IoError::Os(5)),
            },
            Event::SyncDone {
                io: IoId(5),
                result: Ok(()),
            },
            Event::SyncDone {
                io: IoId(6),
                result: Err(IoError::Os(5)),
            },
        ];
        for ev in events {
            let mut out = Vec::new();
            rig.shard.handle(rig.now, ev, &mut out);
            assert!(out.is_empty(), "{out:?}");
            assert_eq!(fingerprint(&rig.shard), before);
        }
        assert_eq!(rig.shard.phase(), Phase::Ready);
    }

    // Acceptance 13.
    #[test]
    fn store_time_never_goes_back_with_the_clock() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        rig.now = at(1000);
        assert_eq!(rig.put(b"k", b"v", 10), Response::Ok);
        rig.now = at(1011);
        assert_eq!(rig.get(b"other"), Response::NotFound);
        rig.now = at(1005);
        assert_eq!(rig.get(b"k"), Response::NotFound);
        assert_eq!(rig.shard.index.used_slots(), 0);
    }

    #[test]
    fn handle_batch_is_identical_to_sequential_handle() {
        use emberkv_hash::Crc32c;

        let digest_actions = |actions: &[Action]| -> u32 {
            let mut h = Crc32c::new();
            for a in actions {
                a.digest(&mut h);
            }
            h.finish()
        };

        let mut seq = Rig::new(cfg(RAM_SEGS_MIN));
        let mut bat = Rig::new(cfg(RAM_SEGS_MIN));
        let now = at(2000);

        let make_events = |round: u32| -> Vec<Event> {
            let mut evs = Vec::new();
            for i in 0u32..80 {
                let k = format!("k-{:04}", (i + round * 17) % 45).into_bytes();
                let op = match i % 5 {
                    0 | 1 => Op::Put {
                        class: Class::Cache,
                        key: k,
                        value: vec![(i.wrapping_add(round)) as u8; 1024],
                        ttl_s: if i % 10 == 0 { 50 } else { 0 },
                    },
                    2 | 3 => Op::Get {
                        class: Class::Cache,
                        key: k,
                    },
                    _ if i == 79 => Op::Stats,
                    _ => Op::Delete {
                        class: Class::Cache,
                        key: k,
                    },
                };
                evs.push(Event::Request {
                    conn: CONN,
                    req_id: round * 1000 + i,
                    op,
                });
            }
            evs
        };

        for round in 0..8u32 {
            let evs_seq = make_events(round);
            let mut evs_bat = make_events(round);
            let t = Time {
                mono_ns: now.mono_ns + u64::from(round) * 1_000_000,
                wall_s: now.wall_s + round * 10,
            };
            let mut out_seq = Vec::new();
            for ev in evs_seq {
                Machine::handle(&mut seq.shard, t, ev, &mut out_seq);
            }
            let mut out_bat = Vec::new();
            Machine::handle_batch(&mut bat.shard, t, &mut evs_bat, &mut out_bat);
            assert!(evs_bat.is_empty());
            assert_eq!(
                digest_actions(&out_bat),
                digest_actions(&out_seq),
                "round {round} action digest differs"
            );
            assert_eq!(
                fingerprint(&bat.shard),
                fingerprint(&seq.shard),
                "round {round} shard state differs"
            );
        }
        assert_eq!(seq.shard.check_invariants(&NoDisk), Ok(()));
        assert_eq!(bat.shard.check_invariants(&NoDisk), Ok(()));
    }

    // The tests of store time that read no private state, and the ones of PUT, GET,
    // DELETE, TTL and limits that need only replies, are in
    // `crates/emberkv-sim/tests/stage2_ops.rs`, through `Harness`.
}
