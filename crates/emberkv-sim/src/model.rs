//! Reference model of the store (`docs/sim.md` section 6).
//!
//! The shard applies the commands on one key in arrival order, so the model
//! keeps, per (class, key), the writes in arrival order. Each write is sent,
//! confirmed or unknown. A GET reply is judged against the candidate set of
//! section 6.1 with the ordered table of that section; error codes and writes
//! without reply follow section 6.7; the observation after a restart follows
//! section 6.2 (crash) or 6.3 (clean shutdown).

use std::collections::BTreeMap;

use emberkv_core::api::{Op, Phase, Response};
use emberkv_core::consts::{KEY_MAX, KEY_MIN, VAL_MAX};
use emberkv_core::types::{Class, Time};
use emberkv_hash::crc32c;

/// Every invariant id of `docs/invariants.md`, in order.
pub(crate) const INV_IDS: [&str; 24] = [
    "INV-1", "INV-2", "INV-3", "INV-4", "INV-5", "INV-6", "INV-7", "INV-8", "INV-9", "INV-10",
    "INV-11", "INV-12", "INV-13", "INV-14", "INV-15", "INV-16", "INV-17", "INV-18", "INV-19",
    "INV-20", "INV-21", "INV-22", "INV-23", "INV-24",
];
const INV_1: &str = INV_IDS[0];
const INV_2: &str = INV_IDS[1];
const INV_3: &str = INV_IDS[2];
const INV_4: &str = INV_IDS[3];
const INV_5: &str = INV_IDS[4];
const INV_6: &str = INV_IDS[5];
pub(crate) const INV_22: &str = INV_IDS[21];
const INV_23: &str = INV_IDS[22];

/// Leading bytes of a workload value that carry the sequence number of its PUT,
/// little-endian (`docs/sim.md` section 5).
pub(crate) const SIG_LEN: usize = 8;

/// `ttl_s` value meaning "never expires".
const TTL_NONE: u32 = 0;

/// The sequence number a value is signed with, if it is long enough to carry one.
pub(crate) fn signature(value: &[u8]) -> Option<u64> {
    let head: [u8; SIG_LEN] = value.get(..SIG_LEN)?.try_into().ok()?;
    Some(u64::from_le_bytes(head))
}

/// Scenario facts the model records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModelConfig {
    /// The scenario injects read faults. No rule depends on it: `ERR_CORRUPT`
    /// is always a violation (`docs/sim.md` section 6.7).
    pub read_faults: bool,
    /// The live data fits in RAM (`keep-live`, D-43): a cache NOT_FOUND needs
    /// a reason, as a durable one does.
    pub cache_lossless: bool,
}

/// A broken rule: the invariant id (for example `"INV-3"`) and what was seen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// Invariant id, or `INV-?` for a structural error without a known id.
    pub inv: &'static str,
    /// What was seen.
    pub detail: String,
}

fn violation(inv: &'static str, detail: String) -> Violation {
    Violation { inv, detail }
}

/// Printable form of a key for violation details.
fn show(key: &[u8]) -> String {
    key.escape_ascii().to_string()
}

/// State of a write (`docs/sim.md` section 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteState {
    /// Reached the machine, no reply yet.
    Sent,
    /// Got `OK`, or was settled by an observation.
    Confirmed,
    /// Will never get a reply: crash or closed connection.
    Unknown,
}

/// What a write leaves behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Effect {
    /// A value that expires at `deadline` (`None`: never).
    Put {
        deadline: Option<u32>,
    },
    Delete,
}

/// One write in the list of a key.
#[derive(Debug, Clone)]
struct Write {
    /// Arrival rank; increasing along the list.
    order: u64,
    effect: Effect,
    state: WriteState,
    /// A GET observation that only this write explains (its value, or a
    /// NOT_FOUND nothing else explains) came while it was still waiting for its
    /// reply: an error reply afterwards is a contradiction (`mark_if_proven`).
    seen: bool,
}

impl Write {
    fn new(order: u64, effect: Effect) -> Write {
        Write {
            order,
            effect,
            state: WriteState::Sent,
            seen: false,
        }
    }
}

impl Write {
    /// The result of this write reads `NOT_FOUND` at `wall_s`: a DELETE, or an expired PUT.
    fn reads_not_found(&self, wall_s: u32) -> bool {
        match self.effect {
            Effect::Delete => true,
            Effect::Put { deadline } => expired(deadline, wall_s),
        }
    }
}

/// A record is expired once its deadline is not greater than the wall clock
/// of the reply (`docs/sim.md` section 6).
fn expired(deadline: Option<u32>, wall_s: u32) -> bool {
    deadline.is_some_and(|d| d <= wall_s)
}

/// Every PUT ever sent, found by the signature of its value.
#[derive(Debug, Clone)]
struct PutRec {
    order: u64,
    req_no: u64,
    class: Class,
    key: Vec<u8>,
    /// Length and CRC32C of the value. The value itself is not kept: a long
    /// seed writes hundreds of MB.
    value_len: usize,
    value_crc: u32,
    deadline: Option<u32>,
    /// Number of cold crashes before this PUT arrived.
    epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Get,
    Put,
    Delete,
    Stats,
}

/// A request waiting for its reply.
#[derive(Debug, Clone)]
struct Request {
    order: u64,
    kind: Kind,
    /// Class and key of GET, PUT, DELETE; unused for STATS.
    class: Class,
    key: Vec<u8>,
    /// `Machine::phase()` read just before the request went in.
    phase: Phase,
    /// The workload sent it wrong on purpose.
    bad: bool,
    /// For a request sent wrong on purpose: the error codes its defects call for.
    defects: Vec<Response>,
}

/// Which section judges `observe_after_restart`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Restart {
    /// Section 6.2: the last restart was a crash.
    Crash,
    /// Section 6.2: the stable disk after a crash permits a warm start.
    WarmCrash,
    /// Section 6.3: the last restart was a clean shutdown (also before any restart).
    Clean,
}

/// Context of a GET reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum When {
    /// A GET of the workload, with its arrival rank.
    Running { get_order: u64 },
    /// The observation after a restart.
    Observe(Restart),
}

/// Which writes a reply may show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// The candidate set of section 6.1.
    Candidates,
    /// The latest write `W` (cache class after a clean shutdown, section 6.3).
    /// A PUT without a reply may have been refused (section 6.7), so the write
    /// before it stays a candidate as well.
    Latest,
}

/// How the table of section 6.1 is applied.
#[derive(Debug, Clone, Copy)]
struct Rule {
    /// The GET arrived after the writes ranked below this.
    before: u64,
    scope: Scope,
    /// Id for a state older than every candidate.
    stale: &'static str,
    /// A cache NOT_FOUND settles the key: on the latest candidate that reads
    /// NOT_FOUND, otherwise as absent. False during the run, where the cache
    /// class may lose any record (section 6.7); true after a clean shutdown.
    cache_not_found_settles: bool,
}

impl Rule {
    fn new(before: u64, scope: Scope, stale: &'static str, cache_not_found_settles: bool) -> Rule {
        Rule {
            before,
            scope,
            stale,
            cache_not_found_settles,
        }
    }
}

/// The candidate set inside the list of a key: the writes at `lo..end`, plus
/// "no write yet" when `none`. `end` is the number of writes that arrived
/// before the GET.
#[derive(Debug, Clone, Copy)]
struct Cands {
    lo: usize,
    end: usize,
    none: bool,
}

fn candidates(list: &[Write], before: u64, scope: Scope) -> Cands {
    let end = list.partition_point(|w| w.order < before);
    let Some(last) = end.checked_sub(1) else {
        return Cands {
            lo: 0,
            end,
            none: true,
        };
    };
    // W, then, with the full scope, the unknown writes right before it when W
    // is unknown.
    if scope == Scope::Latest {
        let mut lo = last;
        // Only a PUT can be refused; a cache DELETE without a reply took effect.
        while list[lo].state == WriteState::Unknown && matches!(list[lo].effect, Effect::Put { .. })
        {
            match lo.checked_sub(1) {
                Some(before) => lo = before,
                None => {
                    return Cands {
                        lo,
                        end,
                        none: true,
                    }
                }
            }
        }
        return Cands {
            lo,
            end,
            none: false,
        };
    }
    let mut lo = last;
    if scope == Scope::Candidates && list[last].state == WriteState::Unknown {
        while lo > 0 && list[lo - 1].state == WriteState::Unknown {
            lo -= 1;
        }
        // The write right before the chain, or "no write yet".
        match lo.checked_sub(1) {
            Some(before_chain) => lo = before_chain,
            None => {
                return Cands {
                    lo,
                    end,
                    none: true,
                }
            }
        }
    }
    Cands {
        lo,
        end,
        none: false,
    }
}

/// Settles on an observation (`docs/sim.md` section 6.7): the matching
/// candidate (`None`: "no write yet") becomes confirmed, and the unknown writes
/// after it in the candidate set leave the list. A matched write that is still
/// waiting for its reply is confirmed too: a durable write holds its key lock
/// until it is answered (`docs/architecture.md` section 6.3), so a GET can only
/// see it once it is committed. If its reply later carries an error code it
/// still leaves the list (section 6.7, first rule), and when a GET could only
/// be explained by it that reply is reported as INV-6 (`mark_if_proven`).
fn settle(list: &mut Vec<Write>, c: Cands, matched: Option<usize>) {
    let first_dropped = match matched {
        Some(m) => {
            if let Some(w) = list.get_mut(m) {
                w.state = WriteState::Confirmed;
            }
            m + 1
        }
        None => c.lo,
    };
    let end = c.end.min(list.len());
    let mut i = end;
    while i > first_dropped {
        i -= 1;
        if list[i].state == WriteState::Unknown {
            list.remove(i);
        }
    }
}

/// An observation matched write `m`. If nothing but the effect of `m` explains
/// it, mark `m` seen: should `m` still be waiting for its reply, an error reply
/// afterwards is INV-6 (`Model::on_reply`). A write that is no longer waiting
/// gets no reply, so its mark is never read; marking it anyway also covers a
/// waiting write that an earlier GET already confirmed (`settle`). A value is
/// explained only by its own PUT. A NOT_FOUND is explained otherwise when,
/// with `m` taken out, the candidate set still holds "no write yet" or a
/// write that reads NOT_FOUND at `wall_s`.
///
/// The other writes still waiting count as having taken effect. With two
/// writes waiting on one key a mark can therefore be too strict (both refused
/// may explain the GET as well) or missing (only the pair explains it). A
/// correct machine never shows either: a durable write holds its key lock
/// until it is answered (`docs/architecture.md` section 6.3).
fn mark_if_proven(list: &mut [Write], m: usize, rule: Rule, wall_s: u32, by_value: bool) {
    if m >= list.len() {
        return;
    }
    let proven = by_value || {
        let rest: Vec<Write> = list
            .iter()
            .enumerate()
            .filter(|&(j, _)| j != m)
            .map(|(_, w)| w.clone())
            .collect();
        let c = candidates(&rest, rule.before, rule.scope);
        !(c.none || (c.lo..c.end).any(|j| rest[j].reads_not_found(wall_s)))
    };
    if proven {
        list[m].seen = true;
    }
}

fn find(list: &[Write], order: u64) -> Option<usize> {
    list.binary_search_by_key(&order, |w| w.order).ok()
}

/// The only reply a request sent in `phase` may get, whatever the request
/// (`docs/architecture.md` sections 4.2 and 13.3): `None` when `Ready`.
fn phase_reply(phase: Phase) -> Option<Response> {
    match phase {
        Phase::Booting => Some(Response::ErrNotReady),
        Phase::Draining | Phase::Stopped => Some(Response::ErrShuttingDown),
        Phase::Ready => None,
    }
}

/// The error codes the defects of a request sent wrong on purpose call for,
/// with lengths checked before the shard (`docs/architecture.md` sections 9
/// and 18, `docs/protocol.md` section 3). The workload sends three defects
/// (`docs/sim.md` section 5): an empty key (`ERR_BAD_REQUEST`), a key or value
/// over its limit (`ERR_TOO_LARGE`), and a key of another shard
/// (`ERR_WRONG_SHARD`). The model has no shard map, so a request with neither
/// length defect is the wrong-shard one.
fn defect_replies(op: &Op) -> Vec<Response> {
    let (key, val_len) = match op {
        Op::Get { key, .. } | Op::Delete { key, .. } => (key, 0),
        Op::Put { key, value, .. } => (key, value.len()),
        // No key that could be wrong: a STATS sent wrong can only be malformed.
        Op::Stats => return vec![Response::ErrBadRequest],
    };
    let mut codes = Vec::new();
    if key.len() < KEY_MIN {
        codes.push(Response::ErrBadRequest);
    }
    if key.len() > KEY_MAX || val_len > VAL_MAX {
        codes.push(Response::ErrTooLarge);
    }
    if codes.is_empty() {
        codes.push(Response::ErrWrongShard);
    }
    codes
}

/// Whether an error code is allowed for a request sent right while `Ready`
/// (`docs/sim.md` section 6.7); `None` when `resp` is not an error code.
fn error_allowed(req: &Request, resp: &Response) -> Option<bool> {
    let allowed = match resp {
        Response::ErrNotReady | Response::ErrShuttingDown => false,
        Response::ErrFull => match req.kind {
            Kind::Put => true,
            Kind::Delete => req.class == Class::Durable,
            Kind::Get | Kind::Stats => false,
        },
        // Only for a request sent wrong on purpose, which is judged before this.
        Response::ErrBadRequest | Response::ErrTooLarge | Response::ErrWrongShard => false,
        Response::ErrCorrupt => false,
        Response::Ok | Response::Value(_) | Response::NotFound | Response::Stats(_) => return None,
    };
    Some(allowed)
}

/// The reference model.
#[derive(Debug, Clone)]
pub struct Model {
    cfg: ModelConfig,
    /// Arrival rank of the next request.
    next_order: u64,
    /// Number of cold crashes so far.
    crashes: u64,
    restart: Restart,
    /// Requests waiting for a reply, by `req_no`.
    pending: BTreeMap<u64, Request>,
    /// Writes of each (class code, key), in arrival order. A write that left
    /// its list (error code, or dropped by settling) never takes effect.
    writes: BTreeMap<(u8, Vec<u8>), Vec<Write>>,
    /// Every PUT, by the signature of its value.
    puts: BTreeMap<u64, PutRec>,
}

impl Model {
    pub fn new(cfg: ModelConfig) -> Model {
        Model {
            cfg,
            next_order: 0,
            crashes: 0,
            restart: Restart::Clean,
            pending: BTreeMap::new(),
            writes: BTreeMap::new(),
            puts: BTreeMap::new(),
        }
    }

    /// A request reached the machine. Calls come in arrival order. `now` is the
    /// arrival time (start of a TTL), `phase` is `Machine::phase()` read just
    /// before the request went in, `bad` marks a command sent wrong on purpose.
    pub fn on_send(&mut self, req_no: u64, op: &Op, now: Time, phase: Phase, bad: bool) {
        let order = self.next_order;
        self.next_order += 1;
        // A write that must be refused (sent outside `Ready`, or sent wrong on
        // purpose) has no effect whatever happens next: it never joins the
        // list of its key. Its PUT is still registered, so a GET that returns
        // its value is told apart from a foreign value (INV-6, not INV-2).
        let takes_effect = phase == Phase::Ready && !bad;
        let (kind, class, key) = match op {
            Op::Get { class, key } => (Kind::Get, *class, key.clone()),
            Op::Put {
                class,
                key,
                value,
                ttl_s,
            } => {
                let deadline = (*ttl_s != TTL_NONE).then(|| now.wall_s.saturating_add(*ttl_s));
                if takes_effect {
                    self.list_mut(*class, key)
                        .push(Write::new(order, Effect::Put { deadline }));
                }
                if let Some(sig) = signature(value) {
                    self.puts.insert(
                        sig,
                        PutRec {
                            order,
                            req_no,
                            class: *class,
                            key: key.clone(),
                            value_len: value.len(),
                            value_crc: crc32c(value),
                            deadline,
                            epoch: self.crashes,
                        },
                    );
                }
                (Kind::Put, *class, key.clone())
            }
            Op::Delete { class, key } => {
                if takes_effect {
                    self.list_mut(*class, key)
                        .push(Write::new(order, Effect::Delete));
                }
                (Kind::Delete, *class, key.clone())
            }
            Op::Stats => (Kind::Stats, Class::Cache, Vec::new()),
        };
        let req = Request {
            order,
            kind,
            class,
            key,
            phase,
            bad,
            defects: if bad { defect_replies(op) } else { Vec::new() },
        };
        // `req_no` is unique by contract; a reused one makes the older request lost.
        if let Some(old) = self.pending.insert(req_no, req) {
            self.forget(&old);
        }
    }

    /// The machine replied to `req_no`; `now` is when the `Reply` was emitted.
    pub fn on_reply(&mut self, req_no: u64, resp: &Response, now: Time) -> Result<(), Violation> {
        let Some(req) = self.pending.remove(&req_no) else {
            return Err(violation(
                INV_22,
                format!("reply {resp:?} to request {req_no}, which is not waiting for one"),
            ));
        };
        // A write that gets anything but OK has no effect (section 6.7). A
        // write that had to be refused never joined its list (`on_send`).
        let is_write = matches!(req.kind, Kind::Put | Kind::Delete);
        let seen = is_write && self.write_mut(&req).is_some_and(|w| w.seen);
        if is_write && *resp != Response::Ok {
            self.drop_write(&req);
        }
        let not_allowed = |why: &str| {
            let mut detail = format!(
                "{resp:?} not allowed for request {req_no} ({:?} {:?} {}, phase {:?}, bad {}): {why}",
                req.kind,
                req.class,
                show(&req.key),
                req.phase,
                req.bad
            );
            if *resp == Response::ErrCorrupt {
                detail.push_str(&format!(
                    "; ERR_CORRUPT is never valid (read_faults {})",
                    self.cfg.read_faults
                ));
            }
            violation(INV_23, detail)
        };
        // Outside `Ready` a new request gets the error of the phase and nothing
        // else, even one sent wrong on purpose (architecture.md 4.2, 13.3).
        if let Some(required) = phase_reply(req.phase) {
            if *resp == required {
                return Ok(());
            }
            return Err(not_allowed(&format!("the phase requires {required:?}")));
        }
        // A request sent wrong on purpose gets the error code of its defect,
        // never a success (sim.md 6.7; architecture.md 9, 18).
        if req.bad {
            if req.defects.contains(resp) {
                return Ok(());
            }
            return Err(not_allowed(&format!(
                "a request sent wrong on purpose must get one of {:?}",
                req.defects
            )));
        }
        if let Some(allowed) = error_allowed(&req, resp) {
            if !allowed {
                return Err(not_allowed("error code outside its allowed case"));
            }
            // A GET already showed an effect only this write explains, and the
            // write now turns out to have none: the effect of a write that got
            // an error code was shown (section 6.7, INV-6).
            if seen {
                return Err(violation(
                    INV_6,
                    format!(
                        "{resp:?} for write request {req_no} on {:?} {}, whose effect a GET already showed",
                        req.class,
                        show(&req.key)
                    ),
                ));
            }
            return Ok(());
        }
        match (req.kind, resp) {
            (Kind::Put | Kind::Delete, Response::Ok) => {
                if let Some(w) = self.write_mut(&req) {
                    w.state = WriteState::Confirmed;
                }
                Ok(())
            }
            (Kind::Get, Response::Value(_) | Response::NotFound) => self.judge_get(
                req.class,
                &req.key,
                resp,
                now,
                When::Running {
                    get_order: req.order,
                },
            ),
            (Kind::Stats, Response::Stats(_)) => Ok(()),
            _ => {
                // A write here was already dropped above.
                Err(violation(
                    INV_23,
                    format!(
                        "reply {resp:?} of the wrong kind for request {req_no} ({:?} {:?} {})",
                        req.kind,
                        req.class,
                        show(&req.key)
                    ),
                ))
            }
        }
    }

    /// The connection of `req_no` closed: no reply will come. A write in
    /// flight becomes unknown.
    pub fn on_no_reply(&mut self, req_no: u64) {
        if let Some(req) = self.pending.remove(&req_no) {
            self.forget(&req);
        }
    }

    /// Crash: the cache class becomes empty, writes in flight become unknown,
    /// and no reply is awaited any more (`docs/sim.md` section 6.2).
    pub fn on_crash(&mut self) {
        self.stop_waiting();
        self.crashes += 1;
        self.writes
            .retain(|(class, _), _| *class != Class::Cache.code());
        self.restart = Restart::Crash;
    }

    /// D-36: a crash can leave a warm-start image on the stable disk.
    pub(crate) fn on_warm_crash(&mut self) {
        self.stop_waiting();
        self.restart = Restart::WarmCrash;
    }

    /// Clean shutdown and reopen: writes in flight become unknown and no reply
    /// is awaited any more (`docs/sim.md` section 6.3).
    pub fn on_clean_restart(&mut self) {
        self.stop_waiting();
        self.restart = Restart::Clean;
    }

    /// Judges the reply to the GET of every key after a restart: section 6.2
    /// if the last restart was a crash, 6.3 if it was a clean shutdown.
    pub fn observe_after_restart(
        &mut self,
        class: Class,
        key: &[u8],
        resp: &Response,
        now: Time,
    ) -> Result<(), Violation> {
        match resp {
            Response::Value(_) | Response::NotFound => {
                self.judge_get(class, key, resp, now, When::Observe(self.restart))
            }
            _ => Err(violation(
                INV_23,
                format!(
                    "observation GET {class:?} {} after restart got {resp:?}",
                    show(key)
                ),
            )),
        }
    }

    /// Requests still waiting for a reply, in `req_no` order.
    pub fn unanswered(&self) -> Vec<u64> {
        self.pending.keys().copied().collect()
    }

    fn list_mut(&mut self, class: Class, key: &[u8]) -> &mut Vec<Write> {
        self.writes.entry((class.code(), key.to_vec())).or_default()
    }

    fn write_mut(&mut self, req: &Request) -> Option<&mut Write> {
        let list = self.writes.get_mut(&(req.class.code(), req.key.clone()))?;
        let i = find(list, req.order)?;
        list.get_mut(i)
    }

    /// Takes the write of `req` out of its list: it has no effect.
    fn drop_write(&mut self, req: &Request) {
        if let Some(list) = self.writes.get_mut(&(req.class.code(), req.key.clone())) {
            if let Some(i) = find(list, req.order) {
                list.remove(i);
            }
        }
    }

    /// The reply of `req` will never come: a sent write becomes unknown.
    fn forget(&mut self, req: &Request) {
        if let Some(w) = self.write_mut(req) {
            if w.state == WriteState::Sent {
                w.state = WriteState::Unknown;
            }
        }
    }

    fn stop_waiting(&mut self) {
        self.pending.clear();
        for list in self.writes.values_mut() {
            for w in list.iter_mut() {
                if w.state == WriteState::Sent {
                    w.state = WriteState::Unknown;
                }
            }
        }
    }

    /// Judges a GET reply (`Value` or `NotFound`) on (class, key) by the rules
    /// of its context, then settles on it (section 6.7).
    fn judge_get(
        &mut self,
        class: Class,
        key: &[u8],
        resp: &Response,
        now: Time,
        when: When,
    ) -> Result<(), Violation> {
        // An observation comes after every write so far.
        let all = u64::MAX;
        match (when, class) {
            (When::Running { get_order }, _) => {
                self.judge_table(class, key, resp, now, Rule::new(get_order, Scope::Candidates, INV_3, false))
            }
            // Section 6.2: right after crash recovery every cache key reads
            // NOT_FOUND. Any value is INV-4, whatever it carries.
            (When::Observe(Restart::Crash), Class::Cache) => match resp {
                Response::Value(v) => Err(violation(
                    INV_4,
                    format!(
                        "GET Cache {} returned a value of {} bytes right after crash recovery",
                        show(key),
                        v.len()
                    ),
                )),
                _ => Ok(()),
            },
            // Section 6.2: the table of 6.1, with INV-1 for a state older than
            // every candidate.
            (When::Observe(Restart::Crash | Restart::WarmCrash), Class::Durable) => {
                self.judge_table(class, key, resp, now, Rule::new(all, Scope::Candidates, INV_1, false))
            }
            (When::Observe(Restart::WarmCrash), Class::Cache) => self
                .judge_table(class, key, resp, now, Rule::new(all, Scope::Candidates, INV_4, true))
                .map_err(|v| violation(INV_4, format!("after a warm crash ({}: {})", v.inv, v.detail))),
            // Section 6.3: exactly the state of the model, the result of a
            // candidate. Any other result is INV-1.
            (When::Observe(Restart::Clean), Class::Durable) => self
                .judge_table(class, key, resp, now, Rule::new(all, Scope::Candidates, INV_1, false))
                .map_err(|v| {
                    violation(
                        INV_1,
                        format!(
                            "after a clean shutdown the durable key differs from the model ({}: {})",
                            v.inv, v.detail
                        ),
                    )
                }),
            // Section 6.3: the latest version or NOT_FOUND; an older one is INV-3.
            (When::Observe(Restart::Clean), Class::Cache) => {
                self.judge_table(class, key, resp, now, Rule::new(all, Scope::Latest, INV_3, true))
            }
        }
    }

    /// The table of section 6.1 under `rule`. A cache NOT_FOUND is always
    /// allowed; it settles the key only when the rule says so.
    fn judge_table(
        &mut self,
        class: Class,
        key: &[u8],
        resp: &Response,
        now: Time,
        rule: Rule,
    ) -> Result<(), Violation> {
        let what = || format!("GET {class:?} {}", show(key));

        let value = match resp {
            Response::Value(v) => v,
            _ => {
                // NOT_FOUND. The cache class may lose any record: always allowed.
                let cache = class == Class::Cache && !self.cfg.cache_lossless;
                if cache && !rule.cache_not_found_settles {
                    return Ok(());
                }
                let Some(list) = self.writes.get_mut(&(class.code(), key.to_vec())) else {
                    return Ok(()); // never written: "no write yet" is the only candidate
                };
                let c = candidates(list, rule.before, rule.scope);
                let latest = (c.lo..c.end)
                    .rev()
                    .find(|&i| list[i].reads_not_found(now.wall_s));
                return match latest {
                    Some(i) => {
                        mark_if_proven(list, i, rule, now.wall_s, false);
                        settle(list, c, Some(i));
                        Ok(())
                    }
                    None if c.none => {
                        settle(list, c, None);
                        Ok(())
                    }
                    // The latest cache PUT is still live, but its record is
                    // gone after the restart (section 6.3 allows it): the key
                    // is now absent. A confirmed marker that reads NOT_FOUND
                    // stands for that, so the older versions stop being
                    // candidates until a new write.
                    None if cache => {
                        let order = self.next_order;
                        self.next_order += 1;
                        let mut absent = Write::new(order, Effect::Delete);
                        absent.state = WriteState::Confirmed;
                        list.push(absent);
                        Ok(())
                    }
                    None => Err(violation(
                        rule.stale,
                        format!(
                            "{} returned NOT_FOUND at wall_s {}, but no candidate reads NOT_FOUND",
                            what(),
                            now.wall_s
                        ),
                    )),
                };
            }
        };

        // Row 1: the PUT that carries the signature, with the very same value
        // (length and CRC32C), on the same class and key.
        let put = signature(value).and_then(|sig| self.puts.get(&sig));
        let Some(put) = put.filter(|p| {
            p.class == class
                && p.key == key
                && p.value_len == value.len()
                && p.value_crc == crc32c(value)
        }) else {
            return Err(violation(
                INV_2,
                format!(
                    "{} returned a value of {} bytes that no PUT on this key wrote (signature {:?})",
                    what(),
                    value.len(),
                    signature(value)
                ),
            ));
        };
        let of = || {
            format!(
                "{} returned the value of PUT request {}",
                what(),
                put.req_no
            )
        };
        // Row 2: a cache PUT from before the latest cold crash.
        if put.class == Class::Cache && put.epoch < self.crashes {
            return Err(violation(
                INV_4,
                format!("{}, a cache write from before the last crash", of()),
            ));
        }
        // Row 3: arrived after the GET, or left the list.
        if put.order > rule.before {
            return Err(violation(
                INV_6,
                format!("{}, which arrived after the GET", of()),
            ));
        }
        let (order, deadline) = (put.order, put.deadline);
        let list = self.writes.get_mut(&(class.code(), key.to_vec()));
        let Some((list, i)) = list.and_then(|l| find(l, order).map(|i| (l, i))) else {
            return Err(violation(
                INV_6,
                format!("{}, which has no effect (error code or dropped)", of()),
            ));
        };
        // Row 4: older than every candidate.
        let c = candidates(list, rule.before, rule.scope);
        if i < c.lo {
            return Err(violation(
                rule.stale,
                format!("{}, older than every candidate", of()),
            ));
        }
        // Row 5: expired at the time of the reply.
        if expired(deadline, now.wall_s) {
            return Err(violation(
                INV_5,
                format!("{}, expired at {deadline:?} <= wall_s {}", of(), now.wall_s),
            ));
        }
        // Row 6: a candidate. Its value proves it took effect.
        mark_if_proven(list, i, rule, now.wall_s, true);
        settle(list, c, Some(i));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emberkv_core::consts::VAL_MAX;
    use Class::{Cache, Durable};

    const K1: &[u8] = b"k1";
    const K2: &[u8] = b"k2";
    /// Default wall clock of the tests.
    const T: u32 = 1_000;
    const NS_PER_S: u64 = 1_000_000_000;

    fn at(wall_s: u32) -> Time {
        Time {
            mono_ns: u64::from(wall_s) * NS_PER_S,
            wall_s,
        }
    }

    /// A workload value: signature `seq`, then eight bytes derived from it.
    fn value(seq: u64) -> Vec<u8> {
        let mut v = seq.to_le_bytes().to_vec();
        v.extend_from_slice(&[0xA5 ^ seq as u8; 8]);
        v
    }

    fn val(seq: u64) -> Response {
        Response::Value(value(seq))
    }

    fn put_op(class: Class, key: &[u8], seq: u64, ttl_s: u32) -> Op {
        Op::Put {
            class,
            key: key.to_vec(),
            value: value(seq),
            ttl_s,
        }
    }

    fn get_op(class: Class, key: &[u8]) -> Op {
        Op::Get {
            class,
            key: key.to_vec(),
        }
    }

    fn del_op(class: Class, key: &[u8]) -> Op {
        Op::Delete {
            class,
            key: key.to_vec(),
        }
    }

    /// "ok" or the invariant id of the violation.
    fn inv(r: Result<(), Violation>) -> &'static str {
        match r {
            Ok(()) => "ok",
            Err(v) => v.inv,
        }
    }

    /// Drives a model with hand-written events; request numbers count from 1.
    struct Sim {
        m: Model,
        next: u64,
    }

    impl Sim {
        fn new() -> Sim {
            Sim::with(ModelConfig::default())
        }

        fn with(cfg: ModelConfig) -> Sim {
            Sim {
                m: Model::new(cfg),
                next: 1,
            }
        }

        fn send_full(&mut self, op: Op, wall_s: u32, phase: Phase, bad: bool) -> u64 {
            let req = self.next;
            self.next += 1;
            self.m.on_send(req, &op, at(wall_s), phase, bad);
            req
        }

        fn send(&mut self, op: Op) -> u64 {
            self.send_full(op, T, Phase::Ready, false)
        }

        fn reply_at(&mut self, req: u64, resp: Response, wall_s: u32) -> Result<(), Violation> {
            self.m.on_reply(req, &resp, at(wall_s))
        }

        fn reply(&mut self, req: u64, resp: Response) -> Result<(), Violation> {
            self.reply_at(req, resp, T)
        }

        fn put(&mut self, class: Class, key: &[u8], seq: u64) -> u64 {
            self.send(put_op(class, key, seq, 0))
        }

        fn put_ok(&mut self, class: Class, key: &[u8], seq: u64) {
            let req = self.put(class, key, seq);
            assert_eq!(self.reply(req, Response::Ok), Ok(()));
        }

        fn del(&mut self, class: Class, key: &[u8]) -> u64 {
            self.send(del_op(class, key))
        }

        fn get(&mut self, class: Class, key: &[u8], resp: Response) -> Result<(), Violation> {
            let req = self.send(get_op(class, key));
            self.reply(req, resp)
        }

        fn observe(&mut self, class: Class, key: &[u8], resp: Response) -> Result<(), Violation> {
            self.m.observe_after_restart(class, key, &resp, at(T))
        }
    }

    // 1. GET after PUT returns the value: no violation.
    #[test]
    fn get_after_put_returns_value() {
        for class in [Durable, Cache] {
            let mut s = Sim::new();
            assert_eq!(s.get(class, K1, Response::NotFound), Ok(()));
            s.put_ok(class, K1, 1);
            assert_eq!(s.get(class, K1, val(1)), Ok(()));
            assert_eq!(s.get(class, K1, val(1)), Ok(()));
        }
    }

    // A GET that arrives while the PUT is still in flight sees that PUT: the
    // shard applies writes in arrival order, so only W is a candidate.
    #[test]
    fn get_behind_put_in_flight_sees_it() {
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let p2 = s.put(Durable, K1, 2);
        let g = s.send(get_op(Durable, K1));
        assert_eq!(s.reply(g, val(2)), Ok(()));
        let g = s.send(get_op(Durable, K1));
        assert_eq!(inv(s.reply(g, val(1))), "INV-3");
        assert_eq!(s.reply(p2, Response::Ok), Ok(()));
    }

    // A write seen while still in flight is settled as confirmed (section
    // 6.7): it must survive a crash. An error reply that comes later is a
    // contradiction (INV-6) and still takes it out of the list.
    #[test]
    fn seen_write_in_flight_is_confirmed() {
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let _p2 = s.put(Durable, K1, 2);
        assert_eq!(s.get(Durable, K1, val(2)), Ok(()));
        s.m.on_crash();
        assert_eq!(inv(s.observe(Durable, K1, val(1))), "INV-1");
        assert_eq!(s.observe(Durable, K1, val(2)), Ok(()));

        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let p2 = s.put(Durable, K1, 2);
        assert_eq!(s.get(Durable, K1, val(2)), Ok(()));
        assert_eq!(inv(s.reply(p2, Response::ErrFull)), "INV-6");
        assert_eq!(inv(s.get(Durable, K1, val(2))), "INV-6");
    }

    // 2. GET returns the value of an older PUT: INV-3.
    #[test]
    fn older_value_is_inv3() {
        for class in [Durable, Cache] {
            let mut s = Sim::new();
            s.put_ok(class, K1, 1);
            s.put_ok(class, K1, 2);
            assert_eq!(inv(s.get(class, K1, val(1))), "INV-3");
        }
        // A value after a confirmed DELETE is stale too.
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let d = s.del(Durable, K1);
        assert_eq!(s.reply(d, Response::Ok), Ok(()));
        assert_eq!(inv(s.get(Durable, K1, val(1))), "INV-3");
        assert_eq!(s.get(Durable, K1, Response::NotFound), Ok(()));
    }

    // 3. Value signed for another key: INV-2. Right signature, one wrong byte: INV-2.
    #[test]
    fn foreign_or_damaged_value_is_inv2() {
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        s.put_ok(Durable, K2, 2);
        assert_eq!(inv(s.get(Durable, K1, val(2))), "INV-2");

        let mut last = value(1);
        *last.last_mut().unwrap() ^= 1;
        assert_eq!(inv(s.get(Durable, K1, Response::Value(last))), "INV-2");
        let mut first_payload = value(1);
        first_payload[SIG_LEN] ^= 0x80;
        assert_eq!(
            inv(s.get(Durable, K1, Response::Value(first_payload))),
            "INV-2"
        );
        let mut longer = value(1);
        longer.push(0);
        assert_eq!(inv(s.get(Durable, K1, Response::Value(longer))), "INV-2");
        let mut shorter = value(1);
        shorter.pop();
        assert_eq!(inv(s.get(Durable, K1, Response::Value(shorter))), "INV-2");

        // No PUT carries the signature; value shorter than a signature.
        assert_eq!(inv(s.get(Durable, K1, val(77))), "INV-2");
        assert_eq!(
            inv(s.get(Durable, K1, Response::Value(vec![1, 0, 0]))),
            "INV-2"
        );
        // The intact value is still fine.
        assert_eq!(s.get(Durable, K1, val(1)), Ok(()));
    }

    /// Four bytes that, appended to `data`, leave its CRC32C unchanged.
    fn crc_neutral_suffix(data: &[u8]) -> [u8; 4] {
        const POLY: u32 = 0x82F6_3B78;
        let state = crc32c(data) ^ u32::MAX;
        // Undo 32 register shifts: the state that four zero bytes turn into `state`.
        let mut before = state;
        for _ in 0..u32::BITS {
            before = if before >> 31 == 1 {
                ((before ^ POLY) << 1) | 1
            } else {
                before << 1
            };
        }
        (state ^ before).to_le_bytes()
    }

    // A longer value with the same signature and the same CRC32C is still INV-2.
    #[test]
    fn value_with_equal_crc_and_other_length_is_inv2() {
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let mut longer = value(1);
        longer.extend_from_slice(&crc_neutral_suffix(&value(1)));
        assert_eq!(crc32c(&longer), crc32c(&value(1)));
        assert_eq!(inv(s.get(Durable, K1, Response::Value(longer))), "INV-2");
    }

    // Same key, other class: INV-2.
    #[test]
    fn value_of_other_class_is_inv2() {
        let mut s = Sim::new();
        s.put_ok(Cache, K1, 1);
        s.put_ok(Durable, K1, 2);
        assert_eq!(inv(s.get(Durable, K1, val(1))), "INV-2");
        assert_eq!(inv(s.get(Cache, K1, val(2))), "INV-2");
        assert_eq!(s.get(Cache, K1, val(1)), Ok(()));
        assert_eq!(s.get(Durable, K1, val(2)), Ok(()));
    }

    // 4. ttl_s = 10 sent at wall_s = 1000: value at 1009 is fine, at 1010 INV-5.
    #[test]
    fn expiry_is_judged_at_reply_time() {
        for class in [Durable, Cache] {
            let mut s = Sim::new();
            let p = s.send_full(put_op(class, K1, 1, 10), 1000, Phase::Ready, false);
            assert_eq!(s.reply_at(p, Response::Ok, 1005), Ok(()));
            let g = s.send_full(get_op(class, K1), 1005, Phase::Ready, false);
            assert_eq!(s.reply_at(g, val(1), 1009), Ok(()));
            let g = s.send_full(get_op(class, K1), 1009, Phase::Ready, false);
            assert_eq!(inv(s.reply_at(g, val(1), 1010)), "INV-5");
        }
        // Durable NOT_FOUND is wrong before the deadline and right from it on.
        let mut s = Sim::new();
        let p = s.send_full(put_op(Durable, K1, 1, 10), 1000, Phase::Ready, false);
        assert_eq!(s.reply_at(p, Response::Ok, 1000), Ok(()));
        let g = s.send_full(get_op(Durable, K1), 1000, Phase::Ready, false);
        assert_eq!(inv(s.reply_at(g, Response::NotFound, 1009)), "INV-3");
        let g = s.send_full(get_op(Durable, K1), 1009, Phase::Ready, false);
        assert_eq!(s.reply_at(g, Response::NotFound, 1010), Ok(()));
    }

    // ttl_s = 0 never expires; a deadline past u32::MAX saturates.
    #[test]
    fn zero_ttl_never_expires_and_deadline_saturates() {
        let mut s = Sim::new();
        let p = s.send_full(put_op(Durable, K1, 1, 0), 1000, Phase::Ready, false);
        assert_eq!(s.reply_at(p, Response::Ok, 1000), Ok(()));
        let g = s.send_full(get_op(Durable, K1), 1000, Phase::Ready, false);
        assert_eq!(s.reply_at(g, val(1), u32::MAX), Ok(()));

        let mut s = Sim::new();
        let p = s.send_full(put_op(Durable, K2, 2, u32::MAX), 1000, Phase::Ready, false);
        assert_eq!(s.reply_at(p, Response::Ok, 1000), Ok(()));
        let g = s.send_full(get_op(Durable, K2), 1000, Phase::Ready, false);
        assert_eq!(s.reply_at(g, val(2), u32::MAX - 1), Ok(()));
        let g = s.send_full(get_op(Durable, K2), u32::MAX - 1, Phase::Ready, false);
        assert_eq!(inv(s.reply_at(g, val(2), u32::MAX)), "INV-5");
    }

    // Table order: "older than every candidate" (INV-3) comes before "expired" (INV-5).
    #[test]
    fn stale_wins_over_expired() {
        let mut s = Sim::new();
        let p = s.send_full(put_op(Durable, K1, 1, 10), 1000, Phase::Ready, false);
        assert_eq!(s.reply(p, Response::Ok), Ok(()));
        s.put_ok(Durable, K1, 2);
        let g = s.send(get_op(Durable, K1));
        assert_eq!(inv(s.reply_at(g, val(1), 5000)), "INV-3");
    }

    // 5. Cache NOT_FOUND for a key just written: fine. Durable: INV-3.
    #[test]
    fn not_found_after_put() {
        let mut s = Sim::new();
        s.put_ok(Cache, K1, 1);
        assert_eq!(s.get(Cache, K1, Response::NotFound), Ok(()));
        // Cache NOT_FOUND settles nothing: the value may still come back.
        assert_eq!(s.get(Cache, K1, val(1)), Ok(()));

        s.put_ok(Durable, K1, 2);
        assert_eq!(inv(s.get(Durable, K1, Response::NotFound)), "INV-3");
    }

    // 6. After crash: durable key back to a state older than the confirmed one: INV-1.
    // Back to a sent but unconfirmed write: fine, and that write becomes current.
    #[test]
    fn durable_after_crash() {
        let setup = || {
            let mut s = Sim::new();
            s.put_ok(Durable, K1, 1);
            s.put_ok(Durable, K1, 2);
            let _sent = s.put(Durable, K1, 3);
            s.m.on_crash();
            s
        };

        let mut s = setup();
        assert_eq!(inv(s.observe(Durable, K1, val(1))), "INV-1");
        let mut s = setup();
        assert_eq!(inv(s.observe(Durable, K1, Response::NotFound)), "INV-1");

        // The unconfirmed write is accepted and becomes current.
        let mut s = setup();
        assert_eq!(s.observe(Durable, K1, val(3)), Ok(()));
        assert_eq!(inv(s.get(Durable, K1, val(2))), "INV-3");
        assert_eq!(s.get(Durable, K1, val(3)), Ok(()));
        s.m.on_crash();
        assert_eq!(inv(s.observe(Durable, K1, val(2))), "INV-1");

        // The confirmed write is accepted; the unknown write after it is dropped.
        let mut s = setup();
        assert_eq!(s.observe(Durable, K1, val(2)), Ok(()));
        assert_eq!(inv(s.get(Durable, K1, val(3))), "INV-6");
        assert_eq!(s.get(Durable, K1, val(2)), Ok(()));

        // A key never written must read NOT_FOUND; a key whose only write was
        // in flight may read either.
        let mut s = Sim::new();
        let _sent = s.put(Durable, K2, 9);
        s.m.on_crash();
        assert_eq!(s.observe(Durable, K1, Response::NotFound), Ok(()));
        assert_eq!(s.observe(Durable, K2, Response::NotFound), Ok(()));
        assert_eq!(inv(s.get(Durable, K2, val(9))), "INV-6");
    }

    // After crash the INV-1 wording only applies to the observation; a later
    // running GET uses INV-3 again.
    #[test]
    fn running_get_after_crash_uses_inv3() {
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        s.m.on_crash();
        assert_eq!(s.observe(Durable, K1, val(1)), Ok(()));
        s.put_ok(Durable, K1, 2);
        assert_eq!(inv(s.get(Durable, K1, val(1))), "INV-3");
    }

    // An expired durable write reads NOT_FOUND after crash; its value is INV-5.
    #[test]
    fn expiry_after_crash() {
        let mut s = Sim::new();
        let p = s.send_full(put_op(Durable, K1, 1, 10), 1000, Phase::Ready, false);
        assert_eq!(s.reply(p, Response::Ok), Ok(()));
        s.m.on_crash();
        assert_eq!(
            inv(s
                .m
                .observe_after_restart(Durable, K1, &Response::NotFound, at(1009))),
            "INV-1"
        );
        assert_eq!(
            inv(s.m.observe_after_restart(Durable, K1, &val(1), at(1010))),
            "INV-5"
        );
        assert_eq!(
            s.m.observe_after_restart(Durable, K1, &Response::NotFound, at(1010)),
            Ok(())
        );
    }

    // 7. After crash a cache key returns a value: INV-4. After the observation,
    // a GET that returns a cache PUT from before that crash: INV-4.
    #[test]
    fn cache_after_crash() {
        let mut s = Sim::new();
        s.put_ok(Cache, K1, 1);
        s.put_ok(Cache, K2, 2);
        let _sent = s.put(Cache, K2, 3);
        s.m.on_crash();
        assert_eq!(inv(s.observe(Cache, K1, val(1))), "INV-4");
        assert_eq!(inv(s.observe(Cache, K2, val(3))), "INV-4");
        assert_eq!(s.observe(Cache, K1, Response::NotFound), Ok(()));
        assert_eq!(s.observe(Cache, K2, Response::NotFound), Ok(()));

        assert_eq!(inv(s.get(Cache, K1, val(1))), "INV-4");
        assert_eq!(inv(s.get(Cache, K2, val(3))), "INV-4");
        assert_eq!(s.get(Cache, K1, Response::NotFound), Ok(()));
        // A cache write after the crash is fine again.
        s.put_ok(Cache, K1, 4);
        assert_eq!(s.get(Cache, K1, val(4)), Ok(()));
        assert_eq!(inv(s.get(Cache, K1, val(1))), "INV-4");
        // A value signed for another key is still INV-2 (first row of the table).
        assert_eq!(inv(s.get(Cache, K1, val(2))), "INV-2");
    }

    #[test]
    fn warm_crash_only_accepts_cache_values_allowed_by_the_model() {
        let mut s = Sim::new();
        s.put_ok(Cache, K1, 1);
        s.put_ok(Cache, K1, 2);
        s.put_ok(Cache, K2, 3);
        let delete = s.del(Cache, K2);
        assert_eq!(s.reply(delete, Response::Ok), Ok(()));

        s.m.on_warm_crash();
        assert_eq!(inv(s.observe(Cache, K1, val(1))), "INV-4");
        assert_eq!(inv(s.observe(Cache, K1, val(3))), "INV-4");
        assert_eq!(inv(s.observe(Cache, K2, val(3))), "INV-4");
        assert_eq!(s.observe(Cache, K1, val(2)), Ok(()));
        assert_eq!(s.observe(Cache, K2, Response::NotFound), Ok(()));

        s.m.on_crash();
        assert_eq!(inv(s.observe(Cache, K1, val(2))), "INV-4");
    }

    // Table order: a pre-crash cache PUT that got an error code is INV-4, not INV-6.
    #[test]
    fn pre_crash_cache_wins_over_dropped() {
        let mut s = Sim::new();
        let p = s.put(Cache, K1, 1);
        assert_eq!(s.reply(p, Response::ErrFull), Ok(()));
        s.m.on_crash();
        assert_eq!(inv(s.get(Cache, K1, val(1))), "INV-4");
    }

    // 8. After a clean shutdown: durable key differs from the model: INV-1.
    // Cache key returns an older version: INV-3.
    #[test]
    fn after_clean_restart() {
        let setup = || {
            let mut s = Sim::new();
            for class in [Durable, Cache] {
                s.put_ok(class, K1, if class == Durable { 1 } else { 11 });
                s.put_ok(class, K1, if class == Durable { 2 } else { 12 });
            }
            s.m.on_clean_restart();
            s
        };
        let mut s = setup();
        assert_eq!(inv(s.observe(Durable, K1, val(1))), "INV-1");
        assert_eq!(inv(s.observe(Durable, K1, Response::NotFound)), "INV-1");
        assert_eq!(s.observe(Durable, K1, val(2)), Ok(()));
        assert_eq!(inv(s.observe(Cache, K1, val(11))), "INV-3");
        assert_eq!(s.observe(Cache, K1, val(12)), Ok(()));
        assert_eq!(s.observe(Cache, K1, Response::NotFound), Ok(()));
        // Never-written durable key: NOT_FOUND only; anything else is INV-1.
        assert_eq!(s.observe(Durable, K2, Response::NotFound), Ok(()));
        assert_eq!(inv(s.observe(Durable, K2, val(1))), "INV-1");
    }

    // observe_after_restart follows the most recent of on_crash / on_clean_restart.
    #[test]
    fn observation_rules_follow_last_restart_kind() {
        // Crash, then a cache write, then a clean restart: section 6.3 accepts it.
        let mut s = Sim::new();
        s.m.on_crash();
        s.put_ok(Cache, K1, 1);
        s.m.on_clean_restart();
        assert_eq!(s.observe(Cache, K1, val(1)), Ok(()));

        // Clean restart, then a cache write, then a crash: section 6.2 rejects it.
        let mut s = Sim::new();
        s.m.on_clean_restart();
        s.put_ok(Cache, K1, 1);
        s.m.on_crash();
        assert_eq!(inv(s.observe(Cache, K1, val(1))), "INV-4");

        // Clean restart, crash, then a cache write: still section 6.2, where
        // every cache key must read NOT_FOUND.
        let mut s = Sim::new();
        s.m.on_clean_restart();
        s.m.on_crash();
        s.put_ok(Cache, K1, 1);
        assert_eq!(inv(s.observe(Cache, K1, val(1))), "INV-4");
        assert_eq!(s.observe(Cache, K1, Response::NotFound), Ok(()));
    }

    // With no restart yet, observations follow section 6.3.
    #[test]
    fn observation_before_any_restart_uses_clean_rules() {
        let mut s = Sim::new();
        s.put_ok(Cache, K1, 1);
        s.put_ok(Durable, K1, 2);
        s.put_ok(Durable, K1, 3);
        assert_eq!(s.observe(Cache, K1, val(1)), Ok(()));
        assert_eq!(inv(s.observe(Durable, K1, val(2))), "INV-1");
    }

    // A clean restart forgets pending replies and turns sent writes into unknown ones.
    #[test]
    fn clean_restart_makes_sent_writes_unknown() {
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let p = s.put(Durable, K1, 2);
        s.m.on_clean_restart();
        assert!(s.m.unanswered().is_empty());
        assert_eq!(inv(s.reply(p, Response::Ok)), "INV-22");
        assert_eq!(s.observe(Durable, K1, val(1)), Ok(()));
        assert_eq!(inv(s.observe(Durable, K1, val(2))), "INV-1");
    }

    // 9. A request with two replies: INV-22. `unanswered` lists exactly the open ones.
    #[test]
    fn double_reply_and_unanswered() {
        let mut s = Sim::new();
        let a = s.put(Durable, K1, 1);
        let b = s.send(get_op(Cache, K2));
        let c = s.send(Op::Stats);
        assert_eq!(s.m.unanswered(), vec![a, b, c]);
        assert_eq!(s.reply(b, Response::NotFound), Ok(()));
        assert_eq!(s.m.unanswered(), vec![a, c]);
        assert_eq!(inv(s.reply(b, Response::NotFound)), "INV-22");
        assert_eq!(inv(s.reply(99, Response::Ok)), "INV-22");
        assert_eq!(s.reply(a, Response::Ok), Ok(()));
        assert_eq!(inv(s.reply(a, Response::Ok)), "INV-22");
        assert_eq!(s.m.unanswered(), vec![c]);
        s.m.on_no_reply(c);
        assert!(s.m.unanswered().is_empty());
        assert_eq!(inv(s.reply(c, Response::Stats(String::new()))), "INV-22");
    }

    // A crash stops waiting for every reply.
    #[test]
    fn crash_clears_unanswered() {
        let mut s = Sim::new();
        let g = s.send(get_op(Durable, K1));
        let _p = s.put(Durable, K1, 1);
        s.m.on_crash();
        assert!(s.m.unanswered().is_empty());
        assert_eq!(inv(s.reply(g, Response::NotFound)), "INV-22");
    }

    // 10. ERR_CORRUPT for any command: INV-23, also with read_faults = true.
    #[test]
    fn err_corrupt_is_always_inv23() {
        for read_faults in [false, true] {
            let ops = [
                get_op(Durable, K1),
                get_op(Cache, K1),
                put_op(Durable, K1, 1, 0),
                put_op(Cache, K1, 2, 0),
                del_op(Durable, K1),
                del_op(Cache, K1),
                Op::Stats,
            ];
            for op in ops {
                for (phase, bad) in [(Phase::Ready, false), (Phase::Booting, true)] {
                    let mut s = Sim::with(ModelConfig {
                        read_faults,
                        ..ModelConfig::default()
                    });
                    let r = s.send_full(op.clone(), T, phase, bad);
                    assert_eq!(inv(s.reply(r, Response::ErrCorrupt)), "INV-23", "{op:?}");
                }
            }
        }
    }

    // 11. PUT gets ERR_FULL; GET returns the PUT before it: fine. GET returns the
    // rejected PUT: INV-6.
    #[test]
    fn rejected_put_has_no_effect() {
        for class in [Durable, Cache] {
            let mut s = Sim::new();
            s.put_ok(class, K1, 1);
            let p = s.put(class, K1, 2);
            assert_eq!(s.reply(p, Response::ErrFull), Ok(()));
            assert_eq!(s.get(class, K1, val(1)), Ok(()));
            assert_eq!(inv(s.get(class, K1, val(2))), "INV-6");
        }
        // The rejected write is not W: durable NOT_FOUND is still stale.
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let p = s.put(Durable, K1, 2);
        assert_eq!(s.reply(p, Response::ErrFull), Ok(()));
        assert_eq!(inv(s.get(Durable, K1, Response::NotFound)), "INV-3");
        // A rejected DELETE leaves the value in place.
        let d = s.del(Durable, K1);
        assert_eq!(s.reply(d, Response::ErrFull), Ok(()));
        assert_eq!(s.get(Durable, K1, val(1)), Ok(()));
        assert_eq!(inv(s.get(Durable, K1, Response::NotFound)), "INV-3");
    }

    // Table order: a dropped write is INV-6 even when it is also older than every candidate.
    #[test]
    fn dropped_wins_over_stale() {
        let mut s = Sim::new();
        let p = s.put(Durable, K1, 1);
        assert_eq!(s.reply(p, Response::ErrFull), Ok(()));
        s.put_ok(Durable, K1, 2);
        assert_eq!(inv(s.get(Durable, K1, val(1))), "INV-6");
    }

    // 12. GET returns the value of a PUT that arrived after it: INV-6.
    #[test]
    fn value_from_the_future_is_inv6() {
        for class in [Durable, Cache] {
            let mut s = Sim::new();
            s.put_ok(class, K1, 1);
            let g = s.send(get_op(class, K1));
            let p = s.put(class, K1, 2);
            assert_eq!(s.reply(p, Response::Ok), Ok(()));
            assert_eq!(inv(s.reply(g, val(2))), "INV-6");
            // The same value is fine for a GET that arrived after the PUT.
            assert_eq!(s.get(class, K1, val(2)), Ok(()));
        }
    }

    // 13. After crash a durable key carries the value of a write that got an
    // error code: INV-6.
    #[test]
    fn rejected_write_after_crash_is_inv6() {
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let p = s.put(Durable, K1, 2);
        assert_eq!(s.reply(p, Response::ErrFull), Ok(()));
        s.m.on_crash();
        assert_eq!(inv(s.observe(Durable, K1, val(2))), "INV-6");
        assert_eq!(s.observe(Durable, K1, val(1)), Ok(()));
    }

    // 14. A write without reply because its connection closed: the next GET may
    // see it or the write before it. Predecessor first, then it: INV-6. It
    // first, then the predecessor: INV-3.
    #[test]
    fn write_without_reply_settles_on_observation() {
        let setup = |cls: Class| {
            let mut s = Sim::new();
            s.put_ok(cls, K1, 1);
            let p = s.put(cls, K1, 2);
            s.m.on_no_reply(p);
            s
        };
        for class in [Durable, Cache] {
            let mut s = setup(class);
            assert_eq!(s.get(class, K1, val(1)), Ok(()));
            assert_eq!(inv(s.get(class, K1, val(2))), "INV-6");

            let mut s = setup(class);
            assert_eq!(s.get(class, K1, val(2)), Ok(()));
            assert_eq!(inv(s.get(class, K1, val(1))), "INV-3");
            assert_eq!(s.get(class, K1, val(2)), Ok(()));
        }
        // The settled write is confirmed: it survives a crash.
        let mut s = setup(Durable);
        assert_eq!(s.get(Durable, K1, val(2)), Ok(()));
        s.m.on_crash();
        assert_eq!(inv(s.observe(Durable, K1, val(1))), "INV-1");
    }

    // Unknown chain: every unknown write and the one before the chain are candidates.
    #[test]
    fn unknown_chain_candidates() {
        let setup = || {
            let mut s = Sim::new();
            s.put_ok(Durable, K1, 1);
            s.put_ok(Durable, K1, 2);
            for seq in [3, 4, 5] {
                let p = s.put(Durable, K1, seq);
                s.m.on_no_reply(p);
            }
            s
        };
        for seq in [2, 3, 4, 5] {
            let mut s = setup();
            assert_eq!(s.get(Durable, K1, val(seq)), Ok(()), "seq {seq}");
        }
        let mut s = setup();
        assert_eq!(inv(s.get(Durable, K1, val(1))), "INV-3");
        assert_eq!(inv(s.get(Durable, K1, Response::NotFound)), "INV-3");

        // Seeing write 4 drops write 5 and keeps 4 as current; 3 stays in the
        // list but is no longer a candidate.
        let mut s = setup();
        assert_eq!(s.get(Durable, K1, val(4)), Ok(()));
        assert_eq!(inv(s.get(Durable, K1, val(5))), "INV-6");
        assert_eq!(inv(s.get(Durable, K1, val(3))), "INV-3");
        assert_eq!(s.get(Durable, K1, val(4)), Ok(()));

        // A sent write ends the chain: it is the write before it, and only it.
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let sent = s.put(Durable, K1, 2);
        let lost = s.put(Durable, K1, 3);
        s.m.on_no_reply(lost);
        assert_eq!(inv(s.get(Durable, K1, val(1))), "INV-3");
        assert_eq!(s.get(Durable, K1, val(2)), Ok(()));
        assert_eq!(inv(s.get(Durable, K1, val(3))), "INV-6");
        assert_eq!(s.reply(sent, Response::Ok), Ok(()));
    }

    // With no write before the unknown chain, "no write" is a candidate; seeing
    // it drops every unknown write of the set.
    #[test]
    fn unknown_chain_from_empty_key() {
        let mut s = Sim::new();
        for seq in [1, 2] {
            let p = s.put(Durable, K1, seq);
            s.m.on_no_reply(p);
        }
        assert_eq!(s.get(Durable, K1, Response::NotFound), Ok(()));
        assert_eq!(inv(s.get(Durable, K1, val(1))), "INV-6");
        assert_eq!(inv(s.get(Durable, K1, val(2))), "INV-6");
    }

    // Several candidates read NOT_FOUND: the latest one wins.
    #[test]
    fn not_found_settles_on_latest_match() {
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let d1 = s.del(Durable, K1);
        s.m.on_no_reply(d1);
        let p = s.put(Durable, K1, 2);
        s.m.on_no_reply(p);
        let d2 = s.del(Durable, K1);
        s.m.on_no_reply(d2);
        assert_eq!(s.get(Durable, K1, Response::NotFound), Ok(()));
        // The second DELETE is current: write 2 stays in the list behind it.
        assert_eq!(inv(s.get(Durable, K1, val(2))), "INV-3");
        assert_eq!(inv(s.get(Durable, K1, val(1))), "INV-3");
    }

    // An expired candidate counts as NOT_FOUND.
    #[test]
    fn expired_candidate_reads_not_found() {
        let mut s = Sim::new();
        let p = s.send_full(put_op(Durable, K1, 1, 10), 1000, Phase::Ready, false);
        assert_eq!(s.reply(p, Response::Ok), Ok(()));
        let g = s.send(get_op(Durable, K1));
        assert_eq!(s.reply_at(g, Response::NotFound, 1010), Ok(()));
    }

    // 15. ERR_NOT_READY only for requests sent while Booting; ERR_SHUTTING_DOWN
    // only while Draining or Stopped.
    #[test]
    fn phase_error_codes() {
        let cases = [
            (Response::ErrNotReady, Phase::Booting, "ok"),
            (Response::ErrNotReady, Phase::Ready, "INV-23"),
            (Response::ErrNotReady, Phase::Draining, "INV-23"),
            (Response::ErrNotReady, Phase::Stopped, "INV-23"),
            (Response::ErrShuttingDown, Phase::Draining, "ok"),
            (Response::ErrShuttingDown, Phase::Stopped, "ok"),
            (Response::ErrShuttingDown, Phase::Ready, "INV-23"),
            (Response::ErrShuttingDown, Phase::Booting, "INV-23"),
        ];
        for (resp, phase, want) in cases {
            for op in [get_op(Durable, K1), put_op(Cache, K1, 1, 0), Op::Stats] {
                let mut s = Sim::new();
                let r = s.send_full(op.clone(), T, phase, false);
                assert_eq!(
                    inv(s.reply(r, resp.clone())),
                    want,
                    "{resp:?} {phase:?} {op:?}"
                );
            }
        }
        // A write refused while Booting has no effect.
        let mut s = Sim::new();
        let p = s.send_full(put_op(Durable, K1, 1, 0), T, Phase::Booting, false);
        assert_eq!(s.reply(p, Response::ErrNotReady), Ok(()));
        assert_eq!(s.get(Durable, K1, Response::NotFound), Ok(()));
        assert_eq!(inv(s.get(Durable, K1, val(1))), "INV-6");
    }

    // T-7.5: a durable command refused with ERR_FULL changes nothing, before a
    // crash and after it. The older value stays; the refused one never shows.
    #[test]
    fn a_refused_durable_command_changes_nothing() {
        for refused in [put_op(Durable, K1, 2, 0), del_op(Durable, K1)] {
            let shows_change = match &refused {
                Op::Put { .. } => (val(2), "INV-6", "INV-6"),
                _ => (Response::NotFound, "INV-3", "INV-1"),
            };
            let (changed, live, after) = shows_change;
            let setup = || {
                let mut s = Sim::new();
                let p = s.send(put_op(Durable, K1, 1, 0));
                assert_eq!(s.reply(p, Response::Ok), Ok(()));
                let r = s.send(refused.clone());
                assert_eq!(s.reply(r, Response::ErrFull), Ok(()));
                s
            };
            assert_eq!(setup().get(Durable, K1, val(1)), Ok(()));
            assert_eq!(inv(setup().get(Durable, K1, changed.clone())), live);
            let mut s = setup();
            s.m.on_crash();
            assert_eq!(s.observe(Durable, K1, val(1)), Ok(()));
            let mut s = setup();
            s.m.on_crash();
            assert_eq!(inv(s.observe(Durable, K1, changed)), after);
        }
    }

    // 16. ERR_FULL for PUT and for durable DELETE: fine. For GET or cache DELETE: INV-23.
    #[test]
    fn err_full_by_command() {
        let cases = [
            (put_op(Durable, K1, 1, 0), "ok"),
            (put_op(Cache, K1, 1, 0), "ok"),
            (del_op(Durable, K1), "ok"),
            (del_op(Cache, K1), "INV-23"),
            (get_op(Durable, K1), "INV-23"),
            (get_op(Cache, K1), "INV-23"),
            (Op::Stats, "INV-23"),
        ];
        for (op, want) in cases {
            let mut s = Sim::new();
            let r = s.send(op.clone());
            assert_eq!(inv(s.reply(r, Response::ErrFull)), want, "{op:?}");
        }
    }

    // 17. ERR_BAD_REQUEST, ERR_TOO_LARGE, ERR_WRONG_SHARD: fine with bad = true,
    // INV-23 with bad = false. With bad = true the code must be the one the
    // defect calls for: empty key ERR_BAD_REQUEST, key or value over its limit
    // ERR_TOO_LARGE, otherwise (key of another shard) ERR_WRONG_SHARD.
    #[test]
    fn bad_request_codes() {
        use emberkv_core::consts::KEY_MAX;
        let long_key = vec![b'k'; KEY_MAX + 1];
        let mut big = value(1);
        big.resize(VAL_MAX + 1, 0);
        let big_put = Op::Put {
            class: Cache,
            key: K1.to_vec(),
            value: big,
            ttl_s: 0,
        };
        // The longest legal key and value are not a length defect.
        let mut max = value(2);
        max.resize(VAL_MAX, 0);
        let max_put = Op::Put {
            class: Durable,
            key: vec![b'k'; KEY_MAX],
            value: max,
            ttl_s: 0,
        };
        let cases = [
            (get_op(Durable, b""), Response::ErrBadRequest),
            (del_op(Cache, b""), Response::ErrBadRequest),
            (get_op(Durable, &long_key), Response::ErrTooLarge),
            (del_op(Durable, &long_key), Response::ErrTooLarge),
            (big_put, Response::ErrTooLarge),
            (get_op(Durable, K1), Response::ErrWrongShard),
            (put_op(Cache, K1, 3, 0), Response::ErrWrongShard),
            (max_put, Response::ErrWrongShard),
        ];
        let codes = [
            Response::ErrBadRequest,
            Response::ErrTooLarge,
            Response::ErrWrongShard,
        ];
        for (op, right) in cases {
            for resp in codes.clone() {
                let want = if resp == right { "ok" } else { "INV-23" };
                let mut s = Sim::new();
                let r = s.send_full(op.clone(), T, Phase::Ready, true);
                assert_eq!(inv(s.reply(r, resp.clone())), want, "{resp:?} {op:?}");
                let mut s = Sim::new();
                let r = s.send_full(op.clone(), T, Phase::Ready, false);
                assert_eq!(inv(s.reply(r, resp.clone())), "INV-23", "{resp:?} {op:?}");
            }
        }
        // Both length defects at once: either code.
        let both = Op::Put {
            class: Durable,
            key: Vec::new(),
            value: vec![0; VAL_MAX + 1],
            ttl_s: 0,
        };
        for resp in [Response::ErrBadRequest, Response::ErrTooLarge] {
            let mut s = Sim::new();
            let r = s.send_full(both.clone(), T, Phase::Ready, true);
            assert_eq!(s.reply(r, resp), Ok(()));
        }
    }

    // 18. NOT_FOUND for a PUT: INV-23. Every other reply of the wrong kind too.
    #[test]
    fn reply_of_wrong_kind_is_inv23() {
        let cases = [
            (put_op(Durable, K1, 1, 0), Response::NotFound),
            (put_op(Cache, K1, 1, 0), Response::NotFound),
            (put_op(Durable, K1, 1, 0), val(1)),
            (del_op(Durable, K1), Response::NotFound),
            (del_op(Cache, K1), Response::Stats(String::new())),
            (get_op(Durable, K1), Response::Ok),
            (get_op(Cache, K1), Response::Stats(String::new())),
            (Op::Stats, Response::Ok),
            (Op::Stats, Response::NotFound),
            (Op::Stats, val(1)),
        ];
        for (op, resp) in cases {
            let mut s = Sim::new();
            let r = s.send(op.clone());
            assert_eq!(inv(s.reply(r, resp.clone())), "INV-23", "{op:?} {resp:?}");
        }
        // The right kinds are fine.
        let mut s = Sim::new();
        let r = s.send(Op::Stats);
        assert_eq!(s.reply(r, Response::Stats("puts=0\n".to_string())), Ok(()));
        let r = s.del(Cache, K1);
        assert_eq!(s.reply(r, Response::Ok), Ok(()));
    }

    // Observation GETs after a restart accept only GET replies.
    #[test]
    fn observation_rejects_error_codes() {
        let codes = [
            Response::Ok,
            Response::Stats(String::new()),
            Response::ErrFull,
            Response::ErrTooLarge,
            Response::ErrBadRequest,
            Response::ErrWrongShard,
            Response::ErrCorrupt,
            Response::ErrShuttingDown,
            Response::ErrNotReady,
        ];
        for resp in codes {
            let mut s = Sim::new();
            s.m.on_crash();
            assert_eq!(
                inv(s.observe(Durable, K1, resp.clone())),
                "INV-23",
                "{resp:?}"
            );
        }
    }

    // A confirmed DELETE makes NOT_FOUND the only durable answer, also after crash.
    #[test]
    fn confirmed_delete_after_crash() {
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let d = s.del(Durable, K1);
        assert_eq!(s.reply(d, Response::Ok), Ok(()));
        s.m.on_crash();
        assert_eq!(inv(s.observe(Durable, K1, val(1))), "INV-1");
        assert_eq!(s.observe(Durable, K1, Response::NotFound), Ok(()));
    }

    // Review finding 1: a write that gets any reply but OK (here NOT_FOUND, a
    // wrong kind) has no effect (section 6.7).
    #[test]
    fn review1_non_ok_reply_drops_write() {
        let mut s = Sim::new();
        let p = s.put(Durable, K1, 1);
        assert_eq!(inv(s.reply(p, Response::NotFound)), "INV-23");
        assert_eq!(inv(s.get(Durable, K1, val(1))), "INV-6");
        assert_eq!(s.get(Durable, K1, Response::NotFound), Ok(()));

        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let d = s.del(Durable, K1);
        assert_eq!(inv(s.reply(d, Response::Stats(String::new()))), "INV-23");
        assert_eq!(s.get(Durable, K1, val(1)), Ok(()));
        assert_eq!(inv(s.get(Durable, K1, Response::NotFound)), "INV-3");
    }

    // Review finding 2: a write matched by an observation becomes confirmed
    // (section 6.7) and stays so when its connection closes afterwards.
    #[test]
    fn review2_observed_write_stays_settled_after_close() {
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let p2 = s.put(Durable, K1, 2);
        assert_eq!(s.get(Durable, K1, val(2)), Ok(()));
        s.m.on_no_reply(p2);
        assert_eq!(inv(s.get(Durable, K1, val(1))), "INV-3");
        assert_eq!(s.get(Durable, K1, val(2)), Ok(()));
    }

    // Review finding 3: a request sent while Booting must get ERR_NOT_READY,
    // one sent while Draining or Stopped must get ERR_SHUTTING_DOWN
    // (architecture.md section 4.2).
    #[test]
    fn review3_phase_requires_its_error() {
        let normal = [
            (put_op(Durable, K1, 1, 0), Response::Ok),
            (put_op(Durable, K1, 1, 0), Response::ErrFull),
            (del_op(Durable, K1), Response::ErrFull),
            (get_op(Durable, K1), Response::NotFound),
            (get_op(Cache, K1), Response::NotFound),
            (Op::Stats, Response::Stats(String::new())),
        ];
        for phase in [Phase::Booting, Phase::Draining, Phase::Stopped] {
            for (op, resp) in normal.clone() {
                let mut s = Sim::new();
                let r = s.send_full(op.clone(), T, phase, false);
                assert_eq!(
                    inv(s.reply(r, resp.clone())),
                    "INV-23",
                    "{phase:?} {op:?} {resp:?}"
                );
            }
        }
        // The required codes pass, for requests sent right or wrong.
        for (phase, code) in [
            (Phase::Booting, Response::ErrNotReady),
            (Phase::Draining, Response::ErrShuttingDown),
            (Phase::Stopped, Response::ErrShuttingDown),
        ] {
            for bad in [false, true] {
                let mut s = Sim::new();
                let r = s.send_full(put_op(Durable, K1, 1, 0), T, phase, bad);
                assert_eq!(s.reply(r, code.clone()), Ok(()), "{phase:?} {bad}");
            }
            let mut s = Sim::new();
            let r = s.send_full(put_op(Durable, K1, 3, 0), T, phase, false);
            assert_eq!(inv(s.reply(r, Response::ErrTooLarge)), "INV-23");
        }
    }

    // Review finding 4: right after a crash any value on a cache key is INV-4,
    // whatever its signature (section 6.2, criterion 7).
    #[test]
    fn review4_cache_value_after_crash_is_inv4_first() {
        let mut s = Sim::new();
        s.put_ok(Durable, K2, 5);
        s.m.on_crash();
        assert_eq!(inv(s.observe(Cache, K1, Response::Value(vec![1]))), "INV-4");
        assert_eq!(inv(s.observe(Cache, K1, val(5))), "INV-4");
        assert_eq!(inv(s.observe(Cache, K1, val(99))), "INV-4");
    }

    // BUG-4: a cache PUT whose connection closed may have been refused with
    // ERR_FULL (section 6.7), which leaves the older version (D-22). Only such a
    // PUT opens that way back: nothing older than the write before it, and
    // nothing behind a cache DELETE, which is never refused.
    #[test]
    fn bug4_cache_put_without_a_reply_may_have_been_refused() {
        let setup = || {
            let mut s = Sim::new();
            s.put_ok(Cache, K1, 1);
            s.put_ok(Cache, K1, 2);
            for seq in [3, 4] {
                let p = s.put(Cache, K1, seq);
                s.m.on_no_reply(p);
            }
            s.m.on_clean_restart();
            s
        };
        let mut s = setup();
        assert_eq!(inv(s.observe(Cache, K1, val(1))), "INV-3");
        let mut s = setup();
        assert_eq!(s.observe(Cache, K1, val(2)), Ok(()));
        // Seen once, the refused writes are gone.
        assert_eq!(inv(s.get(Cache, K1, val(4))), "INV-6");

        let mut s = Sim::new();
        s.put_ok(Cache, K1, 1);
        let d = s.del(Cache, K1);
        s.m.on_no_reply(d);
        let p = s.put(Cache, K1, 2);
        s.m.on_no_reply(p);
        s.m.on_clean_restart();
        assert_eq!(inv(s.observe(Cache, K1, val(1))), "INV-3");
        assert_eq!(s.observe(Cache, K1, Response::NotFound), Ok(()));
    }

    // Review finding 5: after a clean shutdown a cache key reads its latest
    // version or NOT_FOUND; anything older is INV-3 (section 6.3).
    #[test]
    fn review5_cache_after_clean_restart_latest_only() {
        let setup = || {
            let mut s = Sim::new();
            s.put_ok(Cache, K1, 1);
            s.put_ok(Cache, K1, 2);
            let p3 = s.put(Cache, K1, 3);
            s.m.on_no_reply(p3);
            s.m.on_clean_restart();
            s
        };
        let mut s = setup();
        assert_eq!(inv(s.observe(Cache, K1, val(1))), "INV-3");
        let mut s = setup();
        assert_eq!(s.observe(Cache, K1, val(3)), Ok(()));
        let mut s = setup();
        assert_eq!(s.observe(Cache, K1, Response::NotFound), Ok(()));

        // Latest is a DELETE: only NOT_FOUND.
        let mut s = Sim::new();
        s.put_ok(Cache, K1, 1);
        let d = s.del(Cache, K1);
        s.m.on_no_reply(d);
        s.m.on_clean_restart();
        assert_eq!(inv(s.observe(Cache, K1, val(1))), "INV-3");
        assert_eq!(s.observe(Cache, K1, Response::NotFound), Ok(()));
    }

    // Review finding 6: after a clean shutdown a durable key that differs from
    // the model is INV-1, whatever the difference (section 6.3, criterion 8).
    #[test]
    fn review6_durable_after_clean_restart_any_difference_is_inv1() {
        let mut s = Sim::new();
        let p = s.send_full(put_op(Durable, K1, 1, 10), 1000, Phase::Ready, false);
        assert_eq!(s.reply_at(p, Response::Ok, 1000), Ok(()));
        s.m.on_clean_restart();
        assert_eq!(
            inv(s.m.observe_after_restart(Durable, K1, &val(1), at(1010))),
            "INV-1"
        );
        assert_eq!(
            s.m.observe_after_restart(Durable, K1, &Response::NotFound, at(1010)),
            Ok(())
        );

        // Another key's value, a rejected write's value, a damaged value.
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        s.put_ok(Durable, K2, 2);
        let p = s.put(Durable, K1, 3);
        assert_eq!(s.reply(p, Response::ErrFull), Ok(()));
        s.m.on_clean_restart();
        assert_eq!(inv(s.observe(Durable, K1, val(2))), "INV-1");
        assert_eq!(inv(s.observe(Durable, K1, val(3))), "INV-1");
        let mut damaged = value(1);
        damaged[SIG_LEN] ^= 1;
        assert_eq!(
            inv(s.observe(Durable, K1, Response::Value(damaged))),
            "INV-1"
        );
        assert_eq!(s.observe(Durable, K1, val(1)), Ok(()));
    }

    // Round 2, finding 1: outside Ready the phase error is the only valid
    // reply, also for a request sent wrong on purpose (architecture.md 4.2, 13.3).
    #[test]
    fn round2_1_phase_error_beats_bad_request_codes() {
        let empty_get = get_op(Durable, b"");
        for (phase, required) in [
            (Phase::Booting, Response::ErrNotReady),
            (Phase::Draining, Response::ErrShuttingDown),
            (Phase::Stopped, Response::ErrShuttingDown),
        ] {
            for resp in [
                Response::ErrBadRequest,
                Response::ErrTooLarge,
                Response::ErrWrongShard,
            ] {
                let mut s = Sim::new();
                let r = s.send_full(empty_get.clone(), T, phase, true);
                assert_eq!(
                    inv(s.reply(r, resp.clone())),
                    "INV-23",
                    "{phase:?} {resp:?}"
                );
            }
            let mut s = Sim::new();
            let r = s.send_full(empty_get.clone(), T, phase, true);
            assert_eq!(s.reply(r, required), Ok(()));
        }
    }

    // Round 2, finding 2: a request sent wrong on purpose never gets a success
    // reply; a write accepted that way is not confirmed.
    #[test]
    fn round2_2_bad_request_never_succeeds() {
        let mut big = value(1);
        big.resize(VAL_MAX + 1, 7);
        let mut s = Sim::new();
        let r = s.send_full(
            Op::Put {
                class: Durable,
                key: K1.to_vec(),
                value: big.clone(),
                ttl_s: 0,
            },
            T,
            Phase::Ready,
            true,
        );
        assert_eq!(inv(s.reply(r, Response::Ok)), "INV-23");
        assert_eq!(inv(s.get(Durable, K1, Response::Value(big))), "INV-6");
        assert_eq!(s.get(Durable, K1, Response::NotFound), Ok(()));

        for (op, resp) in [
            (get_op(Durable, b""), Response::NotFound),
            (get_op(Cache, K1), Response::NotFound),
            (del_op(Durable, K1), Response::Ok),
            (Op::Stats, Response::Stats(String::new())),
        ] {
            let mut s = Sim::new();
            let r = s.send_full(op.clone(), T, Phase::Ready, true);
            assert_eq!(inv(s.reply(r, resp.clone())), "INV-23", "{op:?} {resp:?}");
        }
    }

    // Round 2, finding 3: after a clean shutdown a cache NOT_FOUND that
    // matches the latest write settles it (section 6.7 exempts only the run).
    #[test]
    fn round2_3_cache_not_found_after_clean_restart_settles() {
        let mut s = Sim::new();
        s.put_ok(Cache, K1, 1);
        let d = s.del(Cache, K1);
        s.m.on_no_reply(d);
        s.m.on_clean_restart();
        assert_eq!(s.observe(Cache, K1, Response::NotFound), Ok(()));
        assert_eq!(inv(s.get(Cache, K1, val(1))), "INV-3");
        assert_eq!(s.get(Cache, K1, Response::NotFound), Ok(()));
    }

    // Round 2, finding 4: a cache value seen after a clean shutdown is settled.
    #[test]
    fn round2_4_cache_value_after_clean_restart_settles() {
        let mut s = Sim::new();
        s.put_ok(Cache, K1, 1);
        let p = s.put(Cache, K1, 2);
        s.m.on_no_reply(p);
        s.m.on_clean_restart();
        assert_eq!(s.observe(Cache, K1, val(2)), Ok(()));
        assert_eq!(inv(s.get(Cache, K1, val(1))), "INV-3");
        assert_eq!(s.get(Cache, K1, val(2)), Ok(()));
    }

    /// A durable PUT of `seq` on K1 with a value one byte over `VAL_MAX`.
    fn too_large_put(seq: u64) -> Op {
        let mut v = value(seq);
        v.resize(VAL_MAX + 1, 3);
        Op::Put {
            class: Durable,
            key: K1.to_vec(),
            value: v,
            ttl_s: 0,
        }
    }

    fn too_large_val(seq: u64) -> Response {
        let Op::Put { value, .. } = too_large_put(seq) else {
            unreachable!()
        };
        Response::Value(value)
    }

    // Round 3, finding 1: a write that must be refused (sent wrong on purpose
    // while Ready, or sent outside Ready) never becomes a candidate, whatever
    // happens to it next.
    #[test]
    fn round3_1_refused_write_is_never_a_candidate() {
        let setup = || {
            let mut s = Sim::new();
            s.put_ok(Durable, K1, 1);
            let p = s.send_full(too_large_put(2), T, Phase::Ready, true);
            (s, p)
        };
        // Pending: the GET sees v1.
        let (mut s, p) = setup();
        assert_eq!(s.get(Durable, K1, val(1)), Ok(()));
        assert_eq!(inv(s.get(Durable, K1, too_large_val(2))), "INV-6");
        assert_eq!(s.reply(p, Response::ErrTooLarge), Ok(()));
        // Connection closed before the reply.
        let (mut s, p) = setup();
        s.m.on_no_reply(p);
        assert_eq!(inv(s.get(Durable, K1, too_large_val(2))), "INV-6");
        assert_eq!(s.get(Durable, K1, val(1)), Ok(()));
        // Crash before the reply.
        let (mut s, _p) = setup();
        s.m.on_crash();
        assert_eq!(inv(s.observe(Durable, K1, too_large_val(2))), "INV-6");
        assert_eq!(s.observe(Durable, K1, val(1)), Ok(()));
        // Clean restart before the reply.
        let (mut s, _p) = setup();
        s.m.on_clean_restart();
        assert_eq!(inv(s.observe(Durable, K1, too_large_val(2))), "INV-1");
        assert_eq!(s.observe(Durable, K1, val(1)), Ok(()));

        // A valid write sent outside Ready, then a crash.
        for phase in [Phase::Booting, Phase::Draining, Phase::Stopped] {
            let mut s = Sim::new();
            s.put_ok(Durable, K1, 1);
            let _p = s.send_full(put_op(Durable, K1, 2, 0), T, phase, false);
            assert_eq!(s.get(Durable, K1, val(1)), Ok(()), "{phase:?}");
            s.m.on_crash();
            assert_eq!(inv(s.observe(Durable, K1, val(2))), "INV-6", "{phase:?}");
            assert_eq!(s.observe(Durable, K1, val(1)), Ok(()), "{phase:?}");
        }
        // A DELETE sent wrong on purpose: the value stays the only answer.
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let d = s.send_full(del_op(Durable, K1), T, Phase::Ready, true);
        s.m.on_no_reply(d);
        assert_eq!(inv(s.get(Durable, K1, Response::NotFound)), "INV-3");
        assert_eq!(s.get(Durable, K1, val(1)), Ok(()));
    }

    // Round 3, finding 2: after a clean shutdown a cache NOT_FOUND settles the
    // key as absent, even when the latest PUT is still live.
    #[test]
    fn round3_2_cache_not_found_after_clean_restart_means_absent() {
        let setup = || {
            let mut s = Sim::new();
            s.put_ok(Cache, K1, 1);
            let p = s.put(Cache, K1, 2);
            s.m.on_no_reply(p);
            s.m.on_clean_restart();
            assert_eq!(s.observe(Cache, K1, Response::NotFound), Ok(()));
            s
        };
        let mut s = setup();
        assert_eq!(inv(s.get(Cache, K1, val(1))), "INV-3");
        let mut s = setup();
        assert_eq!(inv(s.get(Cache, K1, val(2))), "INV-3");
        let mut s = setup();
        assert_eq!(s.get(Cache, K1, Response::NotFound), Ok(()));
        s.put_ok(Cache, K1, 3);
        assert_eq!(s.get(Cache, K1, val(3)), Ok(()));
        // The same with a confirmed latest PUT.
        let mut s = Sim::new();
        s.put_ok(Cache, K1, 1);
        s.put_ok(Cache, K1, 2);
        s.m.on_clean_restart();
        assert_eq!(s.observe(Cache, K1, Response::NotFound), Ok(()));
        assert_eq!(inv(s.get(Cache, K1, val(2))), "INV-3");
    }

    // Round 3, finding 3: a write whose value a GET already returned, then
    // answered with an error code, is caught at that reply (INV-6: the value of
    // a write that got an error code was shown, section 6.7).
    #[test]
    fn round3_3_seen_value_then_error_reply_is_inv6() {
        for class in [Durable, Cache] {
            let mut s = Sim::new();
            s.put_ok(class, K1, 1);
            let p = s.put(class, K1, 2);
            assert_eq!(s.get(class, K1, val(2)), Ok(()));
            assert_eq!(inv(s.reply(p, Response::ErrFull)), "INV-6", "{class:?}");
        }
        // Not seen: the same error code is fine.
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let p = s.put(Durable, K1, 2);
        assert_eq!(s.reply(p, Response::ErrFull), Ok(()));
        // A pending first write on its key, seen by value: "no write yet" does
        // not explain a value.
        let mut first = Sim::new();
        let fp = first.put(Durable, K2, 1);
        assert_eq!(first.get(Durable, K2, val(1)), Ok(()));
        assert_eq!(inv(first.reply(fp, Response::ErrFull)), "INV-6");
        // Seen, then OK: fine.
        let p = s.put(Durable, K1, 3);
        assert_eq!(s.get(Durable, K1, val(3)), Ok(()));
        assert_eq!(s.reply(p, Response::Ok), Ok(()));
    }

    // Round 3, finding 4: a STATS sent wrong on purpose expects ERR_BAD_REQUEST only.
    #[test]
    fn round3_4_bad_stats_expects_bad_request() {
        for (resp, want) in [
            (Response::ErrBadRequest, "ok"),
            (Response::ErrWrongShard, "INV-23"),
            (Response::ErrTooLarge, "INV-23"),
        ] {
            let mut s = Sim::new();
            let r = s.send_full(Op::Stats, T, Phase::Ready, true);
            assert_eq!(inv(s.reply(r, resp.clone())), want, "{resp:?}");
        }
    }

    // Round 3, finding 4: a cache NOT_FOUND during the run settles nothing.
    #[test]
    fn round3_4_running_cache_not_found_settles_nothing() {
        let mut s = Sim::new();
        s.put_ok(Cache, K1, 1);
        let d = s.del(Cache, K1);
        s.m.on_no_reply(d);
        assert_eq!(s.get(Cache, K1, Response::NotFound), Ok(()));
        assert_eq!(s.get(Cache, K1, val(1)), Ok(()));
    }

    // Round 4, finding 1: a NOT_FOUND that only a pending durable write can
    // explain proves that write took effect; an error reply for it afterwards
    // is INV-6.
    #[test]
    fn round4_1_not_found_proving_a_pending_write() {
        // A pending DELETE over a live v1.
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let d = s.del(Durable, K1);
        assert_eq!(s.get(Durable, K1, Response::NotFound), Ok(()));
        assert_eq!(inv(s.reply(d, Response::ErrFull)), "INV-6");

        // A pending PUT v2 that expired by the time of the GET reply, over a live v1.
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let p = s.send_full(put_op(Durable, K1, 2, 10), 1000, Phase::Ready, false);
        let g = s.send_full(get_op(Durable, K1), 1000, Phase::Ready, false);
        assert_eq!(s.reply_at(g, Response::NotFound, 1010), Ok(()));
        assert_eq!(inv(s.reply_at(p, Response::ErrFull, 1010)), "INV-6");

        // The pending write sits under an unknown chain and is still the only
        // write that reads NOT_FOUND.
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let d = s.del(Durable, K1);
        let lost = s.put(Durable, K1, 3);
        s.m.on_no_reply(lost);
        assert_eq!(s.get(Durable, K1, Response::NotFound), Ok(()));
        assert_eq!(inv(s.reply(d, Response::ErrFull)), "INV-6");
    }

    // Round 4, finding 1, controls: a NOT_FOUND that another state explains
    // does not mark the pending write.
    #[test]
    fn round4_1_not_found_explained_otherwise_marks_nothing() {
        // Durable DELETE on a key that is already empty.
        let mut s = Sim::new();
        let d = s.del(Durable, K1);
        assert_eq!(s.get(Durable, K1, Response::NotFound), Ok(()));
        assert_eq!(s.reply(d, Response::ErrFull), Ok(()));
        assert_eq!(s.get(Durable, K1, Response::NotFound), Ok(()));
        // Durable DELETE over a confirmed DELETE.
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let d1 = s.del(Durable, K1);
        assert_eq!(s.reply(d1, Response::Ok), Ok(()));
        let d2 = s.del(Durable, K1);
        assert_eq!(s.get(Durable, K1, Response::NotFound), Ok(()));
        assert_eq!(s.reply(d2, Response::ErrFull), Ok(()));
        // Expired PUT v2 over an expired v1.
        let mut s = Sim::new();
        let p1 = s.send_full(put_op(Durable, K1, 1, 5), 1000, Phase::Ready, false);
        assert_eq!(s.reply_at(p1, Response::Ok, 1000), Ok(()));
        let p2 = s.send_full(put_op(Durable, K1, 2, 10), 1000, Phase::Ready, false);
        let g = s.send_full(get_op(Durable, K1), 1000, Phase::Ready, false);
        assert_eq!(s.reply_at(g, Response::NotFound, 1010), Ok(()));
        assert_eq!(s.reply_at(p2, Response::ErrFull, 1010), Ok(()));
        // Cache loss during the run: an expired pending cache PUT over a live v1.
        let mut s = Sim::new();
        s.put_ok(Cache, K1, 1);
        let p = s.send_full(put_op(Cache, K1, 2, 10), 1000, Phase::Ready, false);
        let g = s.send_full(get_op(Cache, K1), 1000, Phase::Ready, false);
        assert_eq!(s.reply_at(g, Response::NotFound, 1010), Ok(()));
        assert_eq!(s.reply_at(p, Response::ErrFull, 1010), Ok(()));
        let g = s.send_full(get_op(Cache, K1), 1010, Phase::Ready, false);
        assert_eq!(s.reply_at(g, val(1), 1010), Ok(()));
    }

    // Round 4, finding 2: a DELETE sent outside Ready never takes effect,
    // also through a crash before its reply.
    #[test]
    fn round4_2_delete_outside_ready_never_takes_effect() {
        for phase in [Phase::Booting, Phase::Draining, Phase::Stopped] {
            let mut s = Sim::new();
            s.put_ok(Durable, K1, 1);
            let _d = s.send_full(del_op(Durable, K1), T, phase, false);
            s.m.on_crash();
            assert_eq!(
                inv(s.observe(Durable, K1, Response::NotFound)),
                "INV-1",
                "{phase:?}"
            );
            assert_eq!(s.observe(Durable, K1, val(1)), Ok(()), "{phase:?}");
        }
    }

    // Round 5, finding 1a: a waiting write that an earlier GET confirmed is
    // still marked once a later GET proves it.
    #[test]
    fn round5_1a_settled_pending_write_is_marked_when_proven_later() {
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 1);
        let d1 = s.del(Durable, K1);
        let d2 = s.del(Durable, K1);
        // d1 explains this NOT_FOUND as well: d2 is settled but not marked.
        assert_eq!(s.get(Durable, K1, Response::NotFound), Ok(()));
        assert_eq!(s.reply(d1, Response::ErrFull), Ok(()));
        // Now only d2 explains it.
        assert_eq!(s.get(Durable, K1, Response::NotFound), Ok(()));
        assert_eq!(inv(s.reply(d2, Response::ErrFull)), "INV-6");
    }

    // Round 5, finding 1b: with the matched write taken out, the unknown chain
    // under it and the write before that chain still count.
    #[test]
    fn round5_1b_unknown_chain_under_the_matched_write_counts() {
        let mut s = Sim::new();
        s.put_ok(Durable, K1, 0);
        let d0 = s.del(Durable, K1);
        assert_eq!(s.reply(d0, Response::Ok), Ok(()));
        let lost1 = s.put(Durable, K1, 1);
        s.m.on_no_reply(lost1);
        let d = s.del(Durable, K1);
        let lost3 = s.put(Durable, K1, 3);
        s.m.on_no_reply(lost3);
        // The confirmed DELETE under the lost PUT v1 explains this NOT_FOUND too.
        assert_eq!(s.get(Durable, K1, Response::NotFound), Ok(()));
        assert_eq!(s.reply(d, Response::ErrFull), Ok(()));
    }
}
