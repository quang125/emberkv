//! The D0 log: append durable records and commit them in batches
//! (`docs/architecture.md` section 10, `docs/formats.md` section 7.5).

use std::collections::{BTreeMap, BTreeSet};

use emberkv_buf::AlignedBuf;

use crate::api::{Action, IoBuf, IoId};
use crate::consts::{BLOCK, SEG_SIZE};
use crate::io::{IoPurpose, IoTable};
use crate::record::{encoded_len, RecordSpec};
use crate::segtab::{ssd_offset, SegState, SegTab};
use crate::types::{Addr, Class, Lsn, SegId, Stream, Time};

/// A durable record to append: a PUT, or a DELETE when `tombstone` is set (its
/// `value` is then empty).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct D0Record<'a> {
    pub expire_at: u32,
    pub tombstone: bool,
    pub key: &'a [u8],
    pub value: &'a [u8],
}

/// `chain_seq` of the first D0 segment of a store, and the first LSN.
pub(crate) const FIRST_CHAIN_SEQ: u64 = 1;
pub(crate) const FIRST_LSN: Lsn = 1;

/// The commit in flight. A shard has at most one (INV-17).
#[derive(Debug)]
struct Batch {
    /// Writes with no `WriteDone` yet.
    writes: Vec<IoId>,
    /// Id of the `Sync`, emitted once `writes` is empty.
    sync: IoId,
    /// LSN of the last record of the batch.
    last_lsn: Lsn,
    /// Segments written, with their `flushed` at submission.
    segs: Vec<(SegId, u32)>,
}

/// The D0 log of a shard. Segment states live in the `SegTab` passed to each call.
#[derive(Debug)]
pub struct D0Log {
    /// The `Open` D0 segment; `None` until the first append opens one.
    open: Option<SegId>,
    /// The `Reserved` segment the log opens next.
    reserved: SegId,
    /// `chain_seq` the next segment opened gets.
    next_chain_seq: u64,
    epoch: u32,
    /// LSN of the next record.
    next_lsn: Lsn,
    durable_lsn: Lsn,
    /// Segments holding records not submitted yet, in chain order.
    unsubmitted: Vec<SegId>,
    batch: Option<Batch>,
}

impl D0Log {
    /// The log of a new store. `first_seg` is `Reserved` for D0; the first
    /// append opens it with `chain_seq` 1 and gets LSN 1.
    pub fn new(first_seg: SegId, epoch: u32) -> D0Log {
        D0Log::starting(None, first_seg, FIRST_LSN, FIRST_CHAIN_SEQ, epoch)
    }

    /// The log after recovery. `chain_seq` is that of the segment holding
    /// `tail`. Either that segment is `Open`, with an image and `fill` at the
    /// offset of `tail`, and `reserved` is the `Reserved` segment that follows
    /// it; or it is `Reserved`, `tail` is at offset 64 and `reserved` is
    /// `None`: the first append then opens it with `chain_seq`. Every record
    /// before `next_lsn` is durable.
    pub fn resume(
        tail: Addr,
        reserved: Option<SegId>,
        next_lsn: Lsn,
        chain_seq: u64,
        epoch: u32,
    ) -> D0Log {
        match reserved {
            Some(next) => {
                let next_chain_seq = chain_seq.saturating_add(1);
                D0Log::starting(Some(tail.seg()), next, next_lsn, next_chain_seq, epoch)
            }
            None => D0Log::starting(None, tail.seg(), next_lsn, chain_seq, epoch),
        }
    }

    fn starting(
        open: Option<SegId>,
        reserved: SegId,
        next_lsn: Lsn,
        next_chain_seq: u64,
        epoch: u32,
    ) -> D0Log {
        D0Log {
            open,
            reserved,
            next_chain_seq,
            epoch,
            next_lsn,
            durable_lsn: next_lsn.saturating_sub(1),
            unsubmitted: Vec::new(),
            batch: None,
        }
    }

    /// Append a record and return its LSN and address. The LSN is taken only
    /// when the append succeeds. `None`, with nothing changed, when the record
    /// needs a new segment and either no segment can be reserved after it or no
    /// RAM segment is left for its image.
    ///
    /// Key and value outside the limits are a programmer error, as in
    /// `SegTab::append`: requests are checked before they get here.
    pub fn append(
        &mut self,
        segtab: &mut SegTab,
        rec: &D0Record,
        now: Time,
    ) -> Option<(Lsn, Addr)> {
        let lsn = self.next_lsn;
        let after = lsn.checked_add(1)?;
        let spec = RecordSpec {
            lsn,
            epoch: self.epoch,
            expire_at: rec.expire_at,
            class: Class::Durable,
            tombstone: rec.tombstone,
            home: None,
            key: rec.key,
            value: rec.value,
        };
        let total_len = encoded_len(rec.key.len(), rec.value.len(), false);
        let seg = match self.open {
            Some(seg) if has_room(segtab, seg, total_len)? => seg,
            _ => self.open_next(segtab, now)?,
        };
        let addr = segtab.append(seg, &spec)?;
        if let Some(meta) = segtab.meta_mut(seg) {
            meta.last_lsn = lsn;
        }
        if self.unsubmitted.last() != Some(&seg) {
            self.unsubmitted.push(seg);
        }
        self.next_lsn = after;
        Some((lsn, addr))
    }

    /// Move to the reserved segment: reserve the one after it, open it, then
    /// seal the segment open so far. `None`, with nothing changed, when either
    /// of the first two steps fails.
    fn open_next(&mut self, segtab: &mut SegTab, now: Time) -> Option<SegId> {
        // A checkpoint may name the number after the open segment as its
        // replay point, and `u64::MAX` is not one: it is never reached.
        let next_chain_seq = self
            .next_chain_seq
            .checked_add(1)
            .filter(|&n| n < u64::MAX)?;
        let seg = self.reserved;
        let next = segtab.reserve_ssd(Stream::D0)?;
        // The header carries the epoch of this log, like its records.
        segtab.set_epoch(self.epoch);
        if !segtab.open_reserved(seg, self.next_lsn, Some(next), self.next_chain_seq, now) {
            segtab.cancel_reserved(next);
            return None;
        }
        if let Some(old) = self.open.replace(seg) {
            segtab.seal(old);
        }
        self.reserved = next;
        self.next_chain_seq = next_chain_seq;
        Some(seg)
    }

    pub(crate) fn commit_ready(&self) -> bool {
        self.batch.is_none() && !self.unsubmitted.is_empty()
    }

    /// Start a commit when none is in flight and some record is not submitted
    /// yet. Emits one `Write` per segment with such records and returns `true`;
    /// otherwise emits nothing and returns `false`.
    ///
    /// The next record appended starts in a new block, so a submitted block is
    /// never written again (INV-10).
    pub fn pump(&mut self, segtab: &mut SegTab, io: &mut IoTable, out: &mut Vec<Action>) -> bool {
        if !self.commit_ready() {
            return false;
        }
        let mut writes = Vec::with_capacity(self.unsubmitted.len());
        let mut segs = Vec::with_capacity(self.unsubmitted.len());
        for seg in std::mem::take(&mut self.unsubmitted) {
            let Some((start, end, buf)) = unsubmitted_blocks(segtab, seg) else {
                // The log appended to this image, and it is kept until durable.
                unreachable!("D0 segment {} has records but no image", seg.0);
            };
            if let Some(meta) = segtab.meta_mut(seg) {
                meta.flushed = end;
                if meta.state == SegState::Open {
                    meta.fill = end;
                }
            }
            let id = io.alloc(IoPurpose::CommitWrite);
            out.push(Action::Write {
                io: id,
                offset: ssd_offset(seg, start),
                buf: IoBuf::Owned(buf),
            });
            writes.push(id);
            segs.push((seg, end));
        }
        self.batch = Some(Batch {
            writes,
            sync: io.alloc(IoPurpose::CommitSync),
            last_lsn: self.next_lsn.saturating_sub(1),
            segs,
        });
        true
    }

    /// A `Write` of the commit completed without error. Emits the `Sync` once
    /// every write of the batch has completed. Unknown ids are ignored.
    pub fn on_write_done(&mut self, io: IoId, out: &mut Vec<Action>) {
        let Some(batch) = &mut self.batch else {
            return;
        };
        let Some(at) = batch.writes.iter().position(|&w| w == io) else {
            return;
        };
        batch.writes.swap_remove(at);
        if batch.writes.is_empty() {
            out.push(Action::Sync { io: batch.sync });
        }
    }

    /// The `Sync` of the commit completed without error: the batch is durable.
    /// Returns the durable LSN, unchanged for an id that is not the `Sync` in
    /// flight.
    pub fn on_sync_done(&mut self, io: IoId, segtab: &mut SegTab) -> Lsn {
        let done = self.batch.take_if(|b| b.sync == io && b.writes.is_empty());
        if let Some(batch) = done {
            for (seg, flushed) in batch.segs {
                if let Some(meta) = segtab.meta_mut(seg) {
                    meta.durable = flushed;
                }
            }
            self.durable_lsn = batch.last_lsn;
        }
        self.durable_lsn
    }

    /// Every record up to this LSN is durable.
    pub fn durable_lsn(&self) -> Lsn {
        self.durable_lsn
    }

    /// A commit is in flight.
    pub fn in_flight(&self) -> bool {
        self.batch.is_some()
    }

    /// LSN the next record gets.
    pub fn next_lsn(&self) -> Lsn {
        self.next_lsn
    }

    /// The `Open` D0 segment; `None` until the first append opens one.
    pub fn open_seg(&self) -> Option<SegId> {
        self.open
    }

    /// The `Reserved` segment the log opens next.
    pub fn reserved_seg(&self) -> SegId {
        self.reserved
    }

    /// `chain_seq` the reserved segment will get.
    pub(crate) fn next_chain_seq(&self) -> u64 {
        self.next_chain_seq
    }
}

/// Tracks durable LSNs from issue to install (`docs/architecture.md` section 12.2).
///
/// Invariants:
/// - `installed` holds only LSNs strictly greater than `mark`.
/// - `uninstalled` holds every issued LSN not yet installed, mapped to its D0 address.
/// - When `uninstalled` is non-empty, its smallest key equals `mark + 1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallMark {
    /// Largest LSN such that every LSN not greater than it has been installed.
    mark: Lsn,
    /// Installed LSNs strictly greater than `mark`.
    installed: BTreeSet<Lsn>,
    /// Issued LSNs not yet installed, mapped to their D0 record address.
    uninstalled: BTreeMap<Lsn, Addr>,
}

impl InstallMark {
    /// Starts at `mark` with nothing installed ahead of it and nothing waiting.
    pub fn new(mark: Lsn) -> InstallMark {
        InstallMark {
            mark,
            installed: BTreeSet::new(),
            uninstalled: BTreeMap::new(),
        }
    }

    /// Records that `lsn` was issued for the D0 record at `addr`.
    pub(crate) fn issue(&mut self, lsn: Lsn, addr: Addr) {
        let prev = self.uninstalled.insert(lsn, addr);
        debug_assert!(lsn > self.mark, "LSN {lsn} <= mark {}", self.mark);
        debug_assert!(
            !self.installed.contains(&lsn),
            "LSN {lsn} already installed"
        );
        debug_assert!(prev.is_none(), "LSN {lsn} issued twice");
    }

    /// Records that `lsn` has been installed and advances `mark` over any
    /// contiguous run of installed LSNs.
    pub(crate) fn mark_installed(&mut self, lsn: Lsn) {
        self.uninstalled.remove(&lsn);
        if lsn <= self.mark {
            return;
        }
        self.installed.insert(lsn);
        while let Some(next) = self.mark.checked_add(1) {
            if !self.installed.remove(&next) {
                break;
            }
            self.mark = next;
        }
    }

    /// Resets the tracker to `mark` with empty `installed` and `uninstalled`.
    pub(crate) fn reset(&mut self, mark: Lsn) {
        self.mark = mark;
        self.installed.clear();
        self.uninstalled.clear();
    }

    /// The current install mark.
    pub fn mark(&self) -> Lsn {
        self.mark
    }

    /// Installed LSNs strictly greater than `mark`.
    pub fn installed(&self) -> &BTreeSet<Lsn> {
        &self.installed
    }

    /// Issued LSNs not yet installed, mapped to their D0 record address.
    pub fn uninstalled(&self) -> &BTreeMap<Lsn, Addr> {
        &self.uninstalled
    }

    /// The smallest uninstalled LSN and its D0 address, if any (always `mark + 1`).
    pub fn replay_point(&self) -> Option<(Lsn, Addr)> {
        self.uninstalled
            .first_key_value()
            .map(|(&lsn, &addr)| (lsn, addr))
    }
}

/// Whether a record of `total_len` bytes fits after `fill` in `seg`; `None` when
/// `seg` is not in use.
fn has_room(segtab: &SegTab, seg: SegId, total_len: u32) -> Option<bool> {
    let end = segtab.meta(seg)?.fill.checked_add(total_len);
    Some(end.is_some_and(|end| end <= SEG_SIZE))
}

/// A copy of the blocks of `seg` not submitted yet, with their first offset and
/// their end: `[flushed, round_up(fill, BLOCK))`.
pub(crate) fn unsubmitted_blocks(segtab: &SegTab, seg: SegId) -> Option<(u32, u32, AlignedBuf)> {
    let meta = segtab.meta(seg)?;
    let start = meta.flushed;
    let end = meta.fill.checked_next_multiple_of(BLOCK)?;
    let blocks = meta
        .image
        .as_ref()?
        .bytes()
        .get(start as usize..end as usize)?;
    let mut buf = AlignedBuf::zeroed(blocks.len())?;
    buf.as_mut_slice().copy_from_slice(blocks);
    Some((start, end, buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consts::{SEG_BASE, SEG_HDR, VAL_MAX};
    use crate::record::{decode_seg_header, walk_segment, SegHeader, WalkStop};
    use crate::segtab::SegMeta;

    const EPOCH: u32 = 7;
    const STORE_ID: u64 = 0xA1B2_C3D4_E5F6_0718;
    const NOW: Time = Time {
        mono_ns: 1,
        wall_s: 5000,
    };

    struct Rig {
        segs: SegTab,
        io: IoTable,
        log: D0Log,
    }

    impl Rig {
        /// A new store: segment 0 is reserved for D0 and everything else is free.
        fn new(ram_segs: u32, ssd_segs: u32) -> Rig {
            let mut segs = SegTab::new(ram_segs, ssd_segs, STORE_ID);
            let first = segs.reserve_ssd(Stream::D0).expect("room");
            assert_eq!(first, SegId(0));
            Rig {
                segs,
                io: IoTable::new(),
                log: D0Log::new(first, EPOCH),
            }
        }

        fn put(&mut self, key: &[u8], value: &[u8]) -> Option<(Lsn, Addr)> {
            let rec = D0Record {
                expire_at: 0,
                tombstone: false,
                key,
                value,
            };
            self.log.append(&mut self.segs, &rec, NOW)
        }

        /// Puts records of `VAL_MAX` bytes until the open segment has no room for
        /// another one, and returns how many.
        fn fill_segment(&mut self) -> u64 {
            let value = vec![0x5A; VAL_MAX];
            let len = encoded_len(3, VAL_MAX, false);
            let mut n = 0;
            loop {
                if let Some(seg) = self.log.open_seg() {
                    if self.meta(seg).fill + len > SEG_SIZE {
                        return n;
                    }
                }
                self.put(b"big", &value).expect("room");
                n += 1;
            }
        }

        fn pump(&mut self) -> Vec<Action> {
            let mut out = Vec::new();
            let started = self.log.pump(&mut self.segs, &mut self.io, &mut out);
            assert_eq!(started, !out.is_empty());
            out
        }

        fn write_done(&mut self, io: IoId) -> Vec<Action> {
            assert_eq!(self.io.take(io), Some(IoPurpose::CommitWrite));
            let mut out = Vec::new();
            self.log.on_write_done(io, &mut out);
            out
        }

        fn sync_done(&mut self, io: IoId) -> Lsn {
            assert_eq!(self.io.take(io), Some(IoPurpose::CommitSync));
            self.log.on_sync_done(io, &mut self.segs)
        }

        /// Pumps one batch and completes it; returns its writes.
        fn commit(&mut self) -> Vec<(IoId, u64, Vec<u8>)> {
            let writes = writes_of(&self.pump());
            let mut last = Vec::new();
            for (io, _, _) in &writes {
                last = self.write_done(*io);
            }
            self.sync_done(sync_of(&last));
            writes
        }

        fn meta(&self, seg: SegId) -> &SegMeta {
            self.segs.meta(seg).expect("in use")
        }

        fn image(&self, seg: SegId) -> &[u8] {
            self.meta(seg).image.as_ref().expect("image").bytes()
        }

        fn header(&self, seg: SegId) -> SegHeader {
            decode_seg_header(self.image(seg)).expect("valid header")
        }

        /// Everything an append that fails must leave alone.
        fn state(&self) -> (Vec<(SegId, SegMeta)>, u32, u32, String) {
            let ids = self.segs.ssd_ids_in_use();
            let metas = ids.iter().map(|&s| (s, self.meta(s).clone())).collect();
            let (free, used) = (self.segs.ssd_free(), self.segs.ram_used());
            (metas, free, used, format!("{:?}", self.log))
        }
    }

    fn writes_of(out: &[Action]) -> Vec<(IoId, u64, Vec<u8>)> {
        out.iter()
            .map(|action| match action {
                Action::Write {
                    io,
                    offset,
                    buf: IoBuf::Owned(buf),
                } => (*io, *offset, buf.as_slice().to_vec()),
                other => panic!("not an owned write: {other:?}"),
            })
            .collect()
    }

    fn sync_of(out: &[Action]) -> IoId {
        match out {
            [Action::Sync { io }] => *io,
            other => panic!("not exactly one sync: {other:?}"),
        }
    }

    // Acceptance 1.
    #[test]
    fn three_records_make_one_write_then_one_sync() {
        let mut r = Rig::new(8, 20);
        assert!(r.pump().is_empty(), "nothing appended yet");
        assert_eq!(r.log.open_seg(), None);
        let mut at = SEG_HDR;
        for lsn in 1..=3 {
            let want = Addr::new(SegId(0), at).expect("valid address");
            assert_eq!(r.put(b"key", &[lsn as u8; 100]), Some((lsn, want)));
            at += encoded_len(3, 100, false);
        }
        assert_eq!((r.log.durable_lsn(), r.log.next_lsn()), (0, 4));
        assert_eq!(
            (r.meta(SegId(0)).first_lsn, r.meta(SegId(0)).last_lsn),
            (1, 3)
        );
        assert!(!r.log.in_flight());

        let out = r.pump();
        let writes = writes_of(&out);
        assert_eq!(writes.len(), 1);
        let (io, offset, data) = &writes[0];
        assert_eq!(*offset, SEG_BASE);
        assert_eq!(data.len(), BLOCK as usize);
        assert_eq!(data[..], r.image(SegId(0))[..BLOCK as usize]);
        assert!(r.log.in_flight());
        assert_eq!(r.io.len(), 2, "the write and the sync hold their ids");
        let m = r.meta(SegId(0));
        assert_eq!((m.fill, m.flushed, m.durable), (BLOCK, BLOCK, 0));

        let sync = sync_of(&r.write_done(*io));
        assert_eq!(r.log.durable_lsn(), 0);
        assert_eq!(r.sync_done(sync), 3);
        assert_eq!(r.log.durable_lsn(), 3);
        assert!(!r.log.in_flight());
        assert!(r.io.is_empty());
        assert_eq!(r.meta(SegId(0)).durable, BLOCK);
        assert!(r.pump().is_empty(), "nothing left to submit");
    }

    #[test]
    fn a_batch_covers_every_block_it_touches_and_nothing_more() {
        // Ends right at a block end, then 8 bytes past one.
        let first = (BLOCK - SEG_HDR) as usize - 32 - 1;
        for (val_len, blocks) in [(first, 1), (first + 1, 2)] {
            let mut r = Rig::new(8, 20);
            r.put(b"k", &vec![1; val_len]).expect("room");
            let writes = r.commit();
            assert_eq!(writes[0].2.len(), blocks * BLOCK as usize);
            // The next batch starts right there.
            let (_, addr) = r.put(b"k", b"v").expect("room");
            assert_eq!(addr.offset(), blocks as u32 * BLOCK);
            let writes = r.commit();
            assert_eq!(writes[0].1, SEG_BASE + blocks as u64 * u64::from(BLOCK));
            assert_eq!(writes[0].2.len(), BLOCK as usize);
        }
    }

    // Acceptance 2.
    #[test]
    fn records_appended_during_a_commit_go_to_the_next_batch() {
        let mut r = Rig::new(8, 20);
        r.put(b"a", b"1").expect("room");
        let first = writes_of(&r.pump());
        let (lsn, addr) = r.put(b"b", b"2").expect("room");
        assert_eq!((lsn, addr.offset()), (2, BLOCK), "a new block");
        assert!(r.pump().is_empty());
        let sync = sync_of(&r.write_done(first[0].0));
        r.put(b"c", b"3").expect("room");
        assert!(r.pump().is_empty());
        assert_eq!(r.sync_done(sync), 1, "only the first batch is durable");
        assert_eq!(r.meta(SegId(0)).durable, BLOCK);

        let second = writes_of(&r.pump());
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].1, SEG_BASE + u64::from(BLOCK));
        assert_eq!(second[0].2.len(), BLOCK as usize);
        let sync = sync_of(&r.write_done(second[0].0));
        assert_eq!(r.sync_done(sync), 3);
    }

    // Acceptance 3.
    #[test]
    fn a_batch_across_two_segments_is_two_writes_and_one_sync() {
        for first_done in [0, 1] {
            let mut r = Rig::new(8, 20);
            r.put(b"k", b"v").expect("room");
            r.commit();
            assert_eq!(r.log.reserved_seg(), SegId(1));
            let n = r.fill_segment();
            let fill = r.meta(SegId(0)).fill;
            // Something else opens a segment in between: seg_seq is shared.
            r.segs.alloc_ram(Stream::RamNew, NOW).expect("room");
            let (lsn, addr) = r.put(b"over", &[9; VAL_MAX]).expect("room");
            assert_eq!(lsn, n + 2);
            assert_eq!(Some(addr), Addr::new(SegId(1), SEG_HDR));

            assert_eq!(r.meta(SegId(0)).state, SegState::Sealed);
            assert_eq!(r.meta(SegId(1)).state, SegState::Open);
            assert_eq!(r.meta(SegId(2)).state, SegState::Reserved);
            assert_eq!(r.meta(SegId(2)).stream, Stream::D0);
            assert_eq!(r.log.reserved_seg(), SegId(2));
            let (a, b) = (r.header(SegId(0)), r.header(SegId(1)));
            assert_eq!((a.chain_seq, a.first_lsn, a.seg_seq), (1, 1, 1));
            assert_eq!((b.chain_seq, b.first_lsn, b.seg_seq), (2, lsn, 3));
            assert_eq!(a.next_seg, Some(SegId(1)));
            assert_eq!(b.next_seg, Some(SegId(2)));

            let writes = writes_of(&r.pump());
            assert_eq!(writes.len(), 2);
            let seg0_end = fill.next_multiple_of(BLOCK);
            assert_eq!(writes[0].1, SEG_BASE + u64::from(BLOCK));
            assert_eq!(writes[0].2.len() as u32, seg0_end - BLOCK);
            assert_eq!(writes[1].1, SEG_BASE + u64::from(SEG_SIZE));
            assert_eq!(writes[1].2.len() as u32, 3 * BLOCK);
            assert_eq!(
                r.meta(SegId(0)).fill,
                fill,
                "a sealed segment keeps its fill"
            );
            assert_eq!(r.meta(SegId(1)).fill, 3 * BLOCK);

            assert!(r.write_done(writes[first_done].0).is_empty());
            let sync = sync_of(&r.write_done(writes[1 - first_done].0));
            assert_eq!(r.sync_done(sync), lsn);
            assert_eq!(r.meta(SegId(0)).durable, seg0_end);
            assert_eq!(r.meta(SegId(1)).durable, 3 * BLOCK);
        }
    }

    #[test]
    fn one_commit_can_wait_while_the_log_crosses_several_segments() {
        let mut r = Rig::new(8, 20);
        r.put(b"k", b"v").expect("room");
        let first = writes_of(&r.pump());
        for _ in 0..3 {
            r.fill_segment();
            r.put(b"next", &[0; VAL_MAX]).expect("room");
        }
        let sync = sync_of(&r.write_done(first[0].0));
        r.sync_done(sync);
        let offsets: Vec<u64> = r.commit().iter().map(|w| w.1).collect();
        let seg = u64::from(SEG_SIZE);
        let base = SEG_BASE;
        assert_eq!(
            offsets,
            [
                base + u64::from(BLOCK),
                base + seg,
                base + 2 * seg,
                base + 3 * seg
            ]
        );
        assert_eq!(r.log.durable_lsn() + 1, r.log.next_lsn());
    }

    // Acceptance 4.
    #[test]
    fn walking_a_segment_gives_every_record_in_lsn_order() {
        let mut r = Rig::new(8, 20);
        let mut want = Vec::new();
        for i in 0..60u64 {
            let key = format!("key-{i}").into_bytes();
            let value = vec![i as u8; if i % 4 == 3 { 0 } else { i as usize * 37 }];
            let rec = D0Record {
                expire_at: i as u32 * 10,
                tombstone: i % 4 == 3,
                key: &key,
                value: &value,
            };
            let (lsn, addr) = r.log.append(&mut r.segs, &rec, NOW).expect("room");
            assert_eq!(lsn, i + 1);
            want.push((addr.offset(), lsn, rec.expire_at, rec.tombstone, key, value));
            if i % 7 == 0 {
                r.commit();
            }
        }
        let mut got = Vec::new();
        let crc = r.segs.record_crc();
        let stop = walk_segment(r.image(SegId(0)), SEG_HDR, crc, |at, rec| {
            assert_eq!(
                (rec.epoch, rec.class, rec.home),
                (EPOCH, Class::Durable, None)
            );
            let (key, value) = (rec.key.to_vec(), rec.value.to_vec());
            got.push((at, rec.lsn, rec.expire_at, rec.tombstone, key, value));
            true
        });
        assert_eq!(stop, WalkStop::End);
        assert_eq!(got, want);
        let h = r.header(SegId(0));
        assert_eq!((h.epoch, h.stream), (EPOCH, Stream::D0));
        assert_eq!((h.created_s, h.store_id), (NOW.wall_s, STORE_ID));
    }

    // Acceptance 6.
    #[test]
    fn append_without_a_segment_to_reserve_changes_nothing() {
        // After the first open the free segments are down to RESERVE_CLEAN.
        let mut r = Rig::new(8, 12);
        let n = r.fill_segment();
        assert_eq!(r.segs.ssd_free(), r.segs.reserve_clean());
        let before = r.state();
        for _ in 0..2 {
            assert_eq!(r.put(b"big", &[0; VAL_MAX]), None);
            assert!(r.state() == before);
        }
        let (lsn, addr) = r.put(b"small", b"fits").expect("room in the open segment");
        assert_eq!((lsn, addr.seg()), (n + 1, SegId(0)));
        r.commit();
        assert_eq!(r.log.durable_lsn(), n + 1);

        // The very first append fails the same way.
        let mut r = Rig::new(8, 11);
        let before = r.state();
        assert_eq!(r.put(b"k", b"v"), None);
        assert!(r.state() == before);
        assert!(r.pump().is_empty());
    }

    #[test]
    fn append_without_a_ram_segment_changes_nothing() {
        let mut r = Rig::new(1, 20);
        let n = r.fill_segment();
        assert_eq!(r.segs.ram_free(), 0);
        let before = r.state();
        assert_eq!(r.put(b"big", &[0; VAL_MAX]), None);
        assert!(r.state() == before, "the segment reserved for it went back");
        assert_eq!(r.put(b"small", b"fits").map(|(lsn, _)| lsn), Some(n + 1));
    }

    #[test]
    fn a_record_that_ends_at_the_segment_end_stays_in_the_segment() {
        for (extra, seg) in [(0, SegId(0)), (8, SegId(1))] {
            let mut r = Rig::new(8, 20);
            r.fill_segment();
            let room = SEG_SIZE - r.meta(SegId(0)).fill;
            let value = vec![1; (room + extra) as usize - 32 - 1];
            let (_, addr) = r.put(b"k", &value).expect("room");
            assert_eq!(addr.seg(), seg);
            if extra == 0 {
                r.commit();
                assert_eq!(r.meta(seg).durable, SEG_SIZE);
                let (_, addr) = r.put(b"k", b"v").expect("room");
                assert_eq!(Some(addr), Addr::new(SegId(1), SEG_HDR));
            }
        }
    }

    // Acceptance 7.
    #[test]
    fn resume_on_a_segment_with_only_its_header_writes_from_offset_zero() {
        let mut r = Rig::new(8, 20);
        let next = r.segs.reserve_ssd(Stream::D0).expect("room");
        r.segs.set_epoch(EPOCH);
        assert!(r.segs.open_reserved(SegId(0), 1, Some(next), 1, NOW));
        let tail = Addr::new(SegId(0), SEG_HDR).expect("valid address");
        r.log = D0Log::resume(tail, Some(next), 1, 1, EPOCH);
        assert!(r.pump().is_empty());
        assert!(!r.log.in_flight());
        assert_eq!(r.log.durable_lsn(), 0);

        assert_eq!(r.put(b"k", b"v"), Some((1, tail)));
        let writes = r.commit();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].1, SEG_BASE);
        assert_eq!(decode_seg_header(&writes[0].2), Ok(r.header(SegId(0))));
        assert_eq!(r.log.durable_lsn(), 1);
    }

    #[test]
    fn resume_in_the_middle_of_a_segment_goes_on_from_its_tail() {
        let mut r = Rig::new(8, 20);
        let next = r.segs.reserve_ssd(Stream::D0).expect("room");
        assert!(r.segs.open_reserved(SegId(0), 30, Some(next), 5, NOW));
        let m = r.segs.meta_mut(SegId(0)).expect("in use");
        (m.fill, m.flushed, m.durable) = (2 * BLOCK, 2 * BLOCK, 2 * BLOCK);
        let tail = Addr::new(SegId(0), 2 * BLOCK).expect("valid address");
        r.log = D0Log::resume(tail, Some(next), 42, 5, EPOCH);
        assert_eq!((r.log.durable_lsn(), r.log.next_lsn()), (41, 42));
        assert_eq!(r.put(b"k", b"v"), Some((42, tail)));
        let writes = r.commit();
        assert_eq!(writes[0].1, SEG_BASE + 2 * u64::from(BLOCK));
        r.fill_segment();
        r.put(b"over", &[0; VAL_MAX]).expect("room");
        assert_eq!(r.log.open_seg(), Some(next));
        assert_eq!(r.header(next).chain_seq, 6);
    }

    #[test]
    fn resume_on_a_reserved_segment_opens_it_with_the_given_chain_seq() {
        let mut r = Rig::new(8, 20);
        let tail = Addr::new(SegId(0), SEG_HDR).expect("valid address");
        r.log = D0Log::resume(tail, None, 42, 5, EPOCH);
        assert_eq!(r.log.reserved_seg(), SegId(0));
        assert_eq!(r.log.durable_lsn(), 41);
        assert_eq!(r.put(b"k", b"v"), Some((42, tail)));
        let h = r.header(SegId(0));
        assert_eq!((h.chain_seq, h.first_lsn), (5, 42));
        assert_eq!(h.next_seg, Some(SegId(1)));
        assert_eq!(r.commit()[0].1, SEG_BASE);
    }

    #[test]
    fn completions_with_other_ids_are_ignored() {
        let mut r = Rig::new(8, 20);
        let mut out = Vec::new();
        r.log.on_write_done(IoId(0), &mut out);
        assert_eq!(r.log.on_sync_done(IoId(0), &mut r.segs), 0);
        r.put(b"k", b"v").expect("room");
        let writes = writes_of(&r.pump());
        r.log.on_write_done(IoId(999), &mut out);
        assert!(out.is_empty());
        let sync = sync_of(&r.write_done(writes[0].0));
        // The write again: no second sync.
        r.log.on_write_done(writes[0].0, &mut out);
        assert!(out.is_empty());
        assert_eq!(r.log.on_sync_done(IoId(999), &mut r.segs), 0);
        assert!(r.log.in_flight());
        assert_eq!(r.sync_done(sync), 1);
    }

    #[test]
    fn a_sync_never_counts_before_its_writes_are_done() {
        let mut r = Rig::new(8, 20);
        r.put(b"k", b"v").expect("room");
        r.pump();
        let sync = r.log.batch.as_ref().expect("in flight").sync;
        assert_eq!(r.log.on_sync_done(sync, &mut r.segs), 0);
        assert!(r.log.in_flight());
        assert_eq!(r.meta(SegId(0)).durable, 0);
    }

    // T-6.1 acceptance 1.
    #[test]
    fn install_in_order_advances_mark_and_leaves_installed_empty() {
        let mut m = InstallMark::new(0);
        let a = |off| Addr::new(SegId(0), off).expect("addr");
        m.issue(1, a(64));
        m.issue(2, a(128));
        m.issue(3, a(192));
        for (lsn, want) in [(1, 1), (2, 2), (3, 3)] {
            m.mark_installed(lsn);
            assert_eq!(m.mark(), want);
            assert!(m.installed().is_empty());
        }
        assert!(m.uninstalled().is_empty());
        assert_eq!(m.replay_point(), None);
    }

    // T-6.1 acceptance 2.
    #[test]
    fn install_out_of_order_waits_for_the_gap() {
        let mut m = InstallMark::new(0);
        let a = |off| Addr::new(SegId(0), off).expect("addr");
        m.issue(1, a(64));
        m.issue(2, a(128));
        m.issue(3, a(192));

        m.mark_installed(2);
        assert_eq!(m.mark(), 0);
        assert_eq!(m.installed(), &BTreeSet::from([2]));
        assert_eq!(m.replay_point(), Some((1, a(64))));

        m.mark_installed(3);
        assert_eq!(m.mark(), 0);
        assert_eq!(m.installed(), &BTreeSet::from([2, 3]));
        assert_eq!(m.replay_point(), Some((1, a(64))));

        m.mark_installed(1);
        assert_eq!(m.mark(), 3);
        assert!(m.installed().is_empty());
        assert!(m.uninstalled().is_empty());
        assert_eq!(m.replay_point(), None);
    }

    // T-6.1 acceptance 6 (unit level).
    #[test]
    fn replay_point_tracks_smallest_uninstalled_lsn() {
        let mut m = InstallMark::new(4);
        let a = |off| Addr::new(SegId(0), off).expect("addr");
        m.issue(5, a(64));
        m.issue(6, a(128));
        m.issue(7, a(192));

        m.mark_installed(5);
        m.mark_installed(7);
        assert_eq!(m.mark(), 5);
        assert_eq!(m.replay_point(), Some((6, a(128))));

        m.mark_installed(6);
        assert_eq!(m.mark(), 7);
        assert!(m.uninstalled().is_empty());
        assert!(m.installed().is_empty());
        assert_eq!(m.replay_point(), None);

        // A stale completion does not move the mark or populate `installed`.
        m.mark_installed(5);
        assert_eq!(m.mark(), 7);
        assert!(m.installed().is_empty());
    }

    #[test]
    fn open_next_refuses_to_saturate_chain_seq_at_u64_max() {
        let mut r = Rig::new(8, 20);
        r.log = D0Log::resume(
            Addr::new(SegId(0), SEG_HDR).unwrap(),
            None,
            1,
            u64::MAX,
            EPOCH,
        );
        let rec = D0Record {
            expire_at: 0,
            tombstone: false,
            key: b"k",
            value: b"v",
        };
        assert_eq!(r.log.append(&mut r.segs, &rec, NOW), None);
        assert_eq!(r.log.open_seg(), None);
        assert_eq!(r.log.next_lsn(), 1);
    }

    // Review of T-8.4, finding 3: the number after the last segment opened is
    // written as `replay_chain_seq`, which is refused at `u64::MAX`.
    #[test]
    fn next_chain_seq_stays_below_the_value_a_checkpoint_refuses() {
        let rec = D0Record {
            expire_at: 0,
            tombstone: false,
            key: b"k",
            value: b"v",
        };
        for (chain_seq, opens) in [(u64::MAX - 2, true), (u64::MAX - 1, false)] {
            let mut r = Rig::new(8, 20);
            let tail = Addr::new(SegId(0), SEG_HDR).unwrap();
            r.log = D0Log::resume(tail, None, 1, chain_seq, EPOCH);
            assert_eq!(r.log.append(&mut r.segs, &rec, NOW).is_some(), opens);
            assert!(r.log.next_chain_seq() < u64::MAX);
        }
    }
}
