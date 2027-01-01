//! T-6.3: opening a store from its checkpoint on a simulated disk. Every store here
//! made its checkpoint itself; a test that needs a damaged disk pokes it afterwards.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;

use emberkv_core::api::{
    Action, DiskView, Event, IoBuf, IoError, IoId, Machine, Op, Phase, Response, ShardConfig,
};
use emberkv_core::consts::{
    BLOCK, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, NONE_U32, RAM_SEGS_MIN_SSD, RAM_SEG_BASE,
    SB_SIZE, SEG_BASE, SEG_HDR, SEG_SIZE, VAL_MAX,
};
use emberkv_core::ops::key_hash_of;
use emberkv_core::record::{
    decode, decode_seg_header, encode, encode_seg_header, encoded_len, RecordCrc, RecordSpec,
    SegHeader,
};
use emberkv_core::segtab::SegState;
use emberkv_core::shard::Shard;
use emberkv_core::stats::Stats;
use emberkv_core::superblock::{
    decode_superblock, format, pick_superblock, FormatConfig, Superblock,
};
use emberkv_core::types::{Class, SegId, Stream, Time};
use emberkv_hash::crc32c;
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::{CrashProfile, SimDisk};
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;

const STORE_ID: [u8; 16] = *b"stage6-recover01";
const HASH_SEED: u64 = 0x7EC0;
const START_S: u32 = 1_000;
const NS_PER_S: u64 = 1_000_000_000;

/// Kinds of a checkpoint entry (`docs/formats.md` section 9.1).
const MAIN: u8 = 1;
const TABLE: u8 = 3;
const STATE: u8 = 4;
const END: u8 = 5;

const LOSE_ALL: CrashProfile = CrashProfile {
    lose_pct: 100,
    torn_pct: 0,
    holes_pct: 0,
};
const LOSE_NOTHING: CrashProfile = CrashProfile {
    lose_pct: 0,
    torn_pct: 0,
    holes_pct: 0,
};

type H = Harness<Probe>;

// --- the shard, watched ----------------------------------------------------------------

/// What the shard asked of the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Act {
    Read { offset: u64, len: u64 },
    Write { offset: u64, len: u64 },
    Sync,
    Trim { offset: u64, len: u64 },
}

/// How a read goes wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    Error,
    Short,
    BlankBlock,
    /// One bit of the byte at this offset of the file.
    Flip(u64),
}

/// The reads that go wrong.
#[derive(Default)]
struct Faults {
    /// Offset of the read, how, and how many more times.
    planned: Vec<(u64, Fault, u32)>,
    /// One read in eight has one bit changed, but only the first one of a place: a
    /// second bad read is an error, whatever the first one was read again for.
    random: Option<Rng>,
    /// The places read so far.
    seen: BTreeSet<u64>,
}

/// The shard, with its I/O in flight in submission order, which is the order of the
/// `Harness`, a list of what it did, and reads that go wrong.
struct Probe {
    shard: Shard,
    queue: VecDeque<(IoId, Act)>,
    acts: Vec<Act>,
    fatal: Option<String>,
    faults: Rc<RefCell<Faults>>,
}

impl Probe {
    fn open(
        cfg: ShardConfig,
        faults: Rc<RefCell<Faults>>,
        now: Time,
        out: &mut Vec<Action>,
    ) -> Probe {
        let mut probe = Probe {
            shard: Shard::open(cfg, now, out),
            queue: VecDeque::new(),
            acts: Vec::new(),
            fatal: None,
            faults,
        };
        probe.note(out);
        probe
    }

    fn note(&mut self, out: &[Action]) {
        for a in out {
            let (io, act) = match a {
                Action::Read { io, offset, len } => {
                    let len = u64::from(*len);
                    (
                        Some(*io),
                        Act::Read {
                            offset: *offset,
                            len,
                        },
                    )
                }
                Action::Write { io, offset, buf } => {
                    let len = match buf {
                        IoBuf::Owned(b) => b.as_slice().len() as u64,
                        IoBuf::Shared { len, .. } => u64::from(*len),
                    };
                    (
                        Some(*io),
                        Act::Write {
                            offset: *offset,
                            len,
                        },
                    )
                }
                Action::Sync { io } => (Some(*io), Act::Sync),
                Action::Trim { offset, len } => {
                    let (offset, len) = (*offset, *len);
                    (None, Act::Trim { offset, len })
                }
                Action::Fatal { reason } => {
                    self.fatal = Some(reason.clone());
                    continue;
                }
                _ => continue,
            };
            self.acts.push(act);
            self.queue.extend(io.map(|io| (io, act)));
        }
    }

    /// Makes `ev` go wrong when a fault says so.
    fn spoil(&mut self, ev: &mut Event, act: Act) {
        let (Event::ReadDone { result, .. }, Act::Read { offset, len }) = (ev, act) else {
            return;
        };
        let mut faults = self.faults.borrow_mut();
        let mut fault = None;
        for (at, f, times) in &mut faults.planned {
            if *at == offset && *times > 0 {
                *times -= 1;
                fault = Some(*f);
                break;
            }
        }
        let is_first = faults.seen.insert(offset);
        if let Some(rng) = faults.random.as_mut().filter(|_| is_first) {
            if rng.chance(1, 8) {
                fault = Some(Fault::Flip(offset + rng.below(len)));
            }
        }
        match fault {
            None => {}
            Some(Fault::Error) => *result = Err(IoError::Os(5)),
            Some(Fault::Short) => {
                *result = Ok(emberkv_buf::AlignedBuf::zeroed(BLOCK as usize).expect("a buffer"));
            }
            Some(Fault::BlankBlock) => {
                let buf = result.as_mut().expect("a read of the disk");
                buf.as_mut_slice()[..BLOCK as usize].fill(0);
            }
            Some(Fault::Flip(at)) => {
                let buf = result.as_mut().expect("a read of the disk");
                buf.as_mut_slice()[(at - offset) as usize] ^= 0x10;
            }
        }
    }
}

impl Machine for Probe {
    fn handle(&mut self, now: Time, mut ev: Event, out: &mut Vec<Action>) {
        let done = match &ev {
            Event::ReadDone { io, .. }
            | Event::WriteDone { io, .. }
            | Event::SyncDone { io, .. } => Some(*io),
            _ => None,
        };
        if let Some(io) = done {
            let at = self
                .queue
                .iter()
                .position(|q| q.0 == io)
                .expect("in flight");
            let (_, act) = self.queue.remove(at).expect("in flight");
            self.spoil(&mut ev, act);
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

// --- stores ------------------------------------------------------------------------------

/// Checkpoints run only when a test asks for one.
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

fn new_disk(ssd_segs: u32, nbuckets: u32) -> SimDisk {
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

fn clock0() -> Clock {
    Clock {
        mono_ns: 0,
        wall_s: START_S,
    }
}

/// Starts opening the store on `disk`; completes no I/O.
fn start_open(disk: SimDisk, cfg: ShardConfig, clock: Clock, faults: Faults) -> H {
    let faults = Rc::new(RefCell::new(faults));
    Harness::new(disk, clock, |now, out| Probe::open(cfg, faults, now, out))
}

fn open_with(disk: SimDisk, cfg: ShardConfig, planned: Vec<(u64, Fault, u32)>) -> H {
    let faults = Faults {
        planned,
        ..Faults::default()
    };
    let mut h = start_open(disk, cfg, clock0(), faults);
    h.run_until_idle();
    h
}

/// Opens the store and checks it.
fn open(disk: SimDisk, cfg: ShardConfig) -> H {
    let h = open_with(disk, cfg, Vec::new());
    assert_ready(&h);
    h
}

fn new_store(ssd_segs: u32, cfg: ShardConfig) -> H {
    let nbuckets = cfg.nbuckets;
    open(new_disk(ssd_segs, nbuckets), cfg)
}

fn assert_ready(h: &H) {
    assert_eq!(h.machine.phase(), Phase::Ready, "{:?}", h.machine.fatal);
    check(h);
}

/// The store did not open, says why, and has changed nothing on disk.
fn assert_fatal(h: &H, why: &str) {
    assert_eq!(h.machine.phase(), Phase::Stopped);
    let reason = h.machine.fatal.as_deref().expect("a Fatal");
    assert!(reason.contains(why), "{reason}");
    let reads = |a: &Act| matches!(a, Act::Read { .. });
    assert!(h.machine.acts.iter().all(reads), "{:?}", h.machine.acts);
}

fn check(h: &H) {
    assert_eq!(h.machine.shard.check_invariants(&h.disk), Ok(()));
    assert_eq!(h.machine.shard.check_quick(&h.disk), Ok(()));
}

fn crash(h: H, profile: &CrashProfile) -> SimDisk {
    h.crash(&mut Rng::new(1), profile)
}

fn stats(h: &H) -> &Stats {
    h.machine.shard.stats()
}

fn put(class: Class, key: &[u8], value: &[u8]) -> Op {
    Op::Put {
        class,
        key: key.to_vec(),
        value: value.to_vec(),
        ttl_s: 0,
    }
}

fn dput(key: &[u8], value: &[u8]) -> Op {
    put(Class::Durable, key, value)
}

fn get(class: Class, key: &[u8]) -> Op {
    let key = key.to_vec();
    Op::Get { class, key }
}

fn ddel(key: &[u8]) -> Op {
    Op::Delete {
        class: Class::Durable,
        key: key.to_vec(),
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

fn put_ok(h: &mut H, key: &[u8], value: &[u8]) {
    assert_eq!(run(h, dput(key, value)), Response::Ok, "{key:?}");
}

fn assert_value(h: &mut H, key: &[u8], value: &[u8]) {
    let got = run(h, get(Class::Durable, key));
    assert!(got == Response::Value(value.to_vec()), "{key:?}: {got:?}");
}

/// Starts a checkpoint: lets the interval pass, and sends a request that is over at
/// once, whose `tick` sees it.
fn start_ckpt(h: &mut H) {
    h.clock.mono_ns += u64::from(CKPT_MAX_INTERVAL_S) * NS_PER_S;
    h.request(1, 7, Op::Stats);
    h.take_replies();
}

fn checkpoint(h: &mut H) {
    let before = stats(h).ckpt_count;
    start_ckpt(h);
    h.run_until_idle();
    assert_eq!(stats(h).ckpt_count, before + 1);
}

/// Completes the oldest I/O that `which` names; false when there is none.
fn complete(h: &mut H, which: impl Fn(&Act) -> bool) -> bool {
    let at = h.machine.queue.iter().position(|q| which(&q.1));
    at.is_some_and(|at| h.step_at(at))
}

/// Goes on with the running checkpoint while everything `held` names stays in flight.
fn finish_ckpt(h: &mut H, held: impl Fn(&Act) -> bool) {
    let before = stats(h).ckpt_count;
    while stats(h).ckpt_count == before {
        if !complete(h, |a| !held(a)) {
            h.request(1, 7, Op::Stats);
            h.take_replies();
        }
    }
}

fn seg_offset(seg: u32) -> u64 {
    SEG_BASE + u64::from(seg) * u64::from(SEG_SIZE)
}

/// The segment that holds `offset`, and the offset in it.
fn place(offset: u64) -> (u32, u32) {
    let at = offset - SEG_BASE;
    let len = u64::from(SEG_SIZE);
    ((at / len) as u32, (at % len) as u32)
}

/// Segments in use of the streams `which` names.
fn segs_of(h: &H, which: impl Fn(Stream) -> bool) -> Vec<u32> {
    let segs = h.machine.shard.segtab();
    let ids = segs.ssd_ids_in_use().into_iter();
    ids.filter(|&s| which(segs.meta(s).expect("in use").stream))
        .map(|s| s.0)
        .collect()
}

fn is_c(s: Stream) -> bool {
    matches!(s, Stream::C(_))
}

/// The segments that were free at the end of the opening, as the ranges a `Trim` of all
/// of them has: those of a checkpoint that began at once were free, too.
fn free_ranges(h: &H) -> Vec<Act> {
    let segs = h.machine.shard.segtab();
    let live = match superblock(&h.disk).ckpt_first_seg {
        Some(_) => ckpt(&h.disk).0,
        None => Vec::new(),
    };
    let mut free: BTreeSet<u32> = (0..segs.ssd_segs()).collect();
    free.retain(|&s| segs.meta(SegId(s)).is_none());
    let new = segs_of(h, |s| s == Stream::Ckpt).into_iter();
    free.extend(new.filter(|s| !live.contains(s)));
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for s in free {
        match runs.last_mut() {
            Some((first, n)) if *first + *n == s => *n += 1,
            _ => runs.push((s, 1)),
        }
    }
    let ranges = runs.into_iter().map(|(first, n)| Act::Trim {
        offset: seg_offset(first),
        len: u64::from(n) * u64::from(SEG_SIZE),
    });
    ranges.collect()
}

/// The last thing an opening does: the superblock and its sync, twice (D-38), then
/// the trims of everything free. Nothing else is written, and nothing before the last read.
fn assert_opened_in_order(h: &H) {
    let read = |a: &&Act| matches!(a, Act::Read { .. });
    let rest: Vec<Act> = h.machine.acts.iter().skip_while(read).copied().collect();
    let sb = superblock(&h.disk);
    let write = |seq: u64| Act::Write {
        offset: if seq % 2 == 1 { 0 } else { SB_SIZE },
        len: SB_SIZE,
    };
    let want = [write(sb.sb_seq - 1), Act::Sync, write(sb.sb_seq), Act::Sync];
    assert_eq!(rest[..4], want);
    let trim = |a: &&Act| matches!(a, Act::Trim { .. });
    let trims: Vec<Act> = rest[4..].iter().take_while(trim).copied().collect();
    assert_eq!(trims, free_ranges(h));
}

// --- the disk, read by the rules of `docs/formats.md` -------------------------------------

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

fn superblock(disk: &SimDisk) -> Superblock {
    pick_superblock(&disk.read(0, BLOCK), &disk.read(SB_SIZE, BLOCK)).expect("a superblock")
}

fn header(disk: &SimDisk, seg: u32) -> Option<SegHeader> {
    decode_seg_header(&disk.read(seg_offset(seg), SEG_HDR)).ok()
}

fn poke_header(disk: &mut SimDisk, seg: u32, h: &SegHeader) {
    let mut bytes = [0; SEG_HDR as usize];
    encode_seg_header(h, &mut bytes);
    disk.poke(seg_offset(seg), &bytes);
}

fn flip(disk: &mut SimDisk, offset: u64) {
    let byte = disk.read(offset, 1)[0] ^ 0x10;
    disk.poke(offset, &[byte]);
}

/// An entry of the checkpoint in effect: where its header is, and its body.
#[derive(Debug, Clone)]
struct Entry {
    at: u64,
    kind: u8,
    body: Vec<u8>,
}

/// The segments and the entries of the checkpoint in effect.
fn ckpt(disk: &SimDisk) -> (Vec<u32>, Vec<Entry>) {
    let (mut segs, mut entries) = (Vec::new(), Vec::new());
    let mut next = superblock(disk).ckpt_first_seg;
    while let Some(seg) = next {
        let image = disk.read(seg_offset(seg.0), SEG_SIZE);
        let mut at = SEG_HDR as usize;
        while let Some(head) = image.get(at..at + 16).filter(|h| h[0] != 0) {
            let len = u32_at(head, 4) as usize;
            entries.push(Entry {
                at: seg_offset(seg.0) + at as u64,
                kind: head[0],
                body: image[at + 16..at + 16 + len].to_vec(),
            });
            at += 16 + len;
        }
        segs.push(seg.0);
        next = decode_seg_header(&image).expect("a header").next_seg;
    }
    (segs, entries)
}

fn entry(disk: &SimDisk, kind: u8) -> Entry {
    let mut found = ckpt(disk).1.into_iter().filter(|e| e.kind == kind);
    found.next().expect("such an entry")
}

/// Changes the body of the first entry of `kind`, with a right CRC.
fn edit_entry(disk: &mut SimDisk, kind: u8, f: impl FnOnce(&mut Vec<u8>)) {
    let mut e = entry(disk, kind);
    let len = e.body.len();
    f(&mut e.body);
    assert_eq!(e.body.len(), len);
    let head = disk.read(e.at, 12);
    let crc = crc32c(&[&head[..], &e.body].concat());
    disk.poke(e.at + 12, &crc.to_le_bytes());
    disk.poke(e.at + 16, &e.body);
}

/// The state entry of the checkpoint in effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct State {
    ckpt_lsn: u64,
    next_seg_seq: u64,
    seg: u32,
    off: u32,
    epoch: u32,
    chain_seq: u64,
}

fn state(disk: &SimDisk) -> State {
    let b = entry(disk, STATE).body;
    State {
        ckpt_lsn: u64_at(&b, 0),
        next_seg_seq: u64_at(&b, 16),
        seg: u32_at(&b, 24),
        off: u32_at(&b, 28),
        epoch: u32_at(&b, 52),
        chain_seq: u64_at(&b, 56),
    }
}

/// The rows of the segment table: segment, state, stream, fill, `seg_seq`.
fn table(disk: &SimDisk) -> Vec<(u32, u8, u8, u32, u64)> {
    let b = entry(disk, TABLE).body;
    let rows = b.chunks(32);
    rows.map(|r| (u32_at(r, 0), r[4], r[5], u32_at(r, 8), u64_at(r, 24)))
        .collect()
}

/// The slot words of the main pages of the checkpoint in effect.
fn main_slots(disk: &SimDisk) -> Vec<u64> {
    let pages = ckpt(disk).1.into_iter().filter(|e| e.kind == MAIN);
    let words = pages.flat_map(|e| {
        let words = e.body.chunks(8).map(|c| u64_at(c, 0));
        words.collect::<Vec<_>>()
    });
    let slots = words.enumerate().filter(|(i, w)| i % 8 != 7 && *w != 0);
    slots.map(|(_, w)| w).collect()
}

/// Segment and offset a slot word points at.
fn slot_place(word: u64) -> (u32, u32) {
    let at = word & ((1 << 40) - 1);
    ((at >> 17) as u32, (at & 0x1_FFFF) as u32 * 8)
}

fn crc() -> RecordCrc {
    RecordCrc::new(u64_at(&STORE_ID, 0))
}

/// What the replay rule (`docs/formats.md` section 7.6) finds on the disk.
#[derive(Debug, Default, PartialEq, Eq)]
struct Log {
    accepted: u64,
    /// Segments with an accepted record, and where the last one ends.
    segs: Vec<(u32, u32)>,
}

fn log_after_ckpt(disk: &SimDisk) -> Log {
    let sb = superblock(disk);
    let start = match sb.ckpt_first_seg {
        Some(_) => state(disk),
        None => State {
            ckpt_lsn: 0,
            next_seg_seq: 1,
            seg: sb.d0_first_seg.0,
            off: SEG_HDR,
            epoch: 0,
            chain_seq: 1,
        },
    };
    let mut log = Log::default();
    let (mut seg, mut at, mut chain_seq) = (start.seg, start.off, start.chain_seq);
    let (mut want, mut epoch) = (start.ckpt_lsn + 1, start.epoch);
    loop {
        let image = disk.read(seg_offset(seg), SEG_SIZE);
        let Some(h) = decode_seg_header(&image)
            .ok()
            .filter(|h| (h.stream, h.seg_id, h.chain_seq) == (Stream::D0, SegId(seg), chain_seq))
        else {
            return log;
        };
        let first = want;
        while at + 40 <= SEG_SIZE {
            match decode(&image[at as usize..], SEG_SIZE - at, &crc()) {
                Ok(r) if r.class == Class::Durable && r.lsn == want && r.epoch >= epoch => {
                    (at, want, epoch) = (at + r.total_len, want + 1, r.epoch);
                    if want == first + 1 {
                        log.segs.push((seg, 0));
                    }
                    log.segs.last_mut().expect("a segment").1 = at;
                    log.accepted += 1;
                }
                _ if at % BLOCK == 0 => break,
                _ => at = at.next_multiple_of(BLOCK),
            }
        }
        if want == first && seg != start.seg {
            return log;
        }
        let Some(next) = h.next_seg else { return log };
        (seg, at, chain_seq) = (next.0, SEG_HDR, chain_seq + 1);
    }
}

/// Where the newest record of `key` is in segment `seg`.
fn find(disk: &SimDisk, seg: u32, key: &[u8]) -> u32 {
    let image = disk.read(seg_offset(seg), SEG_SIZE);
    let mut at = SEG_HDR;
    let mut found = None;
    while at + 40 <= SEG_SIZE {
        match decode(&image[at as usize..], SEG_SIZE - at, &crc()) {
            Ok(r) => {
                if r.key == key {
                    found = Some(at);
                }
                at += r.total_len;
            }
            Err(_) => at = (at / BLOCK + 1) * BLOCK,
        }
    }
    found.unwrap_or_else(|| panic!("{key:?} is not in segment {seg}"))
}

/// Fills the open D0 segment until a record of `VAL_MAX` bytes does not fit any more.
/// Returns that segment.
fn fill_segment(h: &mut H) -> u32 {
    let len = encoded_len(4, VAL_MAX, false);
    loop {
        put_ok(h, b"fill", &[1; VAL_MAX]);
        let (seg, fill) = tail(h);
        if fill + len > SEG_SIZE {
            return seg;
        }
    }
}

/// The open D0 segment and its `fill`.
fn tail(h: &H) -> (u32, u32) {
    let segs = h.machine.shard.segtab();
    let is_open = |s: &SegId| {
        let m = segs.meta(*s).expect("in use");
        m.stream == Stream::D0 && m.state == SegState::Open
    };
    let seg = segs.ssd_ids_in_use().into_iter().find(is_open);
    let seg = seg.expect("an open D0 segment");
    (seg.0, segs.meta(seg).expect("in use").fill)
}

fn d0_reserved(h: &H) -> Vec<u32> {
    let segs = h.machine.shard.segtab();
    let mut d0 = segs_of(h, |s| s == Stream::D0);
    d0.retain(|&s| segs.meta(SegId(s)).expect("in use").state == SegState::Reserved);
    d0
}

// --- acceptance 1, 2, 4 to 6 ---------------------------------------------------------------

// Acceptance 1, 4 and 6: only what follows the checkpoint is replayed; a newer record
// takes the place of the slot of the checkpoint, a delete takes it away.
#[test]
fn only_the_records_after_the_checkpoint_are_replayed() {
    let mut h = new_store(40, cfg(64));
    for i in 0..10u8 {
        put_ok(&mut h, &[i], &[i; 100]);
    }
    checkpoint(&mut h);
    for i in 5..12u8 {
        put_ok(&mut h, &[i], &[i + 100; 200]);
    }
    assert_eq!(run(&mut h, ddel(&[0])), Response::Ok);
    assert_eq!(run(&mut h, ddel(b"no such key")), Response::Ok);
    let disk = crash(h, &LOSE_ALL);
    assert_eq!(log_after_ckpt(&disk).accepted, 9);
    assert_eq!(main_slots(&disk).len(), 10);

    let mut h = open(disk, cfg(64));
    assert_opened_in_order(&h);
    let s = stats(&h);
    assert_eq!((s.recover_replayed, s.index_used_slots), (9, 11));
    assert_eq!((s.err_corrupt, s.err_read, s.read_retries), (0, 0, 0));
    let shard = &h.machine.shard;
    assert_eq!((shard.ckpt_lsn(), shard.install_mark()), (10, 19));
    assert_eq!(run(&mut h, get(Class::Durable, &[0])), Response::NotFound);
    for i in 1..12u8 {
        let (v, n) = if i < 5 { (i, 100) } else { (i + 100, 200) };
        assert_value(&mut h, &[i], &vec![v; n]);
    }
}

// Acceptance 2.
#[test]
fn a_store_without_a_checkpoint_replays_its_whole_log() {
    let mut h = new_store(40, cfg(64));
    for i in 0..10u8 {
        put_ok(&mut h, &[i % 4], &[i; 100]);
    }
    let mut h = open(crash(h, &LOSE_ALL), cfg(64));
    assert_opened_in_order(&h);
    let s = stats(&h);
    assert_eq!((s.recover_replayed, s.index_used_slots), (10, 4));
    assert_eq!((h.machine.shard.ckpt_lsn(), s.recover_ckpt_us), (0, 0));
    for i in 0..4u8 {
        let last = [8, 9, 6, 7][i as usize];
        assert_value(&mut h, &[i], &[last; 100]);
    }
}

/// Keys whose main bucket is in page `page` of a table of `nbuckets`.
fn keys_of_page(page: u32, nbuckets: u32) -> impl Iterator<Item = Vec<u8>> {
    keys_of(nbuckets, move |b| b / 64 == page)
}

fn keys_of(nbuckets: u32, which: impl Fn(u32) -> bool) -> impl Iterator<Item = Vec<u8>> {
    let keys = (0u32..).map(|i| format!("k{i:06}").into_bytes());
    keys.filter(move |k| which(key_hash_of(HASH_SEED, Class::Durable, k).bucket(nbuckets)))
}

/// A checkpoint that holds the effect of records after its replay point: one page a
/// tick, and `ops` are over before the last page, theirs, is copied. The disk after a
/// crash.
fn fuzzy(nbuckets: u32, before: &[Op], ops: &[Op]) -> (SimDisk, ShardConfig) {
    let mut c = cfg(nbuckets);
    c.ckpt_pages_per_tick = 1;
    let mut h = new_store(40, c.clone());
    for op in before {
        assert_eq!(run(&mut h, op.clone()), Response::Ok);
    }
    start_ckpt(&mut h);
    for op in ops {
        h.request(1, 7, op.clone());
        while h.take_replies().is_empty() {
            assert!(h.step());
        }
    }
    assert_eq!(stats(&h).ckpt_count, 0, "too few pages");
    finish_ckpt(&mut h, |_| false);
    check(&h);
    (crash(h, &LOSE_ALL), c)
}

// Acceptance 5: the slot of the checkpoint points at the record already, and one at a
// record the replay comes to later. The key ends with the last of its records, and there
// is one slot for it.
#[test]
fn a_record_the_checkpoint_already_has_changes_nothing() {
    let nbuckets = 40 * 64;
    let mut keys = keys_of_page(39, nbuckets);
    let (k, twice) = (keys.next().expect("a key"), keys.next().expect("a key"));
    let ops = [
        dput(&twice, b"first"),
        dput(&k, b"in both"),
        dput(&twice, b"second"),
    ];
    let (disk, c) = fuzzy(nbuckets, &[dput(b"other", b"x")], &ops);
    let start = state(&disk);
    assert_eq!((start.ckpt_lsn, log_after_ckpt(&disk).accepted), (1, 3));
    // Both keys are in the checkpoint, with a slot past its replay point.
    let slots = main_slots(&disk).into_iter().map(slot_place);
    let ahead = slots.filter(|&(seg, off)| (seg, off) >= (start.seg, start.off));
    assert_eq!(ahead.count(), 2);
    // One bad read of the record the slot of `twice` points at, met first when the older
    // record of the key is replayed: that is not an error yet.
    let at = seg_offset(start.seg) + u64::from(find(&disk, start.seg, &twice)) + 40;
    let faults = vec![(seg_offset(start.seg), Fault::Flip(at), 1)];
    let mut bad = open_with(copy_of(&disk), c.clone(), faults);
    assert_ready(&bad);
    let s = stats(&bad);
    assert_eq!((s.recover_replayed, s.index_used_slots), (3, 3));
    assert_eq!((s.recover_verify_reads, s.read_retries), (1, 1));
    assert_eq!((s.err_corrupt, s.err_read), (0, 0));
    assert_value(&mut bad, &twice, b"second");

    let mut h = open(disk, c);
    let s = stats(&h);
    assert_eq!((s.recover_replayed, s.index_used_slots), (3, 3));
    assert_eq!((s.recover_verify_reads, s.err_corrupt), (0, 0));
    assert_value(&mut h, &k, b"in both");
    assert_value(&mut h, &twice, b"second");
    assert_value(&mut h, b"other", b"x");
}

// The slot of a checkpoint points at a record after the replay point, and that record is
// damaged: it was durable, so the log may not end before it (INV-7).
#[test]
fn a_slot_past_the_end_of_the_log_is_fatal() {
    let nbuckets = 40 * 64;
    let k = keys_of_page(39, nbuckets).next().expect("a key");
    let ops = [dput(&k, &[7; 300])];
    let (mut disk, c) = fuzzy(nbuckets, &[dput(b"other", b"x")], &ops);
    let start = state(&disk);
    let at = find(&disk, start.seg, &k);
    assert_eq!(at, start.off);
    flip(&mut disk, seg_offset(start.seg) + u64::from(at) + 200);
    let h = open_with(disk, c, Vec::new());
    assert_fatal(&h, "INV-7");
}

// --- acceptance 3 and 8: the segment table --------------------------------------------------

/// Puts cache records and reads them twice, so that they are admitted to the SSD, until
/// `segs` cache segments are in use.
fn fill_cache(h: &mut H, segs: usize) {
    for i in 0u32.. {
        let key = format!("cache{i}").into_bytes();
        let old = format!("cache{}", i.saturating_sub(300)).into_bytes();
        assert_eq!(
            run(h, put(Class::Cache, &key, &[i as u8; 4_000])),
            Response::Ok
        );
        run(h, get(Class::Cache, &key));
        run(h, get(Class::Cache, &old));
        if segs_of(h, is_c).len() >= segs {
            return;
        }
    }
}

// Acceptance 3 and 8 (d), (e), INV-4: every cache slot is gone and every cache segment
// free, the old checkpoint is free, and what is free is trimmed in whole ranges.
#[test]
fn a_crash_empties_the_cache_and_trims_what_is_free() {
    let mut h = new_store(80, cfg(300));
    for i in 0..20u8 {
        put_ok(&mut h, &[i], &[i; 3_000]);
    }
    checkpoint(&mut h);
    fill_cache(&mut h, 3);
    put_ok(&mut h, b"more", b"D0");
    let (old, _) = ckpt(&h.disk);
    // The second checkpoint, stopped with its superblock on the way: the crash leaves the
    // new one on the disk, and the segments of the first one are not trimmed.
    start_ckpt(&mut h);
    while !complete(&mut h, |a| *a == Act::Sync) {
        assert!(h.step());
    }
    while !h.machine.queue.iter().any(|q| q.1 == Act::Sync) {
        assert!(h.step());
    }
    let cache = segs_of(&h, is_c);
    let disk = crash(h, &LOSE_NOTHING);
    let (new, _) = ckpt(&disk);
    assert!(
        new != old && header(&disk, old[0]).is_some(),
        "{old:?} {new:?}"
    );
    let c_rows = table(&disk)
        .iter()
        .filter(|r| (8..16).contains(&r.2))
        .count();
    assert!(c_rows >= 3 && cache.len() >= 3);
    let cache_slots = main_slots(&disk)
        .iter()
        .filter(|&w| (w >> 56) & 1 == 0)
        .count();
    assert!(cache_slots > 100, "{cache_slots}");

    let mut h = open(disk, cfg(300));
    assert_opened_in_order(&h);
    assert_eq!(stats(&h).index_used_slots, 21);
    let segs = h.machine.shard.segtab();
    assert!(old
        .iter()
        .chain(&cache)
        .all(|&s| segs.meta(SegId(s)).is_none()));
    assert_eq!(segs_of(&h, |s| s == Stream::Ckpt), new);
    assert_eq!(segs_of(&h, |s| s == Stream::D0).len(), 2);
    for i in 0..u32::MAX {
        let key = format!("cache{i}").into_bytes();
        if i == 2_000 {
            break;
        }
        assert_eq!(run(&mut h, get(Class::Cache, &key)), Response::NotFound);
    }
    for i in 0..20u8 {
        assert_value(&mut h, &[i], &[i; 3_000]);
    }
}

// Acceptance 8 (a), (b), (c) and 14: the segments before the replay segment come from the
// table, the ones from there on from the replay, whatever the table says of them.
#[test]
fn the_segment_table_is_rebuilt_from_the_checkpoint_and_the_replay() {
    let mut h = new_store(60, cfg(64));
    let mut chain = Vec::new();
    for i in 0..2u8 {
        put_ok(&mut h, &[i], b"in a segment of its own");
        chain.push(fill_segment(&mut h));
    }
    put_ok(&mut h, b"third", b"segment");
    fill_cache(&mut h, 2);
    checkpoint(&mut h);
    let cut = tail(&h);
    chain.push(cut.0);
    let last_lsn = h.machine.shard.install_mark();
    let old: Vec<_> = {
        let segs = h.machine.shard.segtab();
        let metas = chain
            .iter()
            .map(|&s| segs.meta(SegId(s)).expect("in use").clone());
        metas.collect()
    };
    chain.push(fill_segment(&mut h));
    let again = chain.pop();
    assert_eq!(again, chain.last().copied());
    put_ok(&mut h, b"fourth", b"segment");
    let end = tail(&h);
    chain.push(end.0);
    let next = d0_reserved(&h)[0];
    let end_lsn = h.machine.shard.install_mark();
    let mut disk = crash(h, &LOSE_ALL);

    // The table says that the segment after the tail is a cache segment, and has
    // the replay segment and the one after it in other states than now.
    let rows = table(&disk);
    let row = |s: u32| rows.iter().position(|r| r.0 == s);
    assert_eq!(rows[row(chain[2]).expect("a row")].1, 2, "open");
    assert_eq!(rows[row(chain[3]).expect("a row")].1, 1, "reserved");
    assert_eq!(row(next), None);
    let c_row = rows.iter().rposition(|r| (8..16).contains(&r.2));
    let c_row = c_row.expect("a cache segment");
    let fits = |r: Option<&(u32, u8, u8, u32, u64)>, ok: fn(u32, u32) -> bool| {
        r.is_none_or(|r| ok(r.0, next))
    };
    assert!(
        fits(rows.get(c_row.wrapping_sub(1)), |a, b| a < b),
        "{rows:?} {next}"
    );
    assert!(fits(rows.get(c_row + 1), |a, b| a > b), "{rows:?} {next}");
    edit_entry(&mut disk, TABLE, |b| {
        b[c_row * 32..c_row * 32 + 4].copy_from_slice(&next.to_le_bytes());
    });

    let log = log_after_ckpt(&disk);
    let h = open(disk, cfg(64));
    assert_opened_in_order(&h);
    let segs = h.machine.shard.segtab();
    let meta = |s: u32| segs.meta(SegId(s)).expect("in use");
    for (i, &s) in chain[..2].iter().enumerate() {
        let (m, was) = (meta(s), &old[i]);
        assert_eq!((m.state, m.stream), (SegState::Sealed, Stream::D0));
        assert_eq!((m.fill, m.seg_seq), (was.fill, was.seg_seq));
        assert_eq!((m.flushed, m.durable), (was.fill, was.fill));
        assert_eq!((m.first_lsn, m.last_lsn), (0, last_lsn));
        assert_eq!((m.rec_total, m.max_expire), (was.rec_total, was.max_expire));
        assert!(m.image.is_none());
    }
    // The replay segment: the records before the replay point count too.
    let m = meta(chain[2]);
    assert_eq!(log.segs[0].0, chain[2]);
    assert_eq!((m.state, m.fill), (SegState::Sealed, log.segs[0].1));
    assert_eq!((m.first_lsn, m.seg_seq), (old[2].first_lsn, old[2].seg_seq));
    assert_eq!(u64::from(m.rec_total), m.last_lsn - m.first_lsn + 1);
    assert_eq!(m.durable, m.fill.next_multiple_of(BLOCK));
    let t = meta(chain[3]);
    assert_eq!((t.state, t.first_lsn), (SegState::Open, m.last_lsn + 1));
    assert_eq!((t.last_lsn, t.fill), (end_lsn, end.1));
    assert_eq!((t.flushed, t.durable), (end.1, end.1));
    assert!(t.image.is_some());
    assert_eq!(
        (meta(next).state, meta(next).stream),
        (SegState::Reserved, Stream::D0)
    );
    let mut want = chain.clone();
    want.push(next);
    want.sort_unstable();
    assert_eq!(segs_of(&h, |s| s == Stream::D0), want);
    assert!(segs_of(&h, is_c).is_empty());
    for s in ckpt(&h.disk).0 {
        assert_eq!(
            (meta(s).state, meta(s).stream),
            (SegState::Sealed, Stream::Ckpt)
        );
    }
    for s in segs.ssd_ids_in_use() {
        let m = segs.meta(s).expect("in use");
        let alloc = (m.free_at_alloc, m.reserve_at_alloc, m.bad);
        assert_eq!(alloc, (NONE_U32, 0, false));
    }
    // Slots: two keys in the first two segments ("fill" moved on), one in the third.
    let live = chain.iter().map(|&s| meta(s).rec_live).collect::<Vec<_>>();
    assert_eq!(live.iter().sum::<u32>() as u64, stats(&h).index_used_slots);
    assert_eq!(live[..2], [1, 1]);
}

// The table has the segment after the tail as an older D0 segment: two uses.
#[test]
fn two_claims_on_one_segment_are_fatal() {
    let mut h = new_store(40, cfg(64));
    put_ok(&mut h, b"a", b"1");
    checkpoint(&mut h);
    let mut disk = crash(h, &LOSE_ALL);
    // The reserved segment after the tail becomes a full one of long ago.
    let seg = state(&disk).seg;
    let rows = table(&disk);
    assert_eq!((rows[0].0, rows[1].1, rows[1].2), (seg, 1, 0));
    edit_entry(&mut disk, TABLE, |b| {
        b[32 + 4] = 3;
        b[32 + 8..32 + 12].copy_from_slice(&SEG_SIZE.to_le_bytes());
    });
    let h = open_with(disk, cfg(64), Vec::new());
    assert_fatal(&h, "two uses");
}

// A checkpoint whose durable slot points into a segment that is not a D0 segment.
#[test]
fn a_durable_slot_into_no_d0_segment_is_fatal() {
    let mut h = new_store(40, cfg(64));
    put_ok(&mut h, b"a", b"1");
    fill_segment(&mut h);
    put_ok(&mut h, b"b", b"2");
    checkpoint(&mut h);
    let mut disk = crash(h, &LOSE_ALL);
    let first = table(&disk)[0];
    assert_eq!((first.0, first.1, first.2), (0, 3, 0));
    edit_entry(&mut disk, TABLE, |b| b[5] = 8);
    let h = open_with(disk, cfg(64), Vec::new());
    assert_fatal(&h, "INV-7");
}

// --- acceptance 7: reads of the checkpoint ---------------------------------------------------

/// A store with some keys and a checkpoint of several segments; the disk after a crash.
fn with_checkpoint(nbuckets: u32) -> SimDisk {
    let mut h = new_store(60, cfg(nbuckets));
    for i in 0..30u8 {
        put_ok(&mut h, &[i], &[i; 500]);
    }
    checkpoint(&mut h);
    put_ok(&mut h, b"after", b"it");
    crash(h, &LOSE_ALL)
}

// Acceptance 7: one bad read of any segment of the chain, of any kind, is read again and
// changes nothing; the limit is for each segment.
#[test]
fn a_bad_read_of_a_checkpoint_segment_is_done_again_once() {
    let nbuckets = 520 * 64;
    let disk = with_checkpoint(nbuckets);
    let (segs, entries) = ckpt(&disk);
    assert_eq!(segs.len(), 3);
    let end = entries.last().expect("entries").at;
    let mut cases = vec![vec![(seg_offset(segs[2]), Fault::Flip(end), 1)]];
    for f in [Fault::Error, Fault::Short] {
        cases.push(segs.iter().map(|&s| (seg_offset(s), f, 1)).collect());
    }
    // One bit of the header and one of an entry.
    cases.push(vec![
        (
            seg_offset(segs[0]),
            Fault::Flip(seg_offset(segs[0]) + 48),
            1,
        ),
        (
            seg_offset(segs[1]),
            Fault::Flip(seg_offset(segs[1]) + 5_000),
            1,
        ),
    ]);
    let mut disk = Some(disk);
    for faults in cases {
        let n = faults.len() as u64;
        let mut h = open_with(disk.take().expect("a disk"), cfg(nbuckets), faults);
        assert_ready(&h);
        let s = stats(&h);
        assert_eq!((s.read_retries, s.err_corrupt, s.err_read), (n, 0, 0));
        assert_eq!((s.recover_replayed, s.index_used_slots), (1, 31));
        for i in 0..30u8 {
            assert_value(&mut h, &[i], &[i; 500]);
        }
        disk = Some(crash(h, &LOSE_ALL));
    }
    // The second read of a segment is the last one.
    for (fault, counts) in [
        (Fault::Error, (1, 0, 1)),
        (Fault::Short, (1, 1, 0)),
        (Fault::Flip(seg_offset(segs[1]) + 9_000), (1, 1, 0)),
    ] {
        let faults = vec![(seg_offset(segs[1]), fault, 2)];
        let h = open_with(disk.take().expect("a disk"), cfg(nbuckets), faults);
        assert_fatal(&h, &format!("CKPT segment {} ", segs[1]));
        let s = stats(&h);
        assert_eq!((s.read_retries, s.err_corrupt, s.err_read), counts);
        disk = Some(crash(h, &LOSE_ALL));
    }
}

// Acceptance 7: a checkpoint that is invalid on the disk.
#[test]
fn an_invalid_checkpoint_is_fatal() {
    let nbuckets = 300 * 64;
    type Damage = fn(&mut SimDisk, u32);
    let head = |disk: &mut SimDisk, seg: u32, f: fn(&mut SegHeader)| {
        let mut h = header(disk, seg).expect("a header");
        f(&mut h);
        poke_header(disk, seg, &h);
    };
    let _ = head;
    fn edit(disk: &mut SimDisk, seg: u32, f: fn(&mut SegHeader)) {
        let mut h = header(disk, seg).expect("a header");
        f(&mut h);
        poke_header(disk, seg, &h);
    }
    let cases: [(&str, Damage); 12] = [
        ("header", |d, s| d.poke(seg_offset(s), &[0; 64])),
        ("stream", |d, s| edit(d, s, |h| h.stream = Stream::D0)),
        ("names segment", |d, s| edit(d, s, |h| h.seg_id.0 += 1)),
        ("store id", |d, s| edit(d, s, |h| h.store_id ^= 1)),
        ("chain_seq", |d, s| edit(d, s, |h| h.chain_seq += 1)),
        ("BadCrc", |d, _| {
            let at = entry(d, MAIN).at;
            flip(d, at + 100);
        }),
        ("no next segment", |d, _| {
            let at = entry(d, END).at;
            d.poke(at, &[0; 16]);
        }),
        ("pages", |d, _| edit_entry(d, STATE, |b| b[36] ^= 1)),
        ("overflow slots", |d, _| {
            edit_entry(d, STATE, |b| b[40] ^= 1)
        }),
        ("table entries", |d, _| edit_entry(d, STATE, |b| b[44] ^= 1)),
        ("ckpt_lsn", |d, _| edit_entry(d, STATE, |b| b[0] ^= 1)),
        // `freq` of a slot (`docs/formats.md` section 9.2).
        ("read counter", |d, _| {
            edit_entry(d, MAIN, |b| {
                let slot = b.chunks_mut(8).find(|w| w.iter().any(|&x| x != 0));
                slot.expect("a slot")[7] |= 0b10;
            });
        }),
    ];
    let segs = ckpt(&with_checkpoint(nbuckets)).0;
    for (why, damage) in cases {
        // The header of the second segment, too.
        for seg in &segs {
            let mut disk = with_checkpoint(nbuckets);
            damage(&mut disk, *seg);
            let h = open_with(disk, cfg(nbuckets), Vec::new());
            assert_fatal(&h, why);
            let s = stats(&h);
            assert_eq!(
                (s.read_retries, s.err_corrupt, s.err_read),
                (1, 1, 0),
                "{why}"
            );
        }
    }
    // The pointer to it is outside the file, or there is an LSN and no pointer.
    for (first, why) in [
        (Some(SegId(60)), "past the last segment"),
        (None, "no checkpoint"),
    ] {
        let mut disk = with_checkpoint(nbuckets);
        let sb = Superblock {
            ckpt_first_seg: first,
            ..superblock(&disk)
        };
        let mut bytes = [0; SB_SIZE as usize];
        emberkv_core::superblock::encode_superblock(&sb, &mut bytes);
        disk.poke(0, &bytes);
        disk.poke(SB_SIZE, &bytes);
        let h = open_with(disk, cfg(nbuckets), Vec::new());
        assert_fatal(&h, why);
    }
}

// --- acceptance 9 and 16: the next run ---------------------------------------------------------

// Acceptance 9: two runs after one checkpoint, and the crashes between them. The bytes
// replayed count for the next checkpoint: it comes by itself in the third run.
#[test]
fn data_of_every_run_since_the_checkpoint_is_there() {
    let mut c = cfg(64);
    let mut h = new_store(40, c.clone());
    put_ok(&mut h, b"zero", &[0; 700]);
    checkpoint(&mut h);
    c.ckpt_d0_bytes = 10 * u64::from(BLOCK);
    let mut n = 0;
    let runs = 3;
    for round in 0..runs {
        // Four blocks in each run: ten since the checkpoint in the third one.
        for _ in 0..4 {
            assert_eq!(stats(&h).ckpt_count, u64::from(round == 0));
            n += 1;
            put_ok(&mut h, format!("key{n}").as_bytes(), &[n; 3_000]);
            if n >= 10 {
                break;
            }
        }
        if n >= 10 {
            break;
        }
        h = open(crash(h, &LOSE_ALL), c.clone());
        assert_eq!(stats(&h).recover_replayed, u64::from(n));
        assert_eq!(h.machine.shard.ckpt_lsn(), 1);
        for i in 1..=n {
            assert_value(&mut h, format!("key{i}").as_bytes(), &[i; 3_000]);
        }
    }
    assert_eq!((n, stats(&h).ckpt_count), (10, 1));
    // The segments of the old checkpoint are free again.
    assert_eq!(segs_of(&h, |s| s == Stream::Ckpt), ckpt(&h.disk).0);
    // The last record was on its way to the disk when the checkpoint began.
    let mut h = open(crash(h, &LOSE_ALL), c);
    assert_eq!(stats(&h).recover_replayed, 1);
    assert_value(&mut h, b"zero", &[0; 700]);
    for i in 1..=n {
        assert_value(&mut h, format!("key{i}").as_bytes(), &[i; 3_000]);
    }
}

/// `seg_seq` of the next segment the shard opens, a RAM one.
fn next_seg_seq(h: &mut H) -> u64 {
    assert_eq!(run(h, put(Class::Cache, b"c", b"v")), Response::Ok);
    let meta = h.machine.shard.segtab().meta(SegId(RAM_SEG_BASE));
    meta.expect("the first RAM segment").seg_seq
}

// Acceptance 16: from the state entry, from the header of a D0 segment replayed, and from
// the header of the last CKPT segment.
#[test]
fn next_seg_seq_is_past_every_number_seen() {
    // RAM segments took numbers before the checkpoint: the state entry is the largest.
    let mut h = new_store(60, cfg(64));
    put_ok(&mut h, b"a", b"1");
    fill_cache(&mut h, 1);
    checkpoint(&mut h);
    let disk = crash(h, &LOSE_ALL);
    let seq = state(&disk).next_seg_seq;
    let (segs, _) = ckpt(&disk);
    assert!(header(&disk, segs[0]).expect("a header").seg_seq < seq);
    let mut h = open(disk, cfg(64));
    assert_eq!(next_seg_seq(&mut h), seq);

    // More of them after it, then a D0 segment.
    checkpoint_after_put(&mut h);
    for i in 0..600u32 {
        run(&mut h, put(Class::Cache, &i.to_le_bytes(), &[1; VAL_MAX]));
    }
    fill_segment(&mut h);
    put_ok(&mut h, b"b", &[2; VAL_MAX]);
    let last = tail(&h).0;
    let disk = crash(h, &LOSE_ALL);
    let of_d0 = header(&disk, last).expect("a header").seg_seq;
    assert!(of_d0 > state(&disk).next_seg_seq);
    let mut h = open(disk, cfg(64));
    assert_eq!(next_seg_seq(&mut h), of_d0 + 1);

    // A state entry with a smaller number than the segment that holds it.
    checkpoint_after_put(&mut h);
    let mut disk = crash(h, &LOSE_ALL);
    edit_entry(&mut disk, STATE, |b| {
        b[16..24].copy_from_slice(&1u64.to_le_bytes())
    });
    let (segs, _) = ckpt(&disk);
    let of_ckpt = header(&disk, segs[0]).expect("a header").seg_seq;
    let of_d0 = header(&disk, state(&disk).seg).expect("a header").seg_seq;
    assert!(of_ckpt > of_d0);
    let mut h = open(disk, cfg(64));
    assert_eq!(next_seg_seq(&mut h), of_ckpt + 1);

    // A state entry with a much larger one: segments were opened during the checkpoint.
    let mut disk = crash(h, &LOSE_ALL);
    edit_entry(&mut disk, STATE, |b| {
        b[16..24].copy_from_slice(&(of_ckpt + 100).to_le_bytes());
    });
    let mut h = open(disk, cfg(64));
    assert_eq!(next_seg_seq(&mut h), of_ckpt + 100);
}

fn checkpoint_after_put(h: &mut H) {
    put_ok(h, b"due", b"a checkpoint");
    checkpoint(h);
}

// --- acceptance 10, 11, D-33: the replay point ----------------------------------------------------

// Acceptance 10: a record with the right LSN and a valid CRC at the replay point, of an
// older run than the checkpoint.
#[test]
fn a_record_of_an_older_epoch_at_the_replay_point_is_not_accepted() {
    let mut h = new_store(40, cfg(64));
    put_ok(&mut h, b"a", b"1");
    // Epoch 2.
    let mut h = open(crash(h, &LOSE_ALL), cfg(64));
    put_ok(&mut h, b"a", b"2");
    checkpoint(&mut h);
    let disk = crash(h, &LOSE_ALL);
    let s = state(&disk);
    assert_eq!((s.ckpt_lsn, s.epoch), (2, 2));
    let mut disk = Some(disk);
    for epoch in [1, 2] {
        let spec = RecordSpec {
            lsn: 3,
            epoch,
            expire_at: 0,
            class: Class::Durable,
            tombstone: false,
            home: None,
            key: b"a",
            value: b"poked",
        };
        let mut bytes = [0; 512];
        encode(&spec, &crc(), &mut bytes);
        let mut d = disk.take().expect("a disk");
        d.poke(seg_offset(s.seg) + u64::from(s.off), &bytes);
        let mut h = open(d, cfg(64));
        let accepted = epoch == 2;
        assert_eq!(stats(&h).recover_replayed, u64::from(accepted));
        let value: &[u8] = if accepted { b"poked" } else { b"2" };
        assert_value(&mut h, b"a", value);
        assert_eq!(h.machine.shard.install_mark(), 2 + u64::from(accepted));
        disk = Some(crash(h, &LOSE_ALL));
    }
}

/// A checkpoint whose replay point is offset 64 of a segment with no durable header: the
/// commit that opens it is held back. The disk after a crash that loses that commit.
fn lost_first_commit(more: usize) -> (SimDisk, State) {
    let mut h = new_store(40, cfg(64));
    put_ok(&mut h, b"a", b"1");
    let full = fill_segment(&mut h);
    let next = d0_reserved(&h)[0];
    h.request(1, 7, dput(b"lost", &[3; VAL_MAX]));
    for _ in 0..more {
        h.request(1, 7, dput(b"lost too", &[4; VAL_MAX]));
    }
    start_ckpt(&mut h);
    let of_next =
        |a: &Act| matches!(a, Act::Write { offset, .. } if place_of(*offset) == Some(next));
    finish_ckpt(&mut h, of_next);
    check(&h);
    let disk = crash(h, &LOSE_ALL);
    let s = state(&disk);
    assert_eq!((s.seg, s.off, s.chain_seq), (next, SEG_HDR, 2));
    assert_eq!(header(&disk, full).expect("a header").chain_seq, 1);
    (disk, s)
}

fn place_of(offset: u64) -> Option<u32> {
    (offset >= SEG_BASE).then(|| place(offset).0)
}

// Acceptance 11.
#[test]
fn a_replay_segment_that_never_became_durable_is_opened_anew() {
    let (disk, s) = lost_first_commit(1);
    assert_eq!(header(&disk, s.seg), None);
    let mut h = open(disk, cfg(64));
    assert_opened_in_order(&h);
    let st = stats(&h);
    assert_eq!(
        (st.recover_replayed, st.read_retries, st.err_corrupt),
        (0, 1, 0)
    );
    assert_eq!(h.machine.shard.install_mark(), s.ckpt_lsn);
    // It is the only one the log has: no reserved segment after it.
    assert_eq!(d0_reserved(&h), [s.seg]);
    assert_eq!(
        run(&mut h, get(Class::Durable, b"lost")),
        Response::NotFound
    );
    assert_value(&mut h, b"a", b"1");
    assert_eq!(header(&h.disk, s.seg), None);
    put_ok(&mut h, b"b", b"2");
    check(&h);
    let head = header(&h.disk, s.seg).expect("a header");
    assert_eq!(
        (head.chain_seq, head.first_lsn),
        (s.chain_seq, s.ckpt_lsn + 1)
    );
    let mut h = open(crash(h, &LOSE_ALL), cfg(64));
    assert_eq!(stats(&h).recover_replayed, 1);
    assert_value(&mut h, b"a", b"1");
    assert_value(&mut h, b"b", b"2");
}

// The header of the lost commit reached the disk, or the one of a commit that an earlier
// crash lost. It names a next segment that is a CKPT segment by now: none of that counts,
// the segment is opened anew.
#[test]
fn a_leftover_header_at_the_replay_point_is_not_used() {
    for (first_lsn, wrong_chain) in [(0, false), (7, false), (0, true)] {
        let (mut disk, s) = lost_first_commit(0);
        let (ckpt_segs, _) = ckpt(&disk);
        let left = SegHeader {
            stream: Stream::D0,
            seg_id: SegId(s.seg),
            created_s: START_S,
            seg_seq: 2,
            first_lsn: s.ckpt_lsn + 1 + first_lsn,
            next_seg: Some(SegId(ckpt_segs[0])),
            epoch: 1,
            store_id: u64_at(&STORE_ID, 0),
            chain_seq: s.chain_seq + u64::from(wrong_chain),
        };
        poke_header(&mut disk, s.seg, &left);
        let mut h = open(disk, cfg(64));
        assert_eq!(stats(&h).read_retries, u64::from(wrong_chain));
        assert_eq!(d0_reserved(&h), [s.seg]);
        put_ok(&mut h, b"b", b"2");
        let mut h = open(crash(h, &LOSE_ALL), cfg(64));
        assert_eq!(stats(&h).recover_replayed, 1);
        assert_value(&mut h, b"a", b"1");
        assert_value(&mut h, b"b", b"2");
    }
}

// The D0 tail ends with its segment: the replay point is the start of the reserved one.
#[test]
fn a_replay_point_after_a_full_segment() {
    let mut h = new_store(40, cfg(64));
    put_ok(&mut h, b"a", b"1");
    let full = fill_segment(&mut h);
    assert_eq!(tail(&h), (full, SEG_SIZE));
    let next = d0_reserved(&h)[0];
    checkpoint(&mut h);
    for round in 0..2u8 {
        h = open(crash(h, &LOSE_ALL), cfg(64));
        let s = state(&h.disk);
        assert_eq!((s.seg, s.off, s.chain_seq), (next, SEG_HDR, 2));
        assert_eq!(d0_reserved(&h), [next]);
        let segs = h.machine.shard.segtab();
        let m = segs.meta(SegId(full)).expect("in use");
        assert_eq!(
            (m.state, m.fill, m.durable),
            (SegState::Sealed, SEG_SIZE, SEG_SIZE)
        );
        assert_value(&mut h, b"fill", &[1; VAL_MAX]);
        assert_eq!(stats(&h).recover_replayed, 0, "round {round}");
    }
    put_ok(&mut h, b"b", b"2");
    let mut h = open(crash(h, &LOSE_ALL), cfg(64));
    assert_value(&mut h, b"b", b"2");
    assert_value(&mut h, b"a", b"1");
}

// D-33: the replay point is inside a segment whose header is not valid.
#[test]
fn a_replay_segment_without_its_header_is_fatal() {
    let mut h = new_store(40, cfg(64));
    put_ok(&mut h, b"a", b"1");
    checkpoint(&mut h);
    put_ok(&mut h, b"b", b"2");
    let disk = crash(h, &LOSE_ALL);
    let s = state(&disk);
    assert!(s.off > SEG_HDR);
    let at = seg_offset(s.seg);
    // One bad read is not enough.
    for fault in [Fault::Flip(at + 3), Fault::Flip(at + 48), Fault::Error] {
        let mut h = new_from(&disk, vec![(at, fault, 1)]);
        assert_ready(&h);
        assert_eq!(stats(&h).read_retries, 1);
        assert_value(&mut h, b"a", b"1");
        assert_value(&mut h, b"b", b"2");
    }
    type Damage = fn(&mut SegHeader);
    let cases: [Option<Damage>; 5] = [
        None,
        Some(|h| h.chain_seq += 1),
        Some(|h| h.stream = Stream::C(0)),
        Some(|h| h.seg_id.0 += 1),
        Some(|h| h.store_id ^= 1),
    ];
    for damage in cases {
        let mut copy = copy_of(&disk);
        match damage {
            None => copy.poke(at, &[0; SEG_HDR as usize]),
            Some(f) => {
                let mut h = header(&copy, s.seg).expect("a header");
                f(&mut h);
                poke_header(&mut copy, s.seg, &h);
            }
        }
        let h = open_with(copy, cfg(64), Vec::new());
        assert_fatal(&h, "replay point");
        assert_eq!(stats(&h).read_retries, 1);
    }
}

/// The same bytes on another disk.
fn copy_of(disk: &SimDisk) -> SimDisk {
    let mut copy = SimDisk::new(disk.size());
    copy.poke(0, &disk.read(0, 2 * BLOCK));
    let segs = (disk.size() - SEG_BASE) / u64::from(SEG_SIZE);
    for seg in 0..segs as u32 {
        let image = disk.read(seg_offset(seg), SEG_SIZE);
        if image.iter().any(|&b| b != 0) {
            copy.poke(seg_offset(seg), &image);
        }
    }
    copy
}

fn new_from(disk: &SimDisk, faults: Vec<(u64, Fault, u32)>) -> H {
    open_with(copy_of(disk), cfg(64), faults)
}

// A replay point inside a block is a record of a commit that was durable: when it is not
// there any more, the store does not open.
#[test]
fn a_lost_record_at_a_replay_point_inside_a_block_is_fatal() {
    let c = cfg(300);
    let mut h = new_store(80, c.clone());
    put_ok(&mut h, b"cold", b"old");
    // Its segment leaves the RAM.
    while h
        .machine
        .shard
        .segtab()
        .meta(SegId(0))
        .expect("D0")
        .image
        .is_some()
    {
        fill_segment(&mut h);
        put_ok(&mut h, b"next", b"segment");
    }
    // One commit with two records after another commit; the second one waits for its
    // verification read while the checkpoint runs.
    h.request(1, 1, dput(b"first", b"1"));
    h.request(1, 2, dput(b"second", b"2"));
    h.request(1, 3, dput(b"cold", b"new"));
    let is_read = |a: &Act| matches!(a, Act::Read { .. });
    while complete(&mut h, |a| !is_read(a)) {}
    assert_eq!(h.machine.shard.uninstalled_lsns().len(), 1);
    start_ckpt(&mut h);
    finish_ckpt(&mut h, is_read);
    let disk = crash(h, &LOSE_ALL);
    let s = state(&disk);
    assert!(!s.off.is_multiple_of(BLOCK) && s.off > SEG_HDR, "{s:?}");
    assert_eq!(find(&disk, s.seg, b"cold"), s.off);

    let mut good = open(copy_of(&disk), c.clone());
    assert_eq!(stats(&good).recover_replayed, 1);
    assert_value(&mut good, b"cold", b"new");
    assert_value(&mut good, b"second", b"2");
    let mut bad = copy_of(&disk);
    flip(&mut bad, seg_offset(s.seg) + u64::from(s.off) + 36);
    let h = open_with(bad, c, Vec::new());
    assert_fatal(&h, "the D0 log is damaged");
    assert_eq!(stats(&h).read_retries, 1);
}

// --- acceptance 13: a chain that changes while it is copied ----------------------------------------

// Acceptance 13.
#[test]
fn an_overflow_bucket_that_moves_to_a_later_page_during_the_copy() {
    const PAGES: u32 = 60;
    let nbuckets = PAGES * 64;
    let mut c = cfg(nbuckets);
    c.ckpt_pages_per_tick = 1;
    let mut h = new_store(40, c.clone());
    // Bucket 5: seven slots, seven in O0, and K alone in O1.
    let b: Vec<_> = keys_of(nbuckets, |b| b == 5).take(15).collect();
    for k in &b {
        put_ok(&mut h, k, &k.repeat(5));
    }
    assert_eq!(stats(&h).index_overflow_buckets, 2);
    let k = &b[14];
    // Of O0 one slot is left.
    for gone in &b[7..13] {
        assert_eq!(run(&mut h, ddel(gone)), Response::Ok);
    }
    // Another bucket, of the last page, is full without an overflow bucket.
    let last = (PAGES - 1) * 64 + 9;
    let other: Vec<_> = keys_of(nbuckets, |b| b == last).take(8).collect();
    for k in &other[..7] {
        put_ok(&mut h, k, b"other");
    }
    assert_eq!(stats(&h).index_overflow_buckets, 2);
    // The page of bucket 5 is copied in the first tick.
    start_ckpt(&mut h);
    for (op, left) in [(ddel(&b[13]), 1), (dput(&other[7], b"in O0"), 2)] {
        h.request(1, 7, op);
        while h.take_replies().is_empty() {
            assert!(h.step());
        }
        assert_eq!(stats(&h).index_overflow_buckets, left);
    }
    assert_eq!(stats(&h).ckpt_count, 0);
    finish_ckpt(&mut h, |_| false);
    check(&h);
    let mut h = open(crash(h, &LOSE_ALL), c);
    assert_eq!(stats(&h).recover_replayed, 2);
    assert_value(&mut h, k, &k.repeat(5));
    for k in &b[..7] {
        assert_value(&mut h, k, &k.repeat(5));
    }
    for gone in &b[7..14] {
        assert_eq!(run(&mut h, get(Class::Durable, gone)), Response::NotFound);
    }
    for k in &other[..7] {
        assert_value(&mut h, k, b"other");
    }
    assert_value(&mut h, &other[7], b"in O0");
}

// --- acceptance 17: the replay segment before the replay point ----------------------------------------

/// A store with the key `k` before the replay point, in the segment of the tail.
fn before_the_point() -> (SimDisk, u64) {
    let mut h = new_store(40, cfg(64));
    put_ok(&mut h, b"first", b"1");
    put_ok(&mut h, b"k", &[8; 6_000]);
    put_ok(&mut h, b"last", b"3");
    checkpoint(&mut h);
    let disk = crash(h, &LOSE_ALL);
    let s = state(&disk);
    let at = find(&disk, s.seg, b"k");
    assert!(at < s.off);
    (disk, seg_offset(s.seg) + u64::from(at))
}

// Acceptance 17, first test: one bad read.
#[test]
fn a_bad_read_before_the_replay_point_is_done_again() {
    let (disk, k) = before_the_point();
    let read = k / u64::from(SEG_SIZE) * u64::from(SEG_SIZE);
    assert_eq!(read, seg_offset(state(&disk).seg));
    // In the value, in its later block, and a `total_len` that becomes 0.
    for at in [k + 100, k + 5_000] {
        let mut h = new_from(&disk, vec![(read, Fault::Flip(at), 1)]);
        assert_ready(&h);
        assert_value(&mut h, b"k", &[8; 6_000]);
        assert_value(&mut h, b"last", b"3");
        let s = stats(&h);
        assert_eq!((s.read_retries, s.err_corrupt, s.err_read), (1, 0, 0));
        let m = h.machine.shard.segtab().meta(SegId(place(read).0));
        assert_eq!(m.expect("in use").rec_total, 3);
    }
}

// Acceptance 17, second test: a tear an earlier crash has left.
#[test]
fn an_old_tear_before_the_replay_point_stays() {
    let mut h = new_store(40, cfg(64));
    // One commit with two records, the second one torn.
    h.request(1, 1, dput(b"first", b"1"));
    h.request(1, 2, dput(b"second", b"2"));
    h.request(1, 3, dput(b"torn", &[6; 8_000]));
    h.run_until_idle();
    h.take_replies();
    let seg = tail(&h).0;
    let mut disk = crash(h, &LOSE_ALL);
    let at = find(&disk, seg, b"torn");
    assert!(!at.is_multiple_of(BLOCK));
    disk.poke(
        seg_offset(seg) + u64::from(at.next_multiple_of(BLOCK)),
        &[0; 4_096],
    );
    let mut h = open(disk, cfg(64));
    assert_eq!(stats(&h).recover_replayed, 2);
    put_ok(&mut h, b"after", &[9; 9]);
    checkpoint(&mut h);
    put_ok(&mut h, b"later", b"4");
    let mut disk = crash(h, &LOSE_ALL);
    // A tear also after the replay point: the segment is read again once all the same.
    for round in 0..2 {
        let mut h = open(disk, cfg(64));
        let s = stats(&h);
        assert_eq!(
            (s.recover_replayed, s.read_retries, s.err_corrupt),
            (1, 1, 0)
        );
        let m = h.machine.shard.segtab().meta(SegId(seg)).expect("in use");
        assert_eq!((m.rec_total, m.first_lsn, m.last_lsn), (4, 1, 4));
        for (k, v) in [
            (&b"first"[..], &b"1"[..]),
            (b"second", b"2"),
            (b"later", b"4"),
        ] {
            assert_value(&mut h, k, v);
        }
        assert_value(&mut h, b"after", &[9; 9]);
        let end = u64::from(tail(&h).1);
        disk = crash(h, &LOSE_ALL);
        if round == 0 {
            disk.poke(seg_offset(seg) + end + 8, &[0xEE; 700]);
        }
    }
}

// Acceptance 17, third test: the record is damaged on the disk.
#[test]
fn a_damaged_record_before_the_replay_point_is_an_error_of_its_key() {
    let (mut disk, k) = before_the_point();
    flip(&mut disk, k + 5_000);
    let mut h = open_with(disk, cfg(64), Vec::new());
    assert_eq!(h.machine.phase(), Phase::Ready, "{:?}", h.machine.fatal);
    let s = stats(&h);
    assert_eq!((s.read_retries, s.err_corrupt, s.err_read), (1, 0, 0));
    assert_eq!(run(&mut h, get(Class::Durable, b"k")), Response::ErrCorrupt);
    assert_value(&mut h, b"first", b"1");
    put_ok(&mut h, b"k", b"new");
    assert_value(&mut h, b"k", b"new");
    let mut h = open_with(crash(h, &LOSE_ALL), cfg(64), Vec::new());
    assert_value(&mut h, b"k", b"new");
}

// --- while the store opens ---------------------------------------------------------------------------

// Requests get `ErrNotReady`, `Shutdown` is remembered, the time counters (D-35) count
// from `open` to the last read of the checkpoint, to the end of the log, to `Ready`.
#[test]
fn what_arrives_while_the_store_opens_and_how_long_it_takes() {
    let nbuckets = 300 * 64;
    let disk = with_checkpoint(nbuckets);
    let (segs, _) = ckpt(&disk);
    assert_eq!(segs.len(), 2);
    let clock = Clock {
        mono_ns: 5 * NS_PER_S,
        ..clock0()
    };
    let mut h = start_open(disk, cfg(nbuckets), clock, Faults::default());
    // Superblocks, two CKPT segments, the replay segment and the one after it, the
    // superblock and its sync: 1 us, 10 us, 100 us and so on after each other.
    let mut step_ns = 1_000;
    let mut steps = 0;
    while h.machine.phase() == Phase::Booting {
        h.request(1, 7, get(Class::Durable, &[1]));
        assert_eq!(h.take_replies()[0].2, Response::ErrNotReady);
        assert_eq!(h.pending_len(), if steps == 0 { 2 } else { 1 });
        h.clock.mono_ns += step_ns;
        step_ns *= 10;
        assert!(h.step());
        steps += 1;
    }
    assert_eq!(steps, 10);
    assert_ready(&h);
    let s = stats(&h);
    let parts = (s.recover_ckpt_us, s.recover_replay_us, s.recover_total_us);
    assert_eq!(parts, (1_111, 110_000, 1_111_111_111));

    let disk = crash(h, &LOSE_ALL);
    let mut h = start_open(disk, cfg(nbuckets), clock0(), Faults::default());
    h.step();
    let now = Time {
        mono_ns: 0,
        wall_s: START_S,
    };
    let mut out = Vec::new();
    h.machine.handle(now, Event::Shutdown, &mut out);
    assert!(out.is_empty());
    h.run_until_idle();
    assert_eq!(
        (h.machine.phase(), &h.machine.fatal),
        (Phase::Stopped, &None)
    );
    assert_eq!(h.action_log().last().map(String::as_str), Some("Stopped"));
}

// `wall_floor` is the larger one of the superblock and the state entry.
#[test]
fn store_time_goes_on_from_the_state_entry() {
    let mut h = new_store(40, cfg(64));
    let op = Op::Put {
        class: Class::Durable,
        key: b"k".to_vec(),
        value: b"v".to_vec(),
        ttl_s: 100,
    };
    assert_eq!(run(&mut h, op), Response::Ok);
    checkpoint(&mut h);
    let mut disk = crash(h, &LOSE_ALL);
    edit_entry(&mut disk, STATE, |b| {
        b[32..36].copy_from_slice(&(START_S + 200).to_le_bytes());
    });
    // The clock says that the record is alive.
    let mut h = open(disk, cfg(64));
    assert_eq!(run(&mut h, get(Class::Durable, b"k")), Response::NotFound);
}

// The epoch of the new run is larger than the one of the state entry, too.
#[test]
fn the_epoch_goes_on_from_the_state_entry() {
    let mut h = new_store(40, cfg(64));
    put_ok(&mut h, b"k", b"v");
    checkpoint(&mut h);
    let mut disk = crash(h, &LOSE_ALL);
    assert_eq!((state(&disk).epoch, superblock(&disk).epoch), (1, 1));
    edit_entry(&mut disk, STATE, |b| b[52] = 9);
    let mut h = open(disk, cfg(64));
    assert_eq!(superblock(&h.disk).epoch, 10);
    assert_value(&mut h, b"k", b"v");
}

// --- many crashes ----------------------------------------------------------------------------------------

/// The values a durable key may have: the last one known, then those of the commands that
/// wait for their reply, in order, with their request.
type History = Vec<(u32, Option<Vec<u8>>)>;

/// What the store has been told, over all its runs.
#[derive(Default)]
struct Model {
    durable: BTreeMap<Vec<u8>, History>,
    waiting: BTreeMap<u32, Vec<u8>>,
    cache: BTreeSet<Vec<u8>>,
}

impl Model {
    fn sent(&mut self, id: u32, op: &Op) {
        let (key, value) = match op {
            Op::Put {
                class: Class::Durable,
                key,
                value,
                ..
            } => (key, Some(value.clone())),
            Op::Delete {
                class: Class::Durable,
                key,
            } => (key, None),
            Op::Put { key, .. } => {
                self.cache.insert(key.clone());
                return;
            }
            _ => return,
        };
        let first = || vec![(u32::MAX, None)];
        let history = self.durable.entry(key.clone()).or_insert_with(first);
        history.push((id, value));
        self.waiting.insert(id, key.clone());
    }

    fn answered(&mut self, id: u32, resp: &Response) {
        let Some(key) = self.waiting.remove(&id) else {
            return;
        };
        assert!(
            matches!(resp, Response::Ok | Response::NotFound),
            "{key:?}: {resp:?}"
        );
        let history = self.durable.get_mut(&key).expect("a history");
        let at = history.iter().position(|e| e.0 == id).expect("sent");
        history.drain(..at);
    }

    /// Reads every key of a store that has just been opened. From here on each key has
    /// the value it was found with.
    fn verify(&mut self, h: &mut H, ctx: &str) {
        self.waiting.clear();
        for (key, history) in &mut self.durable {
            let got = match run(h, get(Class::Durable, key)) {
                Response::Value(v) => Some(v),
                Response::NotFound => None,
                other => panic!("{ctx}: {key:?}: {other:?}"),
            };
            let allowed = history.iter().any(|(_, v)| *v == got);
            assert!(allowed, "{ctx}: {key:?} is {:?}", got.map(|v| v.len()));
            *history = vec![(u32::MAX, got)];
        }
        for key in std::mem::take(&mut self.cache) {
            let got = run(h, get(Class::Cache, &key));
            assert_eq!(got, Response::NotFound, "{ctx}: cache key {key:?}");
        }
    }
}

/// How often the random test met what it is for.
#[derive(Debug, Default)]
struct Met {
    ckpts: u64,
    opened: u32,
    from_ckpt: u32,
    /// Crashes with a checkpoint running; with its superblock on the way.
    ckpt_running: u32,
    sb_open: u32,
    /// Crashes of an opening: while it read the checkpoint, the log, and wrote.
    in_ckpt: u32,
    in_log: u32,
    in_sb: u32,
    /// Openings that replayed records of more than one segment.
    long_logs: u32,
    verify_reads: u64,
    retries: u64,
    /// Openings from a checkpoint with a slot of a record the replay came to.
    ahead: u32,
    /// Openings from a checkpoint with slots of cache records on the SSD.
    with_cache: u32,
}

fn random_profile(rng: &mut Rng) -> CrashProfile {
    let profiles = [(100, 0, 0), (0, 0, 0), (30, 20, 20), (10, 20, 60)];
    let (lose_pct, torn_pct, holes_pct) = profiles[rng.below(4) as usize];
    CrashProfile {
        lose_pct,
        torn_pct,
        holes_pct,
    }
}

/// Opens the store with its I/O completed in random order and with bad reads, and crashes
/// now and then on the way.
fn reopen(mut disk: SimDisk, c: &ShardConfig, clock: Clock, rng: &mut Rng, met: &mut Met) -> H {
    loop {
        let log = log_after_ckpt(&disk);
        let sb = superblock(&disk);
        // A crash while an opening or a checkpoint wrote one may have torn it.
        let copies = [0, SB_SIZE].map(|at| disk.read(at, BLOCK));
        let torn_sb = copies.iter().filter(|c| decode_superblock(c).is_err());
        let torn_sb = torn_sb.count() as u64;
        if sb.ckpt_first_seg.is_some() {
            let s = state(&disk);
            let slots = main_slots(&disk).into_iter();
            let ahead = |w: u64| (w >> 56) & 1 == 1 && slot_place(w) >= (s.seg, s.off);
            met.ahead += u32::from(slots.clone().any(ahead) && log.accepted > 0);
            met.with_cache += u32::from(slots.clone().any(|w| (w >> 56) & 1 == 0));
        }
        let faults = Faults {
            random: rng.chance(1, 2).then(|| rng.fork()),
            ..Faults::default()
        };
        let mut h = start_open(disk, c.clone(), clock, faults);
        let mut left = if rng.chance(1, 2) {
            rng.below(12)
        } else {
            u64::MAX
        };
        while h.machine.phase() == Phase::Booting && left > 0 {
            left -= 1;
            let i = rng.below(h.pending_len() as u64) as usize;
            assert!(h.step_at(i), "the opening waits for nothing");
            check(&h);
        }
        assert_eq!(h.machine.fatal, None);
        if h.machine.phase() == Phase::Booting {
            let wrote = h
                .machine
                .acts
                .iter()
                .any(|a| !matches!(a, Act::Read { .. }));
            // The reads of whole segments so far: the checkpoint comes first.
            let whole = |a: &&Act| matches!(a, Act::Read { len, .. } if *len > SB_SIZE);
            let last = h.machine.acts.iter().rfind(whole).copied();
            let ckpt_segs = match sb.ckpt_first_seg {
                Some(_) => ckpt(&h.disk).0,
                None => Vec::new(),
            };
            match last {
                _ if wrote => met.in_sb += 1,
                Some(Act::Read { offset, .. }) if ckpt_segs.contains(&place(offset).0) => {
                    met.in_ckpt += 1;
                }
                Some(_) => met.in_log += 1,
                None => {}
            }
            let profile = random_profile(rng);
            disk = h.crash(&mut rng.fork(), &profile);
            continue;
        }
        check(&h);
        assert_opened_in_order(&h);
        let s = stats(&h);
        assert_eq!((s.err_corrupt, s.err_read), (torn_sb, 0));
        assert_eq!(s.recover_replayed, log.accepted);
        let shard = &h.machine.shard;
        assert_eq!(shard.ckpt_lsn(), sb.ckpt_lsn);
        assert_eq!(shard.install_mark(), sb.ckpt_lsn + log.accepted);
        assert!(segs_of(&h, is_c).is_empty());
        met.opened += 1;
        met.from_ckpt += u32::from(sb.ckpt_first_seg.is_some());
        met.long_logs += u32::from(log.segs.len() > 1);
        met.verify_reads += s.recover_verify_reads;
        met.retries += s.read_retries;
        h.machine.faults.borrow_mut().random = None;
        return h;
    }
}

/// Names the seed of a test that fails.
struct Seed(u64);

impl Drop for Seed {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("RECOVER_FIRST={} RECOVER_SEEDS=1", self.0);
        }
    }
}

/// One store: load, crash, opening, over and over.
fn many_crashes(seed: u64, met: &mut Met) {
    const KEYS: u64 = 400;
    let mut rng = Rng::new(seed ^ 0xC0DE);
    let mut c = cfg([5, 130, 6 * 64 + 20][seed as usize % 3]);
    c.ckpt_d0_bytes = [1, 40 << 10, 300 << 10, 3 << 20][seed as usize % 4];
    c.ckpt_pages_per_tick = 1 + rng.below(3) as u32;
    let mut h = new_store(100, c.clone());
    let mut model = Model::default();
    let mut id = 0u32;
    for round in 0..6 {
        let steps = [30, 300, 2_500][rng.below(3) as usize];
        let steps = steps + rng.below(steps);
        // Now and then enough cache data to fill the RAM, so that the SSD gets some.
        let flood = seed % 12 == 11 && round % 3 == 1;
        let steps = if flood { 24_000 } else { steps };
        let big = flood || rng.chance(1, 2);
        for _ in 0..steps {
            h.clock.mono_ns += rng.below(1_000_000);
            if rng.chance(1, 2) {
                if h.pending_len() > 0 {
                    h.step_at(rng.below(h.pending_len() as u64) as usize);
                }
            } else {
                id += 1;
                let class = if rng.chance(if flood { 11 } else { 4 }, 12) {
                    Class::Cache
                } else {
                    Class::Durable
                };
                let what = rng.below(10);
                // More keys than the RAM holds, read while they are new.
                let key = if flood && class == Class::Cache {
                    let back = if what < 5 { rng.below(40) } else { 0 };
                    u64::from(id).saturating_sub(back)
                } else {
                    rng.below(KEYS)
                };
                let key = format!("key-{key}").into_bytes();
                let most = if big { VAL_MAX as u64 } else { 600 };
                let len = if flood { most } else { rng.below(most) };
                let mut value = vec![id as u8; len as usize];
                value.truncate(VAL_MAX - 4);
                value.extend(id.to_le_bytes());
                let op = match what {
                    0..3 => Op::Get { class, key },
                    4 if flood => Op::Get { class, key },
                    3 => Op::Delete { class, key },
                    _ => put(class, &key, &value),
                };
                model.sent(id, &op);
                h.request(1, id, op);
            }
            for (_, id, resp) in h.take_replies() {
                model.answered(id, &resp);
            }
        }
        check(&h);
        met.ckpts += stats(&h).ckpt_count;
        assert_eq!(stats(&h).ckpt_aborted, 0);
        let segs = h.machine.shard.segtab();
        met.ckpt_running += u32::from(segs.ssd_free_counted() > segs.ssd_free());
        let sb = |a: &Act| matches!(a, Act::Write { offset, .. } if *offset < SEG_BASE);
        met.sb_open += u32::from(h.machine.queue.iter().any(|q| sb(&q.1)));
        let clock = h.clock;
        let profile = random_profile(&mut rng);
        let disk = h.crash(&mut rng.fork(), &profile);
        h = reopen(disk, &c, clock, &mut rng, met);
        model.verify(&mut h, &format!("seed {seed}, round {round}"));
        check(&h);
        h.take_replies();
    }
}

// INV-1, INV-4, INV-6 and the structure, over several crashes of one store in a row, also
// while it opens: random load of both classes with checkpoints close to each other, every
// I/O completed in a random order, bad reads while it opens.
#[test]
fn many_crashes_in_a_row_lose_nothing_that_was_acknowledged() {
    let var = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    let (first, seeds) = (var("RECOVER_FIRST"), var("RECOVER_SEEDS").unwrap_or(24));
    let mut met = Met::default();
    for seed in (first.unwrap_or(0)..).take(seeds as usize) {
        let _name = Seed(seed);
        many_crashes(seed, &mut met);
    }
    println!("{met:?}");
    if first.is_some() {
        return;
    }
    let enough = met.ckpts > 300
        && met.from_ckpt > 60
        && met.ckpt_running > 20
        && met.sb_open > 2
        && met.in_ckpt > 2
        && met.in_log > 10
        && met.in_sb > 5
        && met.long_logs > 5
        && met.verify_reads > 1_000
        && met.retries > 20
        && met.ahead > 5
        && met.with_cache > 3;
    assert!(enough, "{met:?}");
}

#[test]
fn an_unopened_post_cut_segment_stays_free_after_a_new_replay_header() {
    let c = cfg(64);
    let mut h = new_store(60, c.clone());
    put_ok(&mut h, b"before", b"acknowledged");
    let before = fill_segment(&mut h);
    let start = d0_reserved(&h)[0];
    let held = |a: &Act| matches!(a, Act::Write { offset, .. } if place_of(*offset) == Some(start));
    for i in 0..140u32 {
        h.request(1, i, dput(&i.to_le_bytes(), &[1; VAL_MAX]));
    }
    let after = tail(&h).0;
    assert_ne!(after, start);
    assert_ne!(after, before);
    assert!(h.machine.queue.iter().any(|(_, act)| held(act)));
    start_ckpt(&mut h);
    finish_ckpt(&mut h, held);
    let disk = crash(h, &LOSE_ALL);
    let cut = state(&disk);
    assert_eq!((cut.seg, cut.off), (start, SEG_HDR));
    let rows = table(&disk);
    let seq = |seg| rows.iter().find(|row| row.0 == seg).unwrap().4;
    let after_seq = seq(after);
    assert!(seq(before) < seq(start) && seq(start) < after_seq);
    assert!(header(&disk, start).is_none() && header(&disk, after).is_none());

    let mut h = open(disk, c.clone());
    assert!(h.machine.shard.segtab().meta(SegId(after)).is_none());
    assert_value(&mut h, b"before", b"acknowledged");
    put_ok(&mut h, b"new run", b"acknowledged");
    assert!(header(&h.disk, start).unwrap().seg_seq > after_seq);

    let mut interrupted = start_open(crash(h, &LOSE_ALL), c.clone(), clock0(), Faults::default());
    while complete(&mut interrupted, |a| matches!(a, Act::Read { .. })) {}
    assert_eq!(interrupted.machine.phase(), Phase::Booting);
    assert!(complete(&mut interrupted, |a| matches!(
        a,
        Act::Write { .. }
    )));
    let mut h = open(crash(interrupted, &LOSE_ALL), c);
    assert_eq!(stats(&h).recover_replayed, 1);
    assert_value(&mut h, b"before", b"acknowledged");
    assert_value(&mut h, b"new run", b"acknowledged");
    let after = h.machine.shard.segtab().meta(SegId(after));
    assert!(after.is_none_or(|m| m.state == SegState::Reserved));
}

// Acceptance 17. The crash tears a pending batch before a later checkpoint cut.
#[test]
fn a_real_torn_batch_before_the_cut_survives_interrupted_recovery() {
    let prefix_tear = CrashProfile {
        lose_pct: 0,
        torn_pct: 100,
        holes_pct: 0,
    };
    let c = cfg(64);
    let mut h = new_store(40, c.clone());
    put_ok(&mut h, b"earlier", b"acknowledged");
    h.request(1, 1, dput(b"gate", b"acknowledged"));
    h.request(1, 2, dput(b"prefix", b"survives"));
    h.request(1, 3, dput(b"tear", &[6; 8_000]));
    assert!(complete(&mut h, |a| matches!(a, Act::Write { .. })));
    assert!(complete(&mut h, |a| *a == Act::Sync));
    assert_eq!(h.take_replies(), [(1, 1, Response::Ok)]);
    assert_eq!(h.pending_len(), 1);

    let mut h = open(crash(h, &prefix_tear), c.clone());
    assert_eq!(stats(&h).recover_replayed, 3);
    assert_eq!(stats(&h).read_retries, 1);
    assert_value(&mut h, b"prefix", b"survives");
    assert_eq!(
        run(&mut h, get(Class::Durable, b"tear")),
        Response::NotFound
    );
    put_ok(&mut h, b"after tear", b"acknowledged");

    h.request(1, 4, dput(b"at cut", &[7; 8_000]));
    let (seg, _) = tail(&h);
    let held = |a: &Act| matches!(a, Act::Write { offset, .. } if place_of(*offset) == Some(seg));
    assert!(h.machine.queue.iter().any(|(_, act)| held(act)));
    start_ckpt(&mut h);
    finish_ckpt(&mut h, held);
    let disk = crash(h, &LOSE_ALL);
    let cut = state(&disk);
    assert_eq!(cut.seg, seg);
    assert!(cut.off.is_multiple_of(BLOCK));
    let mut interrupted = start_open(disk, c.clone(), clock0(), Faults::default());
    while complete(&mut interrupted, |a| matches!(a, Act::Read { .. })) {}
    assert_eq!(interrupted.machine.phase(), Phase::Booting);
    assert!(complete(&mut interrupted, |a| matches!(
        a,
        Act::Write { .. }
    )));
    let mut h = open(crash(interrupted, &LOSE_ALL), c);
    assert_eq!(stats(&h).recover_replayed, 0);
    assert_eq!((stats(&h).read_retries, stats(&h).err_corrupt), (1, 0));
    for key in [&b"earlier"[..], b"gate", b"after tear"] {
        assert_value(&mut h, key, b"acknowledged");
    }
    assert_value(&mut h, b"prefix", b"survives");
    for key in [&b"tear"[..], b"at cut"] {
        assert_eq!(run(&mut h, get(Class::Durable, key)), Response::NotFound);
    }
}

#[test]
fn a_blank_first_read_at_offset_64_is_retried() {
    let c = cfg(64);
    let (disk, cut) = lost_first_commit(0);
    let mut h = open(disk, c.clone());
    put_ok(&mut h, b"after checkpoint", b"acknowledged");
    let disk = crash(h, &LOSE_ALL);
    assert_eq!(log_after_ckpt(&disk).accepted, 1);
    let mut h = open_with(disk, c, vec![(seg_offset(cut.seg), Fault::BlankBlock, 1)]);
    assert_ready(&h);
    assert_value(&mut h, b"a", b"1");
    assert_value(&mut h, b"after checkpoint", b"acknowledged");
    assert_eq!(stats(&h).read_retries, 1);
}
