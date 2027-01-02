//! The structure checks of the durable-class cleaner (`docs/invariants.md`
//! INV-12 and INV-18), and what a simulator may watch and disturb of its state.
//!
//! INV-18: the record that a durable slot points to, going through `home` for a
//! hot copy, always has an fsynced copy, with the same key and the same `lsn`,
//! in a segment that has not been reused. The copy need not be the record the
//! slot points at: the cleaner repoints a slot before its copy is synced, and
//! the original in the older segment serves until then.
//!
//! INV-12, the part one state shows: a segment enters `PendingFree` only when
//! its `last_lsn` is not greater than the `ckpt_lsn` of the checkpoint in
//! effect, and no slot and no `home` points into a `PendingFree` segment. The
//! totals the cleaner keeps are checked in `check.rs`.

use std::collections::BTreeMap;

use crate::api::{CleanView, DiskView, DurableSeg};
use crate::consts::{BLOCK, SEG_HDR, SEG_SIZE};
use crate::record::{decode_seg_header, walk_segment, WalkStop};
use crate::segtab::{ssd_offset, SegState};
use crate::shard::Shard;
use crate::types::{Addr, Class, Lsn, SegId, Stream};

fn is_durable_stream(stream: Stream) -> bool {
    matches!(stream, Stream::D0 | Stream::D1 | Stream::D2)
}

/// INV-12: every `PendingFree` segment was old enough to be swept.
pub(crate) fn check_pending_free(shard: &Shard) -> Result<(), String> {
    for seg in shard.segs.ssd_ids_in_use() {
        let Some(meta) = shard.segs.meta(seg) else {
            continue;
        };
        if meta.state == SegState::PendingFree && !is_durable_stream(meta.stream) {
            return Err(format!(
                "INV-12: {:?} segment {} is PendingFree",
                meta.stream, seg.0
            ));
        }
        if meta.state == SegState::PendingFree && meta.last_lsn > shard.ckpt_lsn {
            return Err(format!(
                "INV-12: {:?} segment {} is PendingFree with last_lsn {}, past the ckpt_lsn {}",
                meta.stream, seg.0, meta.last_lsn, shard.ckpt_lsn
            ));
        }
    }
    Ok(())
}

/// INV-12: `addr`, the address of a slot or a `home`, is in no `PendingFree` segment.
pub(crate) fn check_reference(
    shard: &Shard,
    addr: Addr,
    what: impl FnOnce() -> String,
) -> Result<(), String> {
    let pending = !addr.seg().is_ram_only()
        && shard
            .segs
            .meta(addr.seg())
            .is_some_and(|m| m.state == SegState::PendingFree);
    if pending {
        return Err(format!(
            "INV-12: {} points into PendingFree segment {}",
            what(),
            addr.seg().0
        ));
    }
    Ok(())
}

/// The durable records that are not synced where a slot points, and so need an
/// fsynced copy elsewhere (INV-18). By LSN: a record and its copies share it,
/// and no other record has it.
#[derive(Debug, Default)]
pub(crate) struct Originals {
    wanted: BTreeMap<Lsn, (Vec<u8>, String)>,
}

impl Originals {
    /// The record of `key` and `lsn`, which `what` describes, is not synced at
    /// the place its slot leads to.
    pub(crate) fn want(&mut self, lsn: Lsn, key: &[u8], what: String) {
        self.wanted.insert(lsn, (key.to_vec(), what));
    }

    /// INV-18: looks for an fsynced copy of every wanted record in the D0, D1
    /// and D2 segments in use: the synced bytes of each, under a header of its own
    /// `seg_seq`. What an earlier use left behind does not count, and a returned one has been
    /// trimmed: neither counts.
    pub(crate) fn find(mut self, shard: &Shard, disk: &dyn DiskView) -> Result<(), String> {
        if self.wanted.is_empty() {
            return Ok(());
        }
        let in_use = (0..shard.segs.ssd_segs()).map(SegId).filter_map(|seg| {
            let m = shard.segs.meta(seg)?;
            let holds = is_durable_stream(m.stream) && m.state != SegState::Reserved;
            holds.then_some((seg, m.seg_seq, m.durable))
        });
        for (seg, seg_seq, end) in in_use {
            // The header of an earlier use means the bytes are not this one's.
            let header = decode_seg_header(&disk.read_at(ssd_offset(seg, 0), SEG_HDR as usize));
            if !header.is_ok_and(|h| h.seg_id == seg && h.seg_seq == seg_seq) {
                continue;
            }
            self.walk(shard, disk, seg, end.min(SEG_SIZE));
            if self.wanted.is_empty() {
                return Ok(());
            }
        }
        match self.wanted.into_iter().next() {
            Some((lsn, (_, what))) => Err(format!(
                "INV-18: {what}: no fsynced copy of the record of LSN {lsn} is in a segment \
                 that has not been reused"
            )),
            None => Ok(()),
        }
    }

    /// Strikes off the wanted records that `seg` holds, synced, below `end`. An
    /// invalid region is passed over at the next block.
    fn walk(&mut self, shard: &Shard, disk: &dyn DiskView, seg: SegId, end: u32) {
        let base = ssd_offset(seg, 0);
        let bytes = disk.read_at(base, end as usize);
        let mut from = SEG_HDR;
        while from < end && !self.wanted.is_empty() {
            let wanted = &mut self.wanted;
            let stop = walk_segment(&bytes, from, shard.segs.record_crc(), |at, rec| {
                let same = rec.class == Class::Durable
                    && rec.home.is_none()
                    && wanted.get(&rec.lsn).is_some_and(|w| w.0 == rec.key);
                if same && disk.is_stable(base + u64::from(at), rec.total_len as usize) {
                    wanted.remove(&rec.lsn);
                }
                !wanted.is_empty()
            });
            match stop {
                WalkStop::Invalid { offset, .. } => {
                    from = (offset / BLOCK + 1).saturating_mul(BLOCK);
                }
                WalkStop::End | WalkStop::Stopped { .. } => break,
            }
        }
    }
}

/// What a simulator watches of the cleaner and of the durable segments.
pub(crate) fn clean_view(shard: &Shard) -> CleanView {
    let (walking, rereading) = shard.sweep_progress();
    let mut view = CleanView {
        walking,
        rereading,
        ckpt_running: shard.ckpt.run.is_some(),
        copy_sync: shard.copy_sync_in_flight(),
        checkpoints: shard.stats.ckpt_count,
        ckpt_first_seg: shard
            .sb
            .as_ref()
            .and_then(|sb| sb.ckpt_first_seg)
            .map(|s| s.0),
        ckpt_lsn: shard.ckpt_lsn,
        ..CleanView::default()
    };
    for seg in shard.segs.ssd_ids_in_use() {
        let Some(meta) = shard.segs.meta(seg) else {
            continue;
        };
        if !is_durable_stream(meta.stream) {
            continue;
        }
        if matches!(meta.stream, Stream::D1 | Stream::D2) {
            view.copy_bytes += u64::from(meta.fill);
        }
        view.durable.push(DurableSeg {
            seg: seg.0,
            seq: meta.seg_seq,
            sealed: meta.state == SegState::Sealed,
            pending: meta.state == SegState::PendingFree,
        });
    }
    view
}

/// Sets `rec_live` of one `Sealed` durable segment, chosen by `draw`, to 0:
/// for D0, D1 and D2 it is only an estimate, and the store must stay correct
/// when it is wrong (INV-12). False when no segment has live records.
pub(crate) fn skew_rec_live(shard: &mut Shard, draw: u64) -> bool {
    let live: Vec<SegId> = shard
        .segs
        .ssd_ids_in_use()
        .into_iter()
        .filter(|&seg| {
            shard.segs.meta(seg).is_some_and(|m| {
                is_durable_stream(m.stream)
                    && m.state == SegState::Sealed
                    && !m.bad
                    && m.rec_live > 0
            })
        })
        .collect();
    let n = live.len() as u64;
    if n == 0 {
        return false;
    }
    let Some(&seg) = live.get((draw % n) as usize) else {
        return false;
    };
    shard.segs.set_live(seg, 0);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Response;
    use crate::ops::{key_hash_of, probe_of};
    use crate::record::RecordSpec;
    use crate::segtab::{SegImage, SegMeta};
    use crate::shard::testkit::*;
    use crate::types::{span_of, Slot};

    const KEY: &[u8] = b"a";

    fn rig() -> D0Rig {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(KEY, b"one", 0)), Response::Ok);
        rig.unchecked = true;
        rig
    }

    fn slot_of(rig: &D0Rig) -> Slot {
        let probe = probe_of(key_hash_of(SEED, Class::Durable, KEY), Class::Durable);
        let slots: Vec<Slot> = rig.shard.index.candidates(probe).iter().collect();
        assert_eq!(slots.len(), 1);
        slots[0]
    }

    fn repoint(rig: &mut D0Rig, new: Addr, total_len: u32) {
        let probe = probe_of(key_hash_of(SEED, Class::Durable, KEY), Class::Durable);
        let old = slot_of(rig).addr();
        let span = span_of(new.offset(), total_len);
        assert!(rig.shard.index.replace(probe, old, new, span));
    }

    /// The fields of the record of `KEY` at `at`, its value and its length.
    fn record_at(rig: &D0Rig, at: Addr) -> (RecordSpec<'static>, Vec<u8>, u32) {
        let rec = rig.shard.segs.read(at).expect("image").expect("valid");
        let spec = RecordSpec {
            lsn: rec.lsn,
            epoch: rec.epoch,
            expire_at: rec.expire_at,
            class: rec.class,
            tombstone: false,
            home: None,
            key: KEY,
            value: b"",
        };
        (spec, rec.value.to_vec(), rec.total_len)
    }

    /// Copies the record at `from` to `stream`, as the sweep will.
    fn copy(rig: &mut D0Rig, from: Addr, stream: Stream) -> (Addr, u32) {
        let (spec, value, total_len) = record_at(rig, from);
        let spec = RecordSpec {
            value: &value,
            ..spec
        };
        let mut out = Vec::new();
        let new = rig.shard.append_copy(stream, &spec, rig.now, &mut out);
        rig.take_actions(out);
        (new.expect("room"), total_len)
    }

    fn checkpoint(rig: &mut D0Rig) {
        rig.shard.cfg.ckpt_max_interval_s = u32::MAX;
        rig.shard.cfg.ckpt_d0_bytes = 1;
        rig.tick();
        rig.shard.cfg.ckpt_d0_bytes = u64::MAX;
        assert!(rig.shard.ckpt.run.is_some());
        while rig.shard.ckpt.run.is_some() {
            if !rig.step() {
                rig.tick();
            }
        }
    }

    fn meta(rig: &mut D0Rig, seg: SegId) -> &mut SegMeta {
        rig.shard.segs.meta_mut(seg).expect("in use")
    }

    /// The D1 segment as the sweep leaves one: closed, its image gone, `PendingFree`.
    fn retire(rig: &mut D0Rig, seg: SegId) {
        rig.shard.copies.open = [None, None];
        rig.shard.segs.seal(seg);
        assert!(rig.shard.segs.drop_image(seg));
        assert!(rig.shard.segs.mark_pending_free(seg));
    }

    fn flip(rig: &mut D0Rig, at: Addr) {
        let value = u64::from(crate::consts::REC_HDR) + 1;
        rig.disk.flip(ssd_offset(at.seg(), at.offset()) + value);
    }

    /// The full check; the quick one reads no value, so it sees no flipped one.
    fn full(rig: &D0Rig) -> Result<(), String> {
        rig.shard.check_invariants(&rig.disk)
    }

    fn assert_inv(r: Result<(), String>, inv: &str) {
        match r {
            Err(e) => assert!(e.starts_with(&format!("{inv}: ")), "want {inv}: {e}"),
            Ok(()) => panic!("want {inv}, got Ok"),
        }
    }

    #[test]
    fn a_slot_on_an_unsynced_copy_is_covered_by_the_original() {
        let mut rig = rig();
        let old = slot_of(&rig).addr();
        let (new, len) = copy(&mut rig, old, Stream::D1);
        repoint(&mut rig, new, len);
        assert_eq!(full(&rig), Ok(()));
        assert_eq!(rig.shard.check_quick(&rig.disk), Ok(()));
        flip(&mut rig, old);
        assert_inv(full(&rig), "INV-18");
    }

    #[test]
    fn a_copy_of_a_copy_is_covered_by_any_synced_one() {
        let mut rig = rig();
        let first = slot_of(&rig).addr();
        let (second, len) = copy(&mut rig, first, Stream::D1);
        repoint(&mut rig, second, len);
        checkpoint(&mut rig);
        let (third, len) = copy(&mut rig, second, Stream::D2);
        repoint(&mut rig, third, len);
        assert_eq!(full(&rig), Ok(()));
        // Without the first one, the synced copy in D1 serves.
        flip(&mut rig, first);
        assert_eq!(full(&rig), Ok(()));
        // Its segment handed out again, with nothing appended yet: no copy is left.
        let kept = meta(&mut rig, second.seg()).durable;
        meta(&mut rig, second.seg()).durable = SEG_HDR;
        assert_inv(full(&rig), "INV-18");
        meta(&mut rig, second.seg()).durable = kept;
        flip(&mut rig, second);
        assert_inv(full(&rig), "INV-18");
    }

    /// Appends a hot copy of the record of `KEY` with `home` and points the slot at it.
    fn make_hot(rig: &mut D0Rig, home: Addr) {
        let (spec, value, _) = record_at(rig, home);
        let spec = RecordSpec {
            value: &value,
            home: Some(home),
            ..spec
        };
        let seg = rig
            .shard
            .segs
            .alloc_ram(Stream::RamHot, rig.now)
            .expect("a RAM segment");
        rig.shard.open_hot = Some(seg);
        let at = rig.shard.segs.append(seg, &spec).expect("fits");
        let len = rig.shard.segs.read(at).expect("image").expect("valid");
        let len = len.total_len;
        repoint(rig, at, len);
        rig.shard.credit_ram_record(at, Class::Durable);
    }

    #[test]
    fn a_home_on_an_unsynced_copy_is_covered_by_the_original() {
        let mut rig = rig();
        let old = slot_of(&rig).addr();
        let (new, _) = copy(&mut rig, old, Stream::D1);
        make_hot(&mut rig, new);
        assert_eq!(full(&rig), Ok(()));
        flip(&mut rig, old);
        assert_inv(full(&rig), "INV-18");
    }

    // A returned segment is trimmed on a real disk: what it still holds here
    // is no copy, handed out again or not.
    #[test]
    fn a_returned_segment_holds_no_copy() {
        let mut rig = rig();
        let first = slot_of(&rig).addr();
        let (second, len) = copy(&mut rig, first, Stream::D1);
        repoint(&mut rig, second, len);
        checkpoint(&mut rig);
        let (third, len) = copy(&mut rig, second, Stream::D2);
        repoint(&mut rig, third, len);
        flip(&mut rig, first);
        assert_eq!(full(&rig), Ok(()));
        rig.shard.copies.open[0] = None;
        rig.shard.segs.seal(second.seg());
        assert!(rig.shard.segs.drop_image(second.seg()));
        assert!(rig.shard.segs.mark_pending_free(second.seg()));
        assert!(rig.shard.segs.free_pending(second.seg()));
        assert_inv(full(&rig), "INV-18");
    }

    // A segment handed out again and not yet synced holds the old bytes on the
    // disk: they are no copy.
    #[test]
    fn the_old_bytes_of_a_reused_segment_are_no_copy() {
        let mut rig = rig();
        let first = slot_of(&rig).addr();
        let (second, len) = copy(&mut rig, first, Stream::D1);
        repoint(&mut rig, second, len);
        checkpoint(&mut rig);
        let (third, len) = copy(&mut rig, second, Stream::D2);
        repoint(&mut rig, third, len);
        flip(&mut rig, first);
        assert_eq!(full(&rig), Ok(()));
        let m = meta(&mut rig, second.seg());
        let (seq, durable) = (m.seg_seq, m.durable);
        // Handed out again, filled past the old end, nothing synced.
        (m.seg_seq, m.durable) = (seq + 100, 0);
        assert_inv(full(&rig), "INV-18");
        // Synced as far as before, but the header is the old use's.
        meta(&mut rig, second.seg()).durable = durable;
        assert_inv(full(&rig), "INV-18");
    }

    // The record at an unsynced `home` is checked itself, not only the synced
    // original it was copied from.
    #[test]
    fn a_bad_record_at_an_unsynced_home_is_inv_9() {
        let mut rig = rig();
        let old = slot_of(&rig).addr();
        let (new, _) = copy(&mut rig, old, Stream::D1);
        make_hot(&mut rig, new);
        assert_eq!(full(&rig), Ok(()));
        let image = meta(&mut rig, new.seg()).image.as_mut();
        let Some(SegImage::Mutable(buf)) = image else {
            panic!("the open D1 segment has its image");
        };
        let key_byte = new.offset() as usize + crate::consts::REC_HDR as usize;
        buf.as_mut_slice()[key_byte] ^= 1;
        assert_inv(full(&rig), "INV-9");
        assert_inv(rig.shard.check_quick(&rig.disk), "INV-9");
    }

    #[test]
    fn a_lost_or_stray_replay_segment_is_inv_11() {
        let mut rig = rig();
        checkpoint(&mut rig);
        assert_eq!(full(&rig), Ok(()));
        let kept = rig.shard.ckpt_replay;
        for wrong in [None, Some(SegId(20))] {
            rig.shard.ckpt_replay = wrong;
            assert_inv(full(&rig), "INV-11");
            assert_inv(rig.shard.check_quick(&rig.disk), "INV-11");
        }
        rig.shard.ckpt_replay = kept;
        assert_eq!(full(&rig), Ok(()));
    }

    #[test]
    fn a_slot_or_a_home_into_a_pending_free_segment_is_inv_12() {
        for hot in [false, true] {
            let mut rig = rig();
            let old = slot_of(&rig).addr();
            let (new, len) = copy(&mut rig, old, Stream::D1);
            if hot {
                make_hot(&mut rig, new);
            } else {
                repoint(&mut rig, new, len);
            }
            checkpoint(&mut rig);
            retire(&mut rig, new.seg());
            assert_inv(full(&rig), "INV-12");
            assert_inv(rig.shard.check_quick(&rig.disk), "INV-12");
        }
    }

    #[test]
    fn pending_free_past_the_checkpoint_is_inv_12() {
        let mut rig = rig();
        let old = slot_of(&rig).addr();
        let (new, _) = copy(&mut rig, old, Stream::D1);
        checkpoint(&mut rig);
        // No slot points at the copy.
        retire(&mut rig, new.seg());
        meta(&mut rig, new.seg()).last_lsn = rig.shard.ckpt_lsn;
        assert_eq!(check_pending_free(&rig.shard), Ok(()));
        assert_eq!(full(&rig), Ok(()));
        meta(&mut rig, new.seg()).last_lsn = rig.shard.ckpt_lsn + 1;
        assert_inv(full(&rig), "INV-12");
        assert_inv(rig.shard.check_quick(&rig.disk), "INV-12");
    }

    #[test]
    fn a_skewed_rec_live_passes_the_checks() {
        let mut rig = rig();
        let old = slot_of(&rig).addr();
        let (new, len) = copy(&mut rig, old, Stream::D1);
        repoint(&mut rig, new, len);
        assert!(!skew_rec_live(&mut rig.shard, 7), "no sealed segment");
        meta(&mut rig, new.seg()).rec_live = 1;
        meta(&mut rig, new.seg()).state = SegState::Sealed;
        assert!(skew_rec_live(&mut rig.shard, 7));
        assert_eq!(meta(&mut rig, new.seg()).rec_live, 0);
        let view = clean_view(&rig.shard);
        assert!(view.durable.iter().all(|d| !d.pending));
        assert!(view.copy_bytes > u64::from(SEG_HDR));
    }
}
