//! T-4.1: the read path of GET against the simulated disk. A cold record
//! cannot be built from outside the crate (`SegTab::drop_image` is not public;
//! the unit tests of `ops.rs` and `check.rs` do it), so what is tested here is
//! what a store opened on a simulated disk shows: the counters of the read
//! path, no `Read` for a record that is in RAM, and the rule that a completion
//! nobody waits for is ignored.

use emberkv_buf::AlignedBuf;
use emberkv_core::api::{Action, Event, IoBuf, IoError, IoId, Op, Phase, Response, ShardConfig};
use emberkv_core::consts::{
    BLOCK, CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD, SEG_BASE,
    SEG_SIZE,
};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{format, FormatConfig};
use emberkv_core::types::{Class, Time};
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::SimDisk;
use emberkv_sim::harness::Harness;

const SSD_SEGS: u32 = 40;
const STORE_ID: [u8; 16] = *b"0123456789abcdef";

type H = Harness<Shard>;

/// The counters of the read path, in the order of the table of
/// `docs/architecture.md` section 19, with the names around them.
const READ_PATH: [&str; 8] = [
    "hit_ram_durable",
    "hit_ssd_cache",
    "hit_ssd_durable",
    "commit_pad_bytes",
    "ssd_reads_get",
    "read_retries",
    "err_corrupt",
    "err_read",
];

fn cfg() -> ShardConfig {
    ShardConfig {
        shard_id: 0,
        nshards: 1,
        ram_only: false,
        ram_segs: RAM_SEGS_MIN_SSD,
        nbuckets: 1,
        hash_seed: 0,
        ckpt_d0_bytes: CKPT_D0_BYTES,
        ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
        ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
        no_ttl_classes: false,
    }
}

fn clock() -> Clock {
    Clock {
        mono_ns: 0,
        wall_s: 1000,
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
    let now = Time {
        mono_ns: 0,
        wall_s: 1000,
    };
    let mut out = Vec::new();
    format(&store, STORE_ID, 0xFEED, now, &mut out);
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

fn start() -> H {
    Harness::new(new_disk(), clock(), |now, out| Shard::open(cfg(), now, out))
}

/// Opens the store and waits for `Ready`.
fn open() -> H {
    let mut h = start();
    while h.machine.phase() == Phase::Booting {
        assert!(h.step(), "stuck: {:?}", h.action_log());
    }
    assert_eq!(h.machine.phase(), Phase::Ready);
    h
}

/// Runs `op` to its end, with both checks after each step, and returns its reply.
fn run(h: &mut H, op: Op) -> Response {
    h.request(1, 7, op);
    while h.step() {
        assert_eq!(h.machine.check_quick(&h.disk), Ok(()));
    }
    assert_eq!(h.machine.check_invariants(&h.disk), Ok(()));
    let mut replies = h.take_replies();
    assert_eq!(replies.len(), 1, "{replies:?}");
    replies.remove(0).2
}

fn put(key: &[u8], value: &[u8]) -> Op {
    Op::Put {
        class: Class::Durable,
        key: key.to_vec(),
        value: value.to_vec(),
        ttl_s: 0,
    }
}

fn get(key: &[u8]) -> Op {
    Op::Get {
        class: Class::Durable,
        key: key.to_vec(),
    }
}

fn counters(h: &mut H) -> Vec<(String, u64)> {
    let Response::Stats(text) = run(h, Op::Stats) else {
        panic!("STATS answers with text");
    };
    text.lines()
        .map(|line| {
            let (name, value) = line.split_once('=').expect("name=value");
            (name.to_string(), value.parse().expect("decimal"))
        })
        .collect()
}

fn count(counters: &[(String, u64)], name: &str) -> u64 {
    counters.iter().find(|c| c.0 == name).expect("listed").1
}

/// Number of `Read` actions the harness has seen.
fn reads_seen(h: &H) -> usize {
    h.action_log()
        .iter()
        .filter(|a| a.starts_with("Read"))
        .count()
}

#[test]
fn stats_lists_the_counters_of_the_read_path_in_table_order() {
    let mut h = open();
    let all = counters(&mut h);
    let at = |name: &str| all.iter().position(|c| c.0 == name).expect("listed");
    // Each one follows the one before it in the table, with nothing between
    // them, except the counters of later tasks and the other stages.
    assert_eq!(at("hit_ssd_cache"), at("hit_ram_durable") + 1);
    assert_eq!(at("hit_ssd_durable"), at("hit_ssd_cache") + 1);
    assert_eq!(at("ssd_reads_get"), at("commit_pad_bytes") + 1);
    assert_eq!(at("ssd_reads_verify"), at("ssd_reads_get") + 1);
    assert_eq!(at("ssd_reads_bg"), at("ssd_reads_verify") + 1);
    assert_eq!(at("read_retries"), at("ssd_reads_bg") + 1);
    assert_eq!(at("err_corrupt"), at("read_retries") + 1);
    assert_eq!(at("err_read"), at("err_corrupt") + 1);
    assert!(at("err_read") < at("index_used_slots"));
    for name in READ_PATH {
        at(name);
    }
}

#[test]
fn a_get_of_a_record_in_ram_reads_nothing() {
    let mut h = open();
    let keys: [&[u8]; 3] = [b"first", b"second", b"third"];
    for (i, key) in keys.iter().enumerate() {
        assert_eq!(run(&mut h, put(key, &[i as u8; 700])), Response::Ok);
    }
    let reads = reads_seen(&h);
    for (i, key) in keys.iter().enumerate() {
        let resp = run(&mut h, get(key));
        assert_eq!(resp, Response::Value(vec![i as u8; 700]));
    }
    assert_eq!(run(&mut h, get(b"absent")), Response::NotFound);
    assert_eq!(
        reads_seen(&h),
        reads,
        "no GET of a record in RAM reads the disk"
    );
    let s = counters(&mut h);
    assert_eq!(count(&s, "get_durable"), 4);
    assert_eq!(count(&s, "hit_ram_durable"), 3);
    assert_eq!(count(&s, "miss_durable"), 1);
    for name in [
        "hit_ssd_durable",
        "ssd_reads_get",
        "read_retries",
        "err_corrupt",
        "err_read",
    ] {
        assert_eq!(count(&s, name), 0, "{name}");
    }
}

#[test]
fn a_read_done_nobody_waits_for_is_ignored() {
    let now = Time {
        mono_ns: 0,
        wall_s: 1000,
    };
    let completions = |disk_len: usize| {
        let buf = || AlignedBuf::zeroed(disk_len).expect("a buffer");
        [
            Event::ReadDone {
                io: IoId(0xFFFF_FFFF_FFFF),
                result: Ok(buf()),
            },
            Event::ReadDone {
                io: IoId(0xFFFF_FFFF_FFFF),
                result: Err(IoError::ShortRead),
            },
            Event::ReadDone {
                io: IoId(1 << 33),
                result: Err(IoError::Os(5)),
            },
        ]
    };
    // While the store opens, with its own reads in flight.
    let mut h = start();
    assert_eq!(h.machine.phase(), Phase::Booting);
    for ev in completions(BLOCK as usize) {
        let mut out = Vec::new();
        h.machine.handle(now, ev, &mut out);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(h.machine.phase(), Phase::Booting);
    }
    while h.machine.phase() == Phase::Booting {
        assert!(h.step(), "stuck: {:?}", h.action_log());
    }
    assert_eq!(h.machine.phase(), Phase::Ready);

    // And when it is ready, whether or not the id was ever handed out.
    assert_eq!(run(&mut h, put(b"k", b"v")), Response::Ok);
    let before = counters(&mut h);
    for ev in completions(2 * BLOCK as usize) {
        let mut out = Vec::new();
        h.machine.handle(now, ev, &mut out);
        assert!(out.is_empty(), "{out:?}");
    }
    assert_eq!(h.machine.phase(), Phase::Ready);
    assert_eq!(counters(&mut h), before);
    assert_eq!(run(&mut h, get(b"k")), Response::Value(b"v".to_vec()));
}
