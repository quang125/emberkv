//! T-4.4: read faults in the simulator, and the `cold-read` scenario.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use emberkv_buf::AlignedBuf;
use emberkv_core::api::{
    Action, DiskView, Event, IoBuf, IoError, IoId, Machine, Op, Phase, Response, ShardConfig,
};
use emberkv_core::consts::{BLOCK, SEG_BASE, SEG_HDR, SEG_SIZE};
use emberkv_core::segtab::SegTab;
use emberkv_core::shard::Shard;
use emberkv_core::stats::Stats;
use emberkv_core::types::{Addr, Class, SegId, Stream, Time};
use emberkv_sim::runner::{run_seed, Failure, RunStats, Runner};
use emberkv_sim::scenario::{scenario, Chance, Scenario, DEFAULT_SCENARIO};

fn cold_read() -> Scenario {
    scenario("cold-read").expect("cold-read exists")
}

// ---------------------------------------------------------------------------
// The default scenario, and the scenarios of the older stages
// ---------------------------------------------------------------------------

// `cold-read` was the default scenario from T-4.4 to T-5.4; from T-5.5 it is `cache-ssd`
// (`stage5_runner.rs`), and this one stays a scenario of the full gate.
#[test]
fn cold_read_is_not_the_default_scenario_any_more() {
    assert_eq!(DEFAULT_SCENARIO, "all");
    assert_eq!(cold_read().name, "cold-read");
}

// Read faults do not change the seeds of the scenarios that existed before: the digests
// below were taken before this task, with the code of T-4.3. `read_rng` is split off
// after `fault_rng` and drawn only when the matching chance is not 0.
//
// Taken again with T-5.1, which adds three lines to STATS and admits cache records to
// the SSD: `durable-basic` seed 0 behaves differently, the others differ only in STATS.
//
// Taken again with T-5.2, which adds the STATS lines `hit_ssd_cache` and `ssd_bytes_c`.
// All six differ in nothing else: rendered without these two lines, STATS gives the
// digests of T-5.1. These seeds never fill a cache buffer.
//
// Taken again with T-5.3, which adds the STATS line `cseg_freed_expired`. Without that
// line STATS gives the digests of T-5.2 for all six: no cache segment expires in them.
//
// Taken again with T-5.4, which adds the STATS lines `cseg_freed_evicted` and
// `cseg_reinsert_bytes`. Without these two lines STATS gives the digests of T-5.3 for all
// six: the new level of the cache streams and eviction change nothing in them.
//
// Taken again with T-6.2, which adds the STATS lines `ckpt_count` and `ckpt_aborted` and
// raises every reserve by 4, because a checkpoint needs at least two segments. The code of
// T-6.2 part A with these two lines gives the same digests for four of the six. `durable-basic`
// 1 and 42 are stores of 24 segments, which refuse durable PUTs sooner; that code with the
// lines and with 2 for the segments of a checkpoint gives the digests below for all six.
// No checkpoint starts in them.
//
// Taken again with T-6.3, which adds the STATS lines `recover_ckpt_us`,
// `recover_replay_us` and `recover_total_us`. Without these three lines STATS gives the
// digests of T-6.2 for all six.
//
// Taken again with T-7.1, which adds the STATS lines `ssd_bytes_d1` and `ssd_bytes_d2`.
// Without these two lines STATS gives the digests of T-6.3: nothing else changes.
//
// Taken again with T-7.3, which adds the STATS lines `segs_pending`, `clean_segs`,
// `clean_read_bytes`, `clean_copy_bytes` and `clean_quarantined`. Without these five
// lines STATS gives the digests of T-7.1: nothing else changes.
// T-7.4 changes seeds 1 and 42 of `durable-basic`. Their 24-segment stores
// reclaim space through checkpoints and accept more durable PUTs.
//
// Taken again with T-7.7 (D-38): every superblock is written twice, so the I/O of a
// store with a file, and with it the whole run of a seed, is another one.
//
// Taken again with BUG-5, which changes seeds 1 and 42 of `durable-basic`, the
// stores that sweep: a sweep that waits only for locks asks for no `WakeAt`, so
// fewer of a run's steps are wakes and more are requests.
//
// Taken again with D-43, which changes seeds 0 and 42 of `cache-ram`: their live data
// fits in RAM for a part of the run, where eviction now drops no live record. The
// stores with a file keep their digests.
// Reclaiming the partial RAM_HOT destination under pressure changes the same
// two seeds when they grow past the fit limit.
//
// BUG-7 adds `space_waits` to STATS. Omitting that line restores the earlier
// digests except for the two 24-segment stores. D-42 triggers reclamation
// earlier and parks writes at their reserve, changing the actions and the
// number of PUTs that complete in the fixed step budget.
// D-44 changes the cache reclamation actions in durable-basic seed 0.
#[test]
fn the_older_scenarios_match_their_recorded_digests_and_put_counts() {
    let golden: [(&str, u64, u32, u64, u64); 6] = [
        ("durable-basic", 0, 0x457f_3231, 7404, 6868),
        ("durable-basic", 1, 0xa8ad_d01a, 7862, 7504),
        ("durable-basic", 42, 0xd7fc_059c, 2818, 2661),
        ("cache-ram", 0, 0xe509_c436, 0, 0),
        ("cache-ram", 1, 0xa060_cbc6, 0, 0),
        ("cache-ram", 42, 0x7a6e_6668, 0, 0),
    ];
    for (name, seed, digest, puts, after_reopen) in golden {
        let sc = scenario(name).expect("exists");
        let (d, counts) = run_seed(&sc, seed).unwrap_or_else(|f| panic!("{name} {seed}: {f:?}"));
        assert_eq!(
            (
                d,
                counts.durable_puts_ok,
                counts.durable_puts_ok_after_reopen
            ),
            (digest, puts, after_reopen),
            "{name} seed {seed}"
        );
    }
}

// Acceptance 2, a few seeds (the gate itself is `emberkv-sim --seeds 0..5000`): a seed
// of `cold-read` passes and runs twice with the same digest, faults included.
#[test]
fn a_seed_of_cold_read_runs_twice_with_the_same_digest() {
    let sc = cold_read();
    for seed in [0, 1, 2] {
        emberkv_sim::runner::check_seed(&sc, seed).unwrap_or_else(|f| panic!("{f:?}"));
    }
}

// Batched scenario `burst` passes and stays deterministic across reruns.
#[test]
fn a_seed_of_burst_runs_twice_with_the_same_digest() {
    let sc = scenario("burst").expect("burst exists");
    for seed in [0, 1, 2] {
        emberkv_sim::runner::check_seed(&sc, seed).unwrap_or_else(|f| panic!("{f:?}"));
    }
}

// Batched scenario `burst-fast` passes and stays deterministic across reruns.
#[test]
fn a_seed_of_burst_fast_runs_twice_with_the_same_digest() {
    let sc = scenario("burst-fast").expect("burst-fast exists");
    for seed in [0, 1, 2] {
        emberkv_sim::runner::check_seed(&sc, seed).unwrap_or_else(|f| panic!("{f:?}"));
    }
}

// Review of T-4.8, finding 1: `burst` must keep connections alive long enough
// that most durable PUTs are acknowledged (previously < 1% with 1/50 closes).
#[test]
fn burst_acknowledges_most_durable_puts() {
    let sc = scenario("burst").expect("burst exists");
    let results = measure_many(&sc, 12, 4);
    let sent: u64 = results.iter().map(|(_, t)| t.durable_puts_sent).sum();
    let ok: u64 = results.iter().map(|(_, t)| t.durable_puts_ok).sum();
    assert!(sent > 0);
    assert!(
        ok * 100 >= sent * 50,
        "burst acknowledged only {ok}/{sent} ({:.1}%) durable PUTs",
        ok as f64 * 100.0 / sent as f64
    );
}

// ---------------------------------------------------------------------------
// The fate of a Read, with a machine that does what a script says
// ---------------------------------------------------------------------------

/// Blocks the scripts read and write: past the superblocks and below `SEG_BASE`, where a
/// block may be written again without a `Trim` (INV-10).
const A: u64 = 2 * 4096;
const B: u64 = A + 4096;
const C: u64 = B + 4096;
/// A block from `SEG_BASE` on.
const D: u64 = SEG_BASE;

/// One thing a script does at a request.
#[derive(Debug, Clone)]
enum Step {
    Read { io: u64, offset: u64, blocks: u32 },
    Write { io: u64, offset: u64, fill: u8 },
    Trim { offset: u64 },
}

fn read(io: u64, offset: u64, blocks: u32) -> Step {
    Step::Read { io, offset, blocks }
}

fn write(io: u64, offset: u64, fill: u8) -> Step {
    Step::Write { io, offset, fill }
}

/// What a `ReadDone` brought back, with the instance of the machine that got it.
#[derive(Debug, Clone)]
struct Got {
    io: u64,
    instance: u32,
    bytes: Result<Vec<u8>, IoError>,
    /// Virtual time between the `Read` and its `ReadDone`.
    latency_ns: u64,
}

#[derive(Default)]
struct Journal {
    got: Vec<Got>,
    /// What `check_invariants` saw in block `A` through `DiskView`.
    views: Vec<Vec<u8>>,
    /// Next batch of the script.
    next: usize,
}

struct Scripted {
    instance: u32,
    script: Rc<Vec<Vec<Step>>>,
    journal: Rc<RefCell<Journal>>,
    sent_at: BTreeMap<u64, u64>,
    /// Reply `ERR_CORRUPT` to every GET.
    corrupt_replies: bool,
}

fn block_bytes(fill: u8) -> AlignedBuf {
    let mut buf = AlignedBuf::zeroed(BLOCK as usize).expect("one block");
    buf.as_mut_slice().fill(fill);
    buf
}

impl Machine for Scripted {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        match ev {
            Event::Request { conn, req_id, op } => {
                let batch = {
                    let mut j = self.journal.borrow_mut();
                    let at = j.next;
                    j.next += 1;
                    self.script.get(at).cloned().unwrap_or_default()
                };
                for step in batch {
                    match step {
                        Step::Read { io, offset, blocks } => {
                            self.sent_at.insert(io, now.mono_ns);
                            out.push(Action::Read {
                                io: IoId(io),
                                offset,
                                len: blocks * BLOCK,
                            });
                        }
                        Step::Write { io, offset, fill } => out.push(Action::Write {
                            io: IoId(io),
                            offset,
                            buf: IoBuf::Owned(block_bytes(fill)),
                        }),
                        Step::Trim { offset } => out.push(Action::Trim {
                            offset,
                            len: u64::from(BLOCK),
                        }),
                    }
                }
                let resp = match op {
                    Op::Get { .. } if self.corrupt_replies => Response::ErrCorrupt,
                    Op::Get { .. } => Response::NotFound,
                    Op::Stats => Response::Stats(String::new()),
                    Op::Put { .. } | Op::Delete { .. } => Response::Ok,
                };
                out.push(Action::Reply { conn, req_id, resp });
            }
            Event::ReadDone { io, result } => {
                let sent = self.sent_at.remove(&io.0).unwrap_or(0);
                self.journal.borrow_mut().got.push(Got {
                    io: io.0,
                    instance: self.instance,
                    bytes: result.map(|b| b.as_slice().to_vec()),
                    latency_ns: now.mono_ns.saturating_sub(sent),
                });
            }
            _ => {}
        }
    }

    fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}

    fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String> {
        self.journal
            .borrow_mut()
            .views
            .push(disk.read_at(A, BLOCK as usize));
        Ok(())
    }

    fn phase(&self) -> Phase {
        Phase::Ready
    }
}

/// A scenario with GETs only, a disk of a few blocks, fixed latencies, and a request
/// every millisecond, so that each batch of a script is over before the next one starts.
fn script_scenario(steps: u32) -> Scenario {
    let toy = scenario("toy").expect("toy exists");
    Scenario {
        name: "script",
        steps,
        check_every: 1,
        keys_min: 4,
        keys_per_class: 4,
        collide_tags: false,
        conns: 1,
        gap_min_ns: 1_000_000,
        gap_max_ns: 1_000_000,
        durable_pct: 50,
        get_pct: 100,
        put_pct: 0,
        delete_pct: 0,
        ttl_pct: 0,
        close_conn: Chance::NEVER,
        bad_cmd: Chance::NEVER,
        disk_bytes: SEG_BASE + 16 * u64::from(BLOCK),
        io_lat_min_ns: 10_000,
        io_lat_max_ns: 10_000,
        crash: Chance::NEVER,
        clock_jump: Chance::NEVER,
        read_flip: Chance::NEVER,
        read_err: Chance::NEVER,
        read_slow: Chance::NEVER,
        slow_lat_min_ns: 2_000_000,
        slow_lat_max_ns: 4_000_000,
        ..toy
    }
}

/// Runs `script` on `sc`; the journal, the run's stats and its outcome.
fn run_script(
    sc: &Scenario,
    seed: u64,
    script: Vec<Vec<Step>>,
    corrupt_replies: bool,
) -> (Journal, RunStats, Result<u32, Failure>) {
    let journal = Rc::new(RefCell::new(Journal::default()));
    let script = Rc::new(script);
    let opens = Rc::new(RefCell::new(0u32));
    let j = journal.clone();
    let mut runner = Runner::new(sc, seed, move |_now, _out| {
        let instance = *opens.borrow();
        *opens.borrow_mut() += 1;
        Scripted {
            instance,
            script: script.clone(),
            journal: j.clone(),
            sent_at: BTreeMap::new(),
            corrupt_replies,
        }
    });
    let result = runner.run();
    let stats = runner.stats();
    drop(runner);
    let journal = Rc::try_unwrap(journal)
        .unwrap_or_else(|_| panic!("the journal is still shared"))
        .into_inner();
    (journal, stats, result)
}

fn is_eio(r: &Result<Vec<u8>, IoError>) -> bool {
    matches!(r, Err(IoError::Os(5)))
}

fn results(j: &Journal) -> BTreeMap<u64, &Result<Vec<u8>, IoError>> {
    j.got.iter().map(|g| (g.io, &g.bytes)).collect()
}

// A `Read` that succeeds marks its unread block too, in either order of the blocks.
#[test]
fn a_read_without_a_fault_marks_every_block() {
    let sc = Scenario {
        read_err: Chance { num: 1, den: 2 },
        ..script_scenario(60)
    };
    let (mut clean, mut faulted) = (0, 0);
    for seed in 0..64 {
        for first in [A, B] {
            let script = vec![
                vec![read(1, first, 1)],
                vec![read(2, A, 2)], // one block read, the other fresh: may fail
                vec![read(3, A, 1)], // both were marked by it, whatever came of it
                vec![read(4, B, 1)],
                vec![read(5, A, 2)],
            ];
            let (j, _, result) = run_script(&sc, seed, script, false);
            result.expect("the run passes");
            let r = results(&j);
            if r[&2].is_ok() {
                clean += 1;
            } else {
                faulted += 1;
            }
            for io in 3..=5 {
                assert!(r[&io].is_ok(), "seed {seed}, read {io}");
            }
        }
    }
    assert!(
        clean > 20 && faulted > 20,
        "{clean} clean, {faulted} faulted"
    );
}

// Acceptance 1 and 4 (rule of D-30): a read fault is transient. A `Read` may fault only if
// at least one of its blocks has not been read; the same range read again never faults, and
// a faulted `Read` marks all its blocks.
#[test]
fn a_block_that_has_been_read_never_fails_again() {
    let sc = Scenario {
        read_err: Chance::ALWAYS,
        ..script_scenario(60)
    };
    let script = vec![
        vec![read(1, A, 1)],        // fresh: EIO
        vec![read(2, A, 1)],        // read before: fine
        vec![read(3, A, 2)],        // A and B, B was not read: EIO, and B is read now
        vec![read(4, A, 2)],        // the same range again: fine
        vec![read(7, B, 1)],        // B was marked by the faulted read: fine
        vec![read(5, C, 2)],        // fresh: EIO
        vec![read(8, C, 2)],        // the same range again: fine
        vec![read(6, C + 4096, 1)], // the second block of the faulted read: fine
    ];
    let (j, stats, result) = run_script(&sc, 1, script, false);
    result.expect("the run passes");
    let r = results(&j);
    assert!(is_eio(r[&1]), "{:?}", r[&1]);
    assert!(r[&2].is_ok());
    assert!(is_eio(r[&3]), "B was never read");
    assert!(r[&4].is_ok() && r[&7].is_ok());
    assert!(is_eio(r[&5]));
    assert!(r[&8].is_ok() && r[&6].is_ok());
    assert_eq!(stats.read_errs, 3);
}

// A `Write` that completes and a `Trim` (with an effect or without) make a block fresh
// again; a `Write` still in flight does not.
#[test]
fn write_and_trim_make_a_block_fresh_again() {
    for trim_noop in [Chance::NEVER, Chance::ALWAYS] {
        let sc = Scenario {
            read_err: Chance::ALWAYS,
            trim_noop,
            ..script_scenario(60)
        };
        let script = vec![
            vec![read(1, A, 1), read(10, D, 1)], // EIO, EIO
            vec![read(2, A, 1), read(11, D, 1)], // fine, fine
            // The write is submitted, not completed, when the read is submitted.
            vec![
                write(90, A, 7),
                read(3, A, 1),
                Step::Trim { offset: D },
                read(12, D, 1), // trimmed at submission: fresh, EIO
            ],
            // A was written (done): EIO. D was read in the batch above: fine.
            vec![read(4, A, 1), read(13, D, 1)],
            vec![read(5, A, 1)], // fine again
        ];
        let (j, _, result) = run_script(&sc, 1, script, false);
        result.expect("the run passes");
        let r = results(&j);
        assert!(is_eio(r[&1]) && is_eio(r[&10]));
        assert!(r[&2].is_ok() && r[&11].is_ok());
        assert!(r[&3].is_ok(), "the write is not complete yet");
        assert!(is_eio(r[&12]), "trim_noop {trim_noop:?}");
        assert!(is_eio(r[&4]), "a completed write makes the block fresh");
        assert!(r[&13].is_ok());
        assert!(r[&5].is_ok());
    }
}

// After a crash the set of blocks read is empty: the first read of every opening faults,
// the others do not.
#[test]
fn a_crash_clears_the_blocks_read() {
    let sc = Scenario {
        read_err: Chance::ALWAYS,
        crash: Chance { num: 1, den: 40 },
        ..script_scenario(600)
    };
    let script: Vec<Vec<Step>> = (0..5000u64).map(|i| vec![read(1000 + i, A, 1)]).collect();
    let (j, stats, result) = run_script(&sc, 5, script, false);
    result.expect("the run passes");
    assert!(stats.crashes >= 2, "{stats:?}");
    let mut seen = BTreeSet::new();
    for g in &j.got {
        let first_of_instance = seen.insert(g.instance);
        assert_eq!(is_eio(&g.bytes), first_of_instance, "{g:?}");
    }
    // A crash while reopening leaves an instance that never got a request.
    assert!(
        seen.len() >= 2 && seen.len() as u32 <= stats.crashes + 1,
        "{seen:?}"
    );
}

// `DiskView` reads (`check_invariants`) never fault and do not count as reads.
#[test]
fn reads_through_the_disk_view_do_not_count() {
    let sc = Scenario {
        read_err: Chance::ALWAYS,
        ..script_scenario(60)
    };
    let script = vec![
        vec![write(90, A, 0x5A)],
        vec![],
        vec![read(1, A, 1)],
        vec![read(2, A, 1)],
    ];
    let (j, _, result) = run_script(&sc, 1, script, false);
    result.expect("the run passes");
    // `check_every = 1`: the machine looked at the block after every step, the write
    // included, before the first `Read`.
    assert!(j.views.len() > 3);
    assert!(j.views.iter().any(|v| *v == vec![0x5A; 4096]));
    assert!(j
        .views
        .iter()
        .all(|v| v.iter().all(|b| *b == 0) || *v == vec![0x5A; 4096]));
    let r = results(&j);
    assert!(is_eio(r[&1]), "the first read still faults");
    assert_eq!(r[&2].as_ref().expect("ok"), &vec![0x5A; 4096]);
}

// A bit flip changes exactly one bit of what the disk holds; the next read is exact.
#[test]
fn a_flip_changes_one_bit_of_the_buffer() {
    let sc = Scenario {
        read_flip: Chance::ALWAYS,
        ..script_scenario(60)
    };
    let script = vec![
        vec![write(90, A, 0x5A)],
        vec![read(1, A, 1)],
        vec![read(2, A, 1)],
    ];
    let (j, stats, result) = run_script(&sc, 3, script, false);
    result.expect("the run passes");
    let r = results(&j);
    let flipped = r[&1].as_ref().expect("a flip is still an Ok buffer");
    let differing: u32 = flipped.iter().map(|b| (b ^ 0x5A).count_ones()).sum();
    assert_eq!(differing, 1);
    assert_eq!(r[&2].as_ref().expect("ok"), &vec![0x5A; 4096]);
    assert_eq!((stats.read_flips, stats.read_errs), (1, 0));
}

// `read_err` is tried first; the error is EIO.
#[test]
fn an_error_wins_over_a_flip_and_is_eio() {
    let sc = Scenario {
        read_flip: Chance::ALWAYS,
        read_err: Chance::ALWAYS,
        ..script_scenario(60)
    };
    let (j, stats, result) = run_script(&sc, 1, vec![vec![read(1, A, 1)]], false);
    result.expect("the run passes");
    assert!(is_eio(results(&j)[&1]));
    assert_eq!((stats.read_errs, stats.read_flips), (1, 0));
}

// A slow read takes its latency from the slow range; the others from the usual one.
#[test]
fn a_slow_read_takes_the_slow_range() {
    let script = vec![vec![read(1, A, 1)], vec![read(2, B, 1)]];
    let slow = Scenario {
        read_slow: Chance::ALWAYS,
        ..script_scenario(60)
    };
    let (j, stats, result) = run_script(&slow, 1, script.clone(), false);
    result.expect("the run passes");
    assert_eq!(stats.read_slows, 2);
    assert_eq!(j.got.len(), 2);
    for g in &j.got {
        assert!(
            (2_000_000..=4_000_000).contains(&g.latency_ns),
            "latency {}",
            g.latency_ns
        );
    }
    let (j, stats, result) = run_script(&script_scenario(60), 1, script, false);
    result.expect("the run passes");
    assert_eq!(stats.read_slows, 0);
    assert!(j.got.iter().all(|g| g.latency_ns == 10_000));
}

// With the chances at `NEVER` nothing is injected, and the fault counters stay at 0.
#[test]
fn without_chances_nothing_is_injected() {
    let script = vec![vec![read(1, A, 1)], vec![read(2, A, 2)]];
    let (j, stats, result) = run_script(&script_scenario(60), 1, script, false);
    result.expect("the run passes");
    assert!(j.got.iter().all(|g| g.bytes.is_ok()));
    assert_eq!(
        (stats.read_errs, stats.read_flips, stats.read_slows),
        (0, 0, 0)
    );
}

/// A machine that reads `len` bytes of block `B` at its first request, and stops the run
/// (`Fatal`) when the read is done, so that the failure carries the trace of the read.
struct Stopper {
    sent: bool,
    len: u32,
}

impl Machine for Stopper {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        match ev {
            Event::Request { conn, req_id, .. } => {
                if !self.sent {
                    self.sent = true;
                    out.push(Action::Read {
                        io: IoId(1),
                        offset: B,
                        len: self.len,
                    });
                }
                out.push(Action::Reply {
                    conn,
                    req_id,
                    resp: Response::NotFound,
                });
            }
            Event::ReadDone { .. } => out.push(Action::Fatal {
                reason: "fake: stop at the read".to_string(),
            }),
            _ => {}
        }
    }

    fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}

    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        Ok(())
    }

    fn phase(&self) -> Phase {
        Phase::Ready
    }
}

/// The `ReadDone` line of the trace of a run that stops at its first read.
fn read_done_line(sc: &Scenario, len: u32) -> String {
    let failure = Runner::new(sc, 1, move |_now, _out| Stopper { sent: false, len })
        .run()
        .expect_err("the fake stops at the read");
    failure
        .trace
        .iter()
        .find(|l| l.contains("ReadDone {"))
        .unwrap_or_else(|| panic!("{:?}", failure.trace))
        .clone()
}

// The trace of a failure names `offset`, `len` and the fault of the `ReadDone`.
#[test]
fn the_trace_names_the_fault() {
    let err = Scenario {
        read_err: Chance::ALWAYS,
        ..script_scenario(60)
    };
    let line = read_done_line(&err, 2 * BLOCK);
    assert!(line.contains(&format!("offset: {B}, len: 8192")), "{line}");
    assert!(line.contains("fault: Err(EIO)"), "{line}");

    let flip = Scenario {
        read_flip: Chance::ALWAYS,
        ..script_scenario(60)
    };
    let line = read_done_line(&flip, BLOCK);
    assert!(line.contains("fault: Flip { bit: "), "{line}");

    // No fault: the line is the one of the older stages.
    let line = read_done_line(&script_scenario(60), BLOCK);
    assert!(
        line.ends_with(&format!("offset: {B}, len: 4096 }}")),
        "{line}"
    );
}

// Acceptance 4: `ERR_CORRUPT` is never valid, also in a scenario with read faults
// (INV-23, `docs/sim.md` section 6.7).
#[test]
fn err_corrupt_is_inv_23_under_read_faults() {
    let sc = Scenario {
        read_err: Chance::ALWAYS,
        read_flip: Chance::ALWAYS,
        ..script_scenario(60)
    };
    let (_, _, result) = run_script(&sc, 1, vec![], true);
    let failure = result.expect_err("ERR_CORRUPT is a violation");
    assert_eq!(failure.violation.inv, "INV-23", "{failure:?}");
}

// ---------------------------------------------------------------------------
// Measuring what a seed of `cold-read` really does (acceptance 1)
// ---------------------------------------------------------------------------

/// What a run saw, summed over every machine of the seed (a crash starts a new `Shard`
/// with new counters).
#[derive(Debug, Default, Clone)]
struct Tally {
    /// Bytes appended to RAM images: the D0 records and the cache records.
    ram_written: u64,
    ssd_reads_get: u64,
    ssd_reads_verify: u64,
    recover_verify_reads: u64,
    read_retries: u64,
    hit_ssd_durable: u64,
    ram_to_hot: u64,
    full_ssd: u64,
    err_corrupt: u64,
    err_read: u64,
    /// Replies `ERR_CORRUPT` (the model must refuse them: none may be seen).
    corrupt_replies: u64,
    /// Records appended to a `RAM_HOT` segment that carry a `home` (a copy of a record
    /// of the SSD), and the ones that do not.
    hot_with_home: u64,
    hot_without_home: u64,
    /// Hot copies of durable records (no TTL) that left their `RAM_HOT` segment without a
    /// new copy and without a write to their key since: they went back home.
    sent_home: u64,
    /// Of the hot copies in segments that were released: how many, how many were copied
    /// again, how many had their key written since.
    released: u64,
    released_again: u64,
    released_written: u64,
    /// Most `RAM_HOT` segments at once, and `RAM_HOT` segments released.
    hot_segs_max: u64,
    hot_segs_released: u64,
    /// Durable PUT requests sent and answered `OK`.
    durable_puts_sent: u64,
    durable_puts_ok: u64,
}

/// A hot copy seen at its creation.
struct HotRec {
    key: Vec<u8>,
    home: Addr,
    /// Writes to its key seen when it was created.
    writes_seen: u64,
}

/// One `RAM_HOT` segment as the probe saw it.
struct HotSeg {
    seg_seq: u64,
    walked_to: u32,
    recs: Vec<HotRec>,
}

/// The real shard, with a look at its counters and at the hot area after every call.
struct Probe {
    shard: Shard,
    tally: Rc<RefCell<Tally>>,
    prev: Stats,
    hot: BTreeMap<SegId, HotSeg>,
    /// Writes (PUT or DELETE) of each durable key seen so far.
    writes: BTreeMap<Vec<u8>, u64>,
    /// For each hot copy (key, home), the segment that holds the newest one.
    newest: BTreeMap<(Vec<u8>, Addr), SegId>,
    /// In-flight durable PUTs by `(conn, req_id)`.
    pending_puts: BTreeSet<(u64, u32)>,
}

impl Probe {
    fn new(shard: Shard, tally: Rc<RefCell<Tally>>) -> Probe {
        Probe {
            shard,
            tally,
            prev: Stats::default(),
            hot: BTreeMap::new(),
            writes: BTreeMap::new(),
            newest: BTreeMap::new(),
            pending_puts: BTreeSet::new(),
        }
    }

    fn observe(&mut self) {
        let tally = self.tally.clone();
        let mut t = tally.borrow_mut();
        let s = self.shard.stats();
        let d = |now: u64, before: u64| now.saturating_sub(before);
        let p = &self.prev;
        t.ram_written +=
            d(s.client_bytes_cache, p.client_bytes_cache) + d(s.ssd_bytes_d0, p.ssd_bytes_d0);
        t.ssd_reads_get += d(s.ssd_reads_get, p.ssd_reads_get);
        t.ssd_reads_verify += d(s.ssd_reads_verify, p.ssd_reads_verify);
        t.recover_verify_reads += d(s.recover_verify_reads, p.recover_verify_reads);
        t.read_retries += d(s.read_retries, p.read_retries);
        t.hit_ssd_durable += d(s.hit_ssd_durable, p.hit_ssd_durable);
        t.ram_to_hot += d(s.ram_to_hot, p.ram_to_hot);
        t.full_ssd += d(s.full_ssd, p.full_ssd);
        t.err_corrupt += d(s.err_corrupt, p.err_corrupt);
        t.err_read += d(s.err_read, p.err_read);
        self.prev = s.clone();

        // The hot area: walk what was appended to each `RAM_HOT` segment since the last look.
        let segs: &SegTab = self.shard.segtab();
        let mut live = BTreeSet::new();
        for id in segs.ram_ids_in_use() {
            let Some(meta) = segs.meta(id) else { continue };
            if meta.stream != Stream::RamHot {
                continue;
            }
            live.insert(id);
            let known = self
                .hot
                .get(&id)
                .is_some_and(|h| h.seg_seq == meta.seg_seq && h.walked_to <= meta.fill);
            if !known {
                finish(&mut self.hot, &mut self.newest, &self.writes, id, &mut t);
                self.hot.insert(
                    id,
                    HotSeg {
                        seg_seq: meta.seg_seq,
                        walked_to: SEG_HDR,
                        recs: Vec::new(),
                    },
                );
            }
            let Some(seg) = self.hot.get_mut(&id) else {
                continue;
            };
            let mut at = seg.walked_to;
            while at < meta.fill {
                let Some(addr) = Addr::new(id, at) else { break };
                let Some(Ok(rec)) = segs.read(addr) else {
                    break;
                };
                match rec.home {
                    Some(home) => {
                        t.hot_with_home += 1;
                        if rec.class == Class::Durable && rec.expire_at == 0 {
                            seg.recs.push(HotRec {
                                key: rec.key.to_vec(),
                                home,
                                writes_seen: self.writes.get(rec.key).copied().unwrap_or(0),
                            });
                            self.newest.insert((rec.key.to_vec(), home), id);
                        }
                    }
                    None => t.hot_without_home += 1,
                }
                at += rec.total_len;
            }
            seg.walked_to = at.max(seg.walked_to);
        }
        t.hot_segs_max = t.hot_segs_max.max(live.len() as u64);
        // Segments that left the hot area.
        let gone: Vec<SegId> = self
            .hot
            .keys()
            .copied()
            .filter(|id| !live.contains(id))
            .collect();
        for id in gone {
            finish(&mut self.hot, &mut self.newest, &self.writes, id, &mut t);
        }
    }
}

/// The hot segment `id` was released or replaced: each hot copy in it that was not copied
/// again, and whose key has not been written since, went back home.
fn finish(
    hot: &mut BTreeMap<SegId, HotSeg>,
    newest: &mut BTreeMap<(Vec<u8>, Addr), SegId>,
    writes: &BTreeMap<Vec<u8>, u64>,
    id: SegId,
    t: &mut Tally,
) {
    let Some(seg) = hot.remove(&id) else {
        return;
    };
    t.hot_segs_released += 1;
    for rec in seg.recs {
        t.released += 1;
        let again = newest.get(&(rec.key.clone(), rec.home)) != Some(&id);
        let written = writes.get(&rec.key).copied().unwrap_or(0) != rec.writes_seen;
        t.released_again += u64::from(again);
        t.released_written += u64::from(written);
        if !again && !written {
            t.sent_home += 1;
        }
        if !again {
            newest.remove(&(rec.key, rec.home));
        }
    }
}

impl Machine for Probe {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
        match &ev {
            Event::Request {
                conn,
                req_id,
                op:
                    Op::Put {
                        class: Class::Durable,
                        key,
                        ..
                    },
            } => {
                *self.writes.entry(key.clone()).or_insert(0) += 1;
                self.tally.borrow_mut().durable_puts_sent += 1;
                self.pending_puts.insert((*conn, *req_id));
            }
            Event::Request {
                op:
                    Op::Delete {
                        class: Class::Durable,
                        key,
                    },
                ..
            } => {
                *self.writes.entry(key.clone()).or_insert(0) += 1;
            }
            Event::ConnClosed { conn } => {
                self.pending_puts.retain(|&(c, _)| c != *conn);
            }
            _ => {}
        }
        let first = out.len();
        self.shard.handle(now, ev, out);
        self.note(&out[first..]);
        self.observe();
    }

    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        let first = out.len();
        self.shard.tick(now, out);
        self.note(&out[first..]);
        self.observe();
    }

    fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String> {
        self.shard.check_invariants(disk)
    }

    fn check_quick(&self, disk: &dyn DiskView) -> Result<(), String> {
        self.shard.check_quick(disk)
    }

    fn phase(&self) -> Phase {
        self.shard.phase()
    }
}

impl Probe {
    fn note(&mut self, actions: &[Action]) {
        for a in actions {
            if let Action::Reply { conn, req_id, resp } = a {
                if matches!(resp, Response::ErrCorrupt) {
                    self.tally.borrow_mut().corrupt_replies += 1;
                }
                if self.pending_puts.remove(&(*conn, *req_id)) && matches!(resp, Response::Ok) {
                    self.tally.borrow_mut().durable_puts_ok += 1;
                }
            }
        }
    }
}

/// Runs one seed of `sc` with the probe; the run's stats and tally.
fn measure_seed(sc: &Scenario, seed: u64) -> (RunStats, Tally) {
    let cfg: ShardConfig = sc.shard_config().expect("a shard scenario");
    let tally = Rc::new(RefCell::new(Tally::default()));
    let t = tally.clone();
    let mut runner = Runner::new(sc, seed, move |now, out| {
        Probe::new(Shard::open(cfg.clone(), now, out), t.clone())
    });
    if let Err(f) = runner.run() {
        panic!("seed {seed}: {f:?}");
    }
    let done = tally.borrow().clone();
    (runner.stats(), done)
}

fn measure_many(sc: &Scenario, seeds: u64, threads: u64) -> Vec<(RunStats, Tally)> {
    let mut all: Vec<(u64, (RunStats, Tally))> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|k| {
                s.spawn(move || {
                    (0..seeds)
                        .filter(|seed| seed % threads == k)
                        .map(|seed| (seed, measure_seed(sc, seed)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("no panic"))
            .collect()
    });
    all.sort_by_key(|(seed, _)| *seed);
    all.into_iter().map(|(_, r)| r).collect()
}

type Seed = (RunStats, Tally);

/// The scenario with the parameters named by environment variables, for tuning: `STEPS`,
/// `GET`, `PUT`, `DEL` (percent), `KEYS` (keys of a class, collision table included),
/// `DURABLE` (percent), `VAL_MAX`, `HOT_KEYS`, `RECENT`, `RECENT_PCT`, `HOT_SEEDS`.
fn tuned(mut sc: Scenario) -> Scenario {
    fn var<T: std::str::FromStr>(name: &str) -> Option<T> {
        std::env::var(name).ok().and_then(|v| v.parse().ok())
    }
    let table = 24u32;
    if let Some(v) = var("CHECK") {
        sc.check_every = v;
    }
    if let Some(v) = var("STEPS") {
        sc.steps = v;
    }
    if let Some(v) = var("GET") {
        sc.get_pct = v;
    }
    if let Some(v) = var("PUT") {
        sc.put_pct = v;
    }
    if let Some(v) = var("DEL") {
        sc.delete_pct = v;
    }
    if let Some(v) = var::<u32>("KEYS") {
        sc.keys_per_class = v.saturating_sub(table);
    }
    if let Some(v) = var("DURABLE") {
        sc.durable_pct = v;
    }
    if let Some(v) = var("VAL_MAX") {
        sc.value_max = v;
    }
    if let Some(h) = sc.hot.as_mut() {
        if let Some(v) = var("HOT_KEYS") {
            h.keys_min = v;
        }
        if let Some(v) = var("RECENT") {
            h.recent = v;
        }
        if let Some(v) = var("RECENT_PCT") {
            h.recent_pct = v;
        }
        if let Some(v) = var("HEAD_PCT") {
            h.head_pct = v;
        }
        if let Some(v) = var("HEAD_KEYS") {
            h.head_keys = v;
        }
        if let Some(v) = var("HOT_SEEDS") {
            h.seed_pct = v;
        }
    }
    sc
}

/// Rates of each element of `cold-read`, per 100 seeds, and the sums:
/// `cargo test --release -p emberkv-sim --test stage4_runner -- --ignored --nocapture measure`.
/// `MEASURE_SEEDS` (default 100) sets the seeds, run on 6 threads.
#[test]
#[ignore = "measurement, not a gate"]
fn measure_cold_read_rates() {
    let n: u64 = std::env::var("MEASURE_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let sc = tuned(cold_read());
    let ram = u64::from(sc.shard_config().expect("shard").ram_segs) * u64::from(SEG_SIZE);
    let started = std::time::Instant::now();
    let r = measure_many(&sc, n, 6);
    let secs = started.elapsed().as_secs_f64();
    let rate =
        |f: &dyn Fn(&Seed) -> bool| -> u64 { r.iter().filter(|x| f(x)).count() as u64 * 100 / n };
    let sum = |f: &dyn Fn(&Seed) -> u64| -> u64 { r.iter().map(f).sum::<u64>() };
    println!("seeds measured: {n} in {secs:.1} s on 6 threads; RAM = {ram} bytes");
    println!("(rates: seeds out of 100 with the element; totals: over all seeds)");
    let turns: Vec<u64> = r.iter().map(|x| x.1.ram_written / ram).collect();
    println!(
        "RAM turned over: min {} max {} mean {:.1} times",
        turns.iter().min().unwrap_or(&0),
        turns.iter().max().unwrap_or(&0),
        sum(&|x| x.1.ram_written) as f64 / (n * ram) as f64
    );
    let rows: Vec<(&str, u64, u64)> = vec![
        (
            "cold GET reads (ssd_reads_get)",
            rate(&|x| x.1.ssd_reads_get > 0),
            sum(&|x| x.1.ssd_reads_get),
        ),
        (
            "durable GETs answered after a read",
            rate(&|x| x.1.hit_ssd_durable > 0),
            sum(&|x| x.1.hit_ssd_durable),
        ),
        (
            "verification reads",
            rate(&|x| x.1.ssd_reads_verify > 0),
            sum(&|x| x.1.ssd_reads_verify),
        ),
        (
            "recovery verification reads",
            rate(&|x| x.1.recover_verify_reads > 0),
            sum(&|x| x.1.recover_verify_reads),
        ),
        (
            "retries",
            rate(&|x| x.1.read_retries > 0),
            sum(&|x| x.1.read_retries),
        ),
        (
            "hot copies, from the new area (ram_to_hot)",
            rate(&|x| x.1.ram_to_hot > 0),
            sum(&|x| x.1.ram_to_hot),
        ),
        (
            "hot copies with a home (appended)",
            rate(&|x| x.1.hot_with_home > 0),
            sum(&|x| x.1.hot_with_home),
        ),
        (
            "hot copies without a home (appended)",
            rate(&|x| x.1.hot_without_home > 0),
            sum(&|x| x.1.hot_without_home),
        ),
        (
            "hot copies sent home",
            rate(&|x| x.1.sent_home > 0),
            sum(&|x| x.1.sent_home),
        ),
        (
            "  RAM_HOT segments at once (max)",
            rate(&|x| x.1.hot_segs_max > 0),
            r.iter().map(|x| x.1.hot_segs_max).max().unwrap_or(0),
        ),
        (
            "  RAM_HOT segments released",
            rate(&|x| x.1.hot_segs_released > 0),
            sum(&|x| x.1.hot_segs_released),
        ),
        (
            "  of the released hot copies: all",
            rate(&|x| x.1.released > 0),
            sum(&|x| x.1.released),
        ),
        (
            "  of the released: copied again",
            rate(&|x| x.1.released_again > 0),
            sum(&|x| x.1.released_again),
        ),
        (
            "  of the released: key written since",
            rate(&|x| x.1.released_written > 0),
            sum(&|x| x.1.released_written),
        ),
        (
            "reads while Booting",
            rate(&|x| x.0.reads_booting > 0),
            sum(&|x| u64::from(x.0.reads_booting)),
        ),
        (
            "reads while Ready",
            rate(&|x| x.0.reads_ready > 0),
            sum(&|x| u64::from(x.0.reads_ready)),
        ),
        (
            "read faults while Booting",
            rate(&|x| x.0.read_faults_booting > 0),
            sum(&|x| u64::from(x.0.read_faults_booting)),
        ),
        (
            "read faults while Ready",
            rate(&|x| x.0.read_faults_ready > 0),
            sum(&|x| u64::from(x.0.read_faults_ready)),
        ),
        (
            "bit flips",
            rate(&|x| x.0.read_flips > 0),
            sum(&|x| u64::from(x.0.read_flips)),
        ),
        (
            "EIO",
            rate(&|x| x.0.read_errs > 0),
            sum(&|x| u64::from(x.0.read_errs)),
        ),
        (
            "slow reads",
            rate(&|x| x.0.read_slows > 0),
            sum(&|x| u64::from(x.0.read_slows)),
        ),
        (
            "crashes",
            rate(&|x| x.0.crashes > 0),
            sum(&|x| u64::from(x.0.crashes)),
        ),
        (
            "full_ssd (must be 0)",
            rate(&|x| x.1.full_ssd > 0),
            sum(&|x| x.1.full_ssd),
        ),
        (
            "err_corrupt + err_read (must be 0)",
            rate(&|x| x.1.err_corrupt + x.1.err_read > 0),
            sum(&|x| x.1.err_corrupt + x.1.err_read),
        ),
    ];
    for (name, per100, total) in rows {
        println!("{name:<46} {per100:>4} / 100   (total {total})");
    }
}

/// Seeds of the gate test below, as the contract says, run on `THREADS` threads.
const SEEDS: u64 = 48;
const THREADS: u64 = 6;

// Acceptance 1 (the shape of a run) and 4: every element the scenario promises happens in
// most seeds, so that changing a probability, a mode or the number of steps to nothing
// fails here. The RAM turns over at least three times in every seed; no seed has
// `ERR_CORRUPT`, a read error that survived the retry, or a touch of `RESERVE_PUT`.
#[test]
fn every_element_of_cold_read_happens() {
    let sc = cold_read();
    let ram = u64::from(sc.shard_config().expect("shard").ram_segs) * u64::from(SEG_SIZE);
    let results = measure_many(&sc, SEEDS, THREADS);
    assert_eq!(results.len() as u64, SEEDS);
    for (seed, (stats, t)) in results.iter().enumerate() {
        assert!(
            t.ram_written >= 3 * ram,
            "seed {seed}: {} bytes written to RAM images, three turns are {}",
            t.ram_written,
            3 * ram
        );
        assert_eq!(t.full_ssd, 0, "seed {seed}: touched RESERVE_PUT");
        assert_eq!(t.corrupt_replies, 0, "seed {seed}");
        assert_eq!(t.err_corrupt + t.err_read, 0, "seed {seed}: a retry failed");
        assert!((1..=3).contains(&stats.crashes), "seed {seed}: {stats:?}");
    }
    let most = results.len() * 3 / 4;
    let any = |f: &dyn Fn(&Seed) -> bool| results.iter().filter(|r| f(r)).count();
    assert!(any(&|r| r.1.ssd_reads_get > 0) > most, "cold GET reads");
    assert!(
        any(&|r| r.1.ssd_reads_verify > 0) > most,
        "verification reads"
    );
    assert!(
        any(&|r| r.1.recover_verify_reads > 0) > most,
        "recovery verification reads"
    );
    assert!(any(&|r| r.1.read_retries > 0) > most, "retries");
    assert!(
        any(&|r| r.1.ram_to_hot > 0 || r.1.hot_with_home > 0) > most,
        "hot copies created"
    );
    assert!(any(&|r| r.1.sent_home > 0) > most, "hot copies sent home");
    assert!(
        any(&|r| r.0.read_faults_booting > 0) > results.len() / 2,
        "faults while Booting"
    );
    assert!(
        any(&|r| r.0.read_faults_ready > 0) > most,
        "faults while Ready"
    );
    assert!(any(&|r| r.0.read_flips > 0) > most, "bit flips");
    assert!(any(&|r| r.0.read_errs > 0) > most, "EIO");
    assert!(any(&|r| r.0.read_slows > 0) > most, "slow reads");
}
