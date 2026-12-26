//! T-5.3: expired cache segments on a simulated disk: freed, trimmed, used again by a
//! cache stream and by D0, and a crash in the middle of it.

use emberkv_core::api::{Action, IoBuf, Op, Phase, Response, ShardConfig};
use emberkv_core::consts::{
    CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD, SEG_BASE, SEG_SIZE,
    TICK_BUDGET, VAL_MAX,
};
use emberkv_core::segtab::{ssd_offset, SegState};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{format, FormatConfig};
use emberkv_core::types::{Class, SegId, Stream, Time};
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::{CrashProfile, SimDisk};
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;

const SSD_SEGS: u32 = 64;
const STORE_ID: [u8; 16] = *b"stage5-expire-01";
const HASH_SEED: u64 = 0x5E5E;
/// Store time when a store is opened.
const START_S: u32 = 1_000;
/// TTL of the records that reach the SSD: stream C0.
const TTL_S: u32 = 1_000;
/// Value length of those records: about 1 000 of them fill a segment.
const SMALL: usize = 1_000;
/// How many are written: a segment and a bit.
const HOT: u32 = 1_100;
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

fn new_disk() -> SimDisk {
    let mut disk = SimDisk::new(SEG_BASE + u64::from(SSD_SEGS) * u64::from(SEG_SIZE));
    let store = FormatConfig {
        shard_id: 0,
        nshards: 1,
        ssd_segs: SSD_SEGS,
        nbuckets: 256,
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

/// An event that changes nothing by itself, and the tick after it.
fn nudge(h: &mut H) {
    assert!(matches!(now(h, Op::Stats), Response::Stats(_)));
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

fn small_value(i: u32, round: u8) -> Vec<u8> {
    let mut v = vec![round; SMALL];
    v[..4].copy_from_slice(&i.to_le_bytes());
    v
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

/// Stores `HOT` cache records with a TTL, reads each once, then writes records without
/// one until the first ones have filled a segment of C0 that is written. Returns it.
fn one_written_segment(h: &mut H, round: u8) -> SegId {
    for i in 0..HOT {
        let key = format!("hot-{i}");
        let op = put(Class::Cache, &key, &small_value(i, round), TTL_S);
        assert_eq!(now(h, op), Response::Ok);
        let got = now(h, get(Class::Cache, &key));
        assert_eq!(got, Response::Value(small_value(i, round)));
    }
    for i in 0..10_000 {
        if let Some(&seg) = written(h).first() {
            h.run_until_idle();
            check(h);
            assert_eq!(written(h), [seg]);
            return seg;
        }
        let op = put(Class::Cache, &format!("cold-{round}-{i}"), &[1; VAL_MAX], 0);
        assert_eq!(run(h, op), Response::Ok);
    }
    panic!("no cache segment: {:?}", h.machine.stats());
}

/// How often the log holds the `Trim` of the whole of `seg`, and nothing else for it.
fn trims(h: &H, seg: SegId) -> usize {
    let offset = ssd_offset(seg, 0);
    let trim = format!("Trim {{ offset: {offset}, len: {SEG_SIZE} }}");
    h.action_log().iter().filter(|a| **a == trim).count()
}

fn reads_of(h: &H, seg: SegId) -> usize {
    let offset = ssd_offset(seg, 0);
    let read = format!("offset: {offset}, len: {SEG_SIZE}");
    let log = h.action_log().iter();
    log.filter(|a| a.starts_with("Read") && a.contains(&read))
        .count()
}

// Acceptance 1, 4 and 5 on a simulated disk.
#[test]
fn an_expired_segment_is_freed_and_its_place_used_again() {
    let mut h = open(new_disk(), START_S);
    put_durable(&mut h, 0..DURABLE);
    let seg = one_written_segment(&mut h, 1);
    let rec_total = h.machine.segtab().meta(seg).expect("in use").rec_total;
    assert!(rec_total > 3 * TICK_BUDGET, "{rec_total} records");
    let got = run(&mut h, get(Class::Cache, "hot-3"));
    assert_eq!(got, Response::Value(small_value(3, 1)));
    let before = h.machine.stats().clone();
    assert_eq!((before.ssd_reads_bg, before.hit_ssd_cache), (0, 1));

    // The next event after the expiry is enough, whatever it is.
    h.clock.wall_s += TTL_S;
    let opened = h.clock.mono_ns;
    nudge(&mut h);
    assert_eq!((reads_of(&h, seg), trims(&h, seg)), (1, 0));
    assert!(h.machine.segtab().meta(seg).is_some(), "still being read");
    h.run_until_idle();
    assert_eq!((reads_of(&h, seg), trims(&h, seg)), (1, 1));
    assert!(h.machine.segtab().meta(seg).is_none());
    check(&h);
    let s = h.machine.stats().clone();
    assert_eq!((s.cseg_freed_expired, s.segs_freed), (1, 1));
    assert_eq!((s.ssd_reads_bg, s.read_retries), (1, 0));
    assert_eq!(s.ssd_bytes_c, before.ssd_bytes_c);
    assert!(h.clock.mono_ns > opened, "several ticks, woken by WakeAt");
    let zeros = h.disk.read(ssd_offset(seg, 0), SEG_SIZE);
    assert!(zeros.iter().all(|&b| b == 0));

    // Both kinds of stream write there again. What is left in the open buffer of a
    // round goes to the disk with the next one.
    for round in 2..=3 {
        let written = one_written_segment(&mut h, round);
        for i in [0, 3, 500] {
            let got = run(&mut h, get(Class::Cache, &format!("hot-{i}")));
            assert_eq!(got, Response::Value(small_value(i, round)));
        }
        h.clock.wall_s += TTL_S;
        nudge(&mut h);
        h.run_until_idle();
        assert!(h.machine.segtab().meta(written).is_none());
        check(&h);
    }
    assert_eq!((reads_of(&h, seg), trims(&h, seg)), (2, 2));
    assert_eq!(h.machine.stats().cseg_freed_expired, 3);
    let taken = |h: &H| {
        let meta = h.machine.segtab().meta(seg);
        meta.is_some_and(|m| m.stream == Stream::D0 && m.fill > 0)
    };
    let mut n = DURABLE;
    while !taken(&h) {
        assert!(n < 5_000, "D0 does not take the segment");
        put_durable(&mut h, n..n + 1);
        n += 1;
    }
    put_durable(&mut h, n..n + 3);
    check(&h);
    let mut h = open(h.crash(&mut Rng::new(5), &LOSE_ALL), START_S + 3 * TTL_S);
    check(&h);
    assert_durable(&mut h, n + 3);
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

// A crash at every stage of a reclaim: before its `Read` is done, halfway through the
// walk, and after the `Trim`. The durable keys are all there, the cache is gone, and
// the place is used and reclaimed again.
#[test]
fn a_crash_in_the_middle_of_a_reclaim_leaves_a_sound_store() {
    for (n, profile) in [LOSE_ALL, KEEP_ALL].iter().enumerate() {
        for ticks in 0..=5 {
            let mut h = open(new_disk(), START_S);
            put_durable(&mut h, 0..DURABLE);
            let seg = one_written_segment(&mut h, 1);
            h.clock.wall_s += TTL_S;
            nudge(&mut h);
            if ticks > 0 {
                assert!(h.step(), "the read, and the first part of the walk");
            }
            for _ in 1..ticks {
                nudge(&mut h);
            }
            check(&h);
            let free = h.machine.segtab().meta(seg).is_none();
            assert_eq!(free, ticks >= 4, "after {ticks} ticks");
            assert_eq!(trims(&h, seg), usize::from(free));

            let disk = h.crash(&mut Rng::new(n as u64), profile);
            let mut h = open(disk, START_S + TTL_S);
            check(&h);
            assert_eq!(written(&h), []);
            assert_durable(&mut h, DURABLE);
            for i in 0..HOT {
                let got = run(&mut h, get(Class::Cache, &format!("hot-{i}")));
                assert_eq!(got, Response::NotFound);
            }
            let again = one_written_segment(&mut h, 2);
            h.clock.wall_s += TTL_S;
            nudge(&mut h);
            h.run_until_idle();
            assert!(h.machine.segtab().meta(again).is_none());
            assert_eq!(h.machine.stats().cseg_freed_expired, 1);
            assert_eq!(h.machine.stats().read_retries, 0);
            check(&h);
            assert_durable(&mut h, DURABLE);
        }
    }
}
