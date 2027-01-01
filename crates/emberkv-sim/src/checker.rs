//! Checker: feeds the reference model and runs the structural checks
//! (`docs/sim.md` sections 6.4 and 6.6).
//!
//! The checker numbers requests in arrival order, maps (`conn`, `req_id`) to
//! that number for the [`Model`], tracks which connections are closed, and
//! calls `Machine::check_quick` every `check_every` steps and
//! `Machine::check_invariants` every `full_every` steps.

use std::collections::{BTreeMap, BTreeSet};

use emberkv_core::api::{DiskView, Machine, Op, Phase, Response};
use emberkv_core::types::{Class, Time};

use crate::model::{Model, Violation, INV_22, INV_IDS};

/// Default number of steps between two periodic checks (`docs/sim.md` section 6.4).
pub const CHECK_EVERY: u32 = 64;
/// Default number of steps between two full checks (`check_invariants`); the other periodic
/// checks call `check_quick`.
pub const CHECK_FULL_EVERY: u32 = 4096;

/// Label of a structural error that does not start with a known invariant id.
const INV_UNKNOWN: &str = "INV-?";

/// The invariant id a structural error starts with, or `INV-?`.
/// `INV-10: …` is INV-10, not INV-1: the id must not be followed by a digit.
fn inv_of(msg: &str) -> &'static str {
    INV_IDS
        .iter()
        .copied()
        .find(|id| {
            msg.strip_prefix(id)
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_digit()))
        })
        .unwrap_or(INV_UNKNOWN)
}

/// False while the machine has no complete structure to check.
fn checkable(m: &dyn Machine) -> bool {
    !matches!(m.phase(), Phase::Booting | Phase::Stopped)
}

/// The result of a structural check, with its invariant id.
fn structural(r: Result<(), String>) -> Result<(), Violation> {
    r.map_err(|detail| Violation {
        inv: inv_of(&detail),
        detail,
    })
}

/// Compares the machine's replies with the reference model and runs its structural checks.
#[derive(Debug, Clone)]
pub struct Checker {
    model: Model,
    check_every: u32,
    /// Period of the full check, normally [`CHECK_FULL_EVERY`].
    full_every: u32,
    /// Steps counted by `after_step`.
    steps: u64,
    /// Number given to the next request.
    next_req_no: u64,
    /// Requests waiting for a reply: (`conn`, `req_id`) to request number.
    pending: BTreeMap<(u64, u32), u64>,
    /// Connections that sent a request and are not closed.
    open: BTreeSet<u64>,
    /// Closed connections: replies on them are ignored.
    closed: BTreeSet<u64>,
}

impl Checker {
    /// `check_every` is the period of `after_step`, normally [`CHECK_EVERY`];
    /// 0 checks after every step like 1.
    pub fn new(model: Model, check_every: u32) -> Checker {
        Checker {
            model,
            check_every,
            full_every: CHECK_FULL_EVERY,
            steps: 0,
            next_req_no: 0,
            pending: BTreeMap::new(),
            open: BTreeSet::new(),
            closed: BTreeSet::new(),
        }
    }

    /// Sets the period of the full check of `after_step`; 0 counts as 1.
    pub fn full_every(mut self, full_every: u32) -> Checker {
        self.full_every = full_every;
        self
    }

    /// A request reached the machine; see `Model::on_send`.
    pub fn on_request(
        &mut self,
        conn: u64,
        req_id: u32,
        op: &Op,
        now: Time,
        phase: Phase,
        bad: bool,
    ) {
        let req_no = self.next_req_no;
        self.next_req_no += 1;
        // `req_id` never repeats on a connection; if it does, the older request is lost.
        if let Some(old) = self.pending.insert((conn, req_id), req_no) {
            self.model.on_no_reply(old);
        }
        self.closed.remove(&conn);
        self.open.insert(conn);
        self.model.on_send(req_no, op, now, phase, bad);
    }

    /// The machine emitted a `Reply`. A reply on a closed connection is
    /// ignored; any other reply that matches no waiting request is INV-22.
    pub fn on_reply(
        &mut self,
        conn: u64,
        req_id: u32,
        resp: &Response,
        now: Time,
    ) -> Result<(), Violation> {
        if let Some(req_no) = self.pending.remove(&(conn, req_id)) {
            return self.model.on_reply(req_no, resp, now);
        }
        if self.closed.contains(&conn) {
            return Ok(());
        }
        Err(Violation {
            inv: INV_22,
            detail: format!(
                "reply {resp:?} on conn {conn} req_id {req_id}: no such request is waiting on an open connection"
            ),
        })
    }

    /// The connection closed: its requests without reply will get none.
    pub fn on_conn_closed(&mut self, conn: u64) {
        let lost: Vec<(u64, u32)> = self
            .pending
            .range((conn, 0)..=(conn, u32::MAX))
            .map(|(&k, _)| k)
            .collect();
        for k in lost {
            if let Some(req_no) = self.pending.remove(&k) {
                self.model.on_no_reply(req_no);
            }
        }
        self.open.remove(&conn);
        self.closed.insert(conn);
    }

    /// Crash: every connection is closed, then `Model::on_crash`.
    pub fn on_crash(&mut self) {
        self.close_all();
        self.model.on_crash();
    }

    pub(crate) fn on_warm_crash(&mut self) {
        self.close_all();
        self.model.on_warm_crash();
    }

    /// Clean shutdown and reopen: every connection is closed, then `Model::on_clean_restart`.
    pub fn on_clean_restart(&mut self) {
        self.close_all();
        self.model.on_clean_restart();
    }

    /// See `Model::observe_after_restart`.
    pub fn observe_after_restart(
        &mut self,
        class: Class,
        key: &[u8],
        resp: &Response,
        now: Time,
    ) -> Result<(), Violation> {
        self.model.observe_after_restart(class, key, resp, now)
    }

    /// Requests on open connections still waiting for a reply, as (`conn`, `req_id`), sorted.
    pub fn unanswered(&self) -> Vec<(u64, u32)> {
        self.pending.keys().copied().collect()
    }

    /// Counts a step. Every `full_every` steps runs
    /// [`Checker::check_now`]; at the other multiples of `check_every` calls
    /// `m.check_quick(disk)`, unless the machine is `Booting` or `Stopped`.
    pub fn after_step(&mut self, m: &dyn Machine, disk: &dyn DiskView) -> Result<(), Violation> {
        self.steps += 1;
        if self.steps.is_multiple_of(u64::from(self.full_every.max(1))) {
            return self.check_now(m, disk);
        }
        if !self
            .steps
            .is_multiple_of(u64::from(self.check_every.max(1)))
            || !checkable(m)
        {
            return Ok(());
        }
        structural(m.check_quick(disk))
    }

    /// Calls `m.check_invariants(disk)` now, unless the machine is `Booting` or `Stopped`.
    pub fn check_now(&mut self, m: &dyn Machine, disk: &dyn DiskView) -> Result<(), Violation> {
        if !checkable(m) {
            return Ok(());
        }
        structural(m.check_invariants(disk))
    }

    fn close_all(&mut self) {
        for (_, req_no) in std::mem::take(&mut self.pending) {
            self.model.on_no_reply(req_no);
        }
        self.closed.append(&mut self.open);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use emberkv_core::api::{Action, Event};
    use Class::{Cache, Durable};

    use super::*;
    use crate::model::ModelConfig;

    const T: Time = Time {
        mono_ns: 0,
        wall_s: 1_000,
    };
    const K1: &[u8] = b"k1";

    fn value(seq: u64) -> Vec<u8> {
        let mut v = seq.to_le_bytes().to_vec();
        v.extend_from_slice(b"payload!");
        v
    }

    fn put_op(class: Class, seq: u64) -> Op {
        Op::Put {
            class,
            key: K1.to_vec(),
            value: value(seq),
            ttl_s: 0,
        }
    }

    fn get_op(class: Class) -> Op {
        Op::Get {
            class,
            key: K1.to_vec(),
        }
    }

    fn inv(r: Result<(), Violation>) -> &'static str {
        match r {
            Ok(()) => "ok",
            Err(v) => v.inv,
        }
    }

    fn checker(check_every: u32) -> Checker {
        Checker::new(Model::new(ModelConfig::default()), check_every)
    }

    fn send(c: &mut Checker, conn: u64, req_id: u32, op: Op) {
        c.on_request(conn, req_id, &op, T, Phase::Ready, false);
    }

    /// A machine that counts `check_invariants` calls and returns a set result.
    struct Fake {
        phase: Cell<Phase>,
        calls: Cell<u32>,
        result: Result<(), String>,
    }

    impl Fake {
        fn new(result: Result<(), String>) -> Fake {
            Fake {
                phase: Cell::new(Phase::Ready),
                calls: Cell::new(0),
                result,
            }
        }
    }

    impl Machine for Fake {
        fn handle(&mut self, _now: Time, _ev: Event, _out: &mut Vec<Action>) {}
        fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}
        fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
            self.calls.set(self.calls.get() + 1);
            self.result.clone()
        }
        fn phase(&self) -> Phase {
            self.phase.get()
        }
    }

    /// A machine with its own `check_quick`: counts (quick, full) calls.
    struct TwoLevels {
        phase: Cell<Phase>,
        quick: Cell<u32>,
        full: Cell<u32>,
        quick_result: Result<(), String>,
    }

    impl Machine for TwoLevels {
        fn handle(&mut self, _now: Time, _ev: Event, _out: &mut Vec<Action>) {}
        fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {}
        fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
            self.full.set(self.full.get() + 1);
            Ok(())
        }
        fn check_quick(&self, _disk: &dyn DiskView) -> Result<(), String> {
            self.quick.set(self.quick.get() + 1);
            self.quick_result.clone()
        }
        fn phase(&self) -> Phase {
            self.phase.get()
        }
    }

    impl TwoLevels {
        fn new(quick_result: Result<(), String>) -> TwoLevels {
            TwoLevels {
                phase: Cell::new(Phase::Ready),
                quick: Cell::new(0),
                full: Cell::new(0),
                quick_result,
            }
        }

        fn calls(&self) -> (u32, u32) {
            (self.quick.get(), self.full.get())
        }
    }

    struct NoDisk;

    impl DiskView for NoDisk {
        fn read_at(&self, _offset: u64, len: usize) -> Vec<u8> {
            vec![0; len]
        }
        fn is_stable(&self, _offset: u64, _len: usize) -> bool {
            true
        }
    }

    // 19. check_invariants runs exactly once per check_every steps, never while Booting.
    #[test]
    fn after_step_checks_every_n_steps() {
        let m = Fake::new(Ok(()));
        let mut c = checker(4);
        for step in 1..=12u32 {
            assert_eq!(c.after_step(&m, &NoDisk), Ok(()));
            assert_eq!(m.calls.get(), step / 4, "step {step}");
        }
        // 6 + 5 steps, so that the counts below tell whether they were counted.
        m.phase.set(Phase::Booting);
        for _ in 0..6 {
            assert_eq!(c.after_step(&m, &NoDisk), Ok(()));
        }
        assert_eq!(m.calls.get(), 3);
        m.phase.set(Phase::Stopped);
        for _ in 0..5 {
            assert_eq!(c.after_step(&m, &NoDisk), Ok(()));
        }
        assert_eq!(m.calls.get(), 3);
        // Draining is checked; the step count kept running meanwhile.
        // That was step 23, so the next one is due.
        m.phase.set(Phase::Draining);
        assert_eq!(c.after_step(&m, &NoDisk), Ok(()));
        assert_eq!(m.calls.get(), 4);
    }

    // 19. With its own check_quick: 8192 steps at check_every = 64 make 126
    // quick checks and 2 full ones; neither runs while Booting.
    #[test]
    fn quick_and_full_checks_alternate() {
        assert_eq!(CHECK_FULL_EVERY, 4096);
        let m = TwoLevels::new(Ok(()));
        let mut c = checker(CHECK_EVERY);
        for _ in 1..CHECK_FULL_EVERY {
            assert_eq!(c.after_step(&m, &NoDisk), Ok(()));
        }
        assert_eq!(m.calls(), (63, 0));
        assert_eq!(c.after_step(&m, &NoDisk), Ok(()));
        assert_eq!(m.calls(), (63, 1));
        for _ in 0..CHECK_FULL_EVERY {
            assert_eq!(c.after_step(&m, &NoDisk), Ok(()));
        }
        assert_eq!(m.calls(), (126, 2));
        // check_now is always the full check.
        assert_eq!(c.check_now(&m, &NoDisk), Ok(()));
        assert_eq!(m.calls(), (126, 3));
        for phase in [Phase::Booting, Phase::Stopped] {
            m.phase.set(phase);
            for _ in 0..CHECK_FULL_EVERY {
                assert_eq!(c.after_step(&m, &NoDisk), Ok(()));
            }
        }
        assert_eq!(m.calls(), (126, 3));
        // The full check comes at its step even when check_every does not divide it.
        let m = TwoLevels::new(Ok(()));
        let mut c = checker(1000);
        for _ in 0..CHECK_FULL_EVERY {
            assert_eq!(c.after_step(&m, &NoDisk), Ok(()));
        }
        assert_eq!(m.calls(), (4, 1));
        // An error of check_quick is a Violation with its id.
        let m = TwoLevels::new(Err("INV-7: x".to_string()));
        assert_eq!(inv(checker(1).after_step(&m, &NoDisk)), "INV-7");
    }

    #[test]
    fn default_period_is_64() {
        assert_eq!(CHECK_EVERY, 64);
        let m = Fake::new(Ok(()));
        let mut c = checker(CHECK_EVERY);
        for _ in 1..CHECK_EVERY {
            assert_eq!(c.after_step(&m, &NoDisk), Ok(()));
        }
        assert_eq!(m.calls.get(), 0);
        assert_eq!(c.after_step(&m, &NoDisk), Ok(()));
        assert_eq!(m.calls.get(), 1);
    }

    #[test]
    fn check_now_runs_at_once_except_booting_or_stopped() {
        let m = Fake::new(Ok(()));
        let mut c = checker(CHECK_EVERY);
        assert_eq!(c.check_now(&m, &NoDisk), Ok(()));
        assert_eq!(m.calls.get(), 1);
        m.phase.set(Phase::Draining);
        assert_eq!(c.check_now(&m, &NoDisk), Ok(()));
        assert_eq!(m.calls.get(), 2);
        for phase in [Phase::Booting, Phase::Stopped] {
            m.phase.set(phase);
            assert_eq!(c.check_now(&m, &NoDisk), Ok(()));
        }
        assert_eq!(m.calls.get(), 2);
    }

    // 19. Err("INV-7: x") becomes a Violation with inv == "INV-7".
    #[test]
    fn machine_error_becomes_violation() {
        let cases = [
            ("INV-7: x", "INV-7"),
            ("INV-1: a", "INV-1"),
            ("INV-10: y", "INV-10"),
            ("INV-24: z", "INV-24"),
            ("INV-25: z", "INV-?"),
            ("INV-0: z", "INV-?"),
            ("INV-07: z", "INV-?"),
            ("broken", "INV-?"),
            ("", "INV-?"),
            ("xINV-7: x", "INV-?"),
        ];
        for (msg, want) in cases {
            let m = Fake::new(Err(msg.to_string()));
            let mut c = checker(1);
            let got = c.check_now(&m, &NoDisk);
            assert_eq!(
                got,
                Err(Violation {
                    inv: want,
                    detail: msg.to_string()
                }),
                "{msg}"
            );
            assert_eq!(inv(c.after_step(&m, &NoDisk)), want, "{msg}");
        }
    }

    #[test]
    fn invariant_table_has_the_24_ids() {
        let want: Vec<String> = (1..=24).map(|n| format!("INV-{n}")).collect();
        assert_eq!(INV_IDS.to_vec(), want);
    }

    // 20. A reply for a (conn, req_id) never sent: INV-22. After on_conn_closed,
    // the connection's unanswered requests leave `unanswered`.
    #[test]
    fn reply_matching_and_closed_connections() {
        let mut c = checker(CHECK_EVERY);
        assert_eq!(inv(c.on_reply(1, 1, &Response::Ok, T)), "INV-22");

        send(&mut c, 1, 1, put_op(Durable, 1));
        send(&mut c, 1, 2, get_op(Cache));
        send(&mut c, 2, 1, get_op(Durable));
        send(&mut c, 3, 7, Op::Stats);
        assert_eq!(c.unanswered(), vec![(1, 1), (1, 2), (2, 1), (3, 7)]);

        // Same req_id on another connection, unknown req_id on a known one.
        assert_eq!(inv(c.on_reply(2, 2, &Response::NotFound, T)), "INV-22");
        assert_eq!(inv(c.on_reply(4, 1, &Response::NotFound, T)), "INV-22");

        assert_eq!(c.on_reply(1, 2, &Response::NotFound, T), Ok(()));
        assert_eq!(inv(c.on_reply(1, 2, &Response::NotFound, T)), "INV-22");
        assert_eq!(c.unanswered(), vec![(1, 1), (2, 1), (3, 7)]);

        c.on_conn_closed(1);
        assert_eq!(c.unanswered(), vec![(2, 1), (3, 7)]);
        // Replies for a closed connection are ignored, even repeated ones.
        assert_eq!(c.on_reply(1, 1, &Response::Ok, T), Ok(()));
        assert_eq!(c.on_reply(1, 1, &Response::Ok, T), Ok(()));
        assert_eq!(c.on_reply(1, 9, &Response::Ok, T), Ok(()));

        // The model was told: the PUT is now unknown, so either state may show.
        assert_eq!(c.on_reply(2, 1, &Response::NotFound, T), Ok(()));
        send(&mut c, 2, 2, get_op(Durable));
        assert_eq!(
            inv(c.on_reply(2, 2, &Response::Value(value(1)), T)),
            "INV-6"
        );
        assert_eq!(c.on_reply(3, 7, &Response::Stats(String::new()), T), Ok(()));
        assert!(c.unanswered().is_empty());
    }

    // Replies go to the model with the right request: a model violation surfaces.
    #[test]
    fn replies_reach_the_model() {
        let mut c = checker(CHECK_EVERY);
        send(&mut c, 5, 1, put_op(Durable, 1));
        send(&mut c, 6, 1, put_op(Durable, 2));
        assert_eq!(c.on_reply(6, 1, &Response::ErrFull, T), Ok(()));
        assert_eq!(c.on_reply(5, 1, &Response::Ok, T), Ok(()));
        send(&mut c, 5, 2, get_op(Durable));
        assert_eq!(
            inv(c.on_reply(5, 2, &Response::Value(value(2)), T)),
            "INV-6"
        );
        send(&mut c, 5, 3, get_op(Durable));
        assert_eq!(c.on_reply(5, 3, &Response::Value(value(1)), T), Ok(()));
        // Phase and bad flags reach the model.
        c.on_request(7, 1, &get_op(Durable), T, Phase::Booting, false);
        assert_eq!(c.on_reply(7, 1, &Response::ErrNotReady, T), Ok(()));
        c.on_request(7, 2, &get_op(Durable), T, Phase::Ready, true);
        assert_eq!(c.on_reply(7, 2, &Response::ErrWrongShard, T), Ok(()));
        c.on_request(7, 3, &get_op(Durable), T, Phase::Ready, false);
        assert_eq!(inv(c.on_reply(7, 3, &Response::ErrBadRequest, T)), "INV-23");
    }

    // A crash closes every connection and reaches the model.
    #[test]
    fn crash_closes_everything() {
        let mut c = checker(CHECK_EVERY);
        send(&mut c, 1, 1, put_op(Cache, 1));
        assert_eq!(c.on_reply(1, 1, &Response::Ok, T), Ok(()));
        send(&mut c, 1, 2, put_op(Durable, 2));
        send(&mut c, 2, 1, get_op(Durable));
        c.on_crash();
        assert!(c.unanswered().is_empty());
        assert_eq!(c.on_reply(1, 2, &Response::Ok, T), Ok(()));
        assert_eq!(c.on_reply(2, 1, &Response::NotFound, T), Ok(()));
        // Model rules of section 6.2.
        assert_eq!(
            inv(c.observe_after_restart(Cache, K1, &Response::Value(value(1)), T)),
            "INV-4"
        );
        assert_eq!(
            c.observe_after_restart(Durable, K1, &Response::Value(value(2)), T),
            Ok(())
        );
        // New connections work as usual.
        send(&mut c, 3, 1, get_op(Durable));
        assert_eq!(c.unanswered(), vec![(3, 1)]);
        assert_eq!(c.on_reply(3, 1, &Response::Value(value(2)), T), Ok(()));
        assert_eq!(
            inv(c.on_reply(3, 1, &Response::Value(value(2)), T)),
            "INV-22"
        );
    }

    // A connection that sends again after being closed is open again: double
    // replies on it are caught.
    #[test]
    fn reused_connection_is_open_again() {
        let mut c = checker(CHECK_EVERY);
        send(&mut c, 1, 1, get_op(Durable));
        c.on_conn_closed(1);
        send(&mut c, 1, 2, get_op(Durable));
        assert_eq!(c.on_reply(1, 2, &Response::NotFound, T), Ok(()));
        assert_eq!(inv(c.on_reply(1, 2, &Response::NotFound, T)), "INV-22");
    }

    #[test]
    fn clean_restart_closes_everything() {
        let mut c = checker(CHECK_EVERY);
        send(&mut c, 1, 1, put_op(Cache, 1));
        assert_eq!(c.on_reply(1, 1, &Response::Ok, T), Ok(()));
        send(&mut c, 1, 2, put_op(Durable, 2));
        c.on_clean_restart();
        assert!(c.unanswered().is_empty());
        assert_eq!(c.on_reply(1, 2, &Response::Ok, T), Ok(()));
        // Model rules of section 6.3: the cache value may stay.
        assert_eq!(
            c.observe_after_restart(Cache, K1, &Response::Value(value(1)), T),
            Ok(())
        );
        assert_eq!(
            c.observe_after_restart(Durable, K1, &Response::NotFound, T),
            Ok(())
        );
    }
}
