//! T-6.2: checkpoints on a simulated disk. What is on the disk is read here with the
//! rules of `docs/formats.md` section 9 written out again, and a crash is followed by a
//! recovery written for these tests: a store with a checkpoint is opened by the core
//! from T-6.3 on.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use emberkv_core::api::{
    Action, DiskView, Event, IoBuf, IoId, Machine, Op, Phase, Response, ShardConfig,
};
use emberkv_core::consts::{
    BLOCK, CKPT_MAX_INTERVAL_S, CKPT_OVF_SLOTS_MAX, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD,
    SEG_BASE, SEG_HDR, SEG_SIZE, VAL_MAX,
};
use emberkv_core::ops::key_hash_of;
use emberkv_core::record::{decode, decode_seg_header, RecordCrc};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{format, pick_superblock, FormatConfig, Superblock};
use emberkv_core::types::{Class, SegId, Stream, Time};
use emberkv_hash::crc32c;
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::{CrashProfile, SimDisk};
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;

const STORE_ID: [u8; 16] = *b"stage6-ckpt---01";
const HASH_SEED: u64 = 0x6C6C;
const START_S: u32 = 1_000;
const NS_PER_S: u64 = 1_000_000_000;

const MAIN: u8 = 1;
const OVERFLOW: u8 = 2;
const TABLE: u8 = 3;
const STATE: u8 = 4;
const END: u8 = 5;

type H = Harness<Spy>;

/// An action of the shard that the disk sees.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Write { offset: u64, len: u64 },
    WriteDone { offset: u64 },
    Sync,
    SyncDone,
    Trim { offset: u64, len: u64 },
}

/// The shard, with a list of what it asks of the disk.
struct Spy {
    shard: Shard,
    seen: Rc<RefCell<Vec<Seen>>>,
    writes: BTreeMap<u64, u64>,
}

impl Spy {
    fn note(&mut self, out: &[Action]) {
        for a in out {
            self.seen.borrow_mut().push(match a {
                Action::Write { io, offset, buf } => {
                    self.writes.insert(io.0, *offset);
                    let len = match buf {
                        IoBuf::Owned(b) => b.as_slice().len() as u64,
                        IoBuf::Shared { len, .. } => u64::from(*len),
                    };
                    Seen::Write {
                        offset: *offset,
                        len,
                    }
                }
                Action::Sync { .. } => Seen::Sync,
                Action::Trim { offset, len } => Seen::Trim {
                    offset: *offset,
                    len: *len,
                },
                _ => continue,
            });
        }
    }
}

impl Machine for Spy {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        match &ev {
            Event::WriteDone { io: IoId(id), .. } => {
                let offset = self.writes.remove(id).expect("a write in flight");
                self.seen.borrow_mut().push(Seen::WriteDone { offset });
            }
            Event::SyncDone { .. } => self.seen.borrow_mut().push(Seen::SyncDone),
            _ => {}
        }
        let first = out.len();
        self.shard.handle(now, ev, out);
        self.note(&out[first..]);
    }

    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        let first = out.len();
        self.shard.tick(now, out);
        self.note(&out[first..]);
    }

    fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String> {
        self.shard.check_invariants(disk)
    }

    fn phase(&self) -> Phase {
        self.shard.phase()
    }
}

fn cfg(nbuckets: u32) -> ShardConfig {
    ShardConfig {
        shard_id: 0,
        nshards: 1,
        ram_only: false,
        ram_segs: RAM_SEGS_MIN_SSD,
        nbuckets,
        hash_seed: HASH_SEED,
        ckpt_d0_bytes: u64::MAX,
        ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
        ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
        no_ttl_classes: false,
    }
}

/// A new store of `ssd_segs` segments, opened and idle.
fn open(cfg: ShardConfig, ssd_segs: u32) -> H {
    let mut disk = SimDisk::new(SEG_BASE + u64::from(ssd_segs) * u64::from(SEG_SIZE));
    let store = FormatConfig {
        shard_id: 0,
        nshards: 1,
        ssd_segs,
        nbuckets: cfg.nbuckets,
    };
    let clock = Clock {
        mono_ns: 0,
        wall_s: START_S,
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
    let mut h = Harness::new(disk, clock, |now, out| {
        let mut spy = Spy {
            shard: Shard::open(cfg, now, out),
            seen: Rc::default(),
            writes: BTreeMap::new(),
        };
        spy.note(out);
        spy
    });
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Ready, "{:?}", h.action_log());
    h.machine.seen.borrow_mut().clear();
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

/// Sends a request and completes I/O until nothing is left to do.
fn run(h: &mut H, op: Op) -> Response {
    h.request(1, 7, op);
    h.run_until_idle();
    let mut replies = h.take_replies();
    assert_eq!(replies.len(), 1, "{replies:?}");
    replies.remove(0).2
}

/// Lets the interval pass, and sends a request that is over at once: its `tick`
/// starts a checkpoint. Then everything runs to its end.
fn checkpoint(h: &mut H) {
    h.clock.mono_ns += u64::from(CKPT_MAX_INTERVAL_S) * NS_PER_S;
    run(h, Op::Stats);
}

fn counts(h: &H) -> (u64, u64) {
    let s = h.machine.shard.stats();
    (s.ckpt_count, s.ckpt_aborted)
}

fn check(h: &H) {
    assert_eq!(h.machine.check_invariants(&h.disk), Ok(()));
}

fn seg_offset(seg: u32) -> u64 {
    SEG_BASE + u64::from(seg) * u64::from(SEG_SIZE)
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

fn words(body: &[u8]) -> Vec<u64> {
    body.chunks(8).map(|c| u64_at(c, 0)).collect()
}

/// An entry of a checkpoint and where it was.
#[derive(Debug, Clone)]
struct Entry {
    kind: u8,
    id: u32,
    body: Vec<u8>,
}

/// A checkpoint as the disk holds it.
struct Ckpt {
    /// Segments in chain order, and the end of the last entry in each.
    segs: Vec<(u32, usize)>,
    entries: Vec<Entry>,
}

impl Ckpt {
    fn of_kind(&self, kind: u8) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(move |e| e.kind == kind)
    }

    fn state(&self) -> &[u8] {
        &self.of_kind(STATE).next().expect("a state entry").body
    }

    fn ids(&self) -> Vec<u32> {
        self.segs.iter().map(|s| s.0).collect()
    }
}

/// Reads the checkpoint that starts at segment `first` by `docs/formats.md` 9.1. An
/// error names what is wrong with it.
fn read_ckpt(disk: &SimDisk, first: u32) -> Result<Ckpt, String> {
    let mut found = Ckpt {
        segs: Vec::new(),
        entries: Vec::new(),
    };
    let mut seg = first;
    loop {
        let image = disk.read(seg_offset(seg), SEG_SIZE);
        let h = decode_seg_header(&image).map_err(|e| format!("header of {seg}: {e:?}"))?;
        let chain_seq = found.segs.len() as u64 + 1;
        let store_id = u64_at(&STORE_ID, 0);
        if (h.stream, h.seg_id, h.chain_seq, h.store_id)
            != (Stream::Ckpt, SegId(seg), chain_seq, store_id)
        {
            return Err(format!("header of {seg}: {h:?}"));
        }
        let mut at = SEG_HDR as usize;
        let not_zero = |h: &&[u8]| h.iter().any(|&b| b != 0);
        while let Some(head) = image.get(at..at + 16).filter(not_zero) {
            let len = u32_at(head, 4) as usize;
            let body = image.get(at + 16..at + 16 + len);
            let body = body.ok_or(format!("entry at {at} of {seg} is too long"))?;
            if crc32c(&[&head[..12], body].concat()) != u32_at(head, 12) {
                return Err(format!("CRC of the entry at {at} of {seg}"));
            }
            assert_eq!((&head[1..4], len % 8), (&[0; 3][..], 0));
            found.entries.push(Entry {
                kind: head[0],
                id: u32_at(head, 8),
                body: body.to_vec(),
            });
            at += 16 + len;
        }
        found.segs.push((seg, at));
        match (h.next_seg, found.entries.last().map(|e| e.kind)) {
            (None, Some(END)) => return Ok(found),
            (Some(next), Some(kind)) if kind != END => seg = next.0,
            other => return Err(format!("{seg} ends with {other:?}")),
        }
    }
}

/// The superblock in effect: the newest valid copy.
fn superblock(disk: &SimDisk) -> Superblock {
    pick_superblock(&disk.read(0, BLOCK), &disk.read(4_096, BLOCK)).expect("a superblock")
}

/// The checkpoint in effect.
fn in_effect(disk: &SimDisk) -> Ckpt {
    let first = superblock(disk).ckpt_first_seg.expect("a checkpoint");
    read_ckpt(disk, first.0).expect("a whole checkpoint")
}

/// Order, ids and counts of the entries (acceptance 10).
fn check_entries(c: &Ckpt, nbuckets: u32) {
    let mut entries = c.entries.iter().peekable();
    let pages = nbuckets.div_ceil(64);
    let mut n_overflow = 0;
    for page in 0..pages {
        let main = entries.next().expect("a main page");
        assert_eq!((main.kind, main.id, main.body.len()), (MAIN, page, 4_096));
        let main = words(&main.body);
        let buckets = main.chunks(8);
        let mut slots: u64 = buckets.clone().map(|b| b[7]).sum();
        // The buckets the last page does not have.
        for (b, bucket) in (page * 64..).zip(buckets) {
            assert!(b < nbuckets || bucket.iter().all(|&w| w == 0));
        }
        n_overflow += slots;
        while let Some(e) = entries.next_if(|e| e.kind == OVERFLOW) {
            let here = e.body.len() as u64 / 8;
            assert_eq!((e.id, here), (page, slots.min(CKPT_OVF_SLOTS_MAX.into())));
            assert!(here > 0);
            slots -= here;
        }
        assert_eq!(slots, 0, "overflow slots of page {page}");
    }
    let mut ids = Vec::new();
    while let Some(e) = entries.next_if(|e| e.kind == TABLE) {
        ids.extend(e.body.chunks(32).map(|s| u32_at(s, 0)));
    }
    assert!(ids.is_sorted_by(|a, b| a < b) && ids.len() < 1_024);
    assert_eq!(c.of_kind(TABLE).map(|e| e.id).collect::<Vec<_>>(), [0]);
    let rest: Vec<_> = entries.map(|e| (e.kind, e.id, e.body.len())).collect();
    assert_eq!(rest, [(STATE, 0, 64), (END, 0, 0)]);
    let s = c.state();
    assert_eq!(
        (u32_at(s, 36), u32_at(s, 40), u32_at(s, 44)),
        (pages, n_overflow as u32, ids.len() as u32)
    );
    // The segments of the checkpoint are not in its table.
    assert!(c.segs.iter().all(|(seg, _)| !ids.contains(seg)));
}

// Acceptance 6, 7, 10 and the order of acceptance 5, with cache segments and D0 next to
// it. That no block is written twice without a `Trim` between is checked by the disk
// (INV-10).
#[test]
fn checkpoints_of_several_segments_on_disk() {
    // 516 pages, the last one with 34 of its 64 buckets missing.
    let nbuckets = 515 * 64 + 30;
    let mut h = open(cfg(nbuckets), 40);
    for i in 0..60_000u32 {
        let class = if i % 100 == 0 {
            Class::Durable
        } else {
            Class::Cache
        };
        h.request(1, 7, put(class, &i.to_le_bytes(), b"v"));
    }
    h.run_until_idle();
    assert_eq!(h.take_replies().len(), 60_000);
    let mut old: Vec<u32> = Vec::new();
    for n in 1..=4 {
        assert_eq!(
            run(&mut h, put(Class::Durable, b"k", &[n; 9])),
            Response::Ok
        );
        h.machine.seen.borrow_mut().clear();
        checkpoint(&mut h);
        assert_eq!(counts(&h), (u64::from(n), 0));
        check(&h);
        let c = in_effect(&h.disk);
        check_entries(&c, nbuckets);
        assert_eq!(c.segs.len(), 3);

        // One write for each segment, up to the zeros after its last entry, each after
        // the one before is done; then the rest one by one.
        let mut want = Vec::new();
        for (i, &(seg, end)) in c.segs.iter().enumerate() {
            let len = (end + 16).next_multiple_of(4_096).min(SEG_SIZE as usize);
            let full = end + 16 + 4_096 > SEG_SIZE as usize;
            assert_eq!(full, i + 1 < c.segs.len(), "an entry would have fitted");
            let offset = seg_offset(seg);
            let len = len as u64;
            want.extend([Seen::Write { offset, len }, Seen::WriteDone { offset }]);
            let rest = h.disk.read(offset + end as u64, SEG_SIZE - end as u32);
            assert!(rest.iter().all(|&b| b == 0));
        }
        want.extend([Seen::Sync, Seen::SyncDone]);
        // Number `3 + 2n` goes to copy A, its mirror to copy B (D-38).
        for offset in [0, 4_096] {
            want.extend([
                Seen::Write { offset, len: 4_096 },
                Seen::WriteDone { offset },
            ]);
            want.extend([Seen::Sync, Seen::SyncDone]);
        }
        // The old chain goes back at the end, as one range.
        if let Some(&first) = old.first() {
            assert_eq!(old, [first, first + 1, first + 2]);
            want.push(Seen::Trim {
                offset: seg_offset(first),
                len: 3 * u64::from(SEG_SIZE),
            });
        }
        assert_eq!(*h.machine.seen.borrow(), want);
        let segs = h.machine.shard.segtab();
        assert!(old.iter().all(|&s| segs.meta(SegId(s)).is_none()));
        assert!(old.iter().all(|s| !c.ids().contains(s)));
        old = c.ids();
        let sb = superblock(&h.disk);
        assert_eq!((sb.sb_seq, sb.clean), (4 + 2 * u64::from(n), false));
        assert_eq!(sb.ckpt_lsn, u64_at(c.state(), 0));
    }
}

// Acceptance 10: a page with more overflow slots than an entry holds.
#[test]
fn a_page_with_many_overflow_slots_has_several_entries() {
    let nbuckets = 70;
    let mut h = open(cfg(nbuckets), 40);
    // All in RAM only: they count, and are written as 0.
    for i in 0..20_000u32 {
        h.request(1, 7, put(Class::Cache, &i.to_le_bytes(), b""));
    }
    assert_eq!(h.take_replies().len(), 20_000);
    assert_eq!(run(&mut h, put(Class::Durable, b"k", b"v")), Response::Ok);
    checkpoint(&mut h);
    assert_eq!(counts(&h), (1, 0));
    let c = in_effect(&h.disk);
    check_entries(&c, nbuckets);
    let of_page: Vec<_> = c.of_kind(OVERFLOW).map(|e| (e.id, e.body.len())).collect();
    assert_eq!(of_page[..2], [(0, 65_536), (0, 65_536)]);
    assert_eq!(of_page[2..].iter().map(|e| e.0).collect::<Vec<_>>(), [0, 1]);
    let slots = c.of_kind(OVERFLOW).flat_map(|e| words(&e.body));
    assert!(slots.filter(|&w| w != 0).count() <= 1);
}

/// Gives `op` to the shard past the harness, which keeps a log. For cache commands only:
/// they are over at once.
fn quick(h: &mut H, op: Op) {
    let now = Time {
        mono_ns: h.clock.mono_ns,
        wall_s: h.clock.wall_s,
    };
    let ev = Event::Request {
        conn: 1,
        req_id: 7,
        op,
    };
    let mut out = Vec::new();
    h.machine.shard.handle(now, ev, &mut out);
    let [Action::Reply { resp, .. }] = &out[..] else {
        panic!("{out:?}");
    };
    assert_eq!(*resp, Response::Ok);
}

// Acceptance 8 without a hand in the segment table: the reserves follow the index, so
// only an index that grows after D0 has taken the last segment it may leaves too few.
#[test]
fn a_checkpoint_that_finds_no_segment_is_given_up_until_there_are_enough() {
    const KEYS: u32 = 1_900_000;
    let mut c = cfg(8_192);
    c.ram_segs = 90;
    let mut h = open(c, 20);
    let mut stored = 0;
    // Distinct keys: the cleaner and the returned segments would give back the
    // space of overwritten records, and the store would never stay full.
    let name = |i: u64| format!("k{i:05}").into_bytes();
    while run(&mut h, put(Class::Durable, &name(stored), &[7; VAL_MAX])) == Response::Ok {
        stored += 1;
        assert!(stored < 1000, "the store never fills");
    }
    let free = h.machine.shard.segtab().ssd_free();
    assert!(stored > 200 && free == 14, "{stored} stored, {free} free");
    checkpoint(&mut h);
    assert_eq!(counts(&h), (1, 0));
    // The chain in effect has taken one.
    assert_eq!(h.machine.shard.segtab().ssd_free(), 13);
    let (sb, chain) = (superblock(&h.disk), in_effect(&h.disk).ids());

    // Something new in D0: a DELETE has a lower reserve than a PUT.
    let del = |key: &[u8]| Op::Delete {
        class: Class::Durable,
        key: key.to_vec(),
    };
    // The newest key: its record is at the tail of the log, which is never swept.
    let last = name(stored - 1);
    assert_eq!(run(&mut h, del(&last)), Response::Ok);
    for i in 0..KEYS {
        quick(&mut h, put(Class::Cache, &i.to_le_bytes(), b""));
    }
    h.machine.seen.borrow_mut().clear();
    checkpoint(&mut h);
    assert_eq!(counts(&h), (1, 1));
    check(&h);
    // It wrote 13 segments, and gave all of them back; the superblock is as it was.
    let seen = h.machine.seen.take();
    let is_write = |s: &&Seen| matches!(s, Seen::Write { offset, .. } if *offset >= SEG_BASE);
    assert_eq!(seen.iter().filter(is_write).count(), 12);
    let trimmed: u64 = seen
        .iter()
        .map(|s| match s {
            Seen::Trim { len, .. } => *len,
            Seen::Sync => panic!("a Sync"),
            _ => 0,
        })
        .sum();
    assert_eq!(trimmed, 13 * u64::from(SEG_SIZE));
    assert_eq!(h.machine.shard.segtab().ssd_free(), 13);
    assert_eq!(superblock(&h.disk), sb);
    assert_eq!(in_effect(&h.disk).ids(), chain);
    // It goes on, without a new attempt in every tick.
    let (class, key) = (Class::Durable, last);
    let get = Op::Get { class, key };
    for _ in 0..10 {
        assert_eq!(run(&mut h, get.clone()), Response::NotFound);
    }
    assert_eq!((counts(&h), h.machine.seen.borrow().len()), ((1, 1), 0));

    for i in 0..KEYS {
        let key = i.to_le_bytes().to_vec();
        let class = Class::Cache;
        quick(&mut h, Op::Delete { class, key });
    }
    run(&mut h, Op::Stats);
    assert_eq!(counts(&h), (2, 1));
    check(&h);
    let sb = superblock(&h.disk);
    assert_eq!(sb.ckpt_lsn, stored + 1);
    assert_eq!(in_effect(&h.disk).ids().len(), 1);
}

// ---------------------------------------------------------------------------
// Crashes
// ---------------------------------------------------------------------------

/// What a recovery finds on `disk`: the durable slots of the checkpoint, and the last
/// record of each key in the log after it.
struct Recovered {
    /// Slot words of durable records by main bucket.
    slots: BTreeMap<u32, Vec<u64>>,
    /// `None` for a DELETE.
    log: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    ckpt_lsn: u64,
}

fn crc() -> RecordCrc {
    RecordCrc::new(u64_at(&STORE_ID, 0))
}

/// Key and value of the durable record at the address of slot `word`, which must be
/// whole and cover the blocks the slot says.
fn record_of(disk: &SimDisk, word: u64) -> (Vec<u8>, Vec<u8>) {
    let addr = word & ((1 << 40) - 1);
    let (seg, off) = ((addr >> 17) as u32, (addr as u32 & 0x1_FFFF) * 8);
    let blocks = ((word >> 59) & 3) as u32 + 1;
    let start = off / BLOCK * BLOCK;
    let buf = disk.read(seg_offset(seg) + u64::from(start), blocks * BLOCK);
    let rec = decode(&buf[(off - start) as usize..], blocks * BLOCK, &crc());
    let rec = rec.unwrap_or_else(|e| panic!("slot {word:#x}: {e:?}"));
    assert_eq!((rec.class, rec.tombstone), (Class::Durable, false));
    let touched = (off + rec.total_len - 1) / BLOCK - off / BLOCK + 1;
    assert_eq!(touched, blocks, "slot {word:#x}");
    (rec.key.to_vec(), rec.value.to_vec())
}

/// The load of `docs/formats.md` section 9.2 and the replay of section 7.6.
fn recover(disk: &SimDisk, nbuckets: u32) -> Recovered {
    let sb = superblock(disk);
    let mut found = Recovered {
        slots: BTreeMap::new(),
        log: BTreeMap::new(),
        ckpt_lsn: sb.ckpt_lsn,
    };
    let (mut seg, mut at, mut chain_seq) = (sb.d0_first_seg.0, SEG_HDR, 1);
    let mut prev_epoch = 0;
    if let Some(first) = sb.ckpt_first_seg {
        let c = read_ckpt(disk, first.0).expect("the checkpoint in effect is whole");
        check_entries(&c, nbuckets);
        let state = c.state();
        assert_eq!(u64_at(state, 0), sb.ckpt_lsn);
        assert_eq!(state[48], 0, "has_cache");
        (seg, at) = (u32_at(state, 24), u32_at(state, 28));
        chain_seq = u64_at(state, 56);
        prev_epoch = u32_at(state, 52);
        // Slots of a chain: those of its main bucket, then as many of the overflow
        // slots of the page as word 7 says.
        let mut overflow: BTreeMap<u32, Vec<u64>> = BTreeMap::new();
        for e in c.of_kind(OVERFLOW) {
            overflow.entry(e.id).or_default().extend(words(&e.body));
        }
        for e in c.of_kind(MAIN) {
            let mut rest = overflow.remove(&e.id).unwrap_or_default().into_iter();
            for (b, bucket) in (e.id * 64..).zip(words(&e.body).chunks(8)) {
                let chained = rest.by_ref().take(bucket[7] as usize);
                let all = bucket[..7].iter().copied().chain(chained);
                for word in all.filter(|&w| w != 0) {
                    assert_eq!((word >> 57) & 3, 0, "freq");
                    assert_eq!((word >> 39) & 1, 0, "an address in RAM");
                    if (word >> 56) & 1 == 1 {
                        found.slots.entry(b).or_default().push(word);
                    }
                }
            }
        }
    }
    let mut want = sb.ckpt_lsn + 1;
    let header = |seg: u32, chain_seq: u64| {
        let image = disk.read(seg_offset(seg), SEG_SIZE);
        let h = decode_seg_header(&image).ok()?;
        let of_log = (h.stream, h.seg_id, h.chain_seq) == (Stream::D0, SegId(seg), chain_seq);
        of_log.then_some((image, h.next_seg))
    };
    let mut replay_seg = true;
    while let Some((image, next)) = header(seg, chain_seq) {
        let start = want;
        while at + 40 <= SEG_SIZE {
            let rec = decode(&image[at as usize..], SEG_SIZE - at, &crc()).ok();
            let ok = |r: &emberkv_core::record::RecordRef<'_>| {
                r.class == Class::Durable && r.lsn == want && r.epoch >= prev_epoch
            };
            if let Some(r) = rec.filter(ok) {
                let value = (!r.tombstone).then(|| r.value.to_vec());
                found.log.insert(r.key.to_vec(), value);
                prev_epoch = r.epoch;
                (at, want) = (at + r.total_len, want + 1);
            } else if at % BLOCK == 0 {
                break;
            } else {
                at = at.next_multiple_of(BLOCK);
            }
        }
        // Only in the replay segment may the first record be missing.
        if want == start && !replay_seg {
            break;
        }
        replay_seg = false;
        let Some(next) = next else { break };
        (seg, at, chain_seq) = (next.0, SEG_HDR, chain_seq + 1);
    }
    found
}

impl Recovered {
    fn value(&self, disk: &SimDisk, key: &[u8], nbuckets: u32) -> Option<Vec<u8>> {
        if let Some(value) = self.log.get(key) {
            return value.clone();
        }
        let h = key_hash_of(HASH_SEED, Class::Durable, key);
        let slots = self.slots.get(&h.bucket(nbuckets)).into_iter().flatten();
        let of_tag = slots.filter(|&&w| (w >> 40) as u16 == h.tag());
        let mut values = of_tag.map(|&w| record_of(disk, w)).filter(|r| r.0 == key);
        let found = values.next().map(|r| r.1);
        assert!(values.next().is_none(), "two slots for {key:?}");
        found
    }
}

/// The values a durable key may have after a crash: the last one acknowledged, then
/// those of the commands that wait for their reply, in order, with their request.
type History = Vec<(u32, Option<Vec<u8>>)>;

fn crash_rng(seed: u64) -> (Rng, CrashProfile) {
    let profiles = [(100, 0, 0), (0, 0, 0), (30, 20, 20), (10, 20, 60)];
    let (lose_pct, torn_pct, holes_pct) = profiles[seed as usize % 4];
    let profile = CrashProfile {
        lose_pct,
        torn_pct,
        holes_pct,
    };
    (Rng::new(seed ^ 0xDEAD), profile)
}

// Commands of both classes next to checkpoints that follow each other closely, one page
// in a tick; a crash at a random moment. Every durable write that was acknowledged is in
// the checkpoint in effect or in the log after it, and nothing else is.
#[test]
fn a_crash_at_any_moment_loses_nothing_that_was_acknowledged() {
    const KEYS: u64 = 500;
    let nbuckets = 6 * 64 + 20;
    // Checkpoints in effect; crashes with one running, with its superblock on the way,
    // and keys found through a slot of the checkpoint.
    let (mut effect, mut running, mut sb_open, mut from_ckpt) = (0, 0, 0, 0);
    for seed in 0..48u64 {
        let mut rng = Rng::new(seed);
        let mut c = cfg(nbuckets);
        c.ckpt_d0_bytes = [1, 32 << 10, 256 << 10][seed as usize % 3];
        c.ckpt_pages_per_tick = 1;
        let mut h = open(c, 120);
        let mut model: BTreeMap<Vec<u8>, History> = BTreeMap::new();
        let mut keys: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
        let steps = 2_000 + rng.below(6_000) as u32;
        // Every other seed goes on to the write of a superblock.
        let sb_write = |h: &H| h.machine.writes.values().any(|&at| at < SEG_BASE);
        for id in 0..steps + 3_000 {
            if id >= steps && (seed % 2 == 0 || sb_write(&h)) {
                break;
            }
            if rng.chance(1, 2) {
                h.step();
            } else {
                let class = if rng.chance(1, 2) {
                    Class::Durable
                } else {
                    Class::Cache
                };
                let key = format!("key-{}", rng.below(KEYS)).into_bytes();
                let mut value = vec![id as u8; rng.below(VAL_MAX as u64) as usize];
                value.extend(id.to_le_bytes());
                value.truncate(VAL_MAX);
                let op = match rng.below(10) {
                    0..4 => Op::Get { class, key },
                    4 => Op::Delete { class, key },
                    _ => put(class, &key, &value),
                };
                let new = match &op {
                    Op::Put {
                        class: Class::Durable,
                        key,
                        value,
                        ..
                    } => Some((key, Some(value.clone()))),
                    Op::Delete {
                        class: Class::Durable,
                        key,
                    } => Some((key, None)),
                    _ => None,
                };
                if let Some((key, value)) = new {
                    let history = model.entry(key.clone());
                    let history = history.or_insert_with(|| vec![(u32::MAX, None)]);
                    history.push((id, value));
                    keys.insert(id, key.clone());
                }
                h.request(1, id, op);
            }
            for (_, id, resp) in h.take_replies() {
                let Some(key) = keys.remove(&id) else {
                    continue;
                };
                assert!(
                    matches!(resp, Response::Ok | Response::NotFound),
                    "{resp:?}"
                );
                let history = model.get_mut(&key).expect("a history");
                let at = history.iter().position(|e| e.0 == id).expect("sent");
                history.drain(..at);
            }
            if id % 1_000 == 0 {
                check(&h);
            }
        }
        effect += counts(&h).0;
        assert_eq!(counts(&h).1, 0);
        let segs = h.machine.shard.segtab();
        running += u32::from(segs.ssd_free_counted() > segs.ssd_free());
        sb_open += u32::from(sb_write(&h));
        let (mut rng, profile) = crash_rng(seed);
        let disk = h.crash(&mut rng, &profile);
        let found = recover(&disk, nbuckets);
        assert!(found.ckpt_lsn > 0, "seed {seed}: no checkpoint");
        for (key, history) in &model {
            let got = found.value(&disk, key, nbuckets);
            let allowed = history.iter().any(|(_, v)| *v == got);
            assert!(
                allowed,
                "seed {seed}: {key:?} is {:?}",
                got.map(|v| v.len())
            );
            from_ckpt += u32::from(!found.log.contains_key(key));
        }
    }
    let seen = (effect, running, sb_open, from_ckpt);
    assert!(
        effect > 500 && running > 30 && sb_open > 20 && from_ckpt > 1_000,
        "{seen:?}"
    );
}

// The same store stopped after every single completion of one checkpoint: each `Sync`
// is checked against what is stable on the disk at that moment.
#[test]
fn the_superblock_on_disk_always_points_at_a_whole_stable_checkpoint() {
    let nbuckets = 300 * 64;
    let mut h = open(cfg(nbuckets), 40);
    let mut in_place = 0;
    for n in 0..5u8 {
        h.request(1, 7, put(Class::Durable, &[n], &[n; 5_000]));
        h.clock.mono_ns += u64::from(CKPT_MAX_INTERVAL_S) * NS_PER_S;
        h.request(1, 7, put(Class::Durable, b"other", &[n; 100]));
        while h.step() {
            let sb = superblock(&h.disk);
            let Some(first) = sb.ckpt_first_seg else {
                continue;
            };
            // Whatever a crash makes of the superblock write in flight, the one it may
            // leave points at bytes that are durable.
            let c = read_ckpt(&h.disk, first.0).expect("whole");
            for (seg, end) in c.segs {
                let written = (end + 16).next_multiple_of(4_096).min(SEG_SIZE as usize);
                assert!(h.disk.is_stable(seg_offset(seg), written), "{seg}");
            }
            in_place += 1;
        }
        h.run_until_idle();
        check(&h);
    }
    assert!(counts(&h).0 >= 4 && in_place > 30, "{:?}", counts(&h));
}

// Review T-6.2 B: the crash test above, but the I/O in flight completes in a random order
// (the disk allows it: a `Sync` covers the writes completed before it was submitted).
#[test]
fn a_crash_with_io_completed_in_any_order_loses_nothing_acknowledged() {
    const KEYS: u64 = 400;
    let nbuckets = 6 * 64 + 20;
    let (mut effect, mut running, mut sb_open) = (0, 0, 0);
    for seed in 0..60u64 {
        let mut rng = Rng::new(seed ^ 0x5EED);
        let mut c = cfg(nbuckets);
        c.ckpt_d0_bytes = [1, 32 << 10, 256 << 10][seed as usize % 3];
        c.ckpt_pages_per_tick = 1 + (seed as u32 % 3);
        let mut h = open(c, 120);
        let mut model: BTreeMap<Vec<u8>, History> = BTreeMap::new();
        let mut keys: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
        let steps = 1_500 + rng.below(5_000) as u32;
        let sb_write = |h: &H| h.machine.writes.values().any(|&at| at < SEG_BASE);
        for id in 0..steps + 3_000 {
            if id >= steps && (seed % 2 == 0 || sb_write(&h)) {
                break;
            }
            if rng.chance(1, 2) {
                let n = h.pending_len();
                if n > 0 {
                    let i = rng.below(n as u64) as usize;
                    h.step_at(i);
                }
            } else {
                let class = if rng.chance(1, 3) {
                    Class::Cache
                } else {
                    Class::Durable
                };
                let key = format!("key-{}", rng.below(KEYS)).into_bytes();
                let mut value = vec![id as u8; rng.below(VAL_MAX as u64) as usize];
                value.extend(id.to_le_bytes());
                value.truncate(VAL_MAX);
                let op = match rng.below(10) {
                    0..3 => Op::Get { class, key },
                    3 => Op::Delete { class, key },
                    _ => put(class, &key, &value),
                };
                let new = match &op {
                    Op::Put {
                        class: Class::Durable,
                        key,
                        value,
                        ..
                    } => Some((key, Some(value.clone()))),
                    Op::Delete {
                        class: Class::Durable,
                        key,
                    } => Some((key, None)),
                    _ => None,
                };
                if let Some((key, value)) = new {
                    let history = model.entry(key.clone());
                    let history = history.or_insert_with(|| vec![(u32::MAX, None)]);
                    history.push((id, value));
                    keys.insert(id, key.clone());
                }
                h.request(1, id, op);
            }
            for (_, id, resp) in h.take_replies() {
                let Some(key) = keys.remove(&id) else {
                    continue;
                };
                assert!(
                    matches!(resp, Response::Ok | Response::NotFound),
                    "{resp:?}"
                );
                let history = model.get_mut(&key).expect("a history");
                let at = history.iter().position(|e| e.0 == id).expect("sent");
                history.drain(..at);
            }
            if id % 500 == 0 {
                check(&h);
            }
        }
        effect += counts(&h).0;
        let segs = h.machine.shard.segtab();
        running += u32::from(segs.ssd_free_counted() > segs.ssd_free());
        sb_open += u32::from(sb_write(&h));
        let (mut rng, profile) = crash_rng(seed);
        let disk = h.crash(&mut rng, &profile);
        let found = recover(&disk, nbuckets);
        for (key, history) in &model {
            let got = found.value(&disk, key, nbuckets);
            let allowed = history.iter().any(|(_, v)| *v == got);
            assert!(
                allowed,
                "seed {seed}: {key:?} is {:?}",
                got.map(|v| v.len())
            );
        }
    }
    let seen = (effect, running, sb_open);
    assert!(effect > 100 && running > 5, "{seen:?}");
}
