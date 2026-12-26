//! In-process embedded store driver for `emberkv-bench` (`docs/stages/stage-9.md`
//! T-9.1 criterion 4).
//!
//! Runs real `emberkv_core::shard::Shard` instances directly inside the load
//! generator process, with no TCP sockets and no shortcuts in the core. Each
//! shard lives on its own thread and reads time from `emberkv_uring::sys::now`.

use std::path::PathBuf;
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
use emberkv_uring::sys;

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
    /// Number of shards.
    pub shards: u16,
    /// Index sizing across the store (per shard is `ceil(max_keys / shards)`).
    pub max_keys: u64,
    /// Hash seed shared by all shards.
    pub hash_seed: u64,
    /// Fill `0..keys` before collecting baseline STATS and measuring.
    pub prefill: bool,
    /// Optional store directory for file-backed mode (requires T-4.5).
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

/// In-process multi-shard store; each shard runs on its own thread with no
/// shared state around the `Shard`.
pub struct EmbeddedStore {
    nshards: u16,
    hash_seed: u64,
    senders: Vec<mpsc::Sender<ShardMsg>>,
    worker_receivers: Vec<Option<mpsc::Receiver<Response>>>,
    threads: Vec<JoinHandle<Result<(), String>>>,
    stopped: bool,
}

/// One worker's handle into an [`EmbeddedStore`]. Uses a pre-allocated reply
/// channel so individual operations allocate no channels.
pub struct EmbeddedSession {
    worker: usize,
    nshards: u16,
    hash_seed: u64,
    senders: Vec<mpsc::Sender<ShardMsg>>,
    reply_rx: mpsc::Receiver<Response>,
}

impl EmbeddedStore {
    /// Starts `cfg.shards` real `Shard` threads. File-backed embedded mode
    /// (`--dir`) is not available until `emberkv-uring` file I/O (T-4.5) and
    /// core cold reads (T-4.1..T-4.4) are implemented.
    pub fn open(cfg: &EmbeddedCfg, workers: usize) -> Result<EmbeddedStore, String> {
        if cfg.dir.is_some() {
            return Err(
                "embedded mode with --dir is not available yet: requires emberkv-uring file I/O (T-4.5) and core cold reads (T-4.1..T-4.4); use --embedded --ram-only"
                    .into(),
            );
        }
        if cfg.shards == 0 {
            return Err("--shards must be at least 1".into());
        }
        if !(cfg.ram_gb.is_finite() && cfg.ram_gb > 0.0) {
            return Err("--ram-gb must be a positive number".into());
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

        let mut worker_txs = Vec::with_capacity(workers);
        let mut worker_receivers = Vec::with_capacity(workers);
        for _ in 0..workers {
            let (tx, rx) = mpsc::channel();
            worker_txs.push(tx);
            worker_receivers.push(Some(rx));
        }

        let mut senders = Vec::with_capacity(usize::from(cfg.shards));
        let mut threads = Vec::with_capacity(usize::from(cfg.shards));
        for shard_id in 0..cfg.shards {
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
            let replies = worker_txs.clone();
            let handle = thread::spawn(move || shard_loop(shard_cfg, rx, replies, ready_tx));
            match ready_rx.recv() {
                Ok(Ok(())) => {}
                Ok(Err(reason)) => {
                    drop(tx);
                    let _ = handle.join();
                    return Err(format!("shard {shard_id} failed to open: {reason}"));
                }
                Err(_) => {
                    let _ = handle.join();
                    return Err(format!("shard {shard_id} exited while opening"));
                }
            }
            senders.push(tx);
            threads.push(handle);
        }

        Ok(EmbeddedStore {
            nshards: cfg.shards,
            hash_seed: cfg.hash_seed,
            senders,
            worker_receivers,
            threads,
            stopped: false,
        })
    }

    pub fn nshards(&self) -> u16 {
        self.nshards
    }

    /// Takes the pre-allocated session for worker `index`.
    pub fn take_session(&mut self, index: usize) -> EmbeddedSession {
        let reply_rx = self.worker_receivers[index]
            .take()
            .expect("worker session already taken");
        EmbeddedSession {
            worker: index,
            nshards: self.nshards,
            hash_seed: self.hash_seed,
            senders: self.senders.clone(),
            reply_rx,
        }
    }

    /// Routes one synchronous request outside worker threads (used for prefill).
    pub fn call(&self, class: Class, key: &[u8], op: Op) -> Result<Response, String> {
        let shard =
            usize::from(KeyHash(key_hash(self.hash_seed, class.code(), key)).shard(self.nshards));
        let (tx, rx) = mpsc::channel();
        self.senders[shard]
            .send(ShardMsg::OneShotRequest { op, reply: tx })
            .map_err(|_| format!("shard {shard} is gone"))?;
        rx.recv().map_err(|_| format!("shard {shard} closed reply"))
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
    fn shard_of(&self, class: Class, key: &[u8]) -> usize {
        let h = KeyHash(key_hash(self.hash_seed, class.code(), key));
        usize::from(h.shard(self.nshards))
    }

    fn call(&mut self, class: Class, key: &[u8], op: Op) -> Result<Response, String> {
        let shard = self.shard_of(class, key);
        self.senders[shard]
            .send(ShardMsg::WorkerRequest {
                worker: self.worker,
                op,
            })
            .map_err(|_| format!("shard {shard} is gone"))?;
        self.reply_rx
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

/// Runs one `Shard` on its own thread, following `docs/architecture.md`
/// section 4.3: handle event(s), tick once, execute emitted actions.
fn shard_loop(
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
    let mut pending_oneshots: Vec<mpsc::Sender<Response>> = Vec::new();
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
                pending_oneshots.push(reply);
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
                Action::Reply { conn, resp, .. } => {
                    if conn == 0 {
                        if let Some(tx) = pending_oneshots.pop() {
                            let _ = tx.send(resp);
                        }
                    } else if let Some(tx) = worker_replies.get((conn - 1) as usize) {
                        let _ = tx.send(resp);
                    }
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

    fn cfg(shards: u16) -> EmbeddedCfg {
        EmbeddedCfg {
            ram_gb: 0.016 * f64::from(shards),
            shards,
            max_keys: 1000,
            hash_seed: 0x1234,
            prefill: false,
            dir: None,
        }
    }

    #[test]
    fn embedded_ram_only_runs_multi_shard_in_process_without_tcp() {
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
    fn embedded_dir_reports_missing_file_io_dependency() {
        let c = EmbeddedCfg {
            dir: Some(PathBuf::from("target/does-not-matter")),
            ..cfg(1)
        };
        let err = match EmbeddedStore::open(&c, 1) {
            Ok(_) => panic!("expected error for --dir"),
            Err(e) => e,
        };
        assert!(err.contains("T-4.5"), "{err}");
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
}
