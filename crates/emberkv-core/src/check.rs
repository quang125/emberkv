//! Structural checks of a shard (`docs/sim.md` section 6.4).
//!
//! `check_invariants` is the full check and `check_quick` the light one; both
//! read the RAM images directly and share their walk, and differ only in what
//! they read of each record. Checks:
//!
//! - INV-7: every slot points at a valid record, in a segment that is not
//!   `Free` or `Reserved`, whose key hashes to the slot's bucket, tag and group,
//!   and whose `span` is the one of its place. The record of a sealed SSD
//!   segment that has no image is read from the disk (`cold_range`);
//! - INV-8: no two slots point at records of the same (group, key);
//! - INV-9: a hot copy points back to a valid SSD original;
//! - INV-11: along the D0 chain, from `Shard::d0_base` on, LSNs go up by 1 and
//!   epochs never go down, up to the last LSN given out; `durable_lsn < next_lsn`; the segment after the
//!   open one is `Reserved`, and no segment of the chain is free;
//! - INV-15: the RAM segments in use and the images of D0, D1, D2 and C segments, counted
//!   from the segment table, are each in exactly one place (open, closing, being
//!   written, queued, walked or parked), match the counter, and do not exceed
//!   `ram_segs`;
//! - INV-16: every SSD segment in use was allocated above the reserve of its
//!   stream;
//! - INV-17: every record up to `durable_lsn`, and no less than what `durable`
//!   says of each segment, is synced; every record past it has a durable write
//!   still waiting for its reply;
//! - INV-12: no slot and no `home` points into a `PendingFree` segment, which
//!   was old enough to be swept (`check_cleaner.rs`); the durable totals match;
//! - INV-18: the record a durable slot leads to has a synced copy in a segment
//!   not reused (`check_cleaner.rs`); what counts as durable of a D1 or D2
//!   segment is synced;
//! - INV-24: slots remembered by pending operations still belong to their
//!   key lock.
//!
//! Every error string starts with the id of the invariant, as `INV-7: ...`.
//! Whatever structural invariant a later stage adds goes into both checks.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use crate::api::{DiskView, Phase};
use crate::check_cleaner::{self, Originals};
use crate::commit::D0Log;
use crate::consts::{
    BLOCK, KEY_MAX, KEY_MIN, NONE_U32, REC_ALIGN, REC_HDR, SB_SIZE, SEG_HDR, SEG_SIZE, VAL_MAX,
};
use crate::cstream::C_STREAMS;
use crate::dstream::COPY_STREAMS;
use crate::index::Probe;
use crate::io::IoPurpose;
use crate::ops::{key_hash_of, Pending, Verify, WriteDur};
use crate::record::{decode, decode_seg_header, encoded_len, record_len, RecordCrc, RecordRef};
use crate::segtab::{cold_range, decode_cold, ssd_offset, SegMeta, SegState, SegTab};
use crate::shard::Shard;
use crate::superblock::decode_superblock_at;
use crate::types::{span_of, Addr, Class, Lsn, SegId, Slot, Stream};

// ---------------------------------------------------------------------------
// Record header, as `check_quick` reads it (`docs/formats.md` section 6)
// ---------------------------------------------------------------------------

// `record.rs` keeps the layout private and its `decode` computes the CRC over
// the whole record, which the quick check must not do, so the few header
// fields the quick check reads are named here. The test
// `quick_head_agrees_with_encode` ties them to `record::encode`.
const HEAD_TOTAL_LEN: usize = 4;
const HEAD_LSN: usize = 8;
const HEAD_KEY_LEN: usize = 20;
const HEAD_FLAGS: usize = 22;
const HEAD_VER: usize = 23;
const HEAD_VAL_LEN: usize = 24;
const HEAD_EPOCH: usize = 28;
/// Size of the fixed header and of the shortest record: header, one key byte,
/// padding.
const HEAD_MIN: usize = (REC_HDR as usize + KEY_MIN).next_multiple_of(REC_ALIGN as usize);
/// Value of `ver` in every record.
const HEAD_VERSION: u8 = 1;
/// `flags` bit 0: durable group.
const FLAG_DURABLE: u8 = 1 << 0;
/// `flags` bit 1: delete record.
const FLAG_TOMBSTONE: u8 = 1 << 1;
/// `flags` bit 2: hot copy, whose key follows an 8-byte `home`.
const FLAG_HOT_COPY: u8 = 1 << 2;
/// `flags` bits with a meaning; the rest are reserved.
const FLAGS_KNOWN: u8 = FLAG_DURABLE | FLAG_TOMBSTONE | FLAG_HOT_COPY;
/// Size of the `home` field of a hot copy.
const HOME_LEN: usize = 8;

const _: () = assert!(HEAD_MIN == 40);
const _: () = assert!(HEAD_KEY_LEN + 2 <= HEAD_FLAGS && HEAD_EPOCH + 4 <= HEAD_MIN);

/// What the checks keep of a record: the key is borrowed from the image, or
/// owned when the record was read from the disk.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found<'a> {
    class: Class,
    tombstone: bool,
    key: Cow<'a, [u8]>,
    home: Option<Addr>,
    lsn: Lsn,
    epoch: u32,
    total_len: u32,
}

impl<'a> Found<'a> {
    fn of(rec: &RecordRef<'a>) -> Found<'a> {
        Found {
            class: rec.class,
            tombstone: rec.tombstone,
            key: Cow::Borrowed(rec.key),
            home: rec.home,
            lsn: rec.lsn,
            epoch: rec.epoch,
            total_len: rec.total_len,
        }
    }
}

/// How much of each record a check reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Depth {
    /// Header and key only; no value, no CRC.
    Quick,
    /// The record as `record::decode` checks it, CRC included.
    Full,
}

/// Full structural check.
pub fn check_invariants(shard: &Shard, disk: &dyn DiskView) -> Result<(), String> {
    check(shard, disk, Depth::Full)
}

/// Light check: the same invariants, reading only the header and key of each record.
pub fn check_quick(shard: &Shard, disk: &dyn DiskView) -> Result<(), String> {
    check(shard, disk, Depth::Quick)
}

fn check(shard: &Shard, disk: &dyn DiskView, depth: Depth) -> Result<(), String> {
    if let Some(reason) = shard.urgent_evict_failed.as_deref() {
        return Err(reason.to_string());
    }
    check_pending_slots(shard)?;
    if shard.phase == Phase::Booting {
        // Replay has a partial segment table and index.
        return Ok(());
    }
    if shard.phase == Phase::Ready && !shard.cfg.ram_only {
        check_ready_superblock(shard, disk)?;
    }
    check_ram_budget(shard)?;
    check_reserves(shard)?;
    check_copies_synced(shard, disk)?;
    if let Some(d0) = &shard.d0 {
        check_waiting_writes(shard, d0)?;
        check_install_mark(shard, d0)?;
        check_chain(shard, d0, disk, depth)?;
    }
    check_slots(shard, disk, depth)?;
    check_ram_places(shard)?;
    check_cleaner::check_pending_free(shard)?;
    check_durable_totals(shard)?;
    if depth == Depth::Full {
        shard.segs.check_cleaner_index()?;
    }
    Ok(())
}

/// INV-20: Ready requires a durable dirty superblock for this epoch.
fn check_ready_superblock(shard: &Shard, disk: &dyn DiskView) -> Result<(), String> {
    let is_current = |sb: &crate::superblock::Superblock| !sb.clean && sb.epoch == shard.epoch;
    if !shard.sb.as_ref().is_some_and(is_current) {
        return Err(format!(
            "INV-20: in-memory superblock is missing, clean or from another epoch (Ready epoch {})",
            shard.epoch
        ));
    }
    let len = SB_SIZE as usize;
    let newest = [0, SB_SIZE]
        .into_iter()
        .filter(|&offset| disk.is_stable(offset, len))
        .filter_map(|offset| decode_superblock_at(&disk.read_at(offset, len), offset).ok())
        // On a tie copy A wins, as in `pick_superblock`.
        .reduce(|a, b| if b.sb_seq > a.sb_seq { b } else { a });
    if !newest.as_ref().is_some_and(is_current) {
        return Err(format!(
            "INV-20: newest valid stable superblock is missing, clean or from another epoch (Ready epoch {})",
            shard.epoch
        ));
    }
    Ok(())
}

/// The addresses that a waiting operation has saved, besides those of the
/// verify reads in flight; `None` for one that only queues.
pub(crate) fn saved_addrs(pending: &Pending) -> Option<(Probe, Vec<Addr>)> {
    match pending {
        Pending::Queued(_) => None,
        Pending::GetCold { probe, cur, .. } => Some((*probe, vec![*cur])),
        Pending::WriteDur(WriteDur { probe, verify, .. })
        | Pending::Replay { probe, verify, .. } => {
            let saved = match verify {
                Verify::Pending { found, damaged, .. } => {
                    found.iter().chain(damaged).copied().collect()
                }
                Verify::Done { old } => old.iter().copied().collect(),
            };
            Some((*probe, saved))
        }
    }
}

/// INV-24: each saved candidate address, the candidate of each verify read in
/// flight included, is still in the probe of the lock held by its operation.
/// Replay uses the same locks during boot.
pub(crate) fn check_pending_slots(shard: &Shard) -> Result<(), String> {
    if let Some(detail) = shard.lock_violation.get() {
        return Err(detail.clone());
    }
    let holds = |probe: Probe, addr: Addr| {
        let lock = shard.probe_lock(probe);
        let found = shard
            .index
            .candidates(probe)
            .iter()
            .any(|s| s.addr() == addr);
        if shard.locks.is_held(lock) && found {
            Ok(())
        } else {
            Err(format!(
                "INV-24: missing slot at {addr:?} for key lock {lock:#x}"
            ))
        }
    };
    for (probe, saved) in shard.ops.iter().filter_map(saved_addrs) {
        for addr in saved {
            holds(probe, addr)?;
        }
    }
    for purpose in shard.io.iter() {
        if let IoPurpose::VerifyRead { op, addr, .. } = *purpose {
            if let Some((probe, _)) = shard.ops.get(op).and_then(saved_addrs) {
                holds(probe, addr)?;
            }
        }
    }
    Ok(())
}

/// INV-12: the durable-class totals kept by `SegTab` match a full scan over
/// all D0, D1, D2 segments in state `Sealed` with `bad == false`.
fn check_durable_totals(shard: &Shard) -> Result<(), String> {
    let (want_total, want_live) = shard.segs.scan_durable_totals();
    let (got_total, got_live) = shard.segs.durable_totals();
    if (got_total, got_live) != (want_total, want_live) {
        return Err(format!(
            "INV-12: durable totals ({got_total}, {got_live}) do not match scan ({want_total}, {want_live})"
        ));
    }
    Ok(())
}

/// INV-16: every SSD segment in use was taken while the free segments were
/// above the reserve of its stream, and that of a cache stream is at least the
/// lowest `RESERVE_CACHE` this store can have: the level itself moves with the
/// index and with the segments in use. An entry rebuilt when the store was opened
/// was allocated in an earlier run and says nothing.
fn check_reserves(shard: &Shard) -> Result<(), String> {
    let level = SegTab::lowest_reserve_cache(shard.index.main_pages());
    for seg in shard.segs.ssd_ids_in_use() {
        let Some(meta) = shard.segs.meta(seg) else {
            continue;
        };
        if meta.free_at_alloc == NONE_U32 {
            continue;
        }
        if meta.free_at_alloc <= meta.reserve_at_alloc {
            return Err(format!(
                "INV-16: segment {} of stream {:?} was allocated with {} free, its reserve is {}",
                seg.0, meta.stream, meta.free_at_alloc, meta.reserve_at_alloc
            ));
        }
        // A stream that took a segment below its own level passes the check
        // above when the lower level was the one recorded.
        if matches!(meta.stream, Stream::C(_)) && meta.reserve_at_alloc < level {
            return Err(format!(
                "INV-16: segment {} of stream {:?} was allocated with a reserve of {}, below {level}",
                seg.0, meta.stream, meta.reserve_at_alloc
            ));
        }
    }
    Ok(())
}

/// The part of INV-17 about replies, and `durable_lsn < next_lsn` of INV-11:
/// the records past `durable_lsn` are exactly the ones whose write has no reply
/// yet, and a write not past it waits only for its verification.
fn check_waiting_writes(shard: &Shard, d0: &D0Log) -> Result<(), String> {
    let purposes = shard.io.purposes();
    let commits = purposes.filter(|&p| p == IoPurpose::CommitSync).count();
    if commits != usize::from(d0.in_flight()) {
        return Err(format!(
            "INV-17: {commits} commits wait for their Sync, the log says {}",
            u8::from(d0.in_flight())
        ));
    }
    let (durable, next) = (d0.durable_lsn(), d0.next_lsn());
    if durable >= next {
        return Err(format!("INV-11: durable_lsn {durable}, next_lsn {next}"));
    }
    let mut waiting = BTreeSet::new();
    for op in shard.ops.iter() {
        let Pending::WriteDur(write) = op else {
            continue;
        };
        if write.lsn > durable {
            waiting.insert(write.lsn);
        } else if !write.committed || matches!(write.verify, Verify::Done { .. }) {
            return Err(format!(
                "INV-17: the write of LSN {} still waits, durable_lsn is {durable}",
                write.lsn
            ));
        }
        if write.committed && write.lsn > durable {
            return Err(format!(
                "INV-17: the write of LSN {} counts as committed, durable_lsn is {durable}",
                write.lsn
            ));
        }
    }
    // Every read that a verification counts is out, and no other one.
    let reads = shard.io.purposes();
    let reads = reads.filter(|p| matches!(p, IoPurpose::VerifyRead { .. }));
    let (reads, counted) = (reads.count(), verify_reads_counted(shard));
    if reads != counted {
        return Err(format!(
            "INV-17: {reads} verification reads in flight, the operations wait for {counted}"
        ));
    }
    if let Some(lost) = (durable + 1..next).find(|lsn| !waiting.contains(lsn)) {
        return Err(format!(
            "INV-17: LSN {lost} is past durable_lsn {durable} and no write waits for it"
        ));
    }
    Ok(())
}

/// INV-11: `ckpt_lsn <= install_mark <= durable_lsn < next_lsn`, plus the
/// consistency of `installed` and `uninstalled` (`architecture.md` section 12.2).
/// Catches a frozen mark (with nothing in flight, `uninstalled` and `installed`
/// must be empty and `install_mark == next_lsn - 1`) and a mark advancing over
/// a gap.
fn check_install_mark(shard: &Shard, d0: &D0Log) -> Result<(), String> {
    let (ckpt, mark, durable, next) = (
        shard.ckpt_lsn,
        shard.install.mark(),
        d0.durable_lsn(),
        d0.next_lsn(),
    );
    if !(ckpt <= mark && mark <= durable && durable < next) {
        return Err(format!(
            "INV-11: ckpt_lsn {ckpt}, install_mark {mark}, durable_lsn {durable}, next_lsn {next}"
        ));
    }
    let installed = shard.install.installed();
    if let Some(&bad) = installed.iter().find(|&&lsn| lsn <= mark || lsn > durable) {
        return Err(format!(
            "INV-11: installed LSN {bad} is outside ({mark}, {durable}]"
        ));
    }
    let uninstalled = shard.install.uninstalled();
    if let Some((&min_lsn, _)) = uninstalled.first_key_value() {
        if min_lsn != mark.saturating_add(1) {
            return Err(format!(
                "INV-11: smallest uninstalled LSN is {min_lsn}, expected {}",
                mark.saturating_add(1)
            ));
        }
    }
    for (&lsn, &addr) in uninstalled {
        if lsn <= mark || lsn >= next || installed.contains(&lsn) {
            return Err(format!(
                "INV-11: uninstalled LSN {lsn} inconsistent with mark {mark}, next {next}"
            ));
        }
        if addr.seg().is_ram_only() {
            return Err(format!(
                "INV-11: uninstalled LSN {lsn} points to RAM segment {}",
                addr.seg().0
            ));
        }
    }
    let mut waiting = BTreeMap::new();
    let mut any_replay = false;
    for op in shard.ops.iter() {
        match op {
            Pending::WriteDur(write) => {
                waiting.insert(write.lsn, write.new_addr);
            }
            Pending::Replay { .. } => any_replay = true,
            Pending::Queued(_) | Pending::GetCold { .. } => {}
        }
    }
    if !any_replay && waiting != *uninstalled {
        return Err(format!(
            "INV-11: uninstalled table has {} entries, waiting durable writes have {}",
            uninstalled.len(),
            waiting.len()
        ));
    }
    if waiting.is_empty() && !any_replay && (!installed.is_empty() || mark != next - 1) {
        return Err(format!(
            "INV-11: frozen install_mark {mark} with nothing in flight (next_lsn {next}, {} installed)",
            installed.len()
        ));
    }
    Ok(())
}

/// Verification reads the waiting operations count as in flight.
fn verify_reads_counted(shard: &Shard) -> usize {
    let waiting = shard.ops.iter().map(|op| match op {
        Pending::WriteDur(WriteDur { verify, .. }) | Pending::Replay { verify, .. } => match verify
        {
            Verify::Pending { waiting, .. } => *waiting as usize,
            Verify::Done { .. } => 0,
        },
        Pending::Queued(_) | Pending::GetCold { .. } => 0,
    });
    waiting.sum()
}

/// INV-11 along the D0 chain from `Shard::d0_base` to the reserved segment,
/// and the part of INV-17 about the disk for every D0 segment.
fn check_chain(shard: &Shard, d0: &D0Log, disk: &dyn DiskView, depth: Depth) -> Result<(), String> {
    let reserved = d0.reserved_seg();
    let mut chain: BTreeSet<SegId> = BTreeSet::new();
    // Once a checkpoint is in effect, D0 segments before its replay segment may
    // have been given back: the chain is whole only from `d0_base` on.
    let in_effect = shard
        .sb
        .as_ref()
        .is_some_and(|sb| sb.ckpt_first_seg.is_some());
    let mut seg = if in_effect {
        shard.d0_base.0
    } else {
        shard.d0_first
    };
    // Last LSN, lower bound on the last epoch, and `chain_seq` of the last segment.
    let (base, base_lsn) = shard.d0_base;
    let mut last: Option<(Lsn, u32)> = None;
    let mut chain_seq: Option<u64> = None;
    let mut from_replay = false;
    while seg != reserved {
        let fail = |why: String| format!("INV-11: D0 segment {}: {why}", seg.0);
        if !chain.insert(seg) {
            return Err(fail("the chain comes back to it".to_string()));
        }
        let Some(meta) = shard.segs.meta(seg) else {
            return Err(fail("it is in the chain and free".to_string()));
        };
        // A swept segment stays in the chain until it is given back. Only one the
        // checkpoint in effect covers can have been swept (INV-12), and none from
        // its replay segment on (INV-11).
        from_replay |= shard.ckpt_replay == Some(seg);
        let swept =
            !from_replay && meta.state == SegState::PendingFree && meta.last_lsn <= shard.ckpt_lsn;
        let want = if d0.open_seg() == Some(seg) {
            SegState::Open
        } else if swept {
            SegState::PendingFree
        } else {
            SegState::Sealed
        };
        if meta.stream != Stream::D0 || meta.state != want {
            return Err(fail(format!(
                "it is {:?} of stream {:?}, not {want:?}",
                meta.state, meta.stream
            )));
        }
        // A sealed segment whose bytes are all durable may have lost its image:
        // then its header comes from the disk and its records are not walked.
        let cold = meta.image.is_none()
            && !shard.cfg.ram_only
            && want != SegState::Open
            && meta.durable >= meta.fill;
        let on_disk;
        let image = match meta.image.as_ref() {
            Some(image) => image.bytes(),
            None if cold => {
                on_disk = disk.read_at(ssd_offset(seg, 0), SEG_HDR as usize);
                &on_disk
            }
            None => return Err(fail("it has no image".to_string())),
        };
        let header = decode_seg_header(image).map_err(|e| fail(format!("header: {e:?}")))?;
        if header.seg_id != seg || chain_seq.is_some_and(|c| header.chain_seq != c + 1) {
            return Err(fail(format!(
                "its header has seg_id {} and chain_seq {}, after {chain_seq:?}",
                header.seg_id.0, header.chain_seq
            )));
        }
        check_synced(seg, meta, disk)?;
        if seg == base {
            last = Some((base_lsn, 0));
        }
        // A torn record left by a crash can look whole to the quick walk, which
        // reads no CRC, and lead it astray: only the full walk can blame.
        let crc = shard.segs.record_crc();
        let walked = if last.is_none() {
            Ok(None)
        } else if cold {
            skip_cold(meta, last, header.epoch)
        } else {
            check_records(meta, image, crc, last, d0.durable_lsn(), depth)
                .or_else(|_| check_records(meta, image, crc, last, d0.durable_lsn(), Depth::Full))
        };
        last = walked.map_err(|(inv, why)| format!("{inv}: D0 segment {}: {why}", seg.0))?;
        chain_seq = Some(header.chain_seq);
        let next = header.next_seg;
        if want == SegState::Open && next != Some(reserved) {
            return Err(fail(format!(
                "it is open and names {next:?} as the next one, the reserved one is {}",
                reserved.0
            )));
        }
        seg = next.ok_or_else(|| fail("it names no next segment".to_string()))?;
    }
    // A checkpoint taken while the open segment is full, with nothing left to
    // install, replays from the reserved one: the open segment is before it.
    let full_before_replay = d0.open_seg().filter(|&s| {
        base == reserved
            && chain.is_empty()
            && shard
                .segs
                .meta(s)
                .is_some_and(|m| m.fill == SEG_SIZE && m.last_lsn <= shard.ckpt_lsn)
    });
    if let Some(open) = d0
        .open_seg()
        .filter(|&s| !chain.contains(&s) && full_before_replay != Some(s))
    {
        return Err(format!(
            "INV-11: the open D0 segment {} is not in the chain",
            open.0
        ));
    }
    if shard.ckpt_lsn > 0 && shard.ckpt_replay.is_none() {
        return Err("INV-11: a checkpoint is in effect with no replay segment".to_string());
    }
    if let Some(replay) = shard
        .ckpt_replay
        .filter(|s| *s != reserved && !chain.contains(s))
    {
        return Err(format!(
            "INV-11: replay segment {} is not in the chain",
            replay.0
        ));
    }
    match shard.segs.meta(reserved) {
        Some(m) if m.state == SegState::Reserved && m.stream == Stream::D0 => {}
        other => {
            return Err(format!(
                "INV-11: the next D0 segment {} is {:?}, not Reserved",
                reserved.0,
                other.map(|m| m.state)
            ))
        }
    }
    if let Some(open) = full_before_replay {
        let header = decode_seg_header(&disk.read_at(ssd_offset(open, 0), SEG_HDR as usize))
            .map_err(|e| format!("INV-11: D0 segment {}: header: {e:?}", open.0))?;
        if header.next_seg != Some(reserved) {
            return Err(format!(
                "INV-11: D0 segment {}: it is open and names {:?} as the next one",
                open.0, header.next_seg
            ));
        }
    }
    if last.is_none() && base != reserved {
        return Err(format!(
            "INV-11: D0 segment {}, where the LSNs start, is not in the chain",
            base.0
        ));
    }
    let end = last.map_or(base_lsn, |(lsn, _)| lsn);
    if end + 1 != d0.next_lsn() {
        return Err(format!(
            "INV-11: the chain ends at LSN {end}, next_lsn is {}",
            d0.next_lsn()
        ));
    }
    let base_seq = shard
        .segs
        .meta(base)
        .filter(|m| m.state != SegState::Reserved)
        .map_or(shard.segs.next_seg_seq(), |m| m.seg_seq);
    for s in shard.segs.ssd_ids_in_use() {
        let Some(meta) = shard.segs.meta(s) else {
            continue;
        };
        if meta.stream != Stream::D0 || s == reserved || chain.contains(&s) {
            continue;
        }
        // Off the chain: only what lies before the replay point.
        let before = in_effect
            && (matches!(meta.state, SegState::Sealed | SegState::PendingFree)
                || full_before_replay == Some(s))
            && meta.seg_seq < base_seq
            && meta.last_lsn <= shard.ckpt_lsn;
        if !before {
            return Err(format!("INV-11: D0 segment {} is not in the chain", s.0));
        }
        check_synced(s, meta, disk)?;
        // Off the chain it is still a whole segment of the log, all on the disk.
        let header = decode_seg_header(&disk.read_at(ssd_offset(s, 0), SEG_HDR as usize));
        if meta.durable < meta.fill || !header.is_ok_and(|h| h.seg_id == s) {
            return Err(format!(
                "INV-11: D0 segment {} is off the chain and not whole on the disk",
                s.0
            ));
        }
    }
    Ok(())
}

/// INV-17: the bytes of a D0 segment that count as durable are synced.
fn check_synced(seg: SegId, meta: &SegMeta, disk: &dyn DiskView) -> Result<(), String> {
    let durable = meta.durable;
    if durable > meta.flushed {
        return Err(format!(
            "INV-17: D0 segment {}: durable {durable} is past flushed {}",
            seg.0, meta.flushed
        ));
    }
    if durable > 0 && !disk.is_stable(ssd_offset(seg, 0), durable as usize) {
        return Err(format!(
            "INV-17: D0 segment {}: its first {durable} bytes are not all synced",
            seg.0
        ));
    }
    Ok(())
}

/// INV-18, the part of the cleaner's copies: what a D1 or D2 segment counts as
/// durable is synced. Step 1 of a checkpoint, and with it the reuse of the
/// originals, relies on `durable`.
fn check_copies_synced(shard: &Shard, disk: &dyn DiskView) -> Result<(), String> {
    for seg in shard.segs.ssd_ids_in_use() {
        let Some(meta) = shard.segs.meta(seg) else {
            continue;
        };
        if !matches!(meta.stream, Stream::D1 | Stream::D2) {
            continue;
        }
        let durable = meta.durable;
        let synced = durable == 0 || disk.is_stable(ssd_offset(seg, 0), durable as usize);
        if durable > meta.flushed || !synced {
            return Err(format!(
                "INV-18: {:?} segment {}: its first {durable} bytes count as durable, {} were \
                 submitted, synced: {synced}",
                meta.stream, seg.0, meta.flushed
            ));
        }
    }
    Ok(())
}

/// The LSNs of a D0 segment with no image, which is not walked: its records
/// are not changed any more, and the ones a slot points at are checked through
/// the slot. Its first LSN follows the last one of the segment before, and it
/// holds as many records as its LSN range says. The epoch lower bound is the
/// larger of the previous bound and the epoch when this segment opened.
#[allow(clippy::type_complexity)]
fn skip_cold(
    meta: &SegMeta,
    last: Option<(Lsn, u32)>,
    header_epoch: u32,
) -> Result<Option<(Lsn, u32)>, (&'static str, String)> {
    if meta.rec_total == 0 {
        return Ok(last);
    }
    let want = last.map_or(1, |(lsn, _)| lsn + 1);
    if meta.first_lsn != want {
        return Err((
            "INV-11",
            format!(
                "its first LSN is {}, the chain is at LSN {want}",
                meta.first_lsn
            ),
        ));
    }
    let count = meta
        .last_lsn
        .checked_sub(meta.first_lsn)
        .and_then(|d| d.checked_add(1));
    if count != Some(u64::from(meta.rec_total)) {
        return Err((
            "INV-11",
            format!(
                "it holds {} records, its LSNs go from {} to {}",
                meta.rec_total, meta.first_lsn, meta.last_lsn
            ),
        ));
    }
    let epoch = last.map_or(header_epoch, |(_, epoch)| epoch.max(header_epoch));
    Ok(Some((meta.last_lsn, epoch)))
}

/// The records of one D0 segment by the replay rule (`docs/formats.md` section
/// 7.6): a record counts when its LSN is the next one and its epoch does not go
/// down; anything else is torn data or padding, and the walk goes on at the next
/// block, or ends when it is at a block start. `last` is the LSN and epoch of the
/// last record of the chain before this segment; returns it after this one. The
/// walk must reach the LSN the segment table has, and every record up to
/// `durable_lsn` must lie in the durable part. An error is an id and a text.
#[allow(clippy::type_complexity)]
fn check_records(
    meta: &SegMeta,
    image: &[u8],
    crc: &RecordCrc,
    mut last: Option<(Lsn, u32)>,
    durable_lsn: Lsn,
    depth: Depth,
) -> Result<Option<(Lsn, u32)>, (&'static str, String)> {
    let mut at = SEG_HDR;
    while at < meta.fill {
        let (want, epoch) = last.map_or((1, 0), |(lsn, epoch)| (lsn + 1, epoch));
        let found = match depth {
            Depth::Quick => read_head(image, at, meta.fill).ok(),
            Depth::Full => image
                .get(at as usize..)
                .and_then(|rec| decode(rec, meta.fill - at, crc).ok())
                .map(|rec| Found::of(&rec)),
        };
        match found {
            Some(rec) if rec.class == Class::Durable && rec.lsn == want && rec.epoch >= epoch => {
                at += rec.total_len;
                if rec.lsn <= durable_lsn && at > meta.durable {
                    return Err((
                        "INV-17",
                        format!(
                            "the record of LSN {} ends at {at}, durable is {}",
                            rec.lsn, meta.durable
                        ),
                    ));
                }
                last = Some((rec.lsn, rec.epoch));
            }
            _ if at.is_multiple_of(BLOCK) => break,
            _ => at = at.next_multiple_of(BLOCK),
        }
    }
    let reached = last.map_or(0, |(lsn, _)| lsn);
    // A segment opened and still without a record has `last_lsn` 0.
    if meta.last_lsn != 0 && reached != meta.last_lsn {
        return Err((
            "INV-11",
            format!(
                "its records end at LSN {reached}, the table says {}",
                meta.last_lsn
            ),
        ));
    }
    Ok(last)
}

/// INV-15, counted as `docs/architecture.md` section 8.1 says: the RAM
/// segments really in use are the RAM entries of the segment table and the
/// images of SSD segments (CKPT excepted), and each one is in exactly one place
/// (the open `RAM_NEW`, `RAM_HOT`, D0, D1, D2 or C segments, the D0 segments closing,
/// the closed D1, D2 and C segments being written, a queue of sealed segments, the segment eviction is
/// walking, or a parked one). Their
/// number is the counter `ram_used` and is at most `ram_segs`. An id in a
/// queue whose segment is free (freed twice), a segment in two places, and a
/// segment in use that is nowhere (leaked) are errors.
fn check_ram_budget(shard: &Shard) -> Result<(), String> {
    let ram_segs = shard.cfg.ram_segs;
    let counter = shard.segs.ram_used();
    if counter > ram_segs {
        return Err(format!(
            "INV-15: {counter} RAM segments in use, ram_segs is {ram_segs}"
        ));
    }
    let mut in_use = shard.segs.ram_ids_in_use();
    in_use.extend(shard.segs.ssd_ids_in_use().into_iter().filter(|&s| {
        let meta = shard.segs.meta(s);
        meta.is_some_and(|m| m.image.is_some() && m.stream != Stream::Ckpt)
    }));
    let real = u32::try_from(in_use.len()).unwrap_or(u32::MAX);
    if real > ram_segs {
        return Err(format!(
            "INV-15: {real} RAM segments in use, ram_segs is {ram_segs}"
        ));
    }
    if real != counter {
        return Err(format!(
            "INV-15: {real} RAM segments in the table, the counter says {counter}"
        ));
    }

    let places = ram_places(shard);
    let mut seen: BTreeMap<SegId, &'static str> = BTreeMap::new();
    for &(seg, what, _) in &places {
        if let Some(prev) = seen.insert(seg, what) {
            return Err(format!(
                "INV-15: segment {:#x} is in two places: {prev} and {what}",
                seg.0
            ));
        }
        match shard.segs.meta(seg) {
            None => {
                return Err(format!(
                    "INV-15: {what} holds segment {:#x}, which is free",
                    seg.0
                ))
            }
            Some(meta) if meta.image.is_none() => {
                return Err(format!(
                    "INV-15: {what} holds segment {:#x}, which has no image",
                    seg.0
                ))
            }
            Some(_) => {}
        }
    }
    if let Some(&leak) = in_use.iter().find(|s| !seen.contains_key(s)) {
        return Err(format!(
            "INV-15: segment {:#x} is in use but is in no queue and is not open, walked or parked",
            leak.0
        ));
    }
    Ok(())
}

/// What a segment in a place must be: its state, and one of these streams.
type Want = (SegState, &'static [Stream]);

/// Every place that holds the id of a segment with an image in RAM: the open
/// segments, the D0 segments closing, the C segments being written, the queues of
/// sealed segments, the segment eviction is walking and the parked ones. A
/// closed C segment has no image. The open segments are `Open`,
/// everything else `Sealed`; the new area holds `RAM_NEW` segments and D0 ones,
/// the hot area `RAM_HOT` ones.
fn ram_places(shard: &Shard) -> Vec<(SegId, &'static str, Want)> {
    const EVICTED: Want = (
        SegState::Sealed,
        &[Stream::RamNew, Stream::RamHot, Stream::D0],
    );
    let mut v: Vec<(SegId, &'static str, Want)> = Vec::new();
    if let Some(seg) = shard.open_new {
        v.push((
            seg,
            "the open RAM_NEW segment",
            (SegState::Open, &[Stream::RamNew]),
        ));
    }
    if let Some(seg) = shard.d0.as_ref().and_then(|d0| d0.open_seg()) {
        v.push((seg, "the open D0 segment", (SegState::Open, &[Stream::D0])));
    }
    for &seg in &shard.d0_closing {
        v.push((
            seg,
            "the D0 segments closing",
            (SegState::Sealed, &[Stream::D0]),
        ));
    }
    if let Some(seg) = shard.open_hot {
        v.push((
            seg,
            "the open RAM_HOT segment",
            (SegState::Open, &[Stream::RamHot]),
        ));
    }
    for seg in shard.new_area.ids() {
        v.push((
            seg,
            "the new area",
            (SegState::Sealed, &[Stream::RamNew, Stream::D0]),
        ));
    }
    for seg in shard.hot_area.ids() {
        v.push((seg, "the hot area", (SegState::Sealed, &[Stream::RamHot])));
    }
    if let Some(cursor) = shard.evict.cursor.as_ref() {
        v.push((cursor.seg, "the eviction cursor", EVICTED));
    }
    for parked in &shard.evict.parked {
        v.push((parked.seg, "the parked segments", EVICTED));
    }
    const C_OPEN: [Want; C_STREAMS] = [
        (SegState::Open, &[Stream::C(0)]),
        (SegState::Open, &[Stream::C(1)]),
        (SegState::Open, &[Stream::C(2)]),
        (SegState::Open, &[Stream::C(3)]),
        (SegState::Open, &[Stream::C(4)]),
        (SegState::Open, &[Stream::C(5)]),
        (SegState::Open, &[Stream::C(6)]),
        (SegState::Open, &[Stream::C(7)]),
    ];
    for (class, seg) in shard.cstreams.open.iter().enumerate() {
        if let Some(seg) = *seg {
            v.push((seg, "an open C segment", C_OPEN[class]));
        }
    }
    const C_WRITING: Want = (
        SegState::Sealed,
        &[
            Stream::C(0),
            Stream::C(1),
            Stream::C(2),
            Stream::C(3),
            Stream::C(4),
            Stream::C(5),
            Stream::C(6),
            Stream::C(7),
        ],
    );
    for &seg in &shard.cstreams.writing {
        v.push((seg, "the C segments being written", C_WRITING));
    }
    const COPY_OPEN: [Want; COPY_STREAMS.len()] = [
        (SegState::Open, &[Stream::D1]),
        (SegState::Open, &[Stream::D2]),
    ];
    for (&open, want) in shard.copies.open.iter().zip(COPY_OPEN) {
        if let Some(seg) = open {
            v.push((seg, "an open D1 or D2 segment", want));
        }
    }
    // An open one may have a `Write` in flight too.
    for &seg in shard.copies.writing.keys() {
        if !shard.copies.open.contains(&Some(seg)) {
            let want: Want = (SegState::Sealed, &COPY_STREAMS);
            v.push((seg, "the D1 and D2 segments being written", want));
        }
    }
    v
}

/// INV-15, second part: each segment is in a place that fits its state and
/// stream. Runs after the slot checks, so a slot into a segment of the wrong
/// state is reported as INV-7 first.
fn check_ram_places(shard: &Shard) -> Result<(), String> {
    for (seg, what, (state, streams)) in ram_places(shard) {
        let Some(meta) = shard.segs.meta(seg) else {
            continue; // `check_ram_budget` reported it.
        };
        if meta.state != state || !streams.contains(&meta.stream) {
            return Err(format!(
                "INV-15: {what} holds segment {:#x}, which is {:?} of stream {:?}",
                seg.0, meta.state, meta.stream
            ));
        }
    }
    Ok(())
}

/// INV-7 for every slot, INV-8 across them, and INV-18 for the durable ones. Also INV-7:
/// `rec_live` of every cache segment is the number of slots that point into it. Reclaim and
/// eviction rely on it (a segment with `rec_live > 0` is not released by counting).
fn check_slots(shard: &Shard, disk: &dyn DiskView, depth: Depth) -> Result<(), String> {
    let mut slots: Vec<(u32, Slot)> = Vec::new();
    shard
        .index
        .for_each_slot(|bucket, slot| slots.push((bucket, slot)));
    let mut keys: BTreeSet<(u8, Cow<[u8]>)> = BTreeSet::new();
    // Slots per SSD segment, indexed by segment id (a RAM-only id is out of range).
    let mut live = vec![0u32; shard.segs.ssd_segs() as usize];
    let mut originals = Originals::default();
    for (bucket, slot) in slots {
        check_cleaner::check_reference(shard, slot.addr(), || describe(bucket, slot))?;
        let found = check_slot(shard, disk, depth, bucket, slot)?;
        if let Some(n) = live.get_mut(slot.addr().seg().0 as usize) {
            *n += 1;
        }
        if !keys.insert((found.class.code(), found.key.clone())) {
            return Err(format!(
                "INV-8: two slots point at records of {:?} key {} (one is {})",
                found.class,
                show(&found.key),
                describe(bucket, slot)
            ));
        }
        if found.class == Class::Durable {
            if let Some(home) = found.home {
                check_cleaner::check_reference(shard, home, || describe(bucket, slot))?;
            }
            check_durable_slot(shard, disk, depth, (bucket, slot), &found, &mut originals)?;
        }
    }
    originals.find(shard, disk)?;
    check_cache_rec_live(shard, &live)?;
    check_ram_live_bytes(shard)
}

/// INV-7 for bytes (D-43): in a RAM-only shard `live_bytes` of each segment is
/// the sum of the lengths of the records slots point at, and the total of the
/// shard is the sum over the segments.
fn check_ram_live_bytes(shard: &Shard) -> Result<(), String> {
    if !shard.cfg.ram_only {
        if shard.segs.ram_live_bytes() != 0 {
            return Err(format!(
                "INV-7: non-RAM-only shard has ram_live_bytes {}",
                shard.segs.ram_live_bytes()
            ));
        }
        return Ok(());
    }
    let mut sums: BTreeMap<SegId, u64> = BTreeMap::new();
    let mut addrs = Vec::new();
    shard.index.for_each_slot(|_, s| addrs.push(s.addr()));
    for addr in addrs {
        // The header field alone: a damaged value is the other checks' affair.
        let len = shard
            .segs
            .meta(addr.seg())
            .and_then(|m| m.image.as_ref())
            .and_then(|i| record_len(i.bytes().get(addr.offset() as usize..)?));
        *sums.entry(addr.seg()).or_default() += u64::from(len.unwrap_or(0));
    }
    let mut total = 0;
    for seg in shard.segs.ram_ids_in_use() {
        let kept = shard.segs.meta(seg).map_or(0, |m| u64::from(m.live_bytes));
        let sum = sums.get(&seg).copied().unwrap_or(0);
        if kept != sum {
            return Err(format!(
                "INV-7: RAM segment {:#x} has live_bytes {kept} and its records take {sum}",
                seg.0
            ));
        }
        total += kept;
    }
    if total != shard.segs.ram_live_bytes() {
        return Err(format!(
            "INV-7: ram_live_bytes is {}, the segments hold {total}",
            shard.segs.ram_live_bytes()
        ));
    }
    Ok(())
}

/// INV-7: `rec_live` of each cache segment in use equals the slots that point into it.
fn check_cache_rec_live(shard: &Shard, live: &[u32]) -> Result<(), String> {
    for seg in shard.segs.ssd_ids_in_use() {
        let Some(meta) = shard.segs.meta(seg) else {
            continue;
        };
        if !matches!(meta.stream, Stream::C(_)) {
            continue;
        }
        let Some(&slots) = live.get(seg.0 as usize) else {
            return Err(format!(
                "INV-7: segment {:#x} in use is outside the file",
                seg.0
            ));
        };
        if meta.rec_live != slots {
            return Err(format!(
                "INV-7: cache segment {:#x} has rec_live {} and {} slots point into it",
                seg.0, meta.rec_live, slots
            ));
        }
    }
    Ok(())
}

/// INV-9 and INV-18: locate the original of a durable slot, check it, and note
/// it in `originals` when it is not synced there. A home that its segment still
/// holds in RAM is checked there for INV-9: a copy the cleaner just made need
/// not be on the disk yet.
fn check_durable_slot(
    shard: &Shard,
    disk: &dyn DiskView,
    depth: Depth,
    (bucket, slot): (u32, Slot),
    found: &Found<'_>,
    originals: &mut Originals,
) -> Result<(), String> {
    let inv9 = |why: &str| format!("INV-9: {}: {why}", describe(bucket, slot));
    let inv18 = |why: &str| format!("INV-18: {}: {why}", describe(bucket, slot));
    let (addr, total_len) = if let Some(home) = found.home {
        let total_len = found.total_len - HOME_LEN as u32;
        let valid = !home.seg().is_ram_only()
            && shard.segs.meta(home.seg()).is_some_and(|meta| {
                matches!(meta.state, SegState::Open | SegState::Sealed)
                    && home
                        .offset()
                        .checked_add(total_len)
                        .is_some_and(|end| end <= meta.fill)
            });
        if !valid {
            return Err(inv9(
                "its home is outside the records of a live SSD segment",
            ));
        }
        (home, total_len)
    } else {
        if slot.addr().seg().is_ram_only() {
            return Err(inv18("its segment is only in RAM"));
        }
        (slot.addr(), found.total_len)
    };
    let offset = ssd_offset(addr.seg(), addr.offset());

    let same = |other: Found| {
        other.home.is_none()
            && (other.class, &other.key, other.lsn, other.total_len)
                == (found.class, &found.key, found.lsn, total_len)
    };
    let holds = |bytes: &[u8]| match depth {
        Depth::Full => {
            decode(bytes, total_len, shard.segs.record_crc()).is_ok_and(|rec| same(Found::of(&rec)))
        }
        Depth::Quick => head_fields(bytes).is_ok_and(same),
    };
    let len = match depth {
        Depth::Full => total_len as usize,
        Depth::Quick => (REC_HDR as usize + HOME_LEN + found.key.len()).min(total_len as usize),
    };
    let on_disk = holds(&disk.read_at(offset, len));
    if found.home.is_some() {
        let start = addr.offset() as usize;
        let image = shard.segs.meta(addr.seg()).and_then(|m| m.image.as_ref());
        let original = match image {
            Some(image) => image
                .bytes()
                .get(start..start + total_len as usize)
                .is_some_and(holds),
            None => on_disk,
        };
        if !original {
            return Err(inv9(&format!(
                "its home does not hold the record of LSN {}",
                found.lsn
            )));
        }
    }
    if !(on_disk && disk.is_stable(offset, total_len as usize)) {
        originals.want(found.lsn, &found.key, describe(bucket, slot));
    }
    Ok(())
}

/// INV-7 for one slot, found in primary bucket `bucket`. Returns the record it
/// points at.
fn check_slot<'a>(
    shard: &'a Shard,
    disk: &dyn DiskView,
    depth: Depth,
    bucket: u32,
    slot: Slot,
) -> Result<Found<'a>, String> {
    let fail = |why: String| format!("INV-7: {}: {why}", describe(bucket, slot));
    let addr = slot.addr();
    let Some(meta) = shard.segs.meta(addr.seg()) else {
        return Err(fail("its segment is free or unknown".to_string()));
    };
    if matches!(meta.state, SegState::Free | SegState::Reserved) {
        return Err(fail(format!("its segment is {:?}", meta.state)));
    }
    if meta.state == SegState::PendingFree {
        return Err(format!(
            "INV-12: {}: it points into a PendingFree segment",
            describe(bucket, slot)
        ));
    }
    let Some(image) = meta.image.as_ref() else {
        // Only a sealed segment of a shard with a file can have lost its image.
        let cold = !shard.cfg.ram_only && meta.state == SegState::Sealed;
        if !cold || addr.seg().is_ram_only() {
            return Err(fail("its segment has no image".to_string()));
        }
        let found = read_cold(shard, disk, depth, meta, addr, slot.span()).map_err(fail)?;
        return check_found(shard, bucket, slot, found);
    };
    let found = match depth {
        Depth::Quick => read_head(image.bytes(), addr.offset(), meta.fill).map_err(fail)?,
        Depth::Full => match shard.segs.read(addr) {
            Some(Ok(rec)) => {
                if addr
                    .offset()
                    .checked_add(rec.total_len)
                    .is_none_or(|end| end > meta.fill)
                {
                    return Err(fail(format!(
                        "the record ends past the {} bytes appended to its segment",
                        meta.fill
                    )));
                }
                Found::of(&rec)
            }
            Some(Err(e)) => return Err(fail(format!("the record is not valid: {e:?}"))),
            None => return Err(fail("its segment has no image".to_string())),
        },
    };
    check_found(shard, bucket, slot, found)
}

/// The checks of INV-7 on the record `found` that `slot` points at, whatever
/// the place it was read from: its group, the bucket and tag of its key, and
/// the `span` of the slot.
fn check_found<'a>(
    shard: &Shard,
    bucket: u32,
    slot: Slot,
    found: Found<'a>,
) -> Result<Found<'a>, String> {
    let fail = |why: String| format!("INV-7: {}: {why}", describe(bucket, slot));
    if found.tombstone {
        return Err(fail("the record is a delete record".to_string()));
    }
    if found.class != slot.class() {
        return Err(fail(format!("the record is of group {:?}", found.class)));
    }
    let h = key_hash_of(shard.cfg.hash_seed, slot.class(), &found.key);
    let (want_bucket, want_tag) = (h.bucket(shard.cfg.nbuckets), h.tag());
    if (want_bucket, want_tag) != (bucket, slot.tag()) {
        return Err(fail(format!(
            "the key {} hashes to bucket {want_bucket}, tag {want_tag:#06x}",
            show(&found.key)
        )));
    }
    let want_span = span_of(slot.addr().offset(), found.total_len);
    if slot.span() != want_span {
        return Err(fail(format!(
            "its span is {}, a record of {} bytes at that offset needs {want_span}",
            slot.span(),
            found.total_len
        )));
    }
    Ok(found)
}

/// The record at `addr` of a sealed SSD segment that has no image, read from the
/// disk. The full check reads what `cold_range` names and decodes it whole; the
/// quick one reads the header, the `home` and the key. Either way the record
/// must end within the bytes appended to the segment.
fn read_cold(
    shard: &Shard,
    disk: &dyn DiskView,
    depth: Depth,
    meta: &SegMeta,
    addr: Addr,
    span: u8,
) -> Result<Found<'static>, String> {
    let Some(room) = meta.fill.checked_sub(addr.offset()) else {
        return Err(format!(
            "the record starts past the {} bytes appended to its segment",
            meta.fill
        ));
    };
    match depth {
        Depth::Full => {
            let (offset, len) = cold_range(addr, span);
            let bytes = disk.read_at(offset, len as usize);
            let rec = decode_cold(&bytes, addr, shard.segs.record_crc())
                .map_err(|e| format!("the record on the disk is not valid: {e:?}"))?;
            if rec.total_len > room {
                return Err(format!(
                    "the record ends past the {} bytes appended to its segment",
                    meta.fill
                ));
            }
            Ok(Found {
                key: Cow::Owned(rec.key.to_vec()),
                ..Found::of(&rec)
            })
        }
        Depth::Quick => {
            let head = REC_HDR as usize + HOME_LEN + KEY_MAX;
            let bytes = disk.read_at(
                ssd_offset(addr.seg(), addr.offset()),
                head.min(room as usize),
            );
            let found = read_head(&bytes, 0, room)?;
            Ok(Found {
                key: Cow::Owned(found.key.into_owned()),
                ..found
            })
        }
    }
}

/// The header checks of `check_quick` on the record at `offset` of a segment
/// image with `fill` bytes appended: length, `ver`, reserved bits, limits and
/// the length formula. Returns the record.
fn read_head(image: &[u8], offset: u32, fill: u32) -> Result<Found<'_>, String> {
    let start = usize::try_from(offset).map_err(|_| "offset out of range".to_string())?;
    let rest = image.get(start..).unwrap_or_default();
    let Some(hdr) = rest.first_chunk::<HEAD_MIN>() else {
        return Err("the header is outside the image".to_string());
    };
    let total_len = u32_at(hdr, HEAD_TOTAL_LEN);
    let end = offset.checked_add(total_len);
    if end.is_none_or(|end| end > SEG_SIZE.min(fill)) {
        return Err(format!(
            "total_len {total_len} is not a length of a record appended before {fill}"
        ));
    }
    head_fields(rest)
}

/// The checks of `read_head` that need only the bytes of the record itself, of
/// which `rest` holds at least the header and the key.
fn head_fields(rest: &[u8]) -> Result<Found<'_>, String> {
    let Some(hdr) = rest.first_chunk::<HEAD_MIN>() else {
        return Err("the header is cut short".to_string());
    };
    let total_len = u32_at(hdr, HEAD_TOTAL_LEN);
    if !total_len.is_multiple_of(REC_ALIGN) || (total_len as usize) < HEAD_MIN {
        return Err(format!("total_len {total_len} is not a record length"));
    }
    if hdr[HEAD_VER] != HEAD_VERSION {
        return Err(format!("ver is {}", hdr[HEAD_VER]));
    }
    let flags = hdr[HEAD_FLAGS];
    if flags & !FLAGS_KNOWN != 0 {
        return Err(format!("reserved flag bits are set ({flags:#04x})"));
    }
    let hot = flags & FLAG_HOT_COPY != 0;
    let key_len = usize::from(u16_at(hdr, HEAD_KEY_LEN));
    let val_len = usize::try_from(u32_at(hdr, HEAD_VAL_LEN)).unwrap_or(usize::MAX);
    if !(KEY_MIN..=KEY_MAX).contains(&key_len)
        || val_len > VAL_MAX
        || encoded_len(key_len, val_len, hot) != total_len
    {
        return Err(format!(
            "key_len {key_len} and val_len {val_len} do not fit total_len {total_len}"
        ));
    }
    let key_at = REC_HDR as usize + if hot { HOME_LEN } else { 0 };
    let Some(key) = rest.get(key_at..key_at + key_len) else {
        return Err("the key is outside the image".to_string());
    };
    let class = if flags & FLAG_DURABLE != 0 {
        Class::Durable
    } else {
        Class::Cache
    };
    let home = if hot {
        if class != Class::Durable {
            return Err("a cache record has a hot-copy flag".to_string());
        }
        let addr = Addr::from_raw(u64_at(rest, REC_HDR as usize))
            .filter(|addr| !addr.is_none())
            .ok_or_else(|| "invalid home address".to_string())?;
        Some(addr)
    } else {
        None
    };
    Ok(Found {
        class,
        tombstone: flags & FLAG_TOMBSTONE != 0,
        key: Cow::Borrowed(key),
        home,
        lsn: u64_at(hdr, HEAD_LSN),
        epoch: u32_at(hdr, HEAD_EPOCH),
        total_len,
    })
}

/// A slot for an error message.
fn describe(bucket: u32, slot: Slot) -> String {
    format!(
        "slot of bucket {bucket}, tag {:#06x}, group {:?}, address {:#x}",
        slot.tag(),
        slot.class(),
        slot.addr().raw()
    )
}

/// Most key bytes an error message shows.
const SHOWN_KEY_LEN: usize = 24;

/// A key for an error message: its first bytes as text, and its length.
fn show(key: &[u8]) -> String {
    let head = &key[..key.len().min(SHOWN_KEY_LEN)];
    format!("{:?} ({} bytes)", String::from_utf8_lossy(head), key.len())
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from(u32_at(b, at)) | u64::from(u32_at(b, at + 4)) << u32::BITS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Event, Machine, Op, Response};
    use crate::consts::{RAM_SEGS_MIN, RAM_SEG_BASE};
    use crate::ops::probe_of;
    use crate::record::{encode, RecordSpec};
    use crate::segtab::SegImage;
    use crate::shard::testkit::*;
    use crate::types::{Addr, SegId};

    /// Disk view for the checks; stage 2 never reads it.
    struct NoDisk;

    impl DiskView for NoDisk {
        fn read_at(&self, _offset: u64, len: usize) -> Vec<u8> {
            vec![0; len]
        }

        fn is_stable(&self, _offset: u64, _len: usize) -> bool {
            false
        }
    }

    fn full(rig: &Rig) -> Result<(), String> {
        Machine::check_invariants(&rig.shard, &NoDisk)
    }

    fn quick(rig: &Rig) -> Result<(), String> {
        Machine::check_quick(&rig.shard, &NoDisk)
    }

    fn both(rig: &Rig) -> (Result<(), String>, Result<(), String>) {
        (full(rig), quick(rig))
    }

    fn key(i: u32) -> Vec<u8> {
        format!("key-{i}").into_bytes()
    }

    fn value(i: u32, len: usize) -> Vec<u8> {
        (0..len).map(|j| (i as u8).wrapping_add(j as u8)).collect()
    }

    fn probe(key: &[u8]) -> crate::index::Probe {
        probe_of(key_hash_of(SEED, Class::Cache, key), Class::Cache)
    }

    /// The only slot of `key`'s chain whose record holds `key`.
    fn slot_of(rig: &Rig, key: &[u8]) -> Slot {
        let found: Vec<Slot> = rig
            .shard
            .index
            .candidates(probe(key))
            .iter()
            .filter(|s| matches!(rig.shard.segs.read(s.addr()), Some(Ok(r)) if r.key == key))
            .collect();
        assert_eq!(found.len(), 1, "slots of {key:?}");
        found[0]
    }

    /// A rig with `n` keys written.
    fn rig_with(n: u32) -> Rig {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        for i in 0..n {
            assert_eq!(rig.put(&key(i), &value(i, 300), 0), Response::Ok);
        }
        rig
    }

    /// Mutable bytes of the image of `seg`.
    fn image_mut(rig: &mut Rig, seg: SegId) -> &mut [u8] {
        match rig.shard.segs.meta_mut(seg).and_then(|m| m.image.as_mut()) {
            Some(SegImage::Mutable(buf)) => buf.as_mut_slice(),
            other => panic!("no mutable image for {seg:?}: {other:?}"),
        }
    }

    fn starts_with(r: &Result<(), String>, inv: &str) {
        match r {
            Err(e) => assert!(
                e.starts_with(&format!("{inv}: ")),
                "expected {inv}, got {e:?}"
            ),
            Ok(()) => panic!("expected {inv}, got Ok"),
        }
    }

    // Acceptance 6 (all three checks): fine shards pass both checks.
    #[test]
    fn a_sound_shard_passes_both_checks() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(both(&rig), (Ok(()), Ok(())));
        for i in 0..40 {
            assert_eq!(
                rig.put(&key(i), &value(i, 100 + i as usize), 5),
                Response::Ok
            );
        }
        assert_eq!(rig.del(&key(3)), Response::Ok);
        assert_eq!(rig.put(&key(4), b"again", 0), Response::Ok);
        assert_eq!(both(&rig), (Ok(()), Ok(())));
    }

    // Acceptance 6: a slot into a segment with no image.
    #[test]
    fn a_slot_into_a_free_segment_is_inv_7() {
        let mut rig = rig_with(3);
        let free = SegId(RAM_SEG_BASE + RAM_SEGS_MIN - 1);
        assert!(rig.shard.segs.meta(free).is_none());
        let addr = Addr::new(free, 64).expect("address");
        rig.shard
            .index
            .insert(probe(b"ghost"), addr, 0, 0)
            .expect("room");
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(f, q, "the quick check says the same");
    }

    // The same for a segment id that is not a RAM segment at all.
    #[test]
    fn a_slot_into_an_ssd_segment_is_inv_7() {
        let mut rig = rig_with(3);
        let addr = Addr::new(SegId(5), 64).expect("address");
        rig.shard
            .index
            .insert(probe(b"ghost"), addr, 0, 0)
            .expect("room");
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        starts_with(&q, "INV-7");
    }

    // A slot into a segment that is `Reserved`, whatever it holds.
    #[test]
    fn a_slot_into_a_reserved_segment_is_inv_7() {
        let mut rig = rig_with(3);
        let seg = slot_of(&rig, &key(0)).addr().seg();
        rig.shard.segs.meta_mut(seg).expect("segment").state = SegState::Reserved;
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(f, q);
        // Sealed and open segments are fine (a sealed one is in the new area).
        rig.shard.segs.meta_mut(seg).expect("segment").state = SegState::Open;
        assert_eq!(both(&rig), (Ok(()), Ok(())), "Open");
        rig.shard.segs.meta_mut(seg).expect("segment").state = SegState::Sealed;
        assert_eq!(rig.shard.open_new, Some(seg));
        rig.shard.open_new = None;
        rig.shard.new_area.push_back(seg);
        assert_eq!(both(&rig), (Ok(()), Ok(())), "Sealed");
    }

    // A slot past the bytes appended to its segment, where nothing was written.
    #[test]
    fn a_slot_past_the_fill_is_inv_7() {
        let mut rig = rig_with(3);
        let seg = slot_of(&rig, &key(0)).addr().seg();
        let fill = rig.shard.segs.meta(seg).expect("segment").fill;
        let addr = Addr::new(seg, fill).expect("address");
        rig.shard
            .index
            .insert(probe(b"ghost"), addr, 0, 0)
            .expect("room");
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        starts_with(&q, "INV-7");
    }

    // A record that ends past the fill is refused even though it decodes: put
    // a valid record where the open segment has nothing appended.
    #[test]
    fn a_valid_record_past_the_fill_is_inv_7() {
        let mut rig = rig_with(2);
        let seg = slot_of(&rig, &key(0)).addr().seg();
        let fill = rig.shard.segs.meta(seg).expect("segment").fill;
        let spec = RecordSpec {
            lsn: 0,
            epoch: 0,
            expire_at: 0,
            class: Class::Cache,
            tombstone: false,
            home: None,
            key: b"stray",
            value: b"v",
        };
        let crc = rig.shard.segs.record_crc().clone();
        encode(&spec, &crc, &mut image_mut(&mut rig, seg)[fill as usize..]);
        let addr = Addr::new(seg, fill).expect("address");
        rig.shard
            .index
            .insert(probe(b"stray"), addr, 0, 0)
            .expect("room");
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        starts_with(&q, "INV-7");
        // Once the segment says it holds the record, the slot is fine.
        let len = encoded_len(5, 1, false);
        rig.shard.segs.meta_mut(seg).expect("segment").fill = fill + len;
        rig.shard.segs.raise_live_bytes(addr);
        assert_eq!(both(&rig), (Ok(()), Ok(())));
        // D-43: a wrong live byte count is reported.
        rig.shard.segs.raise_live_bytes(addr);
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        starts_with(&q, "INV-7");
    }

    // Acceptance 6: a second slot for one key.
    #[test]
    fn a_second_slot_for_a_key_is_inv_8() {
        let mut rig = rig_with(3);
        let slot = slot_of(&rig, &key(1));
        rig.shard
            .index
            .insert(probe(&key(1)), slot.addr(), 0, 0)
            .expect("room");
        let (f, q) = both(&rig);
        starts_with(&f, "INV-8");
        assert_eq!(f, q);
    }

    // Two slots at two records of one key: the older record is still valid.
    #[test]
    fn two_records_of_one_key_are_inv_8() {
        let mut rig = rig_with(3);
        let old = slot_of(&rig, &key(1)).addr();
        // Append a second record of the key, and a slot for it, leaving the old slot.
        let spec = RecordSpec {
            lsn: 0,
            epoch: 0,
            expire_at: 0,
            class: Class::Cache,
            tombstone: false,
            home: None,
            key: &key(1),
            value: b"newer",
        };
        let seg = old.seg();
        let new = rig.shard.segs.append(seg, &spec).expect("room");
        rig.shard
            .index
            .insert(probe(&key(1)), new, 0, 0)
            .expect("room");
        let (f, q) = both(&rig);
        starts_with(&f, "INV-8");
        assert_eq!(f, q);
    }

    // The same key text in the other group is another key.
    #[test]
    fn the_same_bytes_in_two_groups_are_two_keys() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(&key(0), b"durable", 0)), Response::Ok);
        let cache = Op::Put {
            class: Class::Cache,
            key: key(0),
            value: b"cache".to_vec(),
            ttl_s: 0,
        };
        assert_eq!(rig.req(cache), Response::Ok);
        assert_eq!(rig.shard.index.used_slots(), 2);
        rig.check();
    }

    // A slot whose tag, bucket or group is not the record's.
    #[test]
    fn a_slot_that_does_not_match_its_record_hash_is_inv_7() {
        let rig_and_slot = |tag_delta: u16, hm_delta: u32, class: Class| {
            let mut rig = rig_with(3);
            let slot = slot_of(&rig, &key(2));
            let mut p = probe(&key(2));
            assert!(rig.shard.index.remove(p, slot.addr()));
            p.tag = p.tag.wrapping_add(tag_delta);
            p.hm = p.hm.wrapping_add(hm_delta);
            p.class = class;
            rig.shard.index.insert(p, slot.addr(), 0, 0).expect("room");
            rig
        };
        // Control: the same steps with nothing changed.
        let rig = rig_and_slot(0, 0, Class::Cache);
        assert_eq!(both(&rig), (Ok(()), Ok(())));
        // A tag that is not the key's.
        let rig = rig_and_slot(1, 0, Class::Cache);
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(f, q);
        // A bucket that is not the key's: move `hm` by a whole bucket or more.
        let rig = rig_and_slot(0, u32::MAX / 3, Class::Cache);
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(f, q);
        // A group that is not the record's.
        let rig = rig_and_slot(0, 0, Class::Durable);
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(f, q);
    }

    // A slot at a record of another key with the same tag and bucket would
    // pass the hash test only if the key hashed there; here it does not.
    #[test]
    fn a_slot_moved_to_another_keys_record_is_inv_7() {
        let mut rig = rig_with(4);
        let (a, b) = (slot_of(&rig, &key(0)), slot_of(&rig, &key(1)));
        let p = probe(&key(0));
        assert!(rig.shard.index.replace(p, a.addr(), b.addr(), 0));
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(f, q);
    }

    // Acceptance 6: a flipped bit in a value is seen by the CRC of the full
    // check only.
    #[test]
    fn a_flipped_value_bit_is_inv_7_for_the_full_check_only() {
        let mut rig = rig_with(3);
        let addr = slot_of(&rig, &key(1)).addr();
        let (value_at, _) = {
            let rec = rig.shard.segs.read(addr).expect("image").expect("valid");
            let at = addr.offset() as usize + REC_HDR as usize + rec.key.len();
            (at, rec.value.len())
        };
        image_mut(&mut rig, addr.seg())[value_at + 7] ^= 0x10;
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(q, Ok(()), "the quick check reads no value and no CRC");
        // The same for the CRC field itself.
        let mut rig = rig_with(3);
        let addr = slot_of(&rig, &key(1)).addr();
        image_mut(&mut rig, addr.seg())[addr.offset() as usize] ^= 1;
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(q, Ok(()));
    }

    /// Runs `damage` on the header of the record of `key(1)` and returns both
    /// checks. The segment is taken to be full, so that the room appended to it
    /// does not hide what the header says (`a_slot_past_the_fill_is_inv_7` has that).
    fn after_damage(damage: impl FnOnce(&mut [u8])) -> (Result<(), String>, Result<(), String>) {
        let mut rig = rig_with(3);
        let addr = slot_of(&rig, &key(1)).addr();
        let at = addr.offset() as usize;
        damage(&mut image_mut(&mut rig, addr.seg())[at..at + 64]);
        rig.shard.segs.meta_mut(addr.seg()).expect("segment").fill = SEG_SIZE;
        both(&rig)
    }

    /// A change to the bytes of a record header and its key.
    type Damage = fn(&mut [u8]);

    // The header fields the quick check reads, one by one: each damage is
    // seen by both checks (the full one through `decode` or the key hash).
    #[test]
    fn the_quick_check_reads_every_header_field_it_names() {
        let damages: [(&str, Damage); 9] = [
            ("total_len not a multiple of 8", |h| h[HEAD_TOTAL_LEN] ^= 1),
            ("total_len below the minimum", |h| {
                h[HEAD_TOTAL_LEN..HEAD_TOTAL_LEN + 4].copy_from_slice(&8u32.to_le_bytes());
            }),
            ("total_len too long for its fields", |h| {
                h[HEAD_TOTAL_LEN + 1] ^= 1;
            }),
            ("ver", |h| h[HEAD_VER] = 2),
            ("a reserved flag bit", |h| h[HEAD_FLAGS] |= 1 << 7),
            ("key_len zero", |h| {
                h[HEAD_KEY_LEN..HEAD_KEY_LEN + 2].copy_from_slice(&0u16.to_le_bytes());
            }),
            ("key_len past the limit", |h| {
                h[HEAD_KEY_LEN..HEAD_KEY_LEN + 2]
                    .copy_from_slice(&(KEY_MAX as u16 + 1).to_le_bytes());
            }),
            // `total_len` follows the formula, so only the limit is broken.
            ("val_len past the limit", |h| {
                h[HEAD_VAL_LEN..HEAD_VAL_LEN + 4]
                    .copy_from_slice(&(VAL_MAX as u32 + 1).to_le_bytes());
                let total = encoded_len(5, VAL_MAX + 1, false);
                h[HEAD_TOTAL_LEN..HEAD_TOTAL_LEN + 4].copy_from_slice(&total.to_le_bytes());
            }),
            ("a key byte", |h| h[HEAD_MIN - 8 + 3] ^= 0x01),
        ];
        // The key of `key(1)` is "key-1", at offset 32 of the record.
        assert_eq!(after_damage(|_| {}), (Ok(()), Ok(())));
        for (what, damage) in damages {
            let (f, q) = after_damage(damage);
            starts_with(&f, "INV-7");
            starts_with(&q, "INV-7");
            assert!(f.is_err() && q.is_err(), "{what}");
        }
    }

    // A hot-copy flag changes the formula and the place of the key.
    #[test]
    fn the_quick_check_follows_the_hot_copy_flag() {
        let (f, q) = after_damage(|h| h[HEAD_FLAGS] |= FLAG_HOT_COPY);
        starts_with(&f, "INV-7");
        starts_with(&q, "INV-7");
    }

    // The group bit: a cache record with its durable bit set is another group.
    #[test]
    fn the_quick_check_reads_the_group_bit() {
        let (f, q) = after_damage(|h| h[HEAD_FLAGS] |= FLAG_DURABLE);
        starts_with(&f, "INV-7");
        starts_with(&q, "INV-7");
    }

    // The quick header constants are the ones `record::encode` writes.
    #[test]
    fn quick_head_agrees_with_encode() {
        let mut buf = vec![0u8; 512];
        for (class, lsn, tombstone, home, key, val) in [
            (Class::Cache, 0, false, None, &b"k"[..], &b""[..]),
            (
                Class::Cache,
                0,
                false,
                None,
                &b"a-longer-key"[..],
                &[7u8; 77][..],
            ),
            (Class::Durable, 9, false, None, &b"d"[..], &[1u8; 5][..]),
            (Class::Durable, 9, true, None, &b"tomb"[..], &b""[..]),
            (
                Class::Durable,
                9,
                false,
                Some(Addr::new(SegId(3), 64).expect("address")),
                &b"hot"[..],
                &[2u8; 33][..],
            ),
        ] {
            let spec = RecordSpec {
                lsn,
                epoch: 4,
                expire_at: 100,
                class,
                tombstone,
                home,
                key,
                value: val,
            };
            let total = encode(&spec, &RecordCrc::new(0), &mut buf);
            let fill = 64 + total;
            let mut image = vec![0u8; SEG_SIZE as usize];
            image[64..64 + total as usize].copy_from_slice(&buf[..total as usize]);
            assert_eq!(
                read_head(&image, 64, fill),
                Ok(Found {
                    class,
                    tombstone,
                    key: Cow::Borrowed(key),
                    home,
                    lsn,
                    epoch: 4,
                    total_len: total,
                }),
                "{key:?} {class:?}"
            );
            // Not as far as fill: the record is not one of the segment.
            assert!(read_head(&image, 64, fill - 8).is_err());
        }
    }

    // The room around a record at the edges of the image.
    #[test]
    fn read_head_stays_inside_the_image() {
        let image = vec![0u8; 100];
        assert!(read_head(&image, 90, 100).is_err());
        assert!(read_head(&image, 4_000_000, 100).is_err());
        assert!(read_head(&[], 0, 0).is_err());
        // total_len 0 is no record.
        assert!(read_head(&image, 64, 100).is_err());
    }

    // INV-15.
    #[test]
    fn ram_segments_in_use_over_ram_segs_is_inv_15() {
        let mut rig = rig_with(5);
        let used = rig.shard.segs.ram_used();
        assert!(used >= 1);
        assert_eq!(both(&rig), (Ok(()), Ok(())));
        rig.shard.cfg.ram_segs = used;
        assert_eq!(both(&rig), (Ok(()), Ok(())), "at the limit");
        rig.shard.cfg.ram_segs = used - 1;
        let (f, q) = both(&rig);
        starts_with(&f, "INV-15");
        assert_eq!(f, q);
    }

    /// A rig whose new area holds sealed segments (large PUTs, no eviction yet).
    fn rig_with_queue() -> Rig {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        let mut i = 0;
        while rig.shard.new_area.len() < 3 {
            assert_eq!(rig.put(&key(i), &value(i, 8_000), 0), Response::Ok);
            i += 1;
            assert!(i < 2_000);
        }
        assert_eq!(both(&rig), (Ok(()), Ok(())));
        rig
    }

    fn assert_inv_15(rig: &Rig, part: &str) {
        let (f, q) = both(rig);
        starts_with(&f, "INV-15");
        assert!(f.as_ref().unwrap_err().contains(part), "{f:?}");
        assert_eq!(f, q, "the quick check says the same");
    }

    // Planted bug: `alloc_ram` does not count the segment it hands out. The
    // counter and `ram_segs` agree, the table does not.
    #[test]
    fn a_counter_below_the_segments_in_use_is_inv_15() {
        let mut rig = rig_with_queue();
        rig.shard.segs.skew_ram_used_for_test(-1);
        assert_inv_15(&rig, "the counter says");
    }

    // Planted bug: `free_ram` does not count the segment it returns.
    #[test]
    fn a_counter_above_the_segments_in_use_is_inv_15() {
        let mut rig = rig_with_queue();
        let seg = rig.shard.new_area.pop_front().expect("queued");
        rig.shard.segs.free_ram(seg);
        rig.shard.segs.skew_ram_used_for_test(1);
        assert_inv_15(&rig, "the counter says");
    }

    // Planted bug: the segment eviction took off the queue goes back on it
    // after it was freed, so the queue holds the id of a free segment.
    #[test]
    fn a_freed_segment_left_in_a_queue_is_inv_15() {
        let mut rig = rig_with_queue();
        let seg = rig.shard.new_area.pop_front().expect("queued");
        rig.shard.segs.free_ram(seg);
        rig.shard.new_area.push_back(seg);
        assert_inv_15(&rig, "which is free");
        let mut rig = rig_with_queue();
        let seg = rig.shard.new_area.pop_front().expect("queued");
        rig.shard.segs.free_ram(seg);
        rig.shard.new_area.push_back(seg);
        rig.shard.hot_area.push_back(seg);
        assert!(full(&rig).is_err());
    }

    #[test]
    fn a_segment_in_use_that_is_nowhere_is_inv_15() {
        let mut rig = rig_with_queue();
        let seg = rig.shard.new_area.pop_front().expect("queued");
        assert!(rig.shard.segs.meta(seg).is_some());
        assert_inv_15(&rig, "is in use but is in no queue");
    }

    #[test]
    fn a_segment_in_two_places_is_inv_15() {
        let mut rig = rig_with_queue();
        let seg = rig.shard.new_area.ids()[0];
        rig.shard.new_area.push_back(seg);
        assert_inv_15(&rig, "is in two places");
        let mut rig = rig_with_queue();
        let open = rig.shard.open_new.expect("open");
        rig.shard.new_area.push_back(open);
        assert_inv_15(&rig, "is in two places");
    }

    #[test]
    fn a_queued_segment_of_the_wrong_state_or_stream_is_inv_15() {
        let mut rig = rig_with_queue();
        let seg = rig.shard.new_area.pop_front().expect("queued");
        rig.shard.hot_area.push_back(seg);
        assert_inv_15(&rig, "of stream");
    }

    // INV-15 comes first when everything is wrong, and ids are not mixed up:
    // `INV-1` is not a prefix match for `INV-15`.
    #[test]
    fn errors_start_with_the_exact_id() {
        let mut rig = rig_with(3);
        rig.shard.cfg.ram_segs = 0;
        let e = full(&rig).expect_err("over budget");
        assert!(e.starts_with("INV-15: "), "{e}");
    }

    // A long run with evictions, copies to the hot area and expiry: both
    // checks stay quiet at every step.
    #[test]
    fn both_checks_hold_through_evictions() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        let hot = b"hot".to_vec();
        assert_eq!(rig.put(&hot, b"stays", 0), Response::Ok);
        for i in 0..2_500u32 {
            let len = [8_000, 3_000, 200][(i % 3) as usize];
            let ttl = if i % 5 == 0 { 20 } else { 0 };
            assert_eq!(rig.put(&key(i % 700), &value(i, len), ttl), Response::Ok);
            if i % 7 == 0 {
                assert_eq!(rig.get(&hot), Response::Value(b"stays".to_vec()));
            }
            if i % 10 == 0 {
                assert_eq!(rig.del(&key((i * 3) % 700)), Response::Ok);
            }
            if i % 400 == 399 {
                rig.now = at(rig.now.wall_s + 30);
            }
            if i % 25 == 0 {
                let (f, q) = both(&rig);
                assert_eq!((f, q), (Ok(()), Ok(())), "after PUT {i}");
            }
        }
        // The shard answered through `Machine`, as the simulator does.
        let out = rig.step(Event::Request {
            conn: CONN,
            req_id: 9_999,
            op: Op::Stats,
        });
        assert!(matches!(
            out.first(),
            Some(crate::api::Action::Reply { .. })
        ));
        assert!(rig.shard.stats.ram_drop_cold > 0);
    }
}

/// The checks of T-3.3 catch what they are for: INV-11, 15, 16, 17 and 18.
#[cfg(test)]
mod durable_tests {
    use super::*;
    use crate::api::Response;
    use crate::ops::probe_of;
    use crate::record::{encode, encode_seg_header, RecordSpec};
    use crate::segtab::SegImage;
    use crate::shard::testkit::*;
    use crate::superblock::{encode_superblock, superblock_offset};
    use crate::types::Addr;

    /// Three keys written, one commit each: segment 0 is open.
    fn rig3() -> D0Rig {
        let mut rig = D0Rig::new();
        for key in [b"a", b"b", b"c"] {
            assert_eq!(rig.req(dput(key, b"value", 0)), Response::Ok);
        }
        rig
    }

    /// A rig with two sealed segments, both durable, and an open one.
    fn rig_chain() -> D0Rig {
        let mut rig = D0Rig::new();
        rig.unchecked = true;
        let mut i = 0u32;
        while rig.shard.new_area.len() < 2 {
            for _ in 0..40 {
                rig.send(dput(format!("k{i}").as_bytes(), &[1; 8000], 0));
                i += 1;
            }
            rig.settle();
        }
        rig.replies.clear();
        rig.unchecked = false;
        rig.check();
        rig
    }

    fn image(rig: &mut D0Rig, seg: u32) -> &mut [u8] {
        match rig.shard.segs.meta_mut(SegId(seg)).map(|m| &mut m.image) {
            Some(Some(SegImage::Mutable(buf))) => buf.as_mut_slice(),
            other => panic!("{other:?}"),
        }
    }

    fn meta(rig: &mut D0Rig, seg: u32) -> &mut SegMeta {
        rig.shard.segs.meta_mut(SegId(seg)).expect("in use")
    }

    fn assert_both(rig: &D0Rig, inv: &str) {
        for r in [
            rig.shard.check_invariants(&rig.disk),
            rig.shard.check_quick(&rig.disk),
        ] {
            match r {
                Err(e) => assert!(e.starts_with(&format!("{inv}: ")), "want {inv}: {e}"),
                Ok(()) => panic!("want {inv}, got Ok"),
            }
        }
    }

    #[test]
    fn ready_with_a_clean_or_wrong_epoch_memory_superblock_is_inv_20() {
        let mut rig = D0Rig::new();
        rig.check();
        rig.shard.sb.as_mut().unwrap().clean = true;
        assert_both(&rig, "INV-20");
        let sb = rig.shard.sb.as_mut().unwrap();
        sb.clean = false;
        sb.epoch -= 1;
        assert_both(&rig, "INV-20");
        rig.shard.sb = None;
        assert_both(&rig, "INV-20");
    }

    #[test]
    fn ready_checks_only_the_newest_valid_stable_superblock() {
        let mut rig = D0Rig::new();
        let mut sb = rig.shard.sb.clone().unwrap();
        let mut bytes = [0; SB_SIZE as usize];
        sb.sb_seq -= 1;
        sb.clean = true;
        encode_superblock(&sb, &mut bytes);
        let offset = superblock_offset(sb.sb_seq);
        rig.disk.poke(offset, &bytes);
        rig.check(); // An older clean copy is fine.

        sb.sb_seq += 2;
        encode_superblock(&sb, &mut bytes);
        rig.disk.poke(offset, &bytes);
        assert_both(&rig, "INV-20");

        rig.disk.unsynced.insert(offset / u64::from(BLOCK));
        rig.check(); // A newer unsynced copy is ignored.
        rig.disk.unsynced.clear();
        rig.disk.flip(offset);
        rig.check(); // A newer invalid copy is ignored.

        sb.clean = false;
        sb.epoch -= 1;
        encode_superblock(&sb, &mut bytes);
        rig.disk.poke(offset, &bytes);
        assert_both(&rig, "INV-20");
        rig.disk.unsynced.extend([0, 1]);
        assert_both(&rig, "INV-20");
    }

    #[test]
    fn ready_checks_the_copy_recovery_selects_on_a_sequence_tie() {
        let mut rig = D0Rig::new();
        let mut sb = rig.shard.sb.clone().unwrap();
        let mut dirty = [0; SB_SIZE as usize];
        encode_superblock(&sb, &mut dirty);
        sb.clean = true;
        let mut clean = [0; SB_SIZE as usize];
        encode_superblock(&sb, &mut clean);
        rig.disk.poke(0, &clean);
        rig.disk.poke(SB_SIZE, &dirty);
        assert!(
            crate::superblock::pick_superblock(&clean, &dirty)
                .unwrap()
                .clean
        );
        assert_both(&rig, "INV-20");
    }

    /// Address of the record of `key` in the log.
    fn addr_of(rig: &D0Rig, key: &[u8]) -> Addr {
        let probe = probe_of(key_hash_of(SEED, Class::Durable, key), Class::Durable);
        rig.shard.find_in_ram(probe, key).expect("installed")
    }

    /// Writes the record of `key` again in place, with another LSN and epoch.
    fn restamp(rig: &mut D0Rig, key: &[u8], lsn: Lsn, epoch: u32) {
        let at = addr_of(rig, key).offset() as usize;
        let spec = RecordSpec {
            lsn,
            epoch,
            expire_at: 0,
            class: Class::Durable,
            tombstone: false,
            home: None,
            key,
            value: b"value",
        };
        let crc = rig.shard.segs.record_crc().clone();
        encode(&spec, &crc, &mut image(rig, 0)[at..]);
    }

    #[test]
    fn a_gap_in_the_lsns_or_a_lower_epoch_is_inv_11() {
        let mut rig = rig3();
        restamp(&mut rig, b"b", 2, EPOCH);
        rig.check();
        restamp(&mut rig, b"b", 3, EPOCH);
        assert_both(&rig, "INV-11");
        restamp(&mut rig, b"b", 2, EPOCH - 1);
        assert_both(&rig, "INV-11");
        restamp(&mut rig, b"b", 2, EPOCH + 1);
        assert_both(&rig, "INV-11");
    }

    #[test]
    fn a_skewed_durable_total_is_inv_12() {
        let mut rig = rig_chain();
        rig.shard.check_invariants(&rig.disk).expect("ok");
        rig.shard.segs.skew_durable_totals_for_test(1, 0);
        assert_both(&rig, "INV-12");

        let mut rig = rig_chain();
        rig.shard.segs.skew_durable_totals_for_test(0, 1);
        assert_both(&rig, "INV-12");
    }

    #[test]
    fn a_broken_chain_is_inv_11() {
        // The reserved segment is free, or not Reserved.
        let mut rig = rig3();
        rig.shard.segs.cancel_reserved(SegId(1));
        assert_both(&rig, "INV-11");
        let mut rig = rig3();
        meta(&mut rig, 1).state = SegState::Sealed;
        assert_both(&rig, "INV-11");
        // The open header names another one.
        let mut rig = rig3();
        let mut h = decode_seg_header(image(&mut rig, 0)).expect("header");
        h.next_seg = Some(SegId(2));
        encode_seg_header(&h, image(&mut rig, 0));
        assert_both(&rig, "INV-11");
        // A D0 segment outside the chain.
        let mut rig = rig3();
        rig.shard.segs.reserve_ssd(Stream::D0).expect("room");
        assert_both(&rig, "INV-11");
        // A segment of the chain waiting to be freed.
        let mut rig = rig_chain();
        meta(&mut rig, 1).state = SegState::PendingFree;
        assert_both(&rig, "INV-11");
        // The table and the records disagree about the last LSN.
        let mut rig = rig_chain();
        meta(&mut rig, 0).last_lsn += 1;
        assert_both(&rig, "INV-11");
    }

    // What a crash leaves in the middle of a segment: a record whose header is
    // whole and whose CRC is not. The quick check must not take it for one.
    #[test]
    fn a_torn_record_before_a_block_boundary_is_no_error() {
        let mut rig = rig3();
        let end = addr_of(&rig, b"b").offset() as usize + 48;
        let mut torn = [0u8; 48];
        let spec = RecordSpec {
            lsn: 3,
            epoch: EPOCH,
            expire_at: 0,
            class: Class::Durable,
            tombstone: false,
            home: None,
            key: b"t",
            value: b"torn",
        };
        let len = encode(&spec, rig.shard.segs.record_crc(), &mut torn) as usize;
        torn[len - 5] ^= 1;
        image(&mut rig, 0)[end..end + len].copy_from_slice(&torn[..len]);
        rig.check();
    }

    #[test]
    fn a_segment_taken_at_its_reserve_is_inv_16() {
        let mut rig = rig3();
        let m = meta(&mut rig, 1);
        m.free_at_alloc = m.reserve_at_alloc + 1;
        rig.check();
        let m = meta(&mut rig, 1);
        m.free_at_alloc = m.reserve_at_alloc;
        assert_both(&rig, "INV-16");
    }

    #[test]
    fn records_that_count_as_durable_and_are_not_synced_are_inv_17() {
        let mut rig = rig3();
        // The header block: no slot points into it but through record "a".
        rig.disk
            .unsynced
            .insert(ssd_offset(SegId(0), 0) / u64::from(BLOCK));
        assert_both(&rig, "INV-17");
        let mut rig = rig3();
        meta(&mut rig, 0).durable -= BLOCK;
        assert_both(&rig, "INV-17");
        let mut rig = rig3();
        meta(&mut rig, 0).durable += BLOCK;
        assert_both(&rig, "INV-17");
    }

    #[test]
    fn a_second_commit_in_flight_is_inv_17() {
        let mut rig = rig3();
        rig.shard.io.alloc(IoPurpose::CommitSync);
        assert_both(&rig, "INV-17");
        let mut rig = rig3();
        rig.send(dput(b"d", b"value", 0));
        rig.tick();
        rig.shard.io.alloc(IoPurpose::CommitSync);
        assert_both(&rig, "INV-17");
    }

    // A reply before the `SyncDone` leaves an LSN past `durable_lsn` that no
    // write waits for.
    #[test]
    fn a_write_answered_before_its_sync_is_inv_17() {
        let mut rig = rig3();
        rig.send(dput(b"d", b"value", 0));
        rig.tick();
        rig.step(); // WriteDone.
        rig.check();
        let (_, id) = rig.shard.committing[0];
        let gone = rig.shard.ops.remove(id).expect("waiting");
        assert_both(&rig, "INV-17");
        let id = rig.shard.ops.insert(gone);
        rig.check();
        let Some(Pending::WriteDur(write)) = rig.shard.ops.get_mut(id) else {
            panic!("not a write");
        };
        write.committed = true;
        assert_both(&rig, "INV-17");
    }

    #[test]
    fn a_slot_to_a_record_not_synced_is_inv_18() {
        let mut rig = rig3();
        rig.send(dput(b"d", b"value", 0));
        let (_, id) = rig.shard.committing[0];
        let Some(Pending::WriteDur(write)) = rig.shard.ops.get(id) else {
            panic!("not a write");
        };
        let (probe, addr, span) = (write.probe, write.new_addr, write.span);
        rig.tick();
        rig.shard
            .install(probe, None, Some((addr, span)))
            .expect("room");
        assert_both(&rig, "INV-18");
    }

    #[test]
    fn a_slot_whose_record_is_not_the_one_on_disk_is_inv_18() {
        // Offsets of the LSN and of the key in a record.
        for field in [HEAD_LSN as u64, u64::from(REC_HDR)] {
            let mut rig = rig3();
            let addr = addr_of(&rig, b"b");
            rig.disk.flip(ssd_offset(addr.seg(), addr.offset()) + field);
            assert_both(&rig, "INV-18");
        }
        // The value is read by the full check only.
        let mut rig = rig3();
        let addr = addr_of(&rig, b"b");
        let value = ssd_offset(addr.seg(), addr.offset()) + u64::from(REC_HDR) + 1;
        rig.disk.flip(value);
        let full = rig.shard.check_invariants(&rig.disk);
        assert!(full.is_err_and(|e| e.starts_with("INV-18: ")));
        assert_eq!(rig.shard.check_quick(&rig.disk), Ok(()));
    }

    // INV-15 counts the D0 images: each is in a place and in the counter.
    #[test]
    fn a_d0_image_out_of_place_or_not_counted_is_inv_15() {
        let mut rig = rig_chain();
        assert_eq!(rig.shard.segs.ram_used(), 3);
        rig.shard.segs.skew_ram_used_for_test(-1);
        assert_both(&rig, "INV-15");
        rig.shard.segs.skew_ram_used_for_test(1);
        rig.check();
        let seg = rig.shard.new_area.pop_front().expect("queued");
        assert_both(&rig, "INV-15");
        rig.shard.d0_closing.push_back(seg);
        rig.check();
        rig.shard.new_area.push_back(seg);
        assert_both(&rig, "INV-15");
        rig.shard.d0_closing.clear();
        rig.shard.evict.parked.clear();
        rig.check();
        rig.shard.new_area.push_back(SegId(3)); // The reserved one: no image.
        assert_both(&rig, "INV-15");
    }
}

/// T-4.1: a record that has no image is read from the disk by both checks.
#[cfg(test)]
mod cold_tests {
    use super::*;
    use crate::api::{Machine, Op, Response};
    use crate::ops::probe_of;
    use crate::record::{encode, RecordSpec};
    use crate::segtab::SegImage;
    use crate::shard::testkit::*;
    use crate::types::Addr;

    /// Keys of the rig, with their values; `big` spans three blocks.
    const KEYS: [&[u8]; 3] = [b"a", b"b", b"big"];

    fn value_of(key: &[u8]) -> Vec<u8> {
        match key {
            b"big" => vec![0x42; VAL_MAX],
            _ => b"a value".to_vec(),
        }
    }

    /// The records of `KEYS` are in the first D0 segment, which has no image.
    fn cold_rig() -> D0Rig {
        let mut rig = D0Rig::new();
        rig.unchecked = true;
        for key in KEYS {
            assert_eq!(rig.req(dput(key, &value_of(key), 0)), Response::Ok);
        }
        rig.fill_first_segment();
        rig.go_cold(SegId(0));
        rig.unchecked = false;
        rig.check();
        rig
    }

    fn start_of(addr: Addr) -> u64 {
        ssd_offset(addr.seg(), addr.offset())
    }

    /// The slot of `key`: the one whose record on the disk holds it.
    fn slot_of(rig: &D0Rig, key: &[u8]) -> Slot {
        let probe = probe_of(key_hash_of(SEED, Class::Durable, key), Class::Durable);
        rig.shard
            .index
            .candidates(probe)
            .iter()
            .find(|s| {
                rig.disk
                    .read_at(start_of(s.addr()) + u64::from(REC_HDR), key.len())
                    == key
            })
            .expect("a slot")
    }

    fn assert_both(rig: &D0Rig, inv: &str) {
        for r in [
            rig.shard.check_invariants(&rig.disk),
            rig.shard.check_quick(&rig.disk),
        ] {
            match r {
                Err(e) => assert!(e.starts_with(&format!("{inv}: ")), "want {inv}: {e}"),
                Ok(()) => panic!("want {inv}, got Ok"),
            }
        }
    }

    // INV-24 while a durable PUT verifies the cold record of its key (finding
    // F1 of the stage 7 review).

    /// A durable PUT of `a` that holds the key lock, its verify read in flight:
    /// the request, and the probe and old address of the key.
    fn put_in_verify(rig: &mut D0Rig) -> (u32, Probe, Addr) {
        let probe = probe_of(key_hash_of(SEED, Class::Durable, b"a"), Class::Durable);
        let old = slot_of(rig, b"a").addr();
        let id = rig.send(dput(b"a", b"new value", 0));
        assert_eq!(rig.reads().len(), 1);
        (id, probe, old)
    }

    /// What a cleaner that ignores the lock does to the slot at `old`.
    fn move_slot(rig: &mut D0Rig, probe: Probe, old: Addr) {
        let new = Addr::new(old.seg(), old.offset() + 8).expect("an address");
        rig.shard.move_to_copy(probe, old, new, 64);
    }

    fn assert_inv24(rig: &D0Rig) {
        let found = rig.shard.check_key_locks();
        assert!(
            found.as_ref().is_err_and(|e| e.starts_with("INV-24: ")),
            "{found:?}"
        );
    }

    /// Completes everything in the queue but the reads.
    fn commit_only(rig: &mut D0Rig) {
        rig.tick();
        while let Some(at) = rig.io.iter().position(|io| !matches!(io, Io::Read { .. })) {
            rig.step_at(at);
        }
    }

    fn answer_read(rig: &mut D0Rig) {
        let (_, offset, len) = rig.reads()[0];
        let buf = rig.disk_buf(offset, len);
        let at = rig
            .io
            .iter()
            .position(|io| matches!(io, Io::Read { .. }))
            .expect("a read");
        rig.read_done_at(at, Ok(buf));
    }

    #[test]
    fn a_slot_moved_while_its_verify_read_is_in_flight_is_inv_24() {
        let mut rig = cold_rig();
        let (_, probe, old) = put_in_verify(&mut rig);
        assert_eq!(rig.shard.check_key_locks(), Ok(()));
        assert_eq!(check_pending_slots(&rig.shard), Ok(()));
        move_slot(&mut rig, probe, old);
        assert_inv24(&rig);
        // The full walk sees it on its own, from the read in flight.
        rig.shard.index.clear_departed();
        assert!(check_pending_slots(&rig.shard).is_err_and(|e| e.starts_with("INV-24: ")));
    }

    #[test]
    fn a_stale_address_saved_by_a_verify_read_is_inv_24() {
        let mut rig = cold_rig();
        let (_, probe, old) = put_in_verify(&mut rig);
        move_slot(&mut rig, probe, old);
        rig.unchecked = true;
        // As if the move had gone unseen: saving the address must be caught.
        rig.shard.index.clear_departed();
        answer_read(&mut rig);
        assert_inv24(&rig);
    }

    #[test]
    fn a_stale_address_used_in_the_call_that_ends_the_write_is_inv_24() {
        let mut rig = cold_rig();
        let (id, probe, old) = put_in_verify(&mut rig);
        commit_only(&mut rig);
        assert!(rig.take_replies().is_empty());
        move_slot(&mut rig, probe, old);
        rig.shard.index.clear_departed();
        // Read and install are one call: the operation is gone when it returns.
        rig.unchecked = true;
        answer_read(&mut rig);
        assert_eq!(rig.take_replies(), [(id, Response::Ok)]);
        assert!(rig.shard.ops.is_empty());
        assert_inv24(&rig);
    }

    #[test]
    fn a_slot_that_an_install_or_unlink_does_not_find_is_inv_24() {
        let mut rig = cold_rig();
        let probe = probe_of(key_hash_of(SEED, Class::Durable, b"a"), Class::Durable);
        let old = slot_of(&rig, b"a").addr();
        let gone = Addr::new(old.seg(), old.offset() + 8).expect("an address");
        rig.shard.unlink(probe, gone);
        assert_inv24(&rig);
    }

    #[test]
    fn a_slot_moved_under_a_cold_get_is_inv_24() {
        let mut rig = cold_rig();
        let probe = probe_of(key_hash_of(SEED, Class::Durable, b"a"), Class::Durable);
        let old = slot_of(&rig, b"a").addr();
        rig.send(Op::Get {
            class: Class::Durable,
            key: b"a".to_vec(),
        });
        assert_eq!(rig.shard.check_key_locks(), Ok(()));
        move_slot(&mut rig, probe, old);
        assert_inv24(&rig);
    }

    #[test]
    fn a_sound_shard_with_cold_records_passes_both_checks() {
        let rig = cold_rig();
        assert!(rig
            .shard
            .segs
            .meta(SegId(0))
            .is_some_and(|m| m.image.is_none()));
        assert_eq!(rig.shard.check_invariants(&rig.disk), Ok(()));
        assert_eq!(rig.shard.check_quick(&rig.disk), Ok(()));
        assert_eq!(
            slot_of(&rig, b"big").span(),
            2,
            "the record spans three blocks"
        );
    }

    #[test]
    fn a_cold_record_that_ends_past_fill_is_inv_7() {
        let mut rig = cold_rig();
        let mut last = None;
        rig.shard.index.for_each_slot(|_, slot| {
            if slot.addr().seg() == SegId(0)
                && last.is_none_or(|s: Slot| s.addr().offset() < slot.addr().offset())
            {
                last = Some(slot);
            }
        });
        let last = last.expect("a slot in the cold segment");
        let addr = last.addr();
        let (offset, len) = cold_range(addr, last.span());
        let bytes = rig.disk.read_at(offset, len as usize);
        let record = decode_cold(&bytes, addr, rig.shard.segs.record_crc()).expect("valid record");
        // Only the last record extends past fill. Its bytes and slot span still agree.
        let meta = rig.shard.segs.meta_mut(addr.seg()).expect("cold segment");
        meta.fill = addr.offset() + record.total_len - 1;
        assert_both(&rig, "INV-7");
    }

    #[test]
    fn a_flipped_value_bit_of_a_cold_record_is_inv_7_for_the_full_check_only() {
        let mut rig = cold_rig();
        let addr = slot_of(&rig, b"a").addr();
        rig.disk.flip(start_of(addr) + u64::from(REC_HDR) + 1 + 2);
        assert_eq!(rig.shard.check_quick(&rig.disk), Ok(()));
        let full = rig.shard.check_invariants(&rig.disk);
        assert!(full.is_err_and(|e| e.starts_with("INV-7: ")));
    }

    #[test]
    fn a_changed_key_or_header_of_a_cold_record_is_inv_7_for_both() {
        // The key, a header field, and the length of the record.
        for at in [u64::from(REC_HDR), HEAD_VER as u64, HEAD_KEY_LEN as u64, 4] {
            let mut rig = cold_rig();
            let addr = slot_of(&rig, b"b").addr();
            rig.disk.flip(start_of(addr) + at);
            assert_both(&rig, "INV-7");
        }
    }

    #[test]
    fn a_cold_slot_whose_group_or_hash_is_wrong_is_inv_7() {
        let mut rig = cold_rig();
        let slot = slot_of(&rig, b"a");
        // The slot of "a" under the tag of another key.
        let other = key_hash_of(SEED, Class::Durable, b"b").tag();
        assert_ne!(other, slot.tag());
        let probe = probe_of(key_hash_of(SEED, Class::Durable, b"a"), Class::Durable);
        assert!(rig.shard.index.remove(probe, slot.addr()));
        let wrong = Probe {
            tag: other,
            ..probe
        };
        rig.shard
            .index
            .insert(wrong, slot.addr(), slot.span(), 0)
            .expect("room");
        assert_both(&rig, "INV-7");
    }

    #[test]
    fn a_span_that_is_not_the_one_of_the_record_is_inv_7() {
        for key in [b"a".as_slice(), b"big"] {
            for off_by in [-1i8, 1] {
                let mut rig = cold_rig();
                let slot = slot_of(&rig, key);
                let span = slot.span().checked_add_signed(off_by);
                let Some(span) = span.filter(|&s| s <= 3) else {
                    continue;
                };
                let probe = probe_of(key_hash_of(SEED, Class::Durable, key), Class::Durable);
                assert!(rig
                    .shard
                    .index
                    .replace(probe, slot.addr(), slot.addr(), span));
                assert_both(&rig, "INV-7");
            }
        }
    }

    // The same rule for a record that has an image.
    #[test]
    fn a_wrong_span_of_a_record_in_ram_is_inv_7() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(b"k", &[7u8; 5000], 0)), Response::Ok);
        let probe = probe_of(key_hash_of(SEED, Class::Durable, b"k"), Class::Durable);
        let slot = rig
            .shard
            .index
            .candidates(probe)
            .iter()
            .next()
            .expect("a slot");
        assert_eq!(slot.span(), 1);
        assert!(rig.shard.index.replace(probe, slot.addr(), slot.addr(), 0));
        assert_both(&rig, "INV-7");
    }

    // A record that has no image is read only where it can be: a sealed
    // segment of a shard with a file.
    #[test]
    fn a_slot_into_a_segment_with_no_image_is_inv_7_unless_it_is_sealed_with_a_file() {
        let mut rig = cold_rig();
        let slot = slot_of(&rig, b"a");
        let bucket = key_hash_of(SEED, Class::Durable, b"a").bucket(rig.shard.cfg.nbuckets);
        for depth in [Depth::Full, Depth::Quick] {
            let check = |rig: &D0Rig| {
                check_slot(&rig.shard, &rig.disk, depth, bucket, slot).map(|f| f.total_len)
            };
            let no_image = |r: Result<u32, String>| {
                r.is_err_and(|e| e.starts_with("INV-7: ") && e.contains("has no image"))
            };
            assert!(
                check(&rig).is_ok(),
                "a sealed segment of a shard with a file"
            );
            rig.shard.cfg.ram_only = true;
            assert!(no_image(check(&rig)), "a shard with no file, {depth:?}");
            rig.shard.cfg.ram_only = false;
            rig.shard.segs.meta_mut(SegId(0)).expect("in use").state = SegState::Open;
            assert!(no_image(check(&rig)), "an open segment, {depth:?}");
            rig.shard.segs.meta_mut(SegId(0)).expect("in use").state = SegState::Sealed;
            assert!(check(&rig).is_ok(), "{depth:?}");
        }
    }

    // Two slots for the key, both of records the disk holds: INV-8.
    #[test]
    fn two_cold_slots_for_a_key_are_inv_8() {
        let mut rig = D0Rig::new();
        rig.unchecked = true;
        assert_eq!(rig.req(dput(b"k", b"first", 0)), Response::Ok);
        let probe = probe_of(key_hash_of(SEED, Class::Durable, b"k"), Class::Durable);
        let old = rig
            .shard
            .index
            .candidates(probe)
            .iter()
            .next()
            .expect("a slot");
        assert_eq!(rig.req(dput(b"k", b"second", 0)), Response::Ok);
        rig.fill_first_segment();
        rig.go_cold(SegId(0));
        rig.unchecked = false;
        rig.check();
        // The first record is dead, but it is valid and on the disk.
        rig.shard
            .index
            .insert(probe, old.addr(), old.span(), 0)
            .expect("room");
        assert_both(&rig, "INV-8");
    }

    #[test]
    fn the_header_of_a_cold_d0_segment_is_read_from_the_disk() {
        for at in [0u64, 8, 56] {
            let mut rig = cold_rig();
            rig.disk.flip(ssd_offset(SegId(0), 0) + at);
            assert_both(&rig, "INV-11");
        }
    }

    #[test]
    fn an_epoch_below_the_cold_d0_header_is_inv_11() {
        let mut rig = cold_rig();
        let header = rig.disk.read_at(ssd_offset(SegId(0), 0), SEG_HDR as usize);
        assert_eq!(decode_seg_header(&header).expect("cold D0 header").epoch, 5);

        let seg = SegId(1);
        let crc = rig.shard.segs.record_crc().clone();
        let meta = rig.shard.segs.meta_mut(seg).expect("next D0 segment");
        assert_eq!(meta.rec_total, 1);
        let Some(SegImage::Mutable(image)) = meta.image.as_mut() else {
            panic!("the next D0 segment has a mutable image");
        };
        let room = meta.fill - SEG_HDR;
        let bytes = rig.disk.read_at(ssd_offset(seg, SEG_HDR), room as usize);
        let record = decode(&bytes, room, &crc).expect("durable record");
        let spec = RecordSpec {
            lsn: record.lsn,
            epoch: 3,
            expire_at: record.expire_at,
            class: record.class,
            tombstone: record.tombstone,
            home: record.home,
            key: record.key,
            value: record.value,
        };
        encode(&spec, &crc, &mut image.as_mut_slice()[SEG_HDR as usize..]);
        assert_both(&rig, "INV-11");
    }

    #[test]
    fn the_lsns_of_a_cold_d0_segment_come_from_the_segment_table() {
        type Damage = fn(&mut SegMeta);
        let cases: [Damage; 3] = [
            |m| m.first_lsn += 1,
            |m| m.rec_total += 1,
            |m| m.last_lsn += 1,
        ];
        for damage in cases {
            let mut rig = cold_rig();
            damage(rig.shard.segs.meta_mut(SegId(0)).expect("in use"));
            assert_both(&rig, "INV-11");
        }
    }

    // Without all its bytes durable, a D0 segment may not be without its image.
    #[test]
    fn a_d0_segment_without_an_image_and_not_durable_is_inv_11() {
        let mut rig = cold_rig();
        let meta = rig.shard.segs.meta_mut(SegId(0)).expect("in use");
        meta.durable = meta.fill - 1;
        assert_both(&rig, "INV-11");
    }

    // T-6.1 acceptance 7: ckpt_lsn <= install_mark <= durable_lsn < next_lsn.
    #[test]
    fn install_mark_ordering_is_inv_11() {
        // ckpt_lsn > install_mark
        let mut rig = cold_rig();
        rig.shard.ckpt_lsn = rig.shard.install_mark() + 1;
        assert_both(&rig, "INV-11");

        // install_mark > durable_lsn
        let mut rig = cold_rig();
        let d0 = rig.shard.d0.as_ref().expect("d0");
        rig.shard.install.mark_installed(d0.durable_lsn() + 1);
        assert_both(&rig, "INV-11");

        // frozen mark with nothing in flight
        let mut rig = cold_rig();
        let prev = rig.shard.install_mark() - 1;
        rig.shard.install.reset(prev);
        assert_both(&rig, "INV-11");
    }

    #[test]
    fn uninstalled_gap_and_wrong_address_are_inv_11() {
        // Mark advances over a gap (uninstalled min != mark + 1).
        let mut rig = cold_rig();
        rig.send(dput(b"g1", b"1", 0));
        let (lsn, addr) = rig
            .shard
            .uninstalled_lsns()
            .first_key_value()
            .map(|(&l, &a)| (l, a))
            .expect("waiting");
        rig.shard.install.reset(lsn - 1);
        rig.shard.install.issue(lsn + 1, addr);
        assert_both(&rig, "INV-11");

        // Wrong address in uninstalled (RAM segment).
        let mut rig = cold_rig();
        rig.send(dput(b"bad", b"1", 0));
        let lsn = *rig.shard.uninstalled_lsns().keys().next().expect("waiting");
        let ram_addr = Addr::new(SegId(crate::consts::RAM_SEG_BASE), SEG_HDR).expect("ram addr");
        rig.shard.install.reset(lsn - 1);
        rig.shard.install.issue(lsn, ram_addr);
        assert_both(&rig, "INV-11");

        // Wrong D0 address in uninstalled (doesn't match WriteDur.new_addr).
        let mut rig = cold_rig();
        rig.send(dput(b"bad2", b"1", 0));
        let (lsn, addr) = rig
            .shard
            .uninstalled_lsns()
            .first_key_value()
            .map(|(&l, &a)| (l, a))
            .expect("waiting");
        let other = Addr::new(addr.seg(), addr.offset() + 8).expect("other addr");
        rig.shard.install.reset(lsn - 1);
        rig.shard.install.issue(lsn, other);
        assert_both(&rig, "INV-11");
    }

    #[test]
    fn urgent_evict_failed_is_reported_by_both_checks() {
        let mut rig = cold_rig();
        assert_eq!(rig.shard.check_quick(&rig.disk), Ok(()));
        assert_eq!(rig.shard.check_invariants(&rig.disk), Ok(()));
        rig.shard.urgent_evict_failed = Some(
            "INV-23: urgent eviction picked a victim, yet cache PUT was refused with ERR_FULL for lack of RAM".to_string(),
        );
        assert_both(&rig, "INV-23");
        // Also reported while Booting.
        rig.shard.phase = Phase::Booting;
        assert_both(&rig, "INV-23");
    }

    #[test]
    fn slot_pointing_at_tombstone_is_reported_by_both_checks_and_never_served() {
        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(b"k", b"val", 0)), Response::Ok);
        assert_eq!(rig.req(ddel(b"k")), Response::Ok);
        // Find the real D0 tombstone offset for "k".
        let seg = rig.shard.d0.as_ref().unwrap().open_seg().unwrap();
        let meta = rig.shard.segs.meta(seg).unwrap();
        let img = meta.image.as_ref().unwrap().bytes();
        let mut tomb = None;
        let mut at = SEG_HDR;
        while at < meta.fill {
            if let Ok(rec) = decode(
                &img[at as usize..],
                meta.fill - at,
                rig.shard.segs.record_crc(),
            ) {
                if rec.tombstone && rec.key == b"k" {
                    tomb = Some((Addr::new(seg, at).unwrap(), span_of(at, rec.total_len)));
                    break;
                }
                at += rec.total_len;
            } else {
                at = (at / BLOCK + 1) * BLOCK;
            }
        }
        let (addr, span) = tomb.expect("tombstone in D0");
        let h = key_hash_of(SEED, Class::Durable, b"k");
        let p = probe_of(h, Class::Durable);
        rig.shard.index.insert(p, addr, span, 0).expect("insert");
        // Both invariant checks reject a slot pointing at a delete record.
        assert_both(&rig, "INV-7");
        // GET never serves a phantom empty value and never promotes it.
        let mut out = Vec::new();
        rig.shard.handle(
            rig.now,
            crate::api::Event::Request {
                conn: 1,
                req_id: 99,
                op: dget(b"k"),
            },
            &mut out,
        );
        assert!(out.iter().any(|a| matches!(
            a,
            crate::api::Action::Reply {
                req_id: 99,
                resp: Response::ErrCorrupt,
                ..
            }
        )));
    }
}
