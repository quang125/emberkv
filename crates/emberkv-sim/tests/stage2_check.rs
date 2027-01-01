//! T-2.6: the structural checks and the `cache-ram` scenario, with the real
//! shard under the harness and the runner (`docs/stages/stage-2.md`).

use std::cell::RefCell;
use std::rc::Rc;

use emberkv_core::api::{Action, DiskView, Event, Machine, Op, Phase, Response, ShardConfig};
use emberkv_core::consts::{
    BLOCK, CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, SEG_BASE, SEG_SIZE, VAL_MAX,
};
use emberkv_core::shard::Shard;
use emberkv_core::stats::Stats;
use emberkv_core::types::{Class, Time};
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::SimDisk;
use emberkv_sim::harness::Harness;
use emberkv_sim::runner::{check_seed, run_seed, Runner};
use emberkv_sim::scenario::{scenario, Scenario, DEFAULT_SCENARIO};

/// Connection of every request of these tests.
const CONN: u64 = 3;
/// Records of `VAL_MAX`-byte values in one segment, about.
const BIG_PER_SEG: u32 = 127;
/// Hash seed of the test shards.
const SEED: u64 = 0x5EED;

fn cfg(ram_segs: u32) -> ShardConfig {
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

/// A shard under the harness, with a request counter.
struct Drive {
    h: Harness<Shard>,
    next_req: u32,
}

impl Drive {
    fn new(ram_segs: u32) -> Drive {
        let clock = Clock {
            mono_ns: 0,
            wall_s: 1000,
        };
        let disk = SimDisk::new(SEG_BASE + u64::from(BLOCK));
        let config = cfg(ram_segs);
        let h = Harness::new(disk, clock, move |now: Time, out: &mut Vec<Action>| {
            Shard::open(config, now, out)
        });
        assert_eq!(h.machine.phase(), Phase::Ready);
        Drive { h, next_req: 1 }
    }

    /// One request, one reply.
    fn req(&mut self, op: Op) -> Response {
        let id = self.next_req;
        self.next_req += 1;
        self.h.request(CONN, id, op);
        let mut replies = self.h.take_replies();
        assert_eq!(replies.len(), 1, "{replies:?}");
        let (conn, req_id, resp) = replies.remove(0);
        assert_eq!((conn, req_id), (CONN, id));
        resp
    }

    fn put(&mut self, key: &[u8], value: &[u8], ttl_s: u32) -> Response {
        self.req(Op::Put {
            class: Class::Cache,
            key: key.to_vec(),
            value: value.to_vec(),
            ttl_s,
        })
    }

    fn get(&mut self, key: &[u8]) -> Response {
        self.req(Op::Get {
            class: Class::Cache,
            key: key.to_vec(),
        })
    }

    fn stats(&self) -> Stats {
        self.h.machine.stats().clone()
    }

    /// Finishes the eviction pass a `WakeAt` asked for, as the simulator does.
    fn idle(&mut self) {
        self.h.run_until_idle();
    }

    /// Moves the wall clock to `wall_s`.
    fn clock_to(&mut self, wall_s: u32) {
        self.h.clock.wall_s = wall_s;
    }

    /// Both structural checks, the quick one first, on the shard now.
    fn check(&self, when: &str) {
        let disk: &dyn DiskView = &self.h.disk;
        assert_eq!(self.h.machine.check_quick(disk), Ok(()), "quick, {when}");
        assert_eq!(
            self.h.machine.check_invariants(disk),
            Ok(()),
            "full, {when}"
        );
    }
}

fn key(i: u32) -> Vec<u8> {
    format!("key-{i}").into_bytes()
}

/// A value of `len` bytes that tells which key it belongs to.
fn value_of(i: u32, len: usize) -> Vec<u8> {
    let tag = i.to_le_bytes();
    (0..len).map(|j| tag[j % tag.len()] ^ (j as u8)).collect()
}

// T-2.6 acceptance 5, scenario 1 of T-2.5: ten times the RAM, no reads: no
// PUT is refused, the RAM in use stays within `ram_segs`, and the structure
// is sound all along and at the end.
#[test]
fn ten_times_the_ram_leaves_the_structure_sound() {
    for ram_segs in [8, 16] {
        let mut d = Drive::new(ram_segs);
        let sizes = [VAL_MAX, 1000, 3000];
        let puts = 10 * BIG_PER_SEG * ram_segs;
        for i in 0..puts {
            let len = sizes[(i % 3) as usize];
            assert_eq!(
                d.put(&key(i), &value_of(i, len), 0),
                Response::Ok,
                "PUT {i}"
            );
            assert!(
                d.stats().ram_segs_used <= u64::from(ram_segs),
                "INV-15 at PUT {i}"
            );
            if i % 500 == 0 {
                d.check(&format!("after PUT {i}"));
            }
        }
        d.idle();
        d.check("at the end");
        assert!(d.stats().ram_drop_cold > 0);
        assert_eq!(d.stats().put_cache, u64::from(puts));
        let last = puts - 1;
        assert_eq!(
            d.get(&key(last)),
            Response::Value(value_of(last, sizes[(last % 3) as usize]))
        );
        assert_eq!(d.get(&key(0)), Response::NotFound);
    }
}

// Scenario 2: a key read regularly while the RAM is overwritten stays.
#[test]
fn a_key_read_regularly_is_still_there_and_the_structure_is_sound() {
    let ram_segs = 16;
    let mut d = Drive::new(ram_segs);
    let hot = b"hot-key".to_vec();
    let hot_value = value_of(u32::MAX, VAL_MAX);
    assert_eq!(d.put(&hot, &hot_value, 0), Response::Ok);
    for i in 0..10 * BIG_PER_SEG * ram_segs {
        assert_eq!(
            d.put(&key(i), &value_of(i, VAL_MAX), 0),
            Response::Ok,
            "PUT {i}"
        );
        if i % 16 == 0 {
            assert_eq!(
                d.get(&hot),
                Response::Value(hot_value.clone()),
                "GET after PUT {i}"
            );
        }
        if i % 700 == 0 {
            d.check(&format!("after PUT {i}"));
        }
    }
    assert_eq!(d.get(&hot), Response::Value(hot_value));
    assert!(d.stats().ram_to_hot > 0);
    d.check("at the end");
}

// Scenario 3: a key never read is gone.
#[test]
fn a_key_never_read_is_gone_and_the_structure_is_sound() {
    let ram_segs = 16;
    let mut d = Drive::new(ram_segs);
    assert_eq!(d.put(b"cold", b"value", 0), Response::Ok);
    for i in 0..10 * BIG_PER_SEG * ram_segs {
        assert_eq!(d.put(&key(i), &value_of(i, VAL_MAX), 0), Response::Ok);
        if i % 900 == 0 {
            d.check(&format!("after PUT {i}"));
        }
    }
    d.idle();
    assert_eq!(d.get(b"cold"), Response::NotFound);
    assert!(d.stats().ram_drop_cold > 0);
    assert_eq!(d.stats().ram_to_hot, 0, "nothing was read");
    d.check("at the end");
}

// Scenario 4: a key put again right after it was dropped. (Its `freq` is not
// visible from here; the core's own tests read it.)
#[test]
fn a_key_put_again_after_eviction_is_sound() {
    let mut d = Drive::new(8);
    assert_eq!(d.put(b"back", b"v1", 0), Response::Ok);
    let mut i = 0;
    while d.stats().ram_drop_cold == 0 {
        assert_eq!(d.put(&key(i), &value_of(i, VAL_MAX), 0), Response::Ok);
        i += 1;
        assert!(i < 10 * BIG_PER_SEG * 8, "nothing dropped after {i} PUTs");
    }
    d.idle();
    assert_eq!(
        d.get(b"back"),
        Response::NotFound,
        "the oldest record went first"
    );
    d.check("after the drop");
    assert_eq!(d.put(b"back", b"v2", 0), Response::Ok);
    assert_eq!(d.get(b"back"), Response::Value(b"v2".to_vec()));
    assert_eq!(d.put(b"fresh", b"v", 0), Response::Ok);
    d.check("after the second PUT");
}

// Scenario 5: an expired record in an evicted segment is dropped, not copied,
// although it was read enough to move to the hot area.
#[test]
fn an_expired_record_of_an_evicted_segment_is_dropped_and_the_structure_is_sound() {
    let mut d = Drive::new(8);
    assert_eq!(d.put(b"ttl", b"value", 10), Response::Ok);
    for _ in 0..2 {
        assert_eq!(d.get(b"ttl"), Response::Value(b"value".to_vec()));
    }
    d.clock_to(1010);
    let mut i = 0;
    while d.stats().ram_drop_expired == 0 {
        assert_eq!(d.put(&key(i), &value_of(i, VAL_MAX), 0), Response::Ok);
        i += 1;
        assert!(i < 10 * BIG_PER_SEG * 8, "not dropped after {i} PUTs");
    }
    d.idle();
    assert_eq!(d.stats().ram_drop_expired, 1);
    assert_eq!(d.stats().ram_to_hot, 0, "not copied");
    assert_eq!(d.get(b"ttl"), Response::NotFound);
    d.check("after the drop");
}

// Scenario 6: records read twice move to the hot area when their segment is
// evicted, so with every record read twice the hot area fills up; its segments
// are evicted in their turn, and the records not read again go within a few
// passes.
#[test]
fn hot_records_not_read_again_leave_the_hot_area_and_the_structure_is_sound() {
    let ram_segs = 16;
    let mut d = Drive::new(ram_segs);
    let len = 2000;
    // About 20 times the RAM.
    let puts = 20 * ram_segs * (SEG_SIZE / 2048);
    for i in 0..puts {
        assert_eq!(
            d.put(&key(i), &value_of(i, len), 0),
            Response::Ok,
            "PUT {i}"
        );
        for _ in 0..2 {
            assert_eq!(d.get(&key(i)), Response::Value(value_of(i, len)));
        }
        if i % 1000 == 0 {
            d.check(&format!("after PUT {i}"));
        }
    }
    d.idle();
    let s = d.stats();
    assert!(s.ram_to_hot > 0, "{s:?}");
    assert!(s.ram_drop_cold > 0, "{s:?}");
    assert!(s.ram_segs_used <= u64::from(ram_segs));
    assert_eq!(d.get(&key(0)), Response::NotFound);
    assert_eq!(
        d.get(&key(puts - 1)),
        Response::Value(value_of(puts - 1, len))
    );
    d.check("at the end");
}

// The shard answers a Shutdown, the requests after it get no reply, and the
// structure check still works on a stopped shard.
#[test]
fn a_stopped_shard_can_still_be_checked() {
    let mut d = Drive::new(8);
    assert_eq!(d.put(b"k", b"v", 0), Response::Ok);
    d.check("before shutdown");
    let mut out = Vec::new();
    d.h.machine.handle(
        Time {
            mono_ns: 0,
            wall_s: 1000,
        },
        Event::Shutdown,
        &mut out,
    );
    assert_eq!(d.h.machine.phase(), Phase::Stopped);
    d.check("after shutdown");
}

// ---------------------------------------------------------------------------
// The scenario
// ---------------------------------------------------------------------------

/// A shard that hands its counters to the test after every call.
struct Spy {
    shard: Shard,
    stats: Rc<RefCell<Stats>>,
}

impl Machine for Spy {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        self.shard.handle(now, ev, out);
        *self.stats.borrow_mut() = self.shard.stats().clone();
    }

    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        self.shard.tick(now, out);
        *self.stats.borrow_mut() = self.shard.stats().clone();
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

/// Runs a seed of `sc` with the scenario's shard and returns its final counters.
fn run_with_stats(sc: &Scenario, seed: u64) -> Stats {
    let cfg = sc.shard_config().expect("a shard scenario");
    let stats = Rc::new(RefCell::new(Stats::default()));
    let seen = stats.clone();
    let mut runner = Runner::new(sc, seed, move |now, out| Spy {
        shard: Shard::open(cfg.clone(), now, out),
        stats: seen.clone(),
    });
    if let Err(f) = runner.run() {
        panic!("seed {seed}: {f:?}");
    }
    let done = stats.borrow().clone();
    done
}

fn cache_ram() -> Scenario {
    scenario("cache-ram").expect("cache-ram exists")
}

// `DEFAULT_SCENARIO` was `cache-ram` for T-2.6, `durable-basic` from T-3.5 to T-4.3 and
// was `cold-read` from T-4.4 to T-5.4, `cache-ssd` in T-5.5, `ckpt` from T-6.5 and is `all` from T-7.5 (the task changes it in
// its own commit); `cache-ram` stays a scenario, and its gate is `sim-full`.
#[test]
fn cache_ram_is_not_the_default_scenario_any_more() {
    assert_eq!(DEFAULT_SCENARIO, "all");
    assert_eq!(cache_ram().name, "cache-ram");
}

// `docs/sim.md` section 5: the steps of a seed are chosen so that the RAM
// turns over at least three times: the PUTs write at least three times
// `ram_segs` segments.
#[test]
fn ram_turns_over_three_times() {
    let sc = cache_ram();
    let ram =
        u64::from(sc.shard_config().expect("a shard scenario").ram_segs) * u64::from(SEG_SIZE);
    // Few keys and many keys both write as much: the bytes do not depend on the key set.
    for seed in 0..12 {
        let written = run_with_stats(&sc, seed).client_bytes_cache;
        assert!(
            written >= 3 * ram,
            "seed {seed}: {written} bytes written, 3 turns are {}",
            3 * ram
        );
    }
}

// The scenario does exercise the shard: reads that hit and miss, DELETEs,
// drops of cold and of expired records, copies to the hot area. Every seed.
#[test]
fn cache_ram_exercises_the_shard() {
    let sc = cache_ram();
    // A seed with few keys overwrites them so fast that no record is still
    // alive when its segment is evicted: the drops are counted over the seeds.
    let (mut cold, mut expired, mut to_hot) = (0, 0, 0);
    let mut seeds_with_drops = 0;
    for seed in 0..24 {
        let s = run_with_stats(&sc, seed);
        assert!(s.hit_ram_cache > 100, "seed {seed}: {s:?}");
        assert!(s.miss_cache > 100, "seed {seed}: {s:?}");
        assert!(s.delete_cache > 100, "seed {seed}: {s:?}");
        assert!(s.put_cache > 5_000, "seed {seed}: {s:?}");
        assert!(s.ram_segs_used <= 16, "seed {seed}: {s:?}");
        cold += s.ram_drop_cold;
        expired += s.ram_drop_expired;
        to_hot += s.ram_to_hot;
        seeds_with_drops += u32::from(s.ram_drop_cold > 0 && s.ram_to_hot > 0);
    }
    assert!(
        cold > 1_000 && expired > 100 && to_hot > 100,
        "{cold} {expired} {to_hot}"
    );
    // Since D-43 the seeds whose live data fits in RAM lose no live record at
    // all, so fewer seeds drop than did before (5 of 24, formerly over 8).
    assert!(seeds_with_drops >= 4, "{seeds_with_drops} seeds of 24");
}

// `run_seed` of a scenario of the real shard runs the real shard: its digest
// is the one of a runner opened with `Shard::open`.
#[test]
fn run_seed_runs_the_scenarios_shard() {
    let sc = Scenario {
        steps: 2_000,
        ..cache_ram()
    };
    let cfg = sc.shard_config().expect("a shard scenario");
    for seed in 0..3 {
        let mut runner = Runner::new(&sc, seed, {
            let cfg = cfg.clone();
            move |now, out| Shard::open(cfg.clone(), now, out)
        });
        let direct = runner.run().map(|d| (d, runner.counts()));
        assert!(direct.is_ok(), "{direct:?}");
        assert_eq!(run_seed(&sc, seed), direct, "seed {seed}");
    }
}

// Seeds run twice with the same digest, and not all seeds alike (INV-13).
#[test]
fn cache_ram_seeds_are_deterministic() {
    let sc = Scenario {
        steps: 3_000,
        ..cache_ram()
    };
    let mut digests = Vec::new();
    for seed in 0..4 {
        check_seed(&sc, seed).unwrap_or_else(|f| panic!("{f:?}"));
        let (d, counts) = run_seed(&sc, seed).unwrap_or_else(|f| panic!("{f:?}"));
        assert_eq!(run_seed(&sc, seed), Ok((d, counts)));
        digests.push(d);
    }
    digests.sort_unstable();
    digests.dedup();
    assert_eq!(digests.len(), 4);
}
