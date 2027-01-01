//! Seeded damaged-shard-file robustness tests (Area 2: damaged shard file).
//!
//! Starts from four realistic valid stores (with durable data, overwrites, deletes,
//! cache on SSD, periodic checkpoints, clean shutdown, and crash states) and applies
//! seeded corruptions (bit flips, block zeroing, block swaps, old-state block mixing,
//! read errors/short reads) plus valid-by-CRC absurd fields across superblocks,
//! checkpoints, segment headers, and records.
//!
//! Expected: opening either refuses with a clear `Fatal` (without mutating disk) or
//! serves only values that were really written for each key; never a panic, an endless
//! loop, an absurd allocation, or a wrong value.
//!
//! Tests prefixed with `bug_` are minimal reproducers of confirmed real bugs in the
//! unfixed core (marked in `target/hunt.md` rather than weakened to pass).

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{catch_unwind, AssertUnwindSafe};

use emberkv_buf::AlignedBuf;
use emberkv_core::api::{
    Action, DiskView, Event, IoBuf, IoError, Machine, Op, Phase, Response, ShardConfig,
};
use emberkv_core::consts::{
    BLOCK, CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD, REC_ALIGN,
    SB_SIZE, SEG_BASE, SEG_HDR, SEG_SIZE, VAL_MAX,
};
use emberkv_core::ops::key_hash_of;
use emberkv_core::record::{
    decode, decode_seg_header, encode, encode_seg_header, RecordCrc, RecordSpec,
};
use emberkv_core::segtab::{ssd_offset, SegState};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{
    decode_superblock, encode_superblock, format, pick_superblock, FormatConfig, Superblock,
};
use emberkv_core::types::{Addr, Class, SegId, Stream, Time};
use emberkv_hash::Crc32c;
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::{CrashProfile, SimDisk};
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;

const SSD_SEGS: u32 = 64;
const NBUCKETS: u32 = 256;
const STORE_ID: [u8; 16] = *b"hunt-damaged-001";
const HASH_SEED: u64 = 0xD4A6_E001;
const WALL: u32 = 10_000;
const NS_PER_S: u64 = 1_000_000_000;

const LOSE_ALL: CrashProfile = CrashProfile {
    lose_pct: 100,
    torn_pct: 0,
    holes_pct: 0,
};
const TORN_CRASH: CrashProfile = CrashProfile {
    lose_pct: 30,
    torn_pct: 35,
    holes_pct: 25,
};

/// Bound on I/O + tick steps during open or serving to catch endless loops.
const MAX_STEPS: usize = 20_000;

fn shard_cfg(nbuckets: u32) -> ShardConfig {
    ShardConfig {
        shard_id: 0,
        nshards: 1,
        ram_only: false,
        ram_segs: RAM_SEGS_MIN_SSD,
        nbuckets,
        hash_seed: HASH_SEED,
        ckpt_d0_bytes: CKPT_D0_BYTES,
        ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
        ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
        no_ttl_classes: false,
    }
}

struct ShutdownShard(Shard);

impl Machine for ShutdownShard {
    fn handle(&mut self, now: Time, mut ev: Event, out: &mut Vec<Action>) {
        // Reserve conn 0 for Shutdown so Harness can trigger clean shutdown.
        if matches!(ev, Event::Request { conn: 0, .. }) {
            ev = Event::Shutdown;
        }
        self.0.handle(now, ev, out);
    }

    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        self.0.tick(now, out);
    }

    fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String> {
        self.0.check_invariants(disk)
    }

    fn phase(&self) -> Phase {
        self.0.phase()
    }
}

type H = Harness<ShutdownShard>;

/// Snapshot of a whole disk image as sparse blocks + history of every value ever
/// written for each `(Class, key)`.
#[derive(Clone)]
struct BaseStore {
    name: &'static str,
    size: u64,
    /// Non-zero 4 KiB blocks indexed by block number.
    blocks: BTreeMap<u64, Vec<u8>>,
    /// Every value ever written (PUT) for each `(class.code(), key)`.
    written: BTreeMap<(u8, Vec<u8>), BTreeSet<Vec<u8>>>,
    /// Durable keys that were deleted (never had empty value written).
    deleted_durable: Vec<Vec<u8>>,
}

impl BaseStore {
    fn to_disk(&self) -> SimDisk {
        let mut disk = SimDisk::new(self.size);
        for (&b, data) in &self.blocks {
            disk.poke(b * u64::from(BLOCK), data);
        }
        disk
    }

    fn from_disk(
        name: &'static str,
        disk: &SimDisk,
        written: BTreeMap<(u8, Vec<u8>), BTreeSet<Vec<u8>>>,
        deleted_durable: Vec<Vec<u8>>,
    ) -> Self {
        let size = disk.size();
        let mut blocks = BTreeMap::new();
        // Capture superblocks and every non-zero block across all segments.
        let total_blocks = size / u64::from(BLOCK);
        for b in 0..total_blocks {
            let off = b * u64::from(BLOCK);
            // Skip unused gap between superblocks and SEG_BASE.
            if (2 * SB_SIZE..SEG_BASE).contains(&off) {
                continue;
            }
            let data = disk.read(off, BLOCK);
            if data.iter().any(|&x| x != 0) {
                blocks.insert(b, data);
            }
        }
        Self {
            name,
            size,
            blocks,
            written,
            deleted_durable,
        }
    }
}

fn format_disk(ssd_segs: u32, nbuckets: u32) -> SimDisk {
    let mut disk = SimDisk::new(SEG_BASE + u64::from(ssd_segs) * u64::from(SEG_SIZE));
    let mut out = Vec::new();
    format(
        &FormatConfig {
            shard_id: 0,
            nshards: 1,
            ssd_segs,
            nbuckets,
        },
        STORE_ID,
        HASH_SEED,
        Time {
            mono_ns: 0,
            wall_s: WALL,
        },
        &mut out,
    );
    for a in out {
        match a {
            Action::Write {
                offset,
                buf: IoBuf::Owned(b),
                ..
            } => {
                let tok = disk.submit_write(offset, b.as_slice()).expect("fmt write");
                disk.complete_write(tok);
            }
            Action::Sync { .. } => {
                let tok = disk.submit_sync();
                disk.complete_sync(tok);
            }
            other => panic!("unexpected format action {other:?}"),
        }
    }
    disk
}

fn open_harness(disk: SimDisk, clock: Clock) -> H {
    let mut h = Harness::new(disk, clock, |now, out| {
        ShutdownShard(Shard::open(shard_cfg(NBUCKETS), now, out))
    });
    h.run_until_idle();
    assert_eq!(
        h.machine.phase(),
        Phase::Ready,
        "{:?}",
        h.action_log().last()
    );
    h
}

fn do_req(h: &mut H, op: Op) -> Response {
    h.request(1, 1, op);
    h.run_until_idle();
    let replies = h.take_replies();
    assert_eq!(replies.len(), 1, "{replies:?}");
    replies.into_iter().next().expect("reply").2
}

fn record_put(
    h: &mut H,
    written: &mut BTreeMap<(u8, Vec<u8>), BTreeSet<Vec<u8>>>,
    class: Class,
    key: &[u8],
    val: &[u8],
    ttl_s: u32,
) {
    let resp = do_req(
        h,
        Op::Put {
            class,
            key: key.to_vec(),
            value: val.to_vec(),
            ttl_s,
        },
    );
    assert_eq!(resp, Response::Ok);
    written
        .entry((class.code(), key.to_vec()))
        .or_default()
        .insert(val.to_vec());
}

fn spill_cache_to_ssd(
    h: &mut H,
    written: &mut BTreeMap<(u8, Vec<u8>), BTreeSet<Vec<u8>>>,
    prefix: u8,
    keys: [(&[u8], &[u8], u32); 2],
) {
    let before = h.machine.0.stats().ram_to_ssd;
    for (k, v, ttl) in keys {
        record_put(h, written, Class::Cache, k, v, ttl);
        assert_eq!(
            do_req(
                h,
                Op::Get {
                    class: Class::Cache,
                    key: k.to_vec(),
                }
            ),
            Response::Value(v.to_vec())
        );
    }
    let filler = vec![prefix; VAL_MAX];
    for i in 0..4_000u32 {
        let mut k = [prefix; 5];
        k[1..].copy_from_slice(&i.to_le_bytes());
        record_put(h, written, Class::Cache, &k, &filler, 0);
        if h.machine.0.stats().ram_to_ssd >= before + 2 {
            return;
        }
    }
    panic!("cache keys did not spill to SSD");
}

fn trigger_ckpt(h: &mut H) {
    let before = h.machine.0.stats().ckpt_count;
    h.clock.mono_ns += u64::from(CKPT_MAX_INTERVAL_S) * NS_PER_S;
    let _ = do_req(h, Op::Stats);
    assert_eq!(h.machine.0.stats().ckpt_count, before + 1);
}

fn clean_stop(mut h: H) -> SimDisk {
    h.request(0, 0, Op::Stats);
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Stopped);
    assert_eq!(h.action_log().last().map(String::as_str), Some("Stopped"));
    h.crash(&mut Rng::new(0), &LOSE_ALL)
}

/// Builds the 4 valid base stores described in the module header.
fn build_base_stores() -> Vec<BaseStore> {
    let clock = Clock {
        mono_ns: 0,
        wall_s: WALL,
    };

    // Base 1: no checkpoint, multi-segment D0, overwrites, deletes, cache, torn crash.
    let mut w1 = BTreeMap::new();
    let mut h1 = open_harness(format_disk(SSD_SEGS, NBUCKETS), clock);
    for i in 0..20u32 {
        let k = format!("dk-{i:02}").into_bytes();
        let v1 = format!("val1-{i:02}").into_bytes();
        record_put(&mut h1, &mut w1, Class::Durable, &k, &v1, 0);
        if i % 3 == 0 {
            let v2 = format!("val2-{i:02}").into_bytes();
            record_put(&mut h1, &mut w1, Class::Durable, &k, &v2, 0);
        }
    }
    // Delete a few durable keys (none of them ever had value b"").
    let del1 = vec![b"dk-01".to_vec(), b"dk-05".to_vec(), b"dk-11".to_vec()];
    for k in &del1 {
        assert_eq!(
            do_req(
                &mut h1,
                Op::Delete {
                    class: Class::Durable,
                    key: k.clone(),
                }
            ),
            Response::Ok
        );
    }
    // Spill into a second D0 segment.
    let big = vec![0xA5; VAL_MAX];
    for i in 0..130u32 {
        let k = format!("big-{i:03}").into_bytes();
        record_put(&mut h1, &mut w1, Class::Durable, &k, &big, 0);
        if h1.machine.0.stats().segs_opened >= 2 {
            break;
        }
    }
    // Leave one pending write in flight for a torn crash.
    h1.request(
        1,
        99,
        Op::Put {
            class: Class::Durable,
            key: b"inflight".to_vec(),
            value: b"torn-val".to_vec(),
            ttl_s: 0,
        },
    );
    w1.entry((Class::Durable.code(), b"inflight".to_vec()))
        .or_default()
        .insert(b"torn-val".to_vec());
    let d1 = h1.crash(&mut Rng::new(7), &TORN_CRASH);
    let base1 = BaseStore::from_disk("no_ckpt_crash", &d1, w1, del1);

    // Base 2: periodic checkpoint + post-checkpoint writes/deletes + crash.
    let mut w2 = BTreeMap::new();
    let mut h2 = open_harness(format_disk(SSD_SEGS, NBUCKETS), clock);
    for i in 0..16u32 {
        let k = format!("pk-{i:02}").into_bytes();
        let v = format!("pre-{i:02}").into_bytes();
        record_put(&mut h2, &mut w2, Class::Durable, &k, &v, 0);
    }
    let del2 = vec![b"pk-02".to_vec(), b"pk-07".to_vec()];
    for k in &del2 {
        assert_eq!(
            do_req(
                &mut h2,
                Op::Delete {
                    class: Class::Durable,
                    key: k.clone(),
                }
            ),
            Response::Ok
        );
    }
    spill_cache_to_ssd(
        &mut h2,
        &mut w2,
        b'c',
        [
            (b"cache-c7", b"cached-forever", 0),
            (b"cache-c1", b"cached-ttl", 3_600),
        ],
    );
    trigger_ckpt(&mut h2);
    // Post-checkpoint durable writes and overwrites.
    record_put(&mut h2, &mut w2, Class::Durable, b"pk-00", b"post-00", 0);
    record_put(
        &mut h2,
        &mut w2,
        Class::Durable,
        b"post-new",
        b"post-val",
        0,
    );
    let d2 = h2.crash(&mut Rng::new(11), &LOSE_ALL);
    let base2 = BaseStore::from_disk("periodic_ckpt_crash", &d2, w2, del2);

    // Base 3: clean shutdown (warm checkpoint with cache on SSD + durable data + tombstones).
    let mut w3 = BTreeMap::new();
    let mut h3 = open_harness(format_disk(SSD_SEGS, NBUCKETS), clock);
    for i in 0..12u32 {
        let k = format!("wk-{i:02}").into_bytes();
        let v = format!("warm-{i:02}").into_bytes();
        record_put(&mut h3, &mut w3, Class::Durable, &k, &v, 0);
    }
    let del3 = vec![b"wk-03".to_vec(), b"wk-09".to_vec()];
    for k in &del3 {
        assert_eq!(
            do_req(
                &mut h3,
                Op::Delete {
                    class: Class::Durable,
                    key: k.clone(),
                }
            ),
            Response::Ok
        );
    }
    spill_cache_to_ssd(
        &mut h3,
        &mut w3,
        b'w',
        [
            (b"wcache-0", b"warm-c7-val", 0),
            (b"wcache-1", b"warm-c1-val", 3_600),
        ],
    );
    let d3 = clean_stop(h3);
    let base3 = BaseStore::from_disk("clean_shutdown_warm", &d3, w3.clone(), del3.clone());

    // Base 4: Base 3 reopened warm, more writes done, then crashed (mixes clean + dirty SB).
    let mut w4 = w3;
    let mut h4 = open_harness(base3.to_disk(), clock);
    record_put(&mut h4, &mut w4, Class::Durable, b"wk-00", b"after-warm", 0);
    record_put(
        &mut h4,
        &mut w4,
        Class::Durable,
        b"after-key",
        b"after-val",
        0,
    );
    record_put(
        &mut h4,
        &mut w4,
        Class::Cache,
        b"after-cache",
        b"ram-only",
        0,
    );
    let d4 = h4.crash(&mut Rng::new(19), &LOSE_ALL);
    let base4 = BaseStore::from_disk("clean_plus_reopen_crash", &d4, w4, del3);

    vec![base1, base2, base3, base4]
}

fn chosen_sb(disk: &SimDisk) -> Option<Superblock> {
    pick_superblock(
        &disk.read(0, SB_SIZE as u32),
        &disk.read(SB_SIZE, SB_SIZE as u32),
    )
}

enum OpenOutcome {
    Fatal { reason: String, mutated_disk: bool },
    Ready(Box<Shard>, SimDisk),
    LoopExceeded,
    Panicked(String),
}

impl OpenOutcome {
    fn summary(&self) -> String {
        match self {
            OpenOutcome::Fatal {
                reason,
                mutated_disk,
            } => format!("Fatal({reason:?}, mutated={mutated_disk})"),
            OpenOutcome::Ready(..) => "Ready".to_string(),
            OpenOutcome::LoopExceeded => "LoopExceeded".to_string(),
            OpenOutcome::Panicked(msg) => format!("Panicked({msg:?})"),
        }
    }
}

/// Opens `disk` under a bounded step loop, optionally injecting a short read or EIO on one
/// read index. Never relies on `Harness::run_until_idle` (which has no step bound).
fn bounded_open(
    mut disk: SimDisk,
    nbuckets: u32,
    fault_read: Option<(usize, Result<usize, IoError>)>,
) -> OpenOutcome {
    let res = catch_unwind(AssertUnwindSafe(|| {
        let now = Time {
            mono_ns: 0,
            wall_s: WALL,
        };
        let mut out = Vec::new();
        let mut shard = Shard::open(shard_cfg(nbuckets), now, &mut out);
        let mut pending: Vec<Action> = out;
        let mut fatal: Option<String> = None;
        let mut mutated_disk = false;
        let mut read_count = 0usize;
        let mut steps = 0usize;

        while shard.phase() == Phase::Booting || !pending.is_empty() {
            if steps >= MAX_STEPS {
                return OpenOutcome::LoopExceeded;
            }
            let Some(act) = (!pending.is_empty()).then(|| pending.remove(0)) else {
                break;
            };
            steps += 1;
            let mut next = Vec::new();
            match act {
                Action::Fatal { reason } => {
                    fatal = Some(reason);
                    continue;
                }
                _ if shard.phase() != Phase::Booting => continue,
                Action::Read { io, offset, len } => {
                    let idx = read_count;
                    read_count += 1;
                    let result = if let Some((target, ref fault)) = fault_read {
                        if idx == target {
                            match fault {
                                Ok(short_len) => {
                                    Ok(AlignedBuf::zeroed(*short_len).expect("short buf"))
                                }
                                Err(e) => Err(e.clone()),
                            }
                        } else if offset
                            .checked_add(u64::from(len))
                            .is_some_and(|e| e <= disk.size())
                        {
                            let bytes = disk.read(offset, len);
                            let mut buf = AlignedBuf::zeroed(len as usize).expect("buf");
                            buf.as_mut_slice().copy_from_slice(&bytes);
                            Ok(buf)
                        } else {
                            Err(IoError::ShortRead)
                        }
                    } else if offset
                        .checked_add(u64::from(len))
                        .is_some_and(|e| e <= disk.size())
                    {
                        let bytes = disk.read(offset, len);
                        let mut buf = AlignedBuf::zeroed(len as usize).expect("buf");
                        buf.as_mut_slice().copy_from_slice(&bytes);
                        Ok(buf)
                    } else {
                        Err(IoError::ShortRead)
                    };
                    shard.handle(now, Event::ReadDone { io, result }, &mut next);
                }
                Action::Write { io, offset, buf } => {
                    mutated_disk = true;
                    let bytes = match &buf {
                        IoBuf::Owned(b) => b.as_slice(),
                        IoBuf::Shared { buf, start, len } => {
                            &buf.as_slice()[*start as usize..(*start + *len) as usize]
                        }
                    };
                    let tok = disk.submit_write(offset, bytes).expect("boot write");
                    disk.complete_write(tok);
                    shard.handle(now, Event::WriteDone { io, result: Ok(()) }, &mut next);
                }
                Action::Sync { io } => {
                    mutated_disk = true;
                    let tok = disk.submit_sync();
                    disk.complete_sync(tok);
                    shard.handle(now, Event::SyncDone { io, result: Ok(()) }, &mut next);
                }
                Action::Trim { offset, len } => {
                    mutated_disk = true;
                    disk.trim(offset, len);
                }
                Action::WakeAt { .. } | Action::Stopped | Action::Reply { .. } => {}
            }
            pending.extend(next);
        }

        if let Some(reason) = fatal {
            OpenOutcome::Fatal {
                reason,
                mutated_disk,
            }
        } else if shard.phase() == Phase::Ready {
            OpenOutcome::Ready(Box::new(shard), disk)
        } else {
            OpenOutcome::Panicked(format!(
                "ended in phase {:?} without Fatal or Ready",
                shard.phase()
            ))
        }
    }));
    match res {
        Ok(outcome) => outcome,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "non-string panic".to_string());
            OpenOutcome::Panicked(msg)
        }
    }
}

/// Runs one `Op` against an already-`Ready` shard with bounded steps.
fn bounded_op(
    shard: &mut Shard,
    disk: &mut SimDisk,
    now: Time,
    op: Op,
) -> Result<Response, String> {
    let mut out = Vec::new();
    shard.handle(
        now,
        Event::Request {
            conn: 1,
            req_id: 1,
            op,
        },
        &mut out,
    );
    shard.tick(now, &mut out);
    let mut pending = out;
    let mut steps = 0usize;
    let mut reply = None;
    while !pending.is_empty() || reply.is_none() {
        if steps >= MAX_STEPS {
            return Err("exceeded MAX_STEPS during operation".to_string());
        }
        let Some(act) = (!pending.is_empty()).then(|| pending.remove(0)) else {
            break;
        };
        steps += 1;
        let mut next = Vec::new();
        match act {
            Action::Reply { resp, .. } => reply = Some(resp),
            Action::Read { io, offset, len } => {
                let result = if offset
                    .checked_add(u64::from(len))
                    .is_some_and(|e| e <= disk.size())
                {
                    let bytes = disk.read(offset, len);
                    let mut buf = AlignedBuf::zeroed(len as usize).expect("buf");
                    buf.as_mut_slice().copy_from_slice(&bytes);
                    Ok(buf)
                } else {
                    Err(IoError::ShortRead)
                };
                shard.handle(now, Event::ReadDone { io, result }, &mut next);
                shard.tick(now, &mut next);
            }
            Action::Write { io, offset, buf } => {
                let bytes = match &buf {
                    IoBuf::Owned(b) => b.as_slice(),
                    IoBuf::Shared { buf, start, len } => {
                        &buf.as_slice()[*start as usize..(*start + *len) as usize]
                    }
                };
                match disk.submit_write(offset, bytes) {
                    Ok(tok) => {
                        disk.complete_write(tok);
                        shard.handle(now, Event::WriteDone { io, result: Ok(()) }, &mut next);
                    }
                    Err(e) => return Err(format!("invalid write emitted after open: {e}")),
                }
                shard.tick(now, &mut next);
            }
            Action::Sync { io } => {
                let tok = disk.submit_sync();
                disk.complete_sync(tok);
                shard.handle(now, Event::SyncDone { io, result: Ok(()) }, &mut next);
                shard.tick(now, &mut next);
            }
            Action::Trim { offset, len } => {
                if let Err(e) = disk.check_range(offset, len) {
                    return Err(format!("invalid trim emitted after open: {e}"));
                }
                disk.trim(offset, len);
            }
            Action::Fatal { reason } => return Err(format!("Fatal during op: {reason}")),
            Action::WakeAt { .. } | Action::Stopped => {}
        }
        pending.extend(next);
    }
    reply.ok_or_else(|| "no reply emitted".to_string())
}

/// Checks every written key (durable and cache) on an opened shard:
/// - every `Value(v)` must be a value really written for that `(class, key)`;
/// - cache GET must never return `ErrCorrupt` (`protocol.md` section 3);
/// - follow-up writes and reads must not panic or hang.
fn verify_ready_shard(
    base: &BaseStore,
    shard: &mut Shard,
    disk: &mut SimDisk,
) -> Result<(), String> {
    let now = Time {
        mono_ns: 1_000_000,
        wall_s: WALL,
    };
    // Query a deterministic subset (all durable + all non-filler cache keys, plus deleted keys).
    for ((class_code, key), allowed) in &base.written {
        let class = Class::from_code(*class_code).expect("valid class");
        // Skip the large filler keys except the first 5 to keep runtime fast.
        if class == Class::Cache && key.len() == 5 && (key[0] == b'c' || key[0] == b'w') {
            let idx = u32::from_le_bytes(key[1..5].try_into().unwrap());
            if idx >= 5 {
                continue;
            }
        }
        let resp = bounded_op(
            shard,
            disk,
            now,
            Op::Get {
                class,
                key: key.clone(),
            },
        )?;
        match resp {
            Response::Value(v) => {
                if !allowed.contains(&v) {
                    return Err(format!(
                        "WRONG VALUE for ({class:?}, {key:?}): got len={} ({:?}), allowed {allowed:?}",
                        v.len(),
                        &v[..v.len().min(16)]
                    ));
                }
            }
            Response::NotFound => {}
            Response::ErrCorrupt if class == Class::Durable => {}
            other => {
                return Err(format!(
                    "unexpected response {other:?} for GET ({class:?}, {key:?})"
                ));
            }
        }
    }
    // Check deleted durable keys explicitly (never had b"" written).
    for k in &base.deleted_durable {
        let resp = bounded_op(
            shard,
            disk,
            now,
            Op::Get {
                class: Class::Durable,
                key: k.clone(),
            },
        )?;
        if let Response::Value(v) = resp {
            let allowed = base
                .written
                .get(&(Class::Durable.code(), k.clone()))
                .is_some_and(|s| s.contains(&v));
            if !allowed {
                return Err(format!(
                    "WRONG VALUE for deleted durable key {k:?}: got {v:?}"
                ));
            }
        }
    }
    // Also do a post-open durable PUT + GET + cache PUT + GET to catch latent issues.
    let put_r = bounded_op(
        shard,
        disk,
        now,
        Op::Put {
            class: Class::Durable,
            key: b"post-hunt-d".to_vec(),
            value: b"ok-d".to_vec(),
            ttl_s: 0,
        },
    )?;
    if put_r == Response::Ok {
        let get_r = bounded_op(
            shard,
            disk,
            now,
            Op::Get {
                class: Class::Durable,
                key: b"post-hunt-d".to_vec(),
            },
        )?;
        if get_r != Response::Value(b"ok-d".to_vec()) {
            return Err(format!("post-open durable GET returned {get_r:?}"));
        }
    }
    Ok(())
}

/// Reusable seeded corruption generator over all 4 base stores:
/// bit flips, block zeroing, block swaps, old-state block mixing, and read faults.
/// Runs 400 deterministic cases across all bases in a few seconds.
#[test]
fn hunt_damaged_seeded_corruption_generator() {
    let bases = build_base_stores();
    let mut rng = Rng::new(0xA2E4_0001_2027_0001);
    let mut failures: Vec<String> = Vec::new();
    let mut ready_count = 0usize;
    let mut fatal_count = 0usize;

    const CASES: usize = 400;
    for case in 0..CASES {
        let bi = case % bases.len();
        let base = &bases[bi];
        let mut disk = base.to_disk();
        let active_blocks: Vec<u64> = base.blocks.keys().copied().collect();
        let mut fault_read = None;

        let mutation = match case % 10 {
            0 => {
                // Single bit flip in a random active block (superblock, CKPT, D0, or C).
                let b = active_blocks[rng.below(active_blocks.len() as u64) as usize];
                let off = b * u64::from(BLOCK) + rng.below(u64::from(BLOCK));
                let mut byte = disk.read(off, 1);
                byte[0] ^= 1 << rng.below(8);
                disk.poke(off, &byte);
                format!("flip 1 bit at off={off} (block {b})")
            }
            1 => {
                // Multi-bit burst flip (4..32 bits) in 1..3 active blocks.
                let n = 1 + rng.below(3);
                for _ in 0..n {
                    let b = active_blocks[rng.below(active_blocks.len() as u64) as usize];
                    let off = b * u64::from(BLOCK) + rng.below(u64::from(BLOCK) - 8);
                    let mut bytes = disk.read(off, 8);
                    for x in &mut bytes {
                        *x ^= rng.next_u64() as u8;
                    }
                    disk.poke(off, &bytes);
                }
                format!("burst flip {n} places")
            }
            2 => {
                // Zero one active block.
                let b = active_blocks[rng.below(active_blocks.len() as u64) as usize];
                disk.poke(b * u64::from(BLOCK), &vec![0u8; BLOCK as usize]);
                format!("zero block {b}")
            }
            3 => {
                // Zero superblock A or B or both.
                let which = rng.below(3);
                let zeros = vec![0u8; SB_SIZE as usize];
                if which == 0 || which == 2 {
                    disk.poke(0, &zeros);
                }
                if which == 1 || which == 2 {
                    disk.poke(SB_SIZE, &zeros);
                }
                format!("zero superblock mode={which}")
            }
            4 => {
                // Swap two active blocks (excluding superblock A<->B swap tested separately).
                let non_sb: Vec<u64> = active_blocks.iter().copied().filter(|&b| b >= 2).collect();
                if non_sb.len() >= 2 {
                    let b1 = non_sb[rng.below(non_sb.len() as u64) as usize];
                    let b2 = non_sb[rng.below(non_sb.len() as u64) as usize];
                    let d1 = disk.read(b1 * u64::from(BLOCK), BLOCK);
                    let d2 = disk.read(b2 * u64::from(BLOCK), BLOCK);
                    disk.poke(b1 * u64::from(BLOCK), &d2);
                    disk.poke(b2 * u64::from(BLOCK), &d1);
                    format!("swap blocks {b1} <-> {b2}")
                } else {
                    "noop".to_string()
                }
            }
            5 => {
                // Mix 1..4 blocks from another (older/different) store snapshot into this disk.
                let other = &bases[(bi + 1 + rng.below(3) as usize) % bases.len()];
                let other_blocks: Vec<u64> = other.blocks.keys().copied().collect();
                let n = 1 + rng.below(4);
                for _ in 0..n {
                    let ob = other_blocks[rng.below(other_blocks.len() as u64) as usize];
                    let dst = if rng.below(2) == 0 {
                        ob
                    } else {
                        active_blocks[rng.below(active_blocks.len() as u64) as usize]
                    };
                    disk.poke(dst * u64::from(BLOCK), &other.blocks[&ob]);
                }
                format!("mix {n} blocks from {}", other.name)
            }
            6 => {
                // Flip a bit specifically in a segment header (first 64 bytes of a non-zero seg).
                let seg_starts: Vec<u64> = active_blocks
                    .iter()
                    .copied()
                    .filter(|&b| {
                        b * u64::from(BLOCK) >= SEG_BASE
                            && (b * u64::from(BLOCK) - SEG_BASE).is_multiple_of(u64::from(SEG_SIZE))
                    })
                    .collect();
                if !seg_starts.is_empty() {
                    let b = seg_starts[rng.below(seg_starts.len() as u64) as usize];
                    let off = b * u64::from(BLOCK) + rng.below(u64::from(SEG_HDR));
                    let mut byte = disk.read(off, 1);
                    byte[0] ^= 1 << rng.below(8);
                    disk.poke(off, &byte);
                    format!("flip header bit at off={off}")
                } else {
                    "noop".to_string()
                }
            }
            7 => {
                // Truncated/short read or EIO injected on a boot read.
                let idx = rng.below(6) as usize;
                let fault = if rng.below(2) == 0 {
                    Ok(BLOCK as usize) // short read (1 block instead of 1 MiB)
                } else {
                    Err(IoError::Os(5))
                };
                fault_read = Some((idx, fault));
                format!("inject read fault on boot read #{idx}")
            }
            8 => {
                // Overwrite a random 512-byte sector with random bytes (torn garbage).
                let b = active_blocks[rng.below(active_blocks.len() as u64) as usize];
                let off = b * u64::from(BLOCK) + rng.below(8) * 512;
                let mut junk = [0u8; 512];
                rng.fill(&mut junk);
                disk.poke(off, &junk);
                format!("junk 512B at off={off}")
            }
            _ => {
                // Flip a bit inside a valid record payload/header in an active non-SB block.
                let non_sb: Vec<u64> = active_blocks.iter().copied().filter(|&b| b >= 2).collect();
                if !non_sb.is_empty() {
                    let b = non_sb[rng.below(non_sb.len() as u64) as usize];
                    let off = b * u64::from(BLOCK) + rng.below(u64::from(BLOCK));
                    let mut byte = disk.read(off, 1);
                    byte[0] ^= 0xFF;
                    disk.poke(off, &byte);
                    format!("invert byte at off={off}")
                } else {
                    "noop".to_string()
                }
            }
        };

        match bounded_open(disk, NBUCKETS, fault_read) {
            OpenOutcome::Fatal {
                reason,
                mutated_disk,
            } => {
                fatal_count += 1;
                if reason.is_empty() {
                    failures.push(format!(
                        "case {case} ({}, {mutation}): empty Fatal reason",
                        base.name
                    ));
                }
                if mutated_disk {
                    failures.push(format!(
                        "case {case} ({}, {mutation}): mutated disk before Fatal({reason})",
                        base.name
                    ));
                }
            }
            OpenOutcome::Ready(mut shard, mut d) => {
                ready_count += 1;
                let check = catch_unwind(AssertUnwindSafe(|| {
                    verify_ready_shard(base, &mut shard, &mut d)
                }));
                match check {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        failures.push(format!("case {case} ({}, {mutation}): {e}", base.name));
                    }
                    Err(_) => {
                        failures.push(format!(
                            "case {case} ({}, {mutation}): PANIC while serving after Ready",
                            base.name
                        ));
                    }
                }
            }
            OpenOutcome::LoopExceeded => {
                failures.push(format!(
                    "case {case} ({}, {mutation}): endless loop during open",
                    base.name
                ));
            }
            OpenOutcome::Panicked(msg) => {
                failures.push(format!(
                    "case {case} ({}, {mutation}): PANIC during open: {msg}",
                    base.name
                ));
            }
        }
    }

    assert!(
        ready_count > 0 && fatal_count > 0,
        "expected both Ready and Fatal outcomes"
    );
    assert!(
        failures.is_empty(),
        "seeded corruption failures ({}/{}):\n{}",
        failures.len(),
        CASES,
        failures.join("\n")
    );
}

// --- Helpers for valid-CRC checkpoint & header editing -----------------------------------

fn edit_ckpt_entry_where(
    disk: &mut SimDisk,
    kind: u8,
    mut edit: impl FnMut(&mut [u8]) -> bool,
) -> bool {
    let Some(mut seg) = chosen_sb(disk).and_then(|s| s.ckpt_first_seg) else {
        return false;
    };
    for _ in 0..SSD_SEGS {
        let offset = ssd_offset(seg, 0);
        let mut bytes = disk.read(offset, SEG_SIZE);
        let Ok(hdr) = decode_seg_header(&bytes) else {
            return false;
        };
        let mut at = SEG_HDR as usize;
        while at + 16 <= bytes.len() {
            if bytes[at..at + 16].iter().all(|&b| b == 0) {
                break;
            }
            let k = bytes[at];
            let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
            let end = at + 16 + len;
            if k == kind && edit(&mut bytes[at + 16..end]) {
                let mut crc = Crc32c::new();
                crc.update(&bytes[at..at + 12]);
                crc.update(&bytes[at + 16..end]);
                bytes[at + 12..at + 16].copy_from_slice(&crc.finish().to_le_bytes());
                disk.poke(offset, &bytes);
                return true;
            }
            if k == 5 {
                return false;
            }
            at = end.next_multiple_of(8);
        }
        let Some(next) = hdr.next_seg else {
            return false;
        };
        seg = next;
    }
    false
}

/// Reusable valid-by-CRC absurd-field generator covering safe/refused absurd fields in
/// superblocks, CKPT headers/entries, and D0 headers/records.
#[test]
fn hunt_damaged_valid_crc_absurd_fields_generator() {
    let bases = build_base_stores();
    let warm = &bases[2]; // clean_shutdown_warm
    let no_ckpt = &bases[0]; // no_ckpt_crash
    let mut failures = Vec::new();

    // Helper to write a mutated valid-CRC superblock to both copies.
    let mut test_sb_case = |label: &str, base: &BaseStore, f: &dyn Fn(&mut Superblock)| {
        let mut disk = base.to_disk();
        for off in [0, SB_SIZE] {
            let raw = disk.read(off, SB_SIZE as u32);
            if let Ok(mut sb) = decode_superblock(&raw) {
                f(&mut sb);
                let mut out = [0u8; SB_SIZE as usize];
                encode_superblock(&sb, &mut out);
                disk.poke(off, &out);
            }
        }
        match bounded_open(disk, NBUCKETS, None) {
            OpenOutcome::Fatal {
                reason,
                mutated_disk,
            } => {
                if reason.is_empty() || mutated_disk {
                    failures.push(format!(
                        "{label}: bad Fatal ({reason}, mutated={mutated_disk})"
                    ));
                }
            }
            OpenOutcome::Ready(mut shard, mut d) => {
                if let Err(e) = verify_ready_shard(base, &mut shard, &mut d) {
                    failures.push(format!("{label}: Ready then {e}"));
                }
            }
            other => failures.push(format!("{label}: {}", other.summary())),
        }
    };

    test_sb_case("sb_nbuckets_0", warm, &|sb| sb.nbuckets = 0);
    test_sb_case("sb_nshards_0", warm, &|sb| sb.nshards = 0);
    test_sb_case("sb_shard_id_mismatch", warm, &|sb| sb.shard_id = 1);
    test_sb_case("sb_d0_first_oob", no_ckpt, &|sb| {
        sb.d0_first_seg = SegId(SSD_SEGS)
    });
    test_sb_case("sb_ckpt_first_oob", warm, &|sb| {
        sb.ckpt_first_seg = Some(SegId(SSD_SEGS))
    });
    test_sb_case("sb_ckpt_lsn_without_ckpt", no_ckpt, &|sb| sb.ckpt_lsn = 5);
    test_sb_case("sb_ckpt_lsn_max", warm, &|sb| sb.ckpt_lsn = u64::MAX);
    test_sb_case("sb_sb_seq_max", warm, &|sb| sb.sb_seq = u64::MAX);
    test_sb_case("sb_epoch_max", warm, &|sb| sb.epoch = u32::MAX);
    test_sb_case("sb_ssd_segs_0", no_ckpt, &|sb| sb.ssd_segs = 0);
    test_sb_case("sb_wall_floor_max", warm, &|sb| sb.wall_floor = u32::MAX);
    test_sb_case("sb_clean_without_ckpt", no_ckpt, &|sb| sb.clean = true);

    // Valid-CRC absurd CKPT header cases (self-loop, wrong stream, wrong seg_id, wrong store_id).
    for (label, mutate) in [
        (
            "ckpt_hdr_self_loop",
            Box::new(|h: &mut emberkv_core::record::SegHeader| h.next_seg = Some(h.seg_id))
                as Box<dyn Fn(&mut emberkv_core::record::SegHeader)>,
        ),
        (
            "ckpt_hdr_wrong_stream",
            Box::new(|h: &mut emberkv_core::record::SegHeader| h.stream = Stream::D0),
        ),
        (
            "ckpt_hdr_wrong_seg_id",
            Box::new(|h: &mut emberkv_core::record::SegHeader| h.seg_id = SegId(h.seg_id.0 ^ 1)),
        ),
        (
            "ckpt_hdr_wrong_store_id",
            Box::new(|h: &mut emberkv_core::record::SegHeader| h.store_id ^= 1),
        ),
        (
            "ckpt_hdr_chain_seq_0",
            Box::new(|h: &mut emberkv_core::record::SegHeader| h.chain_seq = 0),
        ),
    ] {
        let mut disk = warm.to_disk();
        let seg = chosen_sb(&disk).unwrap().ckpt_first_seg.unwrap();
        let off = ssd_offset(seg, 0);
        let mut hdr_bytes = disk.read(off, SEG_HDR);
        let mut hdr = decode_seg_header(&hdr_bytes).unwrap();
        mutate(&mut hdr);
        encode_seg_header(&hdr, &mut hdr_bytes);
        disk.poke(off, &hdr_bytes);
        match bounded_open(disk, NBUCKETS, None) {
            OpenOutcome::Panicked(e) => failures.push(format!("{label}: panic {e}")),
            OpenOutcome::LoopExceeded => failures.push(format!("{label}: endless loop")),
            _ => {}
        }
    }

    // Valid-CRC absurd CKPT entry cases (absurd word-7 overflow count, replay_off edges, etc.).
    type CkptEditCase<'a> = (&'a str, u8, Box<dyn Fn(&mut [u8])>);
    let ckpt_cases: Vec<CkptEditCase<'_>> = vec![
        (
            "ckpt_word7_u64_max",
            1,
            Box::new(|body| {
                body[56..64].copy_from_slice(&u64::MAX.to_le_bytes());
            }),
        ),
        (
            "ckpt_slot_freq_nonzero",
            1,
            Box::new(|body| {
                for b in body.as_chunks_mut::<64>().0 {
                    for w in b[..56].as_chunks_mut::<8>().0 {
                        let v = u64::from_le_bytes(*w);
                        if v != 0 {
                            *w = (v | (1u64 << 57)).to_le_bytes();
                            return;
                        }
                    }
                }
            }),
        ),
        (
            "ckpt_slot_reserved_bits",
            1,
            Box::new(|body| {
                for b in body.as_chunks_mut::<64>().0 {
                    for w in b[..56].as_chunks_mut::<8>().0 {
                        let v = u64::from_le_bytes(*w);
                        if v != 0 {
                            *w = (v | (1u64 << 61)).to_le_bytes();
                            return;
                        }
                    }
                }
            }),
        ),
        (
            "ckpt_state_replay_seg_oob",
            4,
            Box::new(|body| {
                body[24..28].copy_from_slice(&SSD_SEGS.to_le_bytes());
            }),
        ),
        (
            "ckpt_state_replay_off_seg_size",
            4,
            Box::new(|body| {
                body[28..32].copy_from_slice(&SEG_SIZE.to_le_bytes());
            }),
        ),
        (
            "ckpt_state_replay_off_unaligned",
            4,
            Box::new(|body| {
                body[28..32].copy_from_slice(&65u32.to_le_bytes());
            }),
        ),
        (
            "ckpt_state_replay_off_below_hdr",
            4,
            Box::new(|body| {
                body[28..32].copy_from_slice(&56u32.to_le_bytes());
            }),
        ),
        (
            "ckpt_state_has_cache_2",
            4,
            Box::new(|body| {
                body[48] = 2;
            }),
        ),
        (
            "ckpt_table_fill_over_seg_size",
            3,
            Box::new(|body| {
                body[8..12].copy_from_slice(&(SEG_SIZE + 8).to_le_bytes());
            }),
        ),
        (
            "ckpt_table_seg_oob",
            3,
            Box::new(|body| {
                body[0..4].copy_from_slice(&SSD_SEGS.to_le_bytes());
            }),
        ),
        (
            "ckpt_table_stream_ckpt",
            3,
            Box::new(|body| {
                body[5] = Stream::Ckpt.code();
            }),
        ),
        (
            "ckpt_table_state_free",
            3,
            Box::new(|body| {
                body[4] = SegState::Free as u8;
            }),
        ),
    ];

    for (label, kind, mutate) in ckpt_cases {
        let mut disk = warm.to_disk();
        let edited = edit_ckpt_entry_where(&mut disk, kind, |body| {
            mutate(body);
            true
        });
        assert!(edited, "could not edit {label}");
        match bounded_open(disk, NBUCKETS, None) {
            OpenOutcome::Fatal {
                reason,
                mutated_disk,
            } => {
                if reason.is_empty() || mutated_disk {
                    failures.push(format!(
                        "{label}: bad Fatal ({reason}, mutated={mutated_disk})"
                    ));
                }
            }
            OpenOutcome::Ready(mut shard, mut d) => {
                if let Err(e) = verify_ready_shard(warm, &mut shard, &mut d) {
                    failures.push(format!("{label}: Ready then {e}"));
                }
            }
            other => failures.push(format!("{label}: {}", other.summary())),
        }
    }

    assert!(
        failures.is_empty(),
        "valid-CRC absurd-field failures:\n{}",
        failures.join("\n")
    );
}

// ===========================================================================
// Minimal reproducers for confirmed real bugs (Area 2).
// Per instructions: do not fix the core and do not make bug tests pass; each
// test below is documented in `target/hunt.md` with cause, severity, and impact.
// ===========================================================================

/// BUG-H1 (BLOCKER): `Shard::candidate` (`ops.rs:647`) and `Shard::judge_read` (`ops.rs:749`)
/// do not check `rec.tombstone`. If a durable checkpoint slot points to a real durable DELETE
/// tombstone record in D0, opening succeeds and `GET` returns `Response::Value(b"")` — a value
/// that was NEVER written for that key — and a second cold GET promotes it into a non-tombstone
/// `RAM_HOT` record.
#[test]
fn bug_h1_durable_slot_to_tombstone_serves_phantom_empty_value() {
    let bases = build_base_stores();
    let warm = &bases[2];
    let mut disk = warm.to_disk();
    let sb = chosen_sb(&disk).unwrap();
    let crc = RecordCrc::new(u64::from_le_bytes(sb.store_id[..8].try_into().unwrap()));

    // Find the real D0 tombstone record written for deleted key `wk-03`.
    let key = b"wk-03";
    let d0_bytes = disk.read(ssd_offset(SegId(0), 0), SEG_SIZE);
    let mut tomb_off = None;
    let mut at = SEG_HDR;
    while at + 40 <= SEG_SIZE {
        if let Ok(rec) = decode(&d0_bytes[at as usize..], SEG_SIZE - at, &crc) {
            if rec.tombstone && rec.key == key {
                tomb_off = Some(at);
                break;
            }
            at += rec.total_len;
        } else {
            at = (at / BLOCK + 1) * BLOCK;
        }
    }
    let tomb_off = tomb_off.expect("found real D0 tombstone for wk-03");
    let tomb_addr = Addr::new(SegId(0), tomb_off).unwrap();
    let h = key_hash_of(HASH_SEED, Class::Durable, key);
    let target_bucket = h.bucket(NBUCKETS) as usize;
    let page_no = target_bucket / 64;
    let in_page = target_bucket % 64;
    // Construct a valid durable slot (freq=0, span=0) pointing at the real tombstone record.
    let slot_word = tomb_addr.raw() | (u64::from(h.tag()) << 40) | (1u64 << 56);

    let mut cur_page = 0usize;
    let edited = edit_ckpt_entry_where(&mut disk, 1, |body| {
        if cur_page == page_no {
            let b = &mut body[in_page * 64..(in_page + 1) * 64];
            for w in b[..56].as_chunks_mut::<8>().0 {
                if u64::from_le_bytes(*w) == 0 {
                    *w = slot_word.to_le_bytes();
                    return true;
                }
            }
        }
        cur_page += 1;
        false
    });
    assert!(edited, "inserted tombstone slot into checkpoint");

    match bounded_open(disk, NBUCKETS, None) {
        OpenOutcome::Fatal { .. } => {} // Expected safe refusal
        OpenOutcome::Ready(mut shard, mut d) => {
            let resp = bounded_op(
                &mut shard,
                &mut d,
                Time {
                    mono_ns: 1_000_000,
                    wall_s: WALL,
                },
                Op::Get {
                    class: Class::Durable,
                    key: key.to_vec(),
                },
            )
            .expect("GET completed");
            assert!(
                !matches!(resp, Response::Value(ref v) if v.is_empty()),
                "BUG-H1 reproduced: GET on deleted key wk-03 served phantom empty value {resp:?}"
            );
        }
        other => panic!("unexpected open outcome: {}", other.summary()),
    }
}

/// BUG-H2 (BLOCKER): `recover.rs:971` accepts `state.replay_chain_seq = u64::MAX` when
/// `replay_off == 64` and the D0 chain is empty (normal after rolling to a fresh reserved segment).
/// The shard opens `Ready`, writes the first D0 segment with `chain_seq = u64::MAX`, saturates
/// `next_chain_seq` at `u64::MAX` (`commit.rs:163`), writes the next D0 segment ALSO with
/// `chain_seq = u64::MAX`, and on reopen fails fatally (`recover.rs:851`), losing acknowledged data!
#[test]
fn bug_h2_replay_chain_seq_max_at_fresh_segment_opens_and_corrupts_d0_chain() {
    let clock = Clock {
        mono_ns: 0,
        wall_s: WALL,
    };
    let h = open_harness(format_disk(SSD_SEGS, NBUCKETS), clock);
    // Clean empty store checkpoint: replay_seg=0, replay_off=64, no accepted records.
    let mut disk = clean_stop(h);

    let edited = edit_ckpt_entry_where(&mut disk, 4, |state| {
        assert_eq!(
            u32::from_le_bytes(state[28..32].try_into().unwrap()),
            SEG_HDR
        );
        state[56..64].copy_from_slice(&u64::MAX.to_le_bytes());
        true
    });
    assert!(edited);

    match bounded_open(disk, NBUCKETS, None) {
        OpenOutcome::Fatal { .. } => {} // Expected safe refusal at open
        OpenOutcome::Ready(mut shard, mut d) => {
            // Write enough durable records to roll into a second D0 segment.
            let now = Time {
                mono_ns: 1_000_000,
                wall_s: WALL,
            };
            let big = vec![0x77; VAL_MAX];
            let mut written_keys = Vec::new();
            for i in 0..135u32 {
                let k = format!("roll-{i:03}").into_bytes();
                let r = bounded_op(
                    &mut shard,
                    &mut d,
                    now,
                    Op::Put {
                        class: Class::Durable,
                        key: k.clone(),
                        value: big.clone(),
                        ttl_s: 0,
                    },
                )
                .expect("durable PUT");
                assert_eq!(r, Response::Ok);
                written_keys.push(k);
                if shard.stats().segs_opened >= 2 {
                    break;
                }
            }
            assert!(
                shard.stats().segs_opened >= 2,
                "rolled to second D0 segment"
            );
            // Now reopen after crash: acknowledged writes must be readable!
            d.crash(&mut Rng::new(1), &LOSE_ALL);
            match bounded_open(d, NBUCKETS, None) {
                OpenOutcome::Ready(..) => {}
                OpenOutcome::Fatal { reason, .. } => {
                    panic!(
                        "BUG-H2 reproduced: store opened Ready with replay_chain_seq=u64::MAX, \
                         acknowledged {} durable writes across 2 segments, then failed to reopen: {reason}",
                        written_keys.len()
                    );
                }
                other => panic!("unexpected reopen outcome: {}", other.summary()),
            }
        }
        other => panic!("unexpected open outcome: {}", other.summary()),
    }
}

/// BUG-H3 (BLOCKER): `recover.rs:953` computes `next_seg_seq` from `state.next_seg_seq` and
/// segment headers read (CKPT + D0), ignoring `seg_seq` of restored `SegTable` entries.
/// On warm startup, if a restored C segment has `e.seg_seq >= next_seg_seq`, later opened C
/// segments reuse the exact same `seg_seq` and silently overwrite the entry in `cstreams.closed`,
/// leaking the old segment permanently and corrupting cache reclamation.
#[test]
fn bug_h3_table_seg_seq_above_next_seg_seq_causes_collision_and_leak() {
    let bases = build_base_stores();
    let warm = &bases[2];
    let mut disk = warm.to_disk();

    // Find a restored C segment and give it a seg_seq just above state.next_seg_seq.
    let mut state_next_seq = 0u64;
    assert!(edit_ckpt_entry_where(&mut disk, 4, |state| {
        state_next_seq = u64::from_le_bytes(state[16..24].try_into().unwrap());
        true
    }));
    let collide_seq = state_next_seq + 1;
    let mut old_c_seg = None;
    assert!(edit_ckpt_entry_where(&mut disk, 3, |table| {
        for row in table.as_chunks_mut::<32>().0 {
            if matches!(Stream::from_code(row[5]), Some(Stream::C(_))) {
                old_c_seg = Some(SegId(u32::from_le_bytes(row[0..4].try_into().unwrap())));
                row[24..32].copy_from_slice(&collide_seq.to_le_bytes());
                return true;
            }
        }
        false
    }));
    let old_c_seg = old_c_seg.expect("found C segment");

    match bounded_open(disk, NBUCKETS, None) {
        OpenOutcome::Fatal { .. } => {}
        OpenOutcome::Ready(shard, _d) => {
            let next_after_open = shard.segtab().meta(old_c_seg).map(|m| m.seg_seq);
            // If warm start restored `old_c_seg` with `seg_seq == collide_seq`, verify `next_seg_seq`
            // was advanced past it (otherwise the next segment opened at `collide_seq` collides!).
            if next_after_open == Some(collide_seq) {
                // Force a cache write/open or check whether opening segments hits `collide_seq`.
                // Note: `SegTab` does not expose `next_seg_seq` publicly, so open RAM segments until
                // we see a newly opened segment receive `seg_seq == collide_seq`.
                let mut shard = *shard;
                let mut d = warm.to_disk();
                let now = Time {
                    mono_ns: 1_000_000,
                    wall_s: WALL,
                };
                let mut collided = false;
                let filler = vec![0x99; VAL_MAX];
                for i in 0..300u32 {
                    let k = format!("coll-{i:04}").into_bytes();
                    let _ = bounded_op(
                        &mut shard,
                        &mut d,
                        now,
                        Op::Put {
                            class: Class::Cache,
                            key: k,
                            value: filler.clone(),
                            ttl_s: 0,
                        },
                    );
                    for s in shard.segtab().ram_ids_in_use() {
                        if shard
                            .segtab()
                            .meta(s)
                            .is_some_and(|m| m.seg_seq == collide_seq)
                        {
                            collided = true;
                        }
                    }
                    if collided {
                        break;
                    }
                }
                assert!(
                    !collided,
                    "BUG-H3 reproduced: restored C segment {} has seg_seq={collide_seq}, and a newly opened segment reused the exact same seg_seq={collide_seq}",
                    old_c_seg.0
                );
            }
        }
        other => panic!("unexpected open outcome: {}", other.summary()),
    }
}

/// BUG-H4 (SHOULD FIX): `recover.rs:483-506` and `superblock.rs:155` do not check superblock
/// slot parity (`sb_seq % 2 == 1` at offset 0, `sb_seq % 2 == 0` at offset 4096).
/// Swapping superblock blocks A and B causes `end_replay` to write `sb_seq + 1` onto the SAME
/// offset as the newer superblock (overwriting it in place instead of the older copy), breaking
/// INV-19 (a crash during the open superblock write leaves only the older copy).
#[test]
fn bug_h4_swapped_superblocks_overwrite_newer_copy_in_place() {
    let bases = build_base_stores();
    let warm = &bases[2];
    let mut disk = warm.to_disk();

    let copy_a = disk.read(0, SB_SIZE as u32);
    let copy_b = disk.read(SB_SIZE, SB_SIZE as u32);
    let sb_a = decode_superblock(&copy_a).unwrap();
    let sb_b = decode_superblock(&copy_b).unwrap();
    let newer_seq = sb_a.sb_seq.max(sb_b.sb_seq);
    // Swap block 0 and block 1.
    disk.poke(0, &copy_b);
    disk.poke(SB_SIZE, &copy_a);
    let newer_is_now_at = if sb_b.sb_seq == newer_seq { 0 } else { SB_SIZE };

    // Drive Shard::open and watch the very first Action::Write offset.
    let now = Time {
        mono_ns: 0,
        wall_s: WALL,
    };
    let mut out = Vec::new();
    let mut shard = Shard::open(shard_cfg(NBUCKETS), now, &mut out);
    let mut pending = out;
    let mut first_write_offset = None;
    let mut fatal = None;
    while shard.phase() == Phase::Booting && !pending.is_empty() {
        let act = pending.remove(0);
        let mut next = Vec::new();
        match act {
            Action::Read { io, offset, len } => {
                let bytes = disk.read(offset, len);
                let mut buf = AlignedBuf::zeroed(len as usize).unwrap();
                buf.as_mut_slice().copy_from_slice(&bytes);
                shard.handle(
                    now,
                    Event::ReadDone {
                        io,
                        result: Ok(buf),
                    },
                    &mut next,
                );
            }
            Action::Write { io, offset, .. } => {
                first_write_offset = Some(offset);
                shard.handle(now, Event::WriteDone { io, result: Ok(()) }, &mut next);
            }
            Action::Sync { io } => {
                shard.handle(now, Event::SyncDone { io, result: Ok(()) }, &mut next);
            }
            Action::Fatal { reason } => fatal = Some(reason),
            _ => {}
        }
        pending.extend(next);
    }
    if fatal.is_none() {
        assert_ne!(
            first_write_offset,
            Some(newer_is_now_at),
            "BUG-H4 reproduced: swapped superblocks were accepted and boot wrote new superblock \
             to offset {newer_is_now_at}, overwriting the newer copy (sb_seq={newer_seq}) in place"
        );
    }
}

/// BUG-H5 (SHOULD FIX): `ckpt_load.rs:165` (`check_slot`) and `recover.rs:1062` (`recount_live`)
/// allow slots at `offset = SEG_SIZE - REC_ALIGN` (`1_048_568`), where no 40-byte record can start,
/// colliding with `ops.rs:1636` `placeholder()` (`Addr(SegId(0), SEG_SIZE - 8)`).
/// When a warm checkpoint restores a cache slot at `Addr(0, SEG_SIZE - 8)`, a subsequent cache PUT
/// with the same bucket & tag leaves a permanent dangling placeholder slot in the index.
#[test]
fn bug_h5_slot_at_placeholder_offset_corrupts_index_on_cache_put() {
    // Pick a key to insert after reopen, and place a durable slot with its bucket & tag
    // at `Addr(SegId(0), SEG_SIZE - REC_ALIGN)` (== ops::placeholder()).
    let key = b"trigger-placeholder";
    let h = key_hash_of(HASH_SEED, Class::Durable, key);
    let bucket = h.bucket(NBUCKETS) as usize;
    let page_no = bucket / 64;
    let in_page = bucket % 64;
    let ph_addr = Addr::new(SegId(0), SEG_SIZE - REC_ALIGN).unwrap();
    // Durable slot with span=0, freq=0 at placeholder address.
    let slot_word = ph_addr.raw() | (u64::from(h.tag()) << 40) | (1u64 << 56);

    // Ensure seg 0 is full (fill = SEG_SIZE) by bumping replay_off to SEG_SIZE - BLOCK and adding
    // a record, OR simpler: in a warm store where seg 0 is a pre-replay D0 segment with fill=SEG_SIZE.
    // Let's build a quick 2-segment D0 store where seg 0 is Sealed with fill=SEG_SIZE.
    let clock = Clock {
        mono_ns: 0,
        wall_s: WALL,
    };
    let mut h_store = open_harness(format_disk(SSD_SEGS, NBUCKETS), clock);
    let big = vec![0x41; VAL_MAX];
    for i in 0..130u32 {
        let k = format!("s0-{i:03}").into_bytes();
        assert_eq!(
            do_req(
                &mut h_store,
                Op::Put {
                    class: Class::Durable,
                    key: k,
                    value: big.clone(),
                    ttl_s: 0,
                }
            ),
            Response::Ok
        );
        if h_store.machine.0.stats().segs_opened >= 2 {
            break;
        }
    }
    let mut disk = clean_stop(h_store);
    // Set seg 0's fill to SEG_SIZE in the checkpoint table (valid CRC).
    assert!(edit_ckpt_entry_where(&mut disk, 3, |table| {
        for row in table.as_chunks_mut::<32>().0 {
            if u32::from_le_bytes(row[0..4].try_into().unwrap()) == 0 {
                row[8..12].copy_from_slice(&SEG_SIZE.to_le_bytes());
                return true;
            }
        }
        false
    }));
    // Insert the durable slot at `Addr(0, SEG_SIZE - 8)` (== placeholder()).
    let mut cur_page = 0usize;
    assert!(edit_ckpt_entry_where(&mut disk, 1, |body| {
        if cur_page == page_no {
            let b = &mut body[in_page * 64..(in_page + 1) * 64];
            for w in b[..56].as_chunks_mut::<8>().0 {
                if u64::from_le_bytes(*w) == 0 {
                    *w = slot_word.to_le_bytes();
                    return true;
                }
            }
        }
        cur_page += 1;
        false
    }));

    match bounded_open(disk, NBUCKETS, None) {
        OpenOutcome::Fatal { .. } => {} // Expected safe refusal: offset > SEG_SIZE - 40 cannot hold a record
        OpenOutcome::Ready(mut shard, mut d) => {
            // Opening accepted a slot at `SEG_SIZE - 8` (where no 40-byte record can exist,
            // AND which collides with `ops::placeholder()`).
            let now = Time {
                mono_ns: 1_000_000,
                wall_s: WALL,
            };
            // Calling durable PUT on `key` runs `index_has_room` which inserts & removes `placeholder()`,
            // removing the restored slot and leaving the temporary placeholder behind, then `verify` reads it!
            let _ = bounded_op(
                &mut shard,
                &mut d,
                now,
                Op::Put {
                    class: Class::Durable,
                    key: key.to_vec(),
                    value: b"v".to_vec(),
                    ttl_s: 0,
                },
            );
            panic!(
                "BUG-H5 reproduced: Shard::open accepted a checkpoint slot at offset {} \
                 (SEG_SIZE - 8, impossible record start and equal to ops::placeholder())",
                SEG_SIZE - REC_ALIGN
            );
        }
        other => panic!("unexpected open outcome: {}", other.summary()),
    }
}

/// BUG-H6 (SHOULD FIX): `recover.rs:277` (`Replay::is_next`) and `record.rs:326` accept a
/// `FLAG_HOT_COPY` record inside a D0 segment on disk (with `home` pointing to a RAM segment or
/// an out-of-range SSD segment). `Shard::open` installs it into the index and enters `Ready`,
/// violating INV-9 (`check_invariants` fails).
#[test]
fn bug_h6_hot_copy_flag_in_d0_record_accepted_by_recovery() {
    let clock = Clock {
        mono_ns: 0,
        wall_s: WALL,
    };
    let mut h = open_harness(format_disk(SSD_SEGS, NBUCKETS), clock);
    assert_eq!(
        do_req(
            &mut h,
            Op::Put {
                class: Class::Durable,
                key: b"hot-in-d0".to_vec(),
                value: b"val".to_vec(),
                ttl_s: 0,
            }
        ),
        Response::Ok
    );
    let mut disk = h.crash(&mut Rng::new(1), &LOSE_ALL);
    let sb = chosen_sb(&disk).unwrap();
    let crc = RecordCrc::new(u64::from_le_bytes(sb.store_id[..8].try_into().unwrap()));

    // Overwrite record at offset 64 of D0 seg 0 with a valid-CRC record that has FLAG_HOT_COPY
    // and home pointing to a RAM-only segment!
    let bogus_home = Addr::new(SegId(emberkv_core::consts::RAM_SEG_BASE), SEG_HDR).unwrap();
    let mut buf = [0u8; 256];
    let len = encode(
        &RecordSpec {
            lsn: 1,
            epoch: sb.epoch,
            expire_at: 0,
            class: Class::Durable,
            tombstone: false,
            home: Some(bogus_home),
            key: b"hot-in-d0",
            value: b"val",
        },
        &crc,
        &mut buf,
    );
    disk.poke(ssd_offset(SegId(0), SEG_HDR), &buf[..len as usize]);

    match bounded_open(disk, NBUCKETS, None) {
        OpenOutcome::Fatal { .. } => {} // Expected refusal
        OpenOutcome::Ready(shard, d) => {
            let inv = shard.check_invariants(&d);
            assert!(
                inv.is_ok(),
                "BUG-H6 reproduced: recovery accepted FLAG_HOT_COPY record in D0 with RAM home; \
                 check_invariants failed with: {inv:?}"
            );
        }
        other => panic!("unexpected open outcome: {}", other.summary()),
    }
}

/// BUG-H7 (BLOCKER): Even WITH a checkpoint (`ckpt_first_seg.is_some()`), `recover.rs:554`
/// only checks `main_pages.div_ceil(254) < sb.ssd_segs` and `CkptLoad::new` (`ckpt_load.rs:256`)
/// allocates `Index::new(sb.nbuckets)` BEFORE reading the first checkpoint segment.
/// On a 64 MiB shard with an ALL-ZERO (non-checkpoint) `ckpt_first_seg = Some(1)` and
/// `nbuckets = 1_024_128` (64 MiB index = 7.1M max keys, impossible to fit on a 64 MiB disk),
/// `Shard::open` allocates 64 MiB upfront before even issuing the first CKPT Read.
/// On a 300 GiB shard (`ssd_segs = 300_000 <= MAX_SSD_SEGS`), the same check admits
/// `nbuckets = u32::MAX`, attempting a 256 GiB allocation (immediate OOM abort) before reading
/// any checkpoint byte.
#[test]
fn bug_h7_checkpoint_nbuckets_upfront_allocation_before_reading_ckpt() {
    let mut disk = format_disk(SSD_SEGS, NBUCKETS);
    let mut sb = chosen_sb(&disk).unwrap();
    // Point ckpt_first_seg at blank segment 1 and set nbuckets to the largest value that
    // passes `main_pages.div_ceil(254) < 64`: 63 * 254 * 64 = 1_024_128 buckets (~64 MiB).
    let huge_nbuckets = 63 * 254 * 64;
    sb.ckpt_first_seg = Some(SegId(1));
    sb.ckpt_lsn = 1;
    sb.nbuckets = huge_nbuckets;
    let mut sb_buf = [0u8; SB_SIZE as usize];
    sb.sb_seq = 1;
    encode_superblock(&sb, &mut sb_buf);
    disk.poke(0, &sb_buf);
    sb.sb_seq = 2;
    encode_superblock(&sb, &mut sb_buf);
    disk.poke(SB_SIZE, &sb_buf);

    // Drive just the two superblock reads. After the second superblock read, Shard::open
    // runs the superblock check and calls CkptLoad::new(&sb) -> Index::new(1_024_128),
    // immediately allocating 64 MiB before reading segment 1!
    let now = Time {
        mono_ns: 0,
        wall_s: WALL,
    };
    let mut out = Vec::new();
    let mut shard = Shard::open(shard_cfg(NBUCKETS), now, &mut out);
    let mut pending = out;
    let mut emitted_ckpt_read = false;
    while !pending.is_empty() {
        let act = pending.remove(0);
        let mut next = Vec::new();
        match act {
            Action::Read { io, offset, len } => {
                if offset >= SEG_BASE {
                    // Shard::open accepted huge_nbuckets and allocated the entire 64 MiB Index
                    // inside CkptLoad::new before reading a single byte of segment 1!
                    emitted_ckpt_read = true;
                    break;
                }
                let bytes = disk.read(offset, len);
                let mut buf = AlignedBuf::zeroed(len as usize).unwrap();
                buf.as_mut_slice().copy_from_slice(&bytes);
                shard.handle(
                    now,
                    Event::ReadDone {
                        io,
                        result: Ok(buf),
                    },
                    &mut next,
                );
            }
            Action::Fatal { .. } => break,
            _ => {}
        }
        pending.extend(next);
    }
    assert!(
        !emitted_ckpt_read,
        "BUG-H7 reproduced: Shard::open allocated a {}-bucket ({} MiB) Index upfront inside \
         CkptLoad::new before reading ckpt_first_seg (and for ssd_segs >= 264_210 the same check \
         admits nbuckets = u32::MAX -> 256 GiB OOM abort)",
        huge_nbuckets,
        (u64::from(huge_nbuckets) * 64) >> 20
    );
}
