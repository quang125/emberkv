//! BUG-7, D-42: overwrites at a high fill with many requests in flight. The
//! store runs short of free segments while reclaiming can still go on, so durable
//! writes wait; none is refused, each is answered once, and the writes and reads
//! of one key keep their order.

use std::collections::BTreeMap;

use emberkv_core::api::{Action, IoBuf, Op, Phase, Response, ShardConfig};
use emberkv_core::consts::{
    CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD, SEG_BASE, SEG_SIZE,
    VAL_MAX,
};
use emberkv_core::record::encoded_len;
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{format, FormatConfig};
use emberkv_core::types::{Class, Time};
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::SimDisk;
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;

const KEY_LEN: usize = 16;
const NBUCKETS: u32 = 4096;
const IN_FLIGHT: usize = 128;

fn open(ssd_segs: u32) -> Harness<Shard> {
    let cfg = ShardConfig {
        shard_id: 0,
        nshards: 1,
        ram_only: false,
        ram_segs: RAM_SEGS_MIN_SSD,
        nbuckets: NBUCKETS,
        hash_seed: 1,
        ckpt_d0_bytes: CKPT_D0_BYTES,
        ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
        ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
        no_ttl_classes: false,
    };
    let store = FormatConfig {
        shard_id: 0,
        nshards: 1,
        ssd_segs,
        nbuckets: NBUCKETS,
    };
    let clock = Clock {
        mono_ns: 0,
        wall_s: 1000,
    };
    let now = Time {
        mono_ns: 0,
        wall_s: 1000,
    };
    let mut disk = SimDisk::new(SEG_BASE + u64::from(ssd_segs) * u64::from(SEG_SIZE));
    let mut actions = Vec::new();
    format(&store, *b"stage7-space----", 1, now, &mut actions);
    for action in actions {
        match action {
            Action::Write {
                offset,
                buf: IoBuf::Owned(buf),
                ..
            } => {
                let write = disk
                    .submit_write(offset, buf.as_slice())
                    .expect("format write");
                disk.complete_write(write);
            }
            Action::Sync { .. } => {
                let sync = disk.submit_sync();
                disk.complete_sync(sync);
            }
            other => panic!("unexpected format action: {other:?}"),
        }
    }
    let mut h = Harness::new(disk, clock, |now, out| Shard::open(cfg, now, out));
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Ready);
    h
}

fn key(k: u64) -> Vec<u8> {
    u128::from(k).to_le_bytes().to_vec()
}

fn value(id: u32) -> Vec<u8> {
    let mut v = vec![0x5a; VAL_MAX];
    v[..4].copy_from_slice(&id.to_le_bytes());
    v
}

/// Sends `ops` with at most `IN_FLIGHT` unanswered, and checks each reply
/// against what the order of sending asks for.
fn run(h: &mut Harness<Shard>, next_id: &mut u32, ops: Vec<(u64, bool)>, rng: &mut Rng) {
    // The id of the last PUT sent for each key.
    let mut last: BTreeMap<u64, u32> = BTreeMap::new();
    let mut want: BTreeMap<u32, Response> = BTreeMap::new();
    let budget = 12 * ops.len();
    let mut ops = ops.into_iter();
    for _ in 0..budget {
        while want.len() < IN_FLIGHT {
            let Some((k, is_get)) = ops.next() else {
                break;
            };
            let id = *next_id;
            *next_id += 1;
            let (op, reply) = match last.get(&k) {
                Some(&put) if is_get => (
                    Op::Get {
                        class: Class::Durable,
                        key: key(k),
                    },
                    Response::Value(value(put)),
                ),
                _ => {
                    last.insert(k, id);
                    let put = Op::Put {
                        class: Class::Durable,
                        key: key(k),
                        value: value(id),
                        ttl_s: 0,
                    };
                    (put, Response::Ok)
                }
            };
            want.insert(id, reply);
            h.request(1, id, op);
        }
        for (_, id, reply) in h.take_replies() {
            let expected = want.remove(&id).expect("one reply for each request");
            assert!(reply == expected, "request {id}: {:?}", h.machine.stats());
        }
        if want.is_empty() && ops.len() == 0 {
            return;
        }
        let pending = h.pending_len() as u64;
        let worked = if pending > 1 && rng.below(8) == 0 {
            h.step_at(rng.below(pending) as usize)
        } else {
            h.work_once()
        };
        assert!(
            worked || ops.len() > 0,
            "requests stopped: {:?}",
            h.machine.stats()
        );
    }
    panic!("requests exceeded the step budget: {:?}", h.machine.stats());
}

fn overwrites(seed: u64, ssd_segs: u32, fill_pct: u64, overwrite_mult: u64) {
    let ssd_bytes = u64::from(ssd_segs) * u64::from(SEG_SIZE);
    let record = u64::from(encoded_len(KEY_LEN, VAL_MAX, false));
    let keys = ssd_bytes * fill_pct / 100 / record;
    let mut h = open(ssd_segs);
    let mut id = 0;
    let mut rng = Rng::new(seed);
    run(
        &mut h,
        &mut id,
        (0..keys).map(|k| (k, false)).collect(),
        &mut rng,
    );
    let rounds = overwrite_mult * ssd_bytes / record;
    let ops = (0..rounds)
        .map(|_| {
            // A quarter GETs, and a few hot keys so that commands queue on them.
            let k = match rng.below(8) {
                0 => rng.below(4),
                _ => rng.below(keys),
            };
            (k, rng.below(4) == 0)
        })
        .collect();
    run(&mut h, &mut id, ops, &mut rng);
    for _ in 0..10_000 {
        if !h.work_once() {
            let stats = h.machine.stats();
            assert_eq!(stats.full_ssd, 0, "seed {seed}: {stats:?}");
            assert!(stats.space_waits > 0, "seed {seed}: {stats:?}");
            assert!(h.take_replies().is_empty(), "seed {seed}: duplicate reply");
            assert_eq!(h.machine.check_invariants(&h.disk), Ok(()), "seed {seed}");
            return;
        }
    }
    panic!("seed {seed}: background work did not settle");
}

// Kills: never waiting (`full_ssd` rises), a waiting write that nothing wakes
// (the run stops), a later command on a key running before the waiting write
// (the GET sees the older value), and a second reply.
#[test]
fn overwrites_near_the_reserve_wait_and_are_never_refused() {
    overwrites(7, 128, 65, 4);
}

// BUG7_SEED_START and BUG7_SEED_END set the half-open range. Run in release.
#[test]
#[ignore = "long BUG-7 simulation gate"]
fn space_wait_seeds() {
    let start = std::env::var("BUG7_SEED_START").map_or(0, |value| value.parse().unwrap());
    let end = std::env::var("BUG7_SEED_END").map_or(3000, |value| value.parse().unwrap());
    for seed in start..end {
        println!("seed {seed}");
        overwrites(seed, 48, 55, 2);
    }
    println!("PASS {}", end - start);
}
