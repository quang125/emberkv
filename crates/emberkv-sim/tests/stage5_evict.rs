//! T-5.4: eviction of cache segments on a simulated disk: ten times the SSD in cache
//! data next to durable writes, and a crash in the middle of an eviction.

use emberkv_core::api::{Action, IoBuf, Op, Phase, Response, ShardConfig};
use emberkv_core::consts::{
    CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD, SEG_BASE, SEG_SIZE,
    VAL_MAX,
};
use emberkv_core::segtab::SegState;
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{format, FormatConfig};
use emberkv_core::types::{Class, SegId, Stream, Time};
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::{CrashProfile, SimDisk};
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;

const STORE_ID: [u8; 16] = *b"stage5-evict--01";
const HASH_SEED: u64 = 0x5E5E;
/// Store time when a store is opened.
const START_S: u32 = 1_000;
/// The level at which the cache streams stop (D-28).
const RESERVE_CACHE: u32 = 18;

/// Durable keys written before anything else.
const DURABLE: u32 = 5;

type H = Harness<Shard>;

fn cfg() -> ShardConfig {
    ShardConfig {
        shard_id: 0,
        nshards: 1,
        ram_only: false,
        ram_segs: RAM_SEGS_MIN_SSD,
        nbuckets: 256,
        hash_seed: HASH_SEED,
        ckpt_d0_bytes: CKPT_D0_BYTES,
        ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
        ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
        no_ttl_classes: false,
    }
}

fn new_disk(ssd_segs: u32) -> SimDisk {
    new_disk_with_buckets(ssd_segs, cfg().nbuckets)
}

fn new_disk_with_buckets(ssd_segs: u32, nbuckets: u32) -> SimDisk {
    let mut disk = SimDisk::new(SEG_BASE + u64::from(ssd_segs) * u64::from(SEG_SIZE));
    let store = FormatConfig {
        shard_id: 0,
        nshards: 1,
        ssd_segs,
        nbuckets,
    };
    let now = Time {
        mono_ns: 0,
        wall_s: START_S,
    };
    let mut out = Vec::new();
    format(&store, STORE_ID, HASH_SEED, now, &mut out);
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
    disk
}

/// Opens the store on `disk` at store time `wall_s` and waits until it is idle.
fn open(disk: SimDisk, wall_s: u32) -> H {
    let clock = Clock { mono_ns: 0, wall_s };
    let mut h = Harness::new(disk, clock, |now, out| Shard::open(cfg(), now, out));
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Ready, "{:?}", h.action_log());
    h
}

/// Sends a request that is answered at once. Completes no I/O.
fn now(h: &mut H, op: Op) -> Response {
    h.request(1, 7, op);
    let mut replies = h.take_replies();
    assert_eq!(replies.len(), 1, "{replies:?}");
    replies.remove(0).2
}

/// Sends a request and completes I/O until nothing is left to do.
fn run(h: &mut H, op: Op) -> Response {
    h.request(1, 7, op);
    h.run_until_idle();
    let mut replies = h.take_replies();
    assert_eq!(replies.len(), 1, "{replies:?}");
    replies.remove(0).2
}

fn put(class: Class, key: &str, value: &[u8], ttl_s: u32) -> Op {
    Op::Put {
        class,
        key: key.as_bytes().to_vec(),
        value: value.to_vec(),
        ttl_s,
    }
}

fn get(class: Class, key: &str) -> Op {
    Op::Get {
        class,
        key: key.as_bytes().to_vec(),
    }
}

fn check(h: &H) {
    assert_eq!(h.machine.check_invariants(&h.disk), Ok(()));
    assert_eq!(h.machine.check_quick(&h.disk), Ok(()));
    check_levels(h);
}

/// The cache segments that are written: sealed, without an image.
fn written(h: &H) -> Vec<SegId> {
    let segs = h.machine.segtab();
    let ids = segs.ssd_ids_in_use().into_iter();
    ids.filter(|&s| {
        let m = segs.meta(s).expect("in use");
        matches!(m.stream, Stream::C(_)) && m.state == SegState::Sealed && m.image.is_none()
    })
    .collect()
}

fn put_durable(h: &mut H, keys: std::ops::Range<u32>) {
    for i in keys {
        let value = [i as u8; 3_000];
        let op = put(Class::Durable, &format!("dur-{i}"), &value, 0);
        assert_eq!(run(h, op), Response::Ok);
    }
}

fn assert_durable(h: &mut H, n: u32) {
    for i in 0..n {
        let got = run(h, get(Class::Durable, &format!("dur-{i}")));
        assert_eq!(got, Response::Value(vec![i as u8; 3_000]));
    }
}

/// A crash that loses every write not synced.
const LOSE_ALL: CrashProfile = CrashProfile {
    lose_pct: 100,
    torn_pct: 0,
    holes_pct: 0,
};
/// A crash that loses nothing.
const KEEP_ALL: CrashProfile = CrashProfile {
    lose_pct: 0,
    torn_pct: 0,
    holes_pct: 0,
};

/// Acceptance 4: every C segment was taken above `RESERVE_CACHE`.
fn check_levels(h: &H) {
    let segs = h.machine.segtab();
    let in_use = segs.ssd_ids_in_use();
    assert_eq!(in_use.len() as u32 + segs.ssd_free(), segs.ssd_segs());
    for seg in in_use {
        let m = segs.meta(seg).expect("in use");
        if matches!(m.stream, Stream::C(_)) {
            assert!(m.free_at_alloc > RESERVE_CACHE, "{} free", m.free_at_alloc);
            assert_eq!(m.reserve_at_alloc, RESERVE_CACHE);
        }
    }
}

fn cache_value(i: u32) -> Vec<u8> {
    let mut v = vec![i as u8; VAL_MAX];
    v[..4].copy_from_slice(&i.to_le_bytes());
    v
}

/// Times to live of six streams. The time a record spends in RAM leaves C0 for the second.
fn ttl_of(i: u32) -> u32 {
    [0, 1_500, 3_600, 10_000, 40_000, 200_000][(i % 6) as usize]
}

/// Stores cache record `i` and reads it, so that it goes to the SSD later.
fn put_cache(h: &mut H, i: u32) {
    let key = format!("c-{i}");
    let op = put(Class::Cache, &key, &cache_value(i), ttl_of(i));
    assert_eq!(run(h, op), Response::Ok);
    assert_eq!(
        now(h, get(Class::Cache, &key)),
        Response::Value(cache_value(i))
    );
}

/// Reads cache record `i`. True when it is still there.
fn get_cache(h: &mut H, i: u32) -> bool {
    match run(h, get(Class::Cache, &format!("c-{i}"))) {
        Response::NotFound => false,
        got => {
            assert_eq!(got, Response::Value(cache_value(i)));
            true
        }
    }
}

// Acceptance 4, with 1, 2 and 5 on a simulated disk: the free segments never run out,
// no durable PUT is refused, and what is still found is right.
#[test]
fn ten_times_the_ssd_in_cache_data() {
    for ssd_segs in [24, 64] {
        let mut h = open(new_disk(ssd_segs), START_S);
        let capacity = u64::from(ssd_segs) * u64::from(SEG_SIZE);
        let (mut n, mut durable, mut found, mut fewest) = (0, 0, 0, ssd_segs);
        while h.machine.stats().ssd_bytes_c < 10 * capacity {
            let i = n;
            n += 1;
            assert!(n < 200_000, "{:?}", h.machine.stats());
            put_cache(&mut h, i);
            fewest = fewest.min(h.machine.segtab().ssd_free());
            // Some of what has gone to the SSD is read again.
            if i % 3 == 0 && i > 3_500 {
                found += u32::from(get_cache(&mut h, i - 3_500));
            }
            if i % 500 == 0 {
                put_durable(&mut h, durable..durable + 1);
                durable += 1;
                h.clock.wall_s += 100;
                if i % 10_000 == 0 {
                    h.clock.wall_s += 5_000;
                }
                check(&h);
            }
        }
        check(&h);
        let s = h.machine.stats().clone();
        assert_eq!((s.full_ssd, s.err_corrupt, s.err_read), (0, 0, 0));
        // A store of 24 segments is always short: few live long enough to expire.
        assert!(s.cseg_freed_evicted > 0, "{s:?}");
        assert!(s.cseg_freed_expired > 0 || ssd_segs == 24, "{s:?}");
        assert!(s.cseg_reinsert_bytes > 0 && found > 0, "{s:?}");
        let most = s.cseg_freed_evicted * u64::from(SEG_SIZE) / 4;
        assert!(s.cseg_reinsert_bytes <= most, "{s:?}");
        // D0 needs one or two of the segments; the cache streams take none below.
        assert!(fewest >= RESERVE_CACHE - 1, "{fewest} free");
        // Eviction keeps up: what is short of LOW_WATER (30) is not written yet, or open.
        let c = written(&h).len();
        assert!(h.machine.segtab().ssd_free() > 30 || c == 0, "{c} written");
        for i in n - 6_000..n {
            get_cache(&mut h, i);
        }
        assert_durable(&mut h, durable);
        check(&h);
    }
}

// A crash at every stage of an eviction that copies: before its `Read` is done, during
// the walk, after the `Trim`. The durable keys are all there, the cache is gone, and the
// store evicts again.
#[test]
fn a_crash_in_the_middle_of_an_eviction_leaves_a_sound_store() {
    for (n, profile) in [LOSE_ALL, KEEP_ALL].iter().enumerate() {
        for ticks in 0..=3 {
            let mut h = open(new_disk(24), START_S);
            put_durable(&mut h, 0..DURABLE);
            let mut i = 0;
            // The store is always short of space: a segment is evicted once it is written.
            while !evicting(&h) {
                assert!(i < 20_000, "no eviction: {:?}", h.machine.stats());
                let key = format!("c-{i}");
                let op = put(Class::Cache, &key, &cache_value(i), 0);
                assert_eq!(now(&mut h, op), Response::Ok);
                assert!(get_is(&mut h, &key, i));
                while !evicting(&h) && h.step() {}
                i += 1;
            }
            for _ in 0..ticks {
                assert!(h.step());
            }
            check(&h);
            let disk = h.crash(&mut Rng::new(n as u64), profile);
            let mut h = open(disk, START_S);
            check(&h);
            assert_eq!(written(&h), []);
            assert_durable(&mut h, DURABLE);
            assert!(!get_cache(&mut h, 0));
            for i in 0..5_000 {
                put_cache(&mut h, i);
            }
            let s = h.machine.stats();
            assert!(s.cseg_freed_evicted > 0 && s.full_ssd == 0, "{s:?}");
            assert_eq!(s.read_retries, 0);
            check(&h);
            assert_durable(&mut h, DURABLE);
        }
    }
}

fn get_is(h: &mut H, key: &str, i: u32) -> bool {
    now(h, get(Class::Cache, key)) == Response::Value(cache_value(i))
}

/// True once a segment is being read to be evicted.
fn evicting(h: &H) -> bool {
    h.machine.stats().ssd_reads_bg > 0
}

fn overwrite_fitting_cache(ram_only: bool, zipf: bool) {
    const KEYS: usize = 4096;
    const WRITES: u32 = 100_000;
    let mut config = cfg();
    config.ram_only = ram_only;
    config.nbuckets = 1024;
    let disk = if ram_only {
        SimDisk::new(0)
    } else {
        new_disk_with_buckets(64, config.nbuckets)
    };
    let clock = Clock {
        mono_ns: 0,
        wall_s: START_S,
    };
    let mut h = Harness::new(disk, clock, |now, out| Shard::open(config, now, out));
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Ready);

    let keys: Vec<_> = (0..KEYS).map(|i| format!("cache-{i:04}")).collect();
    let mut expected = vec![0u32; KEYS];
    let mut value = [0; 1024];
    for key in &keys {
        assert_eq!(now(&mut h, put(Class::Cache, key, &value, 0)), Response::Ok);
    }
    let mut weight = 0.0;
    let ranks: Vec<_> = (1..=KEYS)
        .map(|rank| {
            weight += (rank as f64).powf(-0.99);
            weight
        })
        .collect();
    let mut rng = Rng::new(916);
    for version in 1..=WRITES {
        let key = if zipf {
            let uniform = (rng.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
            ranks.partition_point(|&end| end <= uniform * weight)
        } else {
            rng.below(KEYS as u64) as usize
        };
        value[..4].copy_from_slice(&version.to_le_bytes());
        assert_eq!(
            now(&mut h, put(Class::Cache, &keys[key], &value, 0)),
            Response::Ok,
            "PUT {version}, key {key}"
        );
        expected[key] = version;
    }

    let segs = h.machine.segtab();
    assert!(segs
        .ram_ids_in_use()
        .into_iter()
        .any(|seg| { segs.meta(seg).expect("RAM segment").seg_seq > u64::from(RAM_SEGS_MIN_SSD) }));
    check(&h);
    for (key, version) in keys.iter().zip(expected) {
        value[..4].copy_from_slice(&version.to_le_bytes());
        assert_eq!(
            now(&mut h, get(Class::Cache, key)),
            Response::Value(value.to_vec()),
            "ram_only={ram_only}, zipf={zipf}, key={key}"
        );
    }
}

#[test]
fn fitting_cache_survives_uniform_overwrites() {
    for ram_only in [true, false] {
        overwrite_fitting_cache(ram_only, false);
    }
}

#[test]
fn fitting_cache_survives_zipf_overwrites() {
    for ram_only in [true, false] {
        overwrite_fitting_cache(ram_only, true);
    }
}
