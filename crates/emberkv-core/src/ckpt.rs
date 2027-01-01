//! Writing a checkpoint (`docs/architecture.md` section 12, `docs/formats.md`
//! section 9): the index and the segment table go to a chain of CKPT segments
//! while commands keep running, and a new superblock then points at the chain.
//!
//! | Step | In flight | Leaves the step by |
//! |---|---|---|
//! | idle (`run` is `None`) | nothing | a trigger in `ckpt_tick` |
//! | `Copies` | `Write`s of D1 and D2, then their `Sync` | its `SyncDone`; not entered when D1 and D2 are synced |
//! | `Fill` | nothing | the open CKPT segment is full, or holds the end entry |
//! | `Wait` | one CKPT `Write` | its `WriteDone`; back to `Fill` on the next segment |
//! | `LastWrite` | the last CKPT `Write` | its `WriteDone`, which emits the CKPT `Sync` |
//! | `Sync` | the CKPT `Sync` | its `SyncDone`, which emits the superblock `Write` |
//! | `SbWrite` | the superblock `Write` | its `WriteDone`, which emits the superblock `Sync` |
//! | `SbSync` | the superblock `Sync` | its `SyncDone`, which emits the mirror `Write` |
//! | `MirrorWrite` | the same superblock over the other copy (D-38) | its `WriteDone`, which emits the mirror `Sync` |
//! | `MirrorSync` | the mirror `Sync` | its `SyncDone`: the checkpoint takes effect |
//!
//! After `Copies`, at most one I/O of the checkpoint is in flight. Until the last `SyncDone`
//! nothing of the checkpoint in effect changes: its segments stay in use and the
//! superblock on disk points at them (INV-19). A `Sync` covers only the writes
//! that were complete when it was emitted (section 4.1), so each `Sync` waits for
//! the `WriteDone`s it is for, and only its own `SyncDone` counts: commits run at
//! the same time with `Sync`s of their own.
//!
//! The copy is fuzzy: pages are copied in different ticks, while the index
//! changes. Every record with an LSN above `ckpt_lsn` is replayed, so it does not
//! matter whether a page already holds its effect. What matters is that the chains
//! of a page are whole: a main page and its overflow slots are copied in one tick.
//!
//! A checkpoint is cancelled when no segment can be had, at its start or when a
//! segment is full. No `Write` of it is in flight then, so its segments go back at
//! once.

use std::collections::VecDeque;
use std::rc::Rc;

use emberkv_buf::AlignedBuf;

use crate::api::{Action, IoBuf, Phase};
use crate::ckpt_format::{
    encode_end, encode_main_page, encode_overflow, encode_seg_table, encode_state, write_len,
    CkptState, SegEntry,
};
use crate::consts::{SB_SIZE, SEG_HDR, SEG_SIZE, SLOTS_PER_BUCKET};
use crate::dstream::CopiesLeft;
use crate::index::{slot_word, word_slot, PAGE_WORDS};
use crate::io::IoPurpose;
use crate::segtab::{ssd_offset, SegImage, SegTab};
use crate::shard::Shard;
use crate::superblock::{encode_superblock, superblock_offset, Superblock};
use crate::types::{span_of, Class, SegId, Slot, Stream, Time};

/// Words of a bucket: its slots and the word that is not one.
const BUCKET_WORDS: usize = SLOTS_PER_BUCKET + 1;
/// A hot copy is longer than its original by the address it carries.
const HOME_LEN: u32 = 8;
const NS_PER_S: u64 = 1_000_000_000;

const _: () = assert!(PAGE_WORDS.is_multiple_of(BUCKET_WORDS));

/// Where the checkpoint being written stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CkptStep {
    Copies,
    Fill,
    Wait,
    LastWrite,
    Sync,
    SbWrite,
    SbSync,
    MirrorWrite,
    MirrorSync,
}

/// The checkpoint being written.
#[derive(Debug)]
pub(crate) struct CkptRun {
    pub(crate) step: CkptStep,
    /// The one of a clean shutdown: `clean = 1`, `has_cache = 1`.
    pub(crate) clean: bool,
    /// Fixed at the end of step `Copies`: `ckpt_lsn`, `replay_*`, `epoch`. The rest is
    /// set when the entry is written.
    state: CkptState,
    /// Next main page to export; `main_pages()` when all are.
    next_page: u32,
    /// Table, state and end entries are staged.
    tail_staged: bool,
    /// Encoded entries not yet in a segment, in order. Outside `ram_segs`.
    staged: VecDeque<Vec<u8>>,
    /// Segments taken so far, in chain order; the last one may still be `Reserved`.
    pub(crate) segs: Vec<SegId>,
    /// The returned set (section 12.3, step 3): the segments that were
    /// `PendingFree` when this checkpoint started. Free once it takes effect,
    /// and not written in its table.
    pub(crate) returned: Vec<SegId>,
    /// `Checkpointer::d0_bytes` when `ckpt_lsn` was fixed.
    d0_bytes_at_start: u64,
    /// The superblock that points at this checkpoint, from step `SbWrite` on.
    new_sb: Option<Superblock>,
}

impl CkptRun {
    /// The segment a recovery from this checkpoint starts to replay in.
    pub(crate) fn replay_seg(&self) -> SegId {
        self.state.replay_seg
    }
}

/// The checkpoint in effect and the one being written.
#[derive(Debug, Default)]
pub(crate) struct Checkpointer {
    /// The CKPT chain the durable superblock points at, in chain order.
    pub(crate) live: Vec<SegId>,
    pub(crate) run: Option<CkptRun>,
    /// Bytes submitted to D0 since the checkpoint in effect began.
    pub(crate) d0_bytes: u64,
    /// `now.mono_ns` of the last effect, or of the opening.
    pub(crate) last_ns: u64,
    /// After a cancel: the number of free segments it left.
    retry_above: Option<u32>,
    /// "The cleaner cannot make progress" of section 12.1: its latest attempt
    /// found nothing to sweep, or had to stop for lack of a segment.
    pub(crate) cleaner_stuck: bool,
}

impl Shard {
    /// Step 4 of `run_background`: starts a checkpoint when one is due, and goes
    /// on filling its segments.
    pub(crate) fn ckpt_tick(&mut self, now: Time, out: &mut Vec<Action>) {
        if self.ckpt.run.is_none() && !(self.ckpt_due(now) && self.start_ckpt(false, now, out)) {
            return;
        }
        self.fill_ckpt(out);
    }

    /// True in step `Fill`: `ckpt_tick` can go on without waiting for an I/O.
    pub(crate) fn ckpt_pending(&self) -> bool {
        self.ckpt_at(CkptStep::Fill)
    }

    fn ckpt_at(&self, step: CkptStep) -> bool {
        self.ckpt.run.as_ref().is_some_and(|run| run.step == step)
    }

    /// The conditions of section 12.1 but the clean shutdown. After a cancel, a
    /// new attempt must have a chance (`ckpt_may_retry`).
    fn ckpt_due(&mut self, now: Time) -> bool {
        if self.phase != Phase::Ready {
            return false;
        }
        // For `N`, and with it the levels of condition 4.
        self.note_index_size();
        (self.ckpt_periodic_due(now) || self.ckpt_space_short()) && self.ckpt_may_retry()
    }

    /// True when taking a checkpoint now would record a D1/D2 copy segment that
    /// the one in effect does not have, while `ssd_free <= RESERVE_CKPT` and no `PendingFree`
    /// segment would be returned: on reopen, the store would be left with no
    /// free segment above `RESERVE_CKPT` for the cleaner.
    pub(crate) fn ckpt_would_wedge_cleaner(&self) -> bool {
        self.segs.ssd_free() <= self.segs.reserve_ckpt()
            && self.segs.pending_free_count() == 0
            && self.copies.has_unrecorded()
    }

    /// The first two conditions. Both need bytes in D0, so a shard with cache
    /// commands only never gets here.
    fn ckpt_periodic_due(&self, now: Time) -> bool {
        if self.ckpt_would_wedge_cleaner() {
            return false;
        }
        let elapsed = now.mono_ns.saturating_sub(self.ckpt.last_ns);
        let interval = u64::from(self.cfg.ckpt_max_interval_s) * NS_PER_S;
        self.ckpt.d0_bytes > 0
            && (self.ckpt.d0_bytes >= self.cfg.ckpt_d0_bytes || elapsed >= interval)
    }

    /// True unless the last checkpoint was cancelled and no more segments are
    /// free than it left, nor as many as a checkpoint needs.
    pub(crate) fn ckpt_may_retry(&self) -> bool {
        let Some(left) = self.ckpt.retry_above else {
            return true;
        };
        let free = self.segs.ssd_free();
        free > left || free >= self.segs.ckpt_segs_needed()
    }

    /// Tells `segs` the size of the index, for `N`. O(1).
    pub(crate) fn note_index_size(&mut self) {
        self.segs
            .set_index_size(self.index.main_pages(), self.index.overflow_slots());
    }

    /// Starts a checkpoint (section 12.3, step 1), and goes on to step 2 at once when
    /// everything in D1 and D2 is synced. False (and counted as cancelled) when no
    /// segment can be had.
    pub(crate) fn start_ckpt(&mut self, clean: bool, now: Time, out: &mut Vec<Action>) -> bool {
        debug_assert!(self.ckpt.run.is_none(), "one checkpoint at a time");
        self.note_index_size();
        self.ckpt.retry_above = None;
        let copies = self.sync_copies(out);
        if self.phase == Phase::Stopped {
            return false;
        }
        let Some(mut run) = self.new_ckpt_run(clean, out) else {
            return false;
        };
        // Recorded here and not at step 3: a segment that turns `PendingFree`
        // while the checkpoint runs, in step 1 too, is not returned by it.
        run.returned = self.segs.pending_free_ids();
        self.ckpt.run = Some(run);
        copies != CopiesLeft::Nothing || self.begin_ckpt_copy(now, out)
    }

    /// Goes on with step 1 after a completion of D1 or D2. When it is over, step 2
    /// fixes `ckpt_lsn` and the replay point: commits went on in the meantime.
    pub(crate) fn ckpt_copies_step(&mut self, now: Time, out: &mut Vec<Action>) {
        if !self.ckpt_at(CkptStep::Copies) || self.sync_copies(out) != CopiesLeft::Nothing {
            return;
        }
        let Some(old) = self.ckpt.run.take() else {
            return;
        };
        self.ckpt.run = self.new_ckpt_run(old.clean, out);
        if let Some(run) = self.ckpt.run.as_mut() {
            run.returned = old.returned;
            self.begin_ckpt_copy(now, out);
        }
    }

    /// Takes and opens the first segment of the checkpoint. False when it cannot be
    /// had, which cancels the checkpoint.
    fn begin_ckpt_copy(&mut self, now: Time, out: &mut Vec<Action>) -> bool {
        self.keep_returnable();
        self.note_index_size();
        if self.reserve_ckpt_seg().is_none() || !self.open_ckpt_seg(now) {
            self.cancel_ckpt(out);
            return false;
        }
        true
    }

    /// A checkpoint of this moment, with no segment yet (section 12.3, step 2).
    /// `None`, and the shard is stopped, when there is no replay point.
    fn new_ckpt_run(&mut self, clean: bool, out: &mut Vec<Action>) -> Option<CkptRun> {
        let ckpt_lsn = self.install.mark();
        let Some((replay_seg, replay_off, replay_chain_seq)) = self.replay_from() else {
            // Not reached: a shard with a file has a log, and no segment of it
            // that is not all installed is ever freed. A checkpoint with a wrong
            // replay point would lose records.
            self.fail("a checkpoint finds no replay point", out);
            return None;
        };
        Some(CkptRun {
            step: CkptStep::Copies,
            clean,
            state: CkptState {
                ckpt_lsn,
                next_lsn: 0,
                next_seg_seq: 0,
                replay_seg,
                replay_off,
                replay_chain_seq,
                wall_floor: 0,
                n_main_pages: self.index.main_pages(),
                n_overflow_slots: 0,
                n_seg_entries: 0,
                has_cache: clean,
                epoch: self.epoch,
            },
            next_page: 0,
            tail_staged: false,
            staged: VecDeque::new(),
            segs: Vec::new(),
            returned: Vec::new(),
            d0_bytes_at_start: self.ckpt.d0_bytes,
            new_sb: None,
        })
    }

    /// The replay point: segment, offset, `chain_seq` of the segment. It is the
    /// record of LSN `install.mark() + 1`, or the D0 tail when there is none.
    ///
    /// `chain_seq` comes from the table and not from the header in the image: the
    /// image may have been evicted while the record waits for its verification
    /// read.
    pub(crate) fn replay_from(&self) -> Option<(SegId, u32, u64)> {
        let d0 = self.d0.as_ref()?;
        let at = match self.install.replay_point() {
            Some((_, addr)) => Some((addr.seg(), addr.offset())),
            None => d0
                .open_seg()
                .and_then(|seg| Some((seg, self.segs.meta(seg)?.fill)))
                .filter(|&(_, fill)| fill < SEG_SIZE),
        };
        Some(match at {
            Some((seg, off)) => (seg, off, self.segs.meta(seg)?.chain_seq),
            // The next record opens the reserved segment.
            None => (d0.reserved_seg(), SEG_HDR, d0.next_chain_seq()),
        })
    }

    /// Takes one more segment for the running checkpoint. `None` when there is none.
    fn reserve_ckpt_seg(&mut self) -> Option<SegId> {
        let run = self.ckpt.run.as_mut()?;
        let seg = self.segs.reserve_ssd(Stream::Ckpt)?;
        run.segs.push(seg);
        // Bounded by the segments of the store.
        self.segs.set_ckpt_held(run.segs.len() as u32);
        Some(seg)
    }

    /// Opens the last segment taken, as number `segs.len()` of the chain. False
    /// when it cannot be.
    fn open_ckpt_seg(&mut self, now: Time) -> bool {
        let Some(run) = self.ckpt.run.as_mut() else {
            return false;
        };
        let Some(&seg) = run.segs.last() else {
            return false;
        };
        let chain_seq = run.segs.len() as u64;
        if !self.segs.open_reserved(seg, 0, None, chain_seq, now) {
            return false;
        }
        run.step = CkptStep::Fill;
        self.stats.segs_opened += 1;
        true
    }

    /// Steps 4 and 5 of section 12.3 in one tick: puts entries into the open
    /// segment until it is full, the pages of this tick are copied, or the end
    /// entry is in it.
    fn fill_ckpt(&mut self, out: &mut Vec<Action>) {
        let most_pages = self.cfg.ckpt_pages_per_tick.max(1);
        let mut pages = 0;
        loop {
            let Some(run) = self.ckpt.run.as_mut() else {
                return;
            };
            let Some(&seg) = run.segs.last().filter(|_| run.step == CkptStep::Fill) else {
                return;
            };
            if let Some(entry) = run.staged.front() {
                if !self.segs.append_ckpt(seg, entry) {
                    return self.close_ckpt_seg(seg, true, out);
                }
                run.staged.pop_front();
            } else if run.next_page < run.state.n_main_pages {
                if pages == most_pages {
                    return;
                }
                pages += 1;
                if let Err(reason) = self.stage_page() {
                    return self.fail(&reason, out);
                }
            } else if !run.tail_staged {
                self.stage_tail();
            } else {
                return self.close_ckpt_seg(seg, false, out);
            }
        }
    }

    /// Copies the next main page and all its overflow slots, in one go: the
    /// chains of the page are whole and of one moment. On `Err`, which carries a
    /// reason, the page has a slot no checkpoint can hold, and nothing is staged.
    fn stage_page(&mut self) -> Result<(), String> {
        let Some(run) = self.ckpt.run.as_mut() else {
            return Ok(());
        };
        let mut primary = [0u64; PAGE_WORDS];
        let mut overflow = Vec::new();
        self.index
            .export_page(run.next_page, &mut primary, &mut overflow);
        for bucket in primary.chunks_mut(BUCKET_WORDS) {
            // The last word is the number of overflow slots of the chain. It stays,
            // so it also counts the ones written as 0 below.
            for word in &mut bucket[..SLOTS_PER_BUCKET] {
                *word = ckpt_word(&self.segs, *word)?;
            }
        }
        for word in &mut overflow {
            *word = ckpt_word(&self.segs, *word)?;
        }
        encode_main_page(run.next_page, &primary, &mut run.staged);
        encode_overflow(run.next_page, &overflow, &mut run.staged);
        // An index has far fewer than 2^32 overflow slots (`OVF_BUCKETS_MAX`).
        run.state.n_overflow_slots += overflow.len() as u32;
        run.next_page += 1;
        Ok(())
    }

    /// Stages the segment table, the state and the end entry, all of one moment.
    fn stage_tail(&mut self) {
        let returned = self.ckpt.run.as_ref().map_or(&[][..], |run| &run.returned);
        let table = self.ckpt_table(returned);
        let Some(run) = self.ckpt.run.as_mut() else {
            return;
        };
        encode_seg_table(&table, &mut run.staged);
        run.state.next_lsn = self.d0.as_ref().map_or(0, |d0| d0.next_lsn());
        run.state.next_seg_seq = self.segs.next_seg_seq();
        run.state.wall_floor = self.wall_floor;
        // At most MAX_SSD_SEGS.
        run.state.n_seg_entries = table.len() as u32;
        encode_state(&run.state, &mut run.staged);
        encode_end(&mut run.staged);
        run.tail_staged = true;
    }

    /// The SSD segments in use, in increasing `seg_id`, but for the CKPT ones
    /// and the returned set: those are the chain in effect and `returned`, free
    /// once this checkpoint takes effect, and the chain of this checkpoint, found
    /// through its headers. `returned` is in increasing order.
    fn ckpt_table(&self, returned: &[SegId]) -> Vec<SegEntry> {
        let in_use = self.segs.ssd_ids_in_use().into_iter();
        in_use
            .filter(|seg| returned.binary_search(seg).is_err())
            .filter_map(|seg| Some((seg, self.segs.meta(seg)?)))
            .filter(|(_, m)| m.stream != Stream::Ckpt)
            .map(|(seg, m)| SegEntry {
                seg,
                state: m.state,
                stream: m.stream,
                fill: m.fill,
                rec_total: m.rec_total,
                rec_live: m.rec_live,
                max_expire: m.max_expire,
                seg_seq: m.seg_seq,
            })
            .collect()
    }

    /// Closes the open segment `seg` and emits its one `Write`. With `more` to
    /// come the next segment is taken first, because the header of this one names
    /// it; without one the checkpoint is cancelled.
    fn close_ckpt_seg(&mut self, seg: SegId, more: bool, out: &mut Vec<Action>) {
        if more {
            match self.reserve_ckpt_seg() {
                Some(next) => self.segs.link_ckpt(seg, next),
                None => return self.cancel_ckpt(out),
            }
        }
        self.segs.seal(seg);
        let (Some(run), Some(meta)) = (self.ckpt.run.as_mut(), self.segs.meta_mut(seg)) else {
            // Not reached: the caller found both. The checkpoint would wait
            // without end for a `Write` nobody sent.
            return self.fail("a checkpoint lost the segment it fills", out);
        };
        let buf = match meta.image.take() {
            Some(SegImage::Mutable(buf)) => Rc::new(buf),
            Some(SegImage::Frozen(buf)) => buf,
            // Not reached: an open segment has an image.
            None => return self.fail("a CKPT segment to write has no image", out),
        };
        // 16 bytes of 0 after the last entry are written with it.
        let len = write_len(meta.fill);
        meta.image = Some(SegImage::Frozen(Rc::clone(&buf)));
        meta.flushed = len;
        let seg_seq = meta.seg_seq;
        run.step = if more {
            CkptStep::Wait
        } else {
            CkptStep::LastWrite
        };
        self.stats.ssd_bytes_ckpt += u64::from(len);
        let io = self.io.alloc(IoPurpose::CkptWrite { seg, seg_seq });
        out.push(Action::Write {
            io,
            offset: ssd_offset(seg, 0),
            buf: IoBuf::Shared { buf, start: 0, len },
        });
    }

    /// The `Write` of CKPT segment `seg` in its use `seg_seq` is done. The next
    /// segment is opened, but filled only in `tick`: an event never copies pages.
    /// After the last segment, every `WriteDone` is in, and the data is synced.
    pub(crate) fn ckpt_write_done(
        &mut self,
        seg: SegId,
        seg_seq: u64,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        if self.segs.meta(seg).is_none_or(|m| m.seg_seq != seg_seq) {
            return;
        }
        let dropped = self.segs.drop_image(seg);
        debug_assert!(dropped, "a written CKPT segment is sealed with an image");
        if self.ckpt_at(CkptStep::Wait) {
            if !self.open_ckpt_seg(now) {
                // Not reached: the segment is reserved and its image is outside
                // the RAM budget. Nothing is in flight, so cancelling is safe.
                self.cancel_ckpt(out);
            }
        } else if self.enter_ckpt(CkptStep::LastWrite, CkptStep::Sync) {
            let io = self.io.alloc(IoPurpose::CkptSync);
            out.push(Action::Sync { io });
        }
    }

    /// Moves the checkpoint from step `from` to step `to`. False when it is not
    /// at `from`: a completion of the checkpoint always finds it in the step that
    /// waits for it, because it has one I/O in flight at a time.
    fn enter_ckpt(&mut self, from: CkptStep, to: CkptStep) -> bool {
        let at_from = self.ckpt_at(from);
        debug_assert!(at_from, "the checkpoint is not in step {from:?}");
        match self.ckpt.run.as_mut() {
            Some(run) if at_from => {
                run.step = to;
                true
            }
            _ => false,
        }
    }

    /// The data of the checkpoint is durable: writes the superblock that points at
    /// it, over the older of the two copies.
    pub(crate) fn ckpt_synced(&mut self, now: Time, out: &mut Vec<Action>) {
        if !self.enter_ckpt(CkptStep::Sync, CkptStep::SbWrite) {
            return;
        }
        let (Some(run), Some(old)) = (self.ckpt.run.as_mut(), self.sb.as_ref()) else {
            return self.fail("a checkpoint finds no superblock", out);
        };
        // Two numbers: this superblock and its mirror (D-38).
        let Some(last) = old.sb_seq.checked_add(2) else {
            return self.fail("the superblock numbers of the store are used up", out);
        };
        let sb_seq = last - 1;
        let sb = Superblock {
            sb_seq,
            clean: run.clean,
            ckpt_first_seg: run.segs.first().copied(),
            ckpt_lsn: run.state.ckpt_lsn,
            epoch: self.epoch,
            wall_floor: self.wall_floor.max(now.wall_s),
            ..old.clone()
        };
        run.new_sb = Some(sb.clone());
        self.write_superblock(&sb, out);
    }

    /// The new superblock is written: sync it.
    pub(crate) fn ckpt_sb_written(&mut self, out: &mut Vec<Action>) {
        let (from, to) = if self.ckpt_at(CkptStep::MirrorWrite) {
            (CkptStep::MirrorWrite, CkptStep::MirrorSync)
        } else {
            (CkptStep::SbWrite, CkptStep::SbSync)
        };
        if self.enter_ckpt(from, to) {
            let io = self.io.alloc(IoPurpose::SbSync);
            out.push(Action::Sync { io });
        }
    }

    /// A superblock `Sync` of the checkpoint is done. After the first one the
    /// same superblock goes over the other copy (D-38); after the second, both
    /// copies name the new checkpoint and it takes effect. Only now may the
    /// segments of the previous one be used again (section 12.3, step 8).
    pub(crate) fn ckpt_sb_synced(&mut self, now: Time, out: &mut Vec<Action>) {
        if self.ckpt_at(CkptStep::SbSync) {
            return self.ckpt_mirror(out);
        }
        if !self.ckpt_at(CkptStep::MirrorSync) {
            debug_assert!(false, "a superblock synced for no checkpoint");
            return;
        }
        let Some(run) = self.ckpt.run.take() else {
            return;
        };
        self.sb = run.new_sb;
        self.ckpt_lsn = run.state.ckpt_lsn;
        self.ckpt_replay = Some(run.state.replay_seg);
        let old = std::mem::replace(&mut self.ckpt.live, run.segs);
        self.segs.set_ckpt_held(0);
        self.stats.ckpt_count += 1;
        self.release_at_effect(&old, &run.returned, run.state.replay_seg, out);
        self.wait.note_ckpt(self.segs.ssd_free_counted());
        // The cleaner has not tried since.
        self.ckpt.cleaner_stuck = false;
        // A segment that could not be read gets one more try (section 14.2).
        self.cleaner.read_failed.clear();
        // A segment that stalled for lack of destination space gets another try.
        self.cleaner.no_room.clear();
        self.copies.note_recorded();
        // What was submitted since the start is not in the checkpoint for sure.
        self.ckpt.d0_bytes = self.ckpt.d0_bytes.saturating_sub(run.d0_bytes_at_start);
        self.ckpt.last_ns = now.mono_ns;
    }

    /// Writes the new superblock, now durable, over the copy that still names
    /// the previous checkpoint: nothing of that one may be released while a
    /// copy could lead back to it (D-38).
    fn ckpt_mirror(&mut self, out: &mut Vec<Action>) {
        if !self.enter_ckpt(CkptStep::SbSync, CkptStep::MirrorWrite) {
            return;
        }
        let Some(sb) = self.ckpt.run.as_mut().and_then(|run| run.new_sb.as_mut()) else {
            return self.fail("a checkpoint finds no superblock to mirror", out);
        };
        // Does not overflow: `ckpt_synced` asked for both numbers.
        sb.sb_seq += 1;
        let sb = sb.clone();
        self.write_superblock(&sb, out);
    }

    /// Gives up the running checkpoint: no segment can be had. None of its
    /// `Write`s is in flight. The checkpoint in effect and the superblock stay.
    fn cancel_ckpt(&mut self, out: &mut Vec<Action>) {
        let Some(run) = self.ckpt.run.take() else {
            return;
        };
        self.release_ckpt_segs(&run.segs, out);
        self.segs.set_ckpt_held(0);
        self.stats.ckpt_aborted += 1;
        self.ckpt.retry_above = Some(self.segs.ssd_free());
    }

    /// Makes CKPT segments free, with one `Trim` per run of consecutive ids.
    fn release_ckpt_segs(&mut self, segs: &[SegId], out: &mut Vec<Action>) {
        for &seg in segs {
            let released = self.segs.release_ckpt(seg);
            debug_assert!(released, "segment {} is not a CKPT segment", seg.0);
            self.stats.segs_freed += u64::from(released);
        }
        for (first, count) in SegTab::ranges_of(segs) {
            out.push(Action::Trim {
                offset: ssd_offset(first, 0),
                len: u64::from(count) * u64::from(SEG_SIZE),
            });
        }
    }

    /// Writes `sb` to the place of its `sb_seq` and counts it.
    pub(crate) fn write_superblock(&mut self, sb: &Superblock, out: &mut Vec<Action>) {
        let mut bytes = [0; SB_SIZE as usize];
        encode_superblock(sb, &mut bytes);
        let Some(mut buf) = AlignedBuf::zeroed(bytes.len()) else {
            return self.fail("no buffer for the superblock", out);
        };
        buf.as_mut_slice().copy_from_slice(&bytes);
        self.stats.ssd_bytes_ckpt += SB_SIZE;
        out.push(Action::Write {
            io: self.io.alloc(IoPurpose::SbWrite),
            offset: superblock_offset(sb.sb_seq),
            buf: IoBuf::Owned(buf),
        });
    }
}

/// A slot word as a checkpoint holds it (`docs/formats.md` section 9.2): one that
/// points to the SSD as it is, one that points to a hot copy with the address and
/// the span of the original, any other as 0; the read counter is always 0.
///
/// `Err` with a reason for a durable slot into RAM with no original (INV-9): the
/// record is below `ckpt_lsn`, so nothing would replay it, and a 0 would lose an
/// acknowledged write without a trace.
fn ckpt_word(segs: &SegTab, word: u64) -> Result<u64, String> {
    let slot = word_slot(word);
    if slot.is_empty() {
        return Ok(0);
    }
    let addr = slot.addr();
    if !addr.seg().is_ram_only() {
        return Ok(slot_word(slot.with_freq(0)));
    }
    let Some((home, len)) = segs.hot_header(addr) else {
        if slot.class() == Class::Durable {
            return Err(format!(
                "INV-9: a checkpoint finds a durable slot at {addr:?}, in RAM, with no original"
            ));
        }
        return Ok(0);
    };
    let span = span_of(home.offset(), len.saturating_sub(HOME_LEN));
    Ok(slot_word(Slot::new(
        home,
        slot.tag(),
        slot.class(),
        0,
        span,
    )))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::api::{DiskView, Event, IoError, Machine, Op, Response};
    use crate::ckpt_format::{decode_entry, seg_entry_at, slot_words, CkptEntry};
    use crate::consts::{CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, RAM_SEGS_MIN_SSD, VAL_MAX};
    use crate::ops::{key_hash_of, probe_of};
    use crate::ram::{Area, Urgent};
    use crate::record::{decode_seg_header, encoded_len, SegHeader};
    use crate::segtab::SegState;
    use crate::shard::testkit::*;
    use crate::superblock::decode_superblock;
    use crate::types::Addr;

    /// Main pages one CKPT segment holds when there is no overflow slot: an entry
    /// is 16 + 4096 bytes.
    const PAGES_PER_SEG: u32 = (SEG_SIZE - SEG_HDR) / 4112;

    /// A shard with `nbuckets` main buckets that copies all pages in one tick.
    fn rig_of_buckets(nbuckets: u32) -> D0Rig {
        let mut c = cfg(RAM_SEGS_MIN_SSD);
        (c.nbuckets, c.ckpt_pages_per_tick) = (nbuckets, u32::MAX);
        D0Rig::with(c, SSD_SEGS)
    }

    fn rig_of(pages: u32) -> D0Rig {
        rig_of_buckets(pages * 64)
    }

    fn cput(key: &[u8], value: &[u8], ttl_s: u32) -> Op {
        Op::Put {
            class: Class::Cache,
            key: key.to_vec(),
            value: value.to_vec(),
            ttl_s,
        }
    }

    fn cget(key: &[u8]) -> Op {
        Op::Get {
            class: Class::Cache,
            key: key.to_vec(),
        }
    }

    fn put_ok(rig: &mut D0Rig, key: &[u8], value: &[u8]) {
        assert_eq!(rig.req(dput(key, value, 0)), Response::Ok);
    }

    fn step_of(rig: &D0Rig) -> Option<CkptStep> {
        rig.shard.ckpt.run.as_ref().map(|r| r.step)
    }

    /// Checkpoints in effect so far, and cancelled ones.
    fn counts(rig: &D0Rig) -> (u64, u64) {
        let s = rig.shard.stats();
        (s.ckpt_count, s.ckpt_aborted)
    }

    fn purpose(rig: &D0Rig, io: &Io) -> IoPurpose {
        let (Io::Write { io, .. } | Io::Sync { io, .. } | Io::Read { io, .. }) = io;
        rig.shard.io.purpose(*io).expect("in flight")
    }

    fn of_ckpt(p: IoPurpose) -> bool {
        matches!(
            p,
            IoPurpose::CkptWrite { .. }
                | IoPurpose::CkptSync
                | IoPurpose::SbWrite
                | IoPurpose::SbSync
        )
    }

    fn not_a_check(p: IoPurpose) -> bool {
        !matches!(p, IoPurpose::VerifyRead { .. })
    }

    /// Position in the queue of the first I/O that `hit` names.
    fn find(rig: &D0Rig, hit: impl Fn(IoPurpose) -> bool) -> Option<usize> {
        rig.io.iter().position(|io| hit(purpose(rig, io)))
    }

    /// Completes the first I/O that `hit` names, then ticks.
    fn complete(rig: &mut D0Rig, hit: impl Fn(IoPurpose) -> bool) {
        let at = find(rig, hit).expect("such an I/O is in flight");
        assert!(rig.step_at(at));
    }

    /// The I/O of the checkpoint in flight: at most one at any time.
    fn ckpt_io(rig: &D0Rig) -> Option<IoPurpose> {
        let mut found = rig.io.iter().map(|io| purpose(rig, io));
        let first = found.by_ref().find(|&p| of_ckpt(p));
        assert!(!found.any(of_ckpt), "two I/Os of the checkpoint");
        first
    }

    /// Ticks once with a checkpoint due by its bytes; none is due after that.
    fn start(rig: &mut D0Rig) {
        rig.shard.cfg.ckpt_max_interval_s = u32::MAX;
        rig.shard.cfg.ckpt_d0_bytes = 1;
        rig.tick();
        rig.shard.cfg.ckpt_d0_bytes = u64::MAX;
    }

    /// Goes on with the running checkpoint, and with nothing else, to its end.
    fn finish(rig: &mut D0Rig) {
        while rig.shard.ckpt.run.is_some() {
            match ckpt_io(rig) {
                Some(_) => complete(rig, of_ckpt),
                None => rig.tick(),
            }
        }
    }

    fn checkpoint(rig: &mut D0Rig) {
        let (count, aborted) = counts(rig);
        start(rig);
        finish(rig);
        assert_eq!(counts(rig), (count + 1, aborted));
    }

    /// The `Trim`s so far, taken out; nothing else may be there.
    fn trims(rig: &mut D0Rig) -> Vec<(u64, u64)> {
        let others = std::mem::take(&mut rig.others);
        let ranges = others.into_iter().map(|a| match a {
            Action::Trim { offset, len } => (offset, len),
            other => panic!("not a Trim: {other:?}"),
        });
        ranges.collect()
    }

    fn trim_of(first: SegId, count: u32) -> (u64, u64) {
        (ssd_offset(first, 0), u64::from(count) * u64::from(SEG_SIZE))
    }

    fn slot_of(rig: &D0Rig, class: Class, key: &[u8]) -> Slot {
        let probe = probe_of(key_hash_of(SEED, class, key), class);
        let slots: Vec<Slot> = rig.shard.index.candidates(probe).iter().collect();
        assert_eq!(slots.len(), 1, "{key:?}");
        slots[0]
    }

    /// Puts a cache record in the open buffer of its cache stream: it is read once
    /// and its RAM segment evicted. Completes no I/O.
    fn admit(rig: &mut D0Rig, key: &[u8], ttl_s: u32) -> SegId {
        rig.send(cput(key, b"cached", ttl_s));
        rig.send(cget(key));
        assert_eq!(rig.take_replies().len(), 2);
        let seg = rig.shard.open_new.take().expect("open_new");
        rig.shard.segs.seal(seg);
        rig.shard.new_area.push_back(seg);
        let mut out = Vec::new();
        let victim = Urgent::Queued(Area::New, seg);
        rig.shard.evict_urgent(victim, rig.now, &mut out);
        rig.take_actions(out);
        slot_of(rig, Class::Cache, key).addr().seg()
    }

    /// Writes the open buffer of cache stream `class`.
    fn flush_cache(rig: &mut D0Rig, class: u8) {
        let mut out = Vec::new();
        rig.shard.flush_cache_seg(class, false, &mut out);
        rig.take_actions(out);
        rig.settle();
    }

    /// A checkpoint as the disk holds it.
    struct OnDisk {
        chain: Vec<SegHeader>,
        /// Kind and id of each entry, in order.
        order: Vec<(u8, u32)>,
        /// The words of the main pages, and the overflow slots, in order.
        primary: Vec<u64>,
        overflow: Vec<u64>,
        table: Vec<SegEntry>,
        state: CkptState,
    }

    /// Reads the checkpoint that starts at `first`, which must be whole.
    fn read_ckpt(disk: &MemDisk, first: SegId) -> OnDisk {
        let (mut chain, mut order) = (Vec::new(), Vec::new());
        let (mut primary, mut overflow, mut table) = (Vec::new(), Vec::new(), Vec::new());
        let mut state = None;
        let mut seg = first;
        loop {
            let image = disk.read_at(ssd_offset(seg, 0), SEG_SIZE as usize);
            let header = decode_seg_header(&image).expect("a header");
            assert_eq!((header.seg_id, header.stream), (seg, Stream::Ckpt));
            chain.push(header);
            assert_eq!(header.chain_seq, chain.len() as u64);
            let mut at = SEG_HDR;
            while let Some((entry, next)) = decode_entry(&image, at).expect("a valid entry") {
                at = next;
                match entry {
                    CkptEntry::MainPage { page, body } => {
                        order.push((1, page));
                        primary.extend(slot_words(body));
                    }
                    CkptEntry::Overflow { page, body } => {
                        order.push((2, page));
                        overflow.extend(slot_words(body));
                    }
                    CkptEntry::SegTable { chunk, body } => {
                        order.push((3, chunk));
                        let entries = (0..body.len() / 32).map(|i| seg_entry_at(body, i));
                        table.extend(entries.map(|e| e.expect("a valid entry")));
                    }
                    CkptEntry::State(s) => {
                        order.push((4, 0));
                        state = Some(s);
                    }
                    CkptEntry::End => {
                        order.push((5, 0));
                        assert_eq!(header.next_seg, None);
                        return OnDisk {
                            chain,
                            order,
                            primary,
                            overflow,
                            table,
                            state: state.expect("a state entry"),
                        };
                    }
                }
            }
            seg = header.next_seg.expect("no end entry yet");
        }
    }

    /// The checkpoint in effect, by the superblock of the shard.
    fn in_effect(rig: &D0Rig) -> OnDisk {
        let sb = rig.shard.sb.as_ref().expect("a superblock");
        read_ckpt(&rig.disk, sb.ckpt_first_seg.expect("a checkpoint"))
    }

    fn read_superblock(rig: &D0Rig, sb_seq: u64) -> Superblock {
        let bytes = rig.disk.read_at(superblock_offset(sb_seq), 4096);
        decode_superblock(&bytes).expect("a valid superblock")
    }

    // -----------------------------------------------------------------------
    // When (T-6.2, acceptance 2)
    // -----------------------------------------------------------------------

    #[test]
    fn bytes_in_d0_trigger_a_checkpoint_at_the_limit() {
        for (short, starts) in [(0, true), (1, false)] {
            let mut rig = rig_of(1);
            put_ok(&mut rig, b"k", &[1; 5_000]);
            assert_eq!(rig.shard.stats().ssd_bytes_d0, 8_192);
            rig.shard.cfg.ckpt_d0_bytes = 8_192 + short;
            rig.tick();
            let started = rig.shard.ckpt.run.is_some();
            assert_eq!(started, starts, "{short} bytes short");
        }
    }

    #[test]
    fn time_triggers_a_checkpoint_once_d0_has_changed() {
        const INTERVAL_NS: u64 = 600 * NS_PER_S;
        assert_eq!(CKPT_MAX_INTERVAL_S, 600);
        let mut rig = rig_of(1);
        assert_eq!(rig.shard.cfg.ckpt_d0_bytes, CKPT_D0_BYTES);
        let mut from = rig.now.mono_ns;
        for n in 0..3 {
            // However long ago, without a byte in D0 there is nothing to do.
            rig.now.mono_ns = from + 5 * INTERVAL_NS;
            rig.tick();
            assert!(rig.shard.ckpt.run.is_none());
            rig.now.mono_ns = from + INTERVAL_NS - 1;
            put_ok(&mut rig, b"k", b"v");
            assert!(rig.shard.ckpt.run.is_none());
            rig.now.mono_ns += 1;
            rig.tick();
            assert_eq!(step_of(&rig), Some(CkptStep::LastWrite));
            // The next interval starts at the effect.
            rig.now.mono_ns += 50 * NS_PER_S;
            from = rig.now.mono_ns;
            finish(&mut rig);
            assert_eq!((counts(&rig), rig.shard.ckpt.d0_bytes), ((n + 1, 0), 0));
        }
    }

    // What D0 took while the checkpoint ran is not in it for sure, so it counts for
    // the next one.
    #[test]
    fn bytes_submitted_during_a_checkpoint_count_for_the_next_one() {
        let mut rig = rig_of(1);
        put_ok(&mut rig, b"a", &[1; 5_000]);
        start(&mut rig);
        rig.send(dput(b"b", &[1; 100], 0));
        rig.tick();
        assert_eq!(rig.shard.ckpt.d0_bytes, 8_192 + 4_096);
        rig.settle();
        assert_eq!(counts(&rig), (1, 0));
        assert_eq!(rig.shard.ckpt.d0_bytes, 4_096);
    }

    #[test]
    fn cache_commands_alone_never_trigger_a_checkpoint() {
        let mut rig = rig_of(1);
        (
            rig.shard.cfg.ckpt_d0_bytes,
            rig.shard.cfg.ckpt_max_interval_s,
        ) = (0, 0);
        for i in 0..200u32 {
            let op = cput(&i.to_le_bytes(), &[7; VAL_MAX], 0);
            assert_eq!(rig.req(op), Response::Ok);
            rig.now = at(rig.now.wall_s + 100);
        }
        admit(&mut rig, b"on the ssd", 0);
        flush_cache(&mut rig, 7);
        assert_eq!(rig.shard.stats().ssd_bytes_c, 4_096);
        assert_eq!((counts(&rig), rig.shard.ckpt.d0_bytes), ((0, 0), 0));
        // One durable command is enough then.
        put_ok(&mut rig, b"k", b"v");
        finish(&mut rig);
        assert_eq!(counts(&rig).0, 1);
    }

    #[test]
    fn a_ram_only_or_draining_shard_starts_no_periodic_checkpoint() {
        let mut c = cfg(RAM_SEGS_MIN_SSD);
        (c.ckpt_d0_bytes, c.ckpt_max_interval_s) = (0, 0);
        let mut rig = Rig::new(c);
        rig.now = at(9_000);
        assert_eq!(rig.put(b"k", b"v", 0), Response::Ok);
        assert!(rig.tick().is_empty() && rig.shard.ckpt.run.is_none());

        // Draining, with an operation that still waits for its commit.
        let mut rig = rig_of(1);
        put_ok(&mut rig, b"k", b"v");
        rig.send(dput(b"k", b"w", 0));
        rig.event(Event::Shutdown);
        start(&mut rig);
        assert!(rig.shard.ckpt.run.is_none());
        assert_eq!(counts(&rig), (0, 0));
        rig.settle();
        assert!(matches!(&rig.others[..], [Action::Stopped]));
        assert_eq!(counts(&rig), (1, 0));
        assert!(rig.shard.sb.as_ref().unwrap().clean);
        assert!(in_effect(&rig).state.has_cache);
    }

    // -----------------------------------------------------------------------
    // The copy (acceptance 3, 4)
    // -----------------------------------------------------------------------

    /// The index as `export_page` gives it, all pages.
    fn export(rig: &D0Rig) -> (Vec<u64>, Vec<u64>) {
        let (mut words, mut overflow) = (Vec::new(), Vec::new());
        for page in 0..rig.shard.index.main_pages() {
            let mut primary = [0; PAGE_WORDS];
            let index = &rig.shard.index;
            index.export_page(page, &mut primary, &mut overflow);
            words.extend(primary);
        }
        (words, overflow)
    }

    // Acceptance 3. What is expected comes from the whole records, read with their
    // CRC; the checkpoint itself reads a few header fields.
    #[test]
    fn slots_are_written_by_the_three_rules_in_kind_1_and_kind_2() {
        let mut rig = rig_of_buckets(1);
        // The original ends with its block, so the 8 bytes more of its hot copy would
        // give another span.
        let edge = [5; 3_999];
        put_ok(&mut rig, b"x", &edge);
        put_ok(&mut rig, b"y", b"in D0");
        assert_eq!(encoded_len(1, edge.len(), false), 4_096 - 64);
        rig.fill_first_segment();
        let c_seg = admit(&mut rig, b"c-stream", 0);
        rig.go_cold(SegId(0));
        for key in [&b"x"[..], b"fill0040", b"fill0070"] {
            for _ in 0..2 {
                let got = rig.req(dget(key));
                assert!(matches!(got, Response::Value(_)), "{key:?} {got:?}");
            }
            let slot = slot_of(&rig, Class::Durable, key);
            assert!(slot.addr().seg().is_ram_only());
        }
        for i in 0..3u8 {
            assert_eq!(rig.req(cput(&[i], b"only in RAM", 0)), Response::Ok);
        }

        let (primary, overflow) = export(&rig);
        checkpoint(&mut rig);
        let got = in_effect(&rig);
        // The number of overflow slots stays, the ones written as 0 included.
        assert_eq!((got.primary.len(), got.primary[7]), (512, primary[7]));
        assert_eq!(got.overflow.len() as u64, primary[7]);
        assert_eq!(got.state.n_overflow_slots as usize, overflow.len());
        let mut seen = BTreeSet::new();
        let main = primary[..7].iter().zip(&got.primary).map(|p| (1, p));
        let chained = overflow.iter().zip(&got.overflow).map(|p| (2, p));
        for (kind, (&word, &got)) in main.chain(chained) {
            let slot = word_slot(word);
            let rec = rig.shard.segs.read(slot.addr()).map(|r| r.expect("valid"));
            let home = rec.as_ref().and_then(|r| r.home);
            let (rule, want) = match (slot.addr().seg().is_ram_only(), home) {
                (false, _) => ("ssd", slot.with_freq(0)),
                (true, None) => ("ram", Slot::EMPTY),
                (true, Some(home)) => {
                    let len = rec.expect("read").total_len - 8;
                    let blocks = (home.offset() + len - 1) / 4096 - home.offset() / 4096;
                    let want = slot.with_addr(home, blocks as u8);
                    ("hot", want.with_freq(0))
                }
            };
            assert_eq!(word_slot(got), want, "{slot:?}");
            seen.insert((kind, rule));
            if slot.freq() > 0 {
                seen.insert((kind, "freq"));
            }
        }
        // By number: "x" in the main bucket, the cache segment anywhere.
        let x = slot_of(&rig, Class::Durable, b"x");
        let home = Addr::new(SegId(0), 64).expect("an address");
        let want = slot_word(Slot::new(home, x.tag(), Class::Durable, 0, 0));
        assert!(got.primary[..7].contains(&want));
        let c = slot_of(&rig, Class::Cache, b"c-stream");
        assert_eq!(c.addr().seg(), c_seg);
        assert!(got.overflow.contains(&slot_word(c.with_freq(0))));
        for want in [
            (1, "ssd"),
            (1, "hot"),
            (1, "freq"),
            (2, "ssd"),
            (2, "hot"),
            (2, "ram"),
            (2, "freq"),
        ] {
            assert!(seen.contains(&want), "{want:?} in {seen:?}");
        }
    }

    // Rule 2 in the main bucket: written as 0 between two slots that stay, one of
    // them without its read counter.
    #[test]
    fn a_ram_only_slot_of_the_main_bucket_is_written_as_0() {
        let mut rig = rig_of_buckets(1);
        put_ok(&mut rig, b"a", b"1");
        assert_eq!(rig.req(cput(b"b", b"2", 0)), Response::Ok);
        put_ok(&mut rig, b"c", b"3");
        assert_eq!(rig.req(dget(b"a")), Response::Value(b"1".to_vec()));
        checkpoint(&mut rig);
        let got = in_effect(&rig);
        let [a, c] = [b"a", b"c"].map(|key| slot_of(&rig, Class::Durable, key));
        assert_eq!((a.freq(), c.freq()), (1, 0));
        assert_eq!(
            got.primary[..4],
            [slot_word(a.with_freq(0)), 0, slot_word(c), 0]
        );
        assert!(got.primary[4..].iter().all(|&w| w == 0));
    }

    // Acceptance 4. Commands are answered between two ticks of the copy.
    #[test]
    fn a_tick_copies_no_more_pages_than_it_may() {
        for (pages_per_tick, most) in [(2, 2), (0, 1), (5, 5), (100, 5)] {
            let mut rig = rig_of(5);
            put_ok(&mut rig, b"k", b"v");
            let put = rig.send(dput(b"other", b"w", 0));
            rig.shard.cfg.ckpt_pages_per_tick = pages_per_tick;
            start(&mut rig);
            let mut copied = most;
            while step_of(&rig) == Some(CkptStep::Fill) {
                let run = rig.shard.ckpt.run.as_ref().expect("running");
                assert_eq!(run.next_page, copied);
                assert!(run.staged.is_empty() && !run.tail_staged);
                let get = rig.send(dget(b"k"));
                assert_eq!(rig.take_replies().last().map(|r| r.0), Some(get));
                rig.tick();
                copied = (copied + most).min(5);
            }
            // The page that ends the copy takes the tail along in its tick.
            assert_eq!(copied, 5);
            assert_eq!(step_of(&rig), Some(CkptStep::LastWrite));
            rig.settle();
            assert_eq!(rig.take_replies(), [(put, Response::Ok)]);
            let got = in_effect(&rig);
            assert_eq!(got.state.n_main_pages, 5);
            assert_eq!(got.order[..5], [0, 1, 2, 3, 4].map(|p| (1, p)));
            assert_eq!(got.order[5..], [(3, 0), (4, 0), (5, 0)]);
        }
    }

    // Acceptance 4: a chain is copied whole. The chains of the first and of the last
    // page both lose all their slots once the first page is copied.
    #[test]
    fn a_page_and_its_overflow_slots_are_of_one_tick() {
        let mut rig = rig_of(3);
        let keys_of = |bucket: u32| -> Vec<Vec<u8>> {
            let keys = (0u32..).map(|i| i.to_le_bytes().to_vec());
            let of = |k: &Vec<u8>| key_hash_of(SEED, Class::Durable, k).bucket(192) == bucket;
            keys.filter(of).take(20).collect()
        };
        let keys = [keys_of(0), keys_of(191)].concat();
        for key in &keys {
            put_ok(&mut rig, key, b"old");
        }
        let before = export(&rig);
        assert_eq!((before.0[7], before.1.len()), (13, 26));
        for key in &keys {
            rig.send(ddel(key));
        }
        rig.shard.cfg.ckpt_pages_per_tick = 1;
        // This tick emits the commit of the DELETEs too.
        start(&mut rig);
        assert_eq!(rig.shard.ckpt.run.as_ref().map(|r| r.next_page), Some(1));
        // Events alone copy no page.
        while let Some(io) = rig.io.pop_front() {
            let ev = rig.complete(io);
            rig.event(ev);
        }
        assert_eq!(rig.take_replies().len(), 40);
        assert_eq!(rig.shard.ckpt.run.as_ref().map(|r| r.next_page), Some(1));
        finish(&mut rig);
        let got = in_effect(&rig);
        assert_eq!(got.primary[..512], before.0[..512]);
        assert_eq!(got.overflow, before.1[..13]);
        assert!(got.primary[512..].iter().all(|&w| w == 0));
        assert_eq!(got.state.n_overflow_slots, 13);
    }

    // -----------------------------------------------------------------------
    // The order of the steps (acceptance 5, 6)
    // -----------------------------------------------------------------------

    // The rig refuses a `Sync` with a `Write` of its kind in flight. Here: the whole
    // sequence, one I/O at a time, and what each step may not have done yet.
    #[test]
    fn writes_sync_superblock_sync_in_this_order_one_at_a_time() {
        let mut rig = rig_of(2 * PAGES_PER_SEG + 1);
        put_ok(&mut rig, b"k", b"v");
        checkpoint(&mut rig);
        let old: Vec<SegId> = rig.shard.ckpt.live.clone();
        assert_eq!((old.len(), trims(&mut rig)), (3, vec![]));
        let old_sb = rig.shard.sb.clone().expect("a superblock");
        assert_eq!((old_sb.sb_seq, old_sb.ckpt_lsn), (5, 1));
        put_ok(&mut rig, b"k", b"w");
        start(&mut rig);
        let mut seen = Vec::new();
        while let Some(p) = ckpt_io(&rig) {
            let step = step_of(&rig).expect("running");
            seen.push(match (p, step) {
                (IoPurpose::CkptWrite { .. }, CkptStep::Wait) => "write",
                (IoPurpose::CkptWrite { .. }, CkptStep::LastWrite) => "last write",
                (IoPurpose::CkptSync, CkptStep::Sync) => "sync",
                (IoPurpose::SbWrite, CkptStep::SbWrite) => "sb write",
                (IoPurpose::SbSync, CkptStep::SbSync) => "sb sync",
                (IoPurpose::SbWrite, CkptStep::MirrorWrite) => "mirror write",
                (IoPurpose::SbSync, CkptStep::MirrorSync) => "mirror sync",
                other => panic!("{other:?}"),
            });
            // The checkpoint in effect is untouched, on disk and in the table.
            assert_eq!(rig.shard.ckpt.live, old);
            assert_eq!(rig.shard.sb.as_ref(), Some(&old_sb));
            assert_eq!(rig.shard.ckpt_lsn(), 1);
            assert_eq!(read_ckpt(&rig.disk, old[0]).state.ckpt_lsn, 1);
            assert!(rig.others.is_empty(), "{:?}", rig.others);
            // An event ends one I/O and emits the next one, but after a full
            // segment: pages are copied in `tick` only.
            let io = rig.io.pop_front().expect("in flight");
            assert!(rig.io.is_empty());
            let ev = rig.complete(io);
            rig.event(ev);
            if step == CkptStep::Wait {
                assert_eq!((step_of(&rig), rig.io.len()), (Some(CkptStep::Fill), 0));
                rig.tick();
            }
        }
        let want = [
            "write",
            "write",
            "last write",
            "sync",
            "sb write",
            "sb sync",
            "mirror write",
            "mirror sync",
        ];
        assert_eq!(seen, want);
        // In the `handle` of the last `SyncDone`: the effect.
        assert!(rig.shard.ckpt.run.is_none());
        assert_eq!((counts(&rig), rig.shard.ckpt_lsn()), ((2, 0), 2));
        let new = rig.shard.ckpt.live.clone();
        assert!(new.iter().all(|s| !old.contains(s)));
        let sb = Superblock {
            sb_seq: 7,
            ckpt_first_seg: Some(new[0]),
            ckpt_lsn: 2,
            ..old_sb.clone()
        };
        assert_eq!(read_superblock(&rig, 7), sb);
        // The other copy names the new checkpoint too (D-38).
        let first = Superblock {
            sb_seq: 6,
            ..sb.clone()
        };
        assert_eq!(read_superblock(&rig, 6), first);
        assert_eq!(rig.shard.sb, Some(sb));
        assert!(old.iter().all(|&s| rig.shard.segs.meta(s).is_none()));
        assert_eq!(trims(&mut rig), [trim_of(old[0], 3)]);
        assert_eq!(rig.shard.stats().segs_freed, 3);
    }

    // Planted bug B8 of the review: commits go on while the checkpoint is written,
    // and the superblock still names the LSN its state entry holds. With the
    // install mark of its own moment the replay would skip the records between.
    #[test]
    fn the_superblock_has_the_ckpt_lsn_of_the_state_entry_while_commits_go_on() {
        let mut rig = rig_of(PAGES_PER_SEG + 1);
        put_ok(&mut rig, b"k", b"v");
        start(&mut rig);
        let mut n = 0;
        while rig.shard.ckpt.run.is_some() {
            // One whole commit in every step of the checkpoint.
            let id = rig.send(dput(format!("during{n}").as_bytes(), b"w", 0));
            n += 1;
            rig.tick();
            while !rig.replies.iter().any(|r| r.1 == id) {
                let commit = |io: &Io| !of_ckpt(purpose(&rig, io));
                let at = rig.io.iter().position(commit).expect("the commit");
                rig.step_at(at);
            }
            if let Some(at) = rig.io.iter().position(|io| of_ckpt(purpose(&rig, io))) {
                rig.step_at(at);
            }
        }
        assert_eq!(counts(&rig), (1, 0));
        let sb = read_superblock(&rig, 4);
        let first = sb.ckpt_first_seg.expect("a checkpoint");
        let state = read_ckpt(&rig.disk, first).state;
        assert_eq!(
            (state.ckpt_lsn, sb.ckpt_lsn, rig.shard.ckpt_lsn()),
            (1, 1, 1)
        );
        assert!(n >= 4 && rig.shard.install_mark() == n + 1, "{n} commits");
    }

    // A durable slot into RAM with no original (a broken INV-9): the checkpoint
    // stops the shard and says why, and never writes the slot as 0.
    #[test]
    fn a_durable_slot_in_ram_without_an_original_is_fatal() {
        for overflow in [false, true] {
            let mut rig = rig_of_buckets(1);
            put_ok(&mut rig, b"k", b"v");
            for i in 0..if overflow { 9u8 } else { 1 } {
                assert_eq!(rig.req(cput(&[i], b"only in RAM", 0)), Response::Ok);
            }
            let at = slot_of(&rig, Class::Cache, if overflow { &[8] } else { &[0] }).addr();
            rig.unchecked = true;
            let lost = probe_of(key_hash_of(SEED, Class::Durable, b"lost"), Class::Durable);
            rig.shard.index.insert(lost, at, 0, 0).expect("room");
            start(&mut rig);
            assert!(rig.io.is_empty(), "{:?}", rig.io);
            assert_eq!(rig.shard.phase(), Phase::Stopped);
            let [Action::Fatal { reason }] = &rig.others[..] else {
                panic!("{:?}", rig.others);
            };
            assert!(reason.starts_with("INV-9: "), "{reason}");
        }
    }

    // A segment that is gone, or has no image, when it is to be written: the
    // checkpoint ends the shard instead of waiting for ever.
    #[test]
    fn a_ckpt_segment_lost_before_its_write_is_fatal() {
        for gone in [false, true] {
            let mut rig = rig_of(2);
            rig.shard.cfg.ckpt_pages_per_tick = 1;
            put_ok(&mut rig, b"k", b"v");
            start(&mut rig);
            assert_eq!(step_of(&rig), Some(CkptStep::Fill));
            rig.unchecked = true;
            let seg = rig.shard.ckpt.run.as_ref().expect("running").segs[0];
            if gone {
                assert!(rig.shard.segs.release_ckpt(seg));
            } else {
                rig.shard.segs.meta_mut(seg).expect("in use").image = None;
            }
            let mut out = Vec::new();
            rig.shard.close_ckpt_seg(seg, false, &mut out);
            assert!(matches!(&out[..], [Action::Fatal { .. }]), "{out:?}");
            assert_eq!(rig.shard.phase(), Phase::Stopped);
        }
    }

    // Acceptance 6: one `Trim` for each run of ids, in order.
    #[test]
    fn the_old_chain_goes_back_with_one_trim_for_each_run() {
        let mut rig = rig_of(1);
        put_ok(&mut rig, b"k", b"v");
        for seg in [9, 7, 6, 12].map(SegId) {
            assert!(rig.shard.segs.restore_reserved(seg, Stream::Ckpt));
            rig.shard.ckpt.live.push(seg);
        }
        checkpoint(&mut rig);
        let want = [(6, 2), (9, 1), (12, 1)].map(|(s, n)| trim_of(SegId(s), n));
        assert_eq!(trims(&mut rig), want);
    }

    // The states a CKPT segment goes through, and its fields.
    #[test]
    fn a_ckpt_segment_goes_from_reserved_to_open_to_sealed_to_free() {
        let mut rig = rig_of(PAGES_PER_SEG + 1);
        put_ok(&mut rig, b"k", b"v");
        rig.shard.cfg.ckpt_pages_per_tick = PAGES_PER_SEG;
        let ram = rig.shard.segs.ram_used();
        start(&mut rig);
        let metas = |rig: &D0Rig| -> Vec<_> {
            let segs = rig.shard.ckpt.run.as_ref().expect("running").segs.iter();
            let metas = segs.map(|&s| rig.shard.segs.meta(s).expect("in use").clone());
            let metas: Vec<_> = metas.collect();
            for m in &metas {
                assert_eq!((m.stream, m.reserve_at_alloc), (Stream::Ckpt, 0));
            }
            metas
        };
        assert_eq!(
            metas(&rig).iter().map(|m| m.state).collect::<Vec<_>>(),
            [SegState::Open]
        );
        rig.tick();
        let m = metas(&rig);
        assert_eq!((m[0].state, m[0].flushed), (SegState::Sealed, SEG_SIZE));
        assert!(matches!(m[0].image, Some(SegImage::Frozen(_))));
        assert_eq!(m[1].state, SegState::Reserved);
        assert!(m[1].image.is_none());
        // `step` completes the `Write` and ticks: the second one is full of the tail.
        assert!(rig.step());
        let m = metas(&rig);
        assert!(m[0].image.is_none());
        assert_eq!((m[0].chain_seq, m[1].chain_seq), (1, 2));
        assert_eq!((m[1].state, m[1].flushed), (SegState::Sealed, 8_192));
        assert_eq!(rig.shard.segs.ram_used(), ram, "outside the budget");
        finish(&mut rig);
        let live = rig.shard.ckpt.live.clone();
        for &seg in &live {
            let m = rig.shard.segs.meta(seg).expect("in use");
            assert_eq!((m.state, m.durable), (SegState::Sealed, 0));
        }
        let chain = in_effect(&rig).chain;
        assert_eq!((chain[0].next_seg, chain.len()), (Some(live[1]), 2));
        put_ok(&mut rig, b"k", b"w");
        checkpoint(&mut rig);
        assert!(live.iter().all(|&s| rig.shard.segs.meta(s).is_none()));
    }

    // -----------------------------------------------------------------------
    // Commits at the same time (INV-1, INV-19)
    // -----------------------------------------------------------------------

    /// A checkpoint and a commit with a `Sync` in flight each. `sb`: the one of the
    /// superblock. Returns the request of the PUT.
    fn two_syncs(sb: bool) -> (D0Rig, u32) {
        let mut rig = rig_of(1);
        put_ok(&mut rig, b"k", b"v");
        start(&mut rig);
        for _ in 0..if sb { 3 } else { 1 } {
            complete(&mut rig, of_ckpt);
        }
        let id = rig.send(dput(b"k", b"w", 0));
        rig.tick();
        complete(&mut rig, |p| matches!(p, IoPurpose::CommitWrite));
        let step = if sb { CkptStep::SbSync } else { CkptStep::Sync };
        assert_eq!((step_of(&rig), rig.io.len()), (Some(step), 2));
        (rig, id)
    }

    // Only the commit's own `SyncDone` makes it durable, even though the other `Sync`
    // may have covered its writes; and only its own moves the checkpoint.
    #[test]
    fn a_commit_and_a_checkpoint_each_wait_for_their_own_sync() {
        for sb in [false, true] {
            // The `Sync` of the checkpoint first.
            let (mut rig, id) = two_syncs(sb);
            complete(&mut rig, of_ckpt);
            assert!(rig.replies.is_empty());
            let d0 = rig.shard.d0.as_ref().expect("a log");
            assert_eq!((d0.durable_lsn(), d0.in_flight()), (1, true));
            assert_eq!(rig.shard.install_mark(), 1);
            assert!(find(&rig, |p| matches!(p, IoPurpose::CommitSync)).is_some());
            complete(&mut rig, |p| matches!(p, IoPurpose::CommitSync));
            assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
            finish(&mut rig);
            assert_eq!(in_effect(&rig).state.ckpt_lsn, 1);

            // The one of the commit first.
            let (mut rig, id) = two_syncs(sb);
            let step = step_of(&rig);
            complete(&mut rig, |p| matches!(p, IoPurpose::CommitSync));
            assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
            assert_eq!((step_of(&rig), rig.io.len()), (step, 1));
            assert_eq!((counts(&rig), rig.shard.ckpt_lsn()), ((0, 0), 0));
            finish(&mut rig);
            assert_eq!((counts(&rig), rig.shard.ckpt_lsn()), ((1, 0), 1));
        }
    }

    // The `Sync` of the checkpoint goes out with the `Write` of a commit in flight,
    // and says nothing about it.
    #[test]
    fn a_checkpoint_does_not_wait_for_the_writes_of_a_commit() {
        let mut rig = rig_of(1);
        put_ok(&mut rig, b"k", b"v");
        let id = rig.send(dput(b"k", b"w", 0));
        start(&mut rig);
        assert_eq!(rig.io.len(), 2);
        for _ in 0..2 {
            complete(&mut rig, of_ckpt);
        }
        assert_eq!(step_of(&rig), Some(CkptStep::SbWrite));
        assert!(find(&rig, |p| matches!(p, IoPurpose::CommitWrite)).is_some());
        assert!(rig.replies.is_empty() && !rig.disk.unsynced.is_empty());
        rig.settle();
        assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
        assert_eq!(counts(&rig), (1, 0));
    }

    // -----------------------------------------------------------------------
    // The state entry and the table (acceptance 9, 11)
    // -----------------------------------------------------------------------

    /// Runs a PUT as far as it goes without a verification read. True when it has
    /// been answered.
    fn put_without_reads(rig: &mut D0Rig, key: &[u8], value: &[u8]) -> bool {
        rig.send(dput(key, value, 0));
        rig.tick();
        while let Some(at) = find(rig, not_a_check) {
            assert!(rig.step_at(at));
        }
        rig.take_replies().len() == 1
    }

    /// The state entry of the checkpoint in effect: its replay point, and the fields
    /// that must agree with the shard.
    fn check_state(rig: &D0Rig, replay: (SegId, u32, u64), ckpt_lsn: u64) {
        let got = in_effect(rig);
        let s = got.state;
        let from = (s.replay_seg, s.replay_off, s.replay_chain_seq);
        assert_eq!((from, s.ckpt_lsn), (replay, ckpt_lsn));
        assert_eq!((s.epoch, s.has_cache), (EPOCH, false));
        assert_eq!(s.n_main_pages, rig.shard.cfg.nbuckets.div_ceil(64));
        assert_eq!(s.n_overflow_slots as usize, got.overflow.len());
        assert_eq!(s.n_seg_entries as usize, got.table.len());
        assert_eq!((s.next_lsn, s.wall_floor), (rig.next_lsn(), rig.now.wall_s));
        assert_eq!(s.next_seg_seq, rig.shard.segs.next_seg_seq());
        assert_eq!(rig.shard.ckpt_lsn(), ckpt_lsn);
        // The segment has the number the state entry gives it.
        let header = rig.disk.read_at(ssd_offset(s.replay_seg, 0), 64);
        if let Ok(h) = decode_seg_header(&header) {
            assert_eq!((h.stream, h.chain_seq), (Stream::D0, s.replay_chain_seq));
        }
    }

    #[test]
    fn the_replay_point_is_the_first_record_not_installed() {
        let mut rig = rig_of(1);
        rig.fill_first_segment();
        rig.go_cold(SegId(0));
        // It waits for the read of the record it replaces, with an installed one
        // behind it.
        let lsn = rig.next_lsn();
        assert!(!put_without_reads(&mut rig, b"fill0000", b"waits"));
        assert!(put_without_reads(&mut rig, b"other", b"v"));
        let addr = rig.shard.uninstalled_lsns()[&lsn];
        assert_eq!((addr.seg(), rig.next_lsn()), (SegId(1), lsn + 2));
        assert_eq!(rig.shard.install_mark(), lsn - 1);
        checkpoint(&mut rig);
        check_state(&rig, (SegId(1), addr.offset(), 2), lsn - 1);

        // In a segment whose image has been evicted: `chain_seq` is still right.
        // The full checks after every event would take most of the test's time.
        rig.unchecked = true;
        let mut i = 0u32;
        while rig.shard.new_area.is_empty() {
            let key = [b"new-", &i.to_le_bytes()[..]].concat();
            assert!(put_without_reads(&mut rig, &key, &[1; VAL_MAX]));
            i += 1;
        }
        rig.unchecked = false;
        rig.go_cold(SegId(1));
        checkpoint(&mut rig);
        check_state(&rig, (SegId(1), addr.offset(), 2), lsn - 1);

        // Installed at last: the tail again.
        rig.settle();
        assert_eq!(rig.take_replies().len(), 1);
        put_ok(&mut rig, b"last", b"v");
        let d0 = rig.shard.d0.as_ref().expect("a log");
        let open = d0.open_seg().expect("open");
        let fill = rig.shard.segs.meta(open).expect("in use").fill;
        assert!(fill < SEG_SIZE && open != SegId(1));
        checkpoint(&mut rig);
        check_state(&rig, (open, fill, 3), rig.next_lsn() - 1);
    }

    #[test]
    fn with_everything_installed_the_replay_point_is_the_tail() {
        let mut rig = rig_of(1);
        put_ok(&mut rig, b"k", b"v");
        checkpoint(&mut rig);
        check_state(&rig, (SegId(0), 4_096, 1), 1);
        // The last commit fills the segment: the next record opens the reserved one.
        loop {
            let fill = rig.shard.segs.meta(SegId(0)).expect("in use").fill;
            if fill == SEG_SIZE {
                break;
            }
            let room = (SEG_SIZE - fill - 64) as usize;
            put_ok(&mut rig, b"k", &vec![1; room.min(VAL_MAX)]);
        }
        let d0 = rig.shard.d0.as_ref().expect("a log");
        assert_eq!(d0.open_seg(), Some(SegId(0)));
        let reserved = d0.reserved_seg();
        checkpoint(&mut rig);
        check_state(&rig, (reserved, 64, 2), rig.next_lsn() - 1);
        let next = rig.next_lsn();
        rig.send(dput(b"k", b"w", 0));
        assert_eq!(
            rig.shard.uninstalled_lsns()[&next],
            Addr::new(reserved, 64).expect("an address")
        );
    }

    // A store without a record, which only a clean shutdown (T-6.4) checkpoints; and
    // one with its first record still on its way to the disk.
    #[test]
    fn the_replay_point_of_a_new_store_is_the_start_of_its_log() {
        for clean in [true, false] {
            let mut rig = rig_of(1);
            if clean {
                rig.event(Event::Shutdown);
            } else {
                rig.send(dput(b"k", b"v", 0));
                let mut out = Vec::new();
                assert!(rig.shard.start_ckpt(false, rig.now, &mut out));
                rig.take_actions(out);
            }
            finish(&mut rig);
            let s = in_effect(&rig).state;
            let from = (s.replay_seg, s.replay_off, s.replay_chain_seq);
            assert_eq!((from, s.ckpt_lsn), ((SegId(0), 64, 1), 0));
            assert_eq!((s.next_lsn, s.has_cache), (1 + u64::from(!clean), clean));
            assert_eq!(read_superblock(&rig, 4).clean, clean);
            assert!(rig.replies.is_empty());
        }
    }

    // Acceptance 11.
    #[test]
    fn the_table_holds_every_segment_in_use_but_the_ckpt_ones() {
        let mut rig = rig_of(PAGES_PER_SEG + 1);
        rig.fill_first_segment();
        checkpoint(&mut rig);
        let old = rig.shard.ckpt.live.clone();
        let written = admit(&mut rig, b"written", 3_600);
        flush_cache(&mut rig, 1);
        let open = admit(&mut rig, b"open", 0);
        put_ok(&mut rig, b"k", b"v");
        let mut want = Vec::new();
        for seg in rig.shard.segs.ssd_ids_in_use() {
            let m = rig.shard.segs.meta(seg).expect("in use");
            if m.stream != Stream::Ckpt {
                want.push(SegEntry {
                    seg,
                    state: m.state,
                    stream: m.stream,
                    fill: m.fill,
                    rec_total: m.rec_total,
                    rec_live: m.rec_live,
                    max_expire: m.max_expire,
                    seg_seq: m.seg_seq,
                });
            }
        }
        checkpoint(&mut rig);
        let got = in_effect(&rig);
        assert_eq!(got.table, want);
        assert!(got.table.is_sorted_by_key(|e| e.seg));
        let d0 = rig.shard.d0.as_ref().expect("a log");
        for want in [
            (SegId(0), SegState::Sealed, Stream::D0),
            (d0.open_seg().expect("open"), SegState::Open, Stream::D0),
            (d0.reserved_seg(), SegState::Reserved, Stream::D0),
            (open, SegState::Open, Stream::C(7)),
            (written, SegState::Sealed, Stream::C(1)),
        ] {
            let mut entries = got.table.iter().map(|e| (e.seg, e.state, e.stream));
            assert!(entries.any(|e| e == want), "{want:?}");
        }
        assert_eq!(got.table.len(), 5);
        assert_eq!((got.chain.len(), old.len()), (2, 2));
    }

    // Acceptance 10: a table with more entries than a chunk holds.
    #[test]
    fn a_long_table_is_written_in_chunks() {
        let mut c = cfg(RAM_SEGS_MIN_SSD);
        c.ckpt_pages_per_tick = u32::MAX;
        let mut rig = D0Rig::with(c, 2_100);
        // Reserved by nothing: the checks would say so.
        rig.unchecked = true;
        put_ok(&mut rig, b"k", b"v");
        for seg in 2..2_050 {
            assert!(rig.shard.segs.restore_reserved(SegId(seg), Stream::D0));
        }
        checkpoint(&mut rig);
        let got = in_effect(&rig);
        let want = [(1, 0), (3, 0), (3, 1), (3, 2), (4, 0), (5, 0)];
        assert_eq!(got.order, want);
        assert!(got.table.iter().map(|e| e.seg.0).eq(0..2_050));
        assert_eq!(got.state.n_seg_entries, 2_050);
    }

    // Acceptance 7: the 16 bytes of 0 after the last entry are written, even when it
    // ends with a block.
    #[test]
    fn a_segment_whose_entries_end_with_a_block_is_written_with_one_more() {
        // 64 + (16 + 4096) + (16 + 32 * n) + (16 + 64) + 16 is 8192 for n = 122.
        for (n, fill, len) in [(121, 8_160, 8_192), (122, 8_192, 12_288)] {
            let mut rig = D0Rig::with(cfg(RAM_SEGS_MIN_SSD), 200);
            rig.unchecked = true;
            put_ok(&mut rig, b"k", b"v");
            for seg in 2..n {
                assert!(rig.shard.segs.restore_reserved(SegId(seg), Stream::D0));
            }
            start(&mut rig);
            let seg = rig.shard.ckpt.run.as_ref().expect("running").segs[0];
            assert_eq!(rig.shard.segs.meta(seg).map(|m| m.fill), Some(fill));
            let Some(Io::Write { offset, data, .. }) = rig.io.front() else {
                panic!("{:?}", rig.io);
            };
            assert_eq!((*offset, data.len()), (ssd_offset(seg, 0), len));
            assert!(data[fill as usize..].iter().all(|&b| b == 0));
            finish(&mut rig);
            assert_eq!(in_effect(&rig).table.len(), n as usize);
        }
    }

    // -----------------------------------------------------------------------
    // Segments: reserves, cancel (acceptance 8, 12)
    // -----------------------------------------------------------------------

    // What a checkpoint holds counts as free, so it refuses no durable command.
    #[test]
    fn a_running_checkpoint_does_not_refuse_durable_commands() {
        let mut rig = rig_of(2 * PAGES_PER_SEG + 1);
        put_ok(&mut rig, b"k", b"v");
        // 509 pages of 4128 bytes: 3 segments, and one to spare.
        assert_eq!(rig.shard.segs.ckpt_segs_needed(), 4);
        let level = rig.shard.segs.reserve_put();
        assert_eq!(level, 2 * 4 + 2 + 8);
        rig.leave_free(level + 1);
        start(&mut rig);
        let segs = &rig.shard.segs;
        assert_eq!(
            (segs.ssd_free(), segs.ssd_free_counted()),
            (level - 1, level + 1)
        );
        assert!(put_without_reads(&mut rig, b"k", b"w"));
        assert_eq!(rig.shard.stats().full_ssd, 0);
    }

    /// Gives back one of the segments `leave_free` took.
    fn give_back(rig: &mut D0Rig) {
        let seg = rig.shard.ckpt.live.pop().expect("one is left");
        assert!(rig.shard.segs.release_ckpt(seg));
    }

    // Acceptance 8. The checkpoint needs three segments and finds `free`.
    #[test]
    fn a_checkpoint_without_a_segment_is_cancelled_and_tried_again_later() {
        for free in 0..3 {
            let mut rig = rig_of(2 * PAGES_PER_SEG + 1);
            put_ok(&mut rig, b"k", b"v");
            checkpoint(&mut rig);
            put_ok(&mut rig, b"k", b"w");
            rig.leave_free(free);
            let before = (rig.shard.sb.clone(), rig.shard.ckpt.live.clone());
            let ranges = rig.shard.segs.free_ranges();
            // Due from here on.
            rig.shard.cfg.ckpt_d0_bytes = 1;
            rig.settle();
            assert_eq!(counts(&rig), (1, 1), "{free} free");
            assert!(rig.shard.ckpt.run.is_none());
            // Everything it took is free again, with `Trim`s; nothing else changed.
            assert_eq!(rig.shard.segs.free_ranges(), ranges);
            assert_eq!(rig.shard.stats().segs_freed, u64::from(free));
            let want: Vec<_> = ranges.iter().map(|&(s, n)| trim_of(s, n)).collect();
            assert_eq!(trims(&mut rig), want);
            let after = (rig.shard.sb.clone(), rig.shard.ckpt.live.clone());
            assert_eq!((after, rig.shard.ckpt_lsn()), (before, 1));
            // It does not try again in every tick, and commands go on.
            for _ in 0..5 {
                assert_eq!(rig.req(dget(b"k")), Response::Value(b"w".to_vec()));
            }
            assert_eq!(counts(&rig), (1, 1));
            // One more free segment is worth an attempt.
            for more in free + 1..=3 {
                give_back(&mut rig);
                rig.settle();
                let failed = u64::from(more.min(2) - free) + 1;
                let want = (1 + u64::from(more == 3), failed);
                assert_eq!(counts(&rig), want, "{more} free");
            }
            assert_eq!(in_effect(&rig).state.ckpt_lsn, 2);
        }
    }

    // `N` free segments are enough for another attempt, even when the cancelled one
    // left more.
    #[test]
    fn after_a_cancel_enough_free_segments_allow_a_new_attempt() {
        for (free, starts) in [(1, false), (2, true)] {
            let mut rig = rig_of(1);
            put_ok(&mut rig, b"k", b"v");
            rig.leave_free(free);
            rig.shard.ckpt.retry_above = Some(60);
            assert_eq!(rig.shard.segs.ckpt_segs_needed(), 2);
            start(&mut rig);
            assert_eq!(rig.shard.ckpt.run.is_some(), starts, "{free} free");
        }
    }

    // -----------------------------------------------------------------------
    // Everything else that can happen meanwhile
    // -----------------------------------------------------------------------

    /// I/Os of a checkpoint of two segments: two writes, a sync, the superblock and
    /// its sync.
    const IOS: usize = 7;

    /// Such a checkpoint with `n` of its I/Os done.
    fn after_ios(n: usize) -> D0Rig {
        let mut rig = rig_of(PAGES_PER_SEG + 1);
        put_ok(&mut rig, b"k", b"v");
        start(&mut rig);
        for _ in 0..n {
            complete(&mut rig, of_ckpt);
        }
        rig
    }

    #[test]
    fn shutdown_waits_for_the_running_checkpoint() {
        for n in 0..IOS {
            for ckpt_first in [false, true] {
                let mut rig = after_ios(n);
                let id = rig.send(dput(b"k", b"w", 0));
                rig.event(Event::Shutdown);
                let late = rig.send(dget(b"k"));
                assert_eq!(rig.take_replies(), [(late, Response::ErrShuttingDown)]);
                rig.tick();
                if ckpt_first {
                    finish(&mut rig);
                    assert_eq!(rig.shard.phase(), Phase::Draining);
                    assert_eq!(counts(&rig), (1, 0));
                    assert!(!rig.shard.sb.as_ref().unwrap().clean);
                }
                while let Some(at) = find(&rig, |p| !of_ckpt(p)) {
                    assert!(rig.step_at(at));
                }
                assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
                assert_eq!(rig.shard.phase(), Phase::Draining);
                finish(&mut rig);
                assert_eq!(counts(&rig), (2, 0), "after {n} I/Os");
                let sb = rig.shard.sb.as_ref().unwrap();
                assert!(sb.clean && in_effect(&rig).state.has_cache);
                assert!(read_superblock(&rig, sb.sb_seq - 1).clean);
                assert!(matches!(
                    &rig.others[..],
                    [Action::Trim { .. }, Action::Stopped]
                ));
                assert!(rig.shard.phase() == Phase::Stopped && rig.io.is_empty());
            }
        }
    }

    // While `Draining` too, the copy goes on in `tick` and asks for the next one.
    #[test]
    fn a_checkpoint_asks_for_ticks_while_it_copies() {
        let mut rig = rig_of(4);
        put_ok(&mut rig, b"k", b"v");
        rig.shard.cfg.ckpt_pages_per_tick = 1;
        start(&mut rig);
        rig.event(Event::Shutdown);
        assert_eq!(rig.shard.phase(), Phase::Draining);
        for ticks in 2.. {
            let mut out = Vec::new();
            Machine::tick(&mut rig.shard, rig.now, &mut out);
            let wakes = out.iter().any(|a| matches!(a, Action::WakeAt { .. }));
            rig.take_actions(out);
            assert_eq!(wakes, step_of(&rig) == Some(CkptStep::Fill));
            if !wakes {
                assert_eq!((ticks, rig.io.len()), (4, 1));
                break;
            }
        }
        finish(&mut rig);
        assert_eq!(counts(&rig), (2, 0));
        let sb = rig.shard.sb.as_ref().unwrap();
        assert!(sb.clean && in_effect(&rig).state.has_cache);
        assert!(read_superblock(&rig, sb.sb_seq - 1).clean);
        assert!(matches!(
            &rig.others[..],
            [Action::Trim { .. }, Action::Stopped]
        ));
    }

    // Cancelled in a `tick`, with nothing in flight: no event follows, so that `tick`
    // has to end the shutdown.
    #[test]
    fn a_cancelled_periodic_checkpoint_is_followed_by_a_clean_attempt() {
        let mut rig = rig_of(PAGES_PER_SEG + 1);
        put_ok(&mut rig, b"k", b"v");
        rig.leave_free(1);
        rig.shard.cfg.ckpt_pages_per_tick = 10;
        let dirty = rig.shard.sb.clone();
        start(&mut rig);
        rig.event(Event::Shutdown);
        assert!(rig.others.is_empty() && rig.io.is_empty());
        while counts(&rig).1 == 0 {
            assert_eq!(step_of(&rig), Some(CkptStep::Fill));
            rig.tick();
        }
        assert_eq!(counts(&rig), (0, 1));
        assert_eq!(rig.shard.phase(), Phase::Draining);
        assert!(matches!(&rig.others[..], [Action::Trim { .. }]));
        while rig.shard.phase() != Phase::Stopped {
            assert_eq!(step_of(&rig), Some(CkptStep::Fill));
            rig.tick();
        }
        assert_eq!(counts(&rig), (0, 2));
        assert_eq!(rig.shard.sb, dirty);
        let others = &rig.others[..];
        assert!(
            matches!(
                others,
                [Action::Trim { .. }, Action::Trim { .. }, Action::Stopped]
            ),
            "{others:?}"
        );
    }

    #[test]
    fn an_error_of_any_io_of_the_checkpoint_is_fatal() {
        for n in 0..IOS {
            let mut rig = after_ios(n);
            let result = Err(IoError::Os(5));
            let ev = match rig.io.pop_front().expect("in flight") {
                Io::Write { io, .. } => Event::WriteDone { io, result },
                Io::Sync { io, .. } => Event::SyncDone { io, result },
                Io::Read { .. } => panic!("no read"),
            };
            rig.unchecked = true;
            rig.event(ev);
            assert!(matches!(&rig.others[..], [Action::Fatal { .. }]));
            assert_eq!(rig.shard.phase(), Phase::Stopped);
            assert_eq!((counts(&rig), rig.shard.ckpt_lsn()), ((0, 0), 0));
            assert!(rig.io.is_empty() && rig.shard.ckpt.live.is_empty());
        }
    }

    // A cache segment is reclaimed, trimmed and used again after the page with a slot
    // into it was copied. The checkpoint goes on; the slot dangles, and
    // `has_cache = 0` says that nobody may follow it.
    #[test]
    fn a_cache_segment_goes_and_comes_back_during_the_copy() {
        let mut rig = rig_of(100);
        rig.shard.cfg.ckpt_pages_per_tick = 1;
        let mut keys = (0u32..).map(|i| i.to_le_bytes());
        let in_page_0 = |k: &[u8; 4]| key_hash_of(SEED, Class::Cache, k).bucket(6_400) < 64;
        let key = keys.find(in_page_0).expect("a key of the first page");
        let seg = admit(&mut rig, &key, 700);
        flush_cache(&mut rig, 0);
        put_ok(&mut rig, b"k", b"v");
        let slot = slot_of(&rig, Class::Cache, &key);
        start(&mut rig);
        assert_eq!(rig.shard.ckpt.run.as_ref().map(|r| r.next_page), Some(1));
        // Expired: read, walked, freed, and taken again by another stream.
        rig.now = at(rig.now.wall_s + 700);
        rig.tick();
        while rig.shard.segs.meta(seg).is_some() {
            if !rig.step() {
                rig.tick();
            }
        }
        assert_eq!(trims(&mut rig), [trim_of(seg, 1)]);
        assert_eq!(admit(&mut rig, b"again", 0), seg);
        assert_eq!(step_of(&rig), Some(CkptStep::Fill));
        finish(&mut rig);
        let got = in_effect(&rig);
        assert!(got.primary.contains(&slot_word(slot.with_freq(0))));
        assert!(!got.state.has_cache);
        let back = Response::Value(b"cached".to_vec());
        assert_eq!(rig.req(cget(b"again")), back);
    }

    #[test]
    fn superblocks_take_turns_and_the_newest_is_never_overwritten() {
        let mut rig = rig_of(1);
        for n in 1..=5u64 {
            put_ok(&mut rig, b"k", &[n as u8]);
            checkpoint(&mut rig);
            // Both copies name checkpoint `n` (D-38).
            for seq in [2 + 2 * n, 3 + 2 * n] {
                let sb = read_superblock(&rig, seq);
                assert_eq!((sb.sb_seq, sb.ckpt_lsn, sb.clean), (seq, n, false));
                assert_eq!(sb.ckpt_first_seg, Some(rig.shard.ckpt.live[0]));
            }
        }
        // One page, a table, a state and an end entry are two blocks; a superblock.
        assert_eq!(rig.shard.stats().ssd_bytes_ckpt, 5 * (8_192 + 2 * 4_096));
    }

    // The superblock and its mirror take two numbers.
    #[test]
    fn a_checkpoint_needs_two_superblock_numbers() {
        for (left, fits) in [(2, true), (1, false)] {
            let mut rig = rig_of(1);
            put_ok(&mut rig, b"k", b"v");
            rig.shard.sb.as_mut().unwrap().sb_seq = u64::MAX - left;
            rig.unchecked = true;
            start(&mut rig);
            while ckpt_io(&rig).is_some() {
                complete(&mut rig, of_ckpt);
            }
            if fits {
                assert_eq!(rig.shard.sb.as_ref().unwrap().sb_seq, u64::MAX);
                assert_eq!(counts(&rig), (1, 0));
            } else {
                assert!(matches!(&rig.others[..], [Action::Fatal { .. }]));
                assert_eq!(rig.shard.stats().ssd_bytes_ckpt, 8_192);
            }
        }
    }
}
