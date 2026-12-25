//! Integration tests of the driver's file I/O (T-4.5), on real files.
//!
//! Each test runs a `Driver` on its own thread's ring with a machine scripted
//! by a closure. The machine turns into `Fatal` when the script takes too long,
//! so a lost completion fails the test instead of hanging it.
//!
//! Files live in `CARGO_TARGET_TMPDIR`, in a directory of the test that is
//! removed at the end.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use emberkv_buf::AlignedBuf;
use emberkv_core::api::{
    Action, DiskView, Event, IoBuf, IoError, IoId, Machine, Op, Phase, Response,
};
use emberkv_core::consts::{BLOCK, KEY_MAX, VAL_MAX};
use emberkv_core::types::{Class, Time};
use emberkv_proto::{
    encode_request, parse_response, Hello, Opcode, Parsed, RequestFrame, ResponseFrame, Status,
    PROTO_VER,
};
use emberkv_uring::sys::{allocate, open_shard_file};
use emberkv_uring::Driver;

const B: u64 = BLOCK as u64;
const BLOCK_LEN: usize = BLOCK as usize;
const MIB: u64 = 1 << 20;
/// Longest a script may take.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(60);
/// `O_DIRECT` as `/proc/self/fdinfo` shows it on x86-64.
const O_DIRECT: u32 = 0o40000;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// A directory of one test, removed when dropped.
struct TestDir(PathBuf);

impl TestDir {
    fn new() -> TestDir {
        TestDir::under(Path::new(env!("CARGO_TARGET_TMPDIR"))).expect("test directory")
    }

    fn under(base: &Path) -> io::Result<TestDir> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("emberkv-file-{}-{n}", std::process::id()));
        fs::create_dir(&dir)?;
        Ok(TestDir(dir))
    }

    /// Creates a file holding `bytes` and returns its path.
    fn file(&self, bytes: &[u8]) -> PathBuf {
        let path = self.0.join("shard.dat");
        let mut file = File::create(&path).expect("create");
        file.write_all(bytes).expect("fill");
        file.sync_all().expect("sync");
        path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn hello() -> Hello {
    Hello {
        proto_ver: PROTO_VER,
        shard_id: 0,
        nshards: 1,
        hash_seed: 0,
        key_max: KEY_MAX as u16,
        val_max: VAL_MAX as u32,
    }
}

/// Hands every event to `on_event`; `Fatal` once the deadline has passed.
struct Script<F> {
    on_event: F,
    deadline: Instant,
}

impl<F: FnMut(Event, &mut Vec<Action>)> Machine for Script<F> {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        (self.on_event)(ev, out);
    }
    fn tick(&mut self, _now: Time, out: &mut Vec<Action>) {
        if Instant::now() > self.deadline {
            out.push(Action::Fatal {
                reason: "the script timed out".to_string(),
            });
        }
    }
    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        Ok(())
    }
    fn phase(&self) -> Phase {
        Phase::Ready
    }
}

fn listener() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").expect("bind")
}

/// Runs a driver on `file` whose machine emits `first` when it opens and then
/// answers events with `on_event`, until it emits `Stopped` or fails.
fn drive(
    file: File,
    first: Vec<Action>,
    on_event: impl FnMut(Event, &mut Vec<Action>),
) -> io::Result<()> {
    let mut driver = Driver::with_file(listener(), hello(), file, |_, out| {
        out.extend(first);
        Script {
            on_event,
            deadline: Instant::now() + SCRIPT_TIMEOUT,
        }
    })?;
    driver.run(&AtomicBool::new(false))
}

/// Runs `actions` and returns the events that answer them, in arrival order: one
/// for each action but the `Trim`s.
fn answers(file: File, actions: Vec<Action>) -> Vec<Event> {
    let expected = actions
        .iter()
        .filter(|a| !matches!(a, Action::Trim { .. }))
        .count();
    let mut events = Vec::new();
    drive(file, actions, |ev, out| {
        events.push(ev);
        if events.len() == expected {
            out.push(Action::Stopped);
        }
    })
    .expect("run");
    assert_eq!(events.len(), expected);
    events
}

/// Bytes that differ from block to block and from seed to seed; never 0.
fn pattern(seed: u64, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| {
            let block = (i / BLOCK_LEN) as u64;
            let mix = (block + 1).wrapping_mul(seed.wrapping_mul(0x9E37_79B9) | 1);
            (mix.wrapping_add(i as u64) % 255) as u8 + 1
        })
        .collect()
}

fn aligned(bytes: &[u8]) -> AlignedBuf {
    let mut buf = AlignedBuf::zeroed(bytes.len()).expect("buffer");
    buf.as_mut_slice().copy_from_slice(bytes);
    buf
}

fn write(io: u64, offset: u64, bytes: &[u8]) -> Action {
    Action::Write {
        io: IoId(io),
        offset,
        buf: IoBuf::Owned(aligned(bytes)),
    }
}

fn read(io: u64, offset: u64, len: u32) -> Action {
    Action::Read {
        io: IoId(io),
        offset,
        len,
    }
}

fn sync(io: u64) -> Action {
    Action::Sync { io: IoId(io) }
}

fn assert_write_ok(ev: &Event, io: u64) {
    match ev {
        Event::WriteDone {
            io: got,
            result: Ok(()),
        } if got.0 == io => {}
        other => panic!("expected WriteDone {io}, got {other:?}"),
    }
}

fn assert_sync_ok(ev: &Event, io: u64) {
    match ev {
        Event::SyncDone {
            io: got,
            result: Ok(()),
        } if got.0 == io => {}
        other => panic!("expected SyncDone {io}, got {other:?}"),
    }
}

/// Whether the kernel has `O_DIRECT` set on this open file.
fn is_direct(file: &File) -> bool {
    let info =
        fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd())).expect("read fdinfo");
    let flags = info
        .lines()
        .find_map(|l| l.strip_prefix("flags:"))
        .expect("flags line");
    u32::from_str_radix(flags.trim(), 8).expect("octal flags") & O_DIRECT != 0
}

fn open_buffered(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("open")
}

/// The file with `O_DIRECT` (said when the file system has none) and without.
fn both_ways(path: &Path) -> [File; 2] {
    let direct = open_shard_file(path, true).expect("open_shard_file");
    if !is_direct(&direct) {
        eprintln!("note: {} has no O_DIRECT here", path.display());
    }
    let buffered = open_buffered(path);
    assert!(!is_direct(&buffered));
    [direct, buffered]
}

// ---------------------------------------------------------------------------
// Criteria 1 to 5
// ---------------------------------------------------------------------------

// Criteria 1 and 4: 1 MiB written is read back the same, with O_DIRECT and
// without; so is a window of a shared buffer. Nothing else in the file changes.
#[test]
fn c1_write_then_read_back_1_mib() {
    let dir = TestDir::new();
    let old = pattern(1, 3 * MIB as usize);
    let path = dir.file(&old);
    for (round, file) in both_ways(&path).into_iter().enumerate() {
        let new = pattern(10 + round as u64, MIB as usize);
        let source = pattern(20 + round as u64, 5 * BLOCK_LEN);
        let shared = Rc::new(aligned(&source));
        let first = vec![
            write(1, MIB, &new),
            Action::Write {
                io: IoId(2),
                offset: 3 * B,
                buf: IoBuf::Shared {
                    buf: shared.clone(),
                    start: BLOCK,
                    len: 2 * BLOCK,
                },
            },
        ];
        let mut written = 0;
        let mut reads = BTreeMap::new();
        drive(file, first, |ev, out| match ev {
            Event::WriteDone { result, .. } => {
                assert_eq!(result, Ok(()));
                written += 1;
                if written == 2 {
                    out.push(read(3, MIB, MIB as u32));
                    out.push(read(4, 3 * B, 2 * BLOCK));
                }
            }
            Event::ReadDone { io, result } => {
                reads.insert(io.0, result.expect("read"));
                if reads.len() == 2 {
                    out.push(Action::Stopped);
                }
            }
            other => panic!("unexpected {other:?}"),
        })
        .expect("run");
        let window = &source[BLOCK_LEN..3 * BLOCK_LEN];
        assert!(reads[&3].as_slice() == new, "round {round}");
        assert!(reads[&4].as_slice() == window, "round {round}");
        assert_eq!(Rc::strong_count(&shared), 1, "the driver kept a buffer");

        let mut want = old.clone();
        want[MIB as usize..2 * MIB as usize].copy_from_slice(&new);
        want[3 * BLOCK_LEN..5 * BLOCK_LEN].copy_from_slice(window);
        assert!(fs::read(&path).expect("read file") == want, "round {round}");
        fs::write(&path, &old).expect("reset");
    }
}

// Criterion 2: the machine emits three writes, waits for the three WriteDones,
// then syncs; at SyncDone the file holds all three.
#[test]
fn c2_sync_after_three_writes_covers_them() {
    let dir = TestDir::new();
    let path = dir.file(&[]);
    let file = open_shard_file(&path, true).expect("open");
    let parts: Vec<Vec<u8>> = (0..3).map(|i| pattern(i, 64 * BLOCK_LEN)).collect();
    let part_len = parts[0].len() as u64;
    let first = (0..3)
        .map(|i| write(i, i * part_len, &parts[i as usize]))
        .collect();
    let mut done = Vec::new();
    let mut at_sync = None;
    drive(file, first, |ev, out| match ev {
        Event::WriteDone { io, result } => {
            assert_eq!(result, Ok(()));
            done.push(io.0);
            if done.len() == 3 {
                out.push(sync(99));
            }
        }
        ev => {
            assert_sync_ok(&ev, 99);
            at_sync = Some(fs::read(&path).expect("read file"));
            out.push(Action::Stopped);
        }
    })
    .expect("run");
    done.sort_unstable();
    assert_eq!(done, [0, 1, 2]);
    assert!(at_sync.expect("synced") == parts.concat());
}

// Criterion 3: a read that ends early is ShortRead, an error of the system is
// Os with its number, and the loop runs on after each.
#[test]
fn c3_short_reads_and_errors_reach_the_machine() {
    let dir = TestDir::new();
    let path = dir.file(&pattern(1, BLOCK_LEN + 100));
    for file in both_ways(&path) {
        let events = answers(
            file,
            vec![
                read(1, 0, 2 * BLOCK),
                read(2, B, BLOCK),
                read(3, 16 * B, BLOCK),
                read(4, 0, BLOCK),
            ],
        );
        for ev in &events {
            let Event::ReadDone { io, result } = ev else {
                panic!("unexpected {ev:?}");
            };
            match io.0 {
                4 => assert!(result.is_ok(), "{ev:?}"),
                _ => assert_eq!(result.as_ref().err(), Some(&IoError::ShortRead), "{ev:?}"),
            }
        }
    }

    const EBADF: i32 = 9;
    const EINVAL: i32 = 22;
    const ENOSPC: i32 = 28;
    let error_of = |file: File, action: Action| -> IoError {
        let mut events = answers(file, vec![action]);
        match events.pop().expect("event") {
            Event::ReadDone { result, .. } => result.map(|_| ()),
            Event::WriteDone { result, .. } | Event::SyncDone { result, .. } => result,
            other => panic!("unexpected {other:?}"),
        }
        .expect_err("must fail")
    };
    let block = pattern(2, BLOCK_LEN);
    let write_only = OpenOptions::new().write(true).open(&path).expect("open");
    assert_eq!(error_of(write_only, read(1, 0, BLOCK)), IoError::Os(EBADF));
    let read_only = File::open(&path).expect("open");
    let err = error_of(read_only, write(1, 0, &block));
    assert_eq!(err, IoError::Os(EBADF));
    let full = open_buffered(Path::new("/dev/full"));
    assert_eq!(error_of(full, write(1, 0, &block)), IoError::Os(ENOSPC));
    let null = open_buffered(Path::new("/dev/null"));
    assert_eq!(error_of(null, sync(1)), IoError::Os(EINVAL));
}

// Criterion 4, on the real file system: O_DIRECT is on where it is supported
// (ext4 here), and other errors come through unchanged.
#[test]
fn c4_open_shard_file_uses_o_direct() {
    let dir = TestDir::new();
    let path = dir.file(&pattern(1, BLOCK_LEN));
    match open_shard_file(&path, false) {
        Ok(file) => {
            assert!(is_direct(&file));
            // Readable and writable.
            let events = answers(file, vec![read(1, 0, BLOCK), write(2, B, &[7; BLOCK_LEN])]);
            assert_eq!(events.len(), 2);
            assert_eq!(fs::metadata(&path).expect("metadata").len(), 2 * B);
        }
        Err(err) => {
            eprintln!("note: no O_DIRECT here: {err}");
            assert!(err.to_string().contains("O_DIRECT"), "{err}");
        }
    }
    for allow in [false, true] {
        let err = open_shard_file(&dir.0.join("missing"), allow).expect_err("missing");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}

// Criterion 5: 10 000 reads emitted at once all complete, each with the bytes
// of its own offset.
#[test]
fn c5_ten_thousand_reads_complete_with_their_own_ids() {
    const READS: u64 = 10_000;
    const BLOCKS: u64 = 1_000;
    let dir = TestDir::new();
    let bytes: Vec<u8> = (0..BLOCKS)
        .flat_map(|b| (b * 1_000_003).to_le_bytes().repeat(BLOCK_LEN / 8))
        .collect();
    let path = dir.file(&bytes);
    let file = open_shard_file(&path, true).expect("open");
    // Ids unlike the driver's own numbers, using all 64 bits.
    let id = |i: u64| u64::MAX - i * 3;
    let offset = |i: u64| (i * 7 % BLOCKS) * B;
    let actions = (0..READS).map(|i| read(id(i), offset(i), BLOCK)).collect();
    let mut seen = vec![false; READS as usize];
    for ev in answers(file, actions) {
        let Event::ReadDone { io, result } = ev else {
            panic!("unexpected {ev:?}");
        };
        let i = (u64::MAX - io.0) / 3;
        assert!(!std::mem::replace(&mut seen[i as usize], true), "{io:?}");
        let at = offset(i) as usize;
        let buf = result.expect("read");
        assert!(buf.as_slice() == &bytes[at..at + BLOCK_LEN], "{io:?}");
    }
    assert!(seen.iter().all(|&s| s));
}

// An operation goes to the kernel in the turn that emitted it, not after the
// next idle wait (100 ms): a chain of 30 reads, each emitted when the one
// before is done, does not take 30 of them.
#[test]
fn operations_are_submitted_in_the_turn_that_emits_them() {
    const CHAIN: u64 = 30;
    let dir = TestDir::new();
    let path = dir.file(&pattern(1, BLOCK_LEN));
    let started = Instant::now();
    let mut done = 0;
    let first = vec![read(0, 0, BLOCK)];
    drive(open_buffered(&path), first, |_, out| {
        done += 1;
        out.push(if done < CHAIN {
            read(done, 0, BLOCK)
        } else {
            Action::Stopped
        });
    })
    .expect("run");
    let took = started.elapsed();
    assert!(took < Duration::from_millis(1500), "{took:?}");
}

// ---------------------------------------------------------------------------
// Criterion 6: Trim
// ---------------------------------------------------------------------------

// A trimmed range reads as 0, the bytes around it stay, the file keeps its
// length and its space, and the machine hears nothing of the Trim.
#[test]
fn c6_trim_zeroes_the_range_and_keeps_the_space() {
    let dir = TestDir::new();
    let old = pattern(1, 8 * MIB as usize);
    let path = dir.file(&old);
    let blocks = fs::metadata(&path).expect("metadata").blocks();
    let new = pattern(2, BLOCK_LEN);
    let events = answers(
        open_shard_file(&path, true).expect("open"),
        vec![
            Action::Trim {
                offset: 2 * MIB,
                len: 4 * MIB,
            },
            // Past the end: must not make the file longer.
            Action::Trim {
                offset: 8 * MIB,
                len: MIB,
            },
            // These wait for the two Trims, so both are over at the end.
            write(1, 2 * MIB, &new),
            write(2, 8 * MIB, &new),
        ],
    );
    assert_eq!(events.len(), 2);
    let after = fs::metadata(&path).expect("metadata");
    assert_eq!(after.len(), 8 * MIB + B);
    assert!(after.blocks() >= blocks, "{} < {blocks}", after.blocks());
    let mut want = old;
    want[2 * MIB as usize..6 * MIB as usize].fill(0);
    want[2 * MIB as usize..2 * MIB as usize + BLOCK_LEN].copy_from_slice(&new);
    want.extend_from_slice(&new);
    assert!(fs::read(&path).expect("read file") == want);
}

// A Trim the file system refuses (tmpfs has no ZERO_RANGE) is ignored: no
// event, the loop runs on, and a write to the same range goes through.
#[test]
fn c6_failed_trim_is_ignored() {
    let dir = match TestDir::under(Path::new("/dev/shm")) {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("skipped: /dev/shm is not writable: {err}");
            return;
        }
    };
    let old = pattern(1, 16 * BLOCK_LEN);
    let path = dir.file(&old);
    let new = pattern(2, 2 * BLOCK_LEN);
    let events = answers(
        open_shard_file(&path, true).expect("open"),
        vec![
            Action::Trim {
                offset: 0,
                len: 16 * B,
            },
            write(1, 4 * B, &new),
        ],
    );
    assert_write_ok(&events[0], 1);
    let got = fs::read(&path).expect("read file");
    assert!(got[4 * BLOCK_LEN..6 * BLOCK_LEN] == new);
    let refused = got[..4 * BLOCK_LEN] == old[..4 * BLOCK_LEN];
    eprintln!("tmpfs refused ZERO_RANGE: {refused}");
    if !refused {
        assert!(got[..4 * BLOCK_LEN].iter().all(|&b| b == 0));
    }
}

/// `rounds` times: trims a whole 64 MiB region and at once writes somewhere
/// inside it; after each `WriteDone` the bytes written are there.
fn trim_then_write(rounds: u64) {
    const REGION: u64 = 64 * MIB;
    const LEN: usize = 4 * BLOCK_LEN;
    let dir = TestDir::new();
    let path = dir.file(&[]);
    allocate(&open_buffered(&path), REGION + 2 * MIB).expect("allocate");
    let check = open_buffered(&path);
    let offset = |i: u64| MIB + (i * 7919 % (REGION / B - 4)) * B;
    let round = move |i: u64| {
        [
            Action::Trim {
                offset: MIB,
                len: REGION,
            },
            write(i, offset(i), &pattern(i, LEN)),
        ]
    };
    let mut i = 0;
    drive(
        open_shard_file(&path, true).expect("open"),
        round(0).into(),
        |ev, out| {
            assert_write_ok(&ev, i);
            let mut got = vec![0; LEN];
            check.read_exact_at(&mut got, offset(i)).expect("read back");
            assert!(got == pattern(i, LEN), "round {i} lost its write");
            i += 1;
            if i == rounds {
                out.push(Action::Stopped);
            } else {
                out.extend(round(i));
            }
        },
    )
    .expect("run");
    assert_eq!(i, rounds);
    println!("trim_then_write: {i} rounds, no write lost");
}

#[test]
fn c6_write_into_a_region_being_trimmed_survives() {
    trim_then_write(5);
}

#[test]
#[ignore = "1000 rounds; run with --release -- --ignored"]
fn c6_write_into_a_region_being_trimmed_survives_1000_rounds() {
    trim_then_write(1000);
}

// ---------------------------------------------------------------------------
// Criterion 7: allocation
// ---------------------------------------------------------------------------

#[test]
fn c7_allocate_makes_a_file_of_that_size() {
    const LEN: u64 = 8 * MIB;
    let dir = TestDir::new();
    let path = dir.file(&[]);
    let file = open_buffered(&path);
    allocate(&file, LEN).expect("allocate");
    let meta = fs::metadata(&path).expect("metadata");
    assert_eq!(meta.len(), LEN);
    // The space is there, not just the length (st_blocks counts 512 bytes).
    assert!(meta.blocks() * 512 >= LEN, "{} blocks", meta.blocks());
    assert!(fs::read(&path).expect("read").iter().all(|&b| b == 0));
}

// ---------------------------------------------------------------------------
// Opening, and errors that end the driver
// ---------------------------------------------------------------------------

// `open` runs once; a client that connected before is served afterwards: HELLO
// by the driver, a request by the booting machine.
#[test]
fn client_connected_before_open_is_answered() {
    let dir = TestDir::new();
    let file = open_buffered(&dir.file(&[0; BLOCK_LEN]));
    let listener = listener();
    let mut client = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
    client
        .set_read_timeout(Some(SCRIPT_TIMEOUT))
        .expect("timeout");
    let frame = |opcode, req_id, key: &[u8]| RequestFrame {
        opcode,
        class: Class::Durable,
        req_id,
        ttl_s: 0,
        key: key.to_vec(),
        value: Vec::new(),
    };
    let mut bytes = Vec::new();
    encode_request(&frame(Opcode::Hello, 1, b""), &mut bytes);
    encode_request(&frame(Opcode::Get, 2, b"k"), &mut bytes);
    client.write_all(&bytes).expect("send");

    let opened = Cell::new(0);
    let mut driver = Driver::with_file(listener, hello(), file, |now, _| {
        opened.set(opened.get() + 1);
        assert!(now.mono_ns > 0 && now.wall_s > 0);
        Script {
            on_event: |ev, out: &mut Vec<Action>| {
                if let Event::Request {
                    conn,
                    req_id,
                    op: Op::Get { .. },
                } = ev
                {
                    out.push(Action::Reply {
                        conn,
                        req_id,
                        resp: Response::ErrNotReady,
                    });
                    out.push(Action::Stopped);
                }
            },
            deadline: Instant::now() + SCRIPT_TIMEOUT,
        }
    })
    .expect("with_file");
    assert_eq!(opened.get(), 1);
    driver.run(&AtomicBool::new(false)).expect("run");
    drop(driver);

    let mut got = Vec::new();
    client.read_to_end(&mut got).expect("read");
    let mut frames: Vec<ResponseFrame> = Vec::new();
    while let Parsed::Frame { frame, consumed } = parse_response(&got) {
        got.drain(..consumed);
        frames.push(frame);
    }
    let statuses: Vec<(u32, Status)> = frames.iter().map(|f| (f.req_id, f.status)).collect();
    assert_eq!(statuses, [(1, Status::Ok), (2, Status::ErrNotReady)]);
}

const FATAL_REASON: &str = "INV-9: bad superblock (test)";

// Fatal while opening is the error of `with_file`, and so is a file action the
// machine may not emit; in a running machine it is the error of `run`.
#[test]
fn fatal_and_bad_actions_are_errors() {
    let dir = TestDir::new();
    let path = dir.file(&pattern(1, 4 * BLOCK_LEN));
    let fatal = || Action::Fatal {
        reason: FATAL_REASON.to_string(),
    };
    type MakeAction = fn() -> Action;
    let cases: [(MakeAction, &str); 5] = [
        (fatal, FATAL_REASON),
        (|| read(1, 512, BLOCK), "Read"),
        (|| read(1, 0, 100), "Read"),
        (|| write(1, 1, &[1; BLOCK_LEN]), "Write"),
        (|| Action::Trim { offset: 0, len: 0 }, "Trim"),
    ];
    for (action, text) in cases {
        let err = drive(open_buffered(&path), vec![action()], |_, _| {}).expect_err("open");
        assert!(err.to_string().contains(text), "{err}");
        let err = drive(open_buffered(&path), vec![read(1, 0, BLOCK)], |_, out| {
            out.push(action());
        })
        .expect_err("run");
        assert!(err.to_string().contains(text), "{err}");
    }
    let untouched = fs::read(&path).expect("read") == pattern(1, 4 * BLOCK_LEN);
    assert!(untouched);
}
