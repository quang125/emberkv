//! Harness: runs one machine on a simulated disk, without workload. Used by
//! the tests under `crates/emberkv-sim/tests/`.
//!
//! Each `request` and each `step` is one round of `handle`, `tick` and
//! carrying out the emitted actions (steps 2 to 5 of `docs/sim.md` section 2).
//! I/O completes in submission order, with no random latency and no injected
//! fault. A refused I/O panics with the message of `SimDisk`; `Fatal` and
//! `Stopped` are only logged.

use std::collections::{BTreeSet, VecDeque};

use emberkv_core::api::{Action, Event, IoId, Machine, Op, Response};
use emberkv_core::types::Time;

use crate::clock::Clock;
use crate::disk::{CrashProfile, SimDisk, SyncToken, WriteToken};
use crate::rng::Rng;
use crate::runner::{io_bytes, read_buf};

/// An I/O submitted and not completed yet.
enum PendingIo {
    Read { io: IoId, offset: u64, len: u32 },
    Write { io: IoId, token: WriteToken },
    Sync { io: IoId, token: SyncToken },
}

/// Runs one machine with a simulated disk, without workload.
pub struct Harness<M: Machine> {
    pub machine: M,
    pub disk: SimDisk,
    pub clock: Clock,
    /// I/O in submission order.
    pending: VecDeque<PendingIo>,
    /// Pending `WakeAt` deadlines.
    wakes: BTreeSet<u64>,
    replies: Vec<(u64, u32, Response)>,
    log: Vec<String>,
}

impl<M: Machine> Harness<M> {
    /// Opens the machine with `open` at `clock` and carries out what it emits.
    pub fn new(
        disk: SimDisk,
        clock: Clock,
        open: impl FnOnce(Time, &mut Vec<Action>) -> M,
    ) -> Self {
        let mut out = Vec::new();
        let machine = open(time(clock), &mut out);
        let mut h = Harness {
            machine,
            disk,
            clock,
            pending: VecDeque::new(),
            wakes: BTreeSet::new(),
            replies: Vec::new(),
            log: Vec::new(),
        };
        h.execute(out);
        h
    }

    /// Feeds a request to the machine, calls `tick`, and carries out the actions.
    pub fn request(&mut self, conn: u64, req_id: u32, op: Op) {
        self.round(Some(Event::Request { conn, req_id, op }));
    }

    /// Completes the oldest pending I/O and calls `tick`; false if no I/O is pending.
    pub fn step(&mut self) -> bool {
        self.step_at(0)
    }

    /// Number of I/O submitted and not completed yet.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Completes the pending I/O number `i` (0 is the oldest), in any order, and calls
    /// `tick`; false if there is none.
    pub fn step_at(&mut self, i: usize) -> bool {
        let Some(io) = self.pending.remove(i) else {
            return false;
        };
        let ev = match io {
            PendingIo::Read { io, offset, len } => {
                // The range was checked at submission, so the buffer exists.
                let buf = read_buf(&self.disk, offset, len)
                    .unwrap_or_else(|| panic!("IO: no buffer of {len} bytes"));
                Event::ReadDone {
                    io,
                    result: Ok(buf),
                }
            }
            PendingIo::Write { io, token } => {
                self.disk.complete_write(token);
                Event::WriteDone { io, result: Ok(()) }
            }
            PendingIo::Sync { io, token } => {
                self.disk.complete_sync(token);
                Event::SyncDone { io, result: Ok(()) }
            }
        };
        self.round(Some(ev));
        true
    }

    /// Steps until no I/O is pending. Then, while a `WakeAt` is pending, moves
    /// the clock to the earliest one, calls `tick`, and starts over. Returns
    /// once neither I/O nor a `WakeAt` is pending; a machine that never goes
    /// idle keeps it running.
    pub fn run_until_idle(&mut self) {
        while self.work_once() {}
    }

    /// One round of `run_until_idle`: the oldest I/O, else the earliest
    /// `WakeAt`. False when neither is pending.
    pub fn work_once(&mut self) -> bool {
        if self.step() {
            return true;
        }
        let Some(at) = self.wakes.pop_first() else {
            return false;
        };
        self.clock.mono_ns = self.clock.mono_ns.max(at);
        self.round(None);
        true
    }

    /// The replies emitted since the last call, in order.
    pub fn take_replies(&mut self) -> Vec<(u64, u32, Response)> {
        std::mem::take(&mut self.replies)
    }

    /// `Debug` of every action, in emitted order. It shows only the length and
    /// first bytes of keys and values: compare contents with `take_replies` or
    /// `Action::digest`.
    pub fn action_log(&self) -> &[String] {
        &self.log
    }

    /// Drops the machine and returns the disk after a crash.
    pub fn crash(mut self, rng: &mut Rng, profile: &CrashProfile) -> SimDisk {
        self.disk.crash(rng, profile);
        self.disk
    }

    /// `handle` (when there is an event), then `tick`, then the actions.
    fn round(&mut self, ev: Option<Event>) {
        let now = time(self.clock);
        let mut out = Vec::new();
        if let Some(ev) = ev {
            self.machine.handle(now, ev, &mut out);
        }
        self.machine.tick(now, &mut out);
        self.execute(out);
    }

    fn execute(&mut self, out: Vec<Action>) {
        for a in out {
            self.log.push(format!("{a:?}"));
            match a {
                Action::Reply { conn, req_id, resp } => self.replies.push((conn, req_id, resp)),
                Action::Read { io, offset, len } => {
                    if let Err(e) = self.disk.check_range(offset, u64::from(len)) {
                        panic!("{e}");
                    }
                    self.pending.push_back(PendingIo::Read { io, offset, len });
                }
                Action::Write { io, offset, buf } => {
                    let bytes = io_bytes(&buf).unwrap_or_else(|| {
                        panic!("IO: write {io:?}: shared window outside its buffer")
                    });
                    let token = self
                        .disk
                        .submit_write(offset, bytes)
                        .unwrap_or_else(|e| panic!("{e}"));
                    self.pending.push_back(PendingIo::Write { io, token });
                }
                Action::Sync { io } => {
                    let token = self.disk.submit_sync();
                    self.pending.push_back(PendingIo::Sync { io, token });
                }
                Action::Trim { offset, len } => {
                    if let Err(e) = self.disk.check_range(offset, len) {
                        panic!("{e}");
                    }
                    self.disk.trim(offset, len);
                }
                Action::WakeAt { mono_ns } => {
                    self.wakes.insert(mono_ns);
                }
                Action::Stopped | Action::Fatal { .. } => {}
            }
        }
    }
}

fn time(clock: Clock) -> Time {
    Time {
        mono_ns: clock.mono_ns,
        wall_s: clock.wall_s,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use emberkv_buf::AlignedBuf;
    use emberkv_core::api::{DiskView, IoBuf, Phase};
    use emberkv_core::consts::{BLOCK, SEG_BASE};

    use super::*;

    const DISK: u64 = SEG_BASE + 16 * BLOCK as u64;

    /// Scripted machine: replays the actions queued for each round and logs
    /// every call with its time.
    struct Script {
        rounds: VecDeque<Vec<Action>>,
        calls: Rc<RefCell<Vec<String>>>,
    }

    impl Machine for Script {
        fn handle(&mut self, now: Time, ev: Event, _out: &mut Vec<Action>) {
            let what = match ev {
                Event::Request { req_id, .. } => format!("request {req_id}"),
                Event::ReadDone { io, result } => {
                    format!("read {} {:?}", io.0, result.map(|b| b.as_slice()[0]))
                }
                Event::WriteDone { io, .. } => format!("write {}", io.0),
                Event::SyncDone { io, .. } => format!("sync {}", io.0),
                _ => "other".to_string(),
            };
            self.calls
                .borrow_mut()
                .push(format!("{what} @{}", now.mono_ns));
        }
        fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
            self.calls
                .borrow_mut()
                .push(format!("tick @{}", now.mono_ns));
            out.extend(self.rounds.pop_front().unwrap_or_default());
        }
        fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
            Ok(())
        }
        fn phase(&self) -> Phase {
            Phase::Ready
        }
    }

    fn block(fill: u8) -> IoBuf {
        let mut b = AlignedBuf::zeroed(BLOCK as usize).expect("one block");
        b.as_mut_slice().fill(fill);
        IoBuf::Owned(b)
    }

    fn harness(rounds: Vec<Vec<Action>>) -> (Harness<Script>, Rc<RefCell<Vec<String>>>) {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let c = calls.clone();
        let h = Harness::new(SimDisk::new(DISK), Clock::default(), move |_, _| Script {
            rounds: rounds.into(),
            calls: c,
        });
        (h, calls)
    }

    fn get() -> Op {
        Op::Stats
    }

    // I/O completes in submission order; each step is handle then tick.
    #[test]
    fn io_completes_in_submission_order() {
        let (mut h, calls) = harness(vec![vec![
            Action::Write {
                io: IoId(1),
                offset: SEG_BASE,
                buf: block(7),
            },
            Action::Sync { io: IoId(2) },
            Action::Read {
                io: IoId(3),
                offset: SEG_BASE,
                len: BLOCK,
            },
        ]]);
        h.request(1, 1, get());
        assert!(h.step());
        assert!(h.step());
        assert!(h.step());
        assert!(!h.step());
        assert_eq!(
            *calls.borrow(),
            vec![
                "request 1 @0",
                "tick @0",
                "write 1 @0",
                "tick @0",
                "sync 2 @0",
                "tick @0",
                "read 3 Ok(7) @0",
                "tick @0"
            ]
        );
        // The sync was submitted before the write completed: it covers nothing.
        assert!(!h.disk.is_stable(SEG_BASE, BLOCK as usize));
        assert_eq!(h.action_log().len(), 3);
        assert!(h.action_log()[0].starts_with("Write"));
    }

    // run_until_idle moves the clock to the earliest WakeAt once no I/O is left.
    #[test]
    fn wake_at_moves_the_clock() {
        let (mut h, calls) = harness(vec![
            vec![
                Action::WakeAt { mono_ns: 500 },
                Action::WakeAt { mono_ns: 200 },
                Action::Reply {
                    conn: 1,
                    req_id: 1,
                    resp: Response::Ok,
                },
            ],
            vec![],
            vec![Action::Stopped],
        ]);
        h.request(1, 1, get());
        h.run_until_idle();
        assert_eq!(
            *calls.borrow(),
            vec!["request 1 @0", "tick @0", "tick @200", "tick @500"]
        );
        assert_eq!(h.clock.mono_ns, 500);
        assert_eq!(h.take_replies(), vec![(1, 1, Response::Ok)]);
        assert!(h.take_replies().is_empty());
        // Stopped is only logged.
        assert_eq!(h.action_log().last().map(String::as_str), Some("Stopped"));
    }

    /// Asks for a tick 1 ns later on every tick, until `until`.
    struct Waker {
        until: u64,
    }

    impl Machine for Waker {
        fn handle(&mut self, _now: Time, _ev: Event, _out: &mut Vec<Action>) {}
        fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
            if now.mono_ns < self.until {
                out.push(Action::WakeAt {
                    mono_ns: now.mono_ns + 1,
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

    fn waker(until: u64) -> Harness<Waker> {
        Harness::new(SimDisk::new(DISK), Clock::default(), move |_, out| {
            out.push(Action::WakeAt { mono_ns: 1 });
            Waker { until }
        })
    }

    // Review 1 and 2, finding 1: no round bound. A machine that goes idle
    // after 1 000 001 rounds of WakeAt is run to the end.
    #[test]
    fn run_until_idle_has_no_round_bound() {
        const ROUNDS: u64 = 1_000_001;
        let mut h = waker(ROUNDS);
        h.run_until_idle();
        assert_eq!(h.clock.mono_ns, ROUNDS);
        // One logged WakeAt per round: the opening's and one per tick but the last.
        assert_eq!(h.action_log().len() as u64, ROUNDS);
    }

    #[test]
    #[should_panic(expected = "INV-10:")]
    fn refused_write_panics_with_the_disk_message() {
        let w = |io| Action::Write {
            io: IoId(io),
            offset: SEG_BASE,
            buf: block(1),
        };
        let (mut h, _) = harness(vec![vec![w(1), w(2)]]);
        h.request(1, 1, get());
    }

    #[test]
    #[should_panic(expected = "IO:")]
    fn misaligned_read_panics() {
        let (mut h, _) = harness(vec![vec![Action::Read {
            io: IoId(1),
            offset: 1,
            len: BLOCK,
        }]]);
        h.request(1, 1, get());
    }

    #[test]
    fn crash_returns_the_disk() {
        let (mut h, _) = harness(vec![vec![Action::Write {
            io: IoId(1),
            offset: SEG_BASE,
            buf: block(9),
        }]]);
        h.request(1, 1, get());
        h.step();
        assert_eq!(h.disk.read(SEG_BASE, BLOCK)[0], 9);
        let lose = CrashProfile {
            lose_pct: 100,
            torn_pct: 0,
            holes_pct: 0,
        };
        let disk = h.crash(&mut Rng::new(0), &lose);
        assert_eq!(disk.read(SEG_BASE, BLOCK)[0], 0);
    }
}
