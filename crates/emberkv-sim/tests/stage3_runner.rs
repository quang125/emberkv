//! T-3.5: crashes in the simulator, on the real shard with a file.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use emberkv_core::api::{Action, DiskView, Event, Machine, Op, Phase, Response};
use emberkv_core::consts::VAL_MAX;
use emberkv_core::shard::Shard;
use emberkv_core::types::{Class, Time};
use emberkv_sim::runner::{RunStats, Runner, OBSERVER_CONN};
use emberkv_sim::scenario::{scenario, Chance, Scenario};

fn durable_basic() -> Scenario {
    scenario("durable-basic").expect("durable-basic exists")
}

// ---------------------------------------------------------------------------
// Measuring what a seed of `durable-basic` really does
// ---------------------------------------------------------------------------

/// What one run of a seed saw, beyond the runner's `RunStats`.
#[derive(Debug, Default, Clone)]
struct Tally {
    /// Durable PUT or DELETE answered `ERR_FULL`.
    durable_full: u32,
    /// Durable commands the shard refused for lack of SSD segments (`full_ssd`).
    full_ssd: u64,
    /// Durable commands that parked at the SSD reserve.
    space_waits: u64,
    /// A durable GET answered `NOT_FOUND` for a key whose confirmed PUT had a TTL that
    /// has run out.
    ttl_expiry: u32,
    /// After a reopen, the observation of a key whose last confirmed write was a DELETE
    /// found it gone.
    delete_then_reopen: u32,
    /// Durable PUTs confirmed.
    durable_puts_ok: u32,
}

/// What the last confirmed durable write of a key was.
#[derive(Debug, Clone, Copy)]
enum Last {
    Put { expire_at: u32 },
    Delete,
}

struct Probe {
    shard: Shard,
    tally: Rc<RefCell<Tally>>,
    /// Durable writes waiting for their reply, by (conn, req_id).
    pending: BTreeMap<(u64, u32), (Vec<u8>, Last)>,
    /// GETs of durable keys waiting for their reply.
    gets: BTreeMap<(u64, u32), Vec<u8>>,
    last: Rc<RefCell<BTreeMap<Vec<u8>, Last>>>,
    seen_full_ssd: u64,
    seen_space_waits: u64,
}

impl Machine for Probe {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        if let Event::Request { conn, req_id, op } = &ev {
            match op {
                Op::Put {
                    class: Class::Durable,
                    key,
                    ttl_s,
                    ..
                } => {
                    let expire_at = if *ttl_s == 0 {
                        0
                    } else {
                        now.wall_s.saturating_add(*ttl_s)
                    };
                    self.pending
                        .insert((*conn, *req_id), (key.clone(), Last::Put { expire_at }));
                }
                Op::Delete {
                    class: Class::Durable,
                    key,
                } => {
                    self.pending
                        .insert((*conn, *req_id), (key.clone(), Last::Delete));
                }
                Op::Get {
                    class: Class::Durable,
                    key,
                } => {
                    self.gets.insert((*conn, *req_id), key.clone());
                }
                _ => {}
            }
        }
        let first = out.len();
        self.shard.handle(now, ev, out);
        self.note(now, &out[first..]);
    }

    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        let first = out.len();
        self.shard.tick(now, out);
        self.note(now, &out[first..]);
    }

    fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String> {
        self.shard.check_invariants(disk)
    }

    fn check_quick(&self, disk: &dyn DiskView) -> Result<(), String> {
        self.shard.check_quick(disk)
    }

    fn phase(&self) -> Phase {
        self.shard.phase()
    }
}

impl Probe {
    fn note(&mut self, now: Time, actions: &[Action]) {
        let mut t = self.tally.borrow_mut();
        let stats = self.shard.stats();
        t.full_ssd += stats.full_ssd.saturating_sub(self.seen_full_ssd);
        self.seen_full_ssd = stats.full_ssd;
        t.space_waits += stats.space_waits.saturating_sub(self.seen_space_waits);
        self.seen_space_waits = stats.space_waits;
        for a in actions {
            let Action::Reply { conn, req_id, resp } = a else {
                continue;
            };
            let id = (*conn, *req_id);
            if let Some((key, last)) = self.pending.remove(&id) {
                match resp {
                    Response::Ok => {
                        if matches!(last, Last::Put { .. }) {
                            t.durable_puts_ok += 1;
                        }
                        self.last.borrow_mut().insert(key, last);
                    }
                    Response::ErrFull => t.durable_full += 1,
                    _ => {}
                }
            }
            if let Some(key) = self.gets.remove(&id) {
                if matches!(resp, Response::NotFound) {
                    match self.last.borrow().get(&key) {
                        Some(Last::Put { expire_at })
                            if *expire_at != 0 && *expire_at <= now.wall_s =>
                        {
                            t.ttl_expiry += 1;
                        }
                        Some(Last::Delete) if *conn == OBSERVER_CONN => t.delete_then_reopen += 1,
                        _ => {}
                    }
                }
            }
        }
    }
}

/// Runs one seed of `sc` with the probe; the run's stats and tally.
fn measure_seed(sc: &Scenario, seed: u64) -> (RunStats, Tally) {
    let cfg = sc.shard_config().expect("a shard scenario");
    let tally = Rc::new(RefCell::new(Tally::default()));
    let last = Rc::new(RefCell::new(BTreeMap::new()));
    let t = tally.clone();
    let mut runner = Runner::new(sc, seed, move |now, out| Probe {
        shard: Shard::open(cfg.clone(), now, out),
        tally: t.clone(),
        pending: BTreeMap::new(),
        gets: BTreeMap::new(),
        last: last.clone(),
        seen_full_ssd: 0,
        seen_space_waits: 0,
    });
    if let Err(f) = runner.run() {
        panic!("seed {seed}: {f:?}");
    }
    let done = tally.borrow().clone();
    (runner.stats(), done)
}

/// Rates per 100 seeds of each element of `durable-basic`:
/// `cargo test --release -p emberkv-sim --test stage3_runner -- --ignored --nocapture measure`.
/// `MEASURE_SEEDS` (default 100) sets the seeds, run on 12 threads.
#[test]
#[ignore = "measurement, not a gate"]
fn measure_durable_basic_rates() {
    let n: u64 = std::env::var("MEASURE_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let sc = durable_basic();
    let threads = 12u64;
    let results: Vec<(RunStats, Tally)> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|k| {
                let sc = &sc;
                s.spawn(move || {
                    (0..n)
                        .filter(|seed| seed % threads == k)
                        .map(|seed| measure_seed(sc, seed))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("no panic"))
            .collect()
    });
    let rate = |f: &dyn Fn(&(RunStats, Tally)) -> bool| -> u64 {
        results.iter().filter(|r| f(r)).count() as u64 * 100 / n
    };
    let sum = |f: &dyn Fn(&(RunStats, Tally)) -> u64| -> u64 { results.iter().map(f).sum::<u64>() };
    println!("seeds measured: {n}  (rates are seeds out of 100 with the element at least once; sums are over all seeds)");
    let rows: [(&str, u64, u64); 13] = [
        (
            "crash (any)",
            rate(&|r| r.0.crashes > 0),
            sum(&|r| u64::from(r.0.crashes)),
        ),
        (
            "crash, write in flight",
            rate(&|r| r.0.crash_write_in_flight > 0),
            sum(&|r| u64::from(r.0.crash_write_in_flight)),
        ),
        (
            "crash, sync in flight",
            rate(&|r| r.0.crash_sync_in_flight > 0),
            sum(&|r| u64::from(r.0.crash_sync_in_flight)),
        ),
        (
            "crash during opening/observing",
            rate(&|r| r.0.crash_while_opening > 0),
            sum(&|r| u64::from(r.0.crash_while_opening)),
        ),
        (
            "double crash",
            rate(&|r| r.0.double_crashes > 0),
            sum(&|r| u64::from(r.0.double_crashes)),
        ),
        (
            "torn batch (prefix or holes)",
            rate(&|r| r.0.crash_torn > 0),
            sum(&|r| u64::from(r.0.crash_torn)),
        ),
        (
            "batch across two segments",
            rate(&|r| r.0.straddling_batches > 0),
            sum(&|r| u64::from(r.0.straddling_batches)),
        ),
        (
            "crash of a straddling batch",
            rate(&|r| r.0.straddle_crashes > 0),
            sum(&|r| u64::from(r.0.straddle_crashes)),
        ),
        (
            "ERR_FULL, SSD reserve",
            rate(&|r| r.1.full_ssd > 0),
            sum(&|r| r.1.full_ssd),
        ),
        (
            "Wait at the SSD reserve",
            rate(&|r| r.1.space_waits > 0),
            sum(&|r| r.1.space_waits),
        ),
        (
            "ERR_FULL, RAM (not SSD)",
            rate(&|r| u64::from(r.1.durable_full) > r.1.full_ssd),
            sum(&|r| u64::from(r.1.durable_full).saturating_sub(r.1.full_ssd)),
        ),
        (
            "TTL expiry of a durable key",
            rate(&|r| r.1.ttl_expiry > 0),
            sum(&|r| u64::from(r.1.ttl_expiry)),
        ),
        (
            "DELETE, then reopen",
            rate(&|r| r.1.delete_then_reopen > 0),
            sum(&|r| u64::from(r.1.delete_then_reopen)),
        ),
    ];
    for (name, per100, total) in rows {
        println!("{name:<34} {per100:>4} / 100   (total {total})");
    }
    println!(
        "durable PUTs confirmed per seed: {}",
        sum(&|r| u64::from(r.1.durable_puts_ok)) / n
    );
}

// ---------------------------------------------------------------------------
// Gates
// ---------------------------------------------------------------------------

/// Seeds the next tests look at, run on `THREADS` threads.
const SEEDS: u64 = 36;
const THREADS: u64 = 6;

fn measure_many(sc: &Scenario, seeds: u64) -> Vec<(RunStats, Tally)> {
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..THREADS)
            .map(|k| {
                s.spawn(move || {
                    (0..seeds)
                        .filter(|seed| seed % THREADS == k)
                        .map(|seed| measure_seed(sc, seed))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("no panic"))
            .collect()
    })
}

// Acceptance 1 (a few seeds; the gate itself is `emberkv-sim --seeds 0..5000 --scenario
// durable-basic`), and the shape of a run: 1 to 5 crashes, and every element the
// scenario promises (T-3.5, and the "Risks" section of stage 3) happens in the
// seeds, so that changing a probability or a mode to nothing fails here.
#[test]
fn every_element_of_durable_basic_happens() {
    let sc = durable_basic();
    let results = measure_many(&sc, SEEDS);
    assert_eq!(results.len() as u64, SEEDS);
    let any = |f: &dyn Fn(&(RunStats, Tally)) -> bool| results.iter().filter(|r| f(r)).count();
    for (stats, _) in &results {
        assert!((1..=5).contains(&stats.crashes), "{stats:?}");
        assert_eq!(stats.reopens, stats.crashes, "{stats:?}");
    }
    let third = results.len() / 3;
    assert!(any(&|r| r.0.crash_write_in_flight > 0) > third);
    assert!(any(&|r| r.0.crash_sync_in_flight > 0) > third / 2);
    assert!(any(&|r| r.0.crash_while_opening > 0) > third / 2);
    assert!(any(&|r| r.0.crash_torn > 0) > third);
    assert!(any(&|r| r.0.straddling_batches > 0) > 2 * third);
    assert!(any(&|r| r.0.straddle_crashes > 0) > third);
    assert!(any(&|r| r.0.double_crashes > 0) > third / 2);
    assert!(
        any(&|r| r.1.space_waits > 0) > 0,
        "durable writes wait at the SSD reserve"
    );
    assert!(any(&|r| r.1.ttl_expiry > 0) > third);
    assert!(any(&|r| r.1.delete_then_reopen > 0) > third);
    assert!(any(&|r| r.1.durable_puts_ok > 100) > 2 * third);
}

// D-42 lets the 24-segment stores reclaim before answering. Force the same
// workload onto a smaller store to keep exercising a genuine reserve refusal.
#[test]
fn durable_basic_refuses_writes_when_the_live_load_exceeds_the_ssd_reserve() {
    let mut sc = durable_basic();
    let durable = sc.durable.as_mut().expect("durable modes");
    durable.small_ssd_pct = 100;
    durable.small_ssd_segs = 18;
    let (_, tally) = measure_seed(&sc, 1);
    assert!(tally.durable_puts_ok > 0, "{tally:?}");
    assert!(tally.full_ssd > 0, "{tally:?}");
}

// A durable image can now be evicted. To exercise a genuine RAM refusal,
// fill the RAM with writes while the first commit is still in flight.
#[test]
fn an_uncommitted_burst_can_exhaust_ram_before_the_ssd_reserve() {
    let mut sc = durable_basic();
    sc.steps = 6000;
    sc.durable = None;
    sc.durable_pct = 100;
    sc.get_pct = 0;
    sc.put_pct = 100;
    sc.delete_pct = 0;
    sc.keys_min = 16384;
    sc.keys_per_class = sc.keys_min;
    sc.collide_tags = false;
    sc.value_min = VAL_MAX as u32;
    sc.value_max = sc.value_min;
    sc.value_small_pct = 0;
    sc.gap_max_ns = 100;
    sc.io_lat_min_ns = 1_000_000;
    sc.io_lat_max_ns = sc.io_lat_min_ns;
    sc.bad_cmd = Chance::NEVER;
    sc.close_conn = Chance::NEVER;
    let (_, tally) = measure_seed(&sc, 0);
    assert_eq!(tally.full_ssd, 0);
    assert!(tally.durable_full > 0, "ERR_FULL from RAM");
    assert!(tally.durable_puts_ok > 0);
}

// Acceptance 3 (a few seeds): the same seed run twice gives the same `digest`, crashes
// included.
#[test]
fn a_seed_runs_twice_with_the_same_digest() {
    let sc = durable_basic();
    for seed in [0, 1, 2] {
        emberkv_sim::runner::check_seed(&sc, seed).unwrap_or_else(|f| panic!("{f:?}"));
    }
}

// `durable-basic` was the default scenario from T-3.5 to T-4.3, then `cold-read` to T-5.4;
// from T-5.5 it is `cache-ssd` (`stage5_runner.rs`), and this one stays a scenario of the
// full gate.
#[test]
fn durable_basic_is_not_the_default_scenario_any_more() {
    assert_eq!(emberkv_sim::scenario::DEFAULT_SCENARIO, "all");
    assert_eq!(durable_basic().name, "durable-basic");
}

// Acceptance 6, through the public API: a written and durable range stays readable after
// `trim_noop`, and a write to it is accepted.
#[test]
fn trim_noop_keeps_data_and_lifts_the_inv10_mark() {
    use emberkv_core::consts::{BLOCK, SEG_BASE};
    use emberkv_sim::disk::SimDisk;
    let block = BLOCK as usize;
    let mut disk = SimDisk::new(SEG_BASE + 4 * u64::from(BLOCK));
    let t = disk.submit_write(SEG_BASE, &vec![7; block]).expect("ok");
    disk.complete_write(t);
    let s = disk.submit_sync();
    disk.complete_sync(s);
    assert!(disk.submit_write(SEG_BASE, &vec![8; block]).is_err());
    disk.trim_noop(SEG_BASE, u64::from(BLOCK));
    assert_eq!(disk.read(SEG_BASE, BLOCK), vec![7; block]);
    let t = disk
        .submit_write(SEG_BASE, &vec![8; block])
        .expect("accepted");
    disk.complete_write(t);
    assert_eq!(disk.read(SEG_BASE, BLOCK), vec![8; block]);
}

// ---------------------------------------------------------------------------
// Fake machines: acceptance 4, 5 and 7
// ---------------------------------------------------------------------------

use std::cell::Cell;

use emberkv_buf::AlignedBuf;
use emberkv_core::api::{IoBuf, IoId};
use emberkv_core::consts::SB_SIZE;
use emberkv_sim::runner::{Failure, FATAL};
use emberkv_sim::scenario::DurableModes;

const INV_19: &str = "INV-19";

/// What a fake machine does.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Plan {
    /// Answers every request and does nothing else.
    Quiet,
    /// At its first request, overwrites the superblock copies `copies` (offset 0 is copy
    /// 0, 4096 is copy 1) with garbage, then `Sync` if `sync`.
    Garbage { copies: [bool; 2], sync: bool },
    /// `Fatal` when opened for the n-th time (the first opening is 0).
    FatalOnOpen(u32),
    /// `Fatal` at the n-th request.
    FatalAtRequest(u32),
    /// After a crash, boots first: `WakeAt`, then `Ready` on the next tick.
    BootsAfterCrash,
}

/// What the runner called, in order.
#[derive(Debug, Clone, PartialEq)]
enum Called {
    Opened(u32),
    Ready(u32),
    Full(u32),
    Quick,
    Get(u32),
}

struct Fake {
    plan: Plan,
    instance: u32,
    phase: Phase,
    requests: u32,
    log: Rc<RefCell<Vec<Called>>>,
    fulls: Rc<Cell<u32>>,
}

type Opens = Rc<Cell<u32>>;

fn fake_runner(sc: &Scenario, seed: u64, plan: Plan) -> (Runner<Fake>, Rc<RefCell<Vec<Called>>>) {
    let log = Rc::new(RefCell::new(Vec::new()));
    let fulls = Rc::new(Cell::new(0));
    let opens: Opens = Rc::new(Cell::new(0));
    let l = log.clone();
    let runner = Runner::new(sc, seed, move |now, out| {
        let instance = opens.get();
        opens.set(instance + 1);
        l.borrow_mut().push(Called::Opened(instance));
        let booting = plan == Plan::BootsAfterCrash && instance > 0;
        if booting {
            out.push(Action::WakeAt {
                mono_ns: now.mono_ns + 1_000,
            });
        } else {
            l.borrow_mut().push(Called::Ready(instance));
        }
        if plan == Plan::FatalOnOpen(instance) {
            out.push(Action::Fatal {
                reason: "fake: cannot open".to_string(),
            });
        }
        Fake {
            plan,
            instance,
            phase: if booting {
                Phase::Booting
            } else {
                Phase::Ready
            },
            requests: 0,
            log: l.clone(),
            fulls: fulls.clone(),
        }
    });
    (runner, log)
}

fn garbage_write(io: u64, offset: u64) -> Action {
    let mut buf = AlignedBuf::zeroed(SB_SIZE as usize).expect("4096 bytes");
    buf.as_mut_slice().fill(0xA5);
    Action::Write {
        io: IoId(io),
        offset,
        buf: IoBuf::Owned(buf),
    }
}

impl Machine for Fake {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        let Event::Request { conn, req_id, op } = ev else {
            return;
        };
        self.requests += 1;
        if self.plan == Plan::FatalAtRequest(self.requests) {
            out.push(Action::Fatal {
                reason: "fake: broken".to_string(),
            });
            return;
        }
        if let Plan::Garbage { copies, sync } = self.plan {
            if self.requests == 1 {
                for (i, hit) in copies.iter().enumerate() {
                    if *hit {
                        out.push(garbage_write(100 + i as u64, i as u64 * SB_SIZE));
                    }
                }
                if sync {
                    out.push(Action::Sync { io: IoId(200) });
                }
            }
        }
        let resp = match op {
            Op::Get { .. } => {
                self.log.borrow_mut().push(Called::Get(self.instance));
                Response::NotFound
            }
            Op::Stats => Response::Stats(String::new()),
            Op::Put { .. } | Op::Delete { .. } => Response::Ok,
        };
        out.push(Action::Reply { conn, req_id, resp });
    }

    fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {
        if self.phase == Phase::Booting {
            self.phase = Phase::Ready;
            self.log.borrow_mut().push(Called::Ready(self.instance));
        }
    }

    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        self.fulls.set(self.fulls.get() + 1);
        self.log.borrow_mut().push(Called::Full(self.instance));
        Ok(())
    }

    fn check_quick(&self, _disk: &dyn DiskView) -> Result<(), String> {
        self.log.borrow_mut().push(Called::Quick);
        Ok(())
    }

    fn phase(&self) -> Phase {
        self.phase
    }
}

/// `durable-basic` with only STATS requests, one planned crash and no forced mode: a
/// fake that answers `Stats` to everything is correct.
fn stats_only(steps: u32) -> Scenario {
    let d = durable_basic().durable.expect("modes");
    Scenario {
        steps,
        get_pct: 0,
        put_pct: 0,
        delete_pct: 0,
        close_conn: Chance::NEVER,
        bad_cmd: Chance::NEVER,
        clock_jump: Chance::NEVER,
        durable: Some(DurableModes {
            crashes_min: 1,
            crashes_max: 1,
            straddle: Chance::NEVER,
            double: Chance::NEVER,
            heavy_pct: 0,
            small_ssd_pct: 0,
            ..d
        }),
        ..durable_basic()
    }
}

fn run_fake(plan: Plan, steps: u32) -> (Result<u32, Failure>, Vec<Called>) {
    let (mut runner, log) = fake_runner(&stats_only(steps), 5, plan);
    let result = runner.run();
    let calls = log.borrow().clone();
    (result, calls)
}

// Acceptance 4: both superblocks overwritten with garbage and synced: INV-19.
#[test]
fn garbage_over_both_superblocks_is_inv_19() {
    let plan = Plan::Garbage {
        copies: [true, true],
        sync: true,
    };
    let (result, _) = run_fake(plan, 300);
    let f = result.expect_err("no valid superblock is left");
    assert_eq!(f.violation.inv, INV_19, "{f:?}");
    assert!(f.violation.detail.contains("superblock"), "{f:?}");
}

// Acceptance 4, the other way round: the check counts what is durable and valid.
#[test]
fn one_valid_superblock_is_enough() {
    // Copy 1 is the older one: garbage over it, synced, leaves copy 2 valid.
    let older = Plan::Garbage {
        copies: [true, false],
        sync: true,
    };
    let (result, _) = run_fake(older, 300);
    assert!(result.is_ok(), "{result:?}");
    // One copy in flight and no crash: fine.
    let one = Plan::Garbage {
        copies: [true, false],
        sync: false,
    };
    let (result, _) = run_fake(one, 300);
    assert!(result.is_ok(), "{result:?}");
    // Garbage over the newest copy is the write rule of INV-19 (`docs/sim.md` section 3),
    // before any crash can show the damage.
    let newest = Plan::Garbage {
        copies: [false, true],
        sync: true,
    };
    let (result, _) = run_fake(newest, 300);
    let f = result.expect_err("copy 2 is the newest");
    assert_eq!(f.violation.inv, INV_19, "{f:?}");
    assert!(
        f.violation.detail.contains("the newest durable one"),
        "{f:?}"
    );
    // Two copies overwritten one after the other: the second write comes while the
    // first is not durable (the check at a crash, `superblock_problem`, has its own unit
    // tests in `runner.rs`).
    let both = Plan::Garbage {
        copies: [true, true],
        sync: false,
    };
    let (result, _) = run_fake(both, 300);
    let f = result.expect_err("both copies are being overwritten");
    assert_eq!(f.violation.inv, INV_19, "{f:?}");
}

// Acceptance 5: `Fatal` when opened after a crash is INV-19; in the middle of a normal
// run it keeps its label.
#[test]
fn fatal_while_reopening_is_inv_19_and_fatal_otherwise_is_fatal() {
    let (result, calls) = run_fake(Plan::FatalOnOpen(1), 400);
    let f = result.expect_err("the second opening is fatal");
    assert_eq!(f.violation.inv, INV_19, "{f:?}");
    assert!(calls.contains(&Called::Opened(1)), "{calls:?}");
    // The first opening, before any crash, is not a reopening.
    let (result, _) = run_fake(Plan::FatalOnOpen(0), 400);
    assert_eq!(result.expect_err("fatal").violation.inv, FATAL);
    let (result, _) = run_fake(Plan::FatalAtRequest(5), 400);
    assert_eq!(result.expect_err("fatal").violation.inv, FATAL);
}

// Acceptance 7: after each reopening the full check runs as soon as the machine is
// `Ready`, before the first GET of the observation.
#[test]
fn the_full_check_runs_when_a_reopened_machine_is_ready() {
    for plan in [Plan::Quiet, Plan::BootsAfterCrash] {
        let (result, calls) = run_fake(plan, 400);
        assert!(result.is_ok(), "{plan:?}: {result:?}");
        assert!(
            calls.contains(&Called::Opened(1)),
            "a crash came: {calls:?}"
        );
        for k in 1..=calls
            .iter()
            .filter(|c| matches!(c, Called::Opened(_)))
            .count() as u32
            - 1
        {
            let at = |want: Called| calls.iter().position(|c| *c == want);
            let ready = at(Called::Ready(k)).expect("ready");
            let first_get = at(Called::Get(k)).expect("observed");
            let full = calls[ready..first_get]
                .iter()
                .position(|c| *c == Called::Full(k))
                .expect("a full check between Ready and the first GET");
            // Right away: nothing but the periodic checks of other steps in between,
            // and no GET: the booting machine is not checked before it is ready.
            assert!(
                calls[..ready].iter().all(|c| *c != Called::Full(k)),
                "{plan:?}: a full check of machine {k} before it was Ready: {calls:?}"
            );
            assert!(full < 2, "{plan:?}: {calls:?}");
        }
    }
}
