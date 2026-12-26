//! T-4.6 acceptance 6: the store clock never goes back (`wall_floor`).
//!
//! The control layer hands the raw clock to the core in `Time`; the core
//! clamps it with the floor read from the superblock
//! (`docs/architecture.md` section 4.1).

use emberkv_core::api::{Action, IoBuf, Op, Phase, Response, ShardConfig};
use emberkv_core::consts::{
    CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD, SB_SIZE, SEG_BASE,
    SEG_SIZE,
};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{
    decode_superblock, format, superblock_offset, FormatConfig, Superblock,
};
use emberkv_core::types::{Class, Time};
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::{CrashProfile, SimDisk};
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;

const SSD_SEGS: u32 = 40;
const STORE_ID: [u8; 16] = *b"0123456789abcdef";
/// Clock of the first open.
const FIRST_OPEN: u32 = 5_000;
/// Clock of the second open: it went back.
const SECOND_OPEN: u32 = 4_000;
/// TTL of the durable PUT.
const TTL: u32 = 50;
const LOSE_ALL: CrashProfile = CrashProfile {
    lose_pct: 100,
    torn_pct: 0,
    holes_pct: 0,
};

type H = Harness<Shard>;

fn clock(wall_s: u32) -> Clock {
    Clock { mono_ns: 0, wall_s }
}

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

/// A formatted disk; `format` itself ran at clock 1 000, far below both opens.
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
        wall_s: 1_000,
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

/// Completes all I/O, with the full invariant check at the end.
fn drain(h: &mut H) {
    while h.step() {
        assert_eq!(h.machine.check_quick(&h.disk), Ok(()));
    }
    assert_eq!(h.machine.check_invariants(&h.disk), Ok(()));
}

/// Opens the store with the raw clock at `wall_s` and waits for `Ready`.
fn open(disk: SimDisk, wall_s: u32) -> H {
    let mut h = Harness::new(disk, clock(wall_s), |now, out| Shard::open(cfg(), now, out));
    while h.machine.phase() == Phase::Booting {
        assert!(h.step(), "stuck: {:?}", h.action_log());
    }
    assert_eq!(h.machine.phase(), Phase::Ready);
    drain(&mut h);
    h
}

fn lose(h: H) -> SimDisk {
    h.crash(&mut Rng::new(1), &LOSE_ALL)
}

fn run(h: &mut H, op: Op) -> Response {
    h.request(1, 7, op);
    drain(h);
    let mut replies = h.take_replies();
    assert_eq!(replies.len(), 1, "{replies:?}");
    replies.remove(0).2
}

fn put(key: &[u8], value: &[u8], ttl_s: u32) -> Op {
    Op::Put {
        class: Class::Durable,
        key: key.to_vec(),
        value: value.to_vec(),
        ttl_s,
    }
}

fn get(key: &[u8]) -> Op {
    Op::Get {
        class: Class::Durable,
        key: key.to_vec(),
    }
}

/// The superblock written as number `sb_seq`.
fn superblock(disk: &SimDisk, sb_seq: u64) -> Superblock {
    let sb = decode_superblock(&disk.read(superblock_offset(sb_seq), SB_SIZE as u32))
        .expect("a valid superblock");
    assert_eq!(sb.sb_seq, sb_seq);
    sb
}

/// GET with the raw clock at `wall_s`.
fn get_at(h: &mut H, wall_s: u32, key: &[u8]) -> Response {
    h.clock.wall_s = wall_s;
    run(h, get(key))
}

// Acceptance 6.
#[test]
fn a_clock_that_goes_back_does_not_move_the_store_time() {
    // Open at 5 000, then stop.
    let first = open(new_disk(), FIRST_OPEN);
    assert_eq!(superblock(&first.disk, 3).wall_floor, FIRST_OPEN);
    let disk = lose(first);

    // Open again with the clock back at 4 000.
    let mut h = open(disk, SECOND_OPEN);
    assert_eq!(
        superblock(&h.disk, 4).wall_floor,
        FIRST_OPEN,
        "the superblock written at open keeps the floor"
    );

    // The PUT arrives with the raw clock at 4 000: it expires at 5 050.
    assert_eq!(run(&mut h, put(b"k", b"v", TTL)), Response::Ok);
    let value = Response::Value(b"v".to_vec());
    assert_eq!(get_at(&mut h, 4_900, b"k"), value);
    assert_eq!(get_at(&mut h, FIRST_OPEN + TTL - 1, b"k"), value);
    assert_eq!(get_at(&mut h, FIRST_OPEN + TTL, b"k"), Response::NotFound);
    assert_eq!(get_at(&mut h, 5_051, b"k"), Response::NotFound);
}

// Acceptance 6, after a crash: the deadline is in the record, and the floor
// is again read from the superblock.
#[test]
fn the_deadline_and_the_floor_survive_another_crash() {
    let first = open(new_disk(), FIRST_OPEN);
    let mut h = open(lose(first), SECOND_OPEN);
    assert_eq!(run(&mut h, put(b"k", b"v", TTL)), Response::Ok);
    let disk = lose(h);

    // The clock is still back at 4 000: the key is alive until 5 050.
    let mut again = open(disk, SECOND_OPEN);
    assert_eq!(superblock(&again.disk, 5).wall_floor, FIRST_OPEN);
    let value = Response::Value(b"v".to_vec());
    assert_eq!(get_at(&mut again, 4_900, b"k"), value);
    assert_eq!(get_at(&mut again, 5_051, b"k"), Response::NotFound);
}

// The floor also rises with the clock: it is the largest time seen, not the
// first one.
#[test]
fn the_floor_follows_a_clock_that_moves_forward() {
    let first = open(new_disk(), FIRST_OPEN);
    let mut h = open(lose(first), 6_000);
    assert_eq!(superblock(&h.disk, 4).wall_floor, 6_000);
    // A PUT at 6 000 with a TTL of 50 is dead at 6 050, whatever the clock said
    // in the earlier run.
    assert_eq!(run(&mut h, put(b"k", b"v", TTL)), Response::Ok);
    assert_eq!(get_at(&mut h, 6_049, b"k"), Response::Value(b"v".to_vec()));
    assert_eq!(get_at(&mut h, 6_050, b"k"), Response::NotFound);
}
