//! Runner: the simulator loop of `docs/sim.md` section 2, with crashes and
//! reopening (sections 4 and 6.2).
//!
//! The runner owns a `SimDisk` sized by the scenario, a `Checker` with
//! its `check_every`, and a `Workload`. From `Rng::new(seed)` it forks, in this
//! order, the child streams of the workload, of the disk latencies and of the
//! injected faults. Each step takes the earliest event, feeds it to the
//! machine, calls `tick`, digests and carries out the emitted actions, then
//! calls `Checker::after_step` and, with the scenario's chances, crashes the
//! machine or moves `wall_s` forward.
//!
//! A crash (while the workload runs): `Checker::check_now`, `SimDisk::crash`
//! with the scenario's `CrashProfile`, the machine and every queued event are
//! dropped, `Checker::on_crash` and `Workload::reset_conns`. A new machine is
//! opened with the opening function; only its I/O and `WakeAt` events are
//! processed until it is `Ready` (a `Fatal` meanwhile, or nothing left to
//! process, is INV-19). Then `Checker::check_now`, and a GET of every key of
//! both classes on the runner's own connection `OBSERVER_CONN`; each reply
//! goes to `Checker::observe_after_restart`, and the workload goes on once
//! every GET is answered (nothing left to process before that is INV-22).
//! A crash may also come during the reopening or the GETs: it starts over.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use emberkv_buf::AlignedBuf;
use emberkv_core::api::{Action, Event, IoBuf, IoId, Machine, Op, Phase};
use emberkv_core::types::{Class, Time};
use emberkv_hash::Crc32c;

use crate::checker::Checker;
use crate::disk::{SimDisk, SyncToken, WriteToken};
use crate::model::{Model, ModelConfig, Violation, INV_22, INV_IDS};
use crate::queue::EventQueue;
use crate::rng::Rng;
use crate::scenario::Scenario;
use crate::toy::{ToyConfig, ToyStore};
use crate::workload::{WorkItem, Workload};

/// Label of a run that failed because the machine emitted `Fatal` outside a reopen.
pub const FATAL: &str = "FATAL";
/// Label of a run that failed on a misaligned or out-of-file I/O.
pub const IO: &str = "IO";
/// Label of a run in which the machine panicked (caught by the command line, T-1.10).
pub const PANIC: &str = "PANIC";
/// Events kept in the trace of a failure.
pub const TRACE_LEN: usize = 50;
/// `wall_s` at `mono_ns == 0`, before any jump.
pub const WALL_BASE_S: u32 = 1_700_000_000;
/// Connection of the runner's own GETs after a reopen. The workload never
/// uses it: its connections start at 1.
pub const OBSERVER_CONN: u64 = 0;

const NS_PER_S: u64 = 1_000_000_000;
const INV_10: &str = INV_IDS[9];
const INV_13: &str = INV_IDS[12];
const INV_19: &str = INV_IDS[18];
/// Unanswered requests listed in an INV-22 detail.
const UNANSWERED_SHOWN: usize = 8;

/// A failed run.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub seed: u64,
    pub scenario: String,
    /// Step being processed when the failure was found; 0 while opening.
    pub step: u64,
    /// Invariant id, or one of the labels `FATAL`, `IO`, `PANIC`.
    pub violation: Violation,
    /// The last `TRACE_LEN` events as text, oldest first; each under 300 characters.
    pub trace: Vec<String>,
}

/// An event in the runner's queue.
enum Ev {
    Work(WorkItem),
    ReadDone {
        io: IoId,
        offset: u64,
        len: u32,
    },
    WriteDone {
        io: IoId,
        token: WriteToken,
    },
    SyncDone {
        io: IoId,
        token: SyncToken,
    },
    /// A `WakeAt` deadline: only `tick` is called.
    Wake {
        at: u64,
    },
}

/// Leading bytes of a key or value kept in the trace.
const HEAD_LEN: usize = 16;

/// What the trace keeps of a key or value: its length and first bytes.
#[derive(Clone, Copy)]
struct Head {
    len: usize,
    bytes: [u8; HEAD_LEN],
}

impl Head {
    fn of(data: &[u8]) -> Head {
        let mut bytes = [0; HEAD_LEN];
        for (to, from) in bytes.iter_mut().zip(data) {
            *to = *from;
        }
        Head {
            len: data.len(),
            bytes,
        }
    }
}

impl fmt::Display for Head {
    /// The form `Op` uses in its `Debug`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{{ len: {}, head: ", self.len)?;
        for b in self.bytes.iter().take(self.len) {
            write!(f, "{b:02x}")?;
        }
        write!(f, " }}")
    }
}

/// What the trace keeps of an operation.
#[derive(Clone, Copy)]
enum SeenOp {
    Get(Class, Head),
    Put(Class, Head, Head, u32),
    Delete(Class, Head),
    Stats,
}

impl SeenOp {
    fn of(op: &Op) -> SeenOp {
        match op {
            Op::Get { class, key } => SeenOp::Get(*class, Head::of(key)),
            Op::Put {
                class,
                key,
                value,
                ttl_s,
            } => SeenOp::Put(*class, Head::of(key), Head::of(value), *ttl_s),
            Op::Delete { class, key } => SeenOp::Delete(*class, Head::of(key)),
            Op::Stats => SeenOp::Stats,
        }
    }
}

impl fmt::Display for SeenOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SeenOp::Get(class, key) => write!(f, "Get {{ class: {class:?}, key: {key} }}"),
            SeenOp::Put(class, key, value, ttl_s) => write!(
                f,
                "Put {{ class: {class:?}, key: {key}, value: {value}, ttl_s: {ttl_s} }}"
            ),
            SeenOp::Delete(class, key) => write!(f, "Delete {{ class: {class:?}, key: {key} }}"),
            SeenOp::Stats => f.write_str("Stats"),
        }
    }
}

/// What the trace keeps of an event; turned into text only when the run fails.
#[derive(Clone)]
enum Seen {
    Request {
        conn: u64,
        req_id: u32,
        op: SeenOp,
        bad: bool,
    },
    CloseConn {
        conn: u64,
    },
    ReadDone {
        io: IoId,
        offset: u64,
        len: u32,
    },
    WriteDone {
        io: IoId,
    },
    SyncDone {
        io: IoId,
    },
    Wake {
        at: u64,
    },
    /// The machine crashed after this step.
    Crash,
    /// The GETs of every key after a reopen were sent.
    Observe {
        gets: usize,
    },
}

impl fmt::Display for Seen {
    /// The `Debug` form of the event.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Seen::Request {
                conn,
                req_id,
                op,
                bad,
            } => write!(
                f,
                "Request {{ conn: {conn}, req_id: {req_id}, op: {op}, bad: {bad} }}"
            ),
            Seen::CloseConn { conn } => write!(f, "CloseConn {{ conn: {conn} }}"),
            Seen::ReadDone { io, offset, len } => {
                write!(f, "ReadDone {{ io: {io:?}, offset: {offset}, len: {len} }}")
            }
            Seen::WriteDone { io } => write!(f, "WriteDone {{ io: {io:?} }}"),
            Seen::SyncDone { io } => write!(f, "SyncDone {{ io: {io:?} }}"),
            Seen::Wake { at } => write!(f, "Wake {{ at: {at} }}"),
            Seen::Crash => write!(f, "Crash"),
            Seen::Observe { gets } => write!(f, "Observe {{ gets: {gets} }}"),
        }
    }
}

impl Ev {
    fn seen(&self) -> Seen {
        match self {
            Ev::Work(WorkItem::Request {
                conn,
                req_id,
                op,
                bad,
            }) => Seen::Request {
                conn: *conn,
                req_id: *req_id,
                op: SeenOp::of(op),
                bad: *bad,
            },
            Ev::Work(WorkItem::CloseConn { conn }) => Seen::CloseConn { conn: *conn },
            Ev::ReadDone { io, offset, len } => Seen::ReadDone {
                io: *io,
                offset: *offset,
                len: *len,
            },
            Ev::WriteDone { io, .. } => Seen::WriteDone { io: *io },
            Ev::SyncDone { io, .. } => Seen::SyncDone { io: *io },
            Ev::Wake { at } => Seen::Wake { at: *at },
        }
    }
}

/// Where the runner is with the current machine.
enum Mode {
    /// Waiting for the machine to be `Ready`; `reopen` after a crash.
    Opening { reopen: bool },
    /// Reopened and `Ready`: waiting for the replies to the GETs of every
    /// key on `OBSERVER_CONN`, by `req_id`.
    Observing {
        waiting: BTreeMap<u32, (Class, Vec<u8>)>,
    },
    /// Serving the workload.
    Running,
}

/// The bytes a write action writes; `None` when a shared window does not fit its buffer.
pub(crate) fn io_bytes(buf: &IoBuf) -> Option<&[u8]> {
    match buf {
        IoBuf::Owned(b) => Some(b.as_slice()),
        IoBuf::Shared { buf, start, len } => {
            let first = usize::try_from(*start).ok()?;
            let end = first.checked_add(usize::try_from(*len).ok()?)?;
            buf.as_slice().get(first..end)
        }
    }
}

/// The disk content of a checked read range, in an aligned buffer.
pub(crate) fn read_buf(disk: &SimDisk, offset: u64, len: u32) -> Option<AlignedBuf> {
    let data = disk.read(offset, len);
    let mut buf = AlignedBuf::zeroed(data.len())?;
    buf.as_mut_slice().copy_from_slice(&data);
    Some(buf)
}

/// Uniform draw from `lo..=hi`; `lo` when `hi <= lo`.
fn uniform(rng: &mut Rng, lo: u64, hi: u64) -> u64 {
    match hi.saturating_sub(lo).checked_add(1) {
        Some(span) if hi > lo => lo + rng.below(span),
        None => rng.next_u64(),
        Some(_) => lo,
    }
}

#[cfg(test)]
thread_local! {
    /// Calls of `Runner::run` on this thread, so tests can count runs.
    static RUNS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Calls of `check_pair` (the digest comparison) on this thread.
    static PAIRS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Opening function of a machine, called at the start of a run and after
/// every crash.
type OpenFn<M> = Box<dyn FnMut(Time, &mut Vec<Action>) -> M>;

/// One run of one seed of one scenario.
pub struct Runner<M: Machine> {
    sc: Scenario,
    seed: u64,
    open: OpenFn<M>,
    machine: Option<M>,
    mode: Mode,
    disk: SimDisk,
    checker: Checker,
    workload: Workload,
    lat_rng: Rng,
    fault_rng: Rng,
    queue: EventQueue<Ev>,
    /// Deadlines of the `Wake` events in the queue.
    wakes: BTreeSet<u64>,
    now_ns: u64,
    /// Sum of the `wall_s` jumps so far.
    jump_s: u32,
    /// Steps processed so far.
    step: u64,
    digest: Crc32c,
    /// The last `TRACE_LEN` events: (step, time, event).
    trace: VecDeque<(u64, u64, Seen)>,
    /// Actions being carried out.
    out: Vec<Action>,
    /// The scenario's steps are not used up: the workload produces requests
    /// (while `Running`) and crashes may happen.
    feeding: bool,
    /// The machine emitted `Stopped`.
    stopped: bool,
    started: bool,
    /// Keep every mark in `digests`.
    record: bool,
    /// The running digest after every action and at the end of every step
    /// (the opening is step 0; a crash, the reopening and the GETs after it
    /// belong to the step after which the crash came).
    digests: Vec<Mark>,
    /// Marks of an earlier run of the same seed; the first difference fails with INV-13.
    expect: Option<Vec<Mark>>,
    /// Marks made so far.
    marks: usize,
}

/// The running digest at one point of a run: after an action (`end` false) or
/// at the end of a step (`end` true).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mark {
    step: u64,
    end: bool,
    digest: u32,
}

impl<M: Machine> Runner<M> {
    pub fn new(
        sc: &Scenario,
        seed: u64,
        open: impl FnMut(Time, &mut Vec<Action>) -> M + 'static,
    ) -> Self {
        let mut root = Rng::new(seed);
        let workload_rng = root.fork();
        let lat_rng = root.fork();
        let fault_rng = root.fork();
        Runner {
            sc: sc.clone(),
            seed,
            open: Box::new(open),
            machine: None,
            mode: Mode::Opening { reopen: false },
            disk: SimDisk::new(sc.disk_bytes),
            checker: Checker::new(Model::new(ModelConfig::default()), sc.check_every),
            workload: Workload::new(sc, workload_rng),
            lat_rng,
            fault_rng,
            queue: EventQueue::new(),
            wakes: BTreeSet::new(),
            now_ns: 0,
            jump_s: 0,
            step: 0,
            digest: Crc32c::new(),
            trace: VecDeque::with_capacity(TRACE_LEN),
            out: Vec::new(),
            feeding: false,
            stopped: false,
            started: false,
            record: false,
            digests: Vec::new(),
            expect: None,
            marks: 0,
        }
    }

    /// Runs the scenario's steps, then lets the machine answer every request
    /// (`docs/sim.md` section 6.6); returns the digest of every action.
    ///
    /// # Panics
    ///
    /// Panics when called a second time on the same runner.
    pub fn run(&mut self) -> Result<u32, Failure> {
        assert!(!self.started, "Runner::run called twice");
        self.started = true;
        #[cfg(test)]
        RUNS.with(|runs| runs.set(runs.get() + 1));
        let steps = u64::from(self.sc.steps);

        // Step 0 is the opening itself.
        self.open_machine(false)?;
        self.mark(true)?;
        while matches!(self.mode, Mode::Opening { .. }) && !self.stopped {
            if self.step >= steps {
                let detail = format!("the machine is not Ready after {} steps", self.step);
                return Err(self.fail(INV_19, detail));
            }
            if !self.step_once()? {
                let detail = "the machine is not Ready and no event is pending".to_string();
                return Err(self.fail(INV_19, detail));
            }
        }

        self.feeding = true;
        if matches!(self.mode, Mode::Running) {
            self.schedule_work(self.now_ns);
        }
        while !self.stopped && self.step < steps {
            if !self.step_once()? {
                break;
            }
        }

        // No more requests and no more crashes; finish a reopening, then
        // process what is left until every request has its reply, the queue
        // is empty, or as many steps again have passed.
        self.feeding = false;
        let limit = self.step.saturating_add(steps);
        while !self.stopped
            && (!matches!(self.mode, Mode::Running) || !self.checker.unanswered().is_empty())
            && self.step < limit
        {
            if !self.step_once()? {
                break;
            }
        }
        if !self.stopped {
            match &self.mode {
                Mode::Opening { .. } => {
                    let detail = format!("the machine is not Ready after {} steps", self.step);
                    return Err(self.fail(INV_19, detail));
                }
                Mode::Observing { waiting } => {
                    let detail = Self::unobserved(waiting, "the end of the run");
                    return Err(self.fail(INV_22, detail));
                }
                Mode::Running => {}
            }
        }
        self.check_all_answered("the end of the run")?;
        if let Some(expect) = &self.expect {
            if expect.len() != self.marks {
                let detail = format!(
                    "the first run of this seed had {} digest marks, this one {} ({} steps)",
                    expect.len(),
                    self.marks,
                    self.step
                );
                return Err(self.fail(INV_13, detail));
            }
        }
        Ok(self.digest.finish())
    }

    /// Opens a machine with the opening function and carries out what it
    /// emits; then `settle`.
    fn open_machine(&mut self, reopen: bool) -> Result<(), Failure> {
        self.mode = Mode::Opening { reopen };
        let now = self.time();
        let mut out = std::mem::take(&mut self.out);
        let machine = (self.open)(now, &mut out);
        self.machine = Some(machine);
        self.out = out;
        self.execute(now)?;
        self.settle(now)
    }

    /// Moves on from opening and observing as far as the machine allows:
    /// `Ready` after the first opening starts the workload; `Ready` after a
    /// reopen is checked (`check_now`) and observed (GET of every key); every
    /// GET answered resumes the workload. A reopening or an observation that
    /// can make no more progress fails (INV-19, INV-22).
    fn settle(&mut self, now: Time) -> Result<(), Failure> {
        loop {
            match &self.mode {
                Mode::Running => return Ok(()),
                Mode::Opening { reopen } => {
                    let reopen = *reopen;
                    if self.stopped {
                        if reopen {
                            let detail = "the machine stopped while reopening".to_string();
                            return Err(self.fail(INV_19, detail));
                        }
                        return Ok(());
                    }
                    if self.phase() != Some(Phase::Ready) {
                        if self.queue.is_empty() {
                            let detail =
                                "the machine is not Ready and no event is pending".to_string();
                            return Err(self.fail(INV_19, detail));
                        }
                        return Ok(());
                    }
                    if !reopen {
                        self.mode = Mode::Running;
                        return Ok(());
                    }
                    if let Some(m) = self.machine.as_ref() {
                        if let Err(v) = self.checker.check_now(m, &self.disk) {
                            return Err(self.failure(v));
                        }
                    }
                    self.observe(now)?;
                }
                Mode::Observing { waiting } => {
                    if waiting.is_empty() {
                        self.mode = Mode::Running;
                        if self.feeding {
                            self.schedule_work(self.now_ns);
                        }
                        return Ok(());
                    }
                    if self.stopped || self.queue.is_empty() {
                        let when = if self.stopped {
                            "Stopped"
                        } else {
                            "an empty event queue"
                        };
                        let detail = Self::unobserved(waiting, when);
                        return Err(self.fail(INV_22, detail));
                    }
                    return Ok(());
                }
            }
        }
    }

    /// Sends a GET of every key of both classes on `OBSERVER_CONN`, each as
    /// one `handle` and `tick`, and carries out the actions.
    fn observe(&mut self, now: Time) -> Result<(), Failure> {
        let mut gets = Vec::new();
        for class in [Class::Durable, Class::Cache] {
            gets.extend(self.workload.keys(class).into_iter().map(|k| (class, k)));
        }
        let mut waiting = BTreeMap::new();
        for (i, get) in gets.iter().enumerate() {
            // A scenario has far fewer than u32::MAX keys.
            waiting.insert(u32::try_from(i).unwrap_or(u32::MAX), get.clone());
        }
        self.mode = Mode::Observing { waiting };
        self.note(Seen::Observe { gets: gets.len() });
        for (i, (class, key)) in gets.into_iter().enumerate() {
            if self.stopped {
                break;
            }
            let Some(m) = self.machine.as_mut() else {
                break;
            };
            let req_id = u32::try_from(i).unwrap_or(u32::MAX);
            let mut out = std::mem::take(&mut self.out);
            let ev = Event::Request {
                conn: OBSERVER_CONN,
                req_id,
                op: Op::Get { class, key },
            };
            m.handle(now, ev, &mut out);
            m.tick(now, &mut out);
            self.out = out;
            self.execute(now)?;
        }
        Ok(())
    }

    /// INV-22 detail for observation GETs without a reply.
    fn unobserved(waiting: &BTreeMap<u32, (Class, Vec<u8>)>, when: &str) -> String {
        let shown: Vec<u32> = waiting.keys().take(UNANSWERED_SHOWN).copied().collect();
        let more = if waiting.len() > shown.len() {
            ", ..."
        } else {
            ""
        };
        format!(
            "{} GET(s) after the reopen without a reply at {when}, as req_id on conn {OBSERVER_CONN}: {shown:?}{more}",
            waiting.len()
        )
    }

    /// Crash (`docs/sim.md` section 4): check, crash the disk, drop the
    /// machine and every queued event, tell the checker and the workload,
    /// then reopen.
    fn crash(&mut self) -> Result<(), Failure> {
        if let Some(m) = self.machine.as_ref() {
            if let Err(v) = self.checker.check_now(m, &self.disk) {
                return Err(self.failure(v));
            }
        }
        self.disk.crash(&mut self.fault_rng, &self.sc.crash_profile);
        self.machine = None;
        self.queue.clear();
        self.wakes.clear();
        self.checker.on_crash();
        self.workload.reset_conns();
        self.note(Seen::Crash);
        self.open_machine(true)
    }

    fn phase(&self) -> Option<Phase> {
        self.machine.as_ref().map(|m| m.phase())
    }

    /// The clock: `mono_ns` is the time of the current event; `wall_s` is
    /// `WALL_BASE_S` plus the whole seconds of `mono_ns` plus every jump.
    fn time(&self) -> Time {
        let secs = u32::try_from(self.now_ns / NS_PER_S).unwrap_or(u32::MAX);
        Time {
            mono_ns: self.now_ns,
            wall_s: WALL_BASE_S.saturating_add(secs).saturating_add(self.jump_s),
        }
    }

    fn schedule_work(&mut self, after_ns: u64) {
        let (gap, item) = self.workload.next_item();
        self.queue
            .push(after_ns.saturating_add(gap), Ev::Work(item));
    }

    /// Completion time of an I/O submitted now.
    fn complete_at(&mut self) -> u64 {
        let lat = uniform(
            &mut self.lat_rng,
            self.sc.io_lat_min_ns,
            self.sc.io_lat_max_ns,
        );
        self.now_ns.saturating_add(lat)
    }

    /// Adds an entry to the trace, under the current step and time.
    fn note(&mut self, seen: Seen) {
        if self.trace.len() == TRACE_LEN {
            self.trace.pop_front();
        }
        self.trace.push_back((self.step, self.now_ns, seen));
    }

    /// One step. `Ok(false)` when the queue holds no event to process.
    fn step_once(&mut self) -> Result<bool, Failure> {
        let (at, ev) = loop {
            let Some((at, ev)) = self.queue.pop() else {
                return Ok(false);
            };
            if let Ev::Work(_) = ev {
                if !self.feeding {
                    // Generated before the workload stopped: never sent.
                    continue;
                }
                self.schedule_work(at);
            }
            break (at, ev);
        };
        self.now_ns = self.now_ns.max(at);
        self.step += 1;
        self.note(ev.seen());
        let now = self.time();

        let mut out = std::mem::take(&mut self.out);
        let Some(m) = self.machine.as_mut() else {
            return Ok(false);
        };
        match ev {
            Ev::Work(WorkItem::Request {
                conn,
                req_id,
                op,
                bad,
            }) => {
                self.checker
                    .on_request(conn, req_id, &op, now, m.phase(), bad);
                m.handle(now, Event::Request { conn, req_id, op }, &mut out);
            }
            Ev::Work(WorkItem::CloseConn { conn }) => {
                self.checker.on_conn_closed(conn);
                m.handle(now, Event::ConnClosed { conn }, &mut out);
            }
            Ev::ReadDone { io, offset, len } => {
                let Some(buf) = read_buf(&self.disk, offset, len) else {
                    let detail = format!("read {io:?}: no buffer of {len} bytes");
                    return Err(self.fail(IO, detail));
                };
                m.handle(
                    now,
                    Event::ReadDone {
                        io,
                        result: Ok(buf),
                    },
                    &mut out,
                );
            }
            Ev::WriteDone { io, token } => {
                self.disk.complete_write(token);
                m.handle(now, Event::WriteDone { io, result: Ok(()) }, &mut out);
            }
            Ev::SyncDone { io, token } => {
                self.disk.complete_sync(token);
                m.handle(now, Event::SyncDone { io, result: Ok(()) }, &mut out);
            }
            Ev::Wake { at } => {
                self.wakes.remove(&at);
            }
        }
        m.tick(now, &mut out);
        self.out = out;
        self.execute(now)?;
        // Before the periodic check: after a reopen, check_invariants runs
        // once as soon as the machine is Ready, right before the first GET.
        self.settle(now)?;

        if let Some(m) = self.machine.as_ref() {
            if let Err(v) = self.checker.after_step(m, &self.disk) {
                return Err(self.failure(v));
            }
        }
        // A crash or a jump of wall_s, from the fault stream. A scenario
        // without crashes draws nothing for them, so its fault stream holds
        // only the jumps.
        let may_crash = self.feeding && !self.stopped && self.sc.crash.num > 0;
        if may_crash && self.sc.crash.hit(&mut self.fault_rng) {
            self.crash()?;
        } else if self.sc.clock_jump.hit(&mut self.fault_rng) {
            let max = u64::from(self.sc.clock_jump_max_s.max(1));
            let jump = 1 + self.fault_rng.below(max);
            let jump = u32::try_from(jump).unwrap_or(u32::MAX);
            self.jump_s = self.jump_s.saturating_add(jump);
        }
        self.mark(true)?;
        Ok(true)
    }

    /// Records the running digest (`record`) and compares it with the earlier
    /// run of the same seed (`expect`): the first difference is INV-13.
    fn mark(&mut self, end: bool) -> Result<(), Failure> {
        let mark = Mark {
            step: self.step,
            end,
            digest: self.digest.finish(),
        };
        let i = self.marks;
        self.marks += 1;
        if self.record {
            self.digests.push(mark);
        }
        if let Some(expect) = &self.expect {
            let want = expect.get(i).copied();
            if want != Some(mark) {
                let detail = format!(
                    "the actions of step {} differ from the first run of this seed: {mark:?}, then {want:?}",
                    self.step
                );
                return Err(self.fail(INV_13, detail));
            }
        }
        Ok(())
    }

    /// Handles a batch of actions one by one, in emitted order: checks the
    /// action, feeds it to the digest, compares the digest with the earlier
    /// run, carries it out. Stops at the first failure. The end-of-step mark
    /// is made by the caller, once per step.
    fn execute(&mut self, now: Time) -> Result<(), Failure> {
        let mut out = std::mem::take(&mut self.out);
        for a in out.drain(..) {
            // A shared window outside its buffer has no bytes to digest.
            if let Action::Write { io, buf, .. } = &a {
                if io_bytes(buf).is_none() {
                    let detail = format!("IO: write {io:?}: shared window outside its buffer");
                    return Err(self.fail(IO, detail));
                }
            }
            a.digest(&mut self.digest);
            self.mark(false)?;
            match a {
                Action::Reply { conn, req_id, resp } => {
                    let observed = match &mut self.mode {
                        Mode::Observing { waiting } if conn == OBSERVER_CONN => {
                            Some(waiting.remove(&req_id))
                        }
                        _ => None,
                    };
                    let judged = match observed {
                        Some(Some((class, key))) => {
                            self.checker.observe_after_restart(class, &key, &resp, now)
                        }
                        Some(None) => {
                            let detail = format!(
                                "reply {resp:?} on conn {conn} req_id {req_id}: no such GET after the reopen is waiting"
                            );
                            return Err(self.fail(INV_22, detail));
                        }
                        None => self.checker.on_reply(conn, req_id, &resp, now),
                    };
                    if let Err(v) = judged {
                        return Err(self.failure(v));
                    }
                }
                Action::Read { io, offset, len } => {
                    if let Err(e) = self.disk.check_range(offset, u64::from(len)) {
                        return Err(self.disk_failure(e));
                    }
                    let at = self.complete_at();
                    self.queue.push(at, Ev::ReadDone { io, offset, len });
                }
                Action::Write { io, offset, buf } => {
                    let Some(bytes) = io_bytes(&buf) else {
                        let detail = format!("IO: write {io:?}: shared window outside its buffer");
                        return Err(self.fail(IO, detail));
                    };
                    let token = match self.disk.submit_write(offset, bytes) {
                        Ok(token) => token,
                        Err(e) => return Err(self.disk_failure(e)),
                    };
                    let at = self.complete_at();
                    self.queue.push(at, Ev::WriteDone { io, token });
                }
                Action::Sync { io } => {
                    let token = self.disk.submit_sync();
                    let at = self.complete_at();
                    self.queue.push(at, Ev::SyncDone { io, token });
                }
                Action::Trim { offset, len } => {
                    if let Err(e) = self.disk.check_range(offset, len) {
                        return Err(self.disk_failure(e));
                    }
                    self.disk.trim(offset, len);
                }
                Action::WakeAt { mono_ns } => {
                    let at = mono_ns.max(self.now_ns);
                    if self.wakes.insert(at) {
                        self.queue.push(at, Ev::Wake { at });
                    }
                }
                Action::Stopped => {
                    self.stopped = true;
                    self.check_all_answered("Stopped")?;
                }
                Action::Fatal { reason } => {
                    // The store must reopen from what is durable (INV-19).
                    let inv = if matches!(self.mode, Mode::Opening { reopen: true }) {
                        INV_19
                    } else {
                        FATAL
                    };
                    return Err(self.fail(inv, reason));
                }
            }
        }
        self.out = out;
        Ok(())
    }

    /// INV-22: every request on an open connection has its reply.
    fn check_all_answered(&self, when: &str) -> Result<(), Failure> {
        let unanswered = self.checker.unanswered();
        if unanswered.is_empty() {
            return Ok(());
        }
        let shown = &unanswered[..unanswered.len().min(UNANSWERED_SHOWN)];
        let more = if unanswered.len() > shown.len() {
            ", ..."
        } else {
            ""
        };
        let detail = format!(
            "{} request(s) without a reply at {when}, as (conn, req_id): {shown:?}{more}",
            unanswered.len()
        );
        Err(self.fail(INV_22, detail))
    }

    /// A `SimDisk` refusal: `INV-10: …` is INV-10, anything else (`IO: …`) is `IO`.
    fn disk_failure(&self, e: String) -> Failure {
        let inv = if e.starts_with("INV-10:") { INV_10 } else { IO };
        self.fail(inv, e)
    }

    fn failure(&self, violation: Violation) -> Failure {
        Failure {
            seed: self.seed,
            scenario: self.sc.name.to_string(),
            step: self.step,
            violation,
            trace: self
                .trace
                .iter()
                .map(|(step, t, ev)| format!("step={step} t={t} {ev}"))
                .collect(),
        }
    }

    fn fail(&self, inv: &'static str, detail: String) -> Failure {
        self.failure(Violation { inv, detail })
    }
}

/// True for the scenarios run on the toy store.
fn is_toy(name: &str) -> bool {
    name == "toy" || name.starts_with("toy-")
}

/// The runner of one seed, with the machine the scenario names.
///
/// # Panics
///
/// Panics when no machine is known for the scenario (a programming error).
fn scenario_runner(sc: &Scenario, seed: u64) -> Runner<ToyStore> {
    assert!(is_toy(sc.name), "no machine for scenario {}", sc.name);
    let cfg = ToyConfig {
        bug: sc.toy_bug,
        seed,
        disk_bytes: sc.disk_bytes,
    };
    Runner::new(sc, seed, move |now, out| ToyStore::open(cfg, now, out))
}

/// Builds the scenario's machine and runs the seed once; returns the digest.
pub fn run_seed(sc: &Scenario, seed: u64) -> Result<u32, Failure> {
    scenario_runner(sc, seed).run()
}

/// Runs the seed twice; different digests are a failure with INV-13.
pub fn check_seed(sc: &Scenario, seed: u64) -> Result<(), Failure> {
    check_with(|| scenario_runner(sc, seed))
}

/// Builds two runners of one seed with `make` and checks them with `check_pair`.
fn check_with<M: Machine>(mut make: impl FnMut() -> Runner<M>) -> Result<(), Failure> {
    let first = make();
    let second = make();
    check_pair(first, second)
}

/// Runs `first`, then `second` against the running digests of `first`: the
/// first action whose digest differs fails with INV-13.
fn check_pair<M: Machine>(mut first: Runner<M>, mut second: Runner<M>) -> Result<(), Failure> {
    #[cfg(test)]
    PAIRS.with(|pairs| pairs.set(pairs.get() + 1));
    first.record = true;
    let a = first.run()?;
    second.expect = Some(std::mem::take(&mut first.digests));
    let b = second.run()?;
    if a != b {
        let detail = format!("digest {a:#010x} then {b:#010x}");
        return Err(second.fail(INV_13, detail));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use emberkv_core::api::{DiskView, Op, Response};
    use emberkv_core::consts::{BLOCK, SEG_BASE};

    use super::*;
    use crate::checker::CHECK_EVERY;
    use crate::scenario::{scenario, Chance};

    const SEED: u64 = 11;
    const STEPS: u32 = 200;
    const BLOCK_USIZE: usize = BLOCK as usize;

    /// The toy parameters with only STATS requests, no closing, no crash and
    /// no clock jump, so that a fake replying `Stats` to everything is correct.
    fn stats_sc() -> Scenario {
        Scenario {
            name: "unit",
            steps: STEPS,
            get_pct: 0,
            put_pct: 0,
            delete_pct: 0,
            close_conn: Chance::NEVER,
            crash: Chance::NEVER,
            clock_jump: Chance::NEVER,
            ..scenario("toy").expect("toy exists")
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Mode {
        /// Replies `Stats` to every request.
        Stats,
        NeverReply,
        /// `Fatal` while handling request n.
        FatalAt(u32),
        /// A `Write` at an odd offset while handling request n.
        OddWriteAt(u32),
        /// A `Read` of a length that is not a multiple of BLOCK at request n.
        BadReadAt(u32),
        /// A misaligned `Trim` at request n.
        BadTrimAt(u32),
        /// Writes block SEG_BASE at requests 1 and 2.
        SameBlockTwice,
        /// `Stopped` at request n, without replying.
        StopAt(u32),
        /// Replies 5 ms late, through `WakeAt`.
        Delayed,
        /// Never replies; asks for a tick every nanosecond.
        WakeForever,
        /// Booting until n wake-ups; a request while booting is fatal.
        Booting(u32),
        /// Booting forever with nothing pending.
        StuckBooting,
        /// Replies with the number of machines opened so far by this mode.
        Counter,
        /// Write, sync and read back a block at request 1; replies `Stats`.
        IoEcho,
        /// Replies `Stats`; `check_invariants` reports an INV-7 error.
        Broken,
        /// The opening emits a write whose shared window lies outside its buffer.
        BadWindowAtOpen,
        /// Two `WakeAt` for the same time at request 1; replies `Stats`; logs ticks.
        DoubleWake,
        /// Write, Trim, Write on block SEG_BASE at requests 1, 2, 3; replies `Stats`.
        WriteTrimWrite,
        /// Replies `Stats`; in the second run (`true`) the reply to request n differs.
        DifferAt(bool, u32),
        /// The opening emits `Fatal`, then a write with a window outside its buffer.
        FatalThenBadWindowAtOpen,
        /// The opening writes block SEG_BASE twice, then a write with a bad window.
        RewriteThenBadWindowAtOpen,
        /// The opening emits a `Write` then a `Sync`; replies `Stats`.
        WriteSyncAtOpen,
        /// The opening emits a `WakeAt`; replies `Stats`.
        WakeAtOpen,
        /// The opening emits a valid `Write`, then `Fatal`.
        WriteFatalAtOpen,
    }

    const DELAY_NS: u64 = 5_000_000;
    const DOUBLE_WAKE_NS: u64 = 1_001;
    const BOOT_WAKE_NS: u64 = 1_000;
    static OPENED: AtomicU32 = AtomicU32::new(0);

    #[derive(Default)]
    struct Shared {
        /// (time, what) of every handled event.
        seen: RefCell<Vec<(Time, &'static str)>>,
        read_back: Cell<bool>,
    }

    struct Fake {
        mode: Mode,
        phase: Phase,
        requests: u32,
        wakes: u32,
        instance: u32,
        delayed: Vec<(u64, u64, u32)>,
        shared: Rc<Shared>,
    }

    fn pattern() -> AlignedBuf {
        let mut b = AlignedBuf::zeroed(BLOCK_USIZE).expect("one block");
        for (i, x) in b.as_mut_slice().iter_mut().enumerate() {
            *x = (i % 251) as u8;
        }
        b
    }

    /// A write at SEG_BASE whose shared window starts at the end of its one-block buffer.
    fn bad_window_write() -> Action {
        Action::Write {
            io: IoId(9),
            offset: SEG_BASE,
            buf: IoBuf::Shared {
                buf: Rc::new(pattern()),
                start: BLOCK,
                len: BLOCK,
            },
        }
    }

    /// A valid one-block write at SEG_BASE.
    fn block_write(io: u64) -> Action {
        Action::Write {
            io: IoId(io),
            offset: SEG_BASE,
            buf: IoBuf::Owned(pattern()),
        }
    }

    fn write_then_sync() -> Vec<Action> {
        vec![block_write(1), Action::Sync { io: IoId(2) }]
    }

    fn stats(conn: u64, req_id: u32, text: String) -> Action {
        Action::Reply {
            conn,
            req_id,
            resp: Response::Stats(text),
        }
    }

    impl Fake {
        fn open(mode: Mode, shared: Rc<Shared>, now: Time, out: &mut Vec<Action>) -> Fake {
            let phase = match mode {
                Mode::Booting(_) => {
                    out.push(Action::WakeAt {
                        mono_ns: now.mono_ns + BOOT_WAKE_NS,
                    });
                    Phase::Booting
                }
                Mode::StuckBooting => Phase::Booting,
                Mode::BadWindowAtOpen => {
                    out.push(bad_window_write());
                    Phase::Ready
                }
                Mode::FatalThenBadWindowAtOpen => {
                    out.push(Action::Fatal {
                        reason: "first".to_string(),
                    });
                    out.push(bad_window_write());
                    Phase::Ready
                }
                Mode::RewriteThenBadWindowAtOpen => {
                    out.push(block_write(1));
                    out.push(block_write(2));
                    out.push(bad_window_write());
                    Phase::Ready
                }
                Mode::WriteSyncAtOpen => {
                    out.extend(write_then_sync());
                    Phase::Ready
                }
                Mode::WakeAtOpen => {
                    out.push(Action::WakeAt {
                        mono_ns: now.mono_ns + BOOT_WAKE_NS,
                    });
                    Phase::Ready
                }
                Mode::WriteFatalAtOpen => {
                    out.push(block_write(1));
                    out.push(Action::Fatal {
                        reason: "after the write".to_string(),
                    });
                    Phase::Ready
                }
                _ => Phase::Ready,
            };
            let instance = if mode == Mode::Counter {
                OPENED.fetch_add(1, Ordering::SeqCst)
            } else {
                0
            };
            Fake {
                mode,
                phase,
                requests: 0,
                wakes: 0,
                instance,
                delayed: Vec::new(),
                shared,
            }
        }
    }

    impl Machine for Fake {
        fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>) {
            let what = match &ev {
                Event::Request { .. } => "request",
                Event::WriteDone { .. } => "write-done",
                Event::SyncDone { .. } => "sync-done",
                Event::ReadDone { .. } => "read-done",
                _ => "other",
            };
            self.shared.seen.borrow_mut().push((now, what));
            match ev {
                Event::Request { conn, req_id, op } => {
                    self.requests += 1;
                    let n = self.requests;
                    if self.phase != Phase::Ready {
                        out.push(Action::Fatal {
                            reason: "request while not Ready".to_string(),
                        });
                        return;
                    }
                    assert_eq!(op, Op::Stats);
                    let block = SEG_BASE + u64::from(n) * u64::from(BLOCK);
                    match self.mode {
                        Mode::Stats
                        | Mode::Booting(_)
                        | Mode::Broken
                        | Mode::WriteSyncAtOpen
                        | Mode::WakeAtOpen => out.push(stats(conn, req_id, String::new())),
                        Mode::Counter => out.push(stats(conn, req_id, self.instance.to_string())),
                        Mode::NeverReply | Mode::WakeForever => {}
                        Mode::FatalAt(k) if k == n => out.push(Action::Fatal {
                            reason: "boom".to_string(),
                        }),
                        Mode::OddWriteAt(k) if k == n => out.push(Action::Write {
                            io: IoId(1),
                            offset: block + 1,
                            buf: IoBuf::Owned(pattern()),
                        }),
                        Mode::BadReadAt(k) if k == n => out.push(Action::Read {
                            io: IoId(1),
                            offset: block,
                            len: BLOCK - 1,
                        }),
                        Mode::BadTrimAt(k) if k == n => out.push(Action::Trim {
                            offset: block + 512,
                            len: u64::from(BLOCK),
                        }),
                        Mode::SameBlockTwice if n <= 2 => out.push(Action::Write {
                            io: IoId(u64::from(n)),
                            offset: SEG_BASE,
                            buf: IoBuf::Owned(pattern()),
                        }),
                        Mode::StopAt(k) if k == n => {
                            self.phase = Phase::Stopped;
                            out.push(Action::Stopped);
                        }
                        Mode::Delayed => {
                            let due = now.mono_ns + DELAY_NS;
                            self.delayed.push((due, conn, req_id));
                            out.push(Action::WakeAt { mono_ns: due });
                        }
                        Mode::IoEcho => {
                            if n == 1 {
                                out.push(Action::Write {
                                    io: IoId(1),
                                    offset: SEG_BASE,
                                    buf: IoBuf::Shared {
                                        buf: Rc::new(pattern()),
                                        start: 0,
                                        len: BLOCK,
                                    },
                                });
                            }
                            out.push(stats(conn, req_id, String::new()));
                        }
                        Mode::DoubleWake => {
                            if n == 1 {
                                for _ in 0..2 {
                                    out.push(Action::WakeAt {
                                        mono_ns: now.mono_ns + DOUBLE_WAKE_NS,
                                    });
                                }
                            }
                            out.push(stats(conn, req_id, String::new()));
                        }
                        Mode::WriteTrimWrite => {
                            match n {
                                1 | 3 => out.push(Action::Write {
                                    io: IoId(u64::from(n)),
                                    offset: SEG_BASE,
                                    buf: IoBuf::Owned(pattern()),
                                }),
                                2 => out.push(Action::Trim {
                                    offset: SEG_BASE,
                                    len: u64::from(BLOCK),
                                }),
                                _ => {}
                            }
                            out.push(stats(conn, req_id, String::new()));
                        }
                        Mode::DifferAt(second, k) => {
                            let text = if second && n == k { "x" } else { "" };
                            out.push(stats(conn, req_id, text.to_string()));
                        }
                        _ => {}
                    }
                }
                Event::WriteDone { io, .. } if self.mode == Mode::IoEcho => {
                    out.push(Action::Sync { io: IoId(io.0 + 1) })
                }
                Event::SyncDone { .. } if self.mode == Mode::IoEcho => out.push(Action::Read {
                    io: IoId(3),
                    offset: SEG_BASE,
                    len: BLOCK,
                }),
                Event::ReadDone { result, .. } if self.mode == Mode::IoEcho => {
                    let same = result.is_ok_and(|b| b.as_slice() == pattern().as_slice());
                    if same {
                        self.shared.read_back.set(true);
                    } else {
                        out.push(Action::Fatal {
                            reason: "read back other bytes".to_string(),
                        });
                    }
                }
                _ => {}
            }
        }

        fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
            match self.mode {
                Mode::Delayed => {
                    let (due, later): (Vec<_>, Vec<_>) =
                        self.delayed.drain(..).partition(|d| d.0 <= now.mono_ns);
                    self.delayed = later;
                    for (_, conn, req_id) in due {
                        out.push(stats(conn, req_id, String::new()));
                    }
                }
                Mode::WakeForever => out.push(Action::WakeAt {
                    mono_ns: now.mono_ns + 1,
                }),
                Mode::DoubleWake => self.shared.seen.borrow_mut().push((now, "tick")),
                Mode::Booting(k) if self.phase == Phase::Booting => {
                    if now.mono_ns >= BOOT_WAKE_NS * u64::from(self.wakes + 1) {
                        self.wakes += 1;
                    }
                    if self.wakes >= k {
                        self.phase = Phase::Ready;
                    } else {
                        out.push(Action::WakeAt {
                            mono_ns: now.mono_ns + BOOT_WAKE_NS,
                        });
                    }
                }
                _ => {}
            }
        }

        fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
            if self.mode == Mode::Broken {
                Err("INV-7: broken slot".to_string())
            } else {
                Ok(())
            }
        }

        fn phase(&self) -> Phase {
            self.phase
        }
    }

    fn runner(sc: &Scenario, mode: Mode) -> (Runner<Fake>, Rc<Shared>) {
        let shared = Rc::new(Shared::default());
        let s = shared.clone();
        let r = Runner::new(sc, SEED, move |now, out| {
            Fake::open(mode, s.clone(), now, out)
        });
        (r, shared)
    }

    fn run(mode: Mode) -> Result<u32, Failure> {
        runner(&stats_sc(), mode).0.run()
    }

    fn fail(mode: Mode) -> Failure {
        match run(mode) {
            Ok(d) => panic!("{mode:?} passed with digest {d:#x}"),
            Err(f) => f,
        }
    }

    fn assert_failure(f: &Failure, inv: &str, step: u64) {
        assert_eq!(f.violation.inv, inv, "{f:?}");
        assert_eq!(f.seed, SEED);
        assert_eq!(f.scenario, "unit");
        assert_eq!(f.step, step, "{f:?}");
        assert!(f.trace.len() <= TRACE_LEN);
        assert_eq!(f.trace.len() as u64, step.min(TRACE_LEN as u64));
        if step > 0 {
            let last = f.trace.last().expect("a trace");
            assert!(last.starts_with(&format!("step={step} ")), "{last}");
        }
    }

    #[test]
    fn correct_machine_passes() {
        let a = run(Mode::Stats).expect("passes");
        assert_eq!(run(Mode::Stats), Ok(a));
        let other = Runner::new(&stats_sc(), SEED + 1, |now, out| {
            Fake::open(Mode::Stats, Rc::new(Shared::default()), now, out)
        })
        .run();
        assert_ne!(other, Ok(a));
    }

    // Acceptance 5: a machine that never replies fails with INV-22 at the end.
    #[test]
    fn never_reply_is_inv_22() {
        let f = fail(Mode::NeverReply);
        assert_failure(&f, INV_22, u64::from(STEPS));
        assert_eq!(f.trace.len(), TRACE_LEN);
        assert!(f.trace[0].starts_with(&format!("step={} ", STEPS - 49)));
        assert!(f.violation.detail.contains("without a reply"));
    }

    // Acceptance 5: Fatal fails with FATAL at the step it was emitted.
    #[test]
    fn fatal_is_fatal() {
        let f = fail(Mode::FatalAt(5));
        assert_failure(&f, FATAL, 5);
        assert_eq!(f.violation.detail, "boom");
        assert!(f.trace[4].contains("Request"), "{}", f.trace[4]);
    }

    // Acceptance 5: a Write at an odd offset fails with IO.
    #[test]
    fn odd_write_is_io() {
        let f = fail(Mode::OddWriteAt(3));
        assert_failure(&f, IO, 3);
        assert!(f.violation.detail.starts_with("IO:"), "{f:?}");
    }

    #[test]
    fn bad_read_and_trim_are_io() {
        assert_failure(&fail(Mode::BadReadAt(4)), IO, 4);
        assert_failure(&fail(Mode::BadTrimAt(2)), IO, 2);
    }

    // SimDisk's INV-10 refusal fails the run with INV-10.
    #[test]
    fn rewrite_of_a_block_is_inv_10() {
        let f = fail(Mode::SameBlockTwice);
        assert_eq!(f.violation.inv, "INV-10", "{f:?}");
        assert!(f.violation.detail.starts_with("INV-10:"));
        let last = f.trace.last().expect("a trace");
        assert!(last.contains("Request"), "{last}");
    }

    // Stopped with requests still waiting: INV-22 at once.
    #[test]
    fn stopped_with_pending_requests_is_inv_22() {
        let f = fail(Mode::StopAt(3));
        assert_failure(&f, INV_22, 3);
        assert!(f.violation.detail.contains("Stopped"));
    }

    // Section 7: a trace line stays under 300 characters and shows what the
    // `Debug` of the event shows, for the largest key and value.
    #[test]
    fn trace_lines_are_short() {
        let item = WorkItem::Request {
            conn: u64::MAX,
            req_id: u32::MAX,
            op: Op::Put {
                class: Class::Durable,
                key: vec![0xEE; emberkv_core::consts::KEY_MAX],
                value: vec![0xA5; emberkv_core::consts::VAL_MAX],
                ttl_s: u32::MAX,
            },
            bad: false,
        };
        let line = format!(
            "step={} t={} {}",
            u32::MAX,
            u64::MAX,
            Ev::Work(item.clone()).seen()
        );
        assert!(line.len() < 300, "{} chars: {line}", line.len());
        for op in [
            Op::Get {
                class: Class::Cache,
                key: b"short".to_vec(),
            },
            Op::Delete {
                class: Class::Durable,
                key: vec![7; 40],
            },
            Op::Stats,
        ] {
            let item = WorkItem::Request {
                conn: 1,
                req_id: 2,
                op,
                bad: true,
            };
            assert_eq!(
                Ev::Work(item.clone()).seen().to_string(),
                format!("{item:?}")
            );
        }
        assert_eq!(
            Ev::Work(item.clone()).seen().to_string(),
            format!("{item:?}")
        );
        let close = WorkItem::CloseConn { conn: 3 };
        assert_eq!(
            Ev::Work(close.clone()).seen().to_string(),
            format!("{close:?}")
        );
    }

    // The scenario sets how often the checker looks at the machine.
    #[test]
    fn check_every_comes_from_the_scenario() {
        let sc = Scenario {
            check_every: 10,
            ..stats_sc()
        };
        let f = runner(&sc, Mode::Broken).0.run().expect_err("INV-7");
        assert_failure(&f, "INV-7", 10);
    }

    // The checker looks at the machine every CHECK_EVERY steps by default.
    #[test]
    fn structural_checks_run_every_check_every_steps() {
        let f = fail(Mode::Broken);
        assert_failure(&f, "INV-7", u64::from(CHECK_EVERY));
        assert_eq!(f.violation.detail, "INV-7: broken slot");
    }

    // After the scenario's steps the runner keeps processing events until
    // every request has its reply.
    #[test]
    fn late_replies_are_waited_for() {
        assert!(run(Mode::Delayed).is_ok());
    }

    // ... but for at most as many steps again.
    #[test]
    fn waiting_is_bounded() {
        let f = fail(Mode::WakeForever);
        assert_failure(&f, INV_22, 2 * u64::from(STEPS));
    }

    // Requests go in only once the machine is Ready.
    #[test]
    fn requests_wait_for_ready() {
        let (mut r, shared) = runner(&stats_sc(), Mode::Booting(3));
        assert!(r.run().is_ok());
        let seen = shared.seen.borrow();
        let first = seen.iter().find(|s| s.1 == "request").expect("requests");
        assert!(first.0.mono_ns >= 3 * BOOT_WAKE_NS);
        // The digest covers the opening's WakeAt: it differs from Mode::Stats
        // only by the actions of the boot.
        assert_ne!(run(Mode::Booting(3)), run(Mode::Stats));
    }

    #[test]
    fn stuck_while_opening_is_inv_19() {
        let f = fail(Mode::StuckBooting);
        assert_failure(&f, "INV-19", 0);
    }

    // Write, WriteDone, Sync, SyncDone, Read, ReadDone through SimDisk.
    #[test]
    fn io_reaches_the_disk() {
        let (mut r, shared) = runner(&stats_sc(), Mode::IoEcho);
        assert!(r.run().is_ok());
        assert!(shared.read_back.get());
        let seen = shared.seen.borrow();
        let kinds: Vec<&str> = seen
            .iter()
            .map(|s| s.1)
            .filter(|&k| k != "request")
            .collect();
        assert_eq!(kinds, vec!["write-done", "sync-done", "read-done"]);
    }

    // Child streams are forked in the order workload, latency, faults; the
    // clock is the event time and wall_s = base + whole seconds of mono_ns.
    #[test]
    fn clock_and_streams() {
        let sc = stats_sc();
        let (mut r, shared) = runner(&sc, Mode::IoEcho);
        assert!(r.run().is_ok());
        let seen = shared.seen.borrow();

        let mut root = Rng::new(SEED);
        let mut w = Workload::new(&sc, root.fork());
        let mut lat = root.fork();
        let (gap, _) = w.next_item();
        assert_eq!(seen[0], (time(gap, 0), "request"));
        let lat0 = uniform(&mut lat, sc.io_lat_min_ns, sc.io_lat_max_ns);
        let done = seen.iter().find(|s| s.1 == "write-done").expect("done");
        assert_eq!(done.0.mono_ns, gap + lat0);

        let mut last = 0;
        for (t, _) in seen.iter() {
            assert!(t.mono_ns >= last);
            last = t.mono_ns;
            assert_eq!(*t, time(t.mono_ns, 0));
        }
    }

    fn time(mono_ns: u64, jumps: u32) -> Time {
        Time {
            mono_ns,
            wall_s: WALL_BASE_S + (mono_ns / NS_PER_S) as u32 + jumps,
        }
    }

    // wall_s jumps by 1..=clock_jump_max_s after a step, with the scenario's chance.
    #[test]
    fn wall_clock_jumps() {
        let sc = Scenario {
            clock_jump: Chance::ALWAYS,
            clock_jump_max_s: 10,
            ..stats_sc()
        };
        let (mut r, shared) = runner(&sc, Mode::Stats);
        assert!(r.run().is_ok());
        let seen = shared.seen.borrow();
        let offset = |t: &Time| t.wall_s - WALL_BASE_S - (t.mono_ns / NS_PER_S) as u32;
        assert_eq!(offset(&seen[0].0), 0);
        let mut big = false;
        for pair in seen.windows(2) {
            let d = offset(&pair[1].0) - offset(&pair[0].0);
            assert!((1..=10).contains(&d), "jump of {d}");
            big |= d > 1;
        }
        assert!(big);
        assert_eq!(seen.len(), STEPS as usize);
    }

    // check_pair: same machine, same digests: Ok. A machine that differs from
    // run to run fails with INV-13 at the first step that differs.
    #[test]
    fn determinism_check() {
        let sc = stats_sc();
        assert_eq!(
            check_pair(runner(&sc, Mode::Stats).0, runner(&sc, Mode::Stats).0),
            Ok(())
        );
        let f = check_pair(runner(&sc, Mode::Counter).0, runner(&sc, Mode::Counter).0)
            .expect_err("differs");
        assert_failure(&f, INV_13, 1);
        // A first-run failure is returned as is.
        let f = check_pair(runner(&sc, Mode::FatalAt(2)).0, runner(&sc, Mode::Stats).0)
            .expect_err("fails");
        assert_eq!(f.violation.inv, FATAL);
        // A second run that differs only at the end: INV-13 at its last step.
        let f = check_pair(runner(&sc, Mode::Stats).0, runner(&sc, Mode::Delayed).0)
            .expect_err("differs");
        assert_eq!(f.violation.inv, INV_13);
    }

    // Review 1, finding 2: a shared window outside its buffer is IO, before
    // the digest touches it, in debug and release builds alike.
    #[test]
    fn shared_window_outside_its_buffer_is_io() {
        let f = fail(Mode::BadWindowAtOpen);
        assert_failure(&f, IO, 0);
        assert!(f.violation.detail.starts_with("IO:"), "{f:?}");
    }

    // Review 2, finding 2: actions are handled in emitted order and the first
    // failure wins, in debug and release builds alike.
    #[test]
    fn first_failure_in_emitted_order_wins() {
        let f = fail(Mode::FatalThenBadWindowAtOpen);
        assert_failure(&f, FATAL, 0);
        assert_eq!(f.violation.detail, "first");
        let f = fail(Mode::RewriteThenBadWindowAtOpen);
        assert_failure(&f, "INV-10", 0);
        assert!(f.violation.detail.starts_with("INV-10:"), "{f:?}");
    }

    // Review 2, finding 4: the digest takes the actions of a batch in emitted order.
    #[test]
    fn digest_follows_emitted_order() {
        let (mut r, _) = runner(&stats_sc(), Mode::WriteSyncAtOpen);
        r.record = true;
        assert!(r.run().is_ok());
        let mut h = Crc32c::new();
        let actions = write_then_sync();
        actions[0].digest(&mut h);
        let after_write = h.finish();
        actions[1].digest(&mut h);
        let after_sync = h.finish();
        let marks = |end: bool| -> Vec<u32> {
            r.digests
                .iter()
                .filter(|m| m.step == 0 && m.end == end)
                .map(|m| m.digest)
                .collect()
        };
        assert_eq!(marks(false), vec![after_write, after_sync]);
        assert_eq!(marks(true), vec![after_sync]);
        // The other order gives another digest.
        let mut rev = Crc32c::new();
        actions[1].digest(&mut rev);
        actions[0].digest(&mut rev);
        assert_ne!(rev.finish(), after_sync);
    }

    // Review 2, finding 5: the jumps of wall_s come from the third child
    // stream: one `hit` draw, then `1 + below(clock_jump_max_s)`, after each step.
    #[test]
    fn clock_jumps_come_from_the_fault_stream() {
        const MAX_S: u32 = 10;
        let sc = Scenario {
            clock_jump: Chance::ALWAYS,
            clock_jump_max_s: MAX_S,
            ..stats_sc()
        };
        let (mut r, shared) = runner(&sc, Mode::Stats);
        assert!(r.run().is_ok());
        let seen = shared.seen.borrow();
        assert_eq!(seen.len(), STEPS as usize);

        let mut root = Rng::new(SEED);
        let _workload = root.fork();
        let _latency = root.fork();
        let mut faults = root.fork();
        let mut jumps = 0u32;
        for (t, _) in seen.iter() {
            assert_eq!(*t, time(t.mono_ns, jumps));
            assert!(Chance::ALWAYS.hit(&mut faults));
            jumps += 1 + faults.below(u64::from(MAX_S)) as u32;
        }
    }

    // Review 1, finding 3: wall_s carries the whole seconds of mono_ns.
    #[test]
    fn wall_clock_counts_whole_seconds() {
        let sc = Scenario {
            gap_min_ns: 400_000_000,
            gap_max_ns: 900_000_000,
            ..stats_sc()
        };
        let (mut r, shared) = runner(&sc, Mode::Stats);
        assert!(r.run().is_ok());
        let seen = shared.seen.borrow();
        for (t, _) in seen.iter() {
            assert_eq!(*t, time(t.mono_ns, 0));
        }
        let last = seen.last().expect("events").0;
        assert!(last.mono_ns >= 50 * NS_PER_S, "{last:?}");
        assert!(last.wall_s >= WALL_BASE_S + 50, "{last:?}");
    }

    // Review 1, finding 3: two WakeAt for the same time give one tick.
    #[test]
    fn duplicate_wake_at_gives_one_tick() {
        let (mut r, shared) = runner(&stats_sc(), Mode::DoubleWake);
        assert!(r.run().is_ok());
        let seen = shared.seen.borrow();
        // A tick right after a tick is a step without event: a wake-up.
        let lone: Vec<Time> = (1..seen.len())
            .filter(|&i| seen[i].1 == "tick" && seen[i - 1].1 == "tick")
            .map(|i| seen[i].0)
            .collect();
        let first = seen.iter().find(|s| s.1 == "request").expect("requests").0;
        assert_eq!(lone.len(), 1, "{lone:?}");
        assert_eq!(lone[0].mono_ns, first.mono_ns + DOUBLE_WAKE_NS);
    }

    // Review 1, finding 3: a valid Trim is carried out, so the block may be
    // written again (Write, Trim, Write on one block).
    #[test]
    fn trim_allows_writing_a_block_again() {
        assert!(run(Mode::WriteTrimWrite).is_ok());
    }

    // Review 1 and 2, finding 4/3: check_seed runs the seed twice through the
    // comparing helper check_pair; run_seed runs it once. check_pair itself is
    // shown to compare by second_run_differing_at_step_7_is_inv_13.
    #[test]
    fn check_seed_runs_twice_and_compares() {
        let sc = scenario("toy").expect("toy exists");
        let runs = || RUNS.with(|r| r.get());
        let pairs = || PAIRS.with(|p| p.get());
        let (runs0, pairs0) = (runs(), pairs());
        assert_eq!(check_seed(&sc, 0), Ok(()));
        assert_eq!(runs() - runs0, 2);
        assert_eq!(pairs() - pairs0, 1);
        assert!(run_seed(&sc, 0).is_ok());
        assert_eq!(runs() - runs0, 3);
        assert_eq!(pairs() - pairs0, 1);
    }

    // Review 1, finding 4: the two runners check_seed builds are compared; a
    // reply that differs at step 7 of the second run is INV-13 at step 7.
    // Review 3, finding 1: check_seed hands the failure of its runs back to
    // the caller. Three steps, every request a durable PUT, no closing, no
    // crash, all at once, fixed disk latency. Step 1 reads the toy's empty
    // log back (T-1.9); steps 2 and 3 are two PUTs, the second queued behind
    // the first. The wait after the run allows three more steps (WriteDone,
    // SyncDone and the first OK, WriteDone of the second), so the second PUT
    // is left without reply (INV-22 at step 6).
    #[test]
    fn check_seed_returns_the_failure() {
        let sc = Scenario {
            steps: 3,
            durable_pct: 100,
            get_pct: 0,
            put_pct: 100,
            delete_pct: 0,
            close_conn: Chance::NEVER,
            gap_min_ns: 0,
            gap_max_ns: 0,
            io_lat_min_ns: 10_000,
            io_lat_max_ns: 10_000,
            crash: Chance::NEVER,
            ..scenario("toy").expect("toy exists")
        };
        let f = check_seed(&sc, SEED).expect_err("the PUT has no reply");
        assert_eq!(f.violation.inv, INV_22, "{f:?}");
        assert_eq!((f.seed, f.scenario.as_str(), f.step), (SEED, "toy", 6));
        assert_eq!(run_seed(&sc, SEED), Err(f));
    }

    // Review 3, finding 2: each action is compared as soon as it is digested,
    // before it is carried out. The second run writes where the first asked
    // for a wake-up: INV-13 at that Write, not the FATAL that follows it.
    #[test]
    fn differing_action_is_caught_before_it_runs() {
        let sc = stats_sc();
        let f = check_pair(
            runner(&sc, Mode::WakeAtOpen).0,
            runner(&sc, Mode::WriteFatalAtOpen).0,
        )
        .expect_err("differs");
        assert_failure(&f, INV_13, 0);
        assert!(f.violation.detail.contains("end: false"), "{f:?}");
    }

    // Review 3, finding 2: the end of every step is compared too. The second
    // run emits nothing where the first emitted a WakeAt: INV-13 at the end
    // of step 0, not later.
    #[test]
    fn missing_action_is_caught_at_the_end_of_its_step() {
        let sc = stats_sc();
        let f = check_pair(runner(&sc, Mode::WakeAtOpen).0, runner(&sc, Mode::Stats).0)
            .expect_err("differs");
        assert_failure(&f, INV_13, 0);
        assert!(f.violation.detail.contains("end: true"), "{f:?}");
    }

    #[test]
    fn second_run_differing_at_step_7_is_inv_13() {
        let sc = stats_sc();
        let mut built = 0;
        let f = check_with(|| {
            built += 1;
            runner(&sc, Mode::DifferAt(built == 2, 7)).0
        })
        .expect_err("differs");
        assert_failure(&f, INV_13, 7);
        assert_eq!(built, 2);
        assert_eq!(
            check_with(|| runner(&sc, Mode::DifferAt(false, 7)).0),
            Ok(())
        );
    }

    #[test]
    #[should_panic(expected = "called twice")]
    fn run_twice_panics() {
        let (mut r, _) = runner(&stats_sc(), Mode::Stats);
        let _ = r.run();
        let _ = r.run();
    }

    #[test]
    fn io_bytes_windows() {
        let b = pattern();
        assert_eq!(io_bytes(&IoBuf::Owned(b.clone())), Some(b.as_slice()));
        let rc = Rc::new(b.clone());
        let shared = IoBuf::Shared {
            buf: rc.clone(),
            start: 512,
            len: 1024,
        };
        assert_eq!(io_bytes(&shared), Some(&b.as_slice()[512..1536]));
        let outside = IoBuf::Shared {
            buf: rc,
            start: BLOCK - 1,
            len: 2,
        };
        assert_eq!(io_bytes(&outside), None);
    }

    #[test]
    fn labels() {
        assert_eq!((FATAL, IO, PANIC), ("FATAL", "IO", "PANIC"));
        assert_eq!((INV_10, INV_13, INV_19), ("INV-10", "INV-13", "INV-19"));
        assert_eq!(TRACE_LEN, 50);
    }
}
