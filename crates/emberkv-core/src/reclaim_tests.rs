//! T-7.4: when a swept segment is free again, the checkpoint for lack of space,
//! and what a full store still accepts.

use std::collections::BTreeSet;

use crate::api::{Action, Event, Op, Phase, Response};
use crate::ckpt::CkptStep;
use crate::consts::{
    CKPT_FREE_DIV, CKPT_URGENT_DIV, CKPT_YIELD_DIV, SEG_SIZE, SPACE_WAIT_CKPTS_MAX, SPACE_WAIT_MAX,
    TICK_BUDGET, VAL_MAX,
};
use crate::record::RecordSpec;
use crate::segtab::{ssd_offset, SegState};
use crate::shard::testkit::{cfg, ddel, dget, dput, D0Rig, EPOCH};
use crate::types::{Class, SegId, Stream};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn start_ckpt(rig: &mut D0Rig) {
    let mut out = Vec::new();
    assert!(rig.shard.start_ckpt(false, rig.now, &mut out));
    rig.take_actions(out);
}

/// Step 4 of `tick` alone: no other step runs.
fn ckpt_tick(rig: &mut D0Rig) {
    let mut out = Vec::new();
    rig.shard.ckpt_tick(rig.now, &mut out);
    rig.take_actions(out);
}

fn running(rig: &D0Rig) -> bool {
    rig.shard.ckpt.run.is_some()
}

fn finish_ckpt(rig: &mut D0Rig) {
    while running(rig) {
        if !rig.step() {
            rig.tick();
        }
    }
}

fn checkpoint(rig: &mut D0Rig) {
    let count = rig.shard.stats().ckpt_count;
    start_ckpt(rig);
    finish_ckpt(rig);
    assert_eq!(rig.shard.stats().ckpt_count, count + 1);
}

fn state(rig: &D0Rig, seg: SegId) -> Option<SegState> {
    rig.shard.segs.meta(seg).map(|m| m.state)
}

fn trim_of(first: SegId, count: u32) -> (u64, u64) {
    (ssd_offset(first, 0), u64::from(count) * u64::from(SEG_SIZE))
}

/// Carries the `Trim`s emitted so far out on the disk at once, which is the
/// worst moment a disk can pick, and returns them.
fn apply_trims(rig: &mut D0Rig) -> Vec<(u64, u64)> {
    let mut trims = Vec::new();
    for action in std::mem::take(&mut rig.others) {
        if let Action::Trim { offset, len } = action {
            rig.disk.poke(offset, &vec![0; len as usize]);
            trims.push((offset, len));
        }
    }
    trims
}

fn covers(trims: &[(u64, u64)], seg: SegId) -> bool {
    let at = ssd_offset(seg, 0);
    trims.iter().any(|&(off, len)| off <= at && at < off + len)
}

/// A sealed D1 segment with no record and no image.
fn sealed_d1(rig: &mut D0Rig) -> SegId {
    let seg = rig
        .shard
        .segs
        .alloc_ssd(Stream::D1, rig.now)
        .expect("a segment for D1");
    rig.shard.segs.seal(seg);
    let meta = rig.shard.segs.meta_mut(seg).expect("in use");
    (meta.flushed, meta.durable) = (meta.fill, meta.fill);
    assert!(rig.shard.segs.drop_written_image(seg));
    seg
}

fn pending_d1(rig: &mut D0Rig) -> SegId {
    let seg = sealed_d1(rig);
    assert!(rig.shard.segs.mark_pending_free(seg));
    seg
}

fn key(i: u32) -> Vec<u8> {
    format!("fill{i:04}").into_bytes()
}

fn old_value(i: u32) -> Vec<u8> {
    let mut v = vec![7u8; VAL_MAX];
    v[..4].copy_from_slice(&i.to_le_bytes());
    v
}

/// Keys and the value each has.
type Values = Vec<(Vec<u8>, Vec<u8>)>;

/// A shard whose first D0 segment no slot points into any more, while the
/// checkpoint in effect still does: it holds LSNs that the checkpoint covers,
/// and every key in it was written again after that checkpoint. The first
/// `kept` keys are not written again. Returns the rig, the segment and the
/// value each key has.
fn swept_first_segment(kept: u32, nbuckets: u32) -> (D0Rig, SegId, Values) {
    let mut c = cfg(crate::consts::RAM_SEGS_MIN_SSD);
    c.nbuckets = nbuckets;
    let mut rig = D0Rig::with(c, 64);
    rig.unchecked = true;
    let mut n = 0;
    while rig.shard.new_area.is_empty() {
        assert_eq!(rig.req(dput(&key(n), &old_value(n), 0)), Response::Ok);
        n += 1;
    }
    let seg = rig.shard.new_area.ids()[0];
    checkpoint(&mut rig);
    let mut want: Values = (0..kept).map(|i| (key(i), old_value(i))).collect();
    for i in kept..n {
        let value = format!("new{i}").into_bytes();
        assert_eq!(rig.req(dput(&key(i), &value, 0)), Response::Ok);
        want.push((key(i), value));
    }
    rig.go_cold(seg);
    let meta = rig.shard.segs.meta(seg).expect("in use");
    assert_eq!((meta.stream, meta.state), (Stream::D0, SegState::Sealed));
    assert_eq!(meta.rec_live, kept);
    assert!(meta.last_lsn <= rig.shard.ckpt_lsn);
    rig.unchecked = false;
    apply_trims(&mut rig);
    rig.check();
    (rig, seg, want)
}

fn assert_values(rig: &mut D0Rig, want: &[(Vec<u8>, Vec<u8>)]) {
    for (k, v) in want {
        let got = rig.req(dget(k));
        assert_eq!(got, Response::Value(v.clone()), "{k:?}");
    }
}

// ---------------------------------------------------------------------------
// Acceptance 1 and 3: not before the checkpoint is durable
// ---------------------------------------------------------------------------

/// A crash after every I/O of the checkpoint that returns a segment. The disk
/// carries each `Trim` out at once. With `cache_kept`, the writes not synced
/// survive the crash, as when only the process dies.
fn crash_at_every_step(cache_kept: bool) {
    for n in 0.. {
        let (mut rig, seg, want) = swept_first_segment(0, 64);
        assert!(rig.shard.segs.mark_pending_free(seg));
        let old_chain = rig.shard.ckpt.live.clone();
        assert!(!old_chain.is_empty());
        start_ckpt(&mut rig);
        rig.tick();
        let mut steps = 0;
        while steps < n && running(&rig) {
            assert!(rig.step());
            steps += 1;
            let trims = apply_trims(&mut rig);
            if running(&rig) {
                assert_eq!(state(&rig, seg), Some(SegState::PendingFree));
                assert_eq!(trims, [], "step {steps}");
                for &old in &old_chain {
                    assert_eq!(state(&rig, old), Some(SegState::Sealed));
                }
            } else {
                assert_eq!(state(&rig, seg), None);
                assert!(covers(&trims, seg), "{trims:?}");
                assert!(old_chain.iter().all(|&old| covers(&trims, old)));
            }
        }
        let done = !running(&rig);
        if cache_kept {
            rig.disk.unsynced.clear();
        }
        rig.crash_and_reopen();
        apply_trims(&mut rig);
        rig.check();
        assert_values(&mut rig, &want);
        if done {
            assert_eq!(state(&rig, seg), None, "it stays free");
            // Data, state, end; superblock: at least five steps were cut.
            assert!(n >= 4, "{n}");
            break;
        }
    }
}

#[test]
fn a_crash_at_any_step_before_a_segment_is_free_loses_nothing() {
    crash_at_every_step(false);
}

#[test]
fn a_crash_that_keeps_the_disk_cache_loses_nothing_either() {
    crash_at_every_step(true);
}

#[test]
fn a_pending_segment_is_not_handed_out() {
    let mut rig = D0Rig::new();
    let seg = pending_d1(&mut rig);
    while let Some(other) = rig.shard.segs.reserve_ssd(Stream::Ckpt) {
        assert_ne!(other, seg);
        rig.shard.ckpt.live.push(other);
    }
    assert_eq!(rig.shard.segs.ssd_free(), 0);
    assert_eq!(state(&rig, seg), Some(SegState::PendingFree));
}

// Acceptance 3: the returned set and the old CKPT segment, in one `Trim` where
// their ids are consecutive.
#[test]
fn the_returned_set_and_the_old_chain_are_trimmed_in_runs() {
    let mut rig = D0Rig::new();
    checkpoint(&mut rig);
    let old = rig.shard.ckpt.live.clone();
    assert_eq!(old, [SegId(1)]);
    let (a, b) = (pending_d1(&mut rig), pending_d1(&mut rig));
    let kept = sealed_d1(&mut rig);
    let c = pending_d1(&mut rig);
    assert_eq!((a, b, kept, c), (SegId(2), SegId(3), SegId(4), SegId(5)));
    apply_trims(&mut rig);
    let freed = rig.shard.stats().segs_freed;
    checkpoint(&mut rig);
    let trims = apply_trims(&mut rig);
    assert_eq!(trims, [trim_of(SegId(1), 3), trim_of(SegId(5), 1)]);
    for seg in [SegId(1), a, b, c] {
        assert_eq!(state(&rig, seg), None);
    }
    assert_eq!(state(&rig, kept), Some(SegState::Sealed));
    assert_eq!(rig.shard.stats().segs_freed, freed + 4);
    assert_eq!(rig.shard.segs.pending_free_count(), 0);
}

#[test]
fn a_cancelled_checkpoint_returns_nothing() {
    let mut rig = D0Rig::new();
    let seg = pending_d1(&mut rig);
    rig.leave_free(0);
    let mut out = Vec::new();
    assert!(!rig.shard.start_ckpt(false, rig.now, &mut out));
    rig.take_actions(out);
    assert_eq!(rig.shard.stats().ckpt_aborted, 1);
    assert_eq!(apply_trims(&mut rig), []);
    assert_eq!(state(&rig, seg), Some(SegState::PendingFree));
}

#[test]
fn a_segment_with_an_image_waits_for_the_next_checkpoint() {
    let mut rig = D0Rig::new();
    // By hand, the image is in none of the places that hold one.
    rig.unchecked = true;
    let seg = rig
        .shard
        .segs
        .alloc_ssd(Stream::D1, rig.now)
        .expect("a segment");
    rig.shard.segs.seal(seg);
    assert!(rig.shard.segs.mark_pending_free(seg));
    checkpoint(&mut rig);
    assert_eq!(state(&rig, seg), Some(SegState::PendingFree));
    assert!(!covers(&apply_trims(&mut rig), seg));
    // Not left out of the table of that checkpoint either.
    rig.crash_and_reopen();
    assert_eq!(state(&rig, seg), Some(SegState::PendingFree));
}

// ---------------------------------------------------------------------------
// Acceptance 2: PendingFree while a checkpoint runs
// ---------------------------------------------------------------------------

#[test]
fn a_segment_swept_during_a_checkpoint_waits_for_the_next_one() {
    let (mut rig, seg, want) = swept_first_segment(0, 64);
    start_ckpt(&mut rig);
    assert!(rig.shard.segs.mark_pending_free(seg));
    finish_ckpt(&mut rig);
    assert!(!covers(&apply_trims(&mut rig), seg));
    assert_eq!(state(&rig, seg), Some(SegState::PendingFree));
    checkpoint(&mut rig);
    assert!(covers(&apply_trims(&mut rig), seg));
    assert_eq!(state(&rig, seg), None);
    rig.check();
    rig.crash_and_reopen();
    apply_trims(&mut rig);
    assert_values(&mut rig, &want);
}

// The same in step 1, while the copies are written: `ckpt_lsn` is not fixed yet,
// and the checkpoint has still started.
#[test]
fn a_segment_swept_while_the_copies_are_synced_waits_too() {
    let mut rig = D0Rig::new();
    assert_eq!(rig.req(dput(b"a", b"one", 0)), Response::Ok);
    let early = pending_d1(&mut rig);
    let late = sealed_d1(&mut rig);
    let value = [1u8; 64];
    let spec = RecordSpec {
        lsn: 1,
        epoch: EPOCH,
        expire_at: 0,
        class: Class::Durable,
        tombstone: false,
        home: None,
        key: b"copy",
        value: &value,
    };
    let mut out = Vec::new();
    assert!(rig
        .shard
        .append_copy(Stream::D1, &spec, rig.now, &mut out)
        .is_some());
    rig.take_actions(out);
    start_ckpt(&mut rig);
    let step = rig.shard.ckpt.run.as_ref().map(|r| r.step);
    assert_eq!(step, Some(CkptStep::Copies));
    assert!(rig.shard.segs.mark_pending_free(late));
    finish_ckpt(&mut rig);
    assert_eq!(state(&rig, early), None);
    assert_eq!(state(&rig, late), Some(SegState::PendingFree));
}

// ---------------------------------------------------------------------------
// The table's `PendingFree` entries at the opening (section 13.5)
// ---------------------------------------------------------------------------

#[test]
fn a_pending_segment_of_the_table_is_pending_after_a_reopen() {
    let (mut rig, seg, want) = swept_first_segment(0, 64);
    start_ckpt(&mut rig);
    assert!(rig.shard.segs.mark_pending_free(seg));
    finish_ckpt(&mut rig);
    rig.crash_and_reopen();
    apply_trims(&mut rig);
    assert_eq!(state(&rig, seg), Some(SegState::PendingFree));
    assert_eq!(rig.shard.segs.meta(seg).unwrap().rec_live, 0);
    assert_eq!(rig.shard.segs.pending_free_count(), 1);
    rig.check();
    checkpoint(&mut rig);
    assert!(covers(&apply_trims(&mut rig), seg));
    rig.crash_and_reopen();
    apply_trims(&mut rig);
    assert_values(&mut rig, &want);
}

// Swept after a page was copied: that page holds the old address. Were the
// segment `PendingFree` after the reopen, the next checkpoint would free it and
// the value would be gone.
#[test]
fn a_pending_segment_that_a_slot_still_names_is_sealed_after_a_reopen() {
    let (mut rig, seg, want) = swept_first_segment(1, 128);
    rig.shard.cfg.ckpt_pages_per_tick = 1;
    start_ckpt(&mut rig);
    ckpt_tick(&mut rig);
    let step = rig.shard.ckpt.run.as_ref().map(|r| r.step);
    assert_eq!(step, Some(CkptStep::Fill), "one of two pages is copied");
    // A sweep would have moved the slot; the page in the checkpoint may not
    // have seen that.
    rig.unchecked = true;
    assert!(rig.shard.segs.mark_pending_free(seg));
    finish_ckpt(&mut rig);
    rig.crash_and_reopen();
    apply_trims(&mut rig);
    rig.unchecked = false;
    rig.check();
    assert_eq!(state(&rig, seg), Some(SegState::Sealed));
    assert_eq!(rig.shard.segs.meta(seg).unwrap().rec_live, 1);
    assert_eq!(rig.shard.segs.pending_free_count(), 0);
    checkpoint(&mut rig);
    assert!(!covers(&apply_trims(&mut rig), seg));
    rig.crash_and_reopen();
    apply_trims(&mut rig);
    assert_values(&mut rig, &want);
}

// ---------------------------------------------------------------------------
// Acceptance 4: the checkpoint for lack of space
// ---------------------------------------------------------------------------

/// The levels of condition 4 on the shard of `space`.
struct Levels {
    put: u32,
    tight: u32,
    margin: u32,
}

fn levels() -> Levels {
    let mut rig = D0Rig::new();
    rig.shard.note_index_size();
    let put = rig.shard.segs.reserve_put();
    let margin = rig.shard.segs.low_water() - put;
    let tight = put + margin / CKPT_FREE_DIV;
    Levels { put, tight, margin }
}

/// `pending` segments `PendingFree` and `free` free ones, no byte in D0.
fn space(pending: u32, free: u32) -> D0Rig {
    let mut rig = D0Rig::new();
    for _ in 0..pending {
        pending_d1(&mut rig);
    }
    rig.leave_free(free);
    assert_eq!(rig.shard.ckpt.d0_bytes, 0);
    rig
}

fn triggers(rig: &mut D0Rig) -> bool {
    ckpt_tick(rig);
    running(rig)
}

#[test]
fn row_a_pending_as_many_as_the_margin() {
    let l = levels();
    assert!(triggers(&mut space(l.margin, l.tight + 1)));
    assert!(!triggers(&mut space(l.margin - 1, l.tight + 1)));
}

#[test]
fn row_b_half_the_margin_when_space_is_tight() {
    let l = levels();
    let half = l.margin / CKPT_YIELD_DIV;
    assert!(triggers(&mut space(half, l.tight)));
    assert!(!triggers(&mut space(half - 1, l.tight)));
    assert!(!triggers(&mut space(half, l.tight + 1)));
}

#[test]
fn row_c_a_quarter_of_the_margin_at_reserve_put() {
    let l = levels();
    let quarter = l.margin / CKPT_URGENT_DIV;
    assert!(triggers(&mut space(quarter, l.put)));
    assert!(!triggers(&mut space(quarter - 1, l.put)));
    assert!(!triggers(&mut space(quarter, l.put + 1)));
}

#[test]
fn row_d_one_pending_when_the_cleaner_is_stuck() {
    let l = levels();
    let stuck = |pending, free, stuck| {
        let mut rig = space(pending, free);
        rig.shard.ckpt.cleaner_stuck = stuck;
        triggers(&mut rig)
    };
    assert!(stuck(1, l.tight, true));
    assert!(!stuck(0, l.tight, true));
    assert!(!stuck(1, l.tight + 1, true));
    assert!(!stuck(1, l.tight, false));
}

#[test]
fn row_d_a_segment_that_only_waits_for_its_lsn() {
    let l = levels();
    // `beyond`, and what the segment is besides: bad, or all live.
    for (beyond, bad, live, want) in [
        (1, false, 0, true),
        (0, false, 0, false),
        (1, true, 0, false),
        (1, false, 1, false),
        // Not installed yet: no checkpoint taken now would cover it.
        (2, false, 0, false),
    ] {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(b"a", b"one", 0)), Response::Ok);
        let seg = sealed_d1(&mut rig);
        let lsn = rig.shard.ckpt_lsn + beyond;
        rig.shard
            .segs
            .change(seg, |meta| {
                meta.last_lsn = lsn;
                meta.bad = bad;
                meta.fill = SEG_SIZE;
                (meta.rec_total, meta.rec_live) = (live, live);
            })
            .expect("in use");
        rig.unchecked = true;
        rig.leave_free(l.tight);
        rig.shard.ckpt.cleaner_stuck = true;
        assert_eq!(
            triggers(&mut rig),
            want,
            "{beyond} beyond, bad {bad}, {live} live"
        );
    }
}

// The cleaner says itself that it found nothing, and the checkpoint taking
// effect withdraws that.
#[test]
fn an_attempt_that_finds_nothing_counts_as_stuck() {
    let l = levels();
    let mut rig = space(1, l.tight);
    assert_eq!(rig.shard.cleaner_select(), None);
    assert!(rig.shard.ckpt.cleaner_stuck);
    // Step 4 of the next tick is asked for.
    let mut out = Vec::new();
    rig.shard.wake_background(rig.now, &mut out);
    assert!(matches!(out[..], [Action::WakeAt { .. }]), "{out:?}");
    assert!(triggers(&mut rig));
    while rig.shard.ckpt.run.as_ref().map(|run| run.step) != Some(CkptStep::MirrorSync) {
        if !rig.step() {
            rig.tick();
        }
    }
    // Inspect the effect before the next tick gives the cleaner another try.
    let sync = rig.io.pop_front().expect("superblock sync");
    let done = rig.complete(sync);
    rig.event(done);
    assert!(!running(&rig));
    assert!(!rig.shard.ckpt.cleaner_stuck);
}

// ---------------------------------------------------------------------------
// Acceptance 5 to 7: a store with no room
// ---------------------------------------------------------------------------

fn full_live_store() -> (D0Rig, u32) {
    let mut c = cfg(crate::consts::RAM_SEGS_MIN_SSD);
    c.nbuckets = 512;
    let mut rig = D0Rig::with(c, 24);
    rig.unchecked = true;
    let n = (0..10_000)
        .find(|&i| match rig.req(dput(&key(i), &old_value(i), 0)) {
            Response::Ok => false,
            Response::ErrFull => true,
            reply => panic!("unexpected PUT reply: {reply:?}"),
        })
        .expect("the store reaches the reserve");
    rig.unchecked = false;
    rig.check();
    assert_eq!(rig.shard.stats().full_ssd, 1);
    (rig, n)
}

#[test]
fn a_put_is_refused_until_a_checkpoint_returns_segments() {
    let (mut rig, n) = full_live_store();
    let count = rig.shard.stats().ckpt_count;
    let put = rig.shard.segs.reserve_put();
    assert_eq!(rig.shard.segs.ssd_free_counted(), put);
    let refused = rig.shard.stats().full_ssd;
    let next = rig.next_lsn();
    let before = rig.shard.stats().ssd_bytes_d0;
    rig.send(dput(b"more", b"v", 0));
    let replies = rig.take_replies();
    assert!(
        matches!(replies[..], [(_, Response::ErrFull)]),
        "{replies:?}"
    );
    assert!(rig.io.is_empty(), "no record is appended: {:?}", rig.io);
    assert_eq!(
        (rig.next_lsn(), rig.shard.stats().full_ssd),
        (next, refused + 1)
    );
    assert_eq!(rig.shard.stats().ssd_bytes_d0, before);
    // The first two sealed segments contain the oldest PUTs, in key order.
    // Returning both raises the free count even after the first CKPT takes a
    // segment. Batch the tombstones so they fit in the open D0 tail.
    let sources: Vec<_> = rig
        .shard
        .segs
        .ssd_ids_in_use()
        .into_iter()
        .filter_map(|seg| {
            let m = rig.shard.segs.meta(seg)?;
            (m.stream == Stream::D0 && m.state == SegState::Sealed).then_some((seg, m.rec_total))
        })
        .take(2)
        .collect();
    assert_eq!(sources.len(), 2);
    let records = sources.iter().map(|(_, records)| records).sum();
    rig.unchecked = true;
    for i in 0..records {
        rig.send(ddel(&key(i)));
    }
    rig.unchecked = false;
    rig.check();
    for _ in 0..512 {
        if !rig.step() {
            rig.tick();
        }
        if rig.shard.segs.ssd_free() > put {
            break;
        }
    }
    let replies = rig.take_replies();
    assert_eq!(replies.len(), records as usize);
    assert!(replies.iter().all(|(_, reply)| *reply == Response::Ok));
    assert!(rig.shard.stats().clean_segs >= 2);
    assert!(rig.shard.stats().ckpt_count > count);
    let trims: Vec<_> = rig
        .others
        .iter()
        .filter_map(|action| match action {
            Action::Trim { offset, len } => Some((*offset, *len)),
            _ => None,
        })
        .collect();
    assert!(sources.iter().all(|&(seg, _)| covers(&trims, seg)));
    assert!(rig.shard.segs.ssd_free() > put);
    assert_eq!(rig.req(dput(b"more", b"v", 0)), Response::Ok);
    assert_eq!(rig.req(dget(&key(0))), Response::NotFound);
    assert_eq!(
        rig.req(dget(&key(n - 1))),
        Response::Value(old_value(n - 1))
    );
}

// Every durable segment holds live records only: nothing is left to sweep.
#[test]
fn a_store_full_of_live_data_still_reads_and_deletes() {
    let (mut rig, n) = full_live_store();
    rig.shard.note_index_size();
    assert!(rig.shard.segs.ssd_free_counted() <= rig.shard.segs.reserve_put());
    let next = rig.next_lsn();
    for round in 1..=3 {
        assert_eq!(rig.req(dput(b"more", b"v", 0)), Response::ErrFull);
        assert_eq!(rig.next_lsn(), next, "round {round}");
    }
    assert_eq!(rig.shard.stats().full_ssd, 4);
    assert_eq!(rig.req(dget(&key(0))), Response::Value(old_value(0)));
    assert_eq!(
        rig.req(dget(&key(n - 1))),
        Response::Value(old_value(n - 1))
    );
    // Acceptance 7: DELETE has its own, lower level.
    let delete = rig.shard.segs.reserve_delete();
    assert!(rig.shard.segs.ssd_free_counted() > delete);
    assert_eq!(rig.req(ddel(&key(0))), Response::Ok);
    assert_eq!(rig.next_lsn(), next + 1);
    assert_eq!(rig.req(dget(&key(0))), Response::NotFound);
    // A second store, with nothing dead in it: at its level DELETE is refused.
    let (mut rig, _) = full_live_store();
    rig.shard.note_index_size();
    let next = rig.next_lsn();
    rig.leave_free(rig.shard.segs.reserve_delete());
    assert_eq!(rig.req(ddel(&key(1))), Response::ErrFull);
    assert_eq!(rig.next_lsn(), next);
    assert_eq!(rig.req(dget(&key(1))), Response::Value(old_value(1)));
}

// ---------------------------------------------------------------------------
// Acceptance 8: the reserve levels of section 7.2
// ---------------------------------------------------------------------------

#[test]
fn each_level_gives_segments_to_the_streams_above_it() {
    const STREAMS: [Stream; 5] = [
        Stream::Ckpt,
        Stream::D1,
        Stream::D2,
        Stream::D0,
        Stream::C(0),
    ];
    let mut rig = D0Rig::new();
    rig.shard.note_index_size();
    let segs = &rig.shard.segs;
    let levels = [
        (segs.reserve_ckpt(), 1),
        (segs.reserve_clean(), 3),
        (segs.reserve_delete(), 4),
        (segs.reserve_put(), 4),
        (segs.reserve_cache(), 4),
        (segs.low_water(), 5),
    ];
    assert!(levels.windows(2).all(|w| w[0].0 < w[1].0), "{levels:?}");
    for (level, served) in levels {
        // At the level, and one above it, where the next row begins.
        for free in [level, level + 1] {
            let mut rig = D0Rig::new();
            rig.shard.note_index_size();
            rig.leave_free(free);
            let got: BTreeSet<usize> = (0..STREAMS.len())
                .filter(|&i| {
                    let taken = rig.shard.segs.reserve_ssd(STREAMS[i]);
                    taken
                        .inspect(|&s| rig.shard.segs.cancel_reserved(s))
                        .is_some()
                })
                .collect();
            let segs = &rig.shard.segs;
            let above = |reserve: u32| usize::from(free > reserve);
            let want = 1
                + 2 * above(segs.reserve_ckpt())
                + above(segs.reserve_clean())
                + above(segs.reserve_cache());
            assert_eq!(got, (0..want).collect(), "{free} free");
            if free == level {
                assert_eq!(got.len(), served, "{free} free");
            }
        }
    }
}

// Which durable commands run at each level.
#[test]
fn each_level_refuses_the_commands_below_it() {
    let mut probe = D0Rig::new();
    probe.shard.note_index_size();
    let segs = &probe.shard.segs;
    let (delete, put) = (segs.reserve_delete(), segs.reserve_put());
    let cases: [(u32, bool, Op); 4] = [
        (delete, false, ddel(b"a")),
        (delete + 1, true, ddel(b"a")),
        (put, false, dput(b"a", b"two", 0)),
        (put + 1, true, dput(b"a", b"two", 0)),
    ];
    for (free, runs, op) in cases {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(b"a", b"one", 0)), Response::Ok);
        rig.leave_free(free);
        let want = if runs {
            Response::Ok
        } else {
            Response::ErrFull
        };
        assert_eq!(rig.req(op), want, "{free} free");
    }
}

// The last row: at `LOW_WATER` the cleaner starts, one segment above it does not.
#[test]
fn reclaiming_runs_from_low_water() {
    let l = levels();
    for (above, runs) in [(0, true), (1, false)] {
        let mut rig = D0Rig::new();
        let seg = sealed_d1(&mut rig);
        rig.leave_free(l.put + l.margin + above);
        assert_eq!(rig.shard.cleaner_select(), runs.then_some(seg));
    }
}

// ---------------------------------------------------------------------------
// Findings of the review of T-7.4
// ---------------------------------------------------------------------------

// F1: a D0 segment swept from the image in RAM gives the image up, and the next
// checkpoint returns it.
#[test]
fn a_segment_swept_from_its_image_is_returned() {
    let mut rig2 = {
        // The same store, with the segment still in RAM.
        let mut c = cfg(crate::consts::RAM_SEGS_MIN_SSD);
        c.nbuckets = 64;
        D0Rig::with(c, 64)
    };
    rig2.unchecked = true;
    let mut n = 0;
    while rig2.shard.new_area.is_empty() {
        assert_eq!(rig2.req(dput(&key(n), &old_value(n), 0)), Response::Ok);
        n += 1;
    }
    let held = rig2.shard.new_area.ids()[0];
    for i in 1..n {
        assert_eq!(rig2.req(dput(&key(i), b"new", 0)), Response::Ok);
    }
    checkpoint(&mut rig2);
    assert!(rig2.shard.segs.meta(held).expect("in use").image.is_some());
    rig2.unchecked = false;
    let low_water = rig2.shard.segs.low_water();
    rig2.leave_free(low_water);
    for _ in 0..64 {
        rig2.tick();
        rig2.settle();
    }
    assert!(rig2.shard.stats().clean_segs > 0);
    checkpoint(&mut rig2);
    assert_eq!(state(&rig2, held), None);
    rig2.check();
}

// F2: the open segment is full when the checkpoint is taken, so the replay
// starts in the reserved one, and a segment before the open one is returned.
#[test]
fn a_full_open_segment_lies_before_the_replay_point() {
    let (mut rig, seg, mut want) = swept_first_segment(0, 64);
    let open = rig
        .shard
        .d0
        .as_ref()
        .and_then(|d0| d0.open_seg())
        .expect("open");
    let mut i = 0;
    loop {
        let fill = rig.shard.segs.meta(open).expect("in use").fill;
        if fill == SEG_SIZE {
            break;
        }
        let value = if SEG_SIZE - fill >= 4 * 4096 {
            vec![1; VAL_MAX]
        } else {
            vec![1; 16]
        };
        let k = format!("tail{i:05}").into_bytes();
        assert_eq!(rig.req(dput(&k, &value, 0)), Response::Ok);
        want.push((k, value));
        i += 1;
    }
    assert_eq!(
        rig.shard.d0.as_ref().and_then(|d0| d0.open_seg()),
        Some(open)
    );
    assert!(rig.shard.segs.mark_pending_free(seg));
    checkpoint(&mut rig);
    assert_eq!(state(&rig, seg), None);
    assert_eq!(
        rig.shard.ckpt_replay,
        rig.shard.d0.as_ref().map(|d0| d0.reserved_seg())
    );
    rig.check();
    rig.crash_and_reopen();
    apply_trims(&mut rig);
    assert_values(&mut rig, &want);
    rig.check();
}

// F3: the replay segment is never `PendingFree`, sealed at `ckpt_lsn` or not.
#[test]
fn a_swept_replay_segment_is_inv_11() {
    let (mut rig, _, _) = swept_first_segment(0, 64);
    checkpoint(&mut rig);
    let replay = rig.shard.ckpt_replay.expect("in effect");
    let meta = rig.shard.segs.meta_mut(replay).expect("in use");
    meta.state = SegState::PendingFree;
    meta.last_lsn = rig.shard.ckpt_lsn;
    let e = rig.shard.check_invariants(&rig.disk).expect_err("swept");
    assert!(e.starts_with("INV-11"), "{e}");
}

// F6: a D0 segment off the chain must still be whole on the disk.
#[test]
fn a_stray_segment_before_the_replay_point_is_inv_11() {
    let (mut rig, seg, _) = swept_first_segment(0, 64);
    checkpoint(&mut rig);
    // As after a return: the chain is followed from the replay segment.
    let replay = rig.shard.ckpt_replay.expect("in effect");
    let first = rig.shard.segs.meta(replay).expect("in use").first_lsn;
    assert_ne!(replay, seg);
    rig.shard.d0_base = (replay, first - 1);
    rig.check();
    let meta = rig.shard.segs.meta_mut(seg).expect("in use");
    let kept = (meta.flushed, meta.durable);
    (meta.flushed, meta.durable) = (0, 0);
    let e = rig
        .shard
        .check_invariants(&rig.disk)
        .expect_err("not whole");
    assert!(e.starts_with("INV-11"), "{e}");
    let meta = rig.shard.segs.meta_mut(seg).expect("in use");
    (meta.flushed, meta.durable) = kept;
    rig.disk.flip(ssd_offset(seg, 0));
    let e = rig
        .shard
        .check_invariants(&rig.disk)
        .expect_err("no header");
    assert!(e.starts_with("INV-11"), "{e}");
}

// F8 (a): the replay segment is never in the returned set.
#[test]
fn the_replay_segment_is_not_returned() {
    let (mut rig, _, _) = swept_first_segment(0, 64);
    checkpoint(&mut rig);
    let replay = rig.shard.ckpt_replay.expect("in effect");
    rig.unchecked = true;
    let meta = rig.shard.segs.meta_mut(replay).expect("in use");
    // By hand: the open replay segment as a swept one.
    (meta.state, meta.image) = (SegState::Sealed, None);
    assert!(rig.shard.segs.mark_pending_free(replay));
    start_ckpt(&mut rig);
    let run = rig.shard.ckpt.run.as_ref().expect("running");
    assert!(!run.returned.contains(&replay));
}

// F8 (d): the segments a running checkpoint holds count as free for a command.
#[test]
fn a_put_during_a_checkpoint_counts_the_segments_it_holds() {
    let mut rig = D0Rig::new();
    assert_eq!(rig.req(dput(b"a", b"one", 0)), Response::Ok);
    rig.shard.note_index_size();
    let put = rig.shard.segs.reserve_put();
    rig.leave_free(put + 1);
    start_ckpt(&mut rig);
    assert_eq!(rig.shard.segs.ssd_free(), put);
    assert_eq!(rig.shard.segs.ssd_free_counted(), put + 1);
    rig.send(dput(b"b", b"two", 0));
    rig.settle();
    let replies = rig.take_replies();
    assert!(replies.iter().any(|r| r.1 == Response::Ok), "{replies:?}");
}

// F5: the levels of section 7.2 for this store, worked out by hand with N = 2.
#[test]
fn the_levels_of_a_small_store_are_those_of_section_7_2() {
    let mut rig = D0Rig::new();
    rig.shard.note_index_size();
    let s = &rig.shard.segs;
    let levels = [
        s.reserve_ckpt(),
        s.reserve_clean(),
        s.reserve_delete(),
        s.reserve_put(),
        s.reserve_cache(),
        s.low_water(),
    ];
    assert_eq!(levels, [6, 10, 12, 14, 18, 30]);
}

// F4: with no reason to start the cleaner has not failed to make progress.
#[test]
fn a_cleaner_with_no_reason_to_start_is_not_stuck() {
    let l = levels();
    let mut rig = space(1, l.put + l.margin + 1);
    rig.shard.ckpt.cleaner_stuck = true;
    assert_eq!(rig.shard.cleaner_select(), None);
    assert!(!rig.shard.ckpt.cleaner_stuck);
}

// Stage 7 review F5: RAM-only cache keys must not push RESERVE_CKPT or
// RESERVE_DELETE above ssd_free on a full store; durable DELETE and cleaner
// allocations must still work.
#[test]
fn f5_ram_only_cache_keys_do_not_block_durable_delete_or_cleaner() {
    let mut c = cfg(crate::consts::RAM_SEGS_MIN_SSD);
    c.nbuckets = 64;
    let mut rig = D0Rig::with(c, 64);
    rig.unchecked = true;

    // Write one durable key, then fill down to RESERVE_PUT so the store is full.
    assert_eq!(rig.req(dput(b"dur0", b"val0", 0)), Response::Ok);
    rig.shard.note_index_size();
    let put_level = rig.shard.segs.reserve_put();
    rig.leave_free(put_level);
    assert_eq!(rig.req(dput(b"dur_full", b"x", 0)), Response::ErrFull);

    // Flood with small RAM-only cache keys (> 150k, enough to raise N from 2
    // to 3+ if unchecked).
    let mut refused = 0u32;
    let mut accepted = 0u32;
    for i in 0..160_000u32 {
        let k = i.to_le_bytes();
        let op = Op::Put {
            class: Class::Cache,
            key: k.to_vec(),
            value: vec![1u8],
            ttl_s: 0,
        };
        rig.send(op);
        let replies = rig.take_replies();
        assert_eq!(replies.len(), 1);
        match replies[0].1 {
            Response::Ok => accepted += 1,
            Response::ErrFull => refused += 1,
            ref other => panic!("unexpected cache put reply: {other:?}"),
        }
    }
    assert!(accepted > 0);
    rig.shard.note_index_size();
    let free = rig.shard.segs.ssd_free_counted();
    assert!(
        rig.shard.segs.reserve_ckpt() < free,
        "RESERVE_CKPT {} must stay below free {}",
        rig.shard.segs.reserve_ckpt(),
        free
    );
    assert!(
        rig.shard.segs.reserve_delete() < free,
        "RESERVE_DELETE {} must stay below free {}",
        rig.shard.segs.reserve_delete(),
        free
    );
    assert!(
        refused > 0,
        "cache writes past reserve boundary should stop growing N"
    );
    // Cleaner can still allocate a D1 segment.
    let d1 = rig.shard.segs.reserve_ssd(Stream::D1);
    assert!(d1.is_some(), "cleaner D1 allocation must succeed");
    rig.shard.segs.cancel_reserved(d1.unwrap());
    // Durable DELETE must still work on the full store.
    assert_eq!(rig.req(ddel(b"dur0")), Response::Ok);
    assert_eq!(rig.req(dget(b"dur0")), Response::NotFound);
}

// Stage 7 review F5 (empty small SSD): flooding RAM-only cache keys before any
// durable writes must still leave reserves below ssd_free so durable PUT,
// durable DELETE, and cleaner allocations all work.
#[test]
fn f5_ram_only_cache_flood_on_empty_small_ssd_keeps_reserves_below_free() {
    let mut c = cfg(crate::consts::RAM_SEGS_MIN_SSD);
    c.nbuckets = 64;
    let mut rig = D0Rig::with(c, 24);
    rig.unchecked = true;

    let mut refused = 0u32;
    for i in 0..450_000u32 {
        let k = i.to_le_bytes();
        let op = Op::Put {
            class: Class::Cache,
            key: k.to_vec(),
            value: vec![1u8],
            ttl_s: 0,
        };
        rig.send(op);
        let replies = rig.take_replies();
        assert_eq!(replies.len(), 1);
        if replies[0].1 == Response::ErrFull {
            refused += 1;
            if refused >= 16 {
                break;
            }
        }
    }
    assert!(refused > 0);
    rig.shard.note_index_size();
    let free = rig.shard.segs.ssd_free_counted();
    assert!(rig.shard.segs.reserve_ckpt() < free);
    assert!(rig.shard.segs.reserve_delete() < free);
    assert!(rig.shard.segs.reserve_put() < free);
    assert_eq!(rig.req(dput(b"dur_after_cache", b"ok", 0)), Response::Ok);
    assert_eq!(rig.req(ddel(b"dur_after_cache")), Response::Ok);
}

// ---------------------------------------------------------------------------
// BUG-7, D-42: a durable write waits for space instead of ERR_FULL
// ---------------------------------------------------------------------------

/// A store at `RESERVE_PUT` whose DELETEs of its two oldest segments are sent
/// and not yet committed, so reclaiming can still make progress. Returns the rig,
/// the keys filled and the keys deleted.
fn full_store_with_deletes_in_flight() -> (D0Rig, u32, u32) {
    let (mut rig, n) = full_live_store();
    let records: u32 = rig
        .shard
        .segs
        .ssd_ids_in_use()
        .into_iter()
        .filter_map(|seg| {
            let m = rig.shard.segs.meta(seg)?;
            (m.stream == Stream::D0 && m.state == SegState::Sealed).then_some(m.rec_total)
        })
        .take(2)
        .sum();
    for i in 0..records {
        rig.send(ddel(&key(i)));
    }
    assert!(rig.take_replies().is_empty());
    (rig, n, records)
}

/// The replies to `ids`, in the order they came.
fn replies_to(rig: &mut D0Rig, ids: &[u32]) -> Vec<(u32, Response)> {
    let mut replies = rig.take_replies();
    replies.retain(|(id, _)| ids.contains(id));
    replies
}

// Kills: never waiting (ERR_FULL at once); a waiting write that takes an LSN or
// appends; a waiting write that nothing wakes (`settle` fails).
#[test]
fn a_put_waits_for_space_and_then_runs() {
    let (mut rig, _, _) = full_store_with_deletes_in_flight();
    let (lsn, refused) = (rig.next_lsn(), rig.shard.stats().full_ssd);
    let id = rig.send(dput(b"more", b"v", 0));
    assert!(rig.take_replies().is_empty());
    assert_eq!(rig.next_lsn(), lsn);
    assert_eq!(rig.shard.stats().space_waits, 1);
    rig.settle();
    assert_eq!(replies_to(&mut rig, &[id]), [(id, Response::Ok)]);
    assert_eq!(rig.shard.stats().full_ssd, refused);
    assert_eq!(rig.req(dget(b"more")), Response::Value(b"v".to_vec()));
}

#[test]
fn a_parked_put_is_refused_when_a_commit_cannot_free_live_data() {
    let (mut rig, _) = full_live_store();
    let missing = rig.send(ddel(b"missing"));
    let next = rig.next_lsn();
    let put = rig.send(dput(b"more", b"v", 0));
    let get = rig.send(dget(b"more"));
    assert!(rig.take_replies().is_empty());
    assert_eq!(rig.shard.stats().space_waits, 1);

    rig.tick_commit();
    assert!(rig.step());
    assert!(rig.step());
    assert_eq!(
        rig.take_replies(),
        [
            (missing, Response::Ok),
            (put, Response::ErrFull),
            (get, Response::NotFound),
        ]
    );
    assert_eq!(rig.next_lsn(), next);
    assert!(rig.shard.wait.is_empty());
}

#[test]
fn a_put_stays_parked_after_commit_while_an_overwrite_is_being_verified() {
    let (mut rig, _) = full_live_store();
    let old = rig
        .shard
        .segs
        .ssd_ids_in_use()
        .into_iter()
        .find(|&seg| {
            rig.shard
                .segs
                .meta(seg)
                .is_some_and(|m| m.stream == Stream::D0 && m.state == SegState::Sealed)
        })
        .expect("oldest D0 segment");
    rig.go_cold(old);
    let delete = rig.send(ddel(&key(0)));
    assert_eq!(rig.reads().len(), 1, "the DELETE must verify the cold key");
    let put = rig.send(dput(b"more", b"v", 0));
    assert!(rig.take_replies().is_empty());

    rig.tick_commit();
    assert!(rig.step_at(1));
    assert!(rig.step_at(1));
    assert!(rig.shard.committing.is_empty());
    assert_eq!(rig.reads().len(), 1);
    assert!(rig.take_replies().is_empty(), "the DELETE can still help");
    let mut out = Vec::new();
    rig.shard.wake_background(rig.now, &mut out);
    assert!(
        out.is_empty(),
        "the pending verification will wake the shard"
    );

    assert!(rig.step());
    rig.settle();
    assert_eq!(
        rig.take_replies(),
        [(delete, Response::Ok), (put, Response::ErrFull)]
    );
}

// Kills: a new PUT overtaking the queue; a command behind a waiting write (GET
// or PUT of the same key) running before it; the followers being dropped.
#[test]
fn waiting_writes_keep_their_order_and_the_order_of_their_keys() {
    let (mut rig, _, _) = full_store_with_deletes_in_flight();
    let ids = [
        rig.send(dput(b"a", b"one", 0)),
        rig.send(dput(b"b", b"one", 0)),
        rig.send(dput(b"a", b"two", 0)),
        rig.send(dget(b"a")),
    ];
    assert!(rig.take_replies().is_empty());
    // `a` again is behind the first PUT of `a`, not a second one in the queue.
    assert_eq!(rig.shard.stats().space_waits, 2);
    rig.settle();
    let got = replies_to(&mut rig, &ids);
    let order: Vec<u32> = got.iter().map(|(id, _)| *id).collect();
    assert_eq!(order, ids);
    assert_eq!(got[3].1, Response::Value(b"two".to_vec()));
    assert!(got[..3].iter().all(|(_, r)| *r == Response::Ok));
    rig.crash_and_reopen();
    assert_eq!(rig.req(dget(b"a")), Response::Value(b"two".to_vec()));
}

// Kills: a wake asked for while only an I/O can bring progress (BUG-5).
#[test]
fn a_waiting_write_asks_for_no_wake_while_only_io_can_help() {
    let (mut rig, _, _) = full_store_with_deletes_in_flight();
    rig.send(dput(b"more", b"v", 0));
    rig.tick();
    assert!(!rig.shard.space_wait_pending());
    let mut out = Vec::new();
    rig.shard.wake_background(rig.now, &mut out);
    assert!(out.is_empty(), "{out:?}");
}

// Kills: a clean shutdown that waits for ever, or that loses the reply.
#[test]
fn shutdown_refuses_the_writes_that_wait() {
    let (mut rig, _, _) = full_store_with_deletes_in_flight();
    let ids = [rig.send(dput(b"more", b"v", 0)), rig.send(dget(b"more"))];
    let lsn = rig.next_lsn();
    rig.event(Event::Shutdown);
    assert_eq!(
        replies_to(&mut rig, &ids),
        [(ids[0], Response::ErrFull), (ids[1], Response::NotFound)]
    );
    assert_eq!(rig.next_lsn(), lsn);
    rig.settle();
    assert_eq!(rig.shard.phase(), Phase::Stopped);
}

// Nothing of a waiting write is durable, so a crash leaves no trace of it.
#[test]
fn a_crash_forgets_the_writes_that_wait() {
    let (mut rig, n, _) = full_store_with_deletes_in_flight();
    rig.send(dput(b"more", b"v", 0));
    assert!(rig.take_replies().is_empty());
    rig.crash_and_reopen();
    assert_eq!(rig.req(dget(b"more")), Response::NotFound);
    assert_eq!(
        rig.req(dget(&key(n - 1))),
        Response::Value(old_value(n - 1))
    );
}

// Kills: a waiting write dropped with its connection, or answered on it.
#[test]
fn a_waiting_write_of_a_closed_connection_still_runs() {
    let (mut rig, _, _) = full_store_with_deletes_in_flight();
    rig.send_on(7, dput(b"more", b"v", 0));
    rig.event(Event::ConnClosed { conn: 7 });
    rig.settle();
    assert!(rig.replies.iter().all(|&(conn, _, _)| conn != 7));
    rig.take_replies();
    assert_eq!(rig.req(dget(b"more")), Response::Value(b"v".to_vec()));
}

// Kills: waiting with no end while checkpoints free nothing.
#[test]
fn checkpoints_that_free_nothing_end_the_wait() {
    let l = levels();
    let mut rig = space(1, l.put);
    rig.unchecked = true;
    let id = rig.send(dput(b"more", b"v", 0));
    assert!(rig.take_replies().is_empty());
    rig.shard.wait.note_ckpt(l.put);
    for _ in 0..SPACE_WAIT_CKPTS_MAX - 1 {
        rig.shard.wait.note_ckpt(l.put);
    }
    rig.event(Event::ConnClosed { conn: 99 });
    assert!(rig.take_replies().is_empty(), "one checkpoint short");
    rig.shard.wait.note_ckpt(l.put);
    rig.event(Event::ConnClosed { conn: 99 });
    assert_eq!(rig.take_replies(), [(id, Response::ErrFull)]);
}

#[test]
fn an_overwrite_does_not_restart_the_space_wait_bound() {
    let l = levels();
    let mut rig = D0Rig::new();
    assert_eq!(rig.req(dput(b"hot", b"old", 0)), Response::Ok);
    pending_d1(&mut rig);
    let overwrite = rig.send(dput(b"hot", b"new", 0));
    rig.leave_free(l.put);
    rig.unchecked = true;
    let next = rig.next_lsn();
    let put = rig.send(dput(b"waiter", b"v", 0));
    assert!(rig.take_replies().is_empty());
    for _ in 0..=SPACE_WAIT_CKPTS_MAX {
        rig.shard.wait.note_ckpt(l.put);
    }

    rig.tick_commit();
    for _ in 0..2 {
        let io = rig.io.pop_front().expect("commit write or sync");
        let event = rig.complete(io);
        rig.event(event);
    }
    assert_eq!(
        rig.take_replies(),
        [(overwrite, Response::Ok), (put, Response::ErrFull)]
    );
    assert_eq!(rig.next_lsn(), next);
}

#[test]
fn row_e_returns_a_pending_segment_for_a_parked_write_before_a_cleaner_attempt() {
    let l = levels();
    let mut rig = D0Rig::new();
    start_ckpt(&mut rig);
    rig.settle();
    assert_eq!(rig.shard.stats().ckpt_count, 1);
    pending_d1(&mut rig);
    rig.leave_free(l.put);
    rig.unchecked = true;
    assert!(!rig.shard.ckpt_space_short());
    let put = rig.send(dput(b"more", b"v", 0));
    assert!(rig.take_replies().is_empty());
    assert!(!rig.shard.ckpt.cleaner_stuck);
    assert!(triggers(&mut rig));
    rig.settle();
    assert_eq!(rig.take_replies(), [(put, Response::Ok)]);
}

// Kills: the first checkpoint starting only when space is tight.
#[test]
fn row_d_starts_at_low_water_when_every_segment_waits_for_its_lsn() {
    let l = levels();
    let low = l.put + l.margin;
    for (free, pending, want) in [(low, 0, true), (low + 1, 0, false), (low, 1, false)] {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(b"a", b"one", 0)), Response::Ok);
        let seg = sealed_d1(&mut rig);
        let lsn = rig.shard.ckpt_lsn + 1;
        rig.shard
            .segs
            .change(seg, |meta| {
                meta.last_lsn = lsn;
                meta.fill = SEG_SIZE;
                (meta.rec_total, meta.rec_live) = (0, 0);
            })
            .expect("in use");
        rig.unchecked = true;
        for _ in 0..pending {
            pending_d1(&mut rig);
        }
        rig.leave_free(free);
        rig.shard.ckpt.cleaner_stuck = true;
        assert_eq!(triggers(&mut rig), want, "{free} free, {pending} pending");
    }
}

// Kills: SPACE_WAIT_MAX counting only distinct lock keys, letting hot-key
// followers grow parked memory without bound.
#[test]
fn space_wait_max_bounds_queued_writes_on_a_single_key() {
    let l = levels();
    let mut rig = space(1, l.put);
    rig.unchecked = true;
    for _ in 0..SPACE_WAIT_MAX {
        rig.send(dput(b"hot", b"v", 0));
    }
    assert!(rig.take_replies().is_empty());
    assert!(rig.shard.wait.is_full());
    let over_same = rig.send(dput(b"hot", b"over", 0));
    let over_other = rig.send(dput(b"other", b"over", 0));
    assert_eq!(
        rig.take_replies(),
        [
            (over_same, Response::ErrFull),
            (over_other, Response::ErrFull),
        ]
    );
    assert_eq!(rig.shard.stats().full_ssd, 2);
    // GET carries no value and may never return ERR_FULL (INV-23).
    let get = rig.send(dget(b"hot"));
    assert!(rig.take_replies().is_empty());
    rig.event(Event::Shutdown);
    assert_eq!(replies_to(&mut rig, &[get]), [(get, Response::NotFound)]);
}

#[test]
fn moving_lock_followers_to_space_wait_preserves_the_bound() {
    let l = levels();
    let mut rig = D0Rig::new();
    pending_d1(&mut rig);
    let holding = rig.send(dput(b"hot", b"first", 0));
    rig.leave_free(l.put);
    rig.unchecked = true;
    for _ in 0..SPACE_WAIT_MAX {
        rig.send(dput(b"hot", b"follower", 0));
    }
    let overflow = rig.send(dput(b"hot", b"over", 0));
    assert!(rig.take_replies().is_empty());

    rig.tick_commit();
    for _ in 0..2 {
        let io = rig.io.pop_front().expect("commit write or sync");
        let event = rig.complete(io);
        rig.event(event);
    }
    assert_eq!(
        rig.take_replies(),
        [(holding, Response::Ok), (overflow, Response::ErrFull)]
    );
    assert!(rig.shard.wait.is_full());
}

// Kills: shutdown unconditionally refusing the parked head even when space is
// already above its reserve, while admitting follower writes behind it.
#[test]
fn shutdown_admits_parked_head_when_space_already_opened() {
    let l = levels();
    let mut rig = D0Rig::new();
    assert_eq!(rig.req(dput(b"seed", b"v", 0)), Response::Ok);
    let pending = pending_d1(&mut rig);
    rig.leave_free(l.put);
    rig.unchecked = true;
    let first = rig.send(dput(b"k", b"v1", 0));
    let second = rig.send(dput(b"k", b"v2", 0));
    assert!(rig.take_replies().is_empty());
    // Simulates step 3 freeing a segment before the next WakeAt tick.
    assert!(rig.shard.segs.free_pending(pending));
    rig.event(Event::Shutdown);
    rig.settle();
    assert_eq!(
        replies_to(&mut rig, &[first, second]),
        [(first, Response::Ok), (second, Response::Ok)]
    );
    assert_eq!(rig.shard.stats().full_ssd, 0);
    assert_eq!(rig.shard.phase(), Phase::Stopped);
}

// Kills: Row e starting a full checkpoint after step 3 already freed space or
// while cache eviction is ready to free a segment without a checkpoint.
#[test]
fn row_e_defers_while_cache_reclaim_can_free_space_or_head_has_room() {
    let l = levels();
    let mut rig = D0Rig::new();
    start_ckpt(&mut rig);
    rig.settle();
    let p1 = pending_d1(&mut rig);
    let _p2 = pending_d1(&mut rig);
    rig.leave_free(l.put);
    rig.unchecked = true;
    let put = rig.send(dput(b"more", b"v", 0));
    assert!(rig.take_replies().is_empty());
    assert!(rig.shard.segs.free_pending(p1));
    assert!(!triggers(&mut rig), "head already has space above reserve");
    rig.settle();
    assert_eq!(rig.take_replies(), [(put, Response::Ok)]);

    let mut rig = D0Rig::new();
    let spec = RecordSpec {
        lsn: 0,
        epoch: EPOCH,
        expire_at: 0,
        class: Class::Cache,
        tombstone: false,
        home: None,
        key: b"ck",
        value: b"cv",
    };
    let mut out = Vec::new();
    rig.shard
        .append_cache(7, &spec, rig.now, &mut out)
        .expect("cache segment");
    rig.shard.flush_cache_seg(7, false, &mut out);
    rig.take_actions(out);
    rig.settle();
    pending_d1(&mut rig);
    rig.leave_free(l.put);
    rig.unchecked = true;
    let put = rig.send(dput(b"more", b"v", 0));
    assert!(rig.take_replies().is_empty());
    assert!(!triggers(&mut rig), "cache eviction can free space first");
    // Step 3 of the first tick starts the cache eviction read; step 4 must
    // still defer Row e while that read is in flight. Step 5 then sets
    // `cleaner_stuck` at `free <= tight` with `pending == 1`, so Row d
    // (not Row e) triggers one checkpoint during `settle` (section 12.1).
    rig.tick();
    assert_eq!(rig.reads().len(), 1);
    assert!(!running(&rig), "row e defers while cache read is in flight");
    assert!(!rig.shard.wait_needs_ckpt());
    rig.settle();
    assert_eq!(rig.take_replies(), [(put, Response::Ok)]);
    assert_eq!(rig.shard.stats().ckpt_count, 1);
}

// Kills: waits_for_a_checkpoint ignoring a dead sealed ckpt_replay segment.
#[test]
fn dead_replay_segment_triggers_checkpoint_and_unblocks_parked_put() {
    let mut rig = D0Rig::new();
    assert_eq!(rig.req(dput(b"r0", b"v", 0)), Response::Ok);
    let replay = rig
        .shard
        .d0
        .as_ref()
        .and_then(|d0| d0.open_seg())
        .expect("open D0 segment");
    checkpoint(&mut rig);
    assert_eq!(rig.shard.ckpt_replay, Some(replay));

    let mut written = 0u32;
    while rig.shard.segs.meta(replay).map(|m| m.state) != Some(SegState::Sealed) {
        assert_eq!(
            rig.req(dput(&key(written), &old_value(written), 0)),
            Response::Ok
        );
        written += 1;
    }
    assert_eq!(rig.req(ddel(b"r0")), Response::Ok);
    for i in 0..written {
        assert_eq!(rig.req(ddel(&key(i))), Response::Ok);
    }
    assert_eq!(rig.shard.segs.meta(replay).map(|m| m.rec_live), Some(0));

    rig.shard.note_index_size();
    let reserve = rig.shard.segs.reserve_put();
    rig.unchecked = true;
    while rig.shard.segs.ssd_free() > reserve {
        // Keep the fixture segments allocated across checkpoints so only
        // reclaiming the replay segment can give the parked PUT room.
        rig.shard
            .segs
            .reserve_ssd(Stream::D1)
            .expect("fixture space");
    }
    assert!(!rig.shard.cleaner_can_act());
    assert!(rig.shard.ckpt_could_help());

    let count = rig.shard.stats().ckpt_count;
    let put = rig.send(dput(b"after_replay", b"ok", 0));
    assert!(rig.take_replies().is_empty());
    assert!(triggers(&mut rig));
    finish_ckpt(&mut rig);
    assert_eq!(rig.shard.stats().ckpt_count, count + 1);
    assert_ne!(rig.shard.ckpt_replay, Some(replay));
    assert_eq!(rig.shard.segs.ssd_free_counted(), reserve);
    assert!(rig.take_replies().is_empty());

    rig.settle();
    assert_eq!(rig.shard.stats().ckpt_count, count + 2);
    assert_eq!(state(&rig, replay), None);
    assert_eq!(rig.take_replies(), [(put, Response::Ok)]);
    assert_eq!(
        rig.req(dget(b"after_replay")),
        Response::Value(b"ok".to_vec())
    );
}

// Kills: SpaceWait::stalls staying at SPACE_WAIT_CKPTS_MAX after real DELETEs
// remove live durable records.
#[test]
fn a_real_delete_resets_space_wait_stalls() {
    let (mut rig, _) = full_live_store();
    let records: u32 = rig
        .shard
        .segs
        .ssd_ids_in_use()
        .into_iter()
        .filter_map(|seg| {
            let m = rig.shard.segs.meta(seg)?;
            (m.stream == Stream::D0 && m.state == SegState::Sealed).then_some(m.rec_total)
        })
        .take(2)
        .sum();
    rig.send(ddel(&key(0)));
    let put = rig.send(dput(b"more", b"v", 0));
    assert!(rig.take_replies().is_empty());
    let reserve = rig.shard.segs.reserve_put();
    for _ in 0..=SPACE_WAIT_CKPTS_MAX {
        rig.shard.wait.note_ckpt(reserve);
    }
    for i in 1..records {
        rig.send(ddel(&key(i)));
    }
    rig.settle();
    assert_eq!(replies_to(&mut rig, &[put]), [(put, Response::Ok)]);
    assert_eq!(rig.req(dget(b"more")), Response::Value(b"v".to_vec()));
}

// Kills: premature ERR_FULL when the cleaner stalled only on ram_free == 0
// while RAM eviction is actively pending.
#[test]
fn a_put_waits_when_cleaner_stalled_for_ram_and_eviction_is_pending() {
    fn sealed_d0_count(rig: &D0Rig) -> usize {
        rig.shard
            .segs
            .ssd_ids_in_use()
            .into_iter()
            .filter(|&seg| {
                rig.shard
                    .segs
                    .meta(seg)
                    .is_some_and(|m| m.stream == Stream::D0 && m.state == SegState::Sealed)
            })
            .count()
    }

    let mut rig = D0Rig::new();
    let mut n = 0u32;
    let mut first_in_second = None;
    while sealed_d0_count(&rig) < 2 {
        if sealed_d0_count(&rig) == 1 && first_in_second.is_none() {
            first_in_second = Some(n);
        }
        assert_eq!(rig.req(dput(&key(n), &old_value(n), 0)), Response::Ok);
        n += 1;
    }
    let keep_second = first_in_second.expect("second segment started");
    for i in 0..n {
        if i != 0 && i != keep_second {
            assert_eq!(rig.req(ddel(&key(i))), Response::Ok);
        }
    }
    checkpoint(&mut rig);
    rig.shard.note_index_size();
    let reserve = rig.shard.segs.reserve_put();
    rig.leave_free(reserve);
    rig.unchecked = true;

    // Overwrite one cache key without tick() until only the compaction reserve
    // remains. Claim the reserve explicitly to set up the cleaner RAM stall.
    let big = vec![1u8; VAL_MAX];
    while rig.shard.segs.ram_free() > 1 {
        rig.send(Op::Put {
            class: Class::Cache,
            key: b"ramfill".to_vec(),
            value: big.clone(),
            ttl_s: 0,
        });
        assert_eq!(rig.take_replies().last().map(|r| &r.1), Some(&Response::Ok));
    }
    assert!(rig.shard.segs.alloc_ram(Stream::RamNew, rig.now).is_some());
    assert_eq!(rig.shard.segs.ram_free(), 0);
    assert!(rig.shard.eviction_pending());

    // Run clean_tick alone so the cleaner stalls on ram_free == 0.
    for _ in 0..8 {
        if rig.shard.cleaner.sweep.as_ref().is_some_and(|s| s.stalled) {
            break;
        }
        let mut out = Vec::new();
        rig.shard.clean_tick(TICK_BUDGET, rig.now, &mut out);
        rig.take_actions(out);
    }
    assert!(rig.shard.cleaner.sweep.as_ref().is_some_and(|s| s.stalled));
    assert!(!rig.shard.cleaner_can_act());

    let put = rig.send(dput(b"after_ram", b"ok", 0));
    assert!(rig.take_replies().is_empty());
    rig.settle();
    assert_eq!(rig.take_replies(), [(put, Response::Ok)]);
}
