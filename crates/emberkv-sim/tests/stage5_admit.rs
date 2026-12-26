//! T-5.1: admission of cache records from RAM into the open buffers of streams
//! `C0..C7` on a simulated disk.

use emberkv_core::api::{Action, IoBuf, Op, Phase, Response, ShardConfig};
use emberkv_core::consts::{
    CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, MIN_SSD_TTL, RAM_SEGS_MIN_SSD,
    SEG_BASE, SEG_SIZE, VAL_MAX,
};
use emberkv_core::cstream::C_STREAMS;
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{format, FormatConfig};
use emberkv_core::types::{Class, Stream, Time};
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::SimDisk;
use emberkv_sim::harness::Harness;

const SSD_SEGS: u32 = 64;
const STORE_ID: [u8; 16] = *b"stage5-admit-001";

type H = Harness<Shard>;

fn cfg(ram_only: bool, no_ttl_classes: bool) -> ShardConfig {
    ShardConfig {
        shard_id: 0,
        nshards: 1,
        ram_only,
        ram_segs: RAM_SEGS_MIN_SSD,
        nbuckets: 256,
        hash_seed: 0x51A5,
        ckpt_d0_bytes: CKPT_D0_BYTES,
        ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
        ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
        no_ttl_classes,
    }
}

fn clock() -> Clock {
    Clock {
        mono_ns: 0,
        wall_s: 1_000,
    }
}

fn open(ssd_segs: u32, no_ttl_classes: bool) -> H {
    let mut disk = SimDisk::new(SEG_BASE + u64::from(ssd_segs) * u64::from(SEG_SIZE));
    let store = FormatConfig {
        shard_id: 0,
        nshards: 1,
        ssd_segs,
        nbuckets: 256,
    };
    let mut out = Vec::new();
    format(
        &store,
        STORE_ID,
        0x51A5,
        Time {
            mono_ns: 0,
            wall_s: 1_000,
        },
        &mut out,
    );
    for action in out {
        match action {
            Action::Write {
                offset,
                buf: IoBuf::Owned(buf),
                ..
            } => {
                let token = disk.submit_write(offset, buf.as_slice()).expect("write");
                disk.complete_write(token);
            }
            Action::Sync { .. } => {
                let token = disk.submit_sync();
                disk.complete_sync(token);
            }
            other => panic!("unexpected format action {other:?}"),
        }
    }
    let c = cfg(false, no_ttl_classes);
    let mut h = Harness::new(disk, clock(), |now, out| Shard::open(c, now, out));
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Ready);
    h
}

fn send(h: &mut H, id: &mut u32, op: Op) -> Response {
    let req_id = *id;
    *id += 1;
    h.request(1, req_id, op);
    let replies = h.take_replies();
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0].1, req_id);
    replies[0].2.clone()
}

fn cput(key: &[u8], value: &[u8], ttl_s: u32) -> Op {
    Op::Put {
        class: Class::Cache,
        key: key.to_vec(),
        value: value.to_vec(),
        ttl_s,
    }
}

fn cget(key: &[u8]) -> Op {
    Op::Get {
        class: Class::Cache,
        key: key.to_vec(),
    }
}

fn cdel(key: &[u8]) -> Op {
    Op::Delete {
        class: Class::Cache,
        key: key.to_vec(),
    }
}

/// Writes cold cache records until `h.machine.stats().ram_drop_cold` or `ram_to_ssd`
/// reaches the target condition, forcing earlier RAM_NEW segments to be evicted.
fn churn_until(h: &mut H, id: &mut u32, next: &mut u32, done: impl Fn(&H) -> bool) {
    let val = vec![0xA5u8; VAL_MAX];
    for _ in 0..8_000 {
        if done(h) {
            return;
        }
        let k = format!("churn-{next:06}");
        *next += 1;
        let resp = send(h, id, cput(k.as_bytes(), &val, 0));
        assert_eq!(resp, Response::Ok);
        h.run_until_idle();
    }
    panic!("condition not reached after churn: {:?}", h.machine.stats());
}

// Acceptance 1, 4, 6: freq=1 with 3600s left goes to C1, GET serves it without a Read,
// and max_expire tracks the latest expiry.
#[test]
fn ac1_ac4_ac6_admit_to_c1_and_get_without_read() {
    let mut h = open(SSD_SEGS, false);
    let mut id = 1;
    let mut next = 0;

    assert_eq!(
        send(&mut h, &mut id, cput(b"a", b"va", 2_000)),
        Response::Ok
    );
    assert_eq!(
        send(&mut h, &mut id, cget(b"a")),
        Response::Value(b"va".to_vec())
    );
    assert_eq!(
        send(&mut h, &mut id, cput(b"b", b"vb", 5_000)),
        Response::Ok
    );
    assert_eq!(
        send(&mut h, &mut id, cget(b"b")),
        Response::Value(b"vb".to_vec())
    );
    assert_eq!(
        send(&mut h, &mut id, cput(b"c", b"vc", 3_600)),
        Response::Ok
    );
    assert_eq!(
        send(&mut h, &mut id, cget(b"c")),
        Response::Value(b"vc".to_vec())
    );

    churn_until(&mut h, &mut id, &mut next, |h| {
        h.machine.stats().ram_to_ssd == 3
    });

    let c1 = h.machine.cstreams().open_seg(1).expect("C1 open");
    let meta = h.machine.segtab().meta(c1).expect("C1 meta");
    assert_eq!(meta.stream, Stream::C(1));
    assert_eq!(meta.rec_total, 3);
    assert_eq!(meta.max_expire, 1_000 + 5_000);
    for c in 0..C_STREAMS as u8 {
        if c != 1 {
            assert_eq!(h.machine.cstreams().open_seg(c), None);
        }
    }

    let reads_before = h.machine.stats().ssd_reads_get;
    assert_eq!(
        send(&mut h, &mut id, cget(b"a")),
        Response::Value(b"va".to_vec())
    );
    assert_eq!(
        send(&mut h, &mut id, cget(b"b")),
        Response::Value(b"vb".to_vec())
    );
    assert_eq!(
        send(&mut h, &mut id, cget(b"c")),
        Response::Value(b"vc".to_vec())
    );
    assert_eq!(h.machine.stats().ssd_reads_get, reads_before);
}

// Acceptance 2 & 3: short TTL dropped with ram_drop_short_ttl; no expiry goes to C7 with
// max_expire=0; freq=0 dropped cold despite long TTL.
#[test]
fn ac2_ac3_short_ttl_no_expiry_and_cold_freq0() {
    let mut h = open(SSD_SEGS, false);
    let mut id = 1;
    let mut next = 0;

    assert_eq!(
        send(&mut h, &mut id, cput(b"short", b"vs", MIN_SSD_TTL - 1)),
        Response::Ok
    );
    assert_eq!(
        send(&mut h, &mut id, cget(b"short")),
        Response::Value(b"vs".to_vec())
    );
    assert_eq!(send(&mut h, &mut id, cput(b"inf", b"vi", 0)), Response::Ok);
    assert_eq!(
        send(&mut h, &mut id, cget(b"inf")),
        Response::Value(b"vi".to_vec())
    );
    assert_eq!(
        send(&mut h, &mut id, cput(b"cold", b"vc", 86_400)),
        Response::Ok
    );

    churn_until(&mut h, &mut id, &mut next, |h| {
        h.machine.stats().ram_drop_short_ttl == 1 && h.machine.stats().ram_to_ssd == 1
    });

    assert_eq!(send(&mut h, &mut id, cget(b"short")), Response::NotFound);
    assert_eq!(send(&mut h, &mut id, cget(b"cold")), Response::NotFound);
    assert!(h.machine.stats().ram_drop_cold >= 1);
    let c7 = h.machine.cstreams().open_seg(7).expect("C7 open");
    assert_eq!(h.machine.segtab().meta(c7).expect("C7 meta").max_expire, 0);
    assert_eq!(
        send(&mut h, &mut id, cget(b"inf")),
        Response::Value(b"vi".to_vec())
    );
}

// Acceptance 5: SSD with free segments <= RESERVE_CACHE drops admitted records with
// ram_drop_no_space without stalling commands.
#[test]
fn ac5_small_ssd_at_reserve_cache_drops_with_no_space() {
    // 15 SSD segments: D0 reserves 1 (leaves 14 == RESERVE_CACHE), so C streams get none.
    let mut h = open(15, false);
    let mut id = 1;
    let mut next = 0;

    assert_eq!(send(&mut h, &mut id, cput(b"k", b"v", 3_600)), Response::Ok);
    assert_eq!(
        send(&mut h, &mut id, cget(b"k")),
        Response::Value(b"v".to_vec())
    );

    churn_until(&mut h, &mut id, &mut next, |h| {
        h.machine.stats().ram_drop_no_space >= 1
    });

    assert_eq!(h.machine.stats().ram_to_ssd, 0);
    assert_eq!(h.machine.cstreams().open_seg(1), None);
    assert_eq!(send(&mut h, &mut id, cget(b"k")), Response::NotFound);
}

// Acceptance 9: no_ttl_classes sends 3600s and no-expiry to C7, drops 599s.
#[test]
fn ac9_no_ttl_classes_routes_to_c7() {
    let mut h = open(SSD_SEGS, true);
    let mut id = 1;
    let mut next = 0;

    assert_eq!(
        send(&mut h, &mut id, cput(b"t3600", b"v1", 3_600)),
        Response::Ok
    );
    assert_eq!(
        send(&mut h, &mut id, cget(b"t3600")),
        Response::Value(b"v1".to_vec())
    );
    assert_eq!(send(&mut h, &mut id, cput(b"tinf", b"v2", 0)), Response::Ok);
    assert_eq!(
        send(&mut h, &mut id, cget(b"tinf")),
        Response::Value(b"v2".to_vec())
    );
    assert_eq!(
        send(&mut h, &mut id, cput(b"t599", b"v3", MIN_SSD_TTL - 1)),
        Response::Ok
    );
    assert_eq!(
        send(&mut h, &mut id, cget(b"t599")),
        Response::Value(b"v3".to_vec())
    );

    churn_until(&mut h, &mut id, &mut next, |h| {
        h.machine.stats().ram_to_ssd == 2 && h.machine.stats().ram_drop_short_ttl == 1
    });

    assert_eq!(h.machine.cstreams().open_seg(1), None);
    let c7 = h.machine.cstreams().open_seg(7).expect("C7 open");
    assert_eq!(h.machine.segtab().meta(c7).expect("C7 meta").rec_total, 2);
    assert_eq!(send(&mut h, &mut id, cget(b"t599")), Response::NotFound);
}

// Acceptance 10: PUT and DELETE of keys in an open C buffer.
#[test]
fn ac10_put_and_delete_in_open_c_buffer() {
    let mut h = open(SSD_SEGS, false);
    let mut id = 1;
    let mut next = 0;

    assert_eq!(
        send(&mut h, &mut id, cput(b"upd", b"old", 3_600)),
        Response::Ok
    );
    assert_eq!(
        send(&mut h, &mut id, cget(b"upd")),
        Response::Value(b"old".to_vec())
    );
    assert_eq!(
        send(&mut h, &mut id, cput(b"del", b"gone", 3_600)),
        Response::Ok
    );
    assert_eq!(
        send(&mut h, &mut id, cget(b"del")),
        Response::Value(b"gone".to_vec())
    );

    churn_until(&mut h, &mut id, &mut next, |h| {
        h.machine.stats().ram_to_ssd == 2
    });

    let c1 = h.machine.cstreams().open_seg(1).expect("C1 open");
    assert_eq!(h.machine.segtab().meta(c1).expect("C1").rec_live, 2);

    assert_eq!(
        send(&mut h, &mut id, cput(b"upd", b"new", 3_600)),
        Response::Ok
    );
    assert_eq!(
        send(&mut h, &mut id, cget(b"upd")),
        Response::Value(b"new".to_vec())
    );
    assert_eq!(h.machine.segtab().meta(c1).expect("C1").rec_live, 1);

    assert_eq!(send(&mut h, &mut id, cdel(b"del")), Response::Ok);
    assert_eq!(send(&mut h, &mut id, cget(b"del")), Response::NotFound);
    assert_eq!(h.machine.segtab().meta(c1).expect("C1").rec_live, 0);
}
