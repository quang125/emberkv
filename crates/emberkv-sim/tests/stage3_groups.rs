//! T-3.6: both groups run together; the cache group is empty after a crash.

use emberkv_core::api::{Action, IoBuf, Op, Phase, Response, ShardConfig};
use emberkv_core::consts::{
    CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD, SEG_BASE, SEG_SIZE,
};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{format, FormatConfig};
use emberkv_core::types::{Class, Stream, Time};
use emberkv_hash::{key_hash, KeyHash};
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::{CrashProfile, SimDisk};
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;

const SSD_SEGS: u32 = 40;
const STORE_ID: [u8; 16] = *b"0123456789abcdef";
const HASH_SEED: u64 = 0xFEED;
/// One bucket: two keys of the same tag then share bucket and tag.
const NBUCKETS: u32 = 1;
const LOSE_ALL: CrashProfile = CrashProfile {
    lose_pct: 100,
    torn_pct: 0,
    holes_pct: 0,
};

type H = Harness<Shard>;

fn cfg() -> ShardConfig {
    ShardConfig {
        shard_id: 0,
        nshards: 1,
        ram_only: false,
        ram_segs: RAM_SEGS_MIN_SSD,
        nbuckets: NBUCKETS,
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
        nbuckets: NBUCKETS,
    };
    let now = Time {
        mono_ns: 0,
        wall_s: 1000,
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
                let token = disk.submit_write(offset, buf.as_slice()).expect("valid");
                disk.complete_write(token);
            }
            Action::Sync { .. } => {
                let token = disk.submit_sync();
                disk.complete_sync(token);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    disk
}

/// Completes all I/O, with the quick check after each and the full one at the end.
fn drain(h: &mut H) {
    while h.step() {
        assert_eq!(h.machine.check_quick(&h.disk), Ok(()));
    }
    assert_eq!(h.machine.check_invariants(&h.disk), Ok(()));
}

/// Opens the store and waits for `Ready`.
fn open(disk: SimDisk) -> H {
    let mut h = Harness::new(
        disk,
        Clock {
            mono_ns: 0,
            wall_s: 1000,
        },
        |now, out| Shard::open(cfg(), now, out),
    );
    while h.machine.phase() == Phase::Booting {
        assert!(h.step(), "stuck: {:?}", h.action_log());
    }
    assert_eq!(h.machine.phase(), Phase::Ready);
    drain(&mut h);
    h
}

fn put(class: Class, key: &[u8], value: &[u8]) -> Op {
    Op::Put {
        class,
        key: key.to_vec(),
        value: value.to_vec(),
        ttl_s: 0,
    }
}

fn get(class: Class, key: &[u8]) -> Op {
    Op::Get {
        class,
        key: key.to_vec(),
    }
}

fn del(class: Class, key: &[u8]) -> Op {
    Op::Delete {
        class,
        key: key.to_vec(),
    }
}

/// Runs `op` to its end and returns its reply.
fn run(h: &mut H, op: Op) -> Response {
    h.request(1, 7, op);
    drain(h);
    let mut replies = h.take_replies();
    assert_eq!(replies.len(), 1, "{replies:?}");
    replies.remove(0).2
}

#[track_caller]
fn assert_value(h: &mut H, class: Class, key: &[u8], value: &[u8]) {
    let resp = run(h, get(class, key));
    assert_eq!(resp, Response::Value(value.to_vec()), "{class:?} {key:?}");
}

#[track_caller]
fn assert_absent(h: &mut H, class: Class, key: &[u8]) {
    assert_eq!(
        run(h, get(class, key)),
        Response::NotFound,
        "{class:?} {key:?}"
    );
}

fn tag_and_bucket(class: Class, key: &[u8]) -> (u16, u32) {
    let h = KeyHash(key_hash(HASH_SEED, class.code(), key));
    (h.tag(), h.bucket(NBUCKETS))
}

/// A key of the cache group that has the bucket and the tag of `durable`'s key in the
/// durable group.
fn colliding_cache_key(durable: &[u8]) -> Vec<u8> {
    let want = tag_and_bucket(Class::Durable, durable);
    (0u32..)
        .map(|n| format!("cache-{n}").into_bytes())
        .find(|k| tag_and_bucket(Class::Cache, k) == want)
        .expect("a 16-bit tag collides within a few hundred thousand keys")
}

/// Value of a PUT: its key, the group and a counter.
fn value_of(class: Class, key: &[u8], n: u32) -> Vec<u8> {
    format!("{class:?}/{}/{n}", String::from_utf8_lossy(key)).into_bytes()
}

// Acceptance 1: writes of both groups, a crash, a reopening: every cache key is
// NOT_FOUND, every confirmed durable key is as it was; no cache cell and no RAM_NEW or
// RAM_HOT segment is left.
#[test]
fn a_crash_empties_the_cache_group_and_keeps_the_confirmed_durable_one() {
    let mut h = open(new_disk());
    let keys: Vec<Vec<u8>> = (0..12)
        .map(|i| format!("key-{i:02}").into_bytes())
        .collect();
    for (n, key) in keys.iter().enumerate() {
        for class in [Class::Durable, Class::Cache] {
            let v = value_of(class, key, n as u32);
            assert_eq!(run(&mut h, put(class, key, &v)), Response::Ok);
        }
    }
    // Overwrites and deletes in both groups.
    let v = value_of(Class::Durable, &keys[0], 99);
    assert_eq!(run(&mut h, put(Class::Durable, &keys[0], &v)), Response::Ok);
    assert_eq!(run(&mut h, del(Class::Durable, &keys[1])), Response::Ok);
    assert_eq!(run(&mut h, del(Class::Cache, &keys[2])), Response::Ok);
    // Before the crash the cache group answers.
    assert_value(
        &mut h,
        Class::Cache,
        &keys[3],
        &value_of(Class::Cache, &keys[3], 3),
    );

    let mut h = open(h.crash(&mut Rng::new(1), &LOSE_ALL));

    for key in &keys {
        assert_absent(&mut h, Class::Cache, key);
    }
    assert_value(&mut h, Class::Durable, &keys[0], &v);
    assert_absent(&mut h, Class::Durable, &keys[1]);
    for (n, key) in keys.iter().enumerate().skip(2) {
        assert_value(
            &mut h,
            Class::Durable,
            key,
            &value_of(Class::Durable, key, n as u32),
        );
    }
    // No `RamNew` or `RamHot` segment is allocated: the images of the D0 log are kept
    // with their SSD segments, and the RAM table is empty. The GETs above made none.
    assert_eq!(h.machine.segtab().ram_ids_in_use(), vec![]);
    // The first cache PUT after the reopening opens a `RamNew` segment by itself.
    assert_eq!(
        run(&mut h, put(Class::Cache, &keys[5], b"again")),
        Response::Ok
    );
    let in_ram = h.machine.segtab().ram_ids_in_use();
    assert_eq!(in_ram.len(), 1);
    let stream = h.machine.segtab().meta(in_ram[0]).expect("in use").stream;
    assert_eq!(stream, Stream::RamNew);
}

// Acceptance 2: a cache key and a durable key with the same bucket and tag. A command
// of one group never takes away the cell of the other.
#[test]
fn colliding_keys_of_the_two_groups_leave_each_others_cells() {
    let dk: &[u8] = b"durable-key";
    let ck = colliding_cache_key(dk);
    assert_eq!(
        tag_and_bucket(Class::Durable, dk),
        tag_and_bucket(Class::Cache, &ck)
    );
    let (dv, cv) = (b"durable-value".as_slice(), b"cache-value".as_slice());
    let mut h = open(new_disk());
    assert_eq!(run(&mut h, put(Class::Durable, dk, dv)), Response::Ok);
    assert_eq!(run(&mut h, put(Class::Cache, &ck, cv)), Response::Ok);
    assert_value(&mut h, Class::Durable, dk, dv);
    assert_value(&mut h, Class::Cache, &ck, cv);

    // The cache key is overwritten and deleted: the durable cell stays.
    assert_eq!(
        run(&mut h, put(Class::Cache, &ck, b"cache-2")),
        Response::Ok
    );
    assert_value(&mut h, Class::Durable, dk, dv);
    assert_eq!(run(&mut h, del(Class::Cache, &ck)), Response::Ok);
    assert_absent(&mut h, Class::Cache, &ck);
    assert_value(&mut h, Class::Durable, dk, dv);

    // And the other way round: a durable overwrite and delete leave the cache cell.
    assert_eq!(run(&mut h, put(Class::Cache, &ck, cv)), Response::Ok);
    assert_eq!(
        run(&mut h, put(Class::Durable, dk, b"durable-2")),
        Response::Ok
    );
    assert_value(&mut h, Class::Cache, &ck, cv);
    assert_eq!(run(&mut h, del(Class::Durable, dk)), Response::Ok);
    assert_absent(&mut h, Class::Durable, dk);
    assert_value(&mut h, Class::Cache, &ck, cv);
    assert_eq!(h.machine.check_invariants(&h.disk), Ok(()));

    // After a crash: the durable key as it was confirmed, the cache key gone.
    assert_eq!(run(&mut h, put(Class::Durable, dk, dv)), Response::Ok);
    let mut h = open(h.crash(&mut Rng::new(2), &LOSE_ALL));
    assert_value(&mut h, Class::Durable, dk, dv);
    assert_absent(&mut h, Class::Cache, &ck);
}

// Acceptance 3: cache commands never wait for a durable commit, whatever their key.
#[test]
fn cache_commands_do_not_wait_for_a_durable_commit() {
    let dk: &[u8] = b"shared-key";
    let ck = colliding_cache_key(dk);
    let mut h = open(new_disk());
    // A durable PUT whose commit is in flight: no I/O completes from here on.
    h.request(1, 1, put(Class::Durable, dk, b"durable-value"));
    assert!(h.take_replies().is_empty(), "the commit has not completed");

    // A durable GET of the same key waits for the commit, which shows that the key is held.
    h.request(2, 1, get(Class::Durable, dk));
    assert!(
        h.take_replies().is_empty(),
        "a durable GET waits for the key"
    );

    // Cache commands on the same key string, on a colliding key and on other keys are
    // answered at once, in order, with no I/O completed in between.
    let mut want = Vec::new();
    let mut req = 10u32;
    for i in 0..200u32 {
        let key: &[u8] = match i % 3 {
            0 => dk,
            1 => &ck,
            _ => b"other-cache-key",
        };
        let v = value_of(Class::Cache, key, i);
        for (op, resp) in [
            (put(Class::Cache, key, &v), Response::Ok),
            (get(Class::Cache, key), Response::Value(v.clone())),
        ] {
            h.request(3, req, op);
            want.push((3, req, resp));
            req += 1;
            let got = h.take_replies();
            assert_eq!(got.len(), 1, "cache command {req} waited: {got:?}");
            assert_eq!(got[0], *want.last().expect("pushed"));
        }
    }
    h.request(3, req, del(Class::Cache, dk));
    assert_eq!(h.take_replies(), vec![(3, req, Response::Ok)]);
    // The durable commands are still waiting.
    assert!(h.take_replies().is_empty());

    // The commit completes: the durable PUT, then the GET queued behind its key, answer.
    drain(&mut h);
    let replies = h.take_replies();
    assert_eq!(
        replies,
        vec![
            (1, 1, Response::Ok),
            (2, 1, Response::Value(b"durable-value".to_vec())),
        ]
    );
    assert_eq!(h.machine.check_invariants(&h.disk), Ok(()));
}
