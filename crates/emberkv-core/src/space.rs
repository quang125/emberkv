//! Durable writes that wait for a free SSD segment
//! (`docs/architecture.md` section 7.2, D-42, BUG-7).
//!
//! A durable write that finds too few free segments while reclaiming can still
//! make one waits here instead of getting `ERR_FULL`. It has appended nothing and
//! taken no LSN. It keeps its place in front of every later command on its key,
//! but it holds no key lock: it has looked at no slot, so background tasks may
//! move the key's records (INV-24).
//!
//! Everything here is a function of the state of the shard: no time is read.

use std::collections::{BTreeMap, VecDeque};

use crate::api::{Action, Op, Phase, Response};
use crate::consts::{SPACE_WAIT_CKPTS_MAX, SPACE_WAIT_MAX};
use crate::io::IoPurpose;
use crate::ops::{reply, OpId, Pending, Request};
use crate::shard::Shard;
use crate::types::Time;

/// The waiting durable writes of one shard.
#[derive(Debug, Default)]
pub(crate) struct SpaceWait {
    /// Lock keys of the waiting writes, in the order they started to wait.
    order: VecDeque<u64>,
    /// Per lock key of `order`: the waiting write, then the requests that came
    /// for the same lock after it, in arrival order.
    behind: BTreeMap<u64, VecDeque<OpId>>,
    /// Most free segments a checkpoint left since a write last got its turn.
    best_free: u32,
    /// Checkpoints in a row that left no more than `best_free`.
    stalls: u32,
    /// The write being run is the head of the queue: it does not wait again.
    pub(crate) admitting: bool,
}

impl SpaceWait {
    pub(crate) fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// True while a write waits for lock `lock`.
    pub(crate) fn has(&self, lock: u64) -> bool {
        self.behind.contains_key(&lock)
    }

    /// Adds `ids` behind the write that waits for `lock`.
    pub(crate) fn queue(&mut self, lock: u64, ids: impl IntoIterator<Item = OpId>) {
        if let Some(q) = self.behind.get_mut(&lock) {
            q.extend(ids);
        }
    }

    /// A checkpoint took effect and left `free` segments.
    pub(crate) fn note_ckpt(&mut self, free: u32) {
        if self.order.is_empty() {
            return;
        }
        if free > self.best_free {
            self.best_free = free;
            self.stalls = 0;
        } else {
            self.stalls = self.stalls.saturating_add(1);
        }
    }

    fn reset_progress(&mut self) {
        self.best_free = 0;
        self.stalls = 0;
    }
}

impl Shard {
    /// True when a durable PUT (`is_delete` false) or DELETE that is about to
    /// start has to wait for space instead. A PUT also waits behind the writes
    /// that wait already.
    pub(crate) fn must_wait_for_space(&mut self, is_delete: bool) -> bool {
        if self.phase != Phase::Ready
            || self.wait.admitting
            || self.wait.order.len() >= SPACE_WAIT_MAX
        {
            return false;
        }
        self.note_index_size();
        if self.segs.ssd_free_counted() <= self.write_reserve(is_delete) {
            self.space_can_come()
        } else {
            !is_delete && !self.wait.order.is_empty()
        }
    }

    fn write_reserve(&self, is_delete: bool) -> u32 {
        if is_delete {
            self.segs.reserve_delete()
        } else {
            self.segs.reserve_put()
        }
    }

    /// Leaves `req` waiting for space, first in line for lock `lock`.
    pub(crate) fn wait_for_space(&mut self, lock: u64, req: Request) {
        if self.wait.order.is_empty() {
            self.wait.reset_progress();
        }
        let id = self.ops.insert(Pending::Queued(req));
        self.wait.order.push_back(lock);
        self.wait.behind.insert(lock, VecDeque::from([id]));
        self.stats.space_waits += 1;
    }

    /// The cleaner has a sweep that goes on by itself, or would start one. The
    /// size of the index must have been noted.
    pub(crate) fn cleaner_can_act(&self) -> bool {
        self.cleaner.sweep.as_ref().is_some_and(|s| !s.stalled)
            || self.cleaner_can_start_or_resume()
    }

    /// True while something under way, or something `tick` would start, can
    /// still free a segment. A waiting write is refused once this is false.
    fn space_can_come(&self) -> bool {
        if self.phase != Phase::Ready {
            return false;
        }
        // A checkpoint being written gives back segments, and a commit in flight
        // turns records into garbage when it installs.
        if self.ckpt.run.is_some() || !self.committing.is_empty() {
            return true;
        }
        if self.wait.stalls >= SPACE_WAIT_CKPTS_MAX {
            return false;
        }
        self.cache_reclaim_can_act()
            || self.io.iter().any(|p| {
                matches!(
                    p,
                    IoPurpose::VerifyRead { .. }
                        | IoPurpose::CopyWrite { .. }
                        | IoPurpose::CopySync
                        | IoPurpose::CleanRead { .. }
                        | IoPurpose::CacheRead { .. }
                        | IoPurpose::CacheWrite { .. }
                )
            })
            || self.cleaner_can_act()
            || (self.ckpt_may_retry() && self.ckpt_could_help())
    }

    /// True when the write at the head of the queue gets its turn.
    fn head_can_start(&self) -> bool {
        let head = self
            .wait
            .order
            .front()
            .and_then(|lock| self.wait.behind.get(lock)?.front());
        let Some(Pending::Queued(req)) = head.and_then(|&id| self.ops.get(id)) else {
            return false;
        };
        let is_delete = matches!(req.op, Op::Delete { .. });
        self.segs.ssd_free_counted() > self.write_reserve(is_delete) || !self.space_can_come()
    }

    /// Runs the waiting writes whose turn has come, in order: there is room for
    /// them, or there will be none, and then they get `ERR_FULL`.
    pub(crate) fn wake_waiting(&mut self, now: Time, out: &mut Vec<Action>) {
        while !self.wait.is_empty() && self.phase != Phase::Stopped {
            self.note_index_size();
            if !self.head_can_start() {
                return;
            }
            let Some(lock) = self.wait.order.pop_front() else {
                return;
            };
            let mut queued = self.wait.behind.remove(&lock).unwrap_or_default();
            let Some(head) = queued.pop_front() else {
                continue;
            };
            let Some(Pending::Queued(req)) = self.ops.remove(head) else {
                continue;
            };
            if self.phase == Phase::Draining {
                self.stats.full_ssd += 1;
                reply(req.conn, req.req_id, Response::ErrFull, out);
            } else {
                let next_lsn = self.d0.as_ref().map(|d0| d0.next_lsn());
                self.wait.admitting = true;
                self.run_queued(req, now, out);
                self.wait.admitting = false;
                if self.d0.as_ref().map(|d0| d0.next_lsn()) != next_lsn {
                    self.wait.reset_progress();
                }
            }
            self.run_behind(lock, queued, now, out);
            // The next write that has to wait starts counting afresh.
            if self.wait.is_empty() {
                self.wait.reset_progress();
            }
        }
    }

    /// `wake_waiting` after an event, whose time is not yet store time.
    pub(crate) fn wake_waiting_now(&mut self, now: Time, out: &mut Vec<Action>) {
        if !self.wait.is_empty() {
            let now = self.store_time(now);
            self.wake_waiting(now, out);
        }
    }

    /// True when the next `tick` has something to do for a waiting write without
    /// waiting for an I/O.
    pub(crate) fn space_wait_pending(&self) -> bool {
        if self.phase != Phase::Ready || self.wait.is_empty() {
            return false;
        }
        self.cleaner_can_start_or_resume() || self.head_can_start()
    }
}
