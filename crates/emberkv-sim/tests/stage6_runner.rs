//! T-6.5: runner tests with a wrapped toy store and coverage tests with the real shard.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;

use emberkv_buf::AlignedBuf;
use emberkv_core::api::{Action, DiskView, Event, IoBuf, IoId, Machine, Op, Phase, Response};
use emberkv_core::consts::{BLOCK, SEG_BASE, SEG_SIZE};
use emberkv_core::record::{encode_seg_header, SegHeader};
use emberkv_core::shard::Shard;
use emberkv_core::types::{Class, SegId, Stream, Time};
use emberkv_sim::runner::{
    check_seed, run_seed, shard_runner, CkptPoint, Failure, RunStats, Runner, CKPT_POINTS,
    OBSERVER_CONN,
};
use emberkv_sim::scenario::{scenario, scenario_names, Chance, CkptModes, Scenario};
use emberkv_sim::toy::{ToyBug, ToyConfig, ToyStore};

/// Bytes of the toy store's log, as `toy` gives it.
const TOY_LOG: u64 = 16 * 1024 * 1024;
/// First segment the fake checkpoint writes into, far from the toy's log.
const CKPT_SEG0: u64 = 24;
/// Ids of the fake checkpoint's I/O: far from the toy's.
const IO_BASE: u64 = 1 << 40;

#[test]
fn a_crash_can_preserve_the_clean_shutdown_image() {
    let sc = scenario("ckpt").unwrap();
    run_seed(&sc, 45).unwrap();
}

/// What a wrapped store does wrong, if anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quirk {
    /// Nothing: the toy store as it is.
    None,
    /// `Shutdown` is swallowed and nothing more happens: the machine never stops.
    NeverStops,
    /// `Shutdown` is swallowed, but the machine goes on waking itself: it never stops, busily.
    NeverStopsBusy,
    /// Observation GETs go unanswered while the machine keeps waking itself.
    NeverRepliesToObservation,
    /// `Shutdown` reaches the store only after `SLOW_STOP_TICKS` ticks.
    SlowStop,
    /// `Stopped` at once, with whatever requests are still unanswered.
    SilentStop,
    /// After a graceful shutdown every durable GET of the observation says `NOT_FOUND`.
    LosesDurableAfterClean,
    /// Opening after a clean stop emits `Fatal`.
    FatalAfterClean,
}

/// Ticks a `SlowStop` machine takes before it starts to stop.
const SLOW_STOP_TICKS: u32 = 30;
/// Virtual nanoseconds between the wake-ups a busy fake asks for.
const WAKE_GAP_NS: u64 = 20_000;

/// What the fake checkpoint does.
#[derive(Debug, Clone, Copy)]
struct Fake {
    /// A checkpoint starts every this many ticks while `Ready`; 0 for never.
    period: u64,
    /// CKPT segments of a checkpoint, two `Write`s each (the second one in the middle of the segment).
    segs: u32,
    /// Writes one checkpoint while the machine reports `Booting` (it stays `Booting` until it is over).
    while_booting: bool,
}

#[derive(Default)]
struct Shared {
    /// Machines opened so far.
    opened: Cell<u32>,
    /// `Stopped` actions emitted so far.
    stopped: Cell<u32>,
    /// Checkpoints (superblock `Sync` done) the fake completed.
    done: Cell<u32>,
    /// Observer replies from each machine, in opening order.
    observed: RefCell<Vec<u32>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Idle,
    /// Before the next `Write`; ticks to wait.
    Fill(u32),
    /// A `Write` is in flight.
    Write,
    Sync,
    SbWrite,
    SbSync,
}

/// The toy store plus, optionally, the I/O of a checkpoint and a quirk.
struct Wrap {
    inner: ToyStore,
    quirk: Quirk,
    fake: Option<Fake>,
    shared: Rc<Shared>,
    after_clean: bool,
    stopped_here: bool,
    step: Step,
    ticks: u64,
    /// Writes of the checkpoint under way that are issued so far.
    issued: u32,
    /// Checkpoints started; picks the CKPT segments, which alternate.
    round: u64,
    next_io: u64,
    mine: BTreeSet<IoId>,
    /// The fake checkpoint's `Booting` phase is over.
    boot_done: bool,
    /// The machine wakes itself at every tick.
    busy: bool,
    /// Ticks left before `Shutdown` is passed to the store.
    held: Option<u32>,
}

impl Wrap {
    fn open(
        quirk: Quirk,
        fake: Option<Fake>,
        shared: &Rc<Shared>,
        seed: u64,
        now: Time,
        out: &mut Vec<Action>,
    ) -> Wrap {
        let cfg = ToyConfig {
            bug: ToyBug::None,
            seed,
            disk_bytes: SEG_BASE + TOY_LOG,
        };
        let inner = ToyStore::open(cfg, now, out);
        let after_clean = shared.stopped.get() > 0;
        if after_clean && quirk == Quirk::FatalAfterClean {
            out.push(Action::Fatal {
                reason: "cannot load shutdown checkpoint".into(),
            });
        }
        shared.opened.set(shared.opened.get() + 1);
        shared.observed.borrow_mut().push(0);
        Wrap {
            inner,
            quirk,
            fake,
            shared: shared.clone(),
            after_clean,
            stopped_here: false,
            step: Step::Idle,
            ticks: 0,
            issued: 0,
            round: 0,
            next_io: IO_BASE,
            mine: BTreeSet::new(),
            boot_done: !fake.is_some_and(|f| f.while_booting),
            busy: false,
            held: None,
        }
    }

    /// Passes `ev` to the store and notes a `Stopped` it emits.
    fn forward(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        let from = out.len();
        self.inner.handle(now, ev, out);
        if out[from..].iter().any(|a| matches!(a, Action::Stopped)) {
            self.stopped_here = true;
            self.shared.stopped.set(self.shared.stopped.get() + 1);
        }
    }

    fn io(&mut self) -> IoId {
        self.next_io += 1;
        let io = IoId(self.next_io);
        self.mine.insert(io);
        io
    }

    fn seg_offset(&self) -> u64 {
        let n = u64::from(self.issued / 2);
        let base = CKPT_SEG0 + 4 * (self.round % 2);
        SEG_BASE + (base + n) * u64::from(SEG_SIZE)
    }

    /// The next CKPT `Write`: the header block of a segment, then the block after it.
    fn write_next(&mut self, out: &mut Vec<Action>) {
        let at = self.seg_offset();
        let mut buf = AlignedBuf::zeroed(BLOCK as usize).expect("one block");
        let offset = if self.issued % 2 == 0 {
            // The segment is written again: cleared first, as the core does.
            out.push(Action::Trim {
                offset: at,
                len: u64::from(SEG_SIZE),
            });
            let head = SegHeader {
                stream: Stream::Ckpt,
                seg_id: SegId(1),
                created_s: 1,
                seg_seq: self.round,
                first_lsn: 1,
                next_seg: None,
                epoch: 1,
                store_id: 7,
                chain_seq: 0,
            };
            encode_seg_header(&head, buf.as_mut_slice());
            at
        } else {
            buf.as_mut_slice().fill(0x5a);
            at + u64::from(BLOCK)
        };
        let io = self.io();
        out.push(Action::Write {
            io,
            offset,
            buf: IoBuf::Owned(buf),
        });
        self.issued += 1;
        self.step = Step::Write;
    }

    fn start_checkpoint(&mut self) {
        self.issued = 0;
        self.round += 1;
        self.step = Step::Fill(0);
    }

    /// The completion of one of the fake checkpoint's I/O.
    fn mine_done(&mut self, ev: &Event, out: &mut Vec<Action>) {
        let Some(f) = self.fake else {
            return;
        };
        match (self.step, ev) {
            (Step::Write, Event::WriteDone { .. }) => {
                if self.issued < 2 * f.segs {
                    self.step = Step::Fill(2);
                } else {
                    // The last `Write` is done: its `Sync` comes in the same handle.
                    let io = self.io();
                    out.push(Action::Sync { io });
                    self.step = Step::Sync;
                }
            }
            (Step::Sync, Event::SyncDone { .. }) => {
                let io = self.io();
                let mut sb = AlignedBuf::zeroed(BLOCK as usize).expect("one block");
                sb.as_mut_slice().fill(0xa5);
                out.push(Action::Write {
                    io,
                    offset: 0,
                    buf: IoBuf::Owned(sb),
                });
                self.step = Step::SbWrite;
            }
            (Step::SbWrite, Event::WriteDone { .. }) => {
                let io = self.io();
                out.push(Action::Sync { io });
                self.step = Step::SbSync;
            }
            (Step::SbSync, Event::SyncDone { .. }) => {
                self.step = Step::Idle;
                self.boot_done = true;
                self.shared.done.set(self.shared.done.get() + 1);
            }
            _ => {}
        }
    }
}

impl Machine for Wrap {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        let io = match &ev {
            Event::WriteDone { io, .. } | Event::SyncDone { io, .. } => Some(*io),
            _ => None,
        };
        if io.is_some_and(|io| self.mine.remove(&io)) {
            self.mine_done(&ev, out);
            return;
        }
        match (&ev, self.quirk) {
            (Event::Shutdown, Quirk::NeverStops) => return,
            (Event::Shutdown, Quirk::NeverStopsBusy) => {
                self.busy = true;
                return;
            }
            (Event::Request { conn, .. }, Quirk::NeverRepliesToObservation)
                if *conn == OBSERVER_CONN =>
            {
                self.busy = true;
                return;
            }
            (Event::Shutdown, Quirk::SlowStop) => {
                self.held = Some(SLOW_STOP_TICKS);
                return;
            }
            (Event::Shutdown, Quirk::SilentStop) => {
                self.stopped_here = true;
                self.shared.stopped.set(self.shared.stopped.get() + 1);
                out.push(Action::Stopped);
                return;
            }
            (
                Event::Request {
                    conn,
                    req_id,
                    op:
                        Op::Get {
                            class: Class::Durable,
                            ..
                        },
                },
                Quirk::LosesDurableAfterClean,
            ) if self.after_clean && *conn == OBSERVER_CONN => {
                out.push(Action::Reply {
                    conn: *conn,
                    req_id: *req_id,
                    resp: Response::NotFound,
                });
                return;
            }
            _ => {}
        }
        let from = out.len();
        self.forward(now, ev, out);
        if out[from..]
            .iter()
            .any(|a| matches!(a, Action::Reply { conn, .. } if *conn == OBSERVER_CONN))
        {
            *self.shared.observed.borrow_mut().last_mut().unwrap() += 1;
        }
    }

    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        self.inner.tick(now, out);
        let wake = Action::WakeAt {
            mono_ns: now.mono_ns + WAKE_GAP_NS,
        };
        match self.held {
            Some(0) => {
                self.held = None;
                self.forward(now, Event::Shutdown, out);
            }
            Some(n) => {
                self.held = Some(n - 1);
                out.push(wake.clone());
            }
            None => {}
        }
        if self.busy {
            if self.quirk == Quirk::NeverRepliesToObservation {
                self.ticks += 1;
                assert!(self.ticks < 10_000, "the observation never timed out");
            }
            out.push(wake.clone());
        }
        let Some(f) = self.fake else {
            return;
        };
        self.ticks += 1;
        match self.step {
            Step::Idle => {
                let booting = f.while_booting && !self.boot_done;
                let periodic = f.period > 0 && self.ticks.is_multiple_of(f.period);
                if (booting || periodic) && self.inner.phase() != Phase::Stopped {
                    self.start_checkpoint();
                }
            }
            Step::Fill(0) => self.write_next(out),
            Step::Fill(n) => {
                self.step = Step::Fill(n - 1);
                out.push(wake);
            }
            _ => {}
        }
    }

    fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String> {
        self.inner.check_invariants(disk)
    }

    fn phase(&self) -> Phase {
        if self.stopped_here {
            Phase::Stopped
        } else if !self.boot_done {
            Phase::Booting
        } else {
            self.inner.phase()
        }
    }
}

/// The toy scenario, shortened, with no random crash and room for the fake checkpoint.
fn base() -> Scenario {
    let mut sc = scenario("toy").expect("toy exists");
    sc.steps = 4_000;
    sc.crash = Chance::NEVER;
    sc.clock_jump = Chance::NEVER;
    sc.disk_bytes = SEG_BASE + 40 * u64::from(SEG_SIZE);
    sc
}

fn modes() -> CkptModes {
    CkptModes {
        d0_bytes: 48 * 1024,
        max_interval_s: 1,
        pages_per_tick: 1,
        wide_pct: 0,
        wide_nbuckets: 16_384,
        aim_pct: 0,
        aim_wait: 0,
        shutdowns_min: 2,
        shutdowns_max: 2,
        shutdown_crash_pct: 0,
        warm_crash_pct: 0,
        warm_crash_window: 30,
    }
}

/// The crashes of `durable-basic`, but only the planned ones: no straddling batch, no double
/// crash, no crash while reopening, no small store.
fn planned_crashes(n: u32) -> Option<emberkv_sim::scenario::DurableModes> {
    let mut d = scenario("durable-basic")
        .and_then(|s| s.durable)
        .expect("durable-basic has a durable group");
    d.crashes_min = n;
    d.crashes_max = n;
    d.reopen_crash = Chance::NEVER;
    d.straddle = Chance::NEVER;
    d.double = Chance::NEVER;
    d.small_ssd_pct = 0;
    d.heavy_pct = 0;
    d.inflight_pct = 0;
    d.inflight_cache_pct = 0;
    Some(d)
}

fn runner(
    sc: &Scenario,
    seed: u64,
    quirk: Quirk,
    fake: Option<Fake>,
) -> (Runner<Wrap>, Rc<Shared>) {
    let shared = Rc::new(Shared::default());
    let s = shared.clone();
    let r = Runner::new(sc, seed, move |now, out| {
        Wrap::open(quirk, fake, &s, seed, now, out)
    });
    (r, shared)
}

fn run(sc: &Scenario, seed: u64, quirk: Quirk, fake: Option<Fake>) -> Result<RunStats, Failure> {
    let (mut r, _) = runner(sc, seed, quirk, fake);
    r.run().map(|_| r.stats())
}

fn toy_stats(sc: &Scenario, seed: u64) -> Result<RunStats, Failure> {
    run(sc, seed, Quirk::None, None)
}

// ---- the graceful shutdown ---------------------------------------------------------

// The runner sends `Shutdown`, waits for `Stopped`, drops what no `Sync` covers, takes it as a
// clean shutdown and opens a new machine; the toy store, which is correct, passes the
// observation of section 6.3 every time.
#[test]
fn a_correct_machine_goes_through_shutdowns_and_reopens() {
    let sc = Scenario {
        ckpt: Some(modes()),
        ..base()
    };
    let mut total = 0;
    for seed in 0..8 {
        let st = toy_stats(&sc, seed).unwrap_or_else(|f| panic!("seed {seed}: {f:?}"));
        assert!(st.shutdowns <= 2, "seed {seed}: {st:?}");
        assert_eq!(st.clean_reopens, st.shutdowns, "seed {seed}");
        // No other reason to reopen: no crash in this scenario.
        assert_eq!(st.reopens, st.shutdowns, "seed {seed}");
        assert_eq!(st.crashes, 0, "seed {seed}");
        assert_eq!(st.crash_in_stopping, 0, "seed {seed}");
        total += st.shutdowns;
    }
    assert!(total >= 12, "only {total} shutdowns over 8 seeds");
}

// The same seed twice gives the same actions, shutdowns included (INV-13).
#[test]
fn shutdowns_are_deterministic() {
    let sc = Scenario {
        ckpt: Some(CkptModes {
            shutdown_crash_pct: 50,
            warm_crash_pct: 50,
            ..modes()
        }),
        durable: planned_crashes(2),
        ..base()
    };
    for seed in 0..6 {
        check_seed(&sc, seed).unwrap_or_else(|f| panic!("seed {seed}: {f:?}"));
    }
}

// A machine that never stops is a failure, not a hang: the run ends with `SHUTDOWN` (INV-22 when
// a reply is missing as well), whether the machine goes quiet or keeps itself busy.
#[test]
fn a_machine_that_never_stops_fails() {
    let sc = Scenario {
        ckpt: Some(modes()),
        ..base()
    };
    for quirk in [Quirk::NeverStops, Quirk::NeverStopsBusy] {
        let f = run(&sc, 3, quirk, None).expect_err("never stops");
        assert!(
            ["SHUTDOWN", "INV-22"].contains(&f.violation.inv),
            "{quirk:?}: {f:?}"
        );
        assert_eq!(
            f.violation.inv == "INV-22",
            f.violation.detail.contains("without a reply"),
            "{quirk:?}: {f:?}"
        );
        assert!(
            f.violation.detail.contains("no Stopped"),
            "{quirk:?}: {f:?}"
        );
    }
}

// Every request has its answer when `Stopped` comes (INV-22).
#[test]
fn stopped_with_unanswered_requests_is_inv_22() {
    let sc = Scenario {
        ckpt: Some(modes()),
        ..base()
    };
    let mut failed = 0;
    for seed in 0..10 {
        match run(&sc, seed, Quirk::SilentStop, None) {
            Err(f) => {
                assert_eq!(f.violation.inv, "INV-22", "seed {seed}: {f:?}");
                assert!(f.violation.detail.contains("Stopped"), "{f:?}");
                failed += 1;
            }
            // Nothing was pending when the shutdown came.
            Ok(st) => assert!(st.shutdowns >= 1, "seed {seed}: {st:?}"),
        }
    }
    assert!(
        failed >= 3,
        "only {failed} of 10 seeds had a request pending"
    );
}

// The expectation after a real clean shutdown is the strict one of section 6.3: a durable key
// that is gone is INV-1, with the clean-shutdown wording of the model.
#[test]
fn a_violation_after_a_clean_shutdown_is_still_caught() {
    let sc = Scenario {
        ckpt: Some(modes()),
        ..base()
    };
    let mut caught = 0;
    for seed in 0..10 {
        let f = run(&sc, seed, Quirk::LosesDurableAfterClean, None).expect_err("durable keys lost");
        assert_eq!(f.violation.inv, "INV-1", "seed {seed}: {f:?}");
        assert!(
            f.violation.detail.contains("clean shutdown"),
            "seed {seed}: {f:?}"
        );
        caught += 1;
    }
    assert_eq!(caught, 10);
}

#[test]
fn fatal_on_a_clean_reopen_is_inv_19() {
    let sc = Scenario {
        ckpt: Some(modes()),
        ..base()
    };
    let (mut r, _) = runner(&sc, 0, Quirk::FatalAfterClean, None);
    let f = r.run().expect_err("clean reopen must succeed");
    assert_eq!(f.violation.inv, "INV-19");
    assert!(f
        .violation
        .detail
        .contains("cannot load shutdown checkpoint"));
    assert_eq!(r.stats().clean_reopens, 0);
}

// Without a shutdown the same machine is correct: the failure above comes from the shutdown.
#[test]
fn the_quirk_is_harmless_without_a_shutdown() {
    let sc = Scenario {
        ckpt: None,
        ..base()
    };
    for seed in 0..4 {
        toy_stats(&sc, seed).expect("passes");
        run(&sc, seed, Quirk::LosesDurableAfterClean, None).expect("no shutdown, no loss");
    }
}

// A crash in `Stopping` is an ordinary crash: no clean restart is recorded for it. Here the
// machine never stops, so every shutdown ends in a crash, and the run passes.
#[test]
fn a_crash_in_stopping_is_an_ordinary_crash() {
    let sc = Scenario {
        ckpt: Some(CkptModes {
            shutdown_crash_pct: 100,
            ..modes()
        }),
        ..base()
    };
    let mut in_stopping = 0;
    for seed in 0..6 {
        let st = run(&sc, seed, Quirk::NeverStopsBusy, None)
            .unwrap_or_else(|f| panic!("seed {seed}: {f:?}"));
        assert_eq!(st.shutdowns, 0, "seed {seed}: {st:?}");
        assert_eq!(st.clean_reopens, 0, "seed {seed}: {st:?}");
        assert_eq!(st.crash_in_stopping, st.crashes, "seed {seed}: {st:?}");
        assert_eq!(st.reopens, st.crashes, "seed {seed}: {st:?}");
        in_stopping += st.crash_in_stopping;
    }
    assert!(in_stopping >= 6, "only {in_stopping} crashes in Stopping");
}

// With a correct machine, a crash that interrupts a shutdown comes now and then before
// `Stopped`, and the run still passes.
#[test]
fn shutdowns_interrupted_by_a_crash_pass() {
    let sc = Scenario {
        ckpt: Some(CkptModes {
            shutdown_crash_pct: 100,
            shutdowns_min: 4,
            shutdowns_max: 4,
            ..modes()
        }),
        ..base()
    };
    let (mut crashed, mut stopped) = (0, 0);
    for seed in 0..8 {
        let st =
            run(&sc, seed, Quirk::SlowStop, None).unwrap_or_else(|f| panic!("seed {seed}: {f:?}"));
        crashed += st.crash_in_stopping;
        stopped += st.shutdowns;
        // A shutdown ends either way: `Stopped` or a crash.
        assert!(
            st.crash_in_stopping + st.shutdowns <= 4,
            "seed {seed}: {st:?}"
        );
    }
    assert!(
        crashed > 0 && stopped > 0,
        "{crashed} crashes, {stopped} stops"
    );
}

// A crash is drawn right after a clean reopen, and counted when it comes in the window.
#[test]
fn warm_start_crashes() {
    let sc = Scenario {
        ckpt: Some(CkptModes {
            warm_crash_pct: 100,
            warm_crash_window: 30,
            ..modes()
        }),
        ..base()
    };
    let (mut warm, mut clean) = (0, 0);
    for seed in 0..8 {
        let st = toy_stats(&sc, seed).unwrap_or_else(|f| panic!("seed {seed}: {f:?}"));
        assert!(
            st.crash_after_warm <= st.clean_reopens,
            "seed {seed}: {st:?}"
        );
        warm += st.crash_after_warm;
        clean += st.clean_reopens;
    }
    assert!(clean >= 8, "{clean} clean reopens");
    assert!(
        warm >= clean / 2,
        "{warm} crashes after {clean} clean reopens"
    );
}

// ---- aimed crashes -----------------------------------------------------------------

fn aimed(n: u32, wait: u32) -> Scenario {
    Scenario {
        ckpt: Some(CkptModes {
            aim_pct: 100,
            aim_wait: wait,
            shutdowns_min: 0,
            shutdowns_max: 0,
            ..modes()
        }),
        durable: planned_crashes(n),
        steps: 6_000,
        ..base()
    }
}

const FAKE: Fake = Fake {
    period: 40,
    segs: 2,
    while_booting: false,
};

// The runner sees the checkpoint's I/O and counts the checkpoints, those of several segments
// apart; a crash aimed at each `CkptPoint` strikes there.
#[test]
fn every_checkpoint_point_is_hit() {
    let sc = aimed(7, 400);
    let mut crash_at = [0u32; CKPT_POINTS];
    let (mut checkpoints, mut multi, mut crashes) = (0, 0, 0);
    let (mut aimed, mut missed) = (0, 0);
    for seed in 0..12 {
        let st = run(&sc, seed, Quirk::None, Some(FAKE))
            .unwrap_or_else(|f| panic!("seed {seed}: {f:?}"));
        checkpoints += st.checkpoints;
        multi += st.checkpoints_multi;
        crashes += st.crashes;
        aimed += st.aimed_crashes;
        missed += st.aims_missed;
        for (total, n) in crash_at.iter_mut().zip(st.crash_at) {
            *total += n;
        }
    }
    assert!(checkpoints > 20, "{checkpoints} checkpoints");
    assert_eq!(multi, checkpoints, "every fake checkpoint has two segments");
    assert!(crashes >= 12 * 7, "{crashes} crashes");
    assert_eq!(aimed, crashes, "every crash here is aimed");
    assert!(missed * 4 <= aimed, "{missed} of {aimed} aims missed");
    for p in CkptPoint::ALL {
        assert!(
            crash_at[p.index()] >= 3,
            "{p:?} was hit {} times: {crash_at:?}",
            crash_at[p.index()]
        );
    }
}

// A segment that is written again is trimmed first and the later blocks of a CKPT segment
// count as CKPT writes: nothing of the checkpoint looks like a commit over two segments.
#[test]
fn the_checkpoint_is_no_straddling_commit() {
    let sc = Scenario {
        ckpt: Some(modes()),
        durable: planned_crashes(0),
        steps: 3_000,
        ..base()
    };
    for seed in 0..4 {
        let st = run(&sc, seed, Quirk::None, Some(FAKE)).expect("passes");
        assert!(st.checkpoints > 5, "seed {seed}: {st:?}");
        assert_eq!(st.straddling_batches, 0, "seed {seed}: {st:?}");
    }
}

// After `aim_wait` steps an aimed crash strikes anyway: no checkpoint ever runs here.
#[test]
fn an_aimed_crash_strikes_when_its_point_never_comes() {
    let sc = aimed(5, 20);
    for seed in 0..4 {
        let st = toy_stats(&sc, seed).unwrap_or_else(|f| panic!("seed {seed}: {f:?}"));
        assert_eq!(st.crashes, 5, "seed {seed}: {st:?}");
        assert_eq!(st.crash_at, [0; CKPT_POINTS], "seed {seed}: {st:?}");
        assert_eq!(st.checkpoints, 0, "seed {seed}: {st:?}");
        // Every one of them was aimed, and none reached a point.
        assert_eq!(st.aimed_crashes, 5, "seed {seed}: {st:?}");
        assert_eq!(st.aims_missed, 5, "seed {seed}: {st:?}");
    }
}

// The opening is no checkpoint: a machine that writes the whole sequence while `Booting`
// (CKPT segments and a superblock, each with its `Sync`) leaves no trace in the counters.
#[test]
fn nothing_is_counted_while_opening() {
    let fake = Fake {
        period: 0,
        segs: 2,
        while_booting: true,
    };
    let sc = aimed(4, 30);
    for seed in 0..4 {
        let (mut r, shared) = runner(&sc, seed, Quirk::None, Some(fake));
        r.run().unwrap_or_else(|f| panic!("seed {seed}: {f:?}"));
        let st = r.stats();
        assert!(
            shared.done.get() >= 2,
            "the fake wrote {} sequences",
            shared.done.get()
        );
        assert_eq!(st.checkpoints, 0, "seed {seed}: {st:?}");
        assert_eq!(st.crash_at, [0; CKPT_POINTS], "seed {seed}: {st:?}");
    }
}

// ---- scenarios without `ckpt` ------------------------------------------------------

#[test]
fn no_older_scenario_has_ckpt_modes() {
    // `ckpt`, `cleaner` and `all` have them.
    for name in scenario_names()
        .into_iter()
        .filter(|n| !["ckpt", "cleaner", "all"].contains(n))
    {
        let sc = scenario(name).expect("listed");
        assert_eq!(sc.ckpt, None, "{name}");
        // A seed of such a scenario is the scenario.
        for seed in [0, 1, 99] {
            assert_eq!(sc.for_seed(seed), sc, "{name}");
        }
    }
}

/// Digests of seeds 0 to 2 of every older scenario that passes, recorded before part A.
/// Taken again after T-6.2 and T-6.3 for the scenarios that read STATS or have stores of 24
/// segments; `stage4_runner.rs` says why and has the same values for the seeds in both tables.
/// And after T-7.1, which adds two lines to STATS and changes nothing else, and after
/// T-7.3, which adds five. T-7.4 enables space-triggered checkpoints in the
/// 24-segment store of `durable-basic` seed 1. T-7.7 (D-38) writes every superblock twice,
/// which changes the run of every seed of a store with a file. BUG-5 changes seed 1 of
/// `durable-basic`, the store that sweeps (see `stage4_runner.rs`).
/// BUG-7 adds `space_waits` to STATS. Removing that line restores the previous digests
/// except where D-42 changes reclamation. The 24-segment store of `durable-basic`
/// seed 1 now completes 44 checkpoints and crashes once during a checkpoint sync.
/// Row d2 starts a checkpoint at low water in `cache-ssd` seeds 1 and 2. One
/// checkpoint takes effect in seed 2.
/// D-43 changes seeds 0
/// and 2 of `cache-ram`, a RAM-only store. Reclaiming the partial RAM_HOT
/// destination under pressure changes seed 0 again when it outgrows the limit.
/// D-44 changes the action streams of file-backed seeds that compact cache records
/// and updates `cache-ssd` to 5,024-6,024 keys so its working set exceeds the RAM
/// fit budget. Both seed 2 and seed 11 of `cache-ssd` exercise a reserve-triggered
/// checkpoint.
const GOLDEN: [(&str, u64, u32); 22] = [
    ("toy", 0, 0xdbab_b10c),
    ("toy", 1, 0x928d_8397),
    ("toy", 2, 0xad3f_9053),
    ("cache-ram", 0, 0xe509_c436),
    ("cache-ram", 1, 0xa060_cbc6),
    ("cache-ram", 2, 0x4b7e_9cd1),
    ("durable-basic", 0, 0x457f_3231),
    ("durable-basic", 1, 0xa8ad_d01a),
    ("durable-basic", 2, 0x2c8a_fab9),
    ("cold-read", 0, 0x65cf_fd8f),
    ("cold-read", 1, 0x9860_da8f),
    ("cold-read", 2, 0x1929_02fc),
    ("burst", 0, 0x216f_6909),
    ("burst", 1, 0xc2e4_a0ec),
    ("burst", 2, 0xdb22_e71d),
    ("burst-fast", 0, 0xc4e0_d73e),
    ("burst-fast", 1, 0xbf91_56a4),
    ("burst-fast", 2, 0x14fe_693b),
    ("cache-ssd", 0, 0x0e19_71dc),
    ("cache-ssd", 1, 0xe59d_0e6e),
    ("cache-ssd", 2, 0xeb2d_fb57),
    ("cache-ssd", 11, 0xca55_3a21),
];

// The older scenarios retain exact digest and counter checks, including
// checkpoints triggered by the SSD reserves.
#[test]
fn the_older_scenarios_match_their_recorded_digests_and_checkpoint_counts() {
    for (name, seed, want) in GOLDEN {
        let sc = scenario(name).expect("exists");
        let (digest, _) = run_seed(&sc, seed).unwrap_or_else(|f| panic!("{name} {seed}: {f:?}"));
        assert_eq!(digest, want, "{name} seed {seed}: {digest:#010x}");
        if let Some(mut r) = shard_runner(&sc, seed) {
            r.run().expect("passes");
            let st = r.stats();
            let small_store = (name, seed) == ("durable-basic", 1);
            let mut crash_at = [0; CKPT_POINTS];
            crash_at[CkptPoint::SyncInFlight.index()] = u32::from(small_store);
            let expected = RunStats {
                crashes: st.crashes,
                crash_write_in_flight: st.crash_write_in_flight,
                crash_cache_write_in_flight: st.crash_cache_write_in_flight,
                crash_sync_in_flight: st.crash_sync_in_flight,
                crash_while_opening: st.crash_while_opening,
                crash_torn: st.crash_torn,
                straddling_batches: st.straddling_batches,
                straddle_crashes: st.straddle_crashes,
                double_crashes: st.double_crashes,
                reopens: st.reopens,
                reads_booting: st.reads_booting,
                reads_ready: st.reads_ready,
                read_flips: st.read_flips,
                read_errs: st.read_errs,
                read_faults_booting: st.read_faults_booting,
                read_faults_ready: st.read_faults_ready,
                read_slows: st.read_slows,
                checkpoints: match (name, seed) {
                    ("durable-basic", 1) => 44,
                    ("cache-ssd", 2 | 11) => 1,
                    _ => 0,
                },
                crash_at,
                ..RunStats::default()
            };
            assert_eq!(st, expected, "{name} seed {seed}");
        }
    }
}

// ---- the real shard ------------------------------------------------------------------

// The real shard writes checkpoints and opens from them across multiple shutdowns.
#[test]
fn the_real_shard_stops_and_reopens() {
    let mut sc = scenario("cache-ssd").expect("exists");
    sc.steps = 20_000;
    sc.ckpt = Some(CkptModes {
        wide_pct: 0,
        shutdowns_min: 2,
        shutdowns_max: 2,
        shutdown_crash_pct: 30,
        warm_crash_pct: 30,
        ..modes()
    });
    let (mut shutdowns, mut clean, mut checkpoints) = (0, 0, 0);
    for seed in 0..4 {
        let mut r = shard_runner(&sc, seed).expect("the real shard");
        r.run().unwrap_or_else(|f| panic!("seed {seed}: {f:?}"));
        let st = r.stats();
        shutdowns += st.shutdowns;
        clean += st.clean_reopens;
        checkpoints += st.checkpoints;
    }
    assert!(shutdowns >= 2 && clean == shutdowns, "{shutdowns} {clean}");
    assert!(checkpoints >= 4, "{checkpoints}");
}

const CKPT_SEEDS: u64 = 40;

#[derive(Debug, Default, Clone, Copy)]
struct CkptLoad {
    ssd_data_bytes: u64,
    narrow_overflow_buckets: u64,
    verify_reads: u64,
    /// Starts that kept cache segments, which only a warm start does.
    warm_starts: u64,
    /// Of those, the ones that crashed within `WARM_EVENTS` events after `Ready`.
    warm_crashes: u64,
}

const WARM_EVENTS: u32 = 30;

/// Sample the real shard at structural checks, including those just before a crash.
struct CkptProbe {
    shard: Shard,
    load: Rc<Cell<CkptLoad>>,
    narrow: bool,
    /// Events since `Ready`; `None` before it.
    ready_for: Option<u32>,
    warm: bool,
    stopped: bool,
}

/// A crash drops the machine without `Stopped`.
impl Drop for CkptProbe {
    fn drop(&mut self) {
        if self.warm && !self.stopped && self.ready_for.is_some_and(|n| n <= WARM_EVENTS) {
            let mut load = self.load.get();
            load.warm_crashes += 1;
            self.load.set(load);
        }
    }
}

impl CkptProbe {
    fn note_start(&mut self, out: &[Action]) {
        self.stopped |= out.iter().any(|a| matches!(a, Action::Stopped));
        if let Some(n) = &mut self.ready_for {
            *n = n.saturating_add(1);
        } else if self.shard.phase() == Phase::Ready {
            self.ready_for = Some(0);
            let segs = self.shard.segtab();
            self.warm = segs
                .ssd_ids_in_use()
                .into_iter()
                .filter_map(|id| segs.meta(id))
                .any(|m| matches!(m.stream, Stream::C(_)) && m.rec_live > 0 && m.flushed > 0);
            let mut load = self.load.get();
            load.warm_starts += u64::from(self.warm);
            self.load.set(load);
        }
    }

    fn sample_load(&self) {
        let segs = self.shard.segtab();
        let data_bytes: u64 = segs
            .ssd_ids_in_use()
            .into_iter()
            .filter_map(|id| segs.meta(id))
            .filter(|meta| meta.rec_live > 0)
            .map(|meta| match meta.stream {
                Stream::D0 => u64::from(meta.durable),
                Stream::C(_) => u64::from(meta.flushed),
                _ => 0,
            })
            .sum();
        let stats = self.shard.stats();
        let mut load = self.load.get();
        load.ssd_data_bytes = load.ssd_data_bytes.max(data_bytes);
        if self.narrow {
            load.narrow_overflow_buckets = load
                .narrow_overflow_buckets
                .max(stats.index_overflow_buckets);
        }
        load.verify_reads = load.verify_reads.max(stats.ssd_reads_verify);
        self.load.set(load);
    }
}

impl Machine for CkptProbe {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        self.shard.handle(now, ev, out);
        self.note_start(out);
    }

    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        self.shard.tick(now, out);
        self.note_start(out);
    }

    fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String> {
        self.sample_load();
        self.shard.check_invariants(disk)
    }

    fn check_quick(&self, disk: &dyn DiskView) -> Result<(), String> {
        self.sample_load();
        self.shard.check_quick(disk)
    }

    fn phase(&self) -> Phase {
        self.shard.phase()
    }
}

struct CkptRates {
    counters: [(&'static str, u32); 13],
    crash_at: [u32; CKPT_POINTS],
    aimed: u32,
    missed: u32,
    load: CkptLoad,
}

fn ckpt_rates() -> CkptRates {
    let sc = scenario("ckpt").expect("ckpt exists");
    let narrow_buckets = sc.shard_config().expect("shard config").nbuckets;
    let load = Rc::new(Cell::new(CkptLoad::default()));
    let mut rates = CkptRates {
        counters: [("", 0); 13],
        crash_at: [0; CKPT_POINTS],
        aimed: 0,
        missed: 0,
        load: CkptLoad::default(),
    };
    for seed in 0..CKPT_SEEDS {
        let one = sc.for_seed(seed);
        let cfg = one.shard_config().expect("shard config");
        let load = Rc::clone(&load);
        let mut r = Runner::new(&one, seed, move |now, out| CkptProbe {
            shard: Shard::open(cfg.clone(), now, out),
            load: Rc::clone(&load),
            narrow: cfg.nbuckets == narrow_buckets,
            ready_for: None,
            warm: false,
            stopped: false,
        });
        r.run()
            .unwrap_or_else(|f| panic!("seed {seed}, step {}: {:?}", f.step, f.violation));
        let st = r.stats();
        let counters = [
            ("crashes", st.crashes),
            ("checkpoints", st.checkpoints),
            ("checkpoints_multi", st.checkpoints_multi),
            ("shutdowns", st.shutdowns),
            ("clean_reopens", st.clean_reopens),
            ("crash_in_stopping", st.crash_in_stopping),
            ("crash_after_warm", st.crash_after_warm),
            ("cache_found_after_clean", st.cache_found_after_clean),
            ("read_flips", st.read_flips),
            ("read_errs", st.read_errs),
            ("read_faults_booting", st.read_faults_booting),
            ("read_faults_ready", st.read_faults_ready),
            ("read_slows", st.read_slows),
        ];
        for ((label, total), (name, n)) in rates.counters.iter_mut().zip(counters) {
            *label = name;
            *total += n;
        }
        for (total, n) in rates.crash_at.iter_mut().zip(st.crash_at) {
            *total += n;
        }
        rates.aimed += st.aimed_crashes;
        rates.missed += st.aims_missed;
    }
    rates.load = load.get();
    rates
}

#[test]
fn ckpt_covers_shutdown_and_every_checkpoint_point() {
    let CkptRates {
        counters,
        crash_at,
        aimed,
        missed,
        load,
    } = ckpt_rates();
    for (name, count) in counters {
        assert!(count > 0, "{name} was never reached");
    }
    for (point, count) in CkptPoint::ALL.into_iter().zip(crash_at) {
        assert!(count > 0, "{point:?} was never reached");
    }
    assert!(aimed > 0 && missed <= aimed / 4, "{missed}/{aimed} missed");
    assert!(load.ssd_data_bytes > 32 * u64::from(SEG_SIZE), "{load:?}");
    assert!(load.narrow_overflow_buckets >= 64, "{load:?}");
    assert!(load.verify_reads > 0, "{load:?}");
    assert!(load.warm_starts > 0 && load.warm_crashes > 0, "{load:?}");
}

#[test]
#[ignore = "measures ckpt coverage and runtime"]
fn measure_ckpt_rates() {
    let start = std::time::Instant::now();
    let CkptRates {
        counters,
        crash_at,
        aimed,
        missed,
        load,
    } = ckpt_rates();
    for (name, count) in counters {
        println!("{name}: {count}");
    }
    for (point, count) in CkptPoint::ALL.into_iter().zip(crash_at) {
        println!("{point:?}: {count}");
    }
    println!("aims_missed: {missed}/{aimed}");
    println!("load peaks: {load:?}");
    println!(
        "{:.3} s/seed",
        start.elapsed().as_secs_f64() / CKPT_SEEDS as f64
    );
}

#[test]
fn aimed_crash_does_not_vanish_at_the_workload_boundary() {
    let mut sc = aimed(1, 800);
    sc.steps = 600;
    let stats = toy_stats(&sc, 0).unwrap();
    assert_eq!(stats.crashes, 1, "{stats:?}");
    assert_eq!(stats.crash_at, [0; CKPT_POINTS]);
}

#[test]
fn a_selected_warm_crash_strikes_inside_the_warm_window() {
    let sc = Scenario {
        ckpt: Some(CkptModes {
            aim_pct: 100,
            aim_wait: 40,
            warm_crash_pct: 100,
            warm_crash_window: 1,
            ..modes()
        }),
        ..base()
    };
    let stats = toy_stats(&sc, 0).unwrap();
    assert!(stats.clean_reopens > 0, "{stats:?}");
    assert_eq!(stats.crash_after_warm, stats.clean_reopens, "{stats:?}");
}

#[test]
fn a_busy_observer_without_replies_times_out() {
    let mut sc = aimed(1, 800);
    sc.steps = 600;
    let failure = run(&sc, 0, Quirk::NeverRepliesToObservation, None).unwrap_err();
    assert_eq!(failure.violation.inv, "INV-22");
    assert!(failure.violation.detail.contains("GET(s) after the reopen"));
    assert!(failure.step <= 1_400, "deadline at step {}", failure.step);
}

#[test]
fn coincident_planned_crashes_each_get_a_reopen() {
    let mut sc = aimed(5, 10);
    sc.steps = 40;
    let stats = toy_stats(&sc, 9).unwrap();
    assert_eq!(stats.crashes, 5, "{stats:?}");
    assert_eq!(stats.reopens, stats.crashes, "{stats:?}");
}

#[test]
fn a_warm_crash_due_after_the_workload_still_strikes() {
    let sc = Scenario {
        steps: 40,
        ckpt: Some(CkptModes {
            shutdowns_min: 1,
            shutdowns_max: 1,
            warm_crash_pct: 100,
            warm_crash_window: 1,
            ..modes()
        }),
        ..base()
    };
    let stats = toy_stats(&sc, 39).unwrap();
    assert_eq!(stats.clean_reopens, 1, "{stats:?}");
    assert_eq!(stats.crashes, 1, "{stats:?}");
    assert_eq!(stats.crash_after_warm, 1, "{stats:?}");
}

#[test]
fn every_plan_in_the_drain_draws_and_accounts_for_its_aim() {
    let mut sc = aimed(5, 800);
    sc.steps = 600;
    let stats = toy_stats(&sc, 0).unwrap();
    assert_eq!(stats.crashes, 5, "{stats:?}");
    assert_eq!(stats.aimed_crashes, stats.crashes, "{stats:?}");
    assert_eq!(stats.aims_missed, stats.aimed_crashes, "{stats:?}");
}

#[test]
fn short_workloads_finish_crashes_and_observations_across_300_seeds() {
    let mut sc = aimed(5, 80);
    sc.keys_min = 1;
    sc.keys_per_class = 1;
    sc.collide_tags = false;
    let modes = sc.ckpt.as_mut().unwrap();
    modes.shutdowns_min = 2;
    modes.shutdowns_max = 3;
    modes.warm_crash_pct = 100;
    modes.warm_crash_window = 1;
    let mut warm = 0;
    let mut shutdowns = 0;
    for seed in 0..300 {
        sc.steps = 20 + (seed % 41) as u32;
        let (mut r, shared) = runner(&sc, seed, Quirk::None, None);
        r.run().unwrap_or_else(|f| panic!("seed {seed}: {f:?}"));
        let st = r.stats();
        // Warm crashes replace plans. Each crash must have its own reopening step.
        assert_eq!(st.crashes, 5, "seed {seed}: {st:?}");
        assert_eq!(st.aims_missed, st.crashes, "seed {seed}: {st:?}");
        assert_eq!(st.reopens, st.crashes + st.shutdowns, "seed {seed}: {st:?}");
        assert_eq!(shared.opened.get(), st.reopens + 1, "seed {seed}: {st:?}");
        assert_eq!(st.crash_after_warm, st.clean_reopens, "seed {seed}: {st:?}");

        let observed = shared.observed.borrow();
        let reopens = &observed[1..];
        // A warm crash can interrupt after the first GET. All other observations finish.
        assert!(
            reopens.iter().all(|n| matches!(n, 1 | 2)),
            "seed {seed}: {observed:?}"
        );
        assert_eq!(
            reopens.iter().filter(|&&n| n == 1).count(),
            st.crash_after_warm as usize,
            "seed {seed}: {observed:?}"
        );
        assert_eq!(reopens.last(), Some(&2), "seed {seed}: {observed:?}");
        warm += st.crash_after_warm;
        shutdowns += st.shutdowns;
    }
    assert!(warm > 0 && shutdowns > 0);
}
