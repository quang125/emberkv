//! T-5.2: cache segments written to a simulated disk, read back, and lost in a crash;
//! and the runner, which must not take a cache write for a commit write.

use emberkv_buf::AlignedBuf;
use emberkv_core::api::{
    Action, DiskView, Event, IoBuf, IoId, Machine, Op, Phase, Response, ShardConfig,
};
use emberkv_core::consts::{
    BLOCK, CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD, SEG_BASE,
    SEG_HDR, SEG_SIZE, VAL_MAX,
};
use emberkv_core::record::{decode_seg_header, encode_seg_header, walk_segment, SegHeader};
use emberkv_core::segtab::{ssd_offset, SegState};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{format, FormatConfig};
use emberkv_core::types::{Class, SegId, Stream, Time};
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::{CrashProfile, SimDisk};
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;
use emberkv_sim::runner::{RunStats, Runner};
use emberkv_sim::scenario::{scenario, Chance, Scenario};

const SSD_SEGS: u32 = 64;
const STORE_ID: [u8; 16] = *b"stage5-cwrite-01";
const HASH_SEED: u64 = 0x5C5C;
/// Records of a full-size value that fill one segment, and three more.
const FILL: u32 = 130;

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
        wall_s: 1_000,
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

/// Opens the store on `disk` and waits until it is ready and idle.
fn open(disk: SimDisk) -> H {
    let clock = Clock {
        mono_ns: 0,
        wall_s: 1_000,
    };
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

/// The cache segments on their way to the disk (sealed, with an image), or written
/// (sealed, without one).
fn sealed_c(h: &H, with_image: bool) -> Vec<SegId> {
    let segs = h.machine.segtab();
    let ids = segs.ssd_ids_in_use().into_iter();
    ids.filter(|&s| {
        let m = segs.meta(s).expect("in use");
        matches!(m.stream, Stream::C(_))
            && m.state == SegState::Sealed
            && m.image.is_some() == with_image
    })
    .collect()
}

fn hot_key(i: u32) -> String {
    format!("hot-{i:03}")
}

fn hot_value(i: u32, round: u8) -> Vec<u8> {
    let mut v = vec![round; VAL_MAX];
    v[..4].copy_from_slice(&i.to_le_bytes());
    v
}

/// Stores `FILL` cache records, reads each once, then writes cold records until the
/// first ones have filled a buffer of C1. Its `Write` is left in flight.
fn until_a_cache_write_is_out(h: &mut H, round: u8) -> SegId {
    for i in 0..FILL {
        let op = put(Class::Cache, &hot_key(i), &hot_value(i, round), 3_600);
        assert_eq!(now(h, op), Response::Ok);
        let got = now(h, get(Class::Cache, &hot_key(i)));
        assert_eq!(got, Response::Value(hot_value(i, round)));
    }
    for i in 0..10_000 {
        if let Some(&seg) = sealed_c(h, true).first() {
            check(h);
            return seg;
        }
        let op = put(Class::Cache, &format!("cold-{i}"), &[1; VAL_MAX], 0);
        assert_eq!(now(h, op), Response::Ok);
    }
    panic!("no cache write: {:?}", h.machine.stats());
}

/// The writes of whole segments in the log, and the syncs after the first of them.
fn big_writes_and_syncs(h: &H) -> (usize, usize) {
    let log = h.action_log();
    let len = format!("len: {SEG_SIZE}");
    let big = |a: &&String| a.starts_with("Write") && a.contains(&len);
    let first = log.iter().position(|a| big(&a)).unwrap_or(log.len());
    let syncs = log[first..].iter().filter(|a| a.starts_with("Sync"));
    (log.iter().filter(big).count(), syncs.count())
}

// Acceptance 1, 2, 4 and 5 on a simulated disk, through eviction by the tick alone.
#[test]
fn a_full_buffer_is_written_once_and_read_back() {
    let mut h = open(new_disk());
    let seg = until_a_cache_write_is_out(&mut h, 1);
    assert_eq!(big_writes_and_syncs(&h), (1, 0));
    let s = h.machine.stats().clone();
    assert_eq!(s.ssd_bytes_c, u64::from(SEG_SIZE));
    assert_eq!((s.hit_ssd_cache, s.ssd_reads_get), (0, 0));
    // Written, but not yet: the image serves the GET.
    let got = now(&mut h, get(Class::Cache, &hot_key(0)));
    assert_eq!(got, Response::Value(hot_value(0, 1)));
    assert_eq!(h.machine.stats().ssd_reads_get, 0);

    h.run_until_idle();
    assert_eq!(sealed_c(&h, false), [seg]);
    assert_eq!(sealed_c(&h, true), []);
    check(&h);

    let bytes = h.disk.read(ssd_offset(seg, 0), SEG_SIZE);
    let header = decode_seg_header(&bytes).expect("a valid header");
    assert_eq!((header.stream, header.seg_id), (Stream::C(1), seg));
    let mut records = 0;
    walk_segment(
        &bytes,
        SEG_HDR,
        h.machine.segtab().record_crc(),
        |_, rec| {
            assert_eq!(rec.value, hot_value(records, 1));
            records += 1;
            true
        },
    );
    let meta = h.machine.segtab().meta(seg).expect("in use");
    assert_eq!(records, meta.rec_total);

    // Read once from the image above, so the first GET from the SSD promotes it.
    for (key, reads) in [(0, 1), (0, 1), (1, 2), (1, 3), (1, 3)] {
        let got = run(&mut h, get(Class::Cache, &hot_key(key)));
        assert_eq!(got, Response::Value(hot_value(key, 1)));
        assert_eq!(h.machine.stats().ssd_reads_get, reads, "key {key}");
        check(&h);
    }
    let meta = h.machine.segtab().meta(seg).expect("in use");
    assert_eq!(
        meta.rec_live,
        meta.rec_total - 2,
        "two records moved to RAM"
    );
    assert_eq!(h.machine.stats().hit_ssd_cache, 3);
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
const HOLES: CrashProfile = CrashProfile {
    lose_pct: 0,
    torn_pct: 0,
    holes_pct: 100,
};
const TORN: CrashProfile = CrashProfile {
    lose_pct: 0,
    torn_pct: 100,
    holes_pct: 0,
};

fn dur_value(i: u32) -> Vec<u8> {
    vec![i as u8; 3_000]
}

fn put_durable(h: &mut H, keys: std::ops::Range<u32>) {
    for i in keys {
        let op = put(Class::Durable, &format!("dur-{i}"), &dur_value(i), 0);
        assert_eq!(run(h, op), Response::Ok);
    }
}

/// Every durable key of `0..n` is there and no cache key is.
fn only_durable_is_left(h: &mut H, n: u32) {
    check(h);
    assert!(h.machine.segtab().ssd_ids_in_use().iter().all(|&s| {
        let m = h.machine.segtab().meta(s).expect("in use");
        m.stream == Stream::D0
    }));
    for i in 0..n {
        let got = run(h, get(Class::Durable, &format!("dur-{i}")));
        assert_eq!(got, Response::Value(dur_value(i)));
    }
    for i in 0..FILL {
        for key in [hot_key(i), format!("cold-{i}")] {
            assert_eq!(run(h, get(Class::Cache, &key)), Response::NotFound);
        }
    }
}

// Acceptance 10 (INV-2, INV-4): a crash with a cache write in flight or done.
#[test]
fn a_crash_loses_the_cache_and_keeps_every_durable_key() {
    for (n, profile) in [LOSE_ALL, KEEP_ALL, TORN, HOLES].iter().enumerate() {
        for done in [false, true] {
            let mut h = open(new_disk());
            put_durable(&mut h, 0..5);
            until_a_cache_write_is_out(&mut h, 1);
            let mut durable = 5;
            if done {
                // Later commits cover the cache write with their `Sync`.
                h.run_until_idle();
                assert_eq!(sealed_c(&h, false).len(), 1);
                put_durable(&mut h, 5..8);
                durable = 8;
            }
            let disk = h.crash(&mut Rng::new(n as u64), profile);
            let mut h = open(disk);
            only_durable_is_left(&mut h, durable);

            // The store goes on: the places are used again, with other values.
            let seg = until_a_cache_write_is_out(&mut h, 2);
            h.run_until_idle();
            assert_eq!(sealed_c(&h, false), [seg]);
            let got = run(&mut h, get(Class::Cache, &hot_key(3)));
            assert_eq!(got, Response::Value(hot_value(3, 2)));
            assert_eq!(h.machine.stats().hit_ssd_cache, 1);
            check(&h);
        }
    }
}

// Acceptance 10, second part: a D0 segment that took the place of a C segment whose
// `Trim` did nothing. Valid cache records follow the D0 records of the open segment, and
// the next segment of the chain still holds the C segment whole (D-25).
#[test]
fn leftovers_of_a_cache_segment_in_a_d0_segment_are_not_replayed() {
    let mut h = open(new_disk());
    let seg = until_a_cache_write_is_out(&mut h, 1);
    h.run_until_idle();
    let old = h.disk.read(ssd_offset(seg, 0), SEG_SIZE);
    put_durable(&mut h, 0..5);

    let d0 = |h: &H, state| {
        let segs = h.machine.segtab();
        let ids = segs.ssd_ids_in_use().into_iter();
        let mut found = ids.filter(|&s| {
            let m = segs.meta(s).expect("in use");
            m.stream == Stream::D0 && m.state == state
        });
        found.next().expect("one D0 segment in this state")
    };
    let (open_seg, next) = (d0(&h, SegState::Open), d0(&h, SegState::Reserved));
    let fill = h.machine.segtab().meta(open_seg).expect("in use").fill;
    let end = fill.next_multiple_of(BLOCK);
    let mut disk = h.crash(&mut Rng::new(1), &LOSE_ALL);

    // The records do not depend on where they lie, so they are valid behind D0 too.
    let room = (SEG_SIZE - end) as usize;
    let records = &old[SEG_HDR as usize..];
    disk.poke(
        ssd_offset(open_seg, end),
        &records[..room.min(records.len())],
    );
    let mut image = old.clone();
    let header = SegHeader {
        seg_id: next,
        ..decode_seg_header(&old).expect("a valid header")
    };
    encode_seg_header(&header, &mut image);
    assert!(decode_seg_header(&image).is_ok());
    disk.poke(ssd_offset(next, 0), &image);

    let mut h = open(disk);
    only_durable_is_left(&mut h, 5);
    put_durable(&mut h, 5..9);
    let mut h = open(h.crash(&mut Rng::new(2), &LOSE_ALL));
    only_durable_is_left(&mut h, 9);
}

// ---------------------------------------------------------------------------
// The runner: which writes count as writes of a commit
// ---------------------------------------------------------------------------

/// Emits its writes at the first request.
struct Batches {
    writes: Vec<(u64, AlignedBuf)>,
    next_io: u64,
}

impl Machine for Batches {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        let Event::Request { conn, req_id, .. } = ev else {
            return;
        };
        for (offset, buf) in std::mem::take(&mut self.writes) {
            self.next_io += 1;
            let io = IoId(self.next_io);
            let buf = IoBuf::Owned(buf);
            out.push(Action::Write { io, offset, buf });
        }
        let resp = Response::NotFound;
        out.push(Action::Reply { conn, req_id, resp });
    }

    fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}

    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        Ok(())
    }

    fn phase(&self) -> Phase {
        Phase::Ready
    }
}

/// Runs a machine that writes one block at each of `writes`: the offset, and the stream
/// of the segment header in it, if any.
fn run_batches(writes: &[(u64, Option<Stream>)]) -> RunStats {
    run_batches_with(writes, 20, Chance::NEVER)
}

/// The same with `steps` steps and crashes; every life of the machine writes them again.
fn run_batches_with(writes: &[(u64, Option<Stream>)], steps: u32, crash: Chance) -> RunStats {
    let toy = scenario("toy").expect("toy exists");
    let sc = Scenario {
        name: "batches",
        steps,
        get_pct: 100,
        put_pct: 0,
        delete_pct: 0,
        disk_bytes: SEG_BASE + 4 * u64::from(SEG_SIZE),
        crash,
        ..toy
    };
    let block = |stream: Option<Stream>| {
        let mut buf = AlignedBuf::zeroed(BLOCK as usize).expect("a block");
        if let Some(stream) = stream {
            let header = SegHeader {
                stream,
                seg_id: SegId(1),
                created_s: 0,
                seg_seq: 1,
                first_lsn: 0,
                next_seg: None,
                epoch: 1,
                store_id: 1,
                chain_seq: 0,
            };
            encode_seg_header(&header, buf.as_mut_slice());
        }
        buf
    };
    let writes = writes.to_vec();
    let mut runner = Runner::new(&sc, 1, move |_, _| Batches {
        writes: writes.iter().map(|&(at, s)| (at, block(s))).collect(),
        next_io: 0,
    });
    runner.run().expect("passes");
    runner.stats()
}

// A cache write next to a commit is not a commit over two segments, or the crash modes of
// `durable-basic` would lose their target.
#[test]
fn a_cache_write_is_not_part_of_a_commit() {
    let seg = |i: u64| SEG_BASE + i * u64::from(SEG_SIZE);
    let commit = (seg(0) + u64::from(BLOCK), None);
    let straddles = |w: &[_]| run_batches(w).straddling_batches;
    assert_eq!(straddles(&[commit, (seg(1), Some(Stream::C(0)))]), 0);
    assert_eq!(straddles(&[(seg(1), Some(Stream::C(7))), commit]), 0);
    // A commit over two segments counts, with a cache write between its writes too.
    assert_eq!(straddles(&[commit, (seg(1), Some(Stream::D0))]), 1);
    let cache = (seg(2), Some(Stream::C(3)));
    assert_eq!(straddles(&[commit, cache, (seg(1), Some(Stream::D0))]), 1);
    // Only a write at the start of a segment has a header to look at.
    let inside = (seg(1) + u64::from(BLOCK), Some(Stream::C(3)));
    assert_eq!(straddles(&[commit, inside]), 1);
}

// A crash with a write in flight is counted for the kind of that write only.
#[test]
fn a_crash_counts_cache_writes_and_commit_writes_apart() {
    let run = |stream| {
        let s = run_batches_with(&[(SEG_BASE, Some(stream))], 400, Chance { num: 1, den: 4 });
        (s.crash_write_in_flight, s.crash_cache_write_in_flight)
    };
    let (commit, cache) = run(Stream::C(2));
    assert!(commit == 0 && cache > 0, "cache: {commit} {cache}");
    let (commit, cache) = run(Stream::D0);
    assert!(commit > 0 && cache == 0, "commit: {commit} {cache}");
}
