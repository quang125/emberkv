//! T-2.6: the multi-event tests of T-2.4 (PUT, GET, DELETE, TTL, limits,
//! shutdown), driven through `Harness` and the public API only. Tests that read
//! the index, the segment table or the locks stay in `emberkv-core`.

use emberkv_buf::{AlignedBuf, ALIGN};
use emberkv_core::api::{Action, DiskView, Event, IoError, IoId, Op, Phase, Response, ShardConfig};
use emberkv_core::consts::{
    BLOCK, CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, KEY_MAX, RAM_SEGS_MIN,
    SEG_BASE, SEG_SIZE, VAL_MAX,
};
use emberkv_core::ops::key_hash_of;
use emberkv_core::shard::Shard;
use emberkv_core::types::{Class, Time};
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::SimDisk;
use emberkv_sim::harness::Harness;

/// Connection of the requests of these tests.
const CONN: u64 = 3;
/// Hash seed of the test shards.
const SEED: u64 = 0x5EED;

fn cfg() -> ShardConfig {
    ShardConfig {
        shard_id: 0,
        ram_segs: RAM_SEGS_MIN,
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

/// A shard under the harness at wall time 1000, with a request counter.
struct Drive {
    h: Harness<Shard>,
    next_req: u32,
}

impl Drive {
    fn new() -> Drive {
        Drive::with(cfg())
    }

    fn with(config: ShardConfig) -> Drive {
        let clock = Clock {
            mono_ns: 0,
            wall_s: 1000,
        };
        let disk = SimDisk::new(SEG_BASE + u64::from(BLOCK));
        let h = Harness::new(disk, clock, move |now: Time, out: &mut Vec<Action>| {
            Shard::open(config, now, out)
        });
        assert_eq!(h.machine.phase(), Phase::Ready);
        Drive { h, next_req: 1 }
    }

    fn at(&mut self, wall_s: u32) {
        self.h.clock.wall_s = wall_s;
    }

    /// One request, exactly one reply, to this request.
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

    fn del(&mut self, key: &[u8]) -> Response {
        self.req(Op::Delete {
            class: Class::Cache,
            key: key.to_vec(),
        })
    }

    /// Both structural checks.
    fn check(&self) {
        let disk: &dyn DiskView = &self.h.disk;
        assert_eq!(self.h.machine.check_quick(disk), Ok(()), "quick");
        assert_eq!(self.h.machine.check_invariants(disk), Ok(()), "full");
    }
}

fn durable(op: fn(Vec<u8>) -> Op, key: &[u8]) -> Op {
    op(key.to_vec())
}

fn durable_get(key: Vec<u8>) -> Op {
    Op::Get {
        class: Class::Durable,
        key,
    }
}

/// Two keys of the same bucket and tag with the test seed.
fn colliding_pair(nbuckets: u32) -> (Vec<u8>, Vec<u8>) {
    let mut seen = std::collections::BTreeMap::new();
    for i in 0u32.. {
        let key = format!("key-{i}").into_bytes();
        let h = key_hash_of(SEED, Class::Cache, &key);
        if let Some(first) = seen.insert((h.bucket(nbuckets), h.tag()), key.clone()) {
            return (first, key);
        }
    }
    unreachable!("the key space is not exhausted")
}

// T-2.4 acceptance 1.
#[test]
fn put_then_get_returns_the_value_and_a_second_put_wins() {
    let mut d = Drive::new();
    assert_eq!(d.put(b"alpha", b"one", 0), Response::Ok);
    assert_eq!(d.get(b"alpha"), Response::Value(b"one".to_vec()));
    assert_eq!(d.put(b"alpha", b"two!", 0), Response::Ok);
    assert_eq!(d.get(b"alpha"), Response::Value(b"two!".to_vec()));
    assert_eq!(d.h.machine.stats().put_cache, 2);
    d.check();
}

#[test]
fn get_of_a_missing_key_is_not_found() {
    let mut d = Drive::new();
    assert_eq!(d.get(b"nothing"), Response::NotFound);
    assert_eq!(d.put(b"alpha", b"one", 0), Response::Ok);
    assert_eq!(d.get(b"alph"), Response::NotFound);
    assert_eq!(d.get(b"alphaa"), Response::NotFound);
    d.check();
}

// T-2.4 acceptance 2.
#[test]
fn delete_removes_the_key_and_a_missing_key_is_ok() {
    let mut d = Drive::new();
    assert_eq!(d.del(b"ghost"), Response::Ok);
    assert_eq!(d.put(b"alpha", b"one", 0), Response::Ok);
    assert_eq!(d.put(b"beta", b"two", 0), Response::Ok);
    assert_eq!(d.del(b"alpha"), Response::Ok);
    assert_eq!(d.get(b"alpha"), Response::NotFound);
    assert_eq!(d.get(b"beta"), Response::Value(b"two".to_vec()));
    assert_eq!(d.del(b"alpha"), Response::Ok);
    assert_eq!(d.h.machine.stats().delete_cache, 3);
    d.check();
}

// T-2.4 acceptance 3: the record lives for `ttl_s` seconds of store time.
#[test]
fn ttl_expires_at_put_time_plus_ttl() {
    let mut d = Drive::new();
    assert_eq!(d.put(b"k", b"v", 10), Response::Ok);
    d.at(1009);
    assert_eq!(d.get(b"k"), Response::Value(b"v".to_vec()));
    d.at(1010);
    assert_eq!(d.get(b"k"), Response::NotFound);
    assert_eq!(d.get(b"k"), Response::NotFound);
    let s = d.h.machine.stats();
    assert_eq!((s.hit_ram_cache, s.miss_cache), (1, 2));
    d.check();
}

#[test]
fn ttl_zero_never_expires() {
    let mut d = Drive::new();
    assert_eq!(d.put(b"k", b"v", 0), Response::Ok);
    d.at(u32::MAX);
    assert_eq!(d.get(b"k"), Response::Value(b"v".to_vec()));
}

#[test]
fn a_ttl_that_overflows_the_clock_saturates() {
    let mut d = Drive::new();
    d.at(u32::MAX - 5);
    assert_eq!(d.put(b"k", b"v", 10), Response::Ok);
    d.at(u32::MAX);
    assert_eq!(d.get(b"k"), Response::NotFound, "expire_at is u32::MAX");
    d.check();
}

// T-2.4 acceptance 4: two keys with the same bucket and tag stay apart.
#[test]
fn same_bucket_same_tag_keys_stay_apart() {
    let (a, b) = colliding_pair(cfg().nbuckets);
    assert_ne!(a, b);
    let mut d = Drive::new();
    assert_eq!(d.put(&a, b"value-a", 0), Response::Ok);
    assert_eq!(d.get(&b), Response::NotFound);
    assert_eq!(d.del(&b), Response::Ok);
    assert_eq!(d.get(&a), Response::Value(b"value-a".to_vec()));
    assert_eq!(d.put(&b, b"value-b", 0), Response::Ok);
    assert_eq!(d.get(&a), Response::Value(b"value-a".to_vec()));
    assert_eq!(d.get(&b), Response::Value(b"value-b".to_vec()));
    assert_eq!(d.put(&a, b"value-a2", 0), Response::Ok);
    assert_eq!(d.get(&b), Response::Value(b"value-b".to_vec()));
    assert_eq!(d.get(&a), Response::Value(b"value-a2".to_vec()));
    assert_eq!(d.put(&b, b"value-b2", 0), Response::Ok);
    assert_eq!(d.get(&a), Response::Value(b"value-a2".to_vec()));
    assert_eq!(d.get(&b), Response::Value(b"value-b2".to_vec()));
    d.check();
    assert_eq!(d.del(&a), Response::Ok);
    assert_eq!(d.get(&a), Response::NotFound);
    assert_eq!(d.get(&b), Response::Value(b"value-b2".to_vec()));
    d.check();
}

// T-2.4 acceptance 5.
#[test]
fn durable_commands_are_refused_and_leave_the_cache_key_alone() {
    let mut d = Drive::new();
    assert_eq!(d.put(b"shared", b"cache", 0), Response::Ok);
    let before = d.h.machine.stats().clone();
    assert_eq!(
        d.req(Op::Put {
            class: Class::Durable,
            key: b"shared".to_vec(),
            value: b"durable".to_vec(),
            ttl_s: 0,
        }),
        Response::ErrBadRequest
    );
    assert_eq!(
        d.req(durable(durable_get, b"shared")),
        Response::ErrBadRequest
    );
    assert_eq!(
        d.req(Op::Delete {
            class: Class::Durable,
            key: b"shared".to_vec(),
        }),
        Response::ErrBadRequest
    );
    assert_eq!(
        d.h.machine.stats(),
        &before,
        "refused commands count nothing"
    );
    assert_eq!(d.get(b"shared"), Response::Value(b"cache".to_vec()));
    d.check();
}

// T-2.4 acceptance 6.
#[test]
fn length_limits() {
    let mut d = Drive::new();
    let long_key = vec![b'k'; KEY_MAX + 1];
    let max_key = vec![b'k'; KEY_MAX];
    for op in [
        Op::Get {
            class: Class::Cache,
            key: Vec::new(),
        },
        Op::Delete {
            class: Class::Cache,
            key: Vec::new(),
        },
        Op::Put {
            class: Class::Cache,
            key: Vec::new(),
            value: b"v".to_vec(),
            ttl_s: 0,
        },
    ] {
        assert_eq!(d.req(op), Response::ErrBadRequest);
    }
    assert_eq!(d.get(&long_key), Response::ErrTooLarge);
    assert_eq!(d.del(&long_key), Response::ErrTooLarge);
    assert_eq!(d.put(&long_key, b"v", 0), Response::ErrTooLarge);
    assert_eq!(d.put(b"k", &vec![1; VAL_MAX + 1], 0), Response::ErrTooLarge);
    assert_eq!(d.get(b"k"), Response::NotFound, "nothing was stored");
    assert_eq!(d.h.machine.stats().put_cache, 0);
    // The limits themselves are accepted.
    assert_eq!(d.put(&max_key, &vec![2; VAL_MAX], 0), Response::Ok);
    assert_eq!(d.get(&max_key), Response::Value(vec![2; VAL_MAX]));
    assert_eq!(d.put(b"k", b"", 0), Response::Ok);
    assert_eq!(d.get(b"k"), Response::Value(Vec::new()));
    d.check();
}

// T-2.4 acceptance 6: the checks run in the order lengths, group, shard.
#[test]
fn checks_run_lengths_then_group_then_shard() {
    let mut c = cfg();
    c.nshards = 2;
    let shard_of = |k: &[u8]| key_hash_of(SEED, Class::Cache, k).shard(2);
    let foreign = (0u32..)
        .map(|i| format!("f-{i}").into_bytes())
        .find(|k| shard_of(k) == 1)
        .expect("some key belongs to shard 1");
    let own = (0u32..)
        .map(|i| format!("o-{i}").into_bytes())
        .find(|k| shard_of(k) == 0)
        .expect("some key belongs to shard 0");
    let mut d = Drive::with(c);
    // Empty key with a too-long value: the empty key is checked first.
    assert_eq!(
        d.req(Op::Put {
            class: Class::Cache,
            key: Vec::new(),
            value: vec![0; VAL_MAX + 1],
            ttl_s: 0,
        }),
        Response::ErrBadRequest
    );
    // Too long and durable: lengths before group.
    assert_eq!(
        d.req(durable_get(vec![b'k'; KEY_MAX + 1])),
        Response::ErrTooLarge
    );
    assert_eq!(
        d.req(Op::Put {
            class: Class::Durable,
            key: foreign.clone(),
            value: vec![0; VAL_MAX + 1],
            ttl_s: 0,
        }),
        Response::ErrTooLarge
    );
    // Durable and foreign: group before shard.
    assert_eq!(d.req(durable_get(foreign.clone())), Response::ErrBadRequest);
    // Cache and foreign.
    assert_eq!(d.get(&foreign), Response::ErrWrongShard);
    assert_eq!(d.put(&foreign, b"v", 0), Response::ErrWrongShard);
    assert_eq!(d.del(&foreign), Response::ErrWrongShard);
    assert_eq!(d.get(&foreign), Response::ErrWrongShard, "nothing stored");
    // Own keys work.
    assert_eq!(d.put(&own, b"v", 0), Response::Ok);
    assert_eq!(d.get(&own), Response::Value(b"v".to_vec()));
    d.check();
}

#[test]
fn single_shard_never_answers_wrong_shard() {
    let mut d = Drive::new();
    for i in 0..200u32 {
        let key = format!("s-{i}").into_bytes();
        assert_eq!(d.put(&key, b"v", 0), Response::Ok);
    }
}

// T-2.4 acceptance 7: a mix of requests, every one answered once, to its
// connection, also when RAM is overrun (no ERR_FULL: eviction frees room).
#[test]
fn every_request_gets_exactly_one_reply() {
    let mut d = Drive::new();
    const REQUESTS: u32 = 4000;
    let big = vec![7u8; VAL_MAX];
    let mut most_segs = 0;
    for i in 0..REQUESTS {
        let key = format!("k-{}", i % 40).into_bytes();
        let op = match i % 9 {
            0..=2 => Op::Put {
                class: Class::Cache,
                key,
                value: big.clone(),
                ttl_s: i % 3,
            },
            3 | 4 => Op::Get {
                class: Class::Cache,
                key,
            },
            5 => Op::Delete {
                class: Class::Cache,
                key,
            },
            6 => Op::Stats,
            7 => durable_get(key),
            _ => Op::Get {
                class: Class::Cache,
                key: Vec::new(),
            },
        };
        d.at(1000 + i / 100);
        d.h.request(u64::from(i % 4), i, op);
        let replies = d.h.take_replies();
        assert_eq!(replies.len(), 1, "request {i}: {replies:?}");
        let (conn, req_id, resp) = &replies[0];
        assert_eq!((*conn, *req_id), (u64::from(i % 4), i));
        assert_ne!(*resp, Response::ErrFull, "request {i}");
        most_segs = most_segs.max(d.h.machine.stats().ram_segs_used);
        if i % 500 == 0 {
            d.h.run_until_idle();
            d.check();
        }
    }
    d.h.run_until_idle();
    d.check();
    // The mix writes more than RAM holds, so segments are reused.
    let written = d.h.machine.stats().client_bytes_cache;
    assert!(
        written > u64::from(RAM_SEGS_MIN) * u64::from(SEG_SIZE),
        "{written} bytes"
    );
    assert!(
        (2..=u64::from(RAM_SEGS_MIN)).contains(&most_segs),
        "{most_segs}"
    );
}

// T-2.4 acceptance 10.
#[test]
fn shutdown_stops_at_once_and_later_requests_get_nothing() {
    let mut d = Drive::new();
    assert_eq!(d.put(b"k", b"v", 0), Response::Ok);
    let now = Time {
        mono_ns: 0,
        wall_s: 1000,
    };
    let mut out = Vec::new();
    d.h.machine.handle(now, Event::Shutdown, &mut out);
    assert_eq!(out.len(), 1, "{out:?}");
    assert!(matches!(out[0], Action::Stopped));
    assert_eq!(d.h.machine.phase(), Phase::Stopped);
    // The next tick adds nothing.
    let mut out = Vec::new();
    d.h.machine.tick(now, &mut out);
    assert!(out.is_empty(), "{out:?}");

    let stats = d.h.machine.stats().clone();
    for op in [
        Op::Get {
            class: Class::Cache,
            key: b"k".to_vec(),
        },
        Op::Stats,
    ] {
        d.h.request(CONN, 99, op);
        assert_eq!(d.h.take_replies(), vec![]);
    }
    // A second Shutdown is ignored too: no second Stopped.
    let mut out = Vec::new();
    d.h.machine.handle(now, Event::Shutdown, &mut out);
    assert!(out.is_empty(), "{out:?}");
    assert_eq!(d.h.machine.phase(), Phase::Stopped);
    assert_eq!(d.h.machine.stats(), &stats);
}

// T-2.4 acceptance 11: events the RAM-only shard has no use for change nothing
// and emit nothing.
#[test]
fn conn_closed_and_io_completions_change_nothing() {
    let mut d = Drive::new();
    assert_eq!(d.put(b"a", b"1", 10), Response::Ok);
    assert_eq!(d.put(b"b", b"2", 0), Response::Ok);
    assert_eq!(d.get(b"a"), Response::Value(b"1".to_vec()));
    let before = d.h.machine.stats().clone();
    let now = Time {
        mono_ns: 5_000_000_000,
        wall_s: 5000,
    };
    let buf = AlignedBuf::zeroed(ALIGN).expect("ALIGN is a valid length");
    let events = [
        Event::ConnClosed { conn: CONN },
        Event::ReadDone {
            io: IoId(1),
            result: Ok(buf),
        },
        Event::ReadDone {
            io: IoId(2),
            result: Err(IoError::ShortRead),
        },
        Event::WriteDone {
            io: IoId(3),
            result: Ok(()),
        },
        Event::WriteDone {
            io: IoId(4),
            result: Err(IoError::Os(5)),
        },
        Event::SyncDone {
            io: IoId(5),
            result: Ok(()),
        },
        Event::SyncDone {
            io: IoId(6),
            result: Err(IoError::Os(5)),
        },
    ];
    for ev in events {
        let mut out = Vec::new();
        d.h.machine.handle(now, ev, &mut out);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(d.h.machine.stats(), &before);
    }
    assert_eq!(d.h.machine.phase(), Phase::Ready);
    // The store clock did not follow those events: the TTL of `a` has not run out.
    assert_eq!(d.get(b"a"), Response::Value(b"1".to_vec()));
    assert_eq!(d.get(b"b"), Response::Value(b"2".to_vec()));
    d.check();
}

// T-2.4 acceptance 13: store time never goes back with the wall clock.
#[test]
fn store_time_never_goes_back_with_the_clock() {
    let mut d = Drive::new();
    assert_eq!(d.put(b"k", b"v", 10), Response::Ok);
    d.at(1011);
    assert_eq!(d.get(b"other"), Response::NotFound);
    d.at(1005);
    assert_eq!(d.get(b"k"), Response::NotFound);
}

// The other side: without a later request the clock at 1005 is store time,
// and the record is still live.
#[test]
fn store_time_follows_the_clock_when_it_has_not_gone_back() {
    let mut d = Drive::new();
    assert_eq!(d.put(b"k", b"v", 10), Response::Ok);
    d.at(1005);
    assert_eq!(d.get(b"k"), Response::Value(b"v".to_vec()));
}

#[test]
fn a_put_after_the_clock_went_back_expires_from_store_time() {
    let mut d = Drive::new();
    d.at(2000);
    assert_eq!(d.get(b"x"), Response::NotFound);
    // Store time stays 2000, so the record expires at 2010, not 1510.
    d.at(1500);
    assert_eq!(d.put(b"k", b"v", 10), Response::Ok);
    d.at(2009);
    assert_eq!(d.get(b"k"), Response::Value(b"v".to_vec()));
    d.at(2010);
    assert_eq!(d.get(b"k"), Response::NotFound);
}
