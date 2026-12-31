//! Stage 7 recovery tests for durable-class totals and for reclaiming space
//! after a full store accepts deletes.

use emberkv_core::api::{Action, IoBuf, Op, Response, ShardConfig};
use emberkv_core::consts::{
    CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD, SEG_BASE, SEG_SIZE,
    VAL_MAX,
};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{format, FormatConfig};
use emberkv_core::types::{Class, Time};
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::{CrashProfile, SimDisk};
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;

const SSD_SEGS: u32 = 40;
const STORE_ID: [u8; 16] = *b"t72-reopen-store";
const LOSE_ALL: CrashProfile = CrashProfile {
    lose_pct: 100,
    torn_pct: 0,
    holes_pct: 0,
};

fn cfg() -> ShardConfig {
    ShardConfig {
        shard_id: 0,
        nshards: 1,
        ram_only: false,
        ram_segs: RAM_SEGS_MIN_SSD,
        nbuckets: 640,
        hash_seed: 0x7272,
        ckpt_d0_bytes: CKPT_D0_BYTES,
        ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
        ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
        no_ttl_classes: false,
    }
}

fn new_disk() -> SimDisk {
    let mut disk = SimDisk::new(SEG_BASE + u64::from(SSD_SEGS) * u64::from(SEG_SIZE));
    let store = FormatConfig {
        shard_id: 0,
        nshards: 1,
        ssd_segs: SSD_SEGS,
        nbuckets: 640,
    };
    let mut out = Vec::new();
    let now = Time {
        mono_ns: 0,
        wall_s: 1000,
    };
    format(&store, STORE_ID, 0x7272, now, &mut out);
    for action in out {
        match action {
            Action::Write { offset, buf, .. } => {
                let bytes = match buf {
                    IoBuf::Owned(b) => b.as_slice().to_vec(),
                    IoBuf::Shared { buf, start, len } => {
                        buf.as_slice()[start as usize..(start + len) as usize].to_vec()
                    }
                };
                let token = disk.submit_write(offset, &bytes).expect("format write");
                disk.complete_write(token);
            }
            Action::Sync { .. } => {
                let token = disk.submit_sync();
                disk.complete_sync(token);
            }
            other => panic!("unexpected format action: {other:?}"),
        }
    }
    disk
}

#[test]
fn acc6_durable_totals_match_scan_after_reopen() {
    let mut h = Harness::new(
        new_disk(),
        Clock {
            mono_ns: 0,
            wall_s: 1000,
        },
        |now, out| Shard::open(cfg(), now, out),
    );
    h.run_until_idle();
    h.machine
        .check_invariants(&h.disk)
        .expect("invariants at open");

    // Write enough durable records to seal at least one D0 segment and leave a
    // second segment open, overwriting keys so rec_live < rec_total.
    let val = vec![b'v'; VAL_MAX];
    for i in 0..180u32 {
        let key = format!("k{}", i % 90).into_bytes();
        h.request(
            1,
            i + 1,
            Op::Put {
                class: Class::Durable,
                key,
                value: val.clone(),
                ttl_s: 0,
            },
        );
        h.run_until_idle();
    }
    let replies = h.take_replies();
    assert!(
        replies.len() == 180 && replies.iter().all(|(_, _, r)| matches!(r, Response::Ok)),
        "expected durable PUT replies"
    );
    h.machine
        .check_invariants(&h.disk)
        .expect("invariants before reopen");

    // Crash and reopen through recovery, then confirm the maintained durable
    // totals still equal a full scan of the segment table.
    let mut rng = Rng::new(72);
    let disk = h.crash(&mut rng, &LOSE_ALL);
    let mut h2 = Harness::new(
        disk,
        Clock {
            mono_ns: 0,
            wall_s: 1001,
        },
        |now, out| Shard::open(cfg(), now, out),
    );
    h2.run_until_idle();
    h2.machine
        .check_invariants(&h2.disk)
        .expect("invariants after reopen");
    assert_eq!(
        h2.machine.segtab().durable_totals(),
        h2.machine.segtab().scan_durable_totals()
    );
    let (total, live) = h2.machine.segtab().durable_totals();
    assert!(total > 0, "expected sealed durable records after reopen");
    assert!(live <= total, "live {live} exceeded total {total}");
}

#[test]
fn deleting_half_of_a_full_store_makes_the_refused_put_succeed() {
    let open = |disk| {
        Harness::new(
            disk,
            Clock {
                mono_ns: 0,
                wall_s: 1000,
            },
            |now, out| Shard::open(cfg(), now, out),
        )
    };
    let mut h = open(new_disk());
    h.run_until_idle();
    let key = |i| format!("fill{i:04}").into_bytes();
    let value = vec![b'v'; VAL_MAX];
    let put = |i| Op::Put {
        class: Class::Durable,
        key: key(i),
        value: value.clone(),
        ttl_s: 0,
    };
    let get = |i| Op::Get {
        class: Class::Durable,
        key: key(i),
    };
    let req = |h: &mut Harness<Shard>, op| {
        h.request(1, 1, op);
        h.run_until_idle();
        let replies = h.take_replies();
        assert_eq!(replies.len(), 1);
        replies.into_iter().next().unwrap().2
    };
    let n = (0..5000)
        .find(|&i| match req(&mut h, put(i)) {
            Response::Ok => false,
            Response::ErrFull => true,
            reply => panic!("unexpected PUT reply: {reply:?}"),
        })
        .expect("durable PUT reaches the reserve");
    assert!(n > 0);
    assert_eq!(h.machine.stats().full_ssd, 1);
    assert_eq!(h.machine.stats().clean_segs, 0);
    for _ in 0..3 {
        assert_eq!(req(&mut h, put(n)), Response::ErrFull);
    }
    assert_eq!(req(&mut h, get(0)), Response::Value(value.clone()));
    assert_eq!(req(&mut h, get(n - 1)), Response::Value(value.clone()));

    let ckpts = h.machine.stats().ckpt_count;
    for i in 0..n / 2 {
        h.request(
            1,
            i + 1,
            Op::Delete {
                class: Class::Durable,
                key: key(2 * i),
            },
        );
    }
    h.run_until_idle();
    let replies = h.take_replies();
    assert_eq!(replies.len(), (n / 2) as usize);
    assert!(replies.iter().all(|(_, _, reply)| *reply == Response::Ok));
    let stats = h.machine.stats();
    assert!(stats.clean_segs > 0 && stats.clean_copy_bytes > 0);
    assert!(stats.ckpt_count > ckpts);
    assert!(h.machine.segtab().ssd_free() > h.machine.segtab().reserve_put());
    assert_eq!(req(&mut h, put(n)), Response::Ok);
    h.machine.check_invariants(&h.disk).unwrap();

    let mut h = open(h.crash(&mut Rng::new(74), &LOSE_ALL));
    h.run_until_idle();
    assert_eq!(req(&mut h, get(0)), Response::NotFound);
    assert_eq!(req(&mut h, get(1)), Response::Value(value.clone()));
    assert_eq!(req(&mut h, get(n)), Response::Value(value));
    h.machine.check_invariants(&h.disk).unwrap();
}
