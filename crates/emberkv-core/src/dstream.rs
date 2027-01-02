//! The streams D1 and D2 (`docs/architecture.md` sections 7, 12.3 and 14.3):
//! copies of durable records that the cleaner moves out of older segments.
//!
//! Records are appended to the open segment of the stream and read from its image.
//! A segment goes to the disk when it is full, and as far as it is filled when a
//! checkpoint starts. As in D0, each write starts at a new block and no block is
//! written twice (INV-10). Unlike D0, no write has a sync of its own: until the next
//! checkpoint the original of every copy is intact in its old segment, and step 1
//! of that checkpoint syncs the copies before anything else.
//!
//! The image of a segment stays until the segment is sealed and its last
//! `WriteDone` is in: before that the disk does not hold all of its records.

use std::collections::{BTreeMap, BTreeSet};

use crate::api::{Action, IoBuf};
use crate::commit::unsubmitted_blocks;
use crate::consts::{SEG_HDR, SEG_SIZE};
use crate::cstream::REC_MIN;
use crate::io::IoPurpose;
use crate::record::{encoded_len, RecordSpec};
use crate::segtab::{ssd_offset, SegState};
use crate::shard::Shard;
use crate::types::{Addr, SegId, Stream, Time};

/// D1 and D2, in the order of `CopyStreams::open`.
pub(crate) const COPY_STREAMS: [Stream; 2] = [Stream::D1, Stream::D2];

/// State of the streams D1 and D2. Segment states live in the `SegTab`.
#[derive(Debug, Default)]
pub(crate) struct CopyStreams {
    /// The `Open` segment of D1 and of D2.
    pub(crate) open: [Option<SegId>; COPY_STREAMS.len()],
    /// Segments with a `Write` in flight, and how many.
    pub(crate) writing: BTreeMap<SegId, u32>,
    /// Segments with submitted bytes that no sync has confirmed.
    unsynced: BTreeSet<SegId>,
    /// What the `Sync` in flight confirms: segments, each with its `flushed`.
    syncing: Vec<(SegId, u32)>,
    /// Segments taken since the start of the checkpoint in effect.
    unrecorded: BTreeSet<SegId>,
}

impl CopyStreams {
    /// True when D1 or D2 took a segment that the checkpoint in effect does not
    /// have. One that it has is lost to the free space whatever happens next.
    pub(crate) fn has_unrecorded(&self) -> bool {
        !self.unrecorded.is_empty()
    }

    /// A checkpoint took effect. The cleaner rested while it ran, so it has
    /// every segment taken so far.
    pub(crate) fn note_recorded(&mut self) {
        self.unrecorded.clear();
    }
}

/// What step 1 of a checkpoint waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopiesLeft {
    /// Everything appended to D1 and D2 is synced.
    Nothing,
    /// A `WriteDone`.
    Writes,
    /// The `SyncDone` of the `Sync` just emitted.
    Sync,
}

impl Shard {
    /// Appends `spec`, the copy of a durable record, to `stream` (D1 or D2; any
    /// other is refused), opening a segment when there is none. A segment without
    /// room for the record is closed and written first. `None` when no segment can
    /// be had, on the SSD or for the image, and while a checkpoint runs: the
    /// cleaner rests then, and step 1 of the checkpoint relies on it.
    ///
    /// The record keeps every field of `spec`. The slot, and `rec_live` of both
    /// segments, are left to the caller.
    pub(crate) fn append_copy(
        &mut self,
        stream: Stream,
        spec: &RecordSpec,
        now: Time,
        out: &mut Vec<Action>,
    ) -> Option<Addr> {
        let idx = COPY_STREAMS.iter().position(|&s| s == stream)?;
        let total_len = encoded_len(spec.key.len(), spec.value.len(), spec.home.is_some());
        // Do not open a segment for a record that would not fit in it.
        let fits_empty = SEG_HDR
            .checked_add(total_len)
            .is_some_and(|end| end <= SEG_SIZE);
        if self.ckpt.run.is_some() || !fits_empty {
            return None;
        }
        let in_open = self.copies.open[idx].and_then(|seg| self.segs.append(seg, spec));
        let addr = match in_open {
            Some(addr) => addr,
            None => {
                self.close_copy_seg(idx, out);
                self.note_index_size();
                if self.ram_available() == 0 {
                    return None;
                }
                let seg = self.segs.alloc_ssd(stream, now)?;
                self.copies.open[idx] = Some(seg);
                self.copies.unrecorded.insert(seg);
                self.stats.segs_opened += 1;
                let addr = self.segs.append(seg, spec);
                debug_assert!(addr.is_some(), "a fresh segment holds any valid record");
                addr?
            }
        };
        if let Some(meta) = self.segs.meta_mut(addr.seg()) {
            // Copies come in no order of LSN.
            meta.last_lsn = meta.last_lsn.max(spec.lsn);
        }
        self.close_if_full(idx, out);
        Some(addr)
    }

    /// Step 1 of a checkpoint (section 12.3): submits what D1 and D2 hold and have
    /// not submitted. Emits the one `Sync` as soon as no `Write` of them is in
    /// flight, so that it covers all of them (section 4.1).
    pub(crate) fn sync_copies(&mut self, out: &mut Vec<Action>) -> CopiesLeft {
        // Nothing is left to submit or to sync again, and nothing is confirmed.
        if !self.copies.syncing.is_empty() {
            return CopiesLeft::Sync;
        }
        for idx in 0..COPY_STREAMS.len() {
            if let Some(seg) = self.copies.open[idx] {
                self.submit_copies(seg, out);
                self.close_if_full(idx, out);
            }
        }
        if !self.copies.writing.is_empty() {
            return CopiesLeft::Writes;
        }
        if self.copies.unsynced.is_empty() {
            return CopiesLeft::Nothing;
        }
        let flushed = |seg: SegId| Some((seg, self.segs.meta(seg)?.flushed));
        self.copies.syncing = std::mem::take(&mut self.copies.unsynced)
            .into_iter()
            .filter_map(flushed)
            .collect();
        let io = self.io.alloc(IoPurpose::CopySync);
        out.push(Action::Sync { io });
        CopiesLeft::Sync
    }

    /// A `Write` of `seg` in its use `seg_seq` is done. After the last one of a
    /// sealed segment the disk holds all its records, and its image goes.
    pub(crate) fn copy_write_done(&mut self, seg: SegId, seg_seq: u64) {
        if self.segs.meta(seg).is_none_or(|m| m.seg_seq != seg_seq) {
            return;
        }
        if let Some(left) = self.copies.writing.get_mut(&seg) {
            *left -= 1;
            if *left == 0 {
                self.copies.writing.remove(&seg);
                self.drop_copy_image(seg);
            }
        }
    }

    /// The `Sync` of `sync_copies` is done.
    pub(crate) fn copies_synced(&mut self) {
        for (seg, flushed) in std::mem::take(&mut self.copies.syncing) {
            if let Some(meta) = self.segs.meta_mut(seg) {
                meta.durable = flushed;
            }
        }
    }

    /// True while the `Sync` of `sync_copies` is in flight.
    pub(crate) fn copy_sync_in_flight(&self) -> bool {
        !self.copies.syncing.is_empty()
    }

    /// True while a `Write` of `seg`, or a `Sync` that covers it, is in flight.
    pub(crate) fn copy_in_flight(&self, seg: SegId) -> bool {
        self.copies.writing.contains_key(&seg) || self.copies.syncing.iter().any(|&(s, _)| s == seg)
    }

    /// Closes the open segment of stream `idx` when no record fits in it any more,
    /// so that its image does not wait for the next record.
    fn close_if_full(&mut self, idx: usize, out: &mut Vec<Action>) {
        let fill = self.copies.open[idx].and_then(|seg| Some(self.segs.meta(seg)?.fill));
        if fill.is_some_and(|fill| SEG_SIZE.saturating_sub(fill) < REC_MIN) {
            self.close_copy_seg(idx, out);
        }
    }

    /// Seals the open segment of stream `idx`, if any, and submits the rest of it.
    pub(crate) fn close_copy_seg(&mut self, idx: usize, out: &mut Vec<Action>) {
        if let Some(seg) = self.copies.open[idx].take() {
            self.segs.seal(seg);
            self.submit_copies(seg, out);
            // Nothing was left to submit, and no `WriteDone` is to come.
            if !self.copies.writing.contains_key(&seg) {
                self.drop_copy_image(seg);
            }
        }
    }

    /// Emits a `Write` of the blocks of `seg` not submitted yet, if there are any.
    /// The next record of an open segment then starts in a new block.
    fn submit_copies(&mut self, seg: SegId, out: &mut Vec<Action>) {
        if self.segs.meta(seg).is_none_or(|m| m.flushed >= m.fill) {
            return;
        }
        let blocks = unsubmitted_blocks(&self.segs, seg);
        let (Some((start, end, buf)), Some(meta)) = (blocks, self.segs.meta_mut(seg)) else {
            // Not reached: a segment with bytes to submit has an image.
            return self.fail("a D1 or D2 segment to write has no image", out);
        };
        meta.flushed = end;
        if meta.state == SegState::Open {
            meta.fill = end;
        }
        let (seg_seq, len) = (meta.seg_seq, u64::from(end - start));
        match meta.stream {
            Stream::D1 => self.stats.ssd_bytes_d1 += len,
            _ => self.stats.ssd_bytes_d2 += len,
        }
        *self.copies.writing.entry(seg).or_default() += 1;
        self.copies.unsynced.insert(seg);
        out.push(Action::Write {
            io: self.io.alloc(IoPurpose::CopyWrite { seg, seg_seq }),
            offset: ssd_offset(seg, start),
            buf: IoBuf::Owned(buf),
        });
    }

    /// Drops the image of `seg` when it is sealed; every `Write` of it is done.
    fn drop_copy_image(&mut self, seg: SegId) {
        if self
            .segs
            .meta(seg)
            .is_some_and(|m| m.state != SegState::Open)
        {
            let dropped = self.segs.drop_written_image(seg);
            debug_assert!(dropped, "a written D1 or D2 segment has an image");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Event, IoError, Phase, Response};
    use crate::ckpt::CkptStep;
    use crate::consts::{BLOCK, RAM_SEGS_MIN_SSD, RESERVE_CLEAN_SEGS, VAL_MAX};
    use crate::ops::{key_hash_of, probe_of};
    use crate::record::{decode_seg_header, walk_segment, WalkStop};
    use crate::shard::testkit::{cfg, dget, dput, D0Rig, Io, EPOCH, SEED};
    use crate::types::{Class, Lsn, Slot};

    /// Records of an earlier run: a copy must not take the epoch of this one.
    const OLD_EPOCH: u32 = EPOCH - 3;

    fn spec<'a>(lsn: Lsn, key: &'a [u8], value: &'a [u8]) -> RecordSpec<'a> {
        RecordSpec {
            lsn,
            epoch: OLD_EPOCH,
            expire_at: 5000 + lsn as u32,
            class: Class::Durable,
            tombstone: false,
            home: None,
            key,
            value,
        }
    }

    fn append(rig: &mut D0Rig, stream: Stream, spec: &RecordSpec) -> Option<Addr> {
        let mut out = Vec::new();
        let addr = rig.shard.append_copy(stream, spec, rig.now, &mut out);
        rig.take_actions(out);
        addr
    }

    fn slot_of(rig: &D0Rig, key: &[u8]) -> Slot {
        let probe = probe_of(key_hash_of(SEED, Class::Durable, key), Class::Durable);
        let slots: Vec<Slot> = rig.shard.index.candidates(probe).iter().collect();
        assert_eq!(slots.len(), 1, "{key:?}");
        slots[0]
    }

    /// Copies the record of `key` to `stream` as the sweep will: its slot points at
    /// the copy, which nothing has synced, and the original stays.
    fn copy(rig: &mut D0Rig, stream: Stream, key: &[u8]) -> Addr {
        let old = slot_of(rig, key).addr();
        let rec = rig.shard.segs.read(old).expect("image").expect("valid");
        let (value, total_len) = (rec.value.to_vec(), rec.total_len);
        let spec = RecordSpec {
            lsn: rec.lsn,
            epoch: rec.epoch,
            expire_at: rec.expire_at,
            class: rec.class,
            tombstone: rec.tombstone,
            home: rec.home,
            key,
            value: &value,
        };
        let mut out = Vec::new();
        let new = rig.shard.append_copy(stream, &spec, rig.now, &mut out);
        let new = new.expect("room");
        let probe = probe_of(key_hash_of(SEED, Class::Durable, key), Class::Durable);
        rig.shard.move_to_copy(probe, old, new, total_len);
        rig.take_actions(out);
        new
    }

    /// The purposes of the I/O in flight that belong to D1, D2 or a checkpoint.
    fn in_flight(rig: &D0Rig) -> Vec<IoPurpose> {
        let ios = rig.io.iter().map(|io| {
            let (Io::Write { io, .. } | Io::Sync { io, .. } | Io::Read { io, .. }) = io;
            rig.shard.io.purpose(*io).expect("in flight")
        });
        ios.filter(|p| !matches!(p, IoPurpose::CommitWrite | IoPurpose::CommitSync))
            .collect()
    }

    /// Ticks with a checkpoint due, and with none due after that.
    fn start_ckpt(rig: &mut D0Rig) {
        rig.shard.cfg.ckpt_max_interval_s = u32::MAX;
        rig.shard.cfg.ckpt_d0_bytes = 1;
        rig.tick();
        rig.shard.cfg.ckpt_d0_bytes = u64::MAX;
        assert!(rig.shard.ckpt.run.is_some());
    }

    fn finish_ckpt(rig: &mut D0Rig) {
        let count = rig.shard.stats.ckpt_count;
        while rig.shard.ckpt.run.is_some() {
            if !rig.step() {
                rig.tick();
            }
        }
        assert_eq!(rig.shard.stats.ckpt_count, count + 1);
    }

    fn step(rig: &D0Rig) -> Option<CkptStep> {
        rig.shard.ckpt.run.as_ref().map(|run| run.step)
    }

    /// A rig with some bytes in D0, so that a checkpoint can be due.
    fn rig() -> D0Rig {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(b"a", b"one", 0)), Response::Ok);
        rig
    }

    fn segs_of(rig: &D0Rig, stream: Stream) -> Vec<SegId> {
        let segs = &rig.shard.segs;
        let of_stream = |s: &SegId| segs.meta(*s).is_some_and(|m| m.stream == stream);
        segs.ssd_ids_in_use()
            .into_iter()
            .filter(of_stream)
            .collect()
    }

    // Acceptance 1 and 2. The rig refuses a block submitted twice, and its checks
    // refuse a second open segment (an image that is in no place).
    #[test]
    fn copies_keep_their_fields_and_every_write_starts_a_new_block() {
        let mut rig = rig();
        let mut want: BTreeMap<SegId, Vec<(u32, RecordSpec)>> = BTreeMap::new();
        let keys: Vec<Vec<u8>> = (0..700u32).map(|i| format!("k{i}").into_bytes()).collect();
        let value = vec![7u8; VAL_MAX];
        for (i, key) in keys.iter().enumerate() {
            let stream = COPY_STREAMS[i % 2];
            // Copies come in no order of LSN; one kind never expires, one is a delete.
            let mut s = spec(1000 - i as u64 % 999, key, &value[..(i * 7919) % VAL_MAX]);
            match i % 5 {
                0 => s.expire_at = 0,
                1 => (s.tombstone, s.value) = (true, &[]),
                _ => {}
            }
            let addr = append(&mut rig, stream, &s).expect("room");
            want.entry(addr.seg()).or_default().push((addr.offset(), s));
            // A checkpoint in between submits an open segment half filled.
            if i % 23 == 22 {
                let open = rig.shard.copies.open;
                start_ckpt(&mut rig);
                finish_ckpt(&mut rig);
                assert_eq!(rig.req(dput(b"a", b"next", 0)), Response::Ok);
                for seg in open.into_iter().flatten() {
                    let m = rig.shard.segs.meta(seg).expect("in use");
                    assert_eq!((m.state, m.fill % BLOCK), (SegState::Open, 0));
                    assert_eq!((m.flushed, m.durable), (m.fill, m.fill));
                }
            }
        }
        start_ckpt(&mut rig);
        finish_ckpt(&mut rig);
        assert!(
            segs_of(&rig, Stream::D1).len() > 1,
            "one segment is no test"
        );
        for (&seg, records) in &want {
            let image = rig.disk_buf(ssd_offset(seg, 0), SEG_SIZE);
            let header = decode_seg_header(image.as_slice()).expect("header");
            let m = rig.shard.segs.meta(seg).expect("in use");
            assert_eq!((header.stream, header.seg_id), (m.stream, seg));
            assert_eq!(
                (header.first_lsn, header.next_seg, header.chain_seq),
                (0, None, 0)
            );
            let mut got = Vec::new();
            let crc = rig.shard.segs.record_crc();
            let stop = walk_segment(image.as_slice(), SEG_HDR, crc, |at, r| {
                got.push((
                    at,
                    r.lsn,
                    r.epoch,
                    r.expire_at,
                    r.tombstone,
                    r.class,
                    r.home,
                ));
                let (_, s) = records[got.len() - 1];
                assert_eq!((r.key, r.value), (s.key, s.value));
                true
            });
            assert_eq!(stop, WalkStop::End);
            let fields = records.iter().map(|&(at, s)| {
                (
                    at,
                    s.lsn,
                    s.epoch,
                    s.expire_at,
                    s.tombstone,
                    s.class,
                    s.home,
                )
            });
            assert_eq!(got, fields.collect::<Vec<_>>());
            assert_eq!(m.rec_total as usize, records.len());
            assert_eq!(Some(m.last_lsn), records.iter().map(|(_, s)| s.lsn).max());
        }
    }

    // Acceptance 3.
    #[test]
    fn a_checkpoint_waits_until_d1_and_d2_are_written_and_synced() {
        let mut rig = rig();
        for stream in COPY_STREAMS {
            append(&mut rig, stream, &spec(1, b"k", b"v")).expect("room");
        }
        assert_eq!(
            in_flight(&rig),
            [],
            "written when full, or for a checkpoint"
        );
        start_ckpt(&mut rig);
        assert_eq!(step(&rig), Some(CkptStep::Copies));
        let writes = in_flight(&rig);
        assert_eq!(writes.len(), 2);
        assert!(writes
            .iter()
            .all(|p| matches!(p, IoPurpose::CopyWrite { .. })));
        let s = &rig.shard.stats;
        let block = u64::from(BLOCK);
        assert_eq!((s.ssd_bytes_d1, s.ssd_bytes_d2), (block, block));

        // A command of the meantime. The `Sync` of its commit covers one of the
        // writes, which counts for nothing. It is installed before step 2.
        assert!(rig.step_at(1));
        assert_eq!(in_flight(&rig).len(), 1, "no Sync with a Write in flight");
        rig.send(dput(b"b", b"two", 0));
        rig.tick();
        while rig.io.len() > 1 {
            assert!(rig.step_at(1));
        }
        assert_eq!(rig.take_replies().len(), 1);
        assert_eq!(rig.shard.install_mark(), 2);
        let open = rig.shard.copies.open;
        let durable = |rig: &D0Rig| {
            let of = |s: Option<SegId>| rig.shard.segs.meta(s.expect("open")).expect("in use");
            open.map(|s| of(s).durable)
        };
        assert_eq!(durable(&rig), [0, 0]);

        assert!(rig.step());
        assert_eq!(in_flight(&rig), [IoPurpose::CopySync]);
        assert_eq!(step(&rig), Some(CkptStep::Copies));
        assert_eq!(rig.shard.ckpt.run.as_ref().map(|r| r.segs.len()), Some(0));
        assert_eq!(durable(&rig), [0, 0]);
        // The cleaner rests, so nothing is appended behind the back of the `Sync`.
        assert_eq!(append(&mut rig, Stream::D1, &spec(1, b"k", b"v")), None);

        assert!(rig.step());
        assert_eq!(durable(&rig), [BLOCK, BLOCK]);
        assert!(matches!(in_flight(&rig)[..], [IoPurpose::CkptWrite { .. }]));
        assert!(rig.shard.copies.has_unrecorded());
        finish_ckpt(&mut rig);
        assert_eq!(rig.shard.ckpt_lsn(), 2, "fixed when step 1 is over");
        // Both are still open, and the checkpoint has them.
        assert_eq!(rig.shard.copies.open, open);
        assert!(!rig.shard.copies.has_unrecorded());

        // With nothing new in D1 and D2, the next one has no step 1.
        assert_eq!(rig.req(dput(b"c", b"three", 0)), Response::Ok);
        start_ckpt(&mut rig);
        assert!(matches!(in_flight(&rig)[..], [IoPurpose::CkptWrite { .. }]));
    }

    #[test]
    fn a_second_call_while_the_sync_is_in_flight_still_waits_for_it() {
        let mut rig = rig();
        append(&mut rig, Stream::D1, &spec(1, b"k", b"v")).expect("room");
        start_ckpt(&mut rig);
        while in_flight(&rig) != [IoPurpose::CopySync] {
            assert!(rig.step());
        }
        let mut out = Vec::new();
        assert_eq!(rig.shard.sync_copies(&mut out), CopiesLeft::Sync);
        assert!(out.is_empty(), "one Sync is enough: {out:?}");
        finish_ckpt(&mut rig);
    }

    // Acceptance 3: a segment written because it was full, whose `WriteDone` is out
    // when the checkpoint starts, or came long before, has had no sync either.
    #[test]
    fn a_checkpoint_syncs_segments_that_were_full_before_it() {
        for done_before in [false, true] {
            let mut rig = rig();
            let value = vec![1u8; VAL_MAX];
            while rig.shard.copies.writing.is_empty() {
                append(&mut rig, Stream::D2, &spec(1, b"k", &value)).expect("room");
            }
            let full = *rig.shard.copies.writing.keys().next().expect("one");
            if done_before {
                rig.settle();
            }
            let m = rig.shard.segs.meta(full).expect("in use");
            assert_eq!((m.state, m.durable), (SegState::Sealed, 0));
            assert_eq!(m.image.is_none(), done_before);
            start_ckpt(&mut rig);
            while in_flight(&rig) != [IoPurpose::CopySync] {
                assert!(matches!(in_flight(&rig)[0], IoPurpose::CopyWrite { .. }));
                assert!(rig.step());
            }
            finish_ckpt(&mut rig);
            let m = rig.shard.segs.meta(full).expect("in use");
            assert!(m.durable >= m.fill && m.image.is_none());
        }
    }

    #[test]
    fn an_error_of_a_write_or_sync_of_the_copies_is_fatal() {
        for steps in [0, 1] {
            let mut rig = rig();
            append(&mut rig, Stream::D1, &spec(1, b"k", b"v")).expect("room");
            start_ckpt(&mut rig);
            for _ in 0..steps {
                assert!(rig.step());
            }
            let ev = match rig.io.pop_front().expect("in flight") {
                Io::Write { io, .. } => Event::WriteDone {
                    io,
                    result: Err(IoError::Os(5)),
                },
                Io::Sync { io, .. } => Event::SyncDone {
                    io,
                    result: Err(IoError::Os(5)),
                },
                other => panic!("{other:?}"),
            };
            rig.unchecked = true;
            rig.event(ev);
            assert_eq!(rig.shard.phase(), Phase::Stopped);
            assert!(matches!(rig.others[..], [Action::Fatal { .. }]));
        }
    }

    // Acceptance 4.
    #[test]
    fn a_copy_is_read_from_its_image_until_the_disk_has_it() {
        let mut rig = rig();
        let at = copy(&mut rig, Stream::D1, b"a");
        assert_eq!(
            rig.shard.segs.meta(at.seg()).map(|m| m.stream),
            Some(Stream::D1)
        );
        let get = |rig: &mut D0Rig| {
            rig.send(dget(b"a"));
            let reads = rig.reads().len();
            let replies: Vec<Response> = rig.take_replies().into_iter().map(|r| r.1).collect();
            (reads, replies)
        };
        let from_ram = (0, vec![Response::Value(b"one".to_vec())]);
        assert_eq!(get(&mut rig), from_ram);
        // Fill the segment up: its `Write` is in flight, and the image still serves.
        let value = vec![1u8; VAL_MAX];
        while rig.shard.copies.writing.is_empty() {
            append(&mut rig, Stream::D1, &spec(1, b"k", &value)).expect("room");
        }
        assert_eq!(get(&mut rig), from_ram);
        // After the `WriteDone` the record is read from the disk.
        let used = rig.shard.segs.ram_used();
        assert!(rig.step());
        assert_eq!(rig.shard.segs.ram_used(), used - 1);
        assert_eq!(get(&mut rig), (1, vec![]));
        rig.settle();
        assert_eq!(rig.take_replies()[0].1, Response::Value(b"one".to_vec()));
    }

    // Acceptance 5.
    #[test]
    fn d1_and_d2_get_segments_down_to_reserve_ckpt() {
        let mut rig = rig();
        rig.shard.note_index_size();
        let clean = rig.shard.segs.reserve_clean();
        rig.leave_free(clean);
        assert_eq!(rig.shard.segs.reserve_clean(), clean);
        let now = rig.now;
        assert_eq!(rig.shard.segs.alloc_ssd(Stream::D0, now), None);
        assert_eq!(rig.shard.segs.alloc_ssd(Stream::C(0), now), None);
        // One above the next level: D1 and D2 share what is left.
        let value = vec![1u8; VAL_MAX];
        let mut free = clean;
        while let Some(at) = append(
            &mut rig,
            COPY_STREAMS[free as usize % 2],
            &spec(1, b"k", &value),
        ) {
            if rig.shard.segs.ssd_free() < free {
                let m = rig.shard.segs.meta(at.seg()).expect("in use");
                let reserve = rig.shard.segs.reserve_ckpt();
                assert_eq!((m.free_at_alloc, m.reserve_at_alloc), (free, reserve));
                free -= 1;
            }
            // Complete writes while measuring only D1/D2 allocation. These
            // synthetic copies were appended without a source in D0.
            while let Some(io) = rig.io.pop_front() {
                let done = rig.complete(io);
                rig.event(done);
            }
        }
        assert_eq!(rig.shard.segs.ssd_free(), clean - RESERVE_CLEAN_SEGS);
        assert_eq!(rig.shard.segs.ssd_free(), rig.shard.segs.reserve_ckpt());
        rig.check();
    }

    #[test]
    fn a_copy_without_a_ram_segment_is_refused_until_one_is_free() {
        let mut rig = D0Rig::with(cfg(RAM_SEGS_MIN_SSD), 64);
        rig.unchecked = true;
        let mut taken = Vec::new();
        while let Some(seg) = rig.shard.segs.alloc_ram(Stream::RamNew, rig.now) {
            taken.push(seg);
        }
        let free = rig.shard.segs.ssd_free();
        assert_eq!(append(&mut rig, Stream::D1, &spec(1, b"k", b"v")), None);
        assert_eq!(
            (rig.shard.segs.ssd_free(), rig.shard.copies.open[0]),
            (free, None)
        );
        rig.shard.segs.free_ram(taken[0]);
        assert!(append(&mut rig, Stream::D1, &spec(1, b"k", b"v")).is_some());
        // Only D1 and D2 are streams of copies.
        for stream in [Stream::D0, Stream::C(1), Stream::Ckpt] {
            assert_eq!(append(&mut rig, stream, &spec(1, b"k", b"v")), None);
        }
    }

    /// Two records copied, one to each stream, and a checkpoint that has them.
    fn copied() -> (D0Rig, [Addr; 2]) {
        let mut rig = rig();
        assert_eq!(rig.req(dput(b"b", b"two", 0)), Response::Ok);
        let at = [
            copy(&mut rig, Stream::D1, b"a"),
            copy(&mut rig, Stream::D2, b"b"),
        ];
        (rig, at)
    }

    fn assert_reopened(rig: &mut D0Rig, at: [Addr; 2], ckpt_lsn: Lsn) {
        rig.check();
        assert_eq!(rig.shard.copies.open, [None, None]);
        for (at, stream) in at.into_iter().zip(COPY_STREAMS) {
            let m = rig.shard.segs.meta(at.seg()).expect("in use").clone();
            assert_eq!((m.state, m.stream), (SegState::Sealed, stream));
            assert_eq!((m.fill, m.flushed, m.durable), (BLOCK, BLOCK, BLOCK));
            assert_eq!((m.first_lsn, m.last_lsn), (0, ckpt_lsn));
            assert_eq!((m.rec_total, m.rec_live), (1, 1));
            assert!(m.image.is_none());
        }
        assert_eq!(rig.req(dget(b"a")), Response::Value(b"one".to_vec()));
        assert_eq!(rig.req(dget(b"b")), Response::Value(b"two".to_vec()));
        // The next copy goes to a new segment.
        for (at, stream) in at.into_iter().zip(COPY_STREAMS) {
            let new = append(rig, stream, &spec(1, b"k", b"v")).expect("room");
            assert_ne!(new.seg(), at.seg());
            assert_eq!(new.offset(), SEG_HDR);
        }
    }

    // Acceptance 6.
    #[test]
    fn after_a_crash_open_segments_of_d1_and_d2_are_sealed() {
        let (mut rig, at) = copied();
        start_ckpt(&mut rig);
        finish_ckpt(&mut rig);
        for at in at {
            let m = rig.shard.segs.meta(at.seg()).expect("in use");
            assert_eq!(m.state, SegState::Open);
        }
        // Written after the checkpoint, and so not part of the store.
        append(&mut rig, Stream::D1, &spec(1, b"late", b"v")).expect("room");
        rig.crash_and_reopen();
        assert_reopened(&mut rig, at, 2);
    }

    // Acceptance 6, and step 1 for the checkpoint of a clean shutdown.
    #[test]
    fn a_clean_shutdown_keeps_the_copies() {
        let (mut rig, at) = copied();
        rig.event(Event::Shutdown);
        assert_eq!(step(&rig), Some(CkptStep::Copies));
        rig.settle();
        assert!(
            matches!(rig.others[..], [Action::Stopped]),
            "{:?}",
            rig.others
        );
        rig.crash_and_reopen();
        assert_reopened(&mut rig, at, 2);
    }

    // A crash before the checkpoint: the originals serve.
    #[test]
    fn a_crash_before_the_checkpoint_loses_only_the_copies() {
        for steps in 0..4 {
            let (mut rig, _) = copied();
            start_ckpt(&mut rig);
            for _ in 0..steps {
                assert!(rig.step());
            }
            rig.crash_and_reopen();
            rig.check();
            assert!(COPY_STREAMS.iter().all(|&s| segs_of(&rig, s).is_empty()));
            assert_eq!(rig.req(dget(b"a")), Response::Value(b"one".to_vec()));
            assert_eq!(rig.req(dget(b"b")), Response::Value(b"two".to_vec()));
        }
    }

    #[test]
    fn copies_that_count_as_durable_and_are_not_synced_are_inv_18() {
        let mut rig = rig();
        let at = append(&mut rig, Stream::D1, &spec(1, b"k", b"v")).expect("room");
        start_ckpt(&mut rig);
        rig.unchecked = true;
        let meta = rig.shard.segs.meta_mut(at.seg()).expect("in use");
        meta.durable = meta.flushed;
        for r in [
            rig.shard.check_invariants(&rig.disk),
            rig.shard.check_quick(&rig.disk),
        ] {
            assert!(r.is_err_and(|e| e.starts_with("INV-18")));
        }
    }
}
