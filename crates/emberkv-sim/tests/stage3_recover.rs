//! T-3.4: a store is opened again from the simulated disk.

use std::collections::BTreeMap;

use emberkv_buf::AlignedBuf;
use emberkv_core::api::{Action, Event, IoBuf, IoError, Op, Phase, Response, ShardConfig};
use emberkv_core::consts::{
    BLOCK, CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, NONE_U32, RAM_SEGS_MIN_SSD,
    SB_SIZE, SEG_BASE, SEG_HDR, SEG_SIZE, VAL_MAX,
};
use emberkv_core::record::{
    decode, decode_seg_header, encode, encode_seg_header, encoded_len, RecordCrc, RecordRef,
    RecordSpec, SegHeader,
};
use emberkv_core::segtab::{ssd_offset, SegState};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{
    decode_superblock, encode_superblock, format, superblock_offset, FormatConfig, Superblock,
};
use emberkv_core::types::{Class, SegId, Stream, Time};
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::{CrashProfile, SimDisk};
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;

const SSD_SEGS: u32 = 40;
const SHARD_ID: u16 = 0;
const STORE_ID: [u8; 16] = *b"0123456789abcdef";
/// The 8 low bytes of `STORE_ID`, which the CRC of every record covers.
const STORE_ID_LOW: u64 = u64::from_le_bytes(*b"01234567");
const SB_LEN: u32 = SB_SIZE as u32;
/// Piece of a write a crash keeps or loses whole.
const PIECE: u64 = 512;
/// Segments the crash helpers look at.
const SEGS_SEEN: u32 = 3;
/// A crash that loses everything not synced.
const LOSE_ALL: CrashProfile = CrashProfile {
    lose_pct: 100,
    torn_pct: 0,
    holes_pct: 0,
};

type H = Harness<Shard>;

// --- helpers -----------------------------------------------------------------

fn clock(wall_s: u32) -> Clock {
    Clock { mono_ns: 0, wall_s }
}

fn cfg() -> ShardConfig {
    ShardConfig {
        shard_id: SHARD_ID,
        // The superblock says otherwise, and wins.
        nshards: 2,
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

fn new_disk() -> SimDisk {
    let mut disk = SimDisk::new(SEG_BASE + u64::from(SSD_SEGS) * u64::from(SEG_SIZE));
    let store = FormatConfig {
        shard_id: SHARD_ID,
        nshards: 1,
        ssd_segs: SSD_SEGS,
        nbuckets: 640,
    };
    let mut out = Vec::new();
    let now = Time {
        mono_ns: 0,
        wall_s: 1000,
    };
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

/// Opens the store without completing any I/O.
fn start(disk: SimDisk) -> H {
    Harness::new(disk, clock(1000), |now, out| Shard::open(cfg(), now, out))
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
    let mut h = start(disk);
    assert_eq!(h.machine.phase(), Phase::Booting);
    while h.machine.phase() == Phase::Booting {
        assert!(h.step(), "stuck: {:?}", h.action_log());
    }
    assert_eq!(
        h.machine.phase(),
        Phase::Ready,
        "{:?}",
        h.action_log().last()
    );
    drain(&mut h);
    h
}

fn lose(h: H) -> SimDisk {
    h.crash(&mut Rng::new(1), &LOSE_ALL)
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

fn del(key: &[u8]) -> Op {
    Op::Delete {
        class: Class::Durable,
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

fn put_ok(h: &mut H, key: &[u8], value: &[u8]) {
    assert_eq!(run(h, put(key, value)), Response::Ok);
}

#[track_caller]
fn assert_value(h: &mut H, key: &[u8], value: &[u8]) {
    let resp = run(h, get(key));
    assert_eq!(resp, Response::Value(value.to_vec()), "{key:?}");
}

/// Submits `ops` as one commit, without completing any I/O.
fn submit_batch(h: &mut H, ops: Vec<Op>) {
    let now = Time {
        mono_ns: h.clock.mono_ns,
        wall_s: h.clock.wall_s,
    };
    let last = ops.len() - 1;
    for (i, op) in ops.into_iter().enumerate() {
        if i == last {
            return h.request(1, 7, op);
        }
        let ev = Event::Request {
            conn: 1,
            req_id: 7,
            op,
        };
        let mut out = Vec::new();
        h.machine.handle(now, ev, &mut out);
        assert!(out.is_empty(), "{out:?}");
    }
}

/// Crashes with `writes` `Write`s completed and not synced, of which exactly
/// the 512-byte pieces for which `keep(file offset)` holds reach the disk.
fn crash_keeping(mut h: H, writes: usize, keep: impl Fn(u64) -> bool) -> SimDisk {
    for _ in 0..writes {
        assert!(h.step());
    }
    assert!(h.take_replies().is_empty());
    let len = SEGS_SEEN * SEG_SIZE;
    let after = h.disk.read(SEG_BASE, len);
    let mut disk = lose(h);
    let before = disk.read(SEG_BASE, len);
    let piece = PIECE as usize;
    for (i, (new, old)) in after.chunks(piece).zip(before.chunks(piece)).enumerate() {
        let at = SEG_BASE + i as u64 * PIECE;
        if new != old && keep(at) {
            disk.poke(at, new);
        }
    }
    disk
}

/// The record at `offset` of segment `seg`, checked, as its LSN, epoch, key and
/// length.
fn record_at(disk: &SimDisk, seg: u32, offset: u32) -> Option<(u64, u32, Vec<u8>, u32)> {
    let bytes = disk.read(ssd_offset(SegId(seg), offset), SEG_SIZE - offset);
    let RecordRef {
        lsn,
        epoch,
        key,
        total_len,
        ..
    } = decode(&bytes, SEG_SIZE - offset, &RecordCrc::new(STORE_ID_LOW)).ok()?;
    Some((lsn, epoch, key.to_vec(), total_len))
}

fn header(disk: &SimDisk, seg: u32) -> SegHeader {
    decode_seg_header(&disk.read(ssd_offset(SegId(seg), 0), BLOCK)).expect("header")
}

/// The superblock written as number `sb_seq`.
fn superblock(disk: &SimDisk, sb_seq: u64) -> Superblock {
    let sb = decode_superblock(&disk.read(superblock_offset(sb_seq), SB_LEN)).expect("valid");
    assert_eq!(sb.sb_seq, sb_seq);
    sb
}

fn state(h: &H, seg: u32) -> SegState {
    let meta = h.machine.segtab().meta(SegId(seg));
    meta.map_or(SegState::Free, |m| m.state)
}

fn stat(h: &mut H, name: &str) -> u64 {
    let Response::Stats(text) = run(h, Op::Stats) else {
        panic!("no stats");
    };
    let line = text
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{name}=")));
    line.expect("listed").parse().expect("decimal")
}

/// A value that makes the record of an 8-byte key `total` bytes long.
fn value_for(total: u32, fill: u8) -> Vec<u8> {
    let len = (0..total as usize).find(|&n| encoded_len(8, n, false) == total);
    vec![fill; len.expect("a multiple of 8")]
}

fn key8(i: u32) -> Vec<u8> {
    format!("key{i:05}").into_bytes()
}

/// Opens a new store and fills segment 0 but for its last `left` blocks, with
/// one record a commit; the first one ends exactly at a block.
fn filled(left: u32) -> (H, u32) {
    let mut h = open(new_disk());
    let blocks = SEG_SIZE / BLOCK - left;
    for i in 0..blocks {
        let len = if i == 0 { BLOCK - SEG_HDR } else { BLOCK };
        put_ok(&mut h, &key8(i), &value_for(len, i as u8));
    }
    (h, blocks)
}

fn assert_filled(h: &mut H, blocks: u32) {
    for i in 0..blocks {
        let len = if i == 0 { BLOCK - SEG_HDR } else { BLOCK };
        assert_value(h, &key8(i), &value_for(len, i as u8));
    }
}

// --- acceptance --------------------------------------------------------------

// Acceptance 1, 16 and 19: the new superblock first, then the first command.
#[test]
fn a_new_store_opens_empty() {
    let mut h = open(new_disk());
    let sb = superblock(&h.disk, 3);
    assert_eq!((sb.epoch, sb.clean, sb.wall_floor), (1, false, 1000));
    assert_eq!((sb.nshards, sb.nbuckets, sb.ssd_segs), (1, 640, SSD_SEGS));
    // The other copy says the same (D-38).
    assert_eq!(superblock(&h.disk, 4).epoch, 1);
    assert_eq!(run(&mut h, get(b"k")), Response::NotFound);
    assert_eq!(stat(&mut h, "index_used_slots"), 0);
    assert_eq!(stat(&mut h, "recover_replayed"), 0);
    assert_eq!(stat(&mut h, "ssd_bytes_ckpt"), 2 * SB_SIZE);
    assert_eq!(stat(&mut h, "segs_free"), u64::from(SSD_SEGS) - 1);
    put_ok(&mut h, b"k", b"v");
    let (lsn, epoch, key, _) = record_at(&h.disk, 0, SEG_HDR).expect("record");
    assert_eq!((lsn, epoch, key.as_slice()), (1, 1, &b"k"[..]));
    let head = header(&h.disk, 0);
    assert_eq!((head.epoch, head.chain_seq, head.seg_seq), (1, 1, 1));
}

// Acceptance 2, 7 and 23.
#[test]
fn a_thousand_keys_survive_a_crash() {
    let mut h = open(new_disk());
    let value = |i: u32| format!("value {i} ").repeat(80).into_bytes();
    for i in 0..1000 {
        put_ok(&mut h, &key8(i), &value(i));
    }
    assert!(
        stat(&mut h, "segs_opened") > 2,
        "one segment is not a chain"
    );
    let mut h = open(lose(h));
    assert_eq!(stat(&mut h, "recover_replayed"), 1000);
    assert_eq!(stat(&mut h, "index_used_slots"), 1000);
    for i in 0..1000 {
        assert_value(&mut h, &key8(i), &value(i));
    }
}

// Acceptance 3, and the last value of a key written many times.
#[test]
fn deletes_and_overwrites_are_replayed_in_order() {
    let mut h = open(new_disk());
    put_ok(&mut h, b"gone", b"v");
    put_ok(&mut h, b"kept", b"old");
    assert_eq!(run(&mut h, del(b"gone")), Response::Ok);
    put_ok(&mut h, b"kept", b"new");
    put_ok(&mut h, b"back", b"1");
    assert_eq!(run(&mut h, del(b"back")), Response::Ok);
    put_ok(&mut h, b"back", b"2");
    let mut h = open(lose(h));
    assert_eq!(run(&mut h, get(b"gone")), Response::NotFound);
    assert_value(&mut h, b"kept", b"new");
    assert_value(&mut h, b"back", b"2");
    assert_eq!(stat(&mut h, "index_used_slots"), 2);
}

// A record that expired takes the older one with it, and stays away.
#[test]
fn expired_records_are_not_brought_back() {
    let mut h = open(new_disk());
    put_ok(&mut h, b"k", b"for ever");
    let ttl = |ttl_s| Op::Put {
        class: Class::Durable,
        key: b"k".to_vec(),
        value: b"short".to_vec(),
        ttl_s,
    };
    assert_eq!(run(&mut h, ttl(5)), Response::Ok);
    let disk = lose(h);
    let mut late = Harness::new(disk, clock(1005), |now, out| Shard::open(cfg(), now, out));
    drain(&mut late);
    assert_eq!(late.machine.phase(), Phase::Ready);
    assert_eq!(run(&mut late, get(b"k")), Response::NotFound);
    assert_eq!(stat(&mut late, "index_used_slots"), 0);
    // The clock goes back over the crash: the floor in the superblock holds.
    assert_eq!(superblock(&late.disk, 6).wall_floor, 1005);
    let mut h = open(lose(late));
    assert_eq!(run(&mut h, get(b"k")), Response::NotFound);
    assert_eq!(superblock(&h.disk, 8).wall_floor, 1005);
}

// Acceptance 4.
#[test]
fn a_lost_batch_leaves_the_state_before_it() {
    let mut h = open(new_disk());
    put_ok(&mut h, b"a", b"old");
    submit_batch(
        &mut h,
        vec![put(b"a", b"new"), put(b"b", b"new"), del(b"a")],
    );
    let mut h = open(crash_keeping(h, 1, |_| false));
    assert_value(&mut h, b"a", b"old");
    assert_eq!(run(&mut h, get(b"b")), Response::NotFound);
}

// Acceptance 5, 6 and 10.
#[test]
fn a_batch_torn_inside_a_record_keeps_its_whole_records() {
    let mut h = open(new_disk());
    put_ok(&mut h, b"a", b"first");
    let big = vec![9u8; 1000];
    submit_batch(
        &mut h,
        vec![put(b"b", &big), put(b"c", &big), put(b"d", &big)],
    );
    // The batch starts at block 1; its second record ends past 1536.
    let cut = ssd_offset(SegId(0), BLOCK) + 3 * PIECE;
    let mut h = open(crash_keeping(h, 1, |at| at < cut));
    assert_value(&mut h, b"b", &big);
    assert_eq!(run(&mut h, get(b"c")), Response::NotFound);
    assert_eq!(run(&mut h, get(b"d")), Response::NotFound);
    put_ok(&mut h, b"e", b"second run");
    let (lsn, epoch, key, _) = record_at(&h.disk, 0, 2 * BLOCK).expect("at a block");
    assert_eq!((lsn, epoch, key.as_slice()), (3, 2, &b"e"[..]));
    let mut h = open(lose(h));
    assert_value(&mut h, b"a", b"first");
    assert_value(&mut h, b"b", &big);
    assert_value(&mut h, b"e", b"second run");
    assert_eq!(run(&mut h, get(b"c")), Response::NotFound);
    put_ok(&mut h, b"f", b"third run");
    let mut h = open(lose(h));
    assert_value(&mut h, b"e", b"second run");
    assert_value(&mut h, b"f", b"third run");
    assert_eq!(superblock(&h.disk, 10).epoch, 4);
}

// Acceptance 11.
#[test]
fn records_of_a_lost_batch_in_the_next_segment_stay_dead() {
    let (mut h, blocks) = filled(2);
    let two = |i: u32, fill| put(&key8(9000 + i), &value_for(BLOCK, fill));
    // Two records end segment 0, three start segment 1, in one commit.
    submit_batch(&mut h, (0..5).map(|i| two(i, 1)).collect());
    let seg1 = ssd_offset(SegId(1), 0);
    let disk = crash_keeping(h, 2, |at| at >= seg1);
    let lsn = u64::from(blocks) + 1;
    let stale = record_at(&disk, 1, SEG_HDR).expect("the second write is there");
    assert_eq!((stale.0, stale.1), (lsn + 2, 1));
    let mut h = open(disk);
    // As many records as were lost, so the stale one has the next LSN.
    submit_batch(&mut h, vec![two(0, 2), two(1, 2)]);
    drain(&mut h);
    assert_eq!(h.take_replies().len(), 2);
    let mut h = open(lose(h));
    assert_eq!(stat(&mut h, "recover_replayed"), lsn + 1);
    for i in 0..2 {
        assert_value(&mut h, &key8(9000 + i), &value_for(BLOCK, 2));
    }
    for i in 2..5 {
        assert_eq!(run(&mut h, get(&key8(9000 + i))), Response::NotFound);
    }
    assert_filled(&mut h, blocks);
    // The stale segment is written over and then counts.
    assert_eq!(state(&h, 1), SegState::Reserved);
    put_ok(&mut h, b"after", b"v");
    let mut h = open(lose(h));
    assert_value(&mut h, b"after", b"v");
}

// Acceptance 12.
#[test]
fn garbage_in_the_unwritten_end_of_a_segment_is_passed_over() {
    let (mut h, blocks) = filled(1);
    let big = vec![5u8; 8000];
    put_ok(&mut h, b"next seg", &big);
    assert_eq!(state(&h, 0), SegState::Sealed);
    let mut disk = lose(h);
    let last = ssd_offset(SegId(0), SEG_SIZE - BLOCK);
    disk.poke(last, &[0xA5; BLOCK as usize]);
    let mut h = open(disk);
    assert_filled(&mut h, blocks);
    assert_value(&mut h, b"next seg", &big);
}

// Acceptance 13.
#[test]
fn a_record_that_ends_at_a_block_is_followed_by_the_next_block() {
    let mut h = open(new_disk());
    let value = value_for(BLOCK - SEG_HDR, 1);
    put_ok(&mut h, &key8(0), &value);
    let mut h = open(lose(h));
    put_ok(&mut h, &key8(1), b"next");
    assert_eq!(
        record_at(&h.disk, 0, BLOCK).map(|r| (r.0, r.1)),
        Some((2, 2))
    );
    let mut h = open(lose(h));
    assert_value(&mut h, &key8(0), &value);
    assert_value(&mut h, &key8(1), b"next");
}

// Acceptance 14, with the last record ending at the end of the segment and
// inside its last block.
#[test]
fn a_full_last_segment_is_sealed_and_the_next_one_opened() {
    for last_len in [BLOCK, 2000] {
        let (mut h, blocks) = filled(1);
        let last = value_for(last_len, 0xEE);
        put_ok(&mut h, &key8(blocks), &last);
        let mut h = open(lose(h));
        assert_eq!(state(&h, 0), SegState::Sealed);
        assert_eq!(state(&h, 1), SegState::Reserved);
        assert_eq!(stat(&mut h, "segs_free"), u64::from(SSD_SEGS) - 2);
        put_ok(&mut h, b"opens", b"v");
        assert_eq!(state(&h, 1), SegState::Open);
        let (lsn, epoch, key, _) = record_at(&h.disk, 1, SEG_HDR).expect("record");
        assert_eq!((lsn, epoch), (u64::from(blocks) + 2, 2));
        assert_eq!(key, b"opens");
        // Acceptance 20.
        let (old, new) = (header(&h.disk, 0), header(&h.disk, 1));
        assert!(new.seg_seq > old.seg_seq);
        assert_eq!((new.chain_seq, new.epoch), (2, 2));
        let mut h = open(lose(h));
        assert_filled(&mut h, blocks);
        assert_value(&mut h, &key8(blocks), &last);
        assert_value(&mut h, b"opens", b"v");
    }
}

// Acceptance 8 and 19.
#[test]
fn nothing_but_not_ready_before_the_superblock_is_durable() {
    let mut h = open(new_disk());
    put_ok(&mut h, b"k", b"v");
    let mut h = start(lose(h));
    let mut syncs = 0;
    while h.machine.phase() == Phase::Booting {
        h.request(1, 7, get(b"k"));
        h.request(1, 8, put(b"k", b"w"));
        let replies = h.take_replies();
        assert_eq!(replies.len(), 2);
        assert!(replies.iter().all(|r| r.2 == Response::ErrNotReady));
        let before = h.action_log().len();
        assert!(h.step());
        let writes = h.action_log().iter().filter(|a| a.starts_with("Write"));
        let new = &h.action_log()[before..];
        if new.iter().any(|a| a.starts_with("Sync")) {
            // This very step completed a `Write` of the superblock: the first
            // copy, then the second one, with the first durable (D-38).
            let n = writes.count() as u64;
            assert_eq!(n, syncs + 1);
            assert_eq!(superblock(&h.disk, 4 + n).epoch, 2);
            assert!(!h.disk.is_stable_sb(4 + n));
            assert!(n == 1 || h.disk.is_stable_sb(5));
            syncs = n;
        }
    }
    assert_eq!(syncs, 2);
    // Acceptance 16: durable the moment the shard is ready.
    assert!(h.disk.is_stable_sb(5) && h.disk.is_stable_sb(6));
    drain(&mut h);
    assert_value(&mut h, b"k", b"v");
}

/// `is_stable` for the superblock written as number `sb_seq`.
trait StableSb {
    fn is_stable_sb(&self, sb_seq: u64) -> bool;
}

impl StableSb for SimDisk {
    fn is_stable_sb(&self, sb_seq: u64) -> bool {
        use emberkv_core::api::DiskView;
        self.is_stable(superblock_offset(sb_seq), SB_SIZE as usize)
    }
}

// Acceptance 9.
#[test]
fn two_bad_superblocks_are_fatal() {
    let mut disk = new_disk();
    disk.poke(superblock_offset(1) + 20, &[0xFF]);
    disk.poke(superblock_offset(2) + 20, &[0xFF]);
    let mut h = start(disk);
    while h.step() {}
    assert_eq!(h.machine.phase(), Phase::Stopped);
    let fatal = h.action_log().iter().filter(|a| a.starts_with("Fatal"));
    assert_eq!(fatal.count(), 1);
    assert!(!h.action_log().iter().any(|a| a.starts_with("Write")));
}

// Acceptance 15.
#[test]
fn a_bad_superblock_is_read_twice_and_then_the_other_one_is_used() {
    let mut disk = new_disk();
    disk.poke(superblock_offset(1) + 20, &[0xFF]);
    let mut h = open(disk);
    let reads = |offset: u64| {
        let want = format!("offset: {offset}, len: {SB_SIZE}");
        let log = h.action_log().iter();
        log.filter(|a| a.starts_with("Read") && a.contains(&want))
            .count()
    };
    assert_eq!((reads(0), reads(SB_SIZE)), (2, 1));
    let s = h.machine.stats();
    assert_eq!((s.read_retries, s.err_read, s.err_corrupt), (1, 0, 1));
    // B was number 2; the new one takes the place of A.
    assert_eq!(superblock(&h.disk, 3).epoch, 1);
    put_ok(&mut h, b"k", b"v");
}

// Acceptance 16.
#[test]
fn each_open_has_the_next_epoch() {
    let mut disk = new_disk();
    for run in 1..5u32 {
        let mut h = open(disk);
        let sb = superblock(&h.disk, 2 * u64::from(run) + 2);
        assert_eq!((sb.epoch, sb.clean), (run, false));
        put_ok(&mut h, b"k", &run.to_le_bytes());
        let at = (run - 1) * BLOCK + if run == 1 { SEG_HDR } else { 0 };
        let rec = record_at(&h.disk, 0, at).expect("record");
        assert_eq!((rec.0, rec.1), (u64::from(run), run));
        disk = lose(h);
    }
}

// Acceptance 17, for records in the chain and for records that are not.
#[test]
fn the_epoch_of_a_lost_superblock_is_not_used_again() {
    // Run 1 has epoch 1. The superblock of run 2 is then lost.
    for accepted in [true, false] {
        let mut h = open(new_disk());
        put_ok(&mut h, b"a", b"1");
        let first = lose(h);
        let old = first.read(0, 2 * SB_LEN);
        let mut h = open(first);
        let mut disk = if accepted {
            put_ok(&mut h, b"b", b"2");
            lose(h)
        } else {
            // The first block of the batch is lost, the second one is not. The
            // second one starts with a record, which no walk reaches.
            let values = [value_for(BLOCK, 1), value_for(BLOCK, 2)];
            submit_batch(
                &mut h,
                vec![put(&key8(1), &values[0]), put(&key8(2), &values[1])],
            );
            let second = ssd_offset(SegId(0), 2 * BLOCK);
            crash_keeping(h, 1, |at| at >= second)
        };
        assert_eq!(superblock(&disk, 6).epoch, 2);
        // Both copies as run 1 left them: nothing on them tells of run 2.
        disk.poke(0, &old);
        let mut h = open(disk);
        assert_eq!(superblock(&h.disk, 6).epoch, 3, "accepted: {accepted}");
        assert_value(&mut h, b"a", b"1");
        if accepted {
            assert_value(&mut h, b"b", b"2");
        }
        put_ok(&mut h, b"c", b"3");
        let mut h = open(lose(h));
        assert_value(&mut h, b"c", b"3");
        assert_eq!(run(&mut h, get(&key8(2))), Response::NotFound);
    }
}

// Acceptance 18.
#[test]
fn the_segment_table_is_rebuilt_around_the_chain() {
    let mut h = open(new_disk());
    let value = vec![1u8; 8000];
    for i in 0..300 {
        put_ok(&mut h, &key8(i), &value);
    }
    let mut h = open(lose(h));
    let segs: Vec<_> = (0..SSD_SEGS).map(|s| state(&h, s)).collect();
    assert_eq!(segs[..2], [SegState::Sealed; 2]);
    assert_eq!(segs[2..4], [SegState::Open, SegState::Reserved]);
    assert!(segs[4..].iter().all(|&s| s == SegState::Free));
    for seg in 0..4 {
        let m = h.machine.segtab().meta(SegId(seg)).expect("in use");
        assert_eq!(m.stream, Stream::D0);
        assert_eq!(
            (m.bad, m.reserve_at_alloc, m.free_at_alloc),
            (false, 0, NONE_U32)
        );
        // Only the segment with the tail keeps its image.
        assert_eq!(m.image.is_some(), seg == 2);
    }
    let trims: Vec<_> = h
        .action_log()
        .iter()
        .filter(|a| a.starts_with("Trim"))
        .collect();
    let want = format!(
        "Trim {{ offset: {}, len: {} }}",
        ssd_offset(SegId(4), 0),
        u64::from(SSD_SEGS - 4) * u64::from(SEG_SIZE)
    );
    assert_eq!(trims, [&want]);
    assert_eq!(stat(&mut h, "segs_free"), u64::from(SSD_SEGS) - 4);
    assert_eq!(stat(&mut h, "ram_segs_used"), 1);
    // Acceptance 20, for a RAM segment.
    let max = (0..3).map(|s| header(&h.disk, s).seg_seq).max();
    let cache = Op::Put {
        class: Class::Cache,
        key: b"c".to_vec(),
        value: b"v".to_vec(),
        ttl_s: 0,
    };
    assert_eq!(run(&mut h, cache), Response::Ok);
    let ram = h.machine.segtab().ram_ids_in_use();
    let meta = h.machine.segtab().meta(ram[0]).expect("in use");
    assert!(Some(meta.seg_seq) > max);
}

// Contract, step 7: a header and no record.
#[test]
fn a_first_segment_with_only_its_header_is_kept() {
    let mut h = open(new_disk());
    let big = value_for(3000, 1);
    submit_batch(&mut h, vec![put(&key8(0), &big)]);
    let first = ssd_offset(SegId(0), 0);
    let mut h = open(crash_keeping(h, 1, |at| at == first));
    assert_eq!(state(&h, 0), SegState::Open);
    assert_eq!(state(&h, 1), SegState::Reserved);
    let old = header(&h.disk, 0);
    put_ok(&mut h, b"k", b"v");
    assert_eq!(header(&h.disk, 0), old);
    let rec = record_at(&h.disk, 0, SEG_HDR).expect("record");
    assert_eq!((rec.0, rec.1), (1, 2));
    let block = h.disk.read(first, BLOCK);
    assert!(block[(SEG_HDR + rec.3) as usize..].iter().all(|&b| b == 0));
    let mut h = open(lose(h));
    assert_value(&mut h, b"k", b"v");
    assert_eq!(run(&mut h, get(&key8(0))), Response::NotFound);
}

// Contract, step 7: records and no header.
#[test]
fn a_first_segment_without_its_header_is_opened_again() {
    let mut h = open(new_disk());
    let big = value_for(3000, 1);
    submit_batch(&mut h, vec![put(&key8(0), &big), put(&key8(1), &big)]);
    let first = ssd_offset(SegId(0), 0);
    let mut h = open(crash_keeping(h, 1, |at| at != first));
    assert_eq!(state(&h, 0), SegState::Reserved);
    assert_eq!(state(&h, 1), SegState::Free);
    put_ok(&mut h, b"k", b"v");
    let mut h = open(lose(h));
    assert_value(&mut h, b"k", b"v");
    assert_eq!(stat(&mut h, "recover_replayed"), 1);
}

// Acceptance 21.
#[test]
fn shutdown_while_booting_waits_for_ready() {
    let mut h = open(new_disk());
    put_ok(&mut h, b"k", b"v");
    let mut h = start(lose(h));
    let now = Time {
        mono_ns: 0,
        wall_s: 1000,
    };
    let mut out = Vec::new();
    h.machine.handle(now, Event::Shutdown, &mut out);
    assert!(out.is_empty());
    assert_eq!(h.machine.phase(), Phase::Booting);
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Stopped);
    // The clean checkpoint has written over both copies of the opening.
    for seq in [7, 8] {
        let shutdown = superblock(&h.disk, seq);
        assert_eq!(shutdown.epoch, 2);
        assert!(shutdown.clean);
    }
    let log = h.action_log();
    assert_eq!(log.iter().filter(|a| *a == "Stopped").count(), 1);
    assert_eq!(log.last().map(String::as_str), Some("Stopped"));
}

// Acceptance 24.
#[test]
fn too_little_ram_is_fatal() {
    let small = ShardConfig {
        ram_segs: RAM_SEGS_MIN_SSD - 1,
        ..cfg()
    };
    let h = Harness::new(new_disk(), clock(1000), |now, out| {
        Shard::open(small, now, out)
    });
    assert_eq!(h.action_log().len(), 1);
    assert!(h.action_log()[0].starts_with("Fatal"));
}

// Acceptance 25.
#[test]
fn old_bytes_after_the_tail_do_not_reach_the_padding() {
    let mut h = open(new_disk());
    put_ok(&mut h, b"a", b"1");
    let big = vec![0xBB; 8000];
    submit_batch(
        &mut h,
        vec![put(b"b", &big), put(b"c", &big), put(b"d", &big)],
    );
    // Every second piece, so the first record of the batch is damaged.
    let mut h = open(crash_keeping(h, 1, |at| at / PIECE % 2 == 1));
    let block = ssd_offset(SegId(0), BLOCK);
    assert!(h.disk.read(block, BLOCK).contains(&0xBB));
    put_ok(&mut h, b"e", b"2");
    let rec = record_at(&h.disk, 0, BLOCK).expect("record");
    assert_eq!((rec.0, rec.2.as_slice()), (2, &b"e"[..]));
    let bytes = h.disk.read(block, BLOCK);
    assert!(bytes[rec.3 as usize..].iter().all(|&b| b == 0));
}

// --- values that hold the bytes of a record ----------------------------------

/// A store id that somebody who does not know `STORE_ID` puts into a record.
const GUESSED_ID: u64 = 0;

/// A valid record of the store `store_id`, made outside of it.
fn forged(spec: &RecordSpec, store_id: u64) -> Vec<u8> {
    let mut out = vec![0; encoded_len(spec.key.len(), spec.value.len(), false) as usize];
    encode(spec, &RecordCrc::new(store_id), &mut out);
    out
}

fn forged_spec<'a>(lsn: u64, epoch: u32, key: &'a [u8], value: &'a [u8]) -> RecordSpec<'a> {
    RecordSpec {
        lsn,
        epoch,
        expire_at: 0,
        class: Class::Durable,
        tombstone: false,
        home: None,
        key,
        value,
    }
}

/// The largest value, for a record with an 8-byte key at `offset` of a block,
/// with `forged` in it at the start of the next block.
fn carrier(offset: u32, forged: &[u8]) -> Vec<u8> {
    let mut value = vec![0x77; VAL_MAX];
    let at = (BLOCK - offset - encoded_len(8, 0, false)) as usize;
    value[at..at + forged.len()].copy_from_slice(forged);
    value
}

/// The bytes of `forged` are on disk at `offset` of segment 0.
#[track_caller]
fn assert_on_disk(disk: &SimDisk, offset: u32, forged: &[u8]) {
    let bytes = disk.read(ssd_offset(SegId(0), offset), forged.len() as u32);
    assert_eq!(bytes, forged);
}

// BUG-1: one acknowledged PUT must not make the store impossible to open.
#[test]
fn a_record_inside_a_value_does_not_use_up_the_epochs() {
    let mut h = open(new_disk());
    put_ok(&mut h, b"a", b"1");
    let inner = forged(&forged_spec(3, u32::MAX, b"x", b""), GUESSED_ID);
    let value = carrier(0, &inner);
    put_ok(&mut h, &key8(1), &value);
    assert_on_disk(&h.disk, 2 * BLOCK, &inner);
    let mut h = open(lose(h));
    assert_value(&mut h, &key8(1), &value);
    assert_eq!(superblock(&h.disk, 6).epoch, 2);
}

// BUG-1: a batch is torn inside a record that starts in the middle of a block,
// and the next block, where the replay goes on, starts inside its value. The
// limit of D-24 shows that the test hits the spot: bytes made with the id of the
// store, which only its file holds, do pass for a record.
#[test]
fn a_record_inside_a_torn_value_is_not_replayed() {
    for (tombstone, store_id) in [
        (false, GUESSED_ID),
        (true, GUESSED_ID),
        (false, STORE_ID_LOW),
    ] {
        let mut h = open(new_disk());
        put_ok(&mut h, b"a", b"acknowledged");
        let first = value_for(2 * PIECE as u32, 1);
        let mut spec = forged_spec(3, 1, b"a", b"never put");
        if tombstone {
            (spec.tombstone, spec.value) = (true, b"");
        }
        let inner = forged(&spec, store_id);
        let value = carrier(2 * PIECE as u32, &inner);
        submit_batch(&mut h, vec![put(&key8(1), &first), put(&key8(2), &value)]);
        // Only the piece with the header of the second record is lost.
        let lost = ssd_offset(SegId(0), BLOCK) + 2 * PIECE;
        let disk = crash_keeping(h, 1, |at| at != lost);
        assert_on_disk(&disk, 2 * BLOCK, &inner);
        let mut h = open(disk);
        assert_value(&mut h, &key8(1), &first);
        assert_eq!(run(&mut h, get(&key8(2))), Response::NotFound);
        if store_id == GUESSED_ID {
            assert_value(&mut h, b"a", b"acknowledged");
            assert_eq!(stat(&mut h, "recover_replayed"), 2);
        } else {
            assert_value(&mut h, b"a", b"never put");
        }
    }
}

// --- reads and writes that fail while the store opens ------------------------

type ReadResult = Result<AlignedBuf, IoError>;

/// Opens the store on `disk`, completing its I/O by hand: `fault(n, offset, buf)`
/// changes the result of the `n`th `Read` at `offset`, counted from 0. Returns
/// the shard and everything it emitted.
fn boot_with(
    disk: &mut SimDisk,
    cfg: ShardConfig,
    mut fault: impl FnMut(usize, u64, AlignedBuf) -> ReadResult,
) -> (Shard, Vec<String>) {
    let now = Time {
        mono_ns: 0,
        wall_s: 1000,
    };
    let mut out = Vec::new();
    let mut shard = Shard::open(cfg, now, &mut out);
    let mut log = Vec::new();
    let mut reads: BTreeMap<u64, usize> = BTreeMap::new();
    while !out.is_empty() {
        for action in std::mem::take(&mut out) {
            log.push(format!("{action:?}"));
            match action {
                Action::Read { io, offset, len } => {
                    let mut buf = AlignedBuf::zeroed(len as usize).expect("buffer");
                    buf.as_mut_slice().copy_from_slice(&disk.read(offset, len));
                    let n = reads.entry(offset).or_default();
                    let result = fault(*n, offset, buf);
                    *n += 1;
                    shard.handle(now, Event::ReadDone { io, result }, &mut out);
                }
                Action::Write {
                    io,
                    offset,
                    buf: IoBuf::Owned(buf),
                } => {
                    let token = disk.submit_write(offset, buf.as_slice()).expect("valid");
                    disk.complete_write(token);
                    shard.handle(now, Event::WriteDone { io, result: Ok(()) }, &mut out);
                }
                Action::Sync { io } => {
                    let token = disk.submit_sync();
                    disk.complete_sync(token);
                    shard.handle(now, Event::SyncDone { io, result: Ok(()) }, &mut out);
                }
                _ => {}
            }
        }
    }
    (shard, log)
}

/// A store with two segments of records, stopped after the last commit.
fn two_segments() -> SimDisk {
    let mut h = open(new_disk());
    for i in 0..150 {
        put_ok(&mut h, &key8(i), &[i as u8; 8000]);
    }
    lose(h)
}

fn seg_at(seg: u32) -> u64 {
    ssd_offset(SegId(seg), 0)
}

// Section 18: whatever a first read gets wrong, the second one puts right, and
// no record is lost or applied twice.
#[test]
fn a_bad_first_read_changes_nothing() {
    type Fault = fn(AlignedBuf) -> ReadResult;
    fn flip(at: usize, mut buf: AlignedBuf) -> ReadResult {
        buf.as_mut_slice()[at] ^= 0x40;
        Ok(buf)
    }
    let faults: [(&str, Fault); 7] = [
        ("error", |_| Err(IoError::Os(5))),
        ("short", |_| {
            Ok(AlignedBuf::zeroed(BLOCK as usize).expect("buffer"))
        }),
        ("magic", |b| flip(0, b)),
        ("header", |b| flip(40, b)),
        ("first record", |b| flip(100, b)),
        // Inside record 12 of the segment: the walk goes on from there.
        ("a later record", |b| flip(100_000, b)),
        ("a length", |b| flip(10 * 2 * BLOCK as usize + 4, b)),
    ];
    let clean = two_segments();
    let mut disk = clean;
    for seg in 0..2 {
        for (name, fault) in &faults {
            let at = seg_at(seg);
            let (shard, log) = boot_with(&mut disk, cfg(), |n, offset, buf| {
                if offset == at && n == 0 {
                    fault(buf)
                } else {
                    Ok(buf)
                }
            });
            let what = format!("segment {seg}, {name}");
            assert_eq!(shard.phase(), Phase::Ready, "{what}: {:?}", log.last());
            assert_eq!(shard.stats().recover_replayed, 150, "{what}");
            assert_eq!(shard.stats().index_used_slots, 150, "{what}");
            // Acceptance 7 of T-4.2.
            let s = shard.stats();
            assert_eq!((s.read_retries, s.err_read, s.err_corrupt), (1, 0, 0));
            assert_eq!(shard.check_invariants(&disk), Ok(()), "{what}");
            let want = format!("offset: {at}, len: {SEG_SIZE}");
            let reads = log.iter().filter(|a| a.contains(&want)).count();
            assert_eq!(reads, 2, "{what}");
        }
    }
}

// The read after the one that failed is the last one.
#[test]
fn a_d0_segment_that_cannot_be_read_is_fatal() {
    let mut disk = two_segments();
    for seg in 0..2 {
        for short in [false, true] {
            let (shard, log) = boot_with(&mut disk, cfg(), |_, offset, buf| match short {
                _ if offset != seg_at(seg) => Ok(buf),
                true => Ok(AlignedBuf::zeroed(BLOCK as usize).expect("buffer")),
                false => Err(IoError::Os(5)),
            });
            assert_eq!(shard.phase(), Phase::Stopped);
            let last = log.last().expect("actions");
            assert!(last.starts_with("Fatal"), "{last}");
            // The segments of the log never count as damaged records.
            let s = shard.stats();
            let errors = (s.read_retries, s.err_read, s.err_corrupt);
            assert_eq!(errors, (1, u64::from(!short), 0));
            // Nothing was written: the store can be tried again.
            assert!(!log.iter().any(|a| a.starts_with("Write")));
            assert!(!log.iter().any(|a| a.starts_with("Trim")));
        }
    }
}

// A superblock that cannot be read counts as a damaged one.
#[test]
fn an_unreadable_superblock_leaves_the_other() {
    let mut disk = new_disk();
    let (shard, _) = boot_with(&mut disk, cfg(), |_, offset, buf| {
        if offset == 0 {
            Err(IoError::Os(5))
        } else {
            Ok(buf)
        }
    });
    assert_eq!(shard.phase(), Phase::Ready);
    let s = shard.stats();
    assert_eq!((s.read_retries, s.err_read, s.err_corrupt), (1, 1, 0));
    let (shard, log) = boot_with(&mut disk, cfg(), |_, _, _| Err(IoError::Os(5)));
    assert_eq!(shard.phase(), Phase::Stopped);
    assert_eq!(log.len(), 5, "two reads of each copy, then Fatal: {log:?}");
}

/// Writes both superblocks of a new store again, changed by `change`.
fn with_superblock(disk: &mut SimDisk, change: impl Fn(&mut Superblock)) {
    for sb_seq in 1..=2 {
        let mut sb = superblock(disk, sb_seq);
        change(&mut sb);
        let mut bytes = [0; SB_SIZE as usize];
        encode_superblock(&sb, &mut bytes);
        disk.poke(superblock_offset(sb_seq), &bytes);
    }
}

#[test]
fn a_superblock_this_shard_cannot_use_is_fatal() {
    type Change = fn(&mut Superblock);
    let changes: [(&str, Change); 7] = [
        ("shard", |sb| sb.shard_id += 1),
        ("nshards", |sb| sb.nshards = 0),
        ("nbuckets", |sb| sb.nbuckets = 0),
        ("d0_first_seg", |sb| sb.d0_first_seg = SegId(SSD_SEGS)),
        ("checkpoint", |sb| sb.ckpt_first_seg = Some(SegId(3))),
        ("epoch", |sb| sb.epoch = u32::MAX),
        ("no segment", |sb| sb.ssd_segs = 0),
    ];
    for (name, change) in changes {
        let mut disk = new_disk();
        with_superblock(&mut disk, change);
        let (shard, log) = boot_with(&mut disk, cfg(), |_, _, buf| Ok(buf));
        assert_eq!(shard.phase(), Phase::Stopped, "{name}");
        assert!(log.last().is_some_and(|a| a.starts_with("Fatal")), "{name}");
        assert!(!log.iter().any(|a| a.starts_with("Write")), "{name}");
    }
}

// A valid header with a `next_seg` that cannot be one: `Fatal`, no panic and no
// endless walk.
#[test]
fn a_chain_that_leads_nowhere_is_fatal() {
    for next in [Some(SegId(0)), Some(SegId(SSD_SEGS)), None] {
        let mut h = open(new_disk());
        put_ok(&mut h, b"k", b"v");
        let mut disk = lose(h);
        let mut head = header(&disk, 0);
        head.next_seg = next;
        let mut bytes = disk.read(seg_at(0), SEG_HDR);
        encode_seg_header(&head, &mut bytes);
        disk.poke(seg_at(0), &bytes);
        let (shard, log) = boot_with(&mut disk, cfg(), |_, _, buf| Ok(buf));
        assert_eq!(shard.phase(), Phase::Stopped, "{next:?}");
        assert!(log.last().is_some_and(|a| a.starts_with("Fatal")));
        assert!(!log.iter().any(|a| a.starts_with("Write")));
    }
}

// Only the last segment of the chain needs a place in RAM (INV-15), so a store
// with more D0 segments than `ram_segs` opens, and every key is there.
#[test]
fn a_chain_longer_than_ram_opens_with_every_key() {
    let more = ShardConfig {
        ram_segs: RAM_SEGS_MIN_SSD + 4,
        ..cfg()
    };
    let ssd_segs = 64;
    let mut disk = SimDisk::new(SEG_BASE + u64::from(ssd_segs) * u64::from(SEG_SIZE));
    let sb_disk = new_disk();
    disk.poke(0, &sb_disk.read(0, 2 * SB_LEN));
    with_superblock(&mut disk, |sb| sb.ssd_segs = ssd_segs);
    let mut h = Harness::new(disk, clock(1000), |now, out| {
        Shard::open(more.clone(), now, out)
    });
    while h.step() {}
    const VALUE_BYTES: u32 = 8000;
    const BATCH_SIZE: u32 = 100;
    let value = |i: u32| {
        let mut value = vec![1u8; VALUE_BYTES as usize];
        value[..4].copy_from_slice(&i.to_le_bytes());
        value
    };
    // Write enough payload to cross the reopen budget even as background
    // eviction keeps the number of resident D0 images below that budget.
    let i = RAM_SEGS_MIN_SSD * SEG_SIZE / VALUE_BYTES + 1;
    for start in (0..i).step_by(BATCH_SIZE as usize) {
        let end = (start + BATCH_SIZE).min(i);
        for k in start..end {
            h.request(1, k, put(&key8(k), &value(k)));
        }
        while h.step() {}
        let replies = h.take_replies();
        assert_eq!(replies.len(), (end - start) as usize);
        assert!(replies.iter().all(|r| r.2 == Response::Ok));
    }
    assert!(h.machine.stats().segs_opened > u64::from(RAM_SEGS_MIN_SSD));
    let mut h = start(lose(h));
    while h.machine.phase() == Phase::Booting {
        assert!(h.machine.segtab().ram_used() <= 1, "one image at a time");
        assert!(h.step());
    }
    assert_eq!(h.machine.phase(), Phase::Ready);
    assert_eq!(h.machine.stats().recover_replayed, u64::from(i));
    assert_eq!(h.machine.stats().index_used_slots, u64::from(i));
    let chain = h.machine.segtab().ssd_ids_in_use();
    assert!(chain.len() as u32 > RAM_SEGS_MIN_SSD, "{}", chain.len());
    assert_eq!(h.machine.segtab().ram_used(), 1);
    assert_eq!(h.machine.check_invariants(&h.disk), Ok(()));
    for k in 0..i {
        h.request(1, k, get(&key8(k)));
        while h.step() {}
        let replies = h.take_replies();
        assert_eq!(replies, [(1, k, Response::Value(value(k)))]);
    }
    assert!(h.machine.stats().hit_ssd_durable > u64::from(i) * 9 / 10);
}

#[test]
fn a_superblock_that_cannot_be_written_is_fatal() {
    let now = Time {
        mono_ns: 0,
        wall_s: 1000,
    };
    for fail_sync in [false, true] {
        let disk = new_disk();
        let mut out = Vec::new();
        let mut shard = Shard::open(cfg(), now, &mut out);
        let mut fatal = 0;
        while !out.is_empty() {
            for action in std::mem::take(&mut out) {
                let ev = match action {
                    Action::Read { io, offset, len } => {
                        let mut buf = AlignedBuf::zeroed(len as usize).expect("buffer");
                        buf.as_mut_slice().copy_from_slice(&disk.read(offset, len));
                        Event::ReadDone {
                            io,
                            result: Ok(buf),
                        }
                    }
                    Action::Write { io, .. } if fail_sync => {
                        Event::WriteDone { io, result: Ok(()) }
                    }
                    Action::Write { io, .. } => Event::WriteDone {
                        io,
                        result: Err(IoError::Os(5)),
                    },
                    Action::Sync { io } => Event::SyncDone {
                        io,
                        result: Err(IoError::Os(5)),
                    },
                    Action::Fatal { .. } => {
                        fatal += 1;
                        continue;
                    }
                    other => panic!("{other:?}"),
                };
                shard.handle(now, ev, &mut out);
            }
        }
        assert_eq!((fatal, shard.phase()), (1, Phase::Stopped));
    }
}

// --- D-25: durable records that are missing ----------------------------------

/// Records of a store made by `small_commits`, and how many fill segment 0.
const SMALL: u32 = 300;
const SMALL_IN_SEG_0: u32 = SEG_SIZE / BLOCK;

/// `SMALL` records, each in a commit and so in a block of its own: the record of
/// LSN n + 1 is at block n of the two segments, and ends inside the block.
fn small_commits() -> SimDisk {
    let mut h = open(new_disk());
    for i in 0..SMALL {
        put_ok(&mut h, &key8(i), &[i as u8; 100]);
    }
    lose(h)
}

/// Flips a bit of the byte at `offset` of segment `seg`.
fn flip(disk: &mut SimDisk, seg: u32, offset: u32) {
    let at = ssd_offset(SegId(seg), offset);
    let byte = disk.read(at, 1)[0];
    disk.poke(at, &[byte ^ 0x10]);
}

#[track_caller]
fn assert_ready(disk: &mut SimDisk, records: u32) {
    let (shard, log) = boot_with(disk, cfg(), |_, _, buf| Ok(buf));
    assert_eq!(shard.phase(), Phase::Ready, "{:?}", log.last());
    assert_eq!(shard.stats().recover_replayed, u64::from(records));
}

// The rest of the log is still there, so nothing may be written over it: with
// the damage undone, every record is back.
#[test]
fn damage_before_durable_commits_is_fatal_and_changes_nothing() {
    let mut disk = small_commits();
    for (name, seg, offset) in [
        ("the first header", 0, 20),
        ("the first record", 0, SEG_HDR + 50),
        ("a record in the middle", 0, 100 * BLOCK + 50),
        ("the length of a record", 0, 100 * BLOCK + 5),
        ("the second header", 1, 20),
        ("the first record of the second segment", 1, SEG_HDR + 50),
        ("a record of the second segment", 1, 10 * BLOCK + 50),
    ] {
        flip(&mut disk, seg, offset);
        let (shard, log) = boot_with(&mut disk, cfg(), |_, _, buf| Ok(buf));
        assert_eq!(shard.phase(), Phase::Stopped, "{name}");
        let last = log.last().expect("actions");
        assert!(last.starts_with("Fatal"), "{name}: {last}");
        assert!(last.contains("durable"), "{name}: {last}");
        assert!(!log.iter().any(|a| a.starts_with("Write")), "{name}");
        assert!(!log.iter().any(|a| a.starts_with("Trim")), "{name}");
        let want = format!("offset: {}, len: {SEG_SIZE}", seg_at(seg));
        let reads = log.iter().filter(|a| a.contains(&want)).count();
        assert_eq!(reads, 2, "{name}");
        flip(&mut disk, seg, offset);
    }
    assert_ready(&mut disk, SMALL);
}

// Zeros look like the end of the log, so only the commits after them tell that
// the read was bad.
#[test]
fn a_first_read_with_zeros_in_it_is_done_again() {
    let mut h = open(new_disk());
    // Two records in each commit: the second one starts inside a block.
    for i in 0..SMALL {
        let op = |k: u32| put(&key8(k), &[k as u8; 100]);
        submit_batch(&mut h, vec![op(2 * i), op(2 * i + 1)]);
        drain(&mut h);
        h.take_replies();
    }
    let mut disk = lose(h);
    let second = encoded_len(8, 100, false);
    for (name, seg, from, to) in [
        ("the first header", 0, 0, SEG_HDR),
        ("the first block", 0, 0, BLOCK),
        ("a commit", 0, 100 * BLOCK, 101 * BLOCK),
        ("the end of a commit", 0, 100 * BLOCK + second, 101 * BLOCK),
        ("the second header", 1, 0, SEG_HDR),
        ("a commit of the second segment", 1, 10 * BLOCK, 11 * BLOCK),
    ] {
        let (shard, log) = boot_with(&mut disk, cfg(), |n, offset, mut buf| {
            if offset == seg_at(seg) && n == 0 {
                buf.as_mut_slice()[from as usize..to as usize].fill(0);
            }
            Ok(buf)
        });
        assert_eq!(shard.phase(), Phase::Ready, "{name}: {:?}", log.last());
        assert_eq!(
            shard.stats().recover_replayed,
            u64::from(2 * SMALL),
            "{name}"
        );
        assert_eq!(shard.check_invariants(&disk), Ok(()), "{name}");
    }
}

// The other side of D-25: what a crash leaves of the last batch is no proof,
// whichever piece of it is lost, here and after a second torn batch over it.
#[test]
fn a_torn_last_batch_always_opens() {
    const BEFORE: u32 = SMALL_IN_SEG_0 - 3;
    let batch = |fill: u8| -> Vec<Op> {
        let op = |i: u32| put(&key8(9000 + i), &vec![fill; 700 + 500 * i as usize]);
        (0..10).map(op).collect()
    };
    let batch_at = ssd_offset(SegId(0), BEFORE * BLOCK);
    for lost in 0..10 {
        for only_that in [false, true] {
            let mut h = open(new_disk());
            for i in 0..BEFORE {
                put_ok(&mut h, &key8(i), &[i as u8; 100]);
            }
            submit_batch(&mut h, batch(1));
            // The batch goes on in segment 1.
            let keep = |at: u64| ((at - batch_at) / PIECE % 10 == lost) != only_that;
            let mut h = open(crash_keeping(h, 2, keep));
            assert!(stat(&mut h, "recover_replayed") >= u64::from(BEFORE));
            let writes = |h: &H| {
                let log = h.action_log().iter();
                log.filter(|a| a.starts_with("Write")).count()
            };
            let before = writes(&h);
            submit_batch(&mut h, batch(2));
            let writes = writes(&h) - before;
            let mut h = open(crash_keeping(h, writes, |at| !keep(at)));
            for i in 0..BEFORE {
                assert_value(&mut h, &key8(i), &[i as u8; 100]);
            }
        }
    }
}

// The limits of D-25: with no two commits after the damage, or no padding
// between them, durable records are lost without a word. To tell this from a
// torn batch, the format would have to say how far the log was durable.
#[test]
fn damage_that_looks_like_a_torn_batch_still_ends_the_log() {
    // The last commit, and the one before it.
    for left in [1, 2] {
        let mut disk = small_commits();
        let block = SMALL - left - SMALL_IN_SEG_0;
        flip(&mut disk, 1, block * BLOCK + 50);
        assert_ready(&mut disk, SMALL - left);
    }
    // One more commit after it is enough.
    let mut disk = small_commits();
    flip(&mut disk, 1, (SMALL - 3 - SMALL_IN_SEG_0) * BLOCK + 50);
    let (shard, _) = boot_with(&mut disk, cfg(), |_, _, buf| Ok(buf));
    assert_eq!(shard.phase(), Phase::Stopped);
    // Every record ends at the end of a block.
    let (h, _) = filled(2);
    let mut disk = lose(h);
    flip(&mut disk, 0, 100 * BLOCK + 50);
    assert_ready(&mut disk, 100);
}

// --- crashes at random places ------------------------------------------------

/// What a key may hold: the last acknowledged state first, then the writes
/// that got no reply, in order. `None` is "not there".
type States = Vec<Option<Vec<u8>>>;

// INV-1 and INV-6 over many runs of one store: an acknowledged write is never
// lost, and a write without a reply is there whole or not at all.
#[test]
fn acknowledged_writes_survive_crashes_at_any_point() {
    const KEYS: u64 = 24;
    const RUNS: u32 = 7;
    let profile = CrashProfile {
        lose_pct: 30,
        torn_pct: 25,
        holes_pct: 25,
    };
    for seed in 0..40 {
        let mut rng = Rng::new(seed);
        let mut disk = new_disk();
        let mut model: BTreeMap<Vec<u8>, States> = BTreeMap::new();
        let mut unique = 0u32;
        for _ in 0..RUNS {
            // Half of the crashes come while the store opens.
            let mut h = start(disk);
            if rng.chance(1, 2) {
                for _ in 0..rng.below(5) {
                    h.step();
                }
                disk = h.crash(&mut rng, &profile);
                h = start(disk);
            }
            while h.machine.phase() == Phase::Booting {
                assert!(h.step());
            }
            assert_eq!(h.machine.phase(), Phase::Ready, "seed {seed}");
            drain(&mut h);
            for (key, states) in &mut model {
                let seen = match run(&mut h, get(key)) {
                    Response::Value(v) => Some(v),
                    Response::NotFound => None,
                    other => panic!("{other:?}"),
                };
                let allowed = states.contains(&seen);
                assert!(allowed, "seed {seed}: {key:?} holds none of its states");
                *states = vec![seen];
            }
            // Writes in bursts; the I/O runs a few steps after each.
            let mut waiting: BTreeMap<u32, (Vec<u8>, Option<Vec<u8>>)> = BTreeMap::new();
            for _ in 0..rng.below(60) {
                for _ in 0..=rng.below(6) {
                    unique += 1;
                    let key = key8(rng.below(KEYS) as u32);
                    let value = if rng.chance(1, 5) {
                        None
                    } else {
                        let len = 4 + rng.below(8000) as usize;
                        let mut v = vec![unique as u8; len];
                        v[..4].copy_from_slice(&unique.to_le_bytes());
                        Some(v)
                    };
                    let op = value.as_ref().map_or_else(|| del(&key), |v| put(&key, v));
                    model
                        .entry(key.clone())
                        .or_insert_with(|| vec![None])
                        .push(value.clone());
                    waiting.insert(unique, (key, value));
                    h.request(1, unique, op);
                }
                for _ in 0..rng.below(6) {
                    h.step();
                    assert_eq!(h.machine.check_quick(&h.disk), Ok(()), "seed {seed}");
                }
                for (_, id, resp) in h.take_replies() {
                    assert_eq!(resp, Response::Ok, "seed {seed}");
                    let (key, value) = waiting.remove(&id).expect("one reply each");
                    let states = model.get_mut(&key).expect("written");
                    // Writes of one key are answered in order.
                    let at = states.iter().skip(1).position(|s| *s == value);
                    states.drain(..=at.expect("a state"));
                }
            }
            disk = h.crash(&mut rng, &profile);
        }
    }
}
