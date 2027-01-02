//! In-process embedded store driver for `emberkv-bench` (`docs/stages/stage-9.md`
//! T-9.1 criterion 4).
//!
//! Runs real `emberkv_core::shard::Shard` instances directly inside the load
//! generator process, with no TCP sockets and no shortcuts in the core. Each
//! shard lives on its own thread and reads time from `emberkv_uring::sys::now`.
//! File-backed mode (`--dir`) reuses `emberkv_uring::store::open_store` and
//! `emberkv_uring::Driver` (`with_file_embedded` / `run_embedded`).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use emberkv_core::api::{Action, Event, Op, Phase, Response, ShardConfig};
use emberkv_core::consts::{
    CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN, SEG_SIZE,
    SLOTS_PER_BUCKET,
};
use emberkv_core::shard::Shard;
use emberkv_hash::{key_hash, Class, KeyHash};
use emberkv_proto::Status;
use emberkv_uring::{store, sys, wake_pair, Driver, Waker};

/// Bytes in one GiB.
pub const GIB: f64 = 1_073_741_824.0;
/// Default RAM per shard when `--ram-gb` is omitted in embedded mode (64 MiB).
pub const DEFAULT_RAM_GB_PER_SHARD: f64 = 0.0625;
/// Maximum sleep while waiting for the next `WakeAt` tick, so shutdown stays
/// responsive.
const MAX_WAIT: Duration = Duration::from_millis(100);

/// Settings for `--embedded`.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddedCfg {
    /// Total RAM for record images across all shards, in GiB.
    pub ram_gb: f64,
    /// True when `--ram-gb` was explicitly supplied by the caller. When false
    /// in `--dir` mode without `--shards`, RAM scales with the store's actual
    /// shard count so multi-shard stores open with the default per-shard budget.
    pub ram_gb_explicit: bool,
    /// Number of shards (RAM-only mode; file-backed mode reads this from the superblocks).
    pub shards: u16,
    /// Optional expected shard count for file-backed mode (`--shards` with `--dir`).
    pub expected_shards: Option<u16>,
    /// Index sizing across the store (per shard is `ceil(max_keys / shards)`).
    pub max_keys: u64,
    /// Hash seed shared by all shards (RAM-only mode; file-backed mode reads this from the superblocks).
    pub hash_seed: u64,
    /// Fill `0..keys` before collecting baseline STATS and measuring.
    pub prefill: bool,
    /// Optional store directory for file-backed mode (created by `emberkv-server format`).
    pub dir: Option<PathBuf>,
}

/// Messages sent to a shard thread.
enum ShardMsg {
    WorkerRequest {
        worker: usize,
        op: Op,
    },
    OneShotRequest {
        op: Op,
        reply: mpsc::Sender<Response>,
    },
    Stats {
        reply: mpsc::Sender<String>,
    },
    Shutdown,
}

/// In-flight one-shot or `STATS` request keyed by `req_id` (conn 0).
enum PendingReply {
    OneShot(mpsc::Sender<Response>),
    Stats(mpsc::Sender<String>),
}

/// Sender paired with an optional cross-thread waker (for `io_uring` shards).
#[derive(Clone)]
struct ShardSender {
    tx: mpsc::Sender<ShardMsg>,
    waker: Option<Waker>,
}

impl ShardSender {
    fn send(&self, msg: ShardMsg) -> Result<(), mpsc::SendError<ShardMsg>> {
        self.tx.send(msg)?;
        if let Some(waker) = &self.waker {
            waker.wake();
        }
        Ok(())
    }

    fn wake(&self) {
        if let Some(waker) = &self.waker {
            waker.wake();
        }
    }
}

/// In-process multi-shard store; each shard runs on its own thread with no
/// shared state around the `Shard`.
pub struct EmbeddedStore {
    nshards: u16,
    ram_gb: f64,
    hash_seed: u64,
    senders: Vec<ShardSender>,
    worker_receivers: Vec<Option<Vec<mpsc::Receiver<Response>>>>,
    threads: Vec<JoinHandle<Result<(), String>>>,
    stopped: bool,
}

/// One worker's handle into an [`EmbeddedStore`]. Uses one pre-allocated reply
/// channel per shard so individual operations allocate no channels and a dead
/// shard closes its channel immediately instead of hanging behind live shards.
pub struct EmbeddedSession {
    worker: usize,
    nshards: u16,
    hash_seed: u64,
    last_shard: u16,
    senders: Vec<ShardSender>,
    reply_rxs: Vec<mpsc::Receiver<Response>>,
}

type WorkerChannels = (
    Vec<Vec<mpsc::Sender<Response>>>,
    Vec<Option<Vec<mpsc::Receiver<Response>>>>,
);

/// Builds one dedicated `(tx, rx)` pair per `(worker, shard)`. Each shard
/// thread receives only its own `Vec<mpsc::Sender<Response>>` so no other
/// shard keeps a dead shard's reply channel open.
fn make_worker_channels(workers: usize, nshards: usize) -> WorkerChannels {
    let mut shard_txs: Vec<Vec<mpsc::Sender<Response>>> =
        (0..nshards).map(|_| Vec::with_capacity(workers)).collect();
    let mut worker_rxs: Vec<Vec<mpsc::Receiver<Response>>> =
        (0..workers).map(|_| Vec::with_capacity(nshards)).collect();
    for worker_rx in &mut worker_rxs {
        for shard_tx in &mut shard_txs {
            let (tx, rx) = mpsc::channel();
            shard_tx.push(tx);
            worker_rx.push(rx);
        }
    }
    let worker_receivers = worker_rxs.into_iter().map(Some).collect();
    (shard_txs, worker_receivers)
}

fn stop_started(senders: &[ShardSender], threads: Vec<JoinHandle<Result<(), String>>>) {
    for sender in senders {
        let _ = sender.send(ShardMsg::Shutdown);
    }
    for handle in threads {
        let _ = handle.join();
    }
}

impl EmbeddedStore {
    /// Starts real `Shard` threads in-process.
    ///
    /// When `cfg.dir` is `Some`, opens, locks and checks the directory through
    /// `emberkv_uring::store::open_store` and runs each real `Shard` on its own
    /// thread through `emberkv_uring::Driver::with_file_embedded` and
    /// `Driver::run_embedded`.
    pub fn open(cfg: &EmbeddedCfg, workers: usize) -> Result<EmbeddedStore, String> {
        if !(cfg.ram_gb.is_finite() && cfg.ram_gb > 0.0) {
            return Err("--ram-gb must be a positive number".into());
        }
        if let Some(dir) = &cfg.dir {
            return Self::open_dir(
                dir,
                cfg.ram_gb,
                cfg.ram_gb_explicit,
                cfg.expected_shards,
                workers,
            );
        }
        if cfg.shards == 0 {
            return Err("--shards must be at least 1".into());
        }
        let ram_segs = (cfg.ram_gb * GIB / f64::from(cfg.shards) / f64::from(SEG_SIZE)).floor();
        let ram_segs = ram_segs as u32;
        if ram_segs < RAM_SEGS_MIN {
            return Err(format!(
                "--ram-gb {} gives {ram_segs} RAM segments per shard, below RAM_SEGS_MIN ({RAM_SEGS_MIN})",
                cfg.ram_gb
            ));
        }
        let per_shard_keys = cfg.max_keys.max(1).div_ceil(u64::from(cfg.shards));
        let nbuckets = u32::try_from(per_shard_keys.div_ceil(SLOTS_PER_BUCKET as u64))
            .unwrap_or(u32::MAX)
            .max(1);

        let (mut shard_txs, worker_receivers) =
            make_worker_channels(workers, usize::from(cfg.shards));
        let mut senders = Vec::with_capacity(usize::from(cfg.shards));
        let mut threads = Vec::with_capacity(usize::from(cfg.shards));
        for (shard_id, replies) in (0..cfg.shards).zip(shard_txs.drain(..)) {
            let shard_cfg = ShardConfig {
                shard_id,
                ram_segs,
                ram_only: true,
                nshards: cfg.shards,
                hash_seed: cfg.hash_seed,
                nbuckets,
                ckpt_d0_bytes: CKPT_D0_BYTES,
                ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
                ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
                no_ttl_classes: false,
            };
            let (tx, rx) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::channel();
            let handle = thread::spawn(move || shard_loop_ram(shard_cfg, rx, replies, ready_tx));
            match ready_rx.recv() {
                Ok(Ok(())) => {}
                Ok(Err(reason)) => {
                    drop(tx);
                    let _ = handle.join();
                    stop_started(&senders, threads);
                    return Err(format!("shard {shard_id} failed to open: {reason}"));
                }
                Err(_) => {
                    let _ = handle.join();
                    stop_started(&senders, threads);
                    return Err(format!("shard {shard_id} exited while opening"));
                }
            }
            senders.push(ShardSender { tx, waker: None });
            threads.push(handle);
        }

        Ok(EmbeddedStore {
            nshards: cfg.shards,
            ram_gb: cfg.ram_gb,
            hash_seed: cfg.hash_seed,
            senders,
            worker_receivers,
            threads,
            stopped: false,
        })
    }

    fn open_dir(
        dir: &Path,
        ram_gb: f64,
        ram_gb_explicit: bool,
        expected_shards: Option<u16>,
        workers: usize,
    ) -> Result<EmbeddedStore, String> {
        let effective_ram_gb = if !ram_gb_explicit && expected_shards.is_none() {
            let paths = store::list_shard_files(dir)?;
            if paths.is_empty() {
                ram_gb
            } else {
                ram_gb * paths.len() as f64
            }
        } else {
            ram_gb
        };
        let shards = store::open_store(dir, effective_ram_gb, false, false)?;
        let nshards = u16::try_from(shards.len())
            .map_err(|_| format!("too many shard files: {}", shards.len()))?;
        if let Some(want) = expected_shards {
            if nshards != want {
                return Err(format!(
                    "the store has {nshards} shard(s), expected {want} from --shards"
                ));
            }
        }
        let hash_seed = shards[0].cfg.hash_seed;

        let (mut shard_txs, worker_receivers) = make_worker_channels(workers, shards.len());
        let mut senders = Vec::with_capacity(shards.len());
        let mut threads = Vec::with_capacity(shards.len());
        let mut ready_rxs = Vec::with_capacity(shards.len());

        for (opened, worker_txs) in shards.into_iter().zip(shard_txs.drain(..)) {
            let shard_cfg = opened.cfg;
            let shard_id = shard_cfg.shard_id;
            let file = opened.file;
            let (tx, rx) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (waker, wake_rx) = match wake_pair() {
                Ok(pair) => pair,
                Err(e) => {
                    stop_started(&senders, threads);
                    return Err(format!("cannot create embedded wake pair: {e}"));
                }
            };
            let handle = thread::spawn(move || {
                shard_loop_file(file, shard_cfg, rx, wake_rx, worker_txs, ready_tx)
            });
            senders.push(ShardSender {
                tx,
                waker: Some(waker),
            });
            threads.push(handle);
            ready_rxs.push((shard_id, ready_rx));
        }

        let mut open_err = None;
        for (shard_id, ready_rx) in ready_rxs {
            match ready_rx.recv() {
                Ok(Ok(())) => {}
                Ok(Err(reason)) if open_err.is_none() => {
                    open_err = Some(format!("shard {shard_id} failed to open: {reason}"));
                }
                Ok(Err(_)) => {}
                Err(_) if open_err.is_none() => {
                    open_err = Some(format!("shard {shard_id} exited while opening"));
                }
                Err(_) => {}
            }
        }
        if let Some(err) = open_err {
            stop_started(&senders, threads);
            return Err(err);
        }

        Ok(EmbeddedStore {
            nshards,
            ram_gb: effective_ram_gb,
            hash_seed,
            senders,
            worker_receivers,
            threads,
            stopped: false,
        })
    }

    pub fn nshards(&self) -> u16 {
        self.nshards
    }

    pub fn ram_gb(&self) -> f64 {
        self.ram_gb
    }

    pub fn hash_seed(&self) -> u64 {
        self.hash_seed
    }

    /// Takes the pre-allocated session for worker `index`.
    pub fn take_session(&mut self, index: usize) -> EmbeddedSession {
        let reply_rxs = self.worker_receivers[index]
            .take()
            .expect("worker session already taken");
        EmbeddedSession {
            worker: index,
            nshards: self.nshards,
            hash_seed: self.hash_seed,
            last_shard: 0,
            senders: self.senders.clone(),
            reply_rxs,
        }
    }

    /// Routes one synchronous request outside worker threads (used for tests).
    pub fn call(&self, class: Class, key: &[u8], op: Op) -> Result<Response, String> {
        let shard =
            usize::from(KeyHash(key_hash(self.hash_seed, class.code(), key)).shard(self.nshards));
        let (tx, rx) = mpsc::channel();
        self.senders[shard]
            .send(ShardMsg::OneShotRequest { op, reply: tx })
            .map_err(|_| format!("shard {shard} is gone"))?;
        rx.recv().map_err(|_| format!("shard {shard} closed reply"))
    }

    /// Sends a batch of one-shot requests, waking each shard once after its
    /// messages are queued so durable PUTs commit together instead of one
    /// fsync per key.
    pub fn call_batch(&self, ops: Vec<(Class, Vec<u8>, Op)>) -> Result<Vec<Response>, String> {
        let mut rxs = Vec::with_capacity(ops.len());
        let mut touched = vec![false; self.senders.len()];
        for (class, key, op) in ops {
            let shard = usize::from(
                KeyHash(key_hash(self.hash_seed, class.code(), &key)).shard(self.nshards),
            );
            let (tx, rx) = mpsc::channel();
            self.senders[shard]
                .tx
                .send(ShardMsg::OneShotRequest { op, reply: tx })
                .map_err(|_| format!("shard {shard} is gone"))?;
            touched[shard] = true;
            rxs.push((shard, rx));
        }
        for (shard, was_touched) in touched.into_iter().enumerate() {
            if was_touched {
                self.senders[shard].wake();
            }
        }
        let mut replies = Vec::with_capacity(rxs.len());
        for (shard, rx) in rxs {
            replies.push(
                rx.recv()
                    .map_err(|_| format!("shard {shard} closed reply"))?,
            );
        }
        Ok(replies)
    }

    /// Collects the rendered `STATS` text of every shard in id order.
    pub fn stats_all(&self) -> Result<Vec<(u16, String)>, String> {
        let mut out = Vec::with_capacity(usize::from(self.nshards));
        for (idx, sender) in self.senders.iter().enumerate() {
            let (tx, rx) = mpsc::channel();
            sender
                .send(ShardMsg::Stats { reply: tx })
                .map_err(|_| format!("shard {idx} is gone"))?;
            let text = rx.recv().map_err(|_| format!("shard {idx} closed reply"))?;
            out.push((idx as u16, text));
        }
        Ok(out)
    }

    /// Sends `Shutdown` to every shard and joins all shard threads.
    pub fn shutdown(&mut self) -> Result<(), String> {
        if self.stopped {
            return Ok(());
        }
        self.stopped = true;
        for sender in &self.senders {
            let _ = sender.send(ShardMsg::Shutdown);
        }
        let mut first_err = None;
        for (idx, handle) in self.threads.drain(..).enumerate() {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) if first_err.is_none() => {
                    first_err = Some(format!("shard {idx}: {e}"));
                }
                Ok(Err(_)) => {}
                Err(_) if first_err.is_none() => {
                    first_err = Some(format!("shard {idx} panicked"));
                }
                Err(_) => {}
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

impl Drop for EmbeddedStore {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

impl EmbeddedSession {
    /// Number of shards in the embedded store.
    pub fn nshards(&self) -> u16 {
        self.nshards
    }

    /// The shard id (`0..nshards`) that owns `key` of `class`.
    pub fn shard_for(&self, class: Class, key: &[u8]) -> u16 {
        let h = KeyHash(key_hash(self.hash_seed, class.code(), key));
        h.shard(self.nshards)
    }

    /// The shard id routed to by the most recent call on this session.
    pub fn last_shard(&self) -> u16 {
        self.last_shard
    }

    fn shard_of(&self, class: Class, key: &[u8]) -> usize {
        usize::from(self.shard_for(class, key))
    }

    fn call(&mut self, class: Class, key: &[u8], op: Op) -> Result<Response, String> {
        let shard = self.shard_of(class, key);
        self.last_shard = shard as u16;
        self.senders[shard]
            .send(ShardMsg::WorkerRequest {
                worker: self.worker,
                op,
            })
            .map_err(|_| format!("shard {shard} is gone"))?;
        self.reply_rxs[shard]
            .recv()
            .map_err(|_| format!("shard {shard} closed reply"))
    }

    pub fn get(
        &mut self,
        class: Class,
        key: &[u8],
    ) -> Result<Result<Option<Vec<u8>>, Status>, String> {
        let resp = self.call(
            class,
            key,
            Op::Get {
                class,
                key: key.to_vec(),
            },
        )?;
        Ok(match resp {
            Response::Value(v) => Ok(Some(v)),
            Response::NotFound => Ok(None),
            other => Err(response_status(&other)),
        })
    }

    pub fn put(
        &mut self,
        class: Class,
        key: &[u8],
        value: &[u8],
        ttl_s: u32,
    ) -> Result<Result<(), Status>, String> {
        let resp = self.call(
            class,
            key,
            Op::Put {
                class,
                key: key.to_vec(),
                value: value.to_vec(),
                ttl_s,
            },
        )?;
        Ok(match resp {
            Response::Ok => Ok(()),
            other => Err(response_status(&other)),
        })
    }

    pub fn delete(&mut self, class: Class, key: &[u8]) -> Result<Result<(), Status>, String> {
        let resp = self.call(
            class,
            key,
            Op::Delete {
                class,
                key: key.to_vec(),
            },
        )?;
        Ok(match resp {
            Response::Ok => Ok(()),
            other => Err(response_status(&other)),
        })
    }
}

fn response_status(resp: &Response) -> Status {
    match resp {
        Response::Ok | Response::Value(_) | Response::Stats(_) => Status::Ok,
        Response::NotFound => Status::NotFound,
        Response::ErrFull => Status::ErrFull,
        Response::ErrTooLarge => Status::ErrTooLarge,
        Response::ErrBadRequest => Status::ErrBadRequest,
        Response::ErrWrongShard => Status::ErrWrongShard,
        Response::ErrCorrupt => Status::ErrCorrupt,
        Response::ErrShuttingDown => Status::ErrShuttingDown,
        Response::ErrNotReady => Status::ErrNotReady,
    }
}

fn deliver_reply(
    conn: u64,
    req_id: u32,
    resp: Response,
    pending: &mut BTreeMap<u32, PendingReply>,
    worker_replies: &[mpsc::Sender<Response>],
) {
    if conn == 0 {
        if let Some(slot) = pending.remove(&req_id) {
            match slot {
                PendingReply::OneShot(tx) => {
                    let _ = tx.send(resp);
                }
                PendingReply::Stats(tx) => {
                    if let Response::Stats(text) = resp {
                        let _ = tx.send(text);
                    }
                }
            }
        }
    } else if let Some(tx) = worker_replies.get((conn - 1) as usize) {
        let _ = tx.send(resp);
    }
}

/// Runs one file-backed `Shard` on its own thread through
/// `emberkv_uring::Driver::with_file_embedded` and `Driver::run_embedded`.
fn shard_loop_file(
    file: std::fs::File,
    cfg: ShardConfig,
    rx: mpsc::Receiver<ShardMsg>,
    wake_rx: emberkv_uring::WakeReceiver,
    worker_replies: Vec<mpsc::Sender<Response>>,
    ready_tx: mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    let mut driver =
        match Driver::with_file_embedded(file, move |now, out| Shard::open(cfg, now, out)) {
            Ok(d) => d,
            Err(e) => {
                let msg = e.to_string();
                let _ = ready_tx.send(Err(msg.clone()));
                return Err(msg);
            }
        };

    let mut ready_sent = false;
    let mut next_req_id = 1u32;
    let mut shutdown_sent = false;
    let pending: RefCell<BTreeMap<u32, PendingReply>> = RefCell::new(BTreeMap::new());

    let run_res = driver.run_embedded(
        wake_rx,
        |shard, events| {
            if !ready_sent && shard.phase() == Phase::Ready {
                ready_sent = true;
                let _ = ready_tx.send(Ok(()));
            }
            loop {
                match rx.try_recv() {
                    Ok(ShardMsg::WorkerRequest { worker, op }) => {
                        let req_id = next_req_id;
                        next_req_id = next_req_id.wrapping_add(1);
                        events.push(Event::Request {
                            conn: worker as u64 + 1,
                            req_id,
                            op,
                        });
                    }
                    Ok(ShardMsg::OneShotRequest { op, reply }) => {
                        let req_id = next_req_id;
                        next_req_id = next_req_id.wrapping_add(1);
                        pending
                            .borrow_mut()
                            .insert(req_id, PendingReply::OneShot(reply));
                        events.push(Event::Request {
                            conn: 0,
                            req_id,
                            op,
                        });
                    }
                    Ok(ShardMsg::Stats { reply }) => {
                        let req_id = next_req_id;
                        next_req_id = next_req_id.wrapping_add(1);
                        pending
                            .borrow_mut()
                            .insert(req_id, PendingReply::Stats(reply));
                        events.push(Event::Request {
                            conn: 0,
                            req_id,
                            op: Op::Stats,
                        });
                    }
                    Ok(ShardMsg::Shutdown) => {
                        if !shutdown_sent {
                            shutdown_sent = true;
                            events.push(Event::Shutdown);
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        if !shutdown_sent {
                            shutdown_sent = true;
                            events.push(Event::Shutdown);
                        }
                        break;
                    }
                }
            }
        },
        |conn, req_id, resp| {
            deliver_reply(
                conn,
                req_id,
                resp,
                &mut pending.borrow_mut(),
                &worker_replies,
            );
        },
    );

    if let Err(e) = run_res {
        let msg = e.to_string();
        if !ready_sent {
            let _ = ready_tx.send(Err(msg.clone()));
        }
        return Err(msg);
    }
    Ok(())
}

/// Runs one RAM-only `Shard` on its own thread, following `docs/architecture.md`
/// section 4.3: handle event(s), tick once, execute emitted actions.
fn shard_loop_ram(
    cfg: ShardConfig,
    rx: mpsc::Receiver<ShardMsg>,
    worker_replies: Vec<mpsc::Sender<Response>>,
    ready_tx: mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    let mut actions = Vec::new();
    let mut shard = Shard::open(cfg, sys::now(), &mut actions);
    for a in actions.drain(..) {
        if let Action::Fatal { reason } = a {
            let _ = ready_tx.send(Err(reason.clone()));
            return Err(reason);
        }
    }
    if shard.phase() != Phase::Ready {
        let reason = format!(
            "RAM-only shard opened in unexpected phase {:?}",
            shard.phase()
        );
        let _ = ready_tx.send(Err(reason.clone()));
        return Err(reason);
    }
    let _ = ready_tx.send(Ok(()));

    let mut next_req_id = 1u32;
    let mut wake_at: Option<u64> = None;
    let mut pending: BTreeMap<u32, PendingReply> = BTreeMap::new();
    let mut stopping = false;

    loop {
        let wait = match wake_at {
            Some(deadline) => {
                let now_ns = sys::now().mono_ns;
                if now_ns >= deadline {
                    Duration::ZERO
                } else {
                    Duration::from_nanos(deadline - now_ns).min(MAX_WAIT)
                }
            }
            None => MAX_WAIT,
        };
        match rx.recv_timeout(wait) {
            Ok(ShardMsg::WorkerRequest { worker, op }) => {
                let req_id = next_req_id;
                next_req_id = next_req_id.wrapping_add(1);
                shard.handle(
                    sys::now(),
                    Event::Request {
                        conn: worker as u64 + 1,
                        req_id,
                        op,
                    },
                    &mut actions,
                );
            }
            Ok(ShardMsg::OneShotRequest { op, reply }) => {
                let req_id = next_req_id;
                next_req_id = next_req_id.wrapping_add(1);
                pending.insert(req_id, PendingReply::OneShot(reply));
                shard.handle(
                    sys::now(),
                    Event::Request {
                        conn: 0,
                        req_id,
                        op,
                    },
                    &mut actions,
                );
            }
            Ok(ShardMsg::Stats { reply }) => {
                let _ = reply.send(shard.stats().render());
            }
            Ok(ShardMsg::Shutdown) => {
                stopping = true;
                shard.handle(sys::now(), Event::Shutdown, &mut actions);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stopping = true;
                shard.handle(sys::now(), Event::Shutdown, &mut actions);
            }
        }

        if shard.phase() != Phase::Stopped {
            shard.tick(sys::now(), &mut actions);
        }

        wake_at = None;
        let mut stopped = false;
        for action in actions.drain(..) {
            match action {
                Action::Reply { conn, req_id, resp } => {
                    deliver_reply(conn, req_id, resp, &mut pending, &worker_replies);
                }
                Action::WakeAt { mono_ns } => {
                    wake_at = Some(wake_at.map_or(mono_ns, |cur| cur.min(mono_ns)));
                }
                Action::Stopped => stopped = true,
                Action::Fatal { reason } => return Err(reason),
                Action::Read { .. }
                | Action::Write { .. }
                | Action::Sync { .. }
                | Action::Trim { .. } => {
                    return Err("RAM-only embedded shard emitted unexpected file I/O".into());
                }
            }
        }
        if stopped || (stopping && shard.phase() == Phase::Stopped) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::os::unix::fs::FileExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    use emberkv_core::api::IoBuf;
    use emberkv_core::consts::SEG_BASE;
    use emberkv_core::superblock::{format, FormatConfig};
    use emberkv_core::types::Time;

    fn cfg(shards: u16) -> EmbeddedCfg {
        EmbeddedCfg {
            ram_gb: 0.016 * f64::from(shards),
            ram_gb_explicit: true,
            shards,
            expected_shards: None,
            max_keys: 1000,
            hash_seed: 0x1234,
            prefill: false,
            dir: None,
        }
    }

    fn dir_cfg(dir: PathBuf) -> EmbeddedCfg {
        EmbeddedCfg {
            ram_gb: 0.0625,
            ram_gb_explicit: true,
            shards: 1,
            expected_shards: None,
            max_keys: 1,
            hash_seed: 0,
            prefill: false,
            dir: Some(dir),
        }
    }

    fn dir_cfg_shards(dir: PathBuf, shards: u16, expected_shards: Option<u16>) -> EmbeddedCfg {
        EmbeddedCfg {
            ram_gb: 0.0625 * f64::from(shards),
            ram_gb_explicit: true,
            shards,
            expected_shards,
            max_keys: 1,
            hash_seed: 0,
            prefill: false,
            dir: Some(dir),
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../target")
                .join(format!(
                    "emberkv-bench-embedded-{name}-{}-{id}",
                    std::process::id()
                ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Writes a valid formatted shard file matching `emberkv-server format`.
    fn format_shard_file(dir: &Path, shard_id: u16, nshards: u16, ssd_segs: u32, nbuckets: u32) {
        let path = store::shard_path(dir, shard_id);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("create shard file");
        let len = SEG_BASE + u64::from(ssd_segs) * u64::from(SEG_SIZE);
        sys::allocate(&file, len).expect("allocate shard file");
        let fcfg = FormatConfig {
            shard_id,
            nshards,
            ssd_segs,
            nbuckets,
        };
        let mut actions = Vec::new();
        format(
            &fcfg,
            // One id for every shard: a store never mixes them.
            [0x5A; 16],
            0xCAFE_BABE,
            Time {
                mono_ns: 0,
                wall_s: 1_700_000_000,
            },
            &mut actions,
        );
        for action in actions {
            match action {
                Action::Write {
                    offset,
                    buf: IoBuf::Owned(buf),
                    ..
                } => file.write_all_at(buf.as_slice(), offset).expect("write sb"),
                Action::Sync { .. } => file.sync_all().expect("sync sb"),
                other => panic!("unexpected format action: {other:?}"),
            }
        }
        file.sync_all().expect("final sync");
    }

    /// Runs `body` on its own thread and fails the test when it has not
    /// finished by the deadline: a wrong reply channel only hangs a worker.
    fn within_deadline(name: &str, body: impl FnOnce() + Send + 'static) {
        let (done_tx, done_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            body();
            let _ = done_tx.send(());
        });
        match done_rx.recv_timeout(Duration::from_secs(30)) {
            Ok(()) => handle.join().expect("body thread"),
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("{name}: no result after 30 s"),
            Err(mpsc::RecvTimeoutError::Disconnected) => match handle.join() {
                Err(panic) => std::panic::resume_unwind(panic),
                Ok(()) => panic!("{name}: the body ended without a result"),
            },
        }
    }

    #[test]
    fn embedded_ram_only_runs_multi_shard_in_process_without_tcp() {
        within_deadline("multi shard", multi_shard_body);
    }

    fn multi_shard_body() {
        let mut store = EmbeddedStore::open(&cfg(4), 1).expect("open");
        let mut s = store.take_session(0);
        for i in 0..200u64 {
            let k = format!("key-{i:04}");
            let v = format!("val-{i:04}");
            assert_eq!(
                s.put(Class::Cache, k.as_bytes(), v.as_bytes(), 0)
                    .expect("ipc"),
                Ok(())
            );
        }
        for i in 0..200u64 {
            let k = format!("key-{i:04}");
            let v = format!("val-{i:04}");
            assert_eq!(
                s.get(Class::Cache, k.as_bytes()).expect("ipc"),
                Ok(Some(v.into_bytes()))
            );
        }
        let stats = store.stats_all().expect("stats");
        assert_eq!(stats.len(), 4);
        let total_puts: u64 = stats
            .iter()
            .map(|(_, text)| {
                text.lines()
                    .find_map(|l| l.strip_prefix("put_cache="))
                    .expect("put_cache")
                    .parse::<u64>()
                    .expect("num")
            })
            .sum();
        assert_eq!(total_puts, 200);
        // Keys spread across more than one shard.
        let active_shards = stats
            .iter()
            .filter(|(_, text)| {
                text.lines()
                    .find_map(|l| l.strip_prefix("put_cache="))
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0)
                    > 0
            })
            .count();
        assert!(active_shards > 1, "active_shards={active_shards}");
        store.shutdown().expect("shutdown");
    }

    #[test]
    fn embedded_dir_rejects_empty_directory() {
        let tmp = TempDir::new("empty");
        let err = match EmbeddedStore::open(&dir_cfg(tmp.0.clone()), 1) {
            Ok(_) => panic!("expected error for empty directory"),
            Err(e) => e,
        };
        assert!(err.contains("holds no store"), "{err}");
    }

    #[test]
    fn embedded_dir_rejects_store_in_use() {
        let tmp = TempDir::new("locked");
        format_shard_file(&tmp.0, 0, 1, 64, 143);
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .open(store::shard_path(&tmp.0, 0))
            .expect("open shard file");
        holder.try_lock().expect("lock shard file");
        let err = match EmbeddedStore::open(&dir_cfg(tmp.0.clone()), 1) {
            Ok(_) => panic!("expected error for locked store"),
            Err(e) => e,
        };
        assert!(err.contains("in use"), "{err}");
    }

    #[test]
    fn embedded_dir_runs_multi_shard_roundtrip_and_checks_expected_shards() {
        let tmp = TempDir::new("multi-shard-dir");
        let nshards = 4u16;
        for id in 0..nshards {
            format_shard_file(&tmp.0, id, nshards, 48, 256);
        }

        // Mismatched --shards is rejected clearly before spawning shard threads.
        let err = match EmbeddedStore::open(&dir_cfg_shards(tmp.0.clone(), 2, Some(2)), 1) {
            Ok(_) => panic!("expected error for mismatched shard count"),
            Err(e) => e,
        };
        assert!(
            err.contains("4 shard(s)") && err.contains("expected 2"),
            "{err}"
        );

        let keys = 400u64;
        {
            let mut st = EmbeddedStore::open(&dir_cfg_shards(tmp.0.clone(), nshards, Some(4)), 1)
                .expect("open 4-shard store");
            assert_eq!(st.nshards(), nshards);
            assert_eq!(st.hash_seed(), 0xCAFE_BABE);
            let mut s = st.take_session(0);
            let mut expected_per_shard = vec![0u64; usize::from(nshards)];
            for i in 0..keys {
                let k = format!("ms-{i:04}");
                let v = format!("val-{i:04}");
                let target = KeyHash(key_hash(
                    st.hash_seed(),
                    Class::Durable.code(),
                    k.as_bytes(),
                ))
                .shard(nshards);
                expected_per_shard[usize::from(target)] += 1;
                assert_eq!(
                    s.put(Class::Durable, k.as_bytes(), v.as_bytes(), 0)
                        .expect("ipc"),
                    Ok(())
                );
                assert_eq!(s.last_shard(), target);
            }
            let stats = st.stats_all().expect("stats");
            assert_eq!(stats.len(), usize::from(nshards));
            let mut seen_per_shard = Vec::new();
            for (idx, (shard_id, text)) in stats.iter().enumerate() {
                assert_eq!(*shard_id, idx as u16);
                let puts: u64 = text
                    .lines()
                    .find_map(|l| l.strip_prefix("put_durable="))
                    .expect("put_durable")
                    .parse()
                    .expect("num");
                seen_per_shard.push(puts);
            }
            assert_eq!(seen_per_shard, expected_per_shard);
            assert_eq!(seen_per_shard.iter().sum::<u64>(), keys);
            assert!(
                seen_per_shard.iter().all(|&c| c > 0),
                "expected every shard to receive keys: {seen_per_shard:?}"
            );
            st.shutdown().expect("graceful shutdown");
        }

        // Reopen without specifying expected_shards (discovered from superblocks).
        {
            let mut st = EmbeddedStore::open(&dir_cfg_shards(tmp.0.clone(), nshards, None), 1)
                .expect("reopen 4-shard store");
            assert_eq!(st.nshards(), nshards);
            let mut s = st.take_session(0);
            for i in 0..keys {
                let k = format!("ms-{i:04}");
                let v = format!("val-{i:04}");
                assert_eq!(
                    s.get(Class::Durable, k.as_bytes()).expect("ipc"),
                    Ok(Some(v.into_bytes()))
                );
            }
            st.shutdown().expect("graceful shutdown");
        }
    }

    #[test]
    fn embedded_dir_multi_shard_prefill_loads_every_key_once_and_sums_counters() {
        let tmp = TempDir::new("multi-shard-prefill");
        let nshards = 4u16;
        for id in 0..nshards {
            format_shard_file(&tmp.0, id, nshards, 48, 512);
        }
        let report_path = tmp.0.join("report.txt");
        let keys = 600u64;
        let mut stdout = Vec::new();
        crate::run(
            &[
                "ycsb",
                "--workload",
                "a",
                "--embedded",
                "--dir",
                tmp.0.to_str().unwrap(),
                "--shards",
                "4",
                "--ram-gb",
                "0.25",
                "--keys",
                "600",
                "--key-size",
                "16",
                "--value-size",
                "64",
                "--seconds",
                "0.2",
                "--fixed-warmup-seconds",
                "0.05",
                "--conns",
                "4",
                "--class",
                "durable",
                "--out",
                report_path.to_str().unwrap(),
            ]
            .map(String::from),
            &mut stdout,
        )
        .expect("4-shard ycsb run");

        let stdout_text = String::from_utf8(stdout).expect("utf8");
        assert!(stdout_text.contains("ops_per_s="), "{stdout_text}");

        let text = fs::read_to_string(&report_path).expect("report");
        assert!(text.contains("shards=4\n"), "{text}");

        // Every shard has stats_before and stats_after; verify prefill loaded
        // every key 0..keys exactly once across shards (plus warm-up overwrites
        // do not change the key set, so reopen and verify all 600 keys exist).
        let mut expected_keys = vec![0u64; usize::from(nshards)];
        for i in 0..keys {
            let k = crate::workload::key_for(i, 16);
            let s = KeyHash(key_hash(0xCAFE_BABE, Class::Durable.code(), &k)).shard(nshards);
            expected_keys[usize::from(s)] += 1;
        }
        assert_eq!(expected_keys.iter().sum::<u64>(), keys);

        let result_sec = text
            .split("[result]\n")
            .nth(1)
            .expect("result")
            .split("\n[")
            .next()
            .unwrap();
        let field = |sec: &str, name: &str| -> String {
            sec.lines()
                .find_map(|l| l.strip_prefix(&format!("{name}=")))
                .unwrap_or_else(|| panic!("missing {name} in:\n{sec}"))
                .to_string()
        };
        let ops: u64 = field(result_sec, "ops").parse().expect("ops");
        assert!(ops > 0);
        let cpu_user_s = field(result_sec, "cpu_user_s");
        let cpu_sys_s = field(result_sec, "cpu_sys_s");
        let cpu_s = field(result_sec, "cpu_s");
        let parse_us = |s: &str| -> u64 {
            let (sec, frac) = s.split_once('.').expect("decimal");
            assert_eq!(frac.len(), 6);
            sec.parse::<u64>().unwrap() * 1_000_000 + frac.parse::<u64>().unwrap()
        };
        assert_eq!(
            parse_us(&cpu_user_s) + parse_us(&cpu_sys_s),
            parse_us(&cpu_s)
        );

        // Sum of per-shard ops must equal total ops, and every shard must have
        // stats_before and stats_after whose summed SSD byte deltas equal
        // measure_ssd_bytes_written.
        let per_shard_sec = text
            .split("[per_shard]\n")
            .nth(1)
            .expect("per_shard")
            .split("\n[")
            .next()
            .unwrap();
        let shard_ops_sum: u64 = (0..nshards)
            .map(|s| {
                field(per_shard_sec, &format!("shard_{s}_ops"))
                    .parse::<u64>()
                    .expect("shard ops")
            })
            .sum();
        assert_eq!(shard_ops_sum, ops);

        let ssd_sum_in = |tag: &str| -> u64 {
            let mut sum = 0u64;
            for s in 0..nshards {
                let header = format!("[{tag}:shard={s}]\n");
                let sec = text
                    .split(&header)
                    .nth(1)
                    .unwrap_or_else(|| panic!("missing {header}"))
                    .split("\n[")
                    .next()
                    .unwrap();
                for counter in [
                    "ssd_bytes_d0",
                    "ssd_bytes_d1",
                    "ssd_bytes_d2",
                    "ssd_bytes_c",
                    "ssd_bytes_ckpt",
                ] {
                    sum += field(sec, counter).parse::<u64>().expect(counter);
                }
            }
            sum
        };
        let expected_ssd_delta = ssd_sum_in("stats_after") - ssd_sum_in("stats_before");
        let reported_ssd_delta: u64 = field(result_sec, "measure_ssd_bytes_written")
            .parse()
            .expect("measure_ssd_bytes_written");
        assert_eq!(reported_ssd_delta, expected_ssd_delta);

        // Reopen with --no-prefill and verify every key 0..keys is present and
        // matches its deterministic value, and verify each shard holds exactly
        // the routed key count via a separate prefill-only check.
        let mut st =
            EmbeddedStore::open(&dir_cfg_shards(tmp.0.clone(), nshards, Some(4)), 1).expect("open");
        let mut sess = st.take_session(0);
        for i in 0..keys {
            let k = crate::workload::key_for(i, 16);
            let want = crate::workload::value_for(i, 64);
            assert_eq!(
                sess.get(Class::Durable, &k).expect("get"),
                Ok(Some(want)),
                "missing or wrong value for key {i}"
            );
        }
        st.shutdown().expect("shutdown");

        // Also verify prefill-only (workload C, 1 op) puts every key 0..keys
        // exactly once on its routed shard.
        let tmp2 = TempDir::new("multi-shard-prefill-exact");
        for id in 0..nshards {
            format_shard_file(&tmp2.0, id, nshards, 48, 512);
        }
        let report2 = tmp2.0.join("load-report.txt");
        crate::run(
            &[
                "ycsb",
                "--workload",
                "c",
                "--embedded",
                "--dir",
                tmp2.0.to_str().unwrap(),
                "--shards",
                "4",
                "--ram-gb",
                "0.25",
                "--keys",
                "600",
                "--key-size",
                "16",
                "--value-size",
                "64",
                "--zipf",
                "0",
                "--conns",
                "1",
                "--ops",
                "1",
                "--class",
                "durable",
                "--out",
                report2.to_str().unwrap(),
            ]
            .map(String::from),
            &mut Vec::new(),
        )
        .expect("prefill-only run");
        let text2 = fs::read_to_string(&report2).expect("load report");
        let mut prefill_puts = Vec::new();
        for s in 0..nshards {
            let header = format!("[stats_before:shard={s}]\n");
            let sec = text2
                .split(&header)
                .nth(1)
                .expect("stats_before")
                .split("\n[")
                .next()
                .unwrap();
            let puts: u64 = field(sec, "put_durable").parse().expect("put_durable");
            let commits: u64 = field(sec, "commit_records")
                .parse()
                .expect("commit_records");
            assert_eq!(puts, commits);
            prefill_puts.push(puts);
        }
        assert_eq!(prefill_puts, expected_keys);
        assert_eq!(prefill_puts.iter().sum::<u64>(), keys);
    }

    #[test]
    fn embedded_dir_open_write_shutdown_reopen_read_back() {
        let tmp = TempDir::new("roundtrip");
        format_shard_file(&tmp.0, 0, 1, 64, 143);

        {
            let mut st = EmbeddedStore::open(&dir_cfg(tmp.0.clone()), 1).expect("open store");
            assert_eq!(st.nshards(), 1);
            assert_eq!(st.hash_seed(), 0xCAFE_BABE);
            let mut s = st.take_session(0);
            for i in 0..50u64 {
                let k = format!("dur-{i:04}");
                let v = format!("val-{i:04}");
                assert_eq!(
                    s.put(Class::Durable, k.as_bytes(), v.as_bytes(), 0)
                        .expect("ipc"),
                    Ok(())
                );
            }
            let stats = st.stats_all().expect("stats");
            assert_eq!(stats.len(), 1);
            assert!(stats[0].1.contains("put_durable=50"), "{}", stats[0].1);
            st.shutdown().expect("graceful shutdown");
        }

        {
            let mut st = EmbeddedStore::open(&dir_cfg(tmp.0.clone()), 1).expect("reopen store");
            let mut s = st.take_session(0);
            for i in 0..50u64 {
                let k = format!("dur-{i:04}");
                let v = format!("val-{i:04}");
                assert_eq!(
                    s.get(Class::Durable, k.as_bytes()).expect("ipc"),
                    Ok(Some(v.into_bytes()))
                );
            }
            st.shutdown().expect("graceful shutdown");
        }
    }

    #[test]
    fn embedded_rejects_too_little_ram() {
        let c = EmbeddedCfg {
            ram_gb: 0.001,
            ..cfg(1)
        };
        let err = match EmbeddedStore::open(&c, 1) {
            Ok(_) => panic!("expected error for tiny ram"),
            Err(e) => e,
        };
        assert!(err.contains("RAM_SEGS_MIN"), "{err}");
    }

    // Finding 4: when one shard thread dies in a multi-shard RAM-only store,
    // workers waiting on that shard must get an error immediately instead of
    // hanging because live shards hold clones of the reply sender.
    #[test]
    fn embedded_dead_shard_returns_error_instead_of_hanging_worker() {
        let nshards = 2u16;
        let hash_seed = 0x1234u64;
        let (mut shard_txs, mut worker_receivers) = make_worker_channels(1, usize::from(nshards));
        let replies0 = shard_txs.remove(0);
        let replies1 = shard_txs.remove(0);

        let (tx0, rx0) = mpsc::channel::<ShardMsg>();
        let (tx1, rx1) = mpsc::channel::<ShardMsg>();
        let (ready1_tx, ready1_rx) = mpsc::channel();

        // Shard 0 exits on its first worker request without replying.
        let h0 = thread::spawn(move || {
            let _replies = replies0;
            let _ = rx0.recv();
            Err::<(), String>("injected shard 0 failure".into())
        });
        // Shard 1 stays alive running the real RAM-only shard loop.
        let shard1_cfg = ShardConfig {
            shard_id: 1,
            ram_segs: 16,
            ram_only: true,
            nshards,
            hash_seed,
            nbuckets: 100,
            ckpt_d0_bytes: CKPT_D0_BYTES,
            ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
            ckpt_pages_per_tick: CKPT_PAGES_PER_TICK,
            no_ttl_classes: false,
        };
        let h1 = thread::spawn(move || shard_loop_ram(shard1_cfg, rx1, replies1, ready1_tx));
        assert_eq!(ready1_rx.recv().expect("ready1"), Ok(()));

        // Pick a key that routes to shard 0.
        let key0 = (0u64..)
            .map(|i| format!("k-{i}").into_bytes())
            .find(|k| KeyHash(key_hash(hash_seed, Class::Cache.code(), k)).shard(nshards) == 0)
            .expect("key routing to shard 0");

        let mut session = EmbeddedSession {
            worker: 0,
            nshards,
            hash_seed,
            last_shard: 0,
            senders: vec![
                ShardSender {
                    tx: tx0,
                    waker: None,
                },
                ShardSender {
                    tx: tx1.clone(),
                    waker: None,
                },
            ],
            reply_rxs: worker_receivers[0].take().expect("worker 0 rx"),
        };

        let (done_tx, done_rx) = mpsc::channel();
        let worker_thread = thread::spawn(move || {
            let res = session.get(Class::Cache, &key0);
            let _ = done_tx.send(res);
        });

        let res = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker hung after shard 0 died");
        assert!(
            res.is_err(),
            "expected error from dead shard 0, got {res:?}"
        );
        let _ = tx1.send(ShardMsg::Shutdown);
        let _ = worker_thread.join();
        let _ = h0.join();
        assert_eq!(h1.join().expect("shard 1 join"), Ok(()));
    }

    // Finding 5: batched durable prefill commits far fewer times than one
    // commit per key.
    #[test]
    fn embedded_dir_call_batch_commits_durable_keys_in_batches() {
        let tmp = TempDir::new("batch-prefill");
        format_shard_file(&tmp.0, 0, 1, 64, 512);
        let mut st = EmbeddedStore::open(&dir_cfg(tmp.0.clone()), 1).expect("open store");
        let n = 100u64;
        let ops: Vec<(Class, Vec<u8>, Op)> = (0..n)
            .map(|i| {
                let key = format!("batch-{i:04}").into_bytes();
                let value = format!("val-{i:04}").into_bytes();
                (
                    Class::Durable,
                    key.clone(),
                    Op::Put {
                        class: Class::Durable,
                        key,
                        value,
                        ttl_s: 0,
                    },
                )
            })
            .collect();
        let replies = st.call_batch(ops).expect("call_batch");
        assert_eq!(replies.len(), n as usize);
        assert!(replies.iter().all(|r| *r == Response::Ok));
        let stats = st.stats_all().expect("stats");
        let commits: u64 = stats[0]
            .1
            .lines()
            .find_map(|l| l.strip_prefix("commits="))
            .expect("commits")
            .parse()
            .expect("num");
        let commit_records: u64 = stats[0]
            .1
            .lines()
            .find_map(|l| l.strip_prefix("commit_records="))
            .expect("commit_records")
            .parse()
            .expect("num");
        assert_eq!(commit_records, n);
        assert!(
            commits < n / 2,
            "expected batched commits for {n} durable PUTs, got {commits} commits"
        );
        st.shutdown().expect("shutdown");
    }

    // Kills P5: durable PUTs acknowledged by embedded --dir must already be
    // stable on disk even if the process exits immediately without shutdown().
    #[test]
    fn embedded_dir_put_persists_without_shutdown() {
        const ENV: &str = "EMBERKV_TEST_CRASH_DIR";
        const KEYS: u64 = 20;
        if let Ok(dir) = std::env::var(ENV) {
            let mut st =
                EmbeddedStore::open(&dir_cfg(PathBuf::from(dir)), 1).expect("open child store");
            let mut s = st.take_session(0);
            for i in 0..KEYS {
                let k = format!("crash-{i:04}");
                let v = format!("val-{i:04}");
                assert_eq!(
                    s.put(Class::Durable, k.as_bytes(), v.as_bytes(), 0)
                        .expect("ipc"),
                    Ok(())
                );
            }
            // Exit immediately without running Drop or shutdown() so only
            // writes actually persisted before Action::Reply survive.
            std::process::exit(0);
        }

        let tmp = TempDir::new("crash-persist");
        format_shard_file(&tmp.0, 0, 1, 64, 143);
        let status = std::process::Command::new(std::env::current_exe().expect("current_exe"))
            .args([
                "--exact",
                "embedded::tests::embedded_dir_put_persists_without_shutdown",
                "--nocapture",
            ])
            .env(ENV, &tmp.0)
            .status()
            .expect("spawn child");
        assert!(status.success(), "child exited with {status}");

        let mut st = EmbeddedStore::open(&dir_cfg(tmp.0.clone()), 1).expect("reopen store");
        let mut s = st.take_session(0);
        for i in 0..KEYS {
            let k = format!("crash-{i:04}");
            let v = format!("val-{i:04}");
            assert_eq!(
                s.get(Class::Durable, k.as_bytes()).expect("ipc"),
                Ok(Some(v.into_bytes())),
                "key {k} did not survive exit without shutdown"
            );
        }
        st.shutdown().expect("shutdown");
    }

    // Also catches an early Ok(()) reply on invalid PUTs in both RAM-only and
    // file-backed modes (P5).
    #[test]
    fn embedded_put_returns_core_rejection_status() {
        let too_big = vec![0u8; emberkv_hash::VAL_MAX + 1];
        let mut ram = EmbeddedStore::open(&cfg(1), 1).expect("open ram");
        let mut rs = ram.take_session(0);
        assert_eq!(
            rs.put(Class::Cache, b"big", &too_big, 0).expect("ipc"),
            Err(Status::ErrTooLarge)
        );
        ram.shutdown().expect("shutdown ram");

        let tmp = TempDir::new("reject-put");
        format_shard_file(&tmp.0, 0, 1, 64, 143);
        let mut disk = EmbeddedStore::open(&dir_cfg(tmp.0.clone()), 1).expect("open dir");
        let mut ds = disk.take_session(0);
        assert_eq!(
            ds.put(Class::Durable, b"big", &too_big, 0).expect("ipc"),
            Err(Status::ErrTooLarge)
        );
        disk.shutdown().expect("shutdown dir");
    }

    // Review 2: the prefill of `run` (not only `call_batch`) must commit
    // durable keys in batches (finding 5).
    #[test]
    fn run_prefill_of_durable_keys_commits_in_batches() {
        let tmp = TempDir::new("rv2-prefill-batches");
        format_shard_file(&tmp.0, 0, 1, 64, 512);
        let out = tmp.0.join("report.txt");
        let keys = 300u64;
        crate::run(
            &[
                "ycsb",
                "--workload",
                "c",
                "--embedded",
                "--dir",
                tmp.0.to_str().unwrap(),
                "--keys",
                "300",
                "--seconds",
                "0.1",
                "--conns",
                "1",
                "--class",
                "durable",
                "--out",
                out.to_str().unwrap(),
            ]
            .map(String::from),
            &mut Vec::new(),
        )
        .expect("run");
        let text = fs::read_to_string(&out).expect("report");
        let before = text
            .split("[stats_before:shard=0]\n")
            .nth(1)
            .expect("before");
        let before = before.split("[stats_after").next().unwrap();
        let get = |name: &str| -> u64 {
            before
                .lines()
                .find_map(|l| l.strip_prefix(name))
                .expect(name)
                .parse()
                .expect("number")
        };
        assert_eq!(get("commit_records="), keys);
        assert!(
            get("commits=") < keys / 4,
            "prefill commits: {}",
            get("commits=")
        );
    }

    #[test]
    fn run_multi_shard_dir_without_ram_gb_scales_default_ram() {
        let tmp = TempDir::new("t918-implicit-ram");
        for s in 0..4u16 {
            format_shard_file(&tmp.0, s, 4, 64, 512);
        }
        let out = tmp.0.join("report.txt");
        crate::run(
            &[
                "ycsb",
                "--workload",
                "c",
                "--embedded",
                "--dir",
                tmp.0.to_str().unwrap(),
                "--keys",
                "20",
                "--seconds",
                "0.1",
                "--conns",
                "1",
                "--class",
                "durable",
                "--out",
                out.to_str().unwrap(),
            ]
            .map(String::from),
            &mut Vec::new(),
        )
        .expect("run multi-shard dir without --ram-gb or --shards");
        let text = fs::read_to_string(&out).expect("report");
        assert!(text.contains("shards=4\n"), "{text}");
        assert!(text.contains("ram_gb=0.25\n"), "{text}");
    }
}
