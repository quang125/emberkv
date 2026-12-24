//! Integration tests of the toy store under the runner and the harness
//! (`docs/stages/stage-1.md` T-1.8 and T-1.9).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use emberkv_core::api::{Action, DiskView, Event, Machine, Op, Phase, Response};
use emberkv_core::consts::{BLOCK, SEG_BASE};
use emberkv_core::types::{Class, Time};
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::{CrashProfile, SimDisk};
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;
use emberkv_sim::runner::{check_seed, run_seed, Failure, Runner};
use emberkv_sim::scenario::{scenario, Chance, Scenario, DEFAULT_SCENARIO};
use emberkv_sim::toy::{ToyBug, ToyConfig, ToyStore};
use emberkv_sim::workload::Workload;

const DISK: u64 = SEG_BASE + 64 * BLOCK as u64;
const BLOCK_U64: u64 = BLOCK as u64;
const LOSE_ALL: CrashProfile = CrashProfile {
    lose_pct: 100,
    torn_pct: 0,
    holes_pct: 0,
};
const TORN_ALL: CrashProfile = CrashProfile {
    lose_pct: 0,
    torn_pct: 100,
    holes_pct: 0,
};
const HOLES_ALL: CrashProfile = CrashProfile {
    lose_pct: 0,
    torn_pct: 0,
    holes_pct: 100,
};
/// Value length of a record that spans two blocks and whose body reaches into
/// the last 512-byte piece: a torn prefix (at most 15 of 16 pieces) never
/// leaves it whole.
const BIG: usize = 8_000;
/// Seeds searched for the first failure of a `toy-*` scenario.
const BUG_SEEDS: u64 = 200;

fn toy() -> Scenario {
    scenario("toy").expect("toy exists")
}

fn clock() -> Clock {
    Clock {
        mono_ns: 0,
        wall_s: 1_000,
    }
}

/// A toy store opened on `disk`, not yet run.
fn opening(disk: SimDisk) -> Harness<ToyStore> {
    let cfg = ToyConfig {
        bug: ToyBug::None,
        seed: 0,
        disk_bytes: DISK,
    };
    Harness::new(disk, clock(), move |now, out| ToyStore::open(cfg, now, out))
}

/// A toy store opened on `disk` and run until it is `Ready`. The opening
/// only reads.
fn booted(disk: SimDisk) -> Harness<ToyStore> {
    let mut h = opening(disk);
    assert_eq!(h.machine.phase(), Phase::Booting);
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Ready);
    assert!(h.take_replies().is_empty());
    let log = h.action_log();
    assert!(!log.is_empty());
    assert!(log.iter().all(|a| a.starts_with("Read")), "{log:?}");
    h
}

fn harness() -> Harness<ToyStore> {
    booted(SimDisk::new(DISK))
}

fn put(key: &[u8], value: &[u8]) -> Op {
    Op::Put {
        class: Class::Durable,
        key: key.to_vec(),
        value: value.to_vec(),
        ttl_s: 0,
    }
}

fn del(key: &[u8]) -> Op {
    Op::Delete {
        class: Class::Durable,
        key: key.to_vec(),
    }
}

/// A value of `len` bytes, signed with `seq`, the rest a fixed pattern.
fn value(seq: u64, len: usize) -> Vec<u8> {
    let mut v: Vec<u8> = (0..len).map(|i| (i % 199) as u8 + 1).collect();
    v[..8].copy_from_slice(&seq.to_le_bytes());
    v
}

/// GET of a durable key, answered at once.
fn get(h: &mut Harness<ToyStore>, key: &[u8]) -> Response {
    h.request(
        9,
        1,
        Op::Get {
            class: Class::Durable,
            key: key.to_vec(),
        },
    );
    match h.take_replies().as_slice() {
        [(9, 1, resp)] => resp.clone(),
        other => panic!("expected one reply, got {other:?}"),
    }
}

/// A durable write, run until it is answered `OK`.
fn synced(h: &mut Harness<ToyStore>, req_id: u32, op: Op) {
    h.request(1, req_id, op);
    h.run_until_idle();
    assert_eq!(h.take_replies(), vec![(1, req_id, Response::Ok)]);
}

/// Offsets of the `Write` actions in the log, in order.
fn write_offsets(log: &[String]) -> Vec<u64> {
    log.iter()
        .filter(|a| a.starts_with("Write"))
        .map(|a| {
            let rest = &a[a.find("offset: ").expect("an offset") + "offset: ".len()..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().expect("a number")
        })
        .collect()
}

// T-1.8 acceptance 3: run_seed of toy passes for seeds 0 to 19.
#[test]
fn toy_seeds_0_to_19_pass() {
    let sc = toy();
    assert_eq!(sc.name, DEFAULT_SCENARIO);
    for seed in 0..20 {
        if let Err(f) = run_seed(&sc, seed) {
            panic!("seed {seed}: {f:#?}");
        }
    }
}

// T-1.8 acceptance 4: same seed, same digest; seeds 0 and 1 differ; check_seed passes.
#[test]
fn digests_are_deterministic() {
    let sc = toy();
    let a = run_seed(&sc, 0).expect("seed 0 passes");
    assert_eq!(run_seed(&sc, 0), Ok(a));
    let b = run_seed(&sc, 1).expect("seed 1 passes");
    assert_ne!(a, b);
    for seed in 0..3 {
        assert_eq!(check_seed(&sc, seed), Ok(()), "seed {seed}");
    }
}

// A toy store whose log fills up answers ERR_FULL, which the model accepts,
// also across crashes (the replay reaches the end of the disk).
#[test]
fn toy_passes_when_the_log_is_full() {
    let sc = Scenario {
        disk_bytes: SEG_BASE + 16 * BLOCK_U64,
        ..toy()
    };
    for seed in 0..5 {
        if let Err(f) = run_seed(&sc, seed) {
            panic!("seed {seed}: {f:#?}");
        }
    }
}

// T-1.8 acceptance 6: a durable PUT has no reply until its sync; then exactly
// one OK, after one Write and then one Sync.
#[test]
fn durable_put_through_the_harness() {
    let mut h = harness();
    let boot = h.action_log().len();
    h.request(1, 1, put(b"k", b"value-01"));
    assert!(h.take_replies().is_empty());
    h.run_until_idle();
    assert_eq!(h.take_replies(), vec![(1, 1, Response::Ok)]);
    let log = &h.action_log()[boot..];
    let io: Vec<&str> = log
        .iter()
        .filter(|a| !a.starts_with("Reply"))
        .map(|a| a.split([' ', '{']).next().unwrap_or(""))
        .collect();
    assert_eq!(io, vec!["Write", "Sync"]);
    assert!(log[0].starts_with("Write"));
    assert!(log[1].starts_with("Sync"));
    assert!(log[2].starts_with("Reply"));
    assert!(h.disk.is_stable(SEG_BASE, BLOCK as usize));
    assert_eq!(get(&mut h, b"k"), Response::Value(b"value-01".to_vec()));
}

fn nonzero(disk: &SimDisk) -> bool {
    disk.read(SEG_BASE, BLOCK).iter().any(|&b| b != 0)
}

// T-1.8 acceptance 7: crash with lose_pct = 100 after a durable PUT whose sync
// has not completed: the area of that write reads as zeros.
#[test]
fn crash_loses_the_unsynced_write() {
    // Write submitted, not completed.
    let mut h = harness();
    h.request(1, 1, put(b"k", b"value-01"));
    let disk = h.crash(&mut Rng::new(1), &LOSE_ALL);
    assert!(!nonzero(&disk));

    // Write completed and Sync submitted, not completed.
    let mut h = harness();
    h.request(1, 1, put(b"k", b"value-01"));
    assert!(h.step());
    assert!(nonzero(&h.disk), "the completed write is visible");
    assert!(h.take_replies().is_empty());
    let disk = h.crash(&mut Rng::new(1), &LOSE_ALL);
    assert_eq!(disk.read(SEG_BASE, BLOCK), vec![0; BLOCK as usize]);

    // After SyncDone the write survives the same crash.
    let mut h = harness();
    h.request(1, 1, put(b"k", b"value-01"));
    h.run_until_idle();
    let disk = h.crash(&mut Rng::new(1), &LOSE_ALL);
    assert!(nonzero(&disk));
}

// While the log is read back, requests get ERR_NOT_READY.
#[test]
fn requests_while_booting_are_not_ready() {
    let mut h = opening(SimDisk::new(DISK));
    assert_eq!(h.machine.phase(), Phase::Booting);
    h.request(
        1,
        1,
        Op::Get {
            class: Class::Durable,
            key: b"k".to_vec(),
        },
    );
    h.request(1, 2, put(b"k", b"value-01"));
    assert_eq!(
        h.take_replies(),
        vec![(1, 1, Response::ErrNotReady), (1, 2, Response::ErrNotReady)]
    );
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Ready);
    // The refused PUT left nothing behind.
    assert_eq!(get(&mut h, b"k"), Response::NotFound);
    assert!(write_offsets(h.action_log()).is_empty());
}

// T-1.9 acceptance 1: a synced durable PUT survives a crash that loses every
// pending write; an unsynced one is gone and the key shows its earlier state.
#[test]
fn reopen_after_crash_keeps_synced_and_drops_unsynced() {
    let v1 = value(1, 100);
    let mut h = harness();
    synced(&mut h, 1, put(b"k", &v1));
    let disk = h.crash(&mut Rng::new(1), &LOSE_ALL);
    let mut h = booted(disk);
    assert_eq!(get(&mut h, b"k"), Response::Value(v1.clone()));

    // Overwrite written and completed, sync submitted, crash: the old value.
    h.request(1, 2, put(b"k", &value(2, 100)));
    assert!(h.step());
    assert!(h.take_replies().is_empty());
    let disk = h.crash(&mut Rng::new(2), &LOSE_ALL);
    let mut h = booted(disk);
    assert_eq!(get(&mut h, b"k"), Response::Value(v1.clone()));

    // DELETE submitted, crash: still there. PUT of a new key: still absent.
    h.request(1, 3, del(b"k"));
    let disk = h.crash(&mut Rng::new(3), &LOSE_ALL);
    let mut h = booted(disk);
    assert_eq!(get(&mut h, b"k"), Response::Value(v1.clone()));
    h.request(1, 4, put(b"new", &value(4, 100)));
    assert!(h.step());
    let disk = h.crash(&mut Rng::new(4), &LOSE_ALL);
    let mut h = booted(disk);
    assert_eq!(get(&mut h, b"new"), Response::NotFound);
    assert_eq!(get(&mut h, b"k"), Response::Value(v1.clone()));

    // A synced DELETE survives too; the next record goes right after the
    // last valid one, where the lost writes were.
    synced(&mut h, 5, del(b"k"));
    assert_eq!(write_offsets(h.action_log()), vec![SEG_BASE + BLOCK_U64]);
    let disk = h.crash(&mut Rng::new(5), &LOSE_ALL);
    let mut h = booted(disk);
    assert_eq!(get(&mut h, b"k"), Response::NotFound);
}

/// T-1.9 acceptance 2: the last write is torn by `profile`; the store reopens,
/// writes on, crashes again with a torn write, and reopens with every
/// confirmed write of both runs.
fn torn_last_write(profile: CrashProfile, seed: u64) {
    let (a1, b1) = (value(1, 100), value(2, 5_000));
    let mut h = harness();
    synced(&mut h, 1, put(b"a", &a1));
    synced(&mut h, 2, put(b"b", &b1));
    // a takes one block, b two: the next record starts here.
    let tail = SEG_BASE + 3 * BLOCK_U64;
    h.request(1, 3, put(b"c", &value(3, BIG)));
    assert!(h.step(), "the write completes");
    assert_eq!(write_offsets(h.action_log()).last(), Some(&tail));
    let written = h.disk.read(tail, 2 * BLOCK);
    let disk = h.crash(&mut Rng::new(seed), &profile);
    let after = disk.read(tail, 2 * BLOCK);
    assert!(
        after.iter().any(|&x| x != 0),
        "part of the write was applied"
    );
    assert_ne!(after, written, "the write was torn");

    let mut h = booted(disk);
    assert_eq!(get(&mut h, b"a"), Response::Value(a1.clone()));
    assert_eq!(get(&mut h, b"b"), Response::Value(b1.clone()));
    assert_eq!(get(&mut h, b"c"), Response::NotFound);

    // Second run: the log goes on from the torn record.
    let (d2, a2) = (value(4, 300), value(5, 7_000));
    synced(&mut h, 4, put(b"d", &d2));
    synced(&mut h, 5, put(b"a", &a2));
    synced(&mut h, 6, del(b"b"));
    assert_eq!(
        write_offsets(h.action_log()),
        vec![tail, tail + BLOCK_U64, tail + 3 * BLOCK_U64]
    );
    let tail2 = tail + 4 * BLOCK_U64;
    h.request(1, 7, put(b"c", &value(6, BIG)));
    assert!(h.step());
    let written = h.disk.read(tail2, 2 * BLOCK);
    let disk = h.crash(&mut Rng::new(seed + 1), &profile);
    assert_ne!(disk.read(tail2, 2 * BLOCK), written, "torn again");

    let mut h = booted(disk);
    assert_eq!(get(&mut h, b"a"), Response::Value(a2));
    assert_eq!(get(&mut h, b"b"), Response::NotFound);
    assert_eq!(get(&mut h, b"c"), Response::NotFound);
    assert_eq!(get(&mut h, b"d"), Response::Value(d2));
}

// T-1.9 acceptance 2, torn prefix.
#[test]
fn torn_prefix_last_write_then_reopen_twice() {
    torn_last_write(TORN_ALL, 10);
}

// T-1.9 acceptance 2, torn with holes.
#[test]
fn torn_holes_last_write_then_reopen_twice() {
    torn_last_write(HOLES_ALL, 20);
}

// T-1.9 acceptance 3: check_seed of toy passes for seeds 0 to 49.
#[test]
fn toy_check_seed_0_to_49() {
    let sc = toy();
    for seed in 0..50 {
        if let Err(f) = check_seed(&sc, seed) {
            panic!("seed {seed}: {f:#?}");
        }
    }
}

/// The first seed below `BUG_SEEDS` for which `check_seed` fails, and its failure.
fn first_failure(name: &str) -> (u64, Failure) {
    let sc = scenario(name).unwrap_or_else(|| panic!("no scenario {name}"));
    for seed in 0..BUG_SEEDS {
        if let Err(f) = check_seed(&sc, seed) {
            return (seed, f);
        }
    }
    panic!("{name}: no failure in seeds 0..{BUG_SEEDS}");
}

fn bug_is_caught(name: &str, inv: &str) {
    let (seed, f) = first_failure(name);
    assert_eq!(f.violation.inv, inv, "{name} seed {seed}: {f:#?}");
    assert_eq!(f.seed, seed);
    assert_eq!(f.scenario, name);
}

// T-1.9 acceptance 4.
#[test]
fn stale_read_is_inv_3() {
    bug_is_caught("toy-StaleRead", "INV-3");
}

// T-1.9 acceptance 4.
#[test]
fn wrong_key_is_inv_2() {
    bug_is_caught("toy-WrongKey", "INV-2");
}

// T-1.9 acceptance 4.
#[test]
fn ack_before_sync_is_inv_1() {
    bug_is_caught("toy-AckBeforeSync", "INV-1");
}

// T-1.9 acceptance 4.
#[test]
fn ignore_ttl_is_inv_5() {
    bug_is_caught("toy-IgnoreTtl", "INV-5");
}

// T-1.9 acceptance 4.
#[test]
fn non_deterministic_is_inv_13() {
    bug_is_caught("toy-NonDeterministic", "INV-13");
}

// T-1.9 acceptance 5: a failing seed fails again at the same step with the
// same message (and the same trace), except toy-NonDeterministic.
#[test]
fn failing_seeds_replay_exactly() {
    for name in [
        "toy-StaleRead",
        "toy-WrongKey",
        "toy-AckBeforeSync",
        "toy-IgnoreTtl",
    ] {
        let (seed, f) = first_failure(name);
        let sc = scenario(name).expect("exists");
        let again = check_seed(&sc, seed).expect_err("fails again");
        assert_eq!(again, f, "{name} seed {seed}");
        assert_eq!(run_seed(&sc, seed).expect_err("fails once too"), f);
    }
}

/// Only GETs (every reply is NOT_FOUND), crashes after about one step in 20.
fn crashy_get_only() -> Scenario {
    Scenario {
        name: "crashy-get-only",
        get_pct: 100,
        put_pct: 0,
        delete_pct: 0,
        crash: Chance { num: 1, den: 20 },
        ..toy()
    }
}

/// What a fake machine does when it is opened after a crash.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Reopen {
    /// Boots like the first time.
    Normal,
    /// `Fatal` from `open`.
    FatalAtOpen,
    /// `Fatal` from the `tick` that would make it Ready.
    FatalWhileBooting,
    /// Stays Booting with nothing pending.
    Stuck,
    /// Never answers the GETs of the reserved connection 0.
    IgnoreConn0,
}

const BOOT_NS: u64 = 1_000;

#[derive(Default)]
struct Log {
    opens: Cell<u32>,
    /// "open", "check", "get0" (GET on connection 0), "get" (other GET).
    seen: RefCell<Vec<&'static str>>,
    /// Phase at each check_invariants call.
    check_phases: RefCell<Vec<Phase>>,
    /// (machines opened so far, connection) of every workload request.
    conns: RefCell<Vec<(u32, u64)>>,
}

/// Boots with one `WakeAt`, then answers every GET `NOT_FOUND`.
struct Fake {
    reopen: Reopen,
    phase: Phase,
    first: bool,
    log: Rc<Log>,
}

impl Fake {
    fn open(reopen: Reopen, log: Rc<Log>, now: Time, out: &mut Vec<Action>) -> Fake {
        log.opens.set(log.opens.get() + 1);
        log.seen.borrow_mut().push("open");
        let first = log.opens.get() == 1;
        let mut phase = Phase::Booting;
        if !first && reopen == Reopen::FatalAtOpen {
            out.push(Action::Fatal {
                reason: "cannot open".to_string(),
            });
            phase = Phase::Stopped;
        } else if first || reopen != Reopen::Stuck {
            out.push(Action::WakeAt {
                mono_ns: now.mono_ns + BOOT_NS,
            });
        }
        Fake {
            reopen,
            phase,
            first,
            log,
        }
    }
}

impl Machine for Fake {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        if let Event::Request { conn, req_id, op } = ev {
            assert_eq!(self.phase, Phase::Ready, "request while {:?}", self.phase);
            let Op::Get { .. } = op else {
                panic!("not a GET: {op:?}");
            };
            self.log
                .seen
                .borrow_mut()
                .push(if conn == 0 { "get0" } else { "get" });
            if conn != 0 {
                self.log
                    .conns
                    .borrow_mut()
                    .push((self.log.opens.get(), conn));
            }
            if conn == 0 && !self.first && self.reopen == Reopen::IgnoreConn0 {
                return;
            }
            out.push(Action::Reply {
                conn,
                req_id,
                resp: Response::NotFound,
            });
        }
    }

    fn tick(&mut self, _now: Time, out: &mut Vec<Action>) {
        if self.phase == Phase::Booting {
            if !self.first && self.reopen == Reopen::FatalWhileBooting {
                out.push(Action::Fatal {
                    reason: "broken log".to_string(),
                });
                self.phase = Phase::Stopped;
            } else {
                self.phase = Phase::Ready;
            }
        }
    }

    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        self.log.seen.borrow_mut().push("check");
        self.log.check_phases.borrow_mut().push(self.phase);
        Ok(())
    }

    fn phase(&self) -> Phase {
        self.phase
    }
}

fn run_fake(reopen: Reopen, seed: u64) -> (Result<u32, Failure>, Rc<Log>) {
    let log = Rc::new(Log::default());
    let l = log.clone();
    let mut r = Runner::new(&crashy_get_only(), seed, move |now, out| {
        Fake::open(reopen, l.clone(), now, out)
    });
    (r.run(), log)
}

// T-1.9 acceptance 6: Fatal while reopening after a crash is INV-19, whether
// it comes from the opening itself or from a later step before Ready.
#[test]
fn fatal_on_reopen_is_inv_19() {
    for reopen in [Reopen::FatalAtOpen, Reopen::FatalWhileBooting] {
        let (r, log) = run_fake(reopen, 3);
        let f = r.expect_err("fails");
        assert_eq!(f.violation.inv, "INV-19", "{reopen:?}: {f:#?}");
        assert_eq!(f.scenario, "crashy-get-only");
        assert_eq!(log.opens.get(), 2, "{reopen:?}");
        assert!(f.step > 0);
        assert!(f.trace.iter().any(|t| t.contains("Crash")), "{:?}", f.trace);
    }
    // The same fake without the Fatal passes: the failure is the Fatal.
    let (r, log) = run_fake(Reopen::Normal, 3);
    assert!(r.is_ok(), "{r:?}");
    assert!(log.opens.get() > 2);
}

// A machine that never gets Ready after a crash, with nothing pending: INV-19.
#[test]
fn stuck_reopen_is_inv_19() {
    let (r, log) = run_fake(Reopen::Stuck, 3);
    let f = r.expect_err("fails");
    assert_eq!(f.violation.inv, "INV-19", "{f:#?}");
    assert_eq!(log.opens.get(), 2);
}

// The GETs of every key after a reopen must all be answered: INV-22.
#[test]
fn unanswered_observation_is_inv_22() {
    let (r, _) = run_fake(Reopen::IgnoreConn0, 3);
    let f = r.expect_err("fails");
    assert_eq!(f.violation.inv, "INV-22", "{f:#?}");
}

// T-1.9 acceptance 6: after every reopen, check_invariants is called once as
// soon as the machine is Ready, before the first GET; then every key of both
// classes is read on connection 0 before the workload goes on.
#[test]
fn check_invariants_once_at_ready_after_each_reopen() {
    let sc = crashy_get_only();
    let w = Workload::new(&sc, Rng::new(0));
    let all_keys = w.keys(Class::Durable).len() + w.keys(Class::Cache).len();
    for seed in 0..3 {
        let (r, log) = run_fake(Reopen::Normal, seed);
        assert!(r.is_ok(), "seed {seed}: {r:?}");
        let seen = log.seen.borrow();
        let opens: Vec<usize> = (0..seen.len()).filter(|&i| seen[i] == "open").collect();
        assert_eq!(opens.len() as u32, log.opens.get());
        let mut observed = 0;
        for (n, &at) in opens.iter().enumerate().skip(1) {
            let end = opens.get(n + 1).copied().unwrap_or(seen.len());
            let run = &seen[at + 1..end];
            let Some(first_get) = run.iter().position(|s| s.starts_with("get")) else {
                continue; // crashed again before Ready
            };
            let checks = run[..first_get].iter().filter(|&&s| s == "check").count();
            assert_eq!(checks, 1, "seed {seed}, open {n}: {run:?}");
            assert_eq!(run[first_get - 1], "check", "seed {seed}, open {n}");
            // Every key, on connection 0, before any workload GET.
            let gets0 = run[first_get..]
                .iter()
                .take_while(|&&s| s == "get0")
                .count();
            if run[first_get..].contains(&"get") {
                assert_eq!(gets0, all_keys, "seed {seed}, open {n}");
                observed += 1;
            }
            assert!(run.iter().filter(|&&s| s == "get0").count() <= all_keys);
        }
        assert!(observed >= 3, "seed {seed}: only {observed} full reopens");
        // check_invariants never runs while Booting.
        assert!(log.check_phases.borrow().iter().all(|&p| p == Phase::Ready));
        // After a crash the workload uses new connections only.
        let conns = log.conns.borrow();
        for &(machine, conn) in conns.iter() {
            assert!(conns.iter().all(|&(m, c)| c != conn || m == machine));
        }
    }
}

/// Writes one block at `SEG_BASE` (never synced) when first opened; when
/// reopened, reads that block back while Booting and keeps what it saw.
struct Probe {
    phase: Phase,
    seen: Rc<RefCell<Vec<Vec<u8>>>>,
}

const PROBE_FILL: u8 = 0x5A;

impl Machine for Probe {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        match ev {
            Event::ReadDone { result, .. } => {
                let bytes = result.expect("no read error").as_slice().to_vec();
                self.seen.borrow_mut().push(bytes);
                self.phase = Phase::Ready;
            }
            Event::Request { conn, req_id, .. } => out.push(Action::Reply {
                conn,
                req_id,
                resp: Response::NotFound,
            }),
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

fn probe(profile: CrashProfile) -> Vec<Vec<u8>> {
    let sc = Scenario {
        name: "probe",
        steps: 6,
        crash: Chance::ALWAYS,
        crash_profile: profile,
        ..crashy_get_only()
    };
    let seen = Rc::new(RefCell::new(Vec::new()));
    let s = seen.clone();
    let opened = Rc::new(Cell::new(0u32));
    let mut r = Runner::new(&sc, 1, move |_now, out| {
        opened.set(opened.get() + 1);
        if opened.get() == 1 {
            let mut buf = emberkv_buf::AlignedBuf::zeroed(BLOCK as usize).expect("block");
            buf.as_mut_slice().fill(PROBE_FILL);
            out.push(Action::Write {
                io: emberkv_core::api::IoId(1),
                offset: SEG_BASE,
                buf: emberkv_core::api::IoBuf::Owned(buf),
            });
            return Probe {
                phase: Phase::Ready,
                seen: s.clone(),
            };
        }
        out.push(Action::Read {
            io: emberkv_core::api::IoId(1),
            offset: SEG_BASE,
            len: BLOCK,
        });
        Probe {
            phase: Phase::Booting,
            seen: s.clone(),
        }
    });
    // A crash after every step, also while reopening and observing.
    assert_eq!(r.run().map(|_| ()), Ok(()));
    let seen = seen.borrow().clone();
    assert!(seen.len() >= 2, "{} reopens", seen.len());
    seen
}

// The crash applies the scenario's CrashProfile to the pending writes; a
// crash after every step still reopens and observes each time.
#[test]
fn crash_uses_the_scenarios_profile() {
    let apply_all = CrashProfile {
        lose_pct: 0,
        torn_pct: 0,
        holes_pct: 0,
    };
    let kept = probe(apply_all);
    assert!(kept.iter().all(|b| b.iter().all(|&x| x == PROBE_FILL)));
    let lost = probe(LOSE_ALL);
    assert!(lost.iter().all(|b| b.iter().all(|&x| x == 0)));
}
