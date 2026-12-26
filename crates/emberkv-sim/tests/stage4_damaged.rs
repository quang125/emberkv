//! D-27: every way 1, 2 or 3 candidates of one tag can match or be damaged, in
//! every order of the reads. Written by the reviewer of D-27, independently of
//! the code.

use std::collections::BTreeMap;

use emberkv_buf::AlignedBuf;
use emberkv_core::api::{Action, Event, IoBuf, IoError, IoId, Op, Phase, Response, ShardConfig};
use emberkv_core::consts::{
    BLOCK, CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD,
    REPLAY_READS_MAX, SEG_BASE, SEG_SIZE, VAL_MAX,
};
use emberkv_core::ops::key_hash_of;
use emberkv_core::segtab::ssd_offset;
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{format, FormatConfig};
use emberkv_core::types::{Class, SegId, Time};
use emberkv_sim::disk::{SimDisk, SyncToken, WriteToken};

const SSD_SEGS: u32 = 40;
const STORE_ID: [u8; 16] = *b"0123456789abcdef";
const HASH_SEED: u64 = 0xFEED;
const WALL: u32 = 1000;
const EIO: IoError = IoError::Os(5);

type ReadResult = Result<AlignedBuf, IoError>;
type Model = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

fn cfg(nbuckets: u32) -> ShardConfig {
    ShardConfig {
        shard_id: 0,
        nshards: 1,
        ram_only: false,
        ram_segs: RAM_SEGS_MIN_SSD,
        nbuckets,
        hash_seed: 0,
        ckpt_d0_bytes: CKPT_D0_BYTES,
        ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
        no_ttl_classes: false,
        ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
    }
}

fn at(wall_s: u32) -> Time {
    Time { mono_ns: 0, wall_s }
}

#[derive(Debug)]
enum Io {
    Boot { io: IoId, offset: u64, len: u32 },
    Record { io: IoId, offset: u64, len: u32 },
    Write { io: IoId, token: WriteToken },
    Sync { io: IoId, token: SyncToken },
}

impl Io {
    fn is_record(&self) -> bool {
        matches!(self, Io::Record { .. })
    }
}

struct Driver {
    shard: Shard,
    disk: SimDisk,
    now: Time,
    io: Vec<Io>,
    replies: Vec<(u32, Response)>,
    fatal: Vec<String>,
    changes: usize,
    next_req: u32,
}

impl Driver {
    fn start(disk: SimDisk, wall_s: u32, nbuckets: u32) -> Driver {
        let mut out = Vec::new();
        let shard = Shard::open(cfg(nbuckets), at(wall_s), &mut out);
        let mut d = Driver {
            shard,
            disk,
            now: at(wall_s),
            io: Vec::new(),
            replies: Vec::new(),
            fatal: Vec::new(),
            changes: 0,
            next_req: 0,
        };
        d.take(out);
        d
    }

    fn open(disk: SimDisk, nbuckets: u32) -> Driver {
        let mut d = Driver::start(disk, WALL, nbuckets);
        d.settle();
        assert_eq!(d.shard.phase(), Phase::Ready, "{:?}", d.fatal);
        d.check();
        d
    }

    fn take(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::Read { io, offset, len } => {
                    if len == SEG_SIZE || offset < SEG_BASE {
                        self.io.push(Io::Boot { io, offset, len });
                    } else {
                        self.io.push(Io::Record { io, offset, len });
                    }
                }
                Action::Write { io, offset, buf } => {
                    self.changes += 1;
                    let bytes = match &buf {
                        IoBuf::Owned(b) => b.as_slice(),
                        IoBuf::Shared { buf, start, len } => {
                            &buf.as_slice()[*start as usize..(*start + *len) as usize]
                        }
                    };
                    let token = self.disk.submit_write(offset, bytes).expect("valid write");
                    self.io.push(Io::Write { io, token });
                }
                Action::Sync { io } => {
                    self.changes += 1;
                    let token = self.disk.submit_sync();
                    self.io.push(Io::Sync { io, token });
                }
                Action::Trim { offset, len } => {
                    self.changes += 1;
                    self.disk.trim(offset, len);
                }
                Action::Reply { req_id, resp, .. } => self.replies.push((req_id, resp)),
                Action::Fatal { reason } => self.fatal.push(reason),
                Action::WakeAt { .. } | Action::Stopped => {}
            }
        }
    }

    fn check(&self) {
        assert_eq!(self.shard.check_invariants(&self.disk), Ok(()));
        assert_eq!(self.shard.check_quick(&self.disk), Ok(()));
    }

    fn complete_with(&mut self, at: usize, f: impl FnOnce(AlignedBuf) -> ReadResult) {
        let mut out = Vec::new();
        let ev = match self.io.remove(at) {
            Io::Boot { io, offset, len } | Io::Record { io, offset, len } => {
                let bytes = self.disk.read(offset, len);
                let mut buf = AlignedBuf::zeroed(len as usize).expect("buf");
                buf.as_mut_slice().copy_from_slice(&bytes);
                let result = f(buf);
                Event::ReadDone { io, result }
            }
            Io::Write { io, token } => {
                self.disk.complete_write(token);
                Event::WriteDone { io, result: Ok(()) }
            }
            Io::Sync { io, token } => {
                self.disk.complete_sync(token);
                Event::SyncDone { io, result: Ok(()) }
            }
        };
        self.shard.handle(self.now, ev, &mut out);
        self.shard.tick(self.now, &mut out);
        self.take(out);
    }

    fn complete(&mut self, at: usize) {
        self.complete_with(at, Ok);
    }

    fn hold_records(&mut self) {
        while let Some(at) = self.io.iter().position(|io| !io.is_record()) {
            self.complete(at);
        }
    }

    fn settle(&mut self) {
        while !self.io.is_empty() {
            self.complete(0);
        }
    }

    fn send(&mut self, op: Op) -> u32 {
        self.next_req += 1;
        let req_id = self.next_req;
        let mut out = Vec::new();
        self.shard.handle(
            self.now,
            Event::Request {
                conn: 1,
                req_id,
                op,
            },
            &mut out,
        );
        self.shard.tick(self.now, &mut out);
        self.take(out);
        req_id
    }

    fn req(&mut self, op: Op) -> Response {
        let id = self.send(op);
        self.settle();
        let (_, resp) = self
            .replies
            .drain(..)
            .find(|(r, _)| *r == id)
            .expect("reply");
        resp
    }

    fn next_segment(&mut self) {
        let opened = self.shard.stats().segs_opened;
        let mut i = 0u32;
        while self.shard.stats().segs_opened == opened {
            let key = format!("__pad_{opened}_{i}__").into_bytes();
            let val = vec![0x42u8; 8000];
            assert_eq!(self.req(put(&key, &val)), Response::Ok);
            i += 1;
        }
    }

    fn stop(self) -> SimDisk {
        self.disk
    }

    fn assert_model(&mut self, model: &Model) {
        for (k, want) in model {
            let got = self.req(get(k));
            match want {
                Some(v) => assert_eq!(got, Response::Value(v.clone()), "key {k:?}"),
                None => assert_eq!(got, Response::NotFound, "key {k:?}"),
            }
        }
    }
}

fn new_disk(nbuckets: u32, ssd_segs: u32) -> SimDisk {
    let mut disk = SimDisk::new(SEG_BASE + u64::from(ssd_segs) * u64::from(SEG_SIZE));
    let fc = FormatConfig {
        shard_id: 0,
        nshards: 1,
        ssd_segs,
        nbuckets,
    };
    let mut out = Vec::new();
    format(&fc, STORE_ID, HASH_SEED, at(WALL), &mut out);
    for action in out {
        match action {
            Action::Write {
                offset,
                buf: IoBuf::Owned(b),
                ..
            } => {
                let token = disk.submit_write(offset, b.as_slice()).expect("fmt write");
                disk.complete_write(token);
            }
            Action::Sync { .. } => {
                let token = disk.submit_sync();
                disk.complete_sync(token);
            }
            _ => {}
        }
    }
    disk
}

fn put(key: &[u8], value: &[u8]) -> Op {
    Op::Put {
        class: Class::Durable,
        key: key.to_vec(),
        value: value.to_vec(),
        ttl_s: 0,
    }
}

fn put_ttl(key: &[u8], value: &[u8], ttl_s: u32) -> Op {
    Op::Put {
        class: Class::Durable,
        key: key.to_vec(),
        value: value.to_vec(),
        ttl_s,
    }
}

fn del(key: &[u8]) -> Op {
    Op::Delete {
        class: Class::Durable,
        key: key.to_vec(),
    }
}

fn get(key: &[u8]) -> Op {
    Op::Get {
        class: Class::Durable,
        key: key.to_vec(),
    }
}

fn colliding(nbuckets: u32, n: usize) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let target = {
        let h = key_hash_of(HASH_SEED, Class::Durable, b"seed0");
        (h.bucket(nbuckets), h.tag())
    };
    for i in 0u32.. {
        let k = format!("c{i}").into_bytes();
        let h = key_hash_of(HASH_SEED, Class::Durable, &k);
        if (h.bucket(nbuckets), h.tag()) == target {
            out.push(k);
            if out.len() == n {
                return out;
            }
        }
    }
    unreachable!()
}

fn record_offsets(d: &Driver) -> Vec<u64> {
    let mut offsets: Vec<u64> =
        d.io.iter()
            .filter_map(|io| match io {
                Io::Record { offset, .. } => Some(*offset),
                _ => None,
            })
            .collect();
    offsets.sort_unstable();
    offsets
}

fn bad_crc(mut buf: AlignedBuf) -> ReadResult {
    for b in buf.as_mut_slice() {
        *b ^= 0xFF;
    }
    Ok(buf)
}

fn failed(_buf: AlignedBuf) -> ReadResult {
    Err(EIO)
}

fn complete_record(d: &mut Driver, offset: u64, fault: Option<fn(AlignedBuf) -> ReadResult>) {
    let times = if fault.is_some() { 2 } else { 1 };
    for _ in 0..times {
        let of = |io: &Io| matches!(io, Io::Record { offset: o, .. } if *o == offset);
        let at = d.io.iter().position(of).expect("record read in flight");
        match fault {
            Some(f) => d.complete_with(at, f),
            None => d.complete(at),
        }
    }
}

fn permutations(n: usize) -> Vec<Vec<usize>> {
    match n {
        1 => vec![vec![0]],
        2 => vec![vec![0, 1], vec![1, 0]],
        3 => vec![
            vec![0, 1, 2],
            vec![0, 2, 1],
            vec![1, 0, 2],
            vec![1, 2, 0],
            vec![2, 0, 1],
            vec![2, 1, 0],
        ],
        _ => unreachable!(),
    }
}

fn total_live(d: &Driver) -> u64 {
    d.shard
        .segtab()
        .ssd_ids_in_use()
        .into_iter()
        .filter_map(|seg| d.shard.segtab().meta(seg))
        .map(|m| u64::from(m.rec_live))
        .sum()
}

/// Exhaustive check for 1, 2, and 3 cold colliding candidates:
/// every damage mask, target in {match-good, self-damaged, absent},
/// PUT and DELETE, live command and replay, every read completion order,
/// verifying live counters, exact slot counts, immediate GETs, and reopen.
#[test]
fn exhaustive_1_2_3_cold_candidates_put_delete_replay() {
    let nbuckets = 16;
    let keys = colliding(nbuckets, 4);
    for n in 1..=3usize {
        let orders = permutations(n);
        for mask in 0..(1u8 << n) {
            // Test all targets: each existing key (0..n) plus absent key n.
            for target in 0..=n {
                for delete in [false, true] {
                    for replay in [false, true] {
                        for use_crc in [false, true] {
                            let orders_to_run = if mask == 0 || mask == (1 << n) - 1 {
                                &orders[..1]
                            } else {
                                &orders[..]
                            };
                            for order in orders_to_run {
                                let label = format!(
                                    "n={n} mask={mask:#b} target={target} del={delete} replay={replay} crc={use_crc} order={order:?}"
                                );
                                let op = if delete {
                                    del(&keys[target])
                                } else {
                                    put(&keys[target], b"new")
                                };
                                let mut d = Driver::open(new_disk(nbuckets, SSD_SEGS), nbuckets);
                                for k in &keys[..n] {
                                    assert_eq!(d.req(put(k, b"old")), Response::Ok);
                                }
                                d.next_segment();
                                let slots_before = d.shard.stats().index_used_slots;
                                let live_before = total_live(&d);
                                assert_eq!(live_before, slots_before, "{label}");

                                if replay {
                                    assert_eq!(d.req(op), Response::Ok);
                                    d = Driver::start(d.stop(), WALL, nbuckets);
                                } else {
                                    d = Driver::open(d.stop(), nbuckets);
                                    d.send(op);
                                }
                                d.hold_records();
                                let offsets = record_offsets(&d);
                                assert_eq!(offsets.len(), n, "{label}");

                                // Nothing unlinked before the last read finishes.
                                let slots_mid = d.shard.stats().index_used_slots;
                                let fault_fn: fn(AlignedBuf) -> ReadResult =
                                    if use_crc { bad_crc } else { failed };
                                for (step, &idx) in order.iter().enumerate() {
                                    assert_eq!(
                                        d.shard.stats().index_used_slots,
                                        slots_mid,
                                        "{label}: step {step}"
                                    );
                                    let is_damaged = (mask >> idx) & 1 == 1;
                                    complete_record(
                                        &mut d,
                                        offsets[idx],
                                        is_damaged.then_some(fault_fn),
                                    );
                                }
                                d.settle();
                                assert_eq!(d.shard.phase(), Phase::Ready, "{label}: {:?}", d.fatal);
                                d.check();
                                if !replay {
                                    assert_eq!(d.replies.len(), 1, "{label}");
                                    assert_eq!(d.replies[0].1, Response::Ok, "{label}");
                                    d.replies.clear();
                                }

                                let target_matched = target < n && ((mask >> target) & 1 == 0);
                                let damaged_count = mask.count_ones() as u64;
                                let s = d.shard.stats();
                                assert_eq!(s.read_retries, damaged_count, "{label}");
                                if use_crc {
                                    assert_eq!(
                                        (s.err_corrupt, s.err_read),
                                        (damaged_count, 0),
                                        "{label}"
                                    );
                                } else {
                                    assert_eq!(
                                        (s.err_corrupt, s.err_read),
                                        (0, damaged_count),
                                        "{label}"
                                    );
                                }

                                // Expected model right now.
                                let mut now_model = Model::new();
                                for (i, key) in keys.iter().enumerate().take(n) {
                                    let is_damaged = (mask >> i) & 1 == 1;
                                    let keep = if target_matched { true } else { !is_damaged };
                                    now_model.insert(key.clone(), keep.then(|| b"old".to_vec()));
                                }
                                now_model.insert(
                                    keys[target].clone(),
                                    (!delete).then(|| b"new".to_vec()),
                                );

                                // Expected slot delta vs `slots_before` (which had all `n` keys).
                                let removed_existing =
                                    if target_matched { 1u64 } else { damaged_count };
                                let added_new = u64::from(!delete);
                                let want_slots = slots_before - removed_existing + added_new;
                                assert_eq!(s.index_used_slots, want_slots, "{label}");
                                assert_eq!(total_live(&d), want_slots, "{label}: rec_live");
                                d.assert_model(&now_model);

                                // After reopen (transient faults gone):
                                // - every existing key other than target must still be `old`
                                // - target must be `new` (PUT) or `None` (DELETE)
                                let mut reopen_model = Model::new();
                                for key in keys.iter().take(n) {
                                    reopen_model.insert(key.clone(), Some(b"old".to_vec()));
                                }
                                reopen_model.insert(
                                    keys[target].clone(),
                                    (!delete).then(|| b"new".to_vec()),
                                );
                                let mut r = Driver::open(d.stop(), nbuckets);
                                r.assert_model(&reopen_model);
                                assert_eq!(
                                    total_live(&r),
                                    r.shard.stats().index_used_slots,
                                    "{label}: reopen rec_live"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Replay of an expired PUT behaves like DELETE under D-27:
/// with a match, damaged candidates keep their slots; without one, they go.
#[test]
fn expired_replay_follows_d27() {
    let nbuckets = 16;
    let keys = colliding(nbuckets, 4);
    for target in [1, 3] {
        let mut d = Driver::open(new_disk(nbuckets, SSD_SEGS), nbuckets);
        for k in &keys[..3] {
            assert_eq!(d.req(put(k, b"old")), Response::Ok);
        }
        d.next_segment();
        assert_eq!(d.req(put_ttl(&keys[target], b"temp", 5)), Response::Ok);
        let disk = d.stop();

        let mut b = Driver::start(disk, WALL + 5, nbuckets);
        b.hold_records();
        let offsets = record_offsets(&b);
        assert_eq!(offsets.len(), 3);
        complete_record(&mut b, offsets[0], Some(failed));
        complete_record(&mut b, offsets[2], Some(bad_crc));
        complete_record(&mut b, offsets[1], None);
        b.settle();
        assert_eq!(b.shard.phase(), Phase::Ready, "{:?}", b.fatal);
        b.check();

        let found = target == 1;
        let model = Model::from([
            (keys[0].clone(), found.then(|| b"old".to_vec())),
            (keys[1].clone(), (!found).then(|| b"old".to_vec())),
            (keys[2].clone(), found.then(|| b"old".to_vec())),
            (keys[3].clone(), None),
        ]);
        assert_eq!(total_live(&b), b.shard.stats().index_used_slots);
        b.assert_model(&model);
        let s = b.shard.stats();
        assert_eq!((s.read_retries, s.err_read, s.err_corrupt), (2, 1, 1));
    }
}

/// Replay pausing at REPLAY_READS_MAX while verification reads fail twice
/// keeps segment counters and live counters exact.
#[test]
fn replay_pause_at_limit_with_damaged_candidates() {
    let nbuckets = 16;
    let keys = colliding(nbuckets, 2);
    let mut d = Driver::open(new_disk(nbuckets, SSD_SEGS), nbuckets);
    for i in 0..(REPLAY_READS_MAX + 30) {
        let k = format!("k{i}").into_bytes();
        assert_eq!(d.req(put(&k, b"v1")), Response::Ok);
    }
    for k in &keys {
        assert_eq!(d.req(put(k, b"old")), Response::Ok);
    }
    d.next_segment();
    for i in 0..(REPLAY_READS_MAX + 30) {
        let k = format!("k{i}").into_bytes();
        assert_eq!(d.req(put(&k, b"v2")), Response::Ok);
    }
    assert_eq!(d.req(put(&keys[1], b"new")), Response::Ok);

    let mut b = Driver::start(d.stop(), WALL, nbuckets);
    b.hold_records();
    let offsets = record_offsets(&b);
    // Damage the last few records on both attempts; all others succeed.
    let n = offsets.len();
    for (i, &off) in offsets.iter().enumerate() {
        let damaged = i >= n - 2;
        if let Some(pos) =
            b.io.iter()
                .position(|io| matches!(io, Io::Record { offset, .. } if *offset == off))
        {
            if damaged {
                b.complete_with(pos, failed);
                if let Some(pos2) =
                    b.io.iter()
                        .position(|io| matches!(io, Io::Record { offset, .. } if *offset == off))
                {
                    b.complete_with(pos2, failed);
                }
            } else {
                b.complete(pos);
            }
        }
    }
    b.settle();
    assert_eq!(b.shard.phase(), Phase::Ready, "{:?}", b.fatal);
    b.check();

    let segs = b.shard.segtab();
    let mut records = 0u64;
    for seg in segs.ssd_ids_in_use() {
        let meta = segs.meta(seg).expect("in use");
        if meta.rec_total > 0 {
            assert_eq!(
                u64::from(meta.rec_total),
                meta.last_lsn - meta.first_lsn + 1,
                "{seg:?}"
            );
        }
        records += u64::from(meta.rec_total);
    }
    assert_eq!(records, b.shard.stats().recover_replayed);
    assert_eq!(total_live(&b), b.shard.stats().index_used_slots);
}

/// Segment header reread after a pause keeps `reread` and never issues a third read.
#[test]
fn replay_block_damage_after_pause_no_third_read() {
    let nbuckets = 16;
    let keys = colliding(nbuckets, 2);
    let mut d = Driver::open(new_disk(nbuckets, SSD_SEGS), nbuckets);
    for k in &keys {
        assert_eq!(d.req(put(k, b"old")), Response::Ok);
    }
    d.next_segment();
    assert_eq!(d.req(put(&keys[1], b"new")), Response::Ok);
    let mut disk = d.stop();

    // Put non-zero garbage in the block right after the tail of seg 1.
    let seg1 = ssd_offset(SegId(1), 0);
    let bytes = disk.read(seg1, SEG_SIZE);
    let used = 1 + bytes.iter().rposition(|&b| b != 0).expect("records");
    let fill = used.next_multiple_of(BLOCK as usize) as u64;
    disk.poke(seg1 + fill, &[0xCC; BLOCK as usize]);

    let mut b = Driver::start(disk, WALL, nbuckets);
    let mut seg1_reads = 0;
    while let Some(at) = b.io.iter().position(|io| !io.is_record()) {
        let is_seg1 = matches!(b.io[at], Io::Boot { offset, .. } if offset == seg1);
        if is_seg1 {
            seg1_reads += 1;
            b.complete_with(at, if seg1_reads == 1 { failed } else { Ok });
        } else {
            b.complete(at);
        }
    }
    assert_eq!(seg1_reads, 2, "seg1 reread happens on first failure");
    // Complete record reads so walk resumes and finishes seg1.
    while !b.io.is_empty() {
        let is_seg1 = matches!(b.io[0], Io::Boot { offset, .. } if offset == seg1);
        if is_seg1 {
            seg1_reads += 1;
            b.complete(0);
        } else {
            b.complete(0);
        }
    }
    assert_eq!(b.shard.phase(), Phase::Ready, "{:?}", b.fatal);
    assert_eq!(seg1_reads, 2, "must not read seg1 a third time");
    b.check();
}

/// PUT ending in ERR_FULL due to SSD reserve leaves colliding slots untouched.
#[test]
fn put_err_full_ssd_does_not_touch_candidates_or_counters() {
    let nbuckets = 16;
    let keys = colliding(nbuckets, 2);
    let mut d = Driver::open(new_disk(nbuckets, SSD_SEGS), nbuckets);
    assert_eq!(d.req(put(&keys[0], b"old0")), Response::Ok);
    d.next_segment();
    // Fill until reserve triggers ERR_FULL.
    let mut i = 0u32;
    let val = vec![0x55u8; VAL_MAX];
    loop {
        let k = format!("fill_{i}").into_bytes();
        let resp = d.req(put(&k, &val));
        if resp == Response::ErrFull {
            break;
        }
        assert_eq!(resp, Response::Ok);
        i += 1;
        assert!(i < 10_000, "expected ERR_FULL");
    }
    let before = d.shard.stats().clone();
    let live_before = total_live(&d);
    let reads_before = d.io.len();
    assert_eq!(d.req(put(&keys[1], b"new1")), Response::ErrFull);
    assert_eq!(d.io.len(), reads_before);
    assert_eq!(d.shard.stats().err_corrupt, before.err_corrupt);
    assert_eq!(d.shard.stats().ssd_reads_verify, before.ssd_reads_verify);
    assert_eq!(d.shard.stats().index_used_slots, before.index_used_slots);
    assert_eq!(total_live(&d), live_before);
    d.check();
}
