//! Integration tests of the toy store under the runner and the harness
//! (`docs/stages/stage-1.md` T-1.8).

use emberkv_core::api::{DiskView, Op, Response};
use emberkv_core::consts::{BLOCK, SEG_BASE};
use emberkv_core::types::Class;
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::{CrashProfile, SimDisk};
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;
use emberkv_sim::runner::{check_seed, run_seed};
use emberkv_sim::scenario::{scenario, Chance, Scenario, DEFAULT_SCENARIO};
use emberkv_sim::toy::{ToyBug, ToyConfig, ToyStore};

const DISK: u64 = SEG_BASE + 64 * BLOCK as u64;
const LOSE_ALL: CrashProfile = CrashProfile {
    lose_pct: 100,
    torn_pct: 0,
    holes_pct: 0,
};

fn toy() -> Scenario {
    scenario("toy").expect("toy exists")
}

fn harness() -> Harness<ToyStore> {
    let cfg = ToyConfig {
        bug: ToyBug::None,
        seed: 0,
        disk_bytes: DISK,
    };
    let clock = Clock {
        mono_ns: 0,
        wall_s: 1_000,
    };
    Harness::new(SimDisk::new(DISK), clock, |now, out| {
        ToyStore::open(cfg, now, out)
    })
}

fn put(key: &[u8], value: &[u8]) -> Op {
    Op::Put {
        class: Class::Durable,
        key: key.to_vec(),
        value: value.to_vec(),
        ttl_s: 0,
    }
}

// Acceptance 3: run_seed of toy passes for seeds 0 to 19.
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

// Acceptance 4: same seed, same digest; seeds 0 and 1 differ; check_seed passes.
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

// The toy store also passes with TTLs and wall clock jumps (T-1.9 turns them on for toy).
#[test]
fn toy_passes_with_ttl_and_clock_jumps() {
    let sc = Scenario {
        ttl_pct: 20,
        clock_jump: Chance { num: 1, den: 20 },
        clock_jump_max_s: 30,
        ..toy()
    };
    for seed in 0..10 {
        if let Err(f) = check_seed(&sc, seed) {
            panic!("seed {seed}: {f:#?}");
        }
    }
}

// A toy store whose log fills up answers ERR_FULL, which the model accepts.
#[test]
fn toy_passes_when_the_log_is_full() {
    let sc = Scenario {
        disk_bytes: SEG_BASE + 16 * u64::from(BLOCK),
        ..toy()
    };
    for seed in 0..5 {
        if let Err(f) = run_seed(&sc, seed) {
            panic!("seed {seed}: {f:#?}");
        }
    }
}

// Acceptance 6: a durable PUT has no reply until its sync; then exactly one
// OK, after one Write and then one Sync.
#[test]
fn durable_put_through_the_harness() {
    let mut h = harness();
    h.request(1, 1, put(b"k", b"value-01"));
    assert!(h.take_replies().is_empty());
    h.run_until_idle();
    assert_eq!(h.take_replies(), vec![(1, 1, Response::Ok)]);
    let log = h.action_log();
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

    // The value is there afterwards.
    h.request(
        1,
        2,
        Op::Get {
            class: Class::Durable,
            key: b"k".to_vec(),
        },
    );
    assert_eq!(
        h.take_replies(),
        vec![(1, 2, Response::Value(b"value-01".to_vec()))]
    );
}

fn nonzero(disk: &SimDisk) -> bool {
    disk.read(SEG_BASE, BLOCK).iter().any(|&b| b != 0)
}

// Acceptance 7: crash with lose_pct = 100 after a durable PUT whose sync has
// not completed: the area of that write reads as zeros.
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
