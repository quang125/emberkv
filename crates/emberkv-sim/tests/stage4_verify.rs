//! T-4.2: verification reads, for durable writes on a store that was opened
//! again and for the replay of the D0 log. After an open only the segment with
//! the tail has an image, so everything in the segments before it is cold.
//!
//! `Driver` completes the I/O in an order the test chooses, and can change what
//! a `Read` brings. The tests with hand-placed cold records are in `ops.rs`.

use std::collections::BTreeMap;

use emberkv_buf::AlignedBuf;
use emberkv_core::api::{Action, Event, IoBuf, IoError, IoId, Op, Phase, Response, ShardConfig};
use emberkv_core::consts::{
    BLOCK, CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD,
    REPLAY_READS_MAX, SEG_BASE, SEG_SIZE,
};
use emberkv_core::ops::key_hash_of;
use emberkv_core::segtab::ssd_offset;
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{format, FormatConfig};
use emberkv_core::types::{Class, SegId, Time};
use emberkv_sim::disk::{SimDisk, SyncToken, WriteToken};
use emberkv_sim::rng::Rng;

const SSD_SEGS: u32 = 40;
const STORE_ID: [u8; 16] = *b"0123456789abcdef";
const HASH_SEED: u64 = 0xFEED;
const WALL: u32 = 1000;
const EIO: IoError = IoError::Os(5);

type ReadResult = Result<AlignedBuf, IoError>;
type Model = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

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

fn at(wall_s: u32) -> Time {
    Time { mono_ns: 0, wall_s }
}

/// An I/O the shard waits for.
#[derive(Debug)]
enum Io {
    /// A `Read` of a superblock or a whole segment.
    Boot {
        io: IoId,
        offset: u64,
        len: u32,
    },
    /// Any other `Read`.
    Record {
        io: IoId,
        offset: u64,
        len: u32,
    },
    Write {
        io: IoId,
        token: WriteToken,
    },
    Sync {
        io: IoId,
        token: SyncToken,
    },
}

impl Io {
    fn is_record(&self) -> bool {
        matches!(self, Io::Record { .. })
    }
}

/// A shard on a `SimDisk` whose I/O completes when the test says so.
struct Driver {
    shard: Shard,
    disk: SimDisk,
    now: Time,
    /// In submission order.
    io: Vec<Io>,
    replies: Vec<(u32, Response)>,
    fatal: Vec<String>,
    stopped: usize,
    /// `Write`, `Sync` and `Trim` actions seen.
    changes: usize,
    /// Record reads seen, and the most in flight at once.
    record_reads: u64,
    most_reads: usize,
    next_req: u32,
}

impl Driver {
    /// Opens the store on `disk`; no I/O is complete.
    fn start(disk: SimDisk, wall_s: u32) -> Driver {
        let mut out = Vec::new();
        let shard = Shard::open(cfg(), at(wall_s), &mut out);
        let mut d = Driver {
            shard,
            disk,
            now: at(wall_s),
            io: Vec::new(),
            replies: Vec::new(),
            fatal: Vec::new(),
            stopped: 0,
            changes: 0,
            record_reads: 0,
            most_reads: 0,
            next_req: 0,
        };
        d.take(out);
        d
    }

    /// Opens the store and completes everything in submission order.
    fn open(disk: SimDisk) -> Driver {
        let mut d = Driver::start(disk, WALL);
        d.settle();
        assert_eq!(d.shard.phase(), Phase::Ready, "{:?}", d.fatal);
        d.check();
        d
    }

    fn take(&mut self, out: Vec<Action>) {
        for action in out {
            match action {
                Action::Reply { req_id, resp, .. } => self.replies.push((req_id, resp)),
                Action::Read { io, offset, len } => {
                    self.disk
                        .check_range(offset, u64::from(len))
                        .expect("a range of the file");
                    if len == SEG_SIZE || offset < SEG_BASE {
                        self.io.push(Io::Boot { io, offset, len });
                    } else {
                        self.record_reads += 1;
                        self.io.push(Io::Record { io, offset, len });
                    }
                }
                Action::Write { io, offset, buf } => {
                    self.changes += 1;
                    let data = match &buf {
                        IoBuf::Owned(buf) => buf.as_slice(),
                        IoBuf::Shared { buf, start, len } => {
                            &buf.as_slice()[*start as usize..(*start + *len) as usize]
                        }
                    };
                    let token = self.disk.submit_write(offset, data).expect("a valid write");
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
                Action::Fatal { reason } => self.fatal.push(reason),
                Action::Stopped => self.stopped += 1,
                Action::WakeAt { .. } => {}
            }
        }
        self.most_reads = self.most_reads.max(self.reads());
    }

    /// Record reads in flight.
    fn reads(&self) -> usize {
        self.io.iter().filter(|io| io.is_record()).count()
    }

    fn event(&mut self, ev: Event) {
        let mut out = Vec::new();
        self.shard.handle(self.now, ev, &mut out);
        self.shard.tick(self.now, &mut out);
        self.take(out);
    }

    /// Completes the I/O at position `at`; `fault` may change what a read brings.
    fn complete_with(&mut self, at: usize, fault: impl FnOnce(AlignedBuf) -> ReadResult) {
        let ev = match self.io.remove(at) {
            Io::Boot { io, offset, len } | Io::Record { io, offset, len } => {
                let mut buf = AlignedBuf::zeroed(len as usize).expect("a buffer");
                buf.as_mut_slice()
                    .copy_from_slice(&self.disk.read(offset, len));
                let result = fault(buf);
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
        self.event(ev);
    }

    fn complete(&mut self, at: usize) {
        self.complete_with(at, Ok);
    }

    /// Completes everything but record reads, until only they are left.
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

    fn check(&self) {
        assert_eq!(self.shard.check_invariants(&self.disk), Ok(()));
        assert_eq!(self.shard.check_quick(&self.disk), Ok(()));
    }

    fn send(&mut self, op: Op) -> u32 {
        self.next_req += 1;
        let req_id = self.next_req;
        self.event(Event::Request {
            conn: 1,
            req_id,
            op,
        });
        req_id
    }

    fn req(&mut self, op: Op) -> Response {
        let id = self.send(op);
        self.settle();
        let mut replies = std::mem::take(&mut self.replies);
        assert_eq!(replies.len(), 1, "{replies:?}");
        let (of, resp) = replies.remove(0);
        assert_eq!(of, id);
        resp
    }

    /// Writes `ops` with many in each commit, so that they lie close together.
    fn write_all(&mut self, ops: Vec<Op>) {
        for some in ops.chunks(50) {
            let mut out = Vec::new();
            for op in some {
                self.next_req += 1;
                let ev = Event::Request {
                    conn: 1,
                    req_id: self.next_req,
                    op: op.clone(),
                };
                self.shard.handle(self.now, ev, &mut out);
            }
            self.shard.tick(self.now, &mut out);
            self.take(out);
            self.settle();
        }
        let replies = std::mem::take(&mut self.replies);
        assert_eq!(replies.len(), ops.len());
        assert!(replies.iter().all(|r| r.1 == Response::Ok));
    }

    /// Writes other keys until D0 goes on in a new segment.
    fn next_segment(&mut self) {
        let opened = self.shard.stats().segs_opened;
        let mut i = 0;
        while self.shard.stats().segs_opened == opened {
            let key = format!("fill {opened} {i}");
            assert_eq!(self.req(put(key.as_bytes(), &[7; 8000])), Response::Ok);
            i += 1;
        }
    }

    #[track_caller]
    fn assert_model(&mut self, model: &Model) {
        for (key, value) in model {
            let want = value.clone().map_or(Response::NotFound, Response::Value);
            assert_eq!(self.req(get(key)), want, "{key:?}");
        }
    }

    /// Every write is synced here, so this is the disk after any crash.
    fn stop(self) -> SimDisk {
        assert!(self.io.iter().all(|io| match io {
            Io::Boot { .. } | Io::Record { .. } => true,
            Io::Write { .. } | Io::Sync { .. } => false,
        }));
        self.disk
    }
}

fn new_disk(nbuckets: u32) -> SimDisk {
    let mut disk = SimDisk::new(SEG_BASE + u64::from(SSD_SEGS) * u64::from(SEG_SIZE));
    let store = FormatConfig {
        shard_id: 0,
        nshards: 1,
        ssd_segs: SSD_SEGS,
        nbuckets,
    };
    let mut out = Vec::new();
    format(&store, STORE_ID, HASH_SEED, at(WALL), &mut out);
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

fn put(key: &[u8], value: &[u8]) -> Op {
    put_ttl(key, value, 0)
}

fn put_ttl(key: &[u8], value: &[u8], ttl_s: u32) -> Op {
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

fn del(key: &[u8]) -> Op {
    Op::Delete {
        class: Class::Durable,
        key: key.to_vec(),
    }
}

/// `n` keys with one bucket and one tag in a store of `nbuckets`.
fn colliding(nbuckets: u32, n: usize) -> Vec<Vec<u8>> {
    let mut found: Vec<Vec<u8>> = Vec::new();
    let mut want = None;
    for i in 0u32.. {
        let key = format!("c{i}").into_bytes();
        let h = key_hash_of(HASH_SEED, Class::Durable, &key);
        let place = (h.bucket(nbuckets), h.tag());
        if *want.get_or_insert(place) == place {
            found.push(key);
            if found.len() == n {
                break;
            }
        }
    }
    found
}

fn bad(mut buf: AlignedBuf) -> ReadResult {
    buf.as_mut_slice().iter_mut().for_each(|b| *b ^= 0x40);
    Ok(buf)
}

fn failed(_: AlignedBuf) -> ReadResult {
    Err(EIO)
}

// --- commands on a store that was opened again -------------------------------

// Acceptance 1 to 4 from outside the crate: only the tail has an image, so the
// old records are cold.
#[test]
fn commands_find_the_old_records_of_a_store_opened_again() {
    let keys = colliding(16, 4);
    let mut d = Driver::open(new_disk(16));
    for key in &keys[..3] {
        assert_eq!(d.req(put(key, b"old")), Response::Ok);
    }
    d.next_segment();
    let mut d = Driver::open(d.stop());
    assert_eq!(d.shard.segtab().ram_used(), 1);
    assert_eq!(
        d.shard.stats().index_used_slots,
        d.shard.stats().recover_replayed
    );
    // Held back, the reads keep the replies back, not the commit.
    let first = d.send(put(&keys[0], b"new"));
    assert_eq!(d.reads(), 3);
    d.hold_records();
    assert_eq!((d.reads(), d.replies.len()), (3, 0));
    d.check();
    d.complete(2);
    d.complete(0);
    assert!(d.replies.is_empty());
    d.complete(0);
    assert_eq!(std::mem::take(&mut d.replies), [(first, Response::Ok)]);
    assert_eq!(d.shard.stats().ssd_reads_verify, 3);

    assert_eq!(d.req(del(&keys[1])), Response::Ok);
    assert_eq!(d.req(put(&keys[3], b"fourth")), Response::Ok);
    d.check();
    let model = Model::from([
        (keys[0].clone(), Some(b"new".to_vec())),
        (keys[1].clone(), None),
        (keys[2].clone(), Some(b"old".to_vec())),
        (keys[3].clone(), Some(b"fourth".to_vec())),
    ]);
    d.assert_model(&model);
    let mut d = Driver::open(d.stop());
    d.assert_model(&model);
}

// --- the replay ---------------------------------------------------------------

/// Many keys, all written in the first segment and again or deleted in the
/// ones after it: opening it needs more reads than may be in flight.
fn overwritten(keys: u32) -> (SimDisk, Model) {
    let mut d = Driver::open(new_disk(640));
    let key = |i: u32| format!("key {i}").into_bytes();
    let value = |i: u32, round: u8| [&i.to_le_bytes()[..], &[round; 1000]].concat();
    d.write_all((0..keys).map(|i| put(&key(i), &value(i, 1))).collect());
    d.next_segment();
    let mut model = Model::new();
    let mut second = Vec::new();
    for i in 0..keys {
        if i % 5 == 0 {
            second.push(del(&key(i)));
            model.insert(key(i), None);
        } else {
            second.push(put(&key(i), &value(i, 2)));
            model.insert(key(i), Some(value(i, 2)));
        }
    }
    d.write_all(second);
    d.check();
    (d.stop(), model)
}

// Acceptance 5, whichever read comes back first.
#[test]
fn a_replay_keeps_to_the_most_reads_in_flight() {
    const KEYS: u32 = 700;
    let (mut disk, model) = overwritten(KEYS);
    let mut rng = Rng::new(7);
    for policy in ["oldest", "newest", "records last", "random"] {
        let mut d = Driver::start(disk, WALL);
        let mut waited_at_the_limit = false;
        while d.shard.phase() == Phase::Booting {
            let records = d.reads();
            assert!(records <= REPLAY_READS_MAX, "{policy}: {records}");
            waited_at_the_limit |= records == REPLAY_READS_MAX && d.io.len() == records;
            if records > 0 {
                assert_eq!(d.changes, 0, "{policy}: nothing is written before the end");
            }
            let last = d.io.len() - 1;
            let next = match policy {
                "oldest" => 0,
                "newest" => last,
                "random" => rng.below(d.io.len() as u64) as usize,
                _ => d.io.iter().position(|io| !io.is_record()).unwrap_or(last),
            };
            d.complete(next);
        }
        assert_eq!(d.shard.phase(), Phase::Ready, "{policy}: {:?}", d.fatal);
        d.settle();
        d.check();
        if policy == "records last" {
            assert!(waited_at_the_limit);
            assert_eq!(d.most_reads, REPLAY_READS_MAX);
        }
        let s = d.shard.stats().clone();
        assert!(s.recover_verify_reads >= u64::from(KEYS));
        assert_eq!(s.recover_verify_reads, d.record_reads, "{policy}");
        assert_eq!((s.ssd_reads_verify, s.ssd_reads_get), (0, 0));
        assert_eq!((s.read_retries, s.err_read, s.err_corrupt), (0, 0, 0));
        d.assert_model(&model);
        disk = d.stop();
    }
}

// A record with more candidates than the limit goes out when nothing else is in
// flight, or the store could never be opened.
#[test]
fn a_chain_of_candidates_over_the_limit_does_not_stall_the_replay() {
    const COLD: usize = REPLAY_READS_MAX + 4;
    let keys = colliding(1, COLD + 3);
    let mut d = Driver::open(new_disk(1));
    assert_eq!(d.req(put(b"other", b"1")), Response::Ok);
    d.write_all(keys[..COLD].iter().map(|k| put(k, k)).collect());
    d.next_segment();
    // Writes with one tag wait for each other, so each one has a block, and the
    // chain goes on in the second segment. In the third one: a read for `other`,
    // then the long chain, twice.
    assert_eq!(d.req(put(b"other", b"2")), Response::Ok);
    d.write_all(vec![put(&keys[COLD], b"new"), put(&keys[0], b"again")]);
    let mut d = Driver::start(d.stop(), WALL);
    let of_other = ssd_offset(SegId(0), 0);
    loop {
        d.hold_records();
        match d.io[..] {
            [Io::Record { offset, .. }] if offset == of_other => break,
            _ => d.complete(0),
        }
    }
    // The chain waits for the read before it.
    let replayed = d.shard.stats().recover_replayed;
    d.complete(0);
    assert_eq!(d.reads(), COLD);
    assert_eq!(d.shard.stats().recover_replayed, replayed + 1);
    // The next one has the same lock.
    for left in (0..COLD).rev() {
        d.complete(0);
        if left > 0 {
            assert_eq!(d.reads(), left);
        }
    }
    assert_eq!(d.reads(), COLD);
    d.settle();
    assert_eq!(d.shard.phase(), Phase::Ready, "{:?}", d.fatal);
    d.check();
    let mut model: Model = keys[..COLD]
        .iter()
        .map(|k| (k.clone(), Some(k.clone())))
        .collect();
    model.insert(b"other".to_vec(), Some(b"2".to_vec()));
    model.insert(keys[0].clone(), Some(b"again".to_vec()));
    model.insert(keys[COLD].clone(), Some(b"new".to_vec()));
    model.insert(keys[COLD + 1].clone(), None);
    d.assert_model(&model);
}

/// A store with `old` for the first key in segment 0 and `then` in segment 1,
/// followed by one more key.
fn with_history(key: &[u8], then: Vec<Op>) -> SimDisk {
    let mut d = Driver::open(new_disk(16));
    assert_eq!(d.req(put(key, b"old")), Response::Ok);
    d.next_segment();
    for op in then {
        assert_eq!(d.req(op), Response::Ok);
    }
    assert_eq!(d.req(put(b"last", b"last")), Response::Ok);
    d.stop()
}

// Two records of one key in a row, and the read for the first one is very late:
// the second one waits for it, and so does everything behind.
#[test]
fn a_second_record_of_a_key_waits_for_the_first_one() {
    type Case = (Vec<Op>, Option<&'static [u8]>);
    let cases: [Case; 4] = [
        (vec![put(b"k", b"1"), put(b"k", b"2")], Some(b"2")),
        (vec![put(b"k", b"1"), del(b"k")], None),
        (vec![del(b"k"), put(b"k", b"2")], Some(b"2")),
        (vec![del(b"k"), del(b"k")], None),
    ];
    for (then, want) in cases {
        let what = format!("{then:?}");
        let mut d = Driver::start(with_history(b"k", then), WALL);
        d.hold_records();
        assert_eq!(d.shard.phase(), Phase::Booting);
        // Everything up to the first record of the pair is counted.
        let all = d.shard.stats().recover_replayed + 2;
        assert_eq!((d.reads(), d.io.len()), (1, 1), "{what}");
        assert_eq!(d.changes, 0);
        // A bad read changes nothing for the ones that wait.
        d.complete_with(0, failed);
        assert_eq!(d.shard.stats().recover_replayed, all - 2);
        assert_eq!((d.reads(), d.io.len()), (1, 1));
        d.complete(0);
        assert!(d.shard.stats().recover_replayed >= all - 1);
        d.settle();
        assert_eq!(d.shard.phase(), Phase::Ready, "{:?}", d.fatal);
        d.check();
        let s = d.shard.stats();
        assert_eq!(s.recover_replayed, all, "{what}");
        assert_eq!((s.read_retries, s.err_read), (1, 0));
        assert_eq!(s.recover_verify_reads, d.record_reads);
        let model = Model::from([
            (b"k".to_vec(), want.map(<[u8]>::to_vec)),
            (b"last".to_vec(), Some(b"last".to_vec())),
        ]);
        d.assert_model(&model);
    }
}

// The walk goes on to the next segments while a read is out; the superblock is
// written only once the last record is installed.
#[test]
fn the_superblock_waits_for_a_read_that_the_walk_does_not_wait_for() {
    let mut d = Driver::open(new_disk(16));
    assert_eq!(d.req(put(b"k", b"old")), Response::Ok);
    d.next_segment();
    assert_eq!(d.req(put(b"k", b"new")), Response::Ok);
    d.next_segment();
    assert_eq!(d.req(put(b"last", b"last")), Response::Ok);
    let written = d.shard.stats().put_durable;
    let mut d = Driver::start(d.stop(), WALL);
    let mut together = false;
    while let Some(at) = d.io.iter().position(|io| !io.is_record()) {
        together |= d.reads() == 1;
        assert_eq!(d.changes, 0);
        d.complete(at);
    }
    assert!(together, "a segment is read while the verification is out");
    assert_eq!(d.shard.stats().recover_replayed, written);
    assert_eq!((d.shard.phase(), d.changes), (Phase::Booting, 0));
    // Nor does `Shutdown` or a tick hurry it on.
    d.event(Event::Shutdown);
    assert_eq!((d.shard.phase(), d.changes), (Phase::Booting, 0));
    d.complete(0);
    assert_eq!(d.changes, 1, "the opening superblock");
    d.settle();
    assert_eq!(d.shard.phase(), Phase::Stopped);
    assert_eq!(d.stopped, 1);
    assert_eq!(d.shard.stats().ckpt_count, 1, "the shutdown checkpoint");
}

// Acceptance 6 for the replay: bad once, the read is done again and nothing is
// lost; nor is it when it is bad twice: the damaged candidate is the old record
// of the key, or it stays next to the one that is (D-27).
#[test]
fn a_bad_verification_read_of_the_replay_is_done_again_once() {
    type Fault = fn(AlignedBuf) -> ReadResult;
    let faults: [(Fault, bool); 3] = [
        (bad, false),
        (failed, true),
        (
            |_| Ok(AlignedBuf::zeroed(2 * BLOCK as usize).expect("a buffer")),
            false,
        ),
    ];
    let keys = colliding(16, 2);
    for (fault, is_error) in faults {
        for delete in [false, true] {
            for times in [1, 2] {
                // Both keys are cold; only the second one is written again.
                let mut d = Driver::open(new_disk(16));
                for key in &keys {
                    assert_eq!(d.req(put(key, b"old")), Response::Ok);
                }
                d.next_segment();
                let op = if delete {
                    del(&keys[1])
                } else {
                    put(&keys[1], b"new")
                };
                assert_eq!(d.req(op), Response::Ok);
                let slots = d.shard.stats().index_used_slots;
                // Both candidates are read; the one of the other key is bad.
                for victim in 0..2 {
                    let disk = std::mem::replace(&mut d.disk, SimDisk::new(SEG_BASE));
                    let mut b = Driver::start(disk, WALL);
                    b.hold_records();
                    assert_eq!(b.reads(), 2);
                    let Io::Record { offset, .. } = b.io[victim] else {
                        panic!("a read of a record");
                    };
                    for _ in 0..times {
                        let of =
                            |io: &Io| matches!(io, Io::Record { offset: o, .. } if *o == offset);
                        let at = b.io.iter().position(of).expect("in flight");
                        b.complete_with(at, fault);
                    }
                    b.settle();
                    assert_eq!(b.shard.phase(), Phase::Ready, "{:?}", b.fatal);
                    b.check();
                    let s = b.shard.stats().clone();
                    assert_eq!((s.read_retries, s.recover_verify_reads), (1, 3));
                    let lasting = u64::from(times == 2);
                    let errors = if is_error { (0, lasting) } else { (lasting, 0) };
                    assert_eq!((s.err_corrupt, s.err_read), errors);
                    assert_eq!(s.index_used_slots, slots);
                    let model = Model::from([
                        (keys[0].clone(), Some(b"old".to_vec())),
                        (keys[1].clone(), (!delete).then(|| b"new".to_vec())),
                    ]);
                    b.assert_model(&model);
                    d.disk = b.stop();
                }
            }
        }
    }
}

/// Offsets of the record reads in flight, in the order the records were written.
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

/// Completes the read of the record at `offset`; `damaged`, both reads of it fail.
fn complete_record(d: &mut Driver, offset: u64, damaged: bool) {
    for _ in 0..1 + usize::from(damaged) {
        let of = |io: &Io| matches!(io, Io::Record { offset: o, .. } if *o == offset);
        let at = d.io.iter().position(of).expect("in flight");
        d.complete_with(at, if damaged { failed } else { Ok });
    }
}

// D-27: keys 0, 1 and 2 share a tag and are cold, and the reads of 0 and 2 fail
// for good. A command on key 1 finds its record, so the slots of 0 and 2 are
// those of other keys and stay. A command on key 3 finds none: each of the two
// may be its old record, and both go. The same for the command itself and for
// its replay, in whatever order the reads end.
#[test]
fn damaged_candidates_stay_exactly_when_the_key_is_found() {
    const ORDERS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let keys = colliding(16, 4);
    for replay in [false, true] {
        for target in [1, 3] {
            for delete in [false, true] {
                for order in ORDERS {
                    let what = format!("{replay}, {target}, {delete}, {order:?}");
                    let op = if delete {
                        del(&keys[target])
                    } else {
                        put(&keys[target], b"new")
                    };
                    let mut d = Driver::open(new_disk(16));
                    for key in &keys[..3] {
                        assert_eq!(d.req(put(key, b"old")), Response::Ok);
                    }
                    d.next_segment();
                    let slots = d.shard.stats().index_used_slots;
                    if replay {
                        assert_eq!(d.req(op), Response::Ok);
                        d = Driver::start(d.stop(), WALL);
                    } else {
                        d = Driver::open(d.stop());
                        d.send(op);
                    }
                    d.hold_records();
                    let offsets = record_offsets(&d);
                    assert_eq!(offsets.len(), 3, "{what}");
                    let first = d.shard.stats().index_used_slots;
                    for (n, &which) in order.iter().enumerate() {
                        assert_eq!(d.shard.stats().index_used_slots, first, "{what}: {n} reads");
                        complete_record(&mut d, offsets[which], which != 1);
                    }
                    d.settle();
                    assert_eq!(d.shard.phase(), Phase::Ready, "{what}: {:?}", d.fatal);
                    d.check();
                    if !replay {
                        assert_eq!(std::mem::take(&mut d.replies).len(), 1, "{what}");
                    }
                    let s = d.shard.stats();
                    assert_eq!((s.read_retries, s.err_read), (2, 2), "{what}");

                    let found = target == 1;
                    let kept = || Some(b"old".to_vec());
                    let mut model = Model::from([
                        (keys[0].clone(), found.then(kept).flatten()),
                        (keys[1].clone(), kept()),
                        (keys[2].clone(), found.then(kept).flatten()),
                    ]);
                    model.insert(keys[target].clone(), (!delete).then(|| b"new".to_vec()));
                    let lost = 3 - model.values().flatten().count() as u64;
                    assert_eq!(s.index_used_slots, slots - lost, "{what}");
                    d.assert_model(&model);
                    if found {
                        let mut d = Driver::open(d.stop());
                        d.assert_model(&model);
                    }
                }
            }
        }
    }
}

// Records that have expired, or say that the key is gone, only take the cold
// record away.
#[test]
fn an_expired_record_takes_the_cold_one_with_it() {
    let then = || vec![put_ttl(b"k", b"short", 5)];
    for (wall, want) in [(WALL + 4, Some(b"short".to_vec())), (WALL + 5, None)] {
        let mut d = Driver::start(with_history(b"k", then()), wall);
        d.settle();
        assert_eq!(d.shard.phase(), Phase::Ready);
        d.check();
        let s = d.shard.stats();
        let live = u64::from(want.is_some());
        // Without `k` and its old record.
        assert_eq!(s.index_used_slots, s.recover_replayed - 2 + live);
        d.assert_model(&Model::from([(b"k".to_vec(), want)]));
    }
}

// Nothing is written while the replay waits, so a crash there changes nothing.
#[test]
fn a_crash_while_verification_reads_are_out_changes_nothing() {
    let (mut disk, model) = overwritten(300);
    let before = disk.read(0, SEG_BASE as u32 + SEG_SIZE);
    let mut rng = Rng::new(3);
    // More than 300 reads, so the replay is not over after any of these.
    for steps in [4, 40, 150, 290] {
        let mut d = Driver::start(disk, WALL);
        for _ in 0..steps {
            let at = rng.below(d.io.len() as u64) as usize;
            d.complete(at);
        }
        assert_eq!((d.shard.phase(), d.changes), (Phase::Booting, 0));
        assert!(d.reads() > 0);
        disk = d.disk;
        assert!(disk.read(0, SEG_BASE as u32 + SEG_SIZE) == before);
    }
    let mut d = Driver::open(disk);
    d.assert_model(&model);
}

// D-25 with cold images: damage in the middle of the log stops the open at once,
// whatever is in flight, and nothing is written. Without it the store opens.
#[test]
fn damage_in_the_middle_is_fatal_while_verification_reads_are_out() {
    let mut d = Driver::open(new_disk(16));
    assert_eq!(d.req(put(b"k", b"old")), Response::Ok);
    d.next_segment();
    assert_eq!(d.req(put(b"k", b"new")), Response::Ok);
    for i in 0..20u8 {
        assert_eq!(d.req(put(&[b'n', i], &[i; 100])), Response::Ok);
    }
    let mut disk = d.stop();
    // One block for each commit, after the record that began the segment.
    let at = ssd_offset(SegId(1), 12 * BLOCK) + 50;
    let byte = disk.read(at, 1)[0];
    disk.poke(at, &[byte ^ 1]);
    let mut d = Driver::start(disk, WALL);
    d.hold_records();
    assert_eq!(d.shard.phase(), Phase::Stopped);
    assert_eq!(d.fatal.len(), 1);
    assert!(d.fatal[0].contains("durable"), "{}", d.fatal[0]);
    assert_eq!((d.reads(), d.changes), (1, 0));
    // What comes back now is ignored.
    d.settle();
    assert_eq!((d.fatal.len(), d.changes), (1, 0));
    let mut disk = d.stop();
    disk.poke(at, &[byte]);
    let mut d = Driver::open(disk);
    d.assert_model(&Model::from([(b"k".to_vec(), Some(b"new".to_vec()))]));
}

// Acceptance 7: one bad first read of a segment in the middle of the chain,
// while the reads of the segment before are out.
#[test]
fn a_bad_first_read_of_a_middle_segment_loses_nothing() {
    let mut d = Driver::open(new_disk(16));
    let mut model = Model::new();
    for round in 0..3u8 {
        for i in 0..40u8 {
            assert_eq!(d.req(put(&[b'k', i], &[round; 300])), Response::Ok);
            model.insert(vec![b'k', i], Some(vec![round; 300]));
        }
        d.next_segment();
    }
    let mut disk = d.stop();
    for offset in [0, 100, 20 * BLOCK as usize + 60] {
        let mut d = Driver::start(disk, WALL);
        let mut hit = 0;
        while d.shard.phase() == Phase::Booting {
            let middle = ssd_offset(SegId(2), 0);
            let at = d.io.iter().position(|io| !io.is_record()).unwrap_or(0);
            let first = hit == 0 && matches!(d.io[at], Io::Boot { offset, .. } if offset == middle);
            hit += u32::from(first);
            d.complete_with(at, |mut buf| {
                if first {
                    buf.as_mut_slice()[offset] ^= 4;
                }
                Ok(buf)
            });
        }
        assert_eq!((d.shard.phase(), hit), (Phase::Ready, 1), "{:?}", d.fatal);
        d.settle();
        d.check();
        let s = d.shard.stats();
        assert_eq!((s.read_retries, s.err_corrupt, s.err_read), (1, 0, 0));
        assert_eq!(s.recover_verify_reads, d.record_reads);
        d.assert_model(&model);
        disk = d.stop();
    }
}

// Damage right behind the log looks like a torn batch, and one more read of the
// segment settles that. A segment that has had its second read gets no third
// one, also when the walk stopped for a verification read in between.
#[test]
fn a_pause_does_not_give_a_segment_a_third_read() {
    let mut disk = with_history(b"k", vec![put(b"k", b"1"), put(b"k", b"2")]);
    let seg = ssd_offset(SegId(1), 0);
    let used = disk.read(seg, SEG_SIZE);
    let used = 1 + used.iter().rposition(|&b| b != 0).expect("records");
    let fill = used.next_multiple_of(BLOCK as usize) as u64;
    disk.poke(seg + fill, &[0xA5; BLOCK as usize]);

    let mut d = Driver::start(disk, WALL);
    let mut hit = 0;
    while let Some(at) = d.io.iter().position(|io| !io.is_record()) {
        let first = hit == 0 && matches!(d.io[at], Io::Boot { offset, .. } if offset == seg);
        hit += u32::from(first);
        d.complete_with(at, if first { failed } else { Ok });
    }
    // The second record of `k` waits for the first one.
    assert_eq!((d.shard.phase(), hit), (Phase::Booting, 1));
    assert_eq!((d.reads(), d.io.len()), (1, 1));
    assert_eq!(d.shard.stats().read_retries, 1);
    d.settle();
    assert_eq!(d.shard.phase(), Phase::Ready, "{:?}", d.fatal);
    d.check();
    let s = d.shard.stats();
    assert_eq!((s.read_retries, s.err_read, s.err_corrupt), (1, 0, 0));
    d.assert_model(&Model::from([
        (b"k".to_vec(), Some(b"2".to_vec())),
        (b"last".to_vec(), Some(b"last".to_vec())),
    ]));
}

// A record that has to wait at the limit of the reads is looked at once more for
// every read that comes back, and counts in its segment only once.
#[test]
fn a_record_that_waits_at_the_limit_is_counted_once() {
    let (disk, model) = overwritten(700);
    let mut d = Driver::start(disk, WALL);
    d.hold_records();
    assert_eq!(d.shard.phase(), Phase::Booting);
    assert_eq!(
        (d.reads(), d.io.len()),
        (REPLAY_READS_MAX, REPLAY_READS_MAX)
    );
    d.settle();
    assert_eq!(d.shard.phase(), Phase::Ready, "{:?}", d.fatal);
    d.check();
    let segs = d.shard.segtab();
    let mut records = 0;
    for seg in segs.ssd_ids_in_use() {
        let meta = segs.meta(seg).expect("in use");
        if meta.rec_total > 0 {
            let lsns = meta.last_lsn - meta.first_lsn + 1;
            assert_eq!(u64::from(meta.rec_total), lsns, "{seg:?}");
        }
        records += u64::from(meta.rec_total);
    }
    assert_eq!(records, d.shard.stats().recover_replayed);
    d.assert_model(&model);
}

// The same log gives the same store in whatever order its reads come back, one
// of ten of them bad the first time.
#[test]
fn any_order_of_the_reads_gives_the_same_store() {
    for seed in 0..12 {
        let mut rng = Rng::new(seed);
        let mut keys = colliding(4, 5);
        keys.extend((0..20u8).map(|i| vec![b'x', i]));
        let mut model = Model::new();
        let mut d = Driver::open(new_disk(4));
        let mut unique = 0u32;
        while d.shard.stats().segs_opened < 4 {
            let mut ops = Vec::new();
            for _ in 0..=rng.below(12) {
                unique += 1;
                let key = keys[rng.below(keys.len() as u64) as usize].clone();
                if rng.chance(1, 5) {
                    ops.push(del(&key));
                    model.insert(key, None);
                } else {
                    let mut value = vec![unique as u8; 4 + rng.below(8000) as usize];
                    value[..4].copy_from_slice(&unique.to_le_bytes());
                    ops.push(put(&key, &value));
                    model.insert(key, Some(value));
                }
            }
            d.write_all(ops);
        }
        let live = model.values().flatten().count() as u64;
        let mut disk = d.stop();
        for _ in 0..4 {
            let mut d = Driver::start(disk, WALL);
            let mut read_once = std::collections::BTreeSet::new();
            while d.shard.phase() == Phase::Booting {
                let at = rng.below(d.io.len() as u64) as usize;
                let first = match d.io[at] {
                    Io::Boot { offset, .. } | Io::Record { offset, .. } => read_once.insert(offset),
                    _ => false,
                };
                if first && rng.chance(1, 10) {
                    d.complete_with(at, failed);
                } else {
                    d.complete(at);
                }
            }
            assert_eq!(d.shard.phase(), Phase::Ready, "seed {seed}: {:?}", d.fatal);
            d.settle();
            d.check();
            let s = d.shard.stats();
            assert_eq!(s.recover_replayed, u64::from(unique), "seed {seed}");
            assert_eq!(s.index_used_slots, live, "seed {seed}");
            assert_eq!((s.err_read, s.err_corrupt), (0, 0));
            d.assert_model(&model);
            disk = d.stop();
        }
    }
}
