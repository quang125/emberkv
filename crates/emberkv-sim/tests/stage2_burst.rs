//! T-2.6, review finding 2: emergency eviction under bursts of PUTs.
//!
//! The runner ticks after every event, and a tick evicts enough that the free
//! RAM segments never run out, so `cache-ram` never reaches the emergency
//! eviction of `docs/architecture.md` section 8.1. The real loop ticks once
//! per batch of events. This test drives the shard as that loop does: a burst
//! of PUTs, GETs and DELETEs with no tick between them, then one tick. Every
//! reply goes through the reference model (`Checker`), and the structural
//! checks run after the large bursts and now and then after the others.

use emberkv_core::api::{Action, DiskView, Event, Op, Phase, Response};
use emberkv_core::consts::SEG_SIZE;
use emberkv_core::shard::Shard;
use emberkv_core::types::{Class, Time};
use emberkv_sim::checker::Checker;
use emberkv_sim::disk::SimDisk;
use emberkv_sim::model::{Model, ModelConfig};
use emberkv_sim::rng::Rng;
use emberkv_sim::scenario::scenario;
use emberkv_sim::workload::COLLIDE_KEYS;

/// Connection of every request.
const CONN: u64 = 3;
/// Bytes of the signature at the start of every value.
const SIG: usize = 8;
/// Seeds the test runs.
const SEEDS: u64 = 4;
/// Bursts of one seed.
const BURSTS: u32 = 60;
/// Requests in a burst that writes more than the whole RAM: at least this many.
const HUGE_BURST: u32 = 3_500;

/// What one seed observed.
#[derive(Debug, Default, Clone, Copy)]
struct Seen {
    /// Bursts that wrote more bytes than the free RAM segments and the room
    /// left in the open one could take. With no tick in them, only the
    /// emergency eviction can have made the room.
    forced_bursts: u32,
    /// Bursts after which every RAM segment was in use.
    full_ram: u32,
    /// Records evicted (dropped or copied to the hot area) during bursts,
    /// when no tick had run: the emergency eviction at work on live records.
    emergency_records: u64,
    /// PUTs answered `ERR_FULL`.
    err_full: u64,
    /// PUTs answered `OK`.
    put_ok: u64,
    /// Rounds of both structural checks.
    checks: u32,
}

/// The shard of `cache-ram` with the model and a clock, driven by hand.
struct Drive {
    shard: Shard,
    disk: SimDisk,
    checker: Checker,
    now: Time,
    next_req: u32,
    next_seq: u64,
    keys: Vec<Vec<u8>>,
    rng: Rng,
    ram_segs: u64,
}

impl Drive {
    /// `counts`: how many keys a seed may draw. `lossless`: the model takes a
    /// lost cache record for a violation (D-43).
    fn new(seed: u64, counts: [u64; 4], lossless: bool) -> Drive {
        let sc = scenario("cache-ram").expect("cache-ram exists");
        let cfg = sc.shard_config().expect("a shard scenario");
        let ram_segs = u64::from(cfg.ram_segs);
        let now = Time {
            mono_ns: 0,
            wall_s: 1_000,
        };
        let mut out = Vec::new();
        let shard = Shard::open(cfg, now, &mut out);
        assert_eq!(shard.phase(), Phase::Ready);
        assert!(out.is_empty());
        let mut rng = Rng::new(seed);
        // With the tag collision table in them.
        let n = counts[rng.below(4) as usize];
        let mut keys: Vec<Vec<u8>> = (0..n).map(|i| format!("key-{i:04}").into_bytes()).collect();
        for set in &COLLIDE_KEYS[usize::from(Class::Cache.code())] {
            keys.extend(set.iter().map(|k| k.as_bytes().to_vec()));
        }
        Drive {
            shard,
            disk: SimDisk::new(sc.disk_bytes),
            checker: Checker::new(
                Model::new(ModelConfig {
                    cache_lossless: lossless,
                    ..ModelConfig::default()
                }),
                sc.check_every,
            ),
            now,
            next_req: 0,
            next_seq: 1,
            keys,
            rng,
            ram_segs,
        }
    }

    /// One request: handed to the model, to the shard (no tick), and the
    /// reply back to the model. Returns the reply.
    fn request(&mut self, op: Op) -> Response {
        self.next_req += 1;
        self.now.mono_ns += 100_000;
        let req_id = self.next_req;
        self.checker
            .on_request(CONN, req_id, &op, self.now, self.shard.phase(), false);
        let mut out: Vec<Action> = Vec::new();
        self.shard.handle(
            self.now,
            Event::Request {
                conn: CONN,
                req_id,
                op,
            },
            &mut out,
        );
        let [Action::Reply {
            conn,
            req_id: id,
            resp,
        }] = out.as_slice()
        else {
            panic!("one reply and nothing else per request: {out:?}");
        };
        assert_eq!((*conn, *id), (CONN, req_id));
        if let Err(v) = self.checker.on_reply(CONN, req_id, resp, self.now) {
            panic!("{}: {}", v.inv, v.detail);
        }
        resp.clone()
    }

    fn tick(&mut self) {
        let mut out = Vec::new();
        self.shard.tick(self.now, &mut out);
    }

    fn key(&mut self) -> Vec<u8> {
        let i = self.rng.below(self.keys.len() as u64) as usize;
        self.keys[i].clone()
    }

    fn put(&mut self) -> Response {
        let key = self.key();
        let len = if self.rng.chance(1, 10) {
            SIG + self.rng.below(500) as usize
        } else {
            2 * 1024 + self.rng.below(6 * 1024) as usize
        };
        let seq = self.next_seq;
        self.next_seq += 1;
        let mut value = vec![0u8; len];
        value[..SIG].copy_from_slice(&seq.to_le_bytes());
        self.rng.fill(&mut value[SIG..]);
        let ttl_s = if self.rng.chance(1, 5) {
            1 + self.rng.below(60) as u32
        } else {
            0
        };
        self.request(Op::Put {
            class: Class::Cache,
            key,
            value,
            ttl_s,
        })
    }

    fn get(&mut self) {
        let key = self.key();
        self.request(Op::Get {
            class: Class::Cache,
            key,
        });
    }

    fn delete(&mut self) {
        let key = self.key();
        self.request(Op::Delete {
            class: Class::Cache,
            key,
        });
    }

    /// Records the shard has evicted so far, by any path.
    fn evicted(&self) -> u64 {
        let s = self.shard.stats();
        s.ram_drop_cold + s.ram_drop_expired + s.ram_to_hot
    }

    /// Both structural checks.
    fn check(&self, when: &str) {
        let disk: &dyn DiskView = &self.disk;
        assert_eq!(self.shard.check_quick(disk), Ok(()), "quick, {when}");
        assert_eq!(self.shard.check_invariants(disk), Ok(()), "full, {when}");
    }
}

/// Requests in a burst: mostly a few, some tens, and now and then enough to
/// write more than all the RAM.
fn burst_len(rng: &mut Rng) -> u32 {
    match rng.below(10) {
        0..=5 => 1 + rng.below(8) as u32,
        6..=8 => 20 + rng.below(200) as u32,
        _ => HUGE_BURST + rng.below(2_500) as u32,
    }
}

/// Key counts whose live data is larger than the RAM, so that eviction drops
/// records by sections 8.3 and 8.4.
const OVER_RAM: [u64; 4] = [3_000, 4_000, 5_000, 6_000];
/// Key counts whose live data, at most 8 KiB a key, fits in the RAM (D-43).
const UNDER_RAM: [u64; 4] = [100, 300, 600, 900];

fn run_seed(seed: u64) -> Seen {
    drive(Drive::new(seed, OVER_RAM, false), seed)
}

fn drive(mut d: Drive, seed: u64) -> Seen {
    let mut seen = Seen::default();
    for burst in 0..BURSTS {
        let len = burst_len(&mut d.rng);
        let (used0, bytes0, evicted0) = {
            let s = d.shard.stats();
            (s.ram_segs_used, s.client_bytes_cache, d.evicted())
        };
        for _ in 0..len {
            // Mostly PUTs, with reads and DELETEs among them, and no tick.
            match d.rng.below(20) {
                0..=14 => match d.put() {
                    Response::Ok => seen.put_ok += 1,
                    Response::ErrFull => seen.err_full += 1,
                    other => panic!("seed {seed}: PUT answered {other:?}"),
                },
                15..=18 => d.get(),
                _ => d.delete(),
            }
        }
        let s = d.shard.stats();
        // The free segments and the room left in the open one are all there
        // is without an eviction.
        let room = (d.ram_segs - used0 + 1) * u64::from(SEG_SIZE);
        seen.forced_bursts += u32::from(s.client_bytes_cache - bytes0 > room);
        seen.full_ram += u32::from(s.ram_segs_used == d.ram_segs);
        seen.emergency_records += d.evicted() - evicted0;
        // The structure holds between the burst and its tick, which is where
        // an emergency eviction leaves it.
        if len >= HUGE_BURST || burst % 5 == 0 {
            d.check(&format!(
                "seed {seed}, after burst {burst} of {len}, before the tick"
            ));
            seen.checks += 1;
        }
        d.tick();
        // Reads after the tick, a clock that moves, and a check after it.
        for _ in 0..d.rng.below(30) {
            d.get();
        }
        if d.rng.chance(1, 3) {
            d.now.wall_s += 1 + d.rng.below(30) as u32;
        }
        if burst % 8 == 7 {
            d.check(&format!("seed {seed}, after burst {burst} and its tick"));
            seen.checks += 1;
        }
    }
    d.check(&format!("seed {seed}, at the end"));
    seen.checks += 1;
    seen
}

// Bursts of PUTs with no tick between them run the emergency eviction, the
// model agrees with every reply, and both checks hold throughout.
//
// `ERR_FULL` does not happen here, and the test asserts that it does not.
// Emergency eviction can only refuse a PUT when every segment it could take
// holds a record whose key lock is held (`architecture.md` section 8.1), and
// key locks exist from stage 3 on: a cache-only shard has none. The model
// accepts `ERR_FULL` for any PUT (`sim.md` section 6.7), so without this
// assertion a shard that refused PUTs it could serve would pass. The unit
// tests of the core reach `ERR_FULL` by holding locks (`ram.rs`, `ops.rs`).
#[test]
fn bursts_of_puts_run_the_emergency_eviction() {
    let mut total = Seen::default();
    for seed in 0..SEEDS {
        let s = run_seed(seed);
        assert!(s.put_ok > 1_000, "seed {seed}: {s:?}");
        assert_eq!(s.err_full, 0, "seed {seed}: ERR_FULL without a held lock");
        assert!(s.forced_bursts > 0 && s.full_ram > 0, "seed {seed}: {s:?}");
        total.forced_bursts += s.forced_bursts;
        total.full_ram += s.full_ram;
        total.emergency_records += s.emergency_records;
        total.put_ok += s.put_ok;
        total.checks += s.checks;
    }
    // Over all seeds, the emergency eviction made room in many bursts, and
    // some of the segments it freed held live records.
    assert!(total.forced_bursts >= 10, "{total:?}");
    assert!(total.emergency_records > 1_000, "{total:?}");
    assert!(total.checks >= 60, "{total:?}");
}

// D-43: with live data that fits, bursts without a tick make room by compaction
// inside `handle`, and no record is lost: a GET that misses one is a violation.
#[test]
fn bursts_of_puts_over_data_that_fits_lose_nothing() {
    for seed in 0..SEEDS {
        let d = Drive::new(seed, UNDER_RAM, true);
        let s = drive(d, seed);
        assert_eq!(s.err_full, 0, "seed {seed}: {s:?}");
        assert!(s.forced_bursts > 0, "seed {seed}: {s:?}");
    }
}
