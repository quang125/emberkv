use crate::api::{Action, Phase};
use crate::cstream::C_STREAMS;
use crate::shard::Shard;
use crate::types::Time;

/// Steps of a clean shutdown (`architecture.md` section 13.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Drain {
    /// Steps 1 and 2: waiting operations, then a periodic checkpoint that is still running.
    Ops,
    /// Step 3: the open C buffers are submitted, all C `WriteDone`s are awaited.
    Cache,
    /// Step 5: the checkpoint with `clean = 1`.
    Ckpt,
}

impl Shard {
    pub(crate) fn begin_draining(&mut self) {
        self.phase = Phase::Draining;
        // What the sweep has copied stays; the rest of the segment waits for the
        // next run. A late `ReadDone` of it finds no sweep and is ignored.
        self.cleaner.sweep = None;
        self.drain = self.d0.as_ref().map(|_| Drain::Ops);
    }

    /// True from `Drain::Cache` on: nothing evicts from RAM, reclaims, frees,
    /// trims or opens a C segment.
    pub(crate) fn cache_is_quiet(&self) -> bool {
        matches!(self.drain, Some(Drain::Cache | Drain::Ckpt))
    }

    /// Goes as far as it can without waiting. Called at the end of `handle` and of `tick`.
    pub(crate) fn drain_step(&mut self, now: Time, out: &mut Vec<Action>) {
        if self.phase != Phase::Draining {
            return;
        }
        if self.drain == Some(Drain::Ops) {
            if !self.ops.is_empty() || self.ckpt.run.is_some() {
                return;
            }
            self.abandon_reclaim();
            for class in 0..C_STREAMS as u8 {
                self.flush_cache_seg(class, false, out);
            }
            self.drain = Some(Drain::Cache);
        }
        if self.drain == Some(Drain::Cache) {
            if !self.cstreams.writing.is_empty() {
                return;
            }
            self.note_index_size();
            if self.ckpt_would_wedge_cleaner() {
                // Per D-31: skip the clean shutdown checkpoint rather than
                // persisting an unfinished D1/D2 copy segment that leaves
                // ssd_free <= RESERVE_CKPT with no PendingFree segment to free.
                self.stats.ckpt_aborted += 1;
            } else {
                // `now` may come straight from the event; the header of a CKPT
                // segment carries store time (section 4.1).
                let now = self.store_time(now);
                self.start_ckpt(true, now, out);
                // start_ckpt can fail fatally if there is no replay point.
                if self.phase == Phase::Stopped {
                    return;
                }
            }
            self.drain = Some(Drain::Ckpt);
        }
        if self.ops.is_empty() && self.ckpt.run.is_none() {
            self.drain = None;
            self.phase = Phase::Stopped;
            out.push(Action::Stopped);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Event, IoError, Op, Response};
    use crate::ckpt_format::{decode_entry, CkptEntry};
    use crate::consts::{BLOCK, RAM_SEGS_MIN_SSD, SB_SIZE, SEG_HDR, SEG_SIZE, VAL_MAX};
    use crate::record::RecordSpec;
    use crate::segtab::ssd_offset;
    use crate::shard::testkit::{at, cfg, D0Rig, Io};
    use crate::superblock::{decode_superblock, encode_superblock, superblock_offset};
    use crate::types::{Class, SegId};

    fn put(class: Class, key: &[u8], value: &[u8]) -> Op {
        Op::Put {
            class,
            key: key.to_vec(),
            value: value.to_vec(),
            ttl_s: 0,
        }
    }

    fn append_c(rig: &mut D0Rig, class: u8, expire_at: u32, value: &[u8]) -> SegId {
        let spec = RecordSpec {
            lsn: 0,
            epoch: rig.shard.epoch,
            expire_at,
            class: Class::Cache,
            tombstone: false,
            home: None,
            key: b"key",
            value,
        };
        let mut out = Vec::new();
        let addr = rig
            .shard
            .append_cache(class, &spec, rig.now, &mut out)
            .unwrap();
        rig.take_actions(out);
        addr.seg()
    }

    fn flush(rig: &mut D0Rig, class: u8) {
        let mut out = Vec::new();
        rig.shard.flush_cache_seg(class, false, &mut out);
        rig.take_actions(out);
    }

    // Section 4.1: store time does not go back, whichever event starts the
    // clean checkpoint.
    #[test]
    fn the_clean_checkpoint_is_dated_by_store_time() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(put(Class::Durable, b"k", b"v")), Response::Ok);
        rig.now = at(500);
        rig.event(Event::Shutdown);
        rig.settle();
        let first = rig.shard.sb.as_ref().unwrap().ckpt_first_seg.unwrap();
        let ckpt = rig.disk_buf(ssd_offset(first, 0), SEG_SIZE);
        let header = crate::record::decode_seg_header(ckpt.as_slice()).unwrap();
        assert_eq!(header.created_s, 1000);
    }

    #[test]
    fn all_waiting_and_queued_operations_reply_before_checkpoint_and_stop() {
        let mut rig = D0Rig::new();
        let put = rig.send(put(Class::Durable, b"k", b"v"));
        let get = Op::Get {
            class: Class::Durable,
            key: b"k".to_vec(),
        };
        let queued = rig.send(get.clone());
        rig.event(Event::Shutdown);
        assert_eq!(rig.shard.drain, Some(Drain::Ops));
        let late = rig.send(get);
        assert_eq!(rig.take_replies(), [(late, Response::ErrShuttingDown)]);
        rig.tick();
        assert!(rig.step());
        assert!(rig.take_replies().is_empty());
        assert!(rig.step());
        assert_eq!(
            rig.take_replies(),
            [
                (put, Response::Ok),
                (queued, Response::Value(b"v".to_vec()))
            ]
        );
        assert_eq!(rig.shard.drain, Some(Drain::Ckpt));
        assert!(rig.others.is_empty());
        rig.settle();
        assert!(matches!(rig.others.as_slice(), [Action::Stopped]));
    }

    #[test]
    fn every_open_cache_buffer_and_an_earlier_full_write_finish_before_checkpoint() {
        let mut rig = D0Rig::new();
        let value = [7; VAL_MAX];
        let full = append_c(&mut rig, 7, 0, &value);
        while rig.io.is_empty() {
            append_c(&mut rig, 7, 0, &value);
        }
        assert!(
            matches!(&rig.io[0], Io::Write { offset, data, .. } if *offset == ssd_offset(full, 0) && data.len() == SEG_SIZE as usize)
        );
        let opened: Vec<_> = (0..7)
            .map(|class| append_c(&mut rig, class, 2000, b"v"))
            .collect();
        let open_seven = rig.shard.cstreams.open_seg(7).unwrap();
        rig.event(Event::Shutdown);
        assert_eq!(rig.shard.drain, Some(Drain::Cache));
        assert!(rig.shard.cstreams.open.iter().all(Option::is_none));
        let writes: Vec<_> = rig
            .io
            .iter()
            .skip(1)
            .map(|io| match io {
                Io::Write { offset, data, .. } => (*offset, data.len()),
                _ => panic!("expected a cache write"),
            })
            .collect();
        let expected: Vec<_> = opened
            .into_iter()
            .chain([open_seven])
            .map(|seg| {
                let fill = rig.shard.segs.meta(seg).unwrap().fill;
                (ssd_offset(seg, 0), fill.next_multiple_of(BLOCK) as usize)
            })
            .collect();
        assert_eq!(writes, expected);

        // Complete the new writes first. Even the last one cannot start CKPT.
        for _ in 0..8 {
            assert!(rig.step_at(1));
            assert_eq!(rig.shard.drain, Some(Drain::Cache));
            assert!(rig.shard.ckpt.run.is_none());
        }
        assert!(rig.step());
        assert_eq!(rig.shard.drain, Some(Drain::Ckpt));
        rig.settle();
        let sb = rig.shard.sb.as_ref().unwrap();
        assert!(sb.clean);
        let written = rig.disk_buf(superblock_offset(sb.sb_seq), SB_SIZE as u32);
        assert_eq!(&decode_superblock(written.as_slice()).unwrap(), sb);
        let ckpt = rig.disk_buf(ssd_offset(sb.ckpt_first_seg.unwrap(), 0), SEG_SIZE);
        let mut at = SEG_HDR;
        while let Some((entry, next)) = decode_entry(ckpt.as_slice(), at).unwrap() {
            if let CkptEntry::State(state) = entry {
                assert!(state.has_cache);
                assert!(matches!(rig.others.as_slice(), [Action::Stopped]));
                return;
            }
            at = next;
        }
        panic!("clean checkpoint lacks a state entry");
    }

    #[test]
    fn quiet_drain_abandons_reclaim_ignores_its_read_and_stops_eviction() {
        let mut rig = D0Rig::new();
        let expiring = append_c(&mut rig, 0, 1001, b"v");
        flush(&mut rig, 0);
        rig.settle();
        rig.now = at(1001);
        rig.tick();
        assert!(
            matches!(&rig.io[0], Io::Read { offset, .. } if *offset == ssd_offset(expiring, 0))
        );
        assert!(rig.shard.cstreams.reclaim.is_some());

        // Prepare an evictable RAM record without running background work.
        let value = [7; VAL_MAX];
        let _ = rig.send(put(Class::Cache, b"warm", &value));
        let _ = rig.send(Op::Get {
            class: Class::Cache,
            key: b"warm".to_vec(),
        });
        for _ in 0..5_000 {
            if rig.shard.eviction_pending() {
                break;
            }
            let _ = rig.send(put(Class::Cache, b"fill", &value));
            rig.take_replies();
        }
        assert!(rig.shard.eviction_pending());

        let still_writing = append_c(&mut rig, 7, 0, b"pending");
        let admitted = rig.shard.stats().ram_to_ssd;
        let seq = rig.shard.segs.meta(expiring).unwrap().seg_seq;
        rig.event(Event::Shutdown);
        assert_eq!(rig.shard.drain, Some(Drain::Cache));
        assert!(rig.shard.cstreams.reclaim.is_none());
        assert_eq!(rig.shard.cstreams.closed.get(&seq), Some(&expiring));
        assert!(rig.shard.cstreams.expiry.contains(&(1001, seq, expiring)));
        assert!(rig.shard.cstreams.writing.contains(&still_writing));

        // A late reclaim completion may neither read again nor free the segment.
        rig.read_done_at(0, Err(IoError::Os(5)));
        assert_eq!(rig.shard.stats().ram_to_ssd, admitted);
        assert_eq!(rig.shard.stats().ssd_reads_bg, 1);
        assert_eq!(rig.shard.stats().read_retries, 0);
        assert!(rig.shard.eviction_pending());
        assert_eq!(rig.io.len(), 1, "only the pending cache write");
        rig.settle();
        assert_eq!(rig.shard.stats().ram_to_ssd, admitted);
        assert!(rig
            .shard
            .cstreams
            .closed
            .values()
            .any(|&seg| seg == expiring));
        assert!(matches!(rig.others.as_slice(), [Action::Stopped]));
    }

    #[test]
    fn periodic_checkpoint_finishes_before_the_clean_one_starts() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(put(Class::Durable, b"k", b"v")), Response::Ok);
        let mut out = Vec::new();
        assert!(rig.shard.start_ckpt(false, rig.now, &mut out));
        rig.take_actions(out);
        rig.tick();
        rig.event(Event::Shutdown);
        assert_eq!(rig.shard.drain, Some(Drain::Ops));
        while rig.shard.stats().ckpt_count == 0 {
            assert!(rig.step(), "periodic checkpoint I/O");
        }
        assert!(!rig.shard.sb.as_ref().unwrap().clean);
        assert_eq!(rig.shard.drain, Some(Drain::Ckpt));
        assert!(rig.others.is_empty());
        rig.settle();
        assert_eq!(rig.shard.stats().ckpt_count, 2);
        assert!(rig.shard.sb.as_ref().unwrap().clean);
        assert!(matches!(
            rig.others.as_slice(),
            [Action::Trim { .. }, Action::Stopped]
        ));
    }

    #[test]
    fn a_periodic_cancel_wakes_the_clean_checkpoint_started_in_the_same_tick() {
        let mut config = cfg(RAM_SEGS_MIN_SSD);
        config.nbuckets = 64 * 260;
        config.ckpt_pages_per_tick = 260;
        let mut rig = D0Rig::with(config, 64);
        assert_eq!(rig.req(put(Class::Durable, b"k", b"v")), Response::Ok);
        rig.leave_free(1);
        let mut out = Vec::new();
        assert!(rig.shard.start_ckpt(false, rig.now, &mut out));
        rig.take_actions(std::mem::take(&mut out));
        rig.event(Event::Shutdown);

        rig.shard.tick(rig.now, &mut out);
        assert_eq!(rig.shard.drain, Some(Drain::Ckpt));
        assert!(matches!(
            out.as_slice(),
            [Action::Trim { .. }, Action::WakeAt { .. }]
        ));
        rig.take_actions(out);
        assert!(rig.io.is_empty());
        assert_eq!(rig.shard.stats().ckpt_aborted, 1);
        rig.tick();
        assert_eq!(rig.shard.stats().ckpt_aborted, 2);
        assert!(matches!(
            rig.others.as_slice(),
            [Action::Trim { .. }, Action::Trim { .. }, Action::Stopped]
        ));
    }

    #[test]
    fn cancelled_clean_checkpoint_stops_with_the_dirty_superblock() {
        for available in [0, 1] {
            let mut config = cfg(RAM_SEGS_MIN_SSD);
            config.nbuckets = 64 * 260;
            config.ckpt_pages_per_tick = 260;
            let mut rig = D0Rig::with(config, 64);
            assert_eq!(rig.req(put(Class::Durable, b"k", b"v")), Response::Ok);
            let dirty = rig.shard.sb.clone().unwrap();
            rig.leave_free(available);
            rig.event(Event::Shutdown);
            rig.settle();
            assert_eq!(rig.shard.sb.as_ref(), Some(&dirty));
            assert!(!dirty.clean);
            assert_eq!(rig.shard.stats().ckpt_count, 0);
            assert_eq!(rig.shard.stats().ckpt_aborted, 1);
            if available == 0 {
                assert!(matches!(rig.others.as_slice(), [Action::Stopped]));
            } else {
                assert!(matches!(
                    rig.others.as_slice(),
                    [Action::Trim { .. }, Action::Stopped]
                ));
            }
        }
    }

    #[test]
    fn shutdown_while_booting_begins_drain_after_the_opening_sync() {
        let mut rig = D0Rig::new();
        let mut sb = rig.shard.sb.clone().unwrap();
        let mut bytes = [0; SB_SIZE as usize];
        for seq in [1, 2] {
            sb.sb_seq = seq;
            encode_superblock(&sb, &mut bytes);
            rig.disk.poke(superblock_offset(seq), &bytes);
        }
        let mut out = Vec::new();
        rig.shard = Shard::open(rig.shard.cfg, rig.now, &mut out);
        rig.take_actions(out);
        rig.event(Event::Shutdown);
        rig.event(Event::Shutdown);
        let mut seen = false;
        while rig.step() {
            if rig.shard.phase() == Phase::Draining {
                seen = true;
                assert_eq!(rig.shard.sb.as_ref().unwrap().epoch, sb.epoch + 1);
                assert!(!rig.shard.sb.as_ref().unwrap().clean);
            }
        }
        assert!(seen);
        assert!(rig.shard.sb.as_ref().unwrap().clean);
        assert!(matches!(rig.others.last(), Some(Action::Stopped)));
        assert_eq!(
            rig.others
                .iter()
                .filter(|a| matches!(a, Action::Stopped))
                .count(),
            1
        );
    }

    #[test]
    fn cache_write_error_is_fatal_while_draining() {
        let mut rig = D0Rig::new();
        append_c(&mut rig, 7, 0, b"v");
        rig.event(Event::Shutdown);
        let Some(Io::Write { io, .. }) = rig.io.pop_front() else {
            panic!("cache write")
        };
        rig.event(Event::WriteDone {
            io,
            result: Err(IoError::Os(5)),
        });
        rig.tick();
        assert!(matches!(rig.others.as_slice(), [Action::Fatal { .. }]));
        assert_eq!(rig.shard.drain, None);
    }
}
