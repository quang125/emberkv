//! Integration tests of the toy store under the runner and the harness
//! (`docs/stages/stage-1.md` T-1.8 and T-1.9).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use emberkv_core::api::{Action, DiskView, Event, Machine, Op, Phase, Response};
use emberkv_core::consts::{BLOCK, SEG_BASE};
use emberkv_core::types::{Class, Time};
use emberkv_hash::crc32c;
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::{CrashProfile, SimDisk};
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;
use emberkv_sim::runner::{check_seed, run_seed, Failure, Runner, OPEN_STEPS};
use emberkv_sim::scenario::{scenario, Chance, Scenario};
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
/// reads the log, then wipes the blocks past its tail: a `Write`, its
/// `Sync`, then a `Trim` of the same range.
fn booted(disk: SimDisk) -> Harness<ToyStore> {
    let mut h = opening(disk);
    assert_eq!(h.machine.phase(), Phase::Booting);
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Ready);
    assert!(h.take_replies().is_empty());
    let log = h.action_log();
    let n = log.len();
    assert!(n >= 4, "{log:?}");
    assert!(
        log[..n - 3].iter().all(|a| a.starts_with("Read")),
        "{log:?}"
    );
    assert!(log[n - 3].starts_with("Write"), "{log:?}");
    assert!(log[n - 2].starts_with("Sync"), "{log:?}");
    assert!(log[n - 1].starts_with("Trim"), "{log:?}");
    h
}

/// The actions after the opening (after its `Trim`).
fn after_boot(log: &[String]) -> &[String] {
    let start = log
        .iter()
        .rposition(|a| a.starts_with("Trim"))
        .map_or(0, |i| i + 1);
    &log[start..]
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
    // `toy` was the default scenario of T-1.8; T-2.6 made it `cache-ram`.
    assert_eq!(sc.name, "toy");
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
    assert!(write_offsets(after_boot(h.action_log())).is_empty());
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
    assert_eq!(
        write_offsets(after_boot(h.action_log())),
        vec![SEG_BASE + BLOCK_U64]
    );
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
        write_offsets(after_boot(h.action_log())),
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

/// The bytes of a toy log record DELETE of `key` (format in `src/toy.rs`),
/// unpadded.
fn delete_record(key: &[u8]) -> Vec<u8> {
    let mut r = Vec::new();
    r.extend_from_slice(b"TOY1");
    r.extend_from_slice(&[0; 4]); // CRC, below
    r.push(2); // DELETE
    r.push(0);
    r.extend_from_slice(&(key.len() as u16).to_le_bytes());
    r.extend_from_slice(&0u32.to_le_bytes()); // value length
    r.extend_from_slice(&0u32.to_le_bytes()); // no deadline
    r.extend_from_slice(key);
    let crc = crc32c(&r[8..]);
    r[4..8].copy_from_slice(&crc.to_le_bytes());
    r
}

/// Review 1, finding 1. `keep` is durable; then a two-block PUT whose value
/// carries, right at the start of its second block, the bytes of a valid
/// record DELETE `keep`. That write is torn so that its first block is
/// broken and its second block is on disk; the store reopens with its tail
/// at the torn record. Returns that disk and the tail.
fn torn_over_a_hidden_delete() -> (SimDisk, u64) {
    let keep = value(1, 100);
    let hidden = delete_record(b"keep");
    // The value starts after the 20-byte header and the 1-byte key.
    let at = BLOCK as usize - 21;
    let mut v = value(2, BIG);
    v[at..at + hidden.len()].copy_from_slice(&hidden);
    let tail = SEG_BASE + BLOCK_U64;
    for seed in 0..64 {
        let mut h = harness();
        synced(&mut h, 1, put(b"keep", &keep));
        h.request(1, 2, put(b"c", &v));
        assert!(h.step(), "the write completes");
        assert_eq!(
            write_offsets(after_boot(h.action_log())),
            vec![SEG_BASE, tail]
        );
        let disk = h.crash(&mut Rng::new(seed), &TORN_ALL);
        let second = disk.read(tail + BLOCK_U64, BLOCK);
        if second[..hidden.len()] == hidden[..] {
            return (disk, tail);
        }
    }
    panic!("no torn prefix reached the second block");
}

// Review 1, finding 1: what is left of a torn record past the tail is wiped
// before Ready, so a later, shorter record at the tail does not uncover it
// at the next reopen.
#[test]
fn torn_leftovers_are_not_replayed_after_a_shorter_record() {
    let (disk, tail) = torn_over_a_hidden_delete();
    let keep = value(1, 100);
    let mut h = booted(disk);
    assert_eq!(get(&mut h, b"keep"), Response::Value(keep.clone()));
    assert_eq!(get(&mut h, b"c"), Response::NotFound);
    // One block at the tail, durable; then a crash that loses nothing.
    let d = value(3, 100);
    synced(&mut h, 3, put(b"d", &d));
    assert_eq!(write_offsets(after_boot(h.action_log())), vec![tail]);
    let disk = h.crash(&mut Rng::new(1), &LOSE_ALL);
    let mut h = booted(disk);
    // Without the wipe, the replay goes on past `d` into the hidden DELETE.
    assert_eq!(get(&mut h, b"keep"), Response::Value(keep));
    assert_eq!(get(&mut h, b"d"), Response::Value(d));
    // The wipe covered the torn record's second block.
    assert_eq!(
        h.disk.read(tail + BLOCK_U64, BLOCK),
        vec![0; BLOCK as usize]
    );
}

// A crash during the wipe (its write torn with holes, or lost before its
// sync) leaves the same tail; the next opening wipes again.
#[test]
fn crash_during_the_wipe_wipes_again() {
    for profile in [HOLES_ALL, LOSE_ALL] {
        let (disk, tail) = torn_over_a_hidden_delete();
        let mut h = opening(disk);
        // Serve the reads until the wipe's write is submitted, complete it,
        // and crash before its sync completes.
        while !h.action_log().iter().any(|a| a.starts_with("Write")) {
            assert!(h.step(), "the opening reads");
        }
        assert!(h.step(), "the wipe's write completes");
        assert_eq!(h.machine.phase(), Phase::Booting);
        let disk = h.crash(&mut Rng::new(7), &profile);
        let mut h = booted(disk);
        assert_eq!(write_offsets(h.action_log()), vec![tail], "{profile:?}");
        assert_eq!(get(&mut h, b"keep"), Response::Value(value(1, 100)));
        synced(&mut h, 3, put(b"d", &value(3, 100)));
        let disk = h.crash(&mut Rng::new(1), &LOSE_ALL);
        let mut h = booted(disk);
        assert_eq!(get(&mut h, b"keep"), Response::Value(value(1, 100)));
        assert_eq!(get(&mut h, b"d"), Response::Value(value(3, 100)));
    }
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

/// Only GETs (every reply is NOT_FOUND), four keys per class, crashes
/// after about one step in 40: most observations (one GET per step) end,
/// some are cut by a crash.
fn crashy_get_only() -> Scenario {
    Scenario {
        name: "crashy-get-only",
        get_pct: 100,
        put_pct: 0,
        delete_pct: 0,
        keys_per_class: 4,
        collide_tags: false,
        crash: Chance { num: 1, den: 40 },
        ..toy()
    }
}

/// Orders (class, key) pairs by class code, then key.
fn by_class_key(a: &(Class, Vec<u8>), b: &(Class, Vec<u8>)) -> std::cmp::Ordering {
    (a.0.code(), &a.1).cmp(&(b.0.code(), &b.1))
}

/// Every (class, key) the workload of `sc` uses, sorted.
fn all_keys(sc: &Scenario) -> Vec<(Class, Vec<u8>)> {
    let w = Workload::new(sc, Rng::new(0));
    let mut keys: Vec<(Class, Vec<u8>)> = [Class::Durable, Class::Cache]
        .into_iter()
        .flat_map(|c| w.keys(c).into_iter().map(move |k| (c, k)))
        .collect();
    keys.sort_by(by_class_key);
    keys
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
    /// On GET `req_id` 0 of connection 0, answers it and GET 1 (not sent
    /// yet); then never answers GET 1 when it comes.
    AnswerAhead,
    /// Needs this many `WakeAt` to get Ready.
    Slow(u32),
    /// Asks for a `WakeAt` forever and never gets Ready.
    BootForever,
}

const BOOT_NS: u64 = 1_000;

#[derive(Default)]
struct Log {
    opens: Cell<u32>,
    /// "open", "check" (check_invariants), "quick" (check_quick), "get0"
    /// (GET on connection 0), "get" (other GET).
    seen: RefCell<Vec<&'static str>>,
    /// (machines opened so far, class, key) of every GET on connection 0.
    gets0: RefCell<Vec<(u32, Class, Vec<u8>)>>,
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
    /// `WakeAt` still needed to get Ready.
    wakes: u32,
    log: Rc<Log>,
}

impl Fake {
    fn open(reopen: Reopen, log: Rc<Log>, now: Time, out: &mut Vec<Action>) -> Fake {
        log.opens.set(log.opens.get() + 1);
        log.seen.borrow_mut().push("open");
        let first = log.opens.get() == 1;
        let mut phase = Phase::Booting;
        let wakes = match reopen {
            Reopen::Slow(n) if !first => n,
            _ => 1,
        };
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
            wakes,
            log,
        }
    }
}

impl Machine for Fake {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        if let Event::Request { conn, req_id, op } = ev {
            assert_eq!(self.phase, Phase::Ready, "request while {:?}", self.phase);
            let Op::Get { class, key } = op else {
                panic!("not a GET: {op:?}");
            };
            if conn == 0 {
                let opens = self.log.opens.get();
                self.log.gets0.borrow_mut().push((opens, class, key));
            }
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
            if conn == 0 && !self.first && self.reopen == Reopen::AnswerAhead {
                match req_id {
                    0 => out.push(Action::Reply {
                        conn,
                        req_id: 1,
                        resp: Response::NotFound,
                    }),
                    1 => return,
                    _ => {}
                }
            }
            out.push(Action::Reply {
                conn,
                req_id,
                resp: Response::NotFound,
            });
        }
    }

    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        if self.phase == Phase::Booting {
            if !self.first && self.reopen == Reopen::BootForever {
                out.push(Action::WakeAt {
                    mono_ns: now.mono_ns + BOOT_NS,
                });
                return;
            }
            if self.wakes > 1 {
                self.wakes -= 1;
                out.push(Action::WakeAt {
                    mono_ns: now.mono_ns + BOOT_NS,
                });
                return;
            }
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

    fn check_quick(&self, _disk: &dyn DiskView) -> Result<(), String> {
        self.log.seen.borrow_mut().push("quick");
        self.log.check_phases.borrow_mut().push(self.phase);
        Ok(())
    }

    fn phase(&self) -> Phase {
        self.phase
    }
}

fn run_fake(reopen: Reopen, seed: u64) -> (Result<u32, Failure>, Rc<Log>) {
    run_fake_in(&crashy_get_only(), reopen, seed)
}

fn run_fake_in(sc: &Scenario, reopen: Reopen, seed: u64) -> (Result<u32, Failure>, Rc<Log>) {
    let log = Rc::new(Log::default());
    let l = log.clone();
    let mut r = Runner::new(sc, seed, move |now, out| {
        Fake::open(reopen, l.clone(), now, out)
    });
    (r.run(), log)
}

/// The entries of `seen` between one "open" and the next, for every opening
/// after the first, without the periodic "quick" checks.
fn reopens(seen: &[&'static str]) -> Vec<Vec<&'static str>> {
    let opens: Vec<usize> = (0..seen.len()).filter(|&i| seen[i] == "open").collect();
    let mut runs = Vec::new();
    for (n, &at) in opens.iter().enumerate().skip(1) {
        let end = opens.get(n + 1).copied().unwrap_or(seen.len());
        runs.push(
            seen[at + 1..end]
                .iter()
                .copied()
                .filter(|&s| s != "quick")
                .collect(),
        );
    }
    runs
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

// Review 1, finding 2: only GETs already sent wait for a reply; a reply to
// an observation GET not sent yet is INV-22.
#[test]
fn reply_to_an_unsent_observation_get_is_inv_22() {
    let (r, log) = run_fake(Reopen::AnswerAhead, 3);
    let f = r.expect_err("fails");
    assert_eq!(f.violation.inv, "INV-22", "{f:#?}");
    assert!(f.violation.detail.contains("req_id 1"), "{f:#?}");
    // It failed at the first observation, after GET 0 only.
    assert_eq!(log.opens.get(), 2);
    assert_eq!(log.gets0.borrow().len(), 1);
}

// Review 1, finding 3: a crash may come right after the check at Ready
// (before the first GET), and between two GETs that are answered at once.
// Review 2, finding 2: also while reopening, before Ready.
#[test]
fn crash_points_after_the_ready_check_and_between_gets() {
    let sc = crashy_get_only();
    let n = all_keys(&sc).len();
    let (mut during_reopen, mut after_check, mut between_gets) = (0, 0, 0);
    for seed in 0..3 {
        let (r, log) = run_fake(Reopen::Normal, seed);
        assert!(r.is_ok(), "seed {seed}: {r:?}");
        let runs = reopens(&log.seen.borrow());
        let last = runs.len() - 1;
        for (i, run) in runs.iter().enumerate() {
            let checks = run.iter().filter(|&&s| s == "check").count();
            let gets0 = run.iter().filter(|&&s| s == "get0").count();
            // Nothing logged after the opening: crashed while Booting (the
            // check before a crash is skipped then).
            if i < last && run.is_empty() {
                during_reopen += 1;
            }
            // check_invariants runs only once Ready: at Ready, then before
            // the crash.
            if i < last && checks > 0 && gets0 == 0 {
                assert_eq!(run, &vec!["check", "check"], "seed {seed}");
                after_check += 1;
            }
            if i < last && gets0 > 0 && gets0 < n {
                assert_eq!(run.last(), Some(&"check"), "seed {seed}: {run:?}");
                between_gets += 1;
            }
        }
    }
    assert!(during_reopen > 0, "no crash while reopening");
    assert!(after_check > 0, "no crash right after the check at Ready");
    assert!(between_gets > 0, "no crash between two GETs");
}

// Review 1, finding 4: the reply budget at the end of a run does not cut a
// reopen short. Two steps, a crash after every step; each reopen needs three
// WakeAt. The last reopen and its GETs finish after the run's steps.
#[test]
fn reopen_at_the_end_of_the_run_is_not_cut_short() {
    let sc = Scenario {
        steps: 2,
        crash: Chance::ALWAYS,
        ..crashy_get_only()
    };
    let (r, log) = run_fake_in(&sc, Reopen::Slow(3), 0);
    assert!(r.is_ok(), "{r:?}");
    let opens = log.opens.get();
    assert!(opens >= 2);
    let last: Vec<(Class, Vec<u8>)> = log
        .gets0
        .borrow()
        .iter()
        .filter(|(m, _, _)| *m == opens)
        .map(|(_, c, k)| (*c, k.clone()))
        .collect();
    assert_eq!(last.len(), all_keys(&sc).len());
}

// An opening has its own bound: a machine that never gets Ready, though it
// always has a WakeAt pending, is INV-19 after OPEN_STEPS steps of opening.
#[test]
fn endless_reopen_is_inv_19() {
    let (r, log) = run_fake(Reopen::BootForever, 3);
    let f = r.expect_err("fails");
    assert_eq!(f.violation.inv, "INV-19", "{f:#?}");
    let want = format!("not Ready after {OPEN_STEPS} steps of opening");
    assert!(f.violation.detail.contains(&want), "{f:#?}");
    // Crashes cut the reopens short while the workload runs; the last one
    // runs into the bound after the run's steps.
    assert!(log.opens.get() >= 2);
    assert!(f.step >= OPEN_STEPS, "{}", f.step);
}

// T-1.9 acceptance 6: after every reopen, check_invariants is called once as
// soon as the machine is Ready, before the first GET; then every key of both
// classes is read on connection 0 before the workload goes on.
// Review 1, finding 5: the GETs on connection 0 read exactly every (class,
// key), each once.
#[test]
fn check_invariants_once_at_ready_after_each_reopen() {
    let sc = crashy_get_only();
    let keys = all_keys(&sc);
    for seed in 0..3 {
        let (r, log) = run_fake(Reopen::Normal, seed);
        assert!(r.is_ok(), "seed {seed}: {r:?}");
        let runs = reopens(&log.seen.borrow());
        assert_eq!(runs.len() as u32 + 1, log.opens.get());
        let mut observed = 0;
        for (i, run) in runs.iter().enumerate() {
            // Opening i + 2 (the first opening has no observation).
            let machine = i as u32 + 2;
            let Some(first_get) = run.iter().position(|s| s.starts_with("get")) else {
                continue; // crashed again before the first GET
            };
            let checks = run[..first_get].iter().filter(|&&s| s == "check").count();
            assert_eq!(checks, 1, "seed {seed}, open {machine}: {run:?}");
            assert_eq!(run[first_get - 1], "check", "seed {seed}, open {machine}");
            // Every key, on connection 0, before any workload GET.
            let gets0 = run[first_get..]
                .iter()
                .take_while(|&&s| s == "get0")
                .count();
            if run[first_get..].contains(&"get") {
                assert_eq!(gets0, keys.len(), "seed {seed}, open {machine}");
                let mut read: Vec<(Class, Vec<u8>)> = log
                    .gets0
                    .borrow()
                    .iter()
                    .filter(|(m, _, _)| *m == machine)
                    .map(|(_, c, k)| (*c, k.clone()))
                    .collect();
                read.sort_by(by_class_key);
                assert_eq!(read, keys, "seed {seed}, open {machine}");
                observed += 1;
            }
            assert!(run.iter().filter(|&&s| s == "get0").count() <= keys.len());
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
        steps: 60,
        crash: Chance { num: 1, den: 3 },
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
    // A crash after one step in three, also while reopening and observing.
    assert_eq!(r.run().map(|_| ()), Ok(()));
    let seen = seen.borrow().clone();
    assert!(seen.len() >= 2, "{} reopens", seen.len());
    seen
}

// The crash applies the scenario's CrashProfile to the pending writes, and
// frequent crashes still reopen and observe.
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
