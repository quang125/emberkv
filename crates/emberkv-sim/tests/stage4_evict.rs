//! T-4.3 acceptance 6: a durable data set larger than RAM, with and without
//! background eviction between requests.

use emberkv_core::api::{Action, Event, IoBuf, Machine, Op, Phase, Response, ShardConfig};
use emberkv_core::consts::{
    CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD, SEG_BASE, SEG_SIZE,
    VAL_MAX,
};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{format, FormatConfig};
use emberkv_core::types::{Class, SegId, Time};
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::SimDisk;
use emberkv_sim::harness::Harness;

const RAM_SEGS: u32 = RAM_SEGS_MIN_SSD;
const SSD_SEGS: u32 = 16 * RAM_SEGS;
const BUCKETS: u32 = 8192;
const KEYS: u32 = 10 * RAM_SEGS * SEG_SIZE / VAL_MAX as u32;
const PER_BURST: u32 = 128;

struct ShardWithTicks {
    shard: Shard,
    tick: bool,
}

impl Machine for ShardWithTicks {
    fn handle(&mut self, now: Time, event: Event, out: &mut Vec<Action>) {
        self.shard.handle(now, event, out);
    }

    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        if self.tick {
            self.shard.tick(now, out);
        }
    }

    fn check_invariants(&self, disk: &dyn emberkv_core::api::DiskView) -> Result<(), String> {
        self.shard.check_invariants(disk)
    }

    fn phase(&self) -> Phase {
        self.shard.phase()
    }
}

fn open() -> Harness<ShardWithTicks> {
    let clock = Clock {
        mono_ns: 0,
        wall_s: 1000,
    };
    let cfg = ShardConfig {
        shard_id: 0,
        nshards: 1,
        ram_only: false,
        ram_segs: RAM_SEGS,
        nbuckets: BUCKETS,
        hash_seed: 17,
        ckpt_d0_bytes: CKPT_D0_BYTES,
        ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
        ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
        no_ttl_classes: false,
    };
    let mut disk = SimDisk::new(SEG_BASE + u64::from(SSD_SEGS) * u64::from(SEG_SIZE));
    let format_cfg = FormatConfig {
        shard_id: cfg.shard_id,
        nshards: cfg.nshards,
        ssd_segs: SSD_SEGS,
        nbuckets: cfg.nbuckets,
    };
    let mut actions = Vec::new();
    format(
        &format_cfg,
        *b"stage4-eviction!",
        cfg.hash_seed,
        Time {
            mono_ns: clock.mono_ns,
            wall_s: clock.wall_s,
        },
        &mut actions,
    );
    for action in actions {
        match action {
            Action::Write {
                offset,
                buf: IoBuf::Owned(buf),
                ..
            } => {
                let token = disk.submit_write(offset, buf.as_slice()).unwrap();
                disk.complete_write(token);
            }
            Action::Sync { .. } => {
                let token = disk.submit_sync();
                disk.complete_sync(token);
            }
            other => panic!("unexpected format action {other:?}"),
        }
    }
    let mut h = Harness::new(disk, clock, |now, out| ShardWithTicks {
        shard: Shard::open(cfg, now, out),
        tick: true,
    });
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Ready);
    h
}

fn send_put(h: &mut Harness<ShardWithTicks>, id: u32) {
    let mut value = vec![9; VAL_MAX];
    value[..4].copy_from_slice(&id.to_le_bytes());
    h.request(
        1,
        id,
        Op::Put {
            class: Class::Durable,
            key: id.to_le_bytes().to_vec(),
            value,
            ttl_s: 0,
        },
    );
}

fn count_oks(h: &mut Harness<ShardWithTicks>) -> u32 {
    h.take_replies()
        .into_iter()
        .map(|(_, id, response)| {
            assert_eq!(response, Response::Ok, "PUT {id}");
            1
        })
        .sum()
}

fn write_ten_times_ram(tick: bool) {
    let mut h = open();
    // The first tick starts the pipeline. Keep a burst waiting behind every
    // commit so SyncDone starts the next one even when ticks are disabled.
    send_put(&mut h, 0);
    h.machine.tick = tick;
    let mut acknowledged = 0;
    for start in (1..KEYS).step_by(PER_BURST as usize) {
        for id in start..(start + PER_BURST).min(KEYS) {
            send_put(&mut h, id);
        }
        acknowledged += count_oks(&mut h);
        let commits = h.machine.shard.stats().commits;
        while h.machine.shard.stats().commits == commits {
            assert!(h.step(), "commit pipeline stalled at PUT {start}");
        }
        acknowledged += count_oks(&mut h);
        assert_eq!(h.machine.shard.check_quick(&h.disk), Ok(()), "PUT {start}");
        if (start / PER_BURST).is_multiple_of(16) {
            assert_eq!(h.machine.check_invariants(&h.disk), Ok(()), "PUT {start}");
        }
    }
    h.run_until_idle();
    acknowledged += count_oks(&mut h);
    assert_eq!(acknowledged, KEYS);
    assert_eq!(h.machine.shard.stats().index_used_slots, u64::from(KEYS));
    assert_eq!(h.machine.check_invariants(&h.disk), Ok(()));
    assert!(h
        .machine
        .shard
        .segtab()
        .meta(SegId(0))
        .unwrap()
        .image
        .is_none());
    for id in [0, KEYS / 2, KEYS - 1] {
        h.request(
            1,
            id,
            Op::Get {
                class: Class::Durable,
                key: id.to_le_bytes().to_vec(),
            },
        );
        h.run_until_idle();
        let mut value = vec![9; VAL_MAX];
        value[..4].copy_from_slice(&id.to_le_bytes());
        assert_eq!(h.take_replies(), [(1, id, Response::Value(value))]);
    }
}

#[test]
fn durable_dataset_ten_times_ram_with_tick_eviction() {
    write_ten_times_ram(true);
}

#[test]
fn durable_dataset_ten_times_ram_with_urgent_eviction() {
    write_ten_times_ram(false);
}
