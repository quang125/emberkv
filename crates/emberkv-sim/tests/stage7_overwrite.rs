use emberkv_core::api::{Action, IoBuf, Op, Phase, Response, ShardConfig};
use emberkv_core::consts::{
    CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD, SEG_BASE, SEG_SIZE,
    SLOTS_PER_BUCKET, VAL_MAX,
};
use emberkv_core::record::encoded_len;
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{format, FormatConfig};
use emberkv_core::types::{Class, Time};
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::SimDisk;
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;

const SSD_SEGS: u32 = 1024;
const SSD_BYTES: u64 = SSD_SEGS as u64 * SEG_SIZE as u64;
const KEY_LEN: usize = 16;
const HASH_SEED: u64 = 1;

fn open() -> Harness<Shard> {
    // Keep the H4 index size for 1 KiB values. Use larger values in the
    // workload to turn over the same SSD space with fewer requests.
    let h4_keys = SSD_BYTES * 40 / 100 / u64::from(encoded_len(KEY_LEN, 1024, false));
    let max_keys = h4_keys + h4_keys / 10 + 1000;
    let nbuckets = max_keys.div_ceil(SLOTS_PER_BUCKET as u64) as u32;
    let cfg = ShardConfig {
        shard_id: 0,
        nshards: 1,
        ram_only: false,
        ram_segs: RAM_SEGS_MIN_SSD,
        nbuckets,
        hash_seed: HASH_SEED,
        ckpt_d0_bytes: CKPT_D0_BYTES,
        ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
        ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
        no_ttl_classes: false,
    };
    let store = FormatConfig {
        shard_id: 0,
        nshards: 1,
        ssd_segs: SSD_SEGS,
        nbuckets,
    };
    let clock = Clock {
        mono_ns: 0,
        wall_s: 1000,
    };
    let now = Time {
        mono_ns: clock.mono_ns,
        wall_s: clock.wall_s,
    };
    let mut disk = SimDisk::new(SEG_BASE + SSD_BYTES);
    let mut actions = Vec::new();
    format(&store, *b"stage7-overwrite", HASH_SEED, now, &mut actions);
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

fn puts(h: &mut Harness<Shard>, ids: std::ops::Range<u32>, mut key: impl FnMut(u32) -> u64) {
    let count = ids.len();
    for id in ids {
        let mut value = vec![0x5a; VAL_MAX];
        value[..4].copy_from_slice(&id.to_le_bytes());
        h.request(
            1,
            id,
            Op::Put {
                class: Class::Durable,
                key: u128::from(key(id)).to_le_bytes().to_vec(),
                value,
                ttl_s: 0,
            },
        );
    }
    let mut answered = 0;
    loop {
        for (_, id, reply) in h.take_replies() {
            assert_eq!(reply, Response::Ok, "PUT {id}: {:?}", h.machine.stats());
            answered += 1;
        }
        if answered == count {
            return;
        }
        assert!(h.step(), "PUTs stopped making progress");
    }
}

fn overwrite(skewed: bool) {
    let mut h = open();
    let record_bytes = u64::from(encoded_len(KEY_LEN, VAL_MAX, false));
    let fill_keys = (SSD_BYTES * 40 / 100 / record_bytes) as u32;
    for start in (0..fill_keys).step_by(512) {
        puts(&mut h, start..(start + 512).min(fill_keys), u64::from);
    }
    h.run_until_idle();
    assert_eq!(h.machine.stats().ckpt_count, 0);
    assert_eq!(h.machine.stats().index_used_slots, u64::from(fill_keys));

    let mut rng = Rng::new(1);
    // A CDF for ranks drawn with weight 1/rank^0.99.
    let cdf: Vec<f64> = (1..=fill_keys)
        .scan(0.0, |sum, rank| {
            *sum += f64::from(rank).powf(-0.99);
            Some(*sum)
        })
        .collect();
    let end = fill_keys + (3 * SSD_BYTES).div_ceil(record_bytes) as u32;
    for start in (fill_keys..end).step_by(16) {
        puts(&mut h, start..(start + 16).min(end), |_| {
            if skewed {
                let unit = (rng.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
                let rank = cdf.partition_point(|&weight| weight <= unit * cdf[cdf.len() - 1]);
                // Spread hot ranks among the segments written during the fill.
                rank as u64 * 65537 % u64::from(fill_keys)
            } else {
                rng.below(u64::from(fill_keys))
            }
        });
    }
    h.run_until_idle();
    let stats = h.machine.stats();
    assert_eq!(stats.put_durable, u64::from(end));
    assert_eq!(stats.full_ssd, 0);
    assert!(
        stats.clean_segs > 0 && stats.ckpt_count > 1 && stats.segs_freed > 0,
        "{stats:?}"
    );
    assert_eq!(stats.index_used_slots, u64::from(fill_keys));
    assert_eq!(h.machine.check_invariants(&h.disk), Ok(()));
}

#[test]
fn uniform_overwrites_at_forty_percent_fill() {
    overwrite(false);
}

#[test]
fn skewed_overwrites_at_forty_percent_fill() {
    overwrite(true);
}
