//! The shard state machine (`docs/architecture.md` sections 4.1 and 4.2).
//!
//! Stage 2 runs only RAM-only shards: `open` goes straight to `Ready`, every
//! request is answered within the `handle` call that brings it, `tick` runs
//! eviction from RAM (`sched`, `ram`), and `Shutdown` stops the shard at once.

use crate::api::{Action, DiskView, Event, Machine, Phase, Response, ShardConfig};
use crate::check;
use crate::consts::{RAM_SEGS_MIN, RAM_SEG_BASE, SEG_ID_BITS};
use crate::index::Index;
use crate::ops::{Ghost, KeyLocks};
use crate::ram::Evictor;
use crate::segtab::{Fifo, SegTab};
use crate::stats::Stats;
use crate::types::{SegId, Time};

/// Most RAM segments a shard can address: RAM segment ids, from
/// `RAM_SEG_BASE` up, must fit in the `SEG_ID_BITS` bits of an address.
/// `SegTab::new` refuses more, so `open` turns a larger `ram_segs` into `Fatal`.
const RAM_SEGS_ADDRESSABLE: u32 = (1 << SEG_ID_BITS) - RAM_SEG_BASE;

/// Epoch of every record and segment header written in stage 2.
const STAGE2_EPOCH: u32 = 0;

/// One shard: the index, the segment table and the RAM areas, driven by
/// `handle` and `tick`.
pub struct Shard {
    pub(crate) cfg: ShardConfig,
    pub(crate) phase: Phase,
    /// Largest store time seen; store time is `max(now.wall_s, wall_floor)`.
    pub(crate) wall_floor: u32,
    /// Epoch written into new records.
    pub(crate) epoch: u32,
    pub(crate) index: Index,
    pub(crate) segs: SegTab,
    /// The open `RAM_NEW` segment, if any.
    pub(crate) open_new: Option<SegId>,
    /// Sealed `RAM_NEW` segments, oldest first: the new area.
    pub(crate) new_area: Fifo,
    /// The open `RAM_HOT` segment, if any.
    pub(crate) open_hot: Option<SegId>,
    /// Sealed `RAM_HOT` segments, oldest first: the hot area.
    pub(crate) hot_area: Fifo,
    /// Eviction from RAM in progress.
    pub(crate) evict: Evictor,
    pub(crate) locks: KeyLocks,
    pub(crate) ghost: Ghost,
    pub(crate) stats: Stats,
    /// Scratch buffer for copying a record between segments.
    pub(crate) copy_buf: Vec<u8>,
}

impl Shard {
    /// Opens a shard. A RAM-only shard is `Ready` on return and emits nothing.
    /// A configuration the shard cannot run emits `Fatal` and leaves it
    /// `Stopped`: `ram_segs` below `RAM_SEGS_MIN` or above what an address can
    /// name, or a store with a file (from stage 3).
    pub fn open(cfg: ShardConfig, now: Time, out: &mut Vec<Action>) -> Shard {
        let fatal = if !cfg.ram_only {
            Some("store with a file is not supported before stage 3".to_string())
        } else if cfg.ram_segs < RAM_SEGS_MIN {
            Some(format!(
                "ram_segs {} below RAM_SEGS_MIN {RAM_SEGS_MIN}",
                cfg.ram_segs
            ))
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
            None => (
                Phase::Ready,
                Index::new(cfg.nbuckets),
                SegTab::new(cfg.ram_segs, 0, 0),
            ),
        };
        let mut shard = Shard {
            cfg,
            phase,
            wall_floor: 0,
            epoch: STAGE2_EPOCH,
            index,
            segs,
            open_new: None,
            new_area: Fifo::new(),
            open_hot: None,
            hot_area: Fifo::new(),
            evict: Evictor::new(),
            locks: KeyLocks::new(),
            ghost: Ghost::new(),
            stats: Stats::default(),
            copy_buf: Vec::new(),
        };
        shard.advance_wall(now);
        shard.refresh_gauges();
        shard
    }

    /// Processes one event.
    pub fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        if self.phase == Phase::Stopped {
            return;
        }
        match ev {
            Event::Request { conn, req_id, op } => {
                // Store time when the request reached the shard.
                let wall = self.advance_wall(now);
                let resp = match self.phase {
                    Phase::Booting => Response::ErrNotReady,
                    Phase::Draining | Phase::Stopped => Response::ErrShuttingDown,
                    Phase::Ready => self.run_op(now, wall, op),
                };
                out.push(Action::Reply { conn, req_id, resp });
            }
            Event::Shutdown => {
                // Draining ends at once: stage 2 has no waiting operation and
                // no shutdown step (section 4.2).
                self.phase = Phase::Stopped;
                out.push(Action::Stopped);
            }
            // Stage 2 issues no I/O and keeps no per-connection state.
            Event::ConnClosed { .. }
            | Event::ReadDone { .. }
            | Event::WriteDone { .. }
            | Event::SyncDone { .. } => {}
        }
        self.refresh_gauges();
    }

    /// Advances background work (`docs/architecture.md` section 15). Only a
    /// `Ready` shard does any.
    pub fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        if self.phase == Phase::Ready {
            let wall = self.advance_wall(now);
            let store_now = Time {
                mono_ns: now.mono_ns,
                wall_s: wall,
            };
            self.run_background(store_now, out);
            self.refresh_gauges();
        }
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

    /// Store time at `now`: `max(now.wall_s, wall_floor)`, which also becomes
    /// the new `wall_floor` (`docs/architecture.md` section 4.1).
    pub(crate) fn advance_wall(&mut self, now: Time) -> u32 {
        self.wall_floor = self.wall_floor.max(now.wall_s);
        self.wall_floor
    }

    /// Copies the current-value counters from the structures they describe.
    pub(crate) fn refresh_gauges(&mut self) {
        self.stats.ram_segs_used = u64::from(self.segs.ram_used());
        self.stats.index_used_slots = self.index.used_slots();
        self.stats.index_overflow_buckets = u64::from(self.index.overflow_buckets());
        self.stats.index_bytes = self.index.memory_bytes();
    }
}

impl Machine for Shard {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        Shard::handle(self, now, ev, out);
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
}

/// Helpers shared by the unit tests of the shard modules.
#[cfg(test)]
pub(crate) mod testkit {
    use super::*;
    use crate::api::Op;
    use crate::consts::{CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK};
    use crate::types::Class;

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
        }
    }

    /// A time with wall clock `wall_s` and a monotonic clock derived from it.
    pub fn at(wall_s: u32) -> Time {
        Time {
            mono_ns: u64::from(wall_s) * 1_000_000_000,
            wall_s,
        }
    }

    /// A shard driven through `Machine`, one request at a time.
    // Stand-in for the T-1.8 `Harness`, which is not on this branch; the
    // multi-event tests through `Harness` in `crates/emberkv-sim/tests/` come with T-2.6.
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
            let out = self.step(Event::Request {
                conn: CONN,
                req_id,
                op,
            });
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

        /// Sends `op` through `handle` only, without the tick; returns the reply.
        pub fn req_no_tick(&mut self, op: Op) -> Response {
            let req_id = self.next_req;
            self.next_req += 1;
            let mut out = Vec::new();
            Machine::handle(
                &mut self.shard,
                self.now,
                Event::Request {
                    conn: CONN,
                    req_id,
                    op,
                },
                &mut out,
            );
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

    #[test]
    fn open_with_a_file_is_fatal_in_stage_2() {
        let mut c = cfg(RAM_SEGS_MIN);
        c.ram_only = false;
        let mut out = Vec::new();
        let shard = Shard::open(c, at(1000), &mut out);
        assert!(matches!(out.as_slice(), [Action::Fatal { .. }]), "{out:?}");
        assert_eq!(shard.phase(), Phase::Stopped);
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

    // Acceptance 13, the other side: without a later request the clock at 1005
    // is store time, and the record is still live.
    #[test]
    fn store_time_follows_the_clock_when_it_has_not_gone_back() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        rig.now = at(1000);
        assert_eq!(rig.put(b"k", b"v", 10), Response::Ok);
        rig.now = at(1005);
        assert_eq!(rig.get(b"k"), Response::Value(b"v".to_vec()));
    }

    #[test]
    fn a_put_after_the_clock_went_back_expires_from_store_time() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        rig.now = at(2000);
        assert_eq!(rig.get(b"x"), Response::NotFound);
        // Store time stays 2000, so the record expires at 2010, not 1510.
        rig.now = at(1500);
        assert_eq!(rig.put(b"k", b"v", 10), Response::Ok);
        rig.now = at(2009);
        assert_eq!(rig.get(b"k"), Response::Value(b"v".to_vec()));
        rig.now = at(2010);
        assert_eq!(rig.get(b"k"), Response::NotFound);
    }
}
