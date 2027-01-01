//! Opening a store that has a file: superblocks, the checkpoint, replay of the
//! D0 log after it, and the new superblock (`docs/architecture.md` sections 13.1,
//! 13.2 and 13.5, `docs/formats.md` section 7.6).
//!
//! The steps, each driven by a completion event while the shard is `Booting`:
//!
//! 1. read both superblocks and take the valid one with the largest `sb_seq`;
//! 2. if it names a checkpoint, read its chain, one 1 MiB `Read` at a time
//!    (`ckpt_load`), and take the index from it, without the cache slots;
//! 3. from the replay point of the checkpoint, or from the first D0 segment of
//!    the store, follow the D0 chain, one 1 MiB `Read` at a time, and apply every
//!    accepted record; only the last segment of the chain so far has an image;
//! 4. rebuild the segment table and the D0 log around the tail;
//! 5. write the superblock of the new run, sync it, and only then turn `Ready`.
//!
//! Applying a record takes the verification of a durable write. Candidates in
//! the earlier segments of the chain are cold and have to be read: the record
//! then waits in the operation table with its key locked, and the walk goes on.
//! It stops before a record whose key is locked, or that needs more reads than
//! may be in flight (`REPLAY_READS_MAX`), until a verification read is back.
//! Step 4 starts once every record is installed.
//!
//! The index of a checkpoint is fuzzy: it may hold the effect of records after the
//! replay point already, so its slots may point into any durable place of the log,
//! before the walk or ahead of it. A segment the walk has not come to is not in the
//! segment table, and one before the replay segment comes there in step 4 only;
//! both are read as cold ones.
//!
//! What can arrive in step 3, by the state of the walk:
//!
//! | State | the `Read` of a segment | a verification `Read` |
//! |---|---|---|
//! | reading a segment | the walk goes on | counted; the record may be installed |
//! | `paused` | none is out | the same, then the walk goes on |
//! | `paused` and `ended` | none is out | the same; step 4 after the last one |
//!
//! A verification read that comes back bad goes out once more, and changes
//! nothing else. `paused` implies that such a read is out: the replay never
//! stalls.
//!
//! Nothing on disk changes before step 5, so a crash on the way changes nothing
//! either: the free segments are trimmed after the sync of the superblock.
//!
//! Every read that comes back with an error or with damaged data is done again
//! once (section 18). The damage a crash leaves in the last batch looks the
//! same as a bad read, and is still there after the second one.
//!
//! Where the log stops, the bytes behind that place may prove that durable
//! records are missing (`Replay::durable_after`). Then the store does not open,
//! and its file stays as it is.

use std::collections::{BTreeMap, BTreeSet};

use emberkv_buf::AlignedBuf;

use crate::api::{Action, IoError, Phase};
use crate::ckpt_format::SegEntry;
use crate::ckpt_load::{CkptLoad, LoadStep, Loaded};
use crate::commit::{D0Log, FIRST_CHAIN_SEQ};
use crate::consts::{BLOCK, REC_HDR, REPLAY_READS_MAX, SB_SIZE, SEG_HDR, SEG_SIZE};
use crate::index::{Index, IndexFull};
use crate::io::{BootItem, IoPurpose};
use crate::ops::{is_expired, key_hash_of, lock_key, probe_of, OpId, Pending, Verify};
use crate::record::{decode, decode_seg_header, RecordCrc, RecordRef};
use crate::segtab::{cold_range, merge_expire, ssd_offset, SegImage, SegState, SegTab};
use crate::shard::Shard;
use crate::superblock::{
    ckpt_main_segs, decode_superblock_at, max_nbuckets, pick_superblock_in_place,
    superblock_offset, Superblock,
};
use crate::types::{span_of, Addr, Class, Lsn, SegId, Slot, Stream, Time};

/// Superblock copies on disk.
const SB_COPIES: usize = 2;
/// `SB_SIZE` as the length of a `Read`.
const SB_READ: u32 = SB_SIZE as u32;
/// No record starts closer than this to the end of a segment: the shortest one
/// has a header, one key byte and padding (`docs/formats.md` section 7.6 step 1).
const REC_MIN: u32 = (REC_HDR + 1).next_multiple_of(crate::consts::REC_ALIGN);

/// Where the opening of the store stands.
#[derive(Debug)]
pub(crate) enum Boot {
    /// Reading the superblocks: the bytes of each valid copy, and how many
    /// copies are still being read.
    Superblocks {
        copies: [Option<AlignedBuf>; SB_COPIES],
        waiting: usize,
    },
    /// Reading the CKPT chain, one segment at a time.
    Ckpt {
        sb: Superblock,
        load: Box<CkptLoad>,
        both_copies_valid: bool,
    },
    Replay(Box<Replay>),
    /// The superblock of the new run is being written and synced.
    Superblock {
        sb: Superblock,
        mirrored: bool,
    },
}

/// Where a replay starts (`docs/formats.md` section 7.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReplayStart {
    seg: SegId,
    off: u32,
    /// The `chain_seq` the header of `seg` must have.
    chain_seq: u64,
    ckpt_lsn: Lsn,
    /// Epoch of the run that wrote the checkpoint: no later record has a lower one.
    epoch: u32,
}

impl ReplayStart {
    /// For a store without a checkpoint: the whole log.
    fn of_log(sb: &Superblock) -> ReplayStart {
        ReplayStart {
            seg: sb.d0_first_seg,
            off: SEG_HDR,
            chain_seq: FIRST_CHAIN_SEQ,
            ckpt_lsn: 0,
            epoch: 0,
        }
    }

    /// The replay segment holds records before the replay point: they were durable
    /// when the checkpoint was made, and its header with them.
    fn is_inside(&self) -> bool {
        self.off > SEG_HDR
    }
}

/// The walk along the D0 chain.
#[derive(Debug)]
pub(crate) struct Replay {
    /// The superblock the store is opened from.
    sb: Superblock,
    start: ReplayStart,
    /// The segment table of the checkpoint; empty without one.
    table: Vec<SegEntry>,
    /// `next_seg_seq` of the state entry, or 1.
    next_seg_seq: u64,
    /// The checkpoint can keep cache slots as long as replay accepts no record.
    warm: bool,
    /// `mono_ns` when the replay began.
    began_ns: u64,
    /// CRC of the records of the store.
    crc: RecordCrc,
    /// The segment being read or walked, and the `chain_seq` it must have.
    seg: SegId,
    chain_seq: u64,
    /// Its bytes until it is accepted as part of the chain; from then on they
    /// are its image in the segment table, until the next one is accepted.
    held: Option<AlignedBuf>,
    accepted: bool,
    /// Where the walk goes on; everything before stays as it was read first.
    at: u32,
    /// The segment has been read twice. Says nothing of verification reads.
    reread: bool,
    /// Verification reads in flight.
    verify_reads: usize,
    /// The replay goes on when a verification read is back; `at` is the first
    /// record not applied.
    paused: bool,
    /// The chain is over: `end_replay` is next, once no read is in flight.
    ended: bool,
    /// Segments of the chain so far.
    chain: Vec<SegId>,
    /// LSN the next record must have, and the least epoch.
    want: Lsn,
    prev_epoch: u32,
    /// Largest epoch and `seg_seq` in anything valid read so far.
    max_epoch: u32,
    max_seg_seq: u64,
}

/// The part of the replay segment before the replay point.
#[derive(Debug, Default, PartialEq, Eq)]
struct Before {
    /// Valid records, and their `max_expire`.
    rec_total: u32,
    max_expire: u32,
    /// The first place that holds neither a valid record nor an empty rest of a
    /// block.
    bad_at: Option<u32>,
}

/// What the replay rule says of the bytes at one offset.
enum Seen {
    /// The next record of the log.
    Accepted(LogRecord),
    /// A valid record that is not the next one, with its epoch, or an empty
    /// rest of a block, with epoch 0.
    NotNext(u32),
    /// The checkpoint claims a future epoch and would hide the expected LSN.
    EpochConflict,
    /// A valid-CRC hot-copy record inside an on-disk D0 segment (only `RAM_HOT` holds hot copies).
    HotCopy,
    /// Not a valid record, and not empty either.
    Damaged,
}

/// An accepted record, copied out of the image.
struct LogRecord {
    epoch: u32,
    expire_at: u32,
    tombstone: bool,
    key: Vec<u8>,
    total_len: u32,
}

impl Replay {
    fn new(sb: Superblock, start: ReplayStart) -> Replay {
        Replay {
            seg: start.seg,
            crc: RecordCrc::new(short_store_id(&sb)),
            sb,
            start,
            table: Vec::new(),
            next_seg_seq: 1,
            warm: false,
            began_ns: 0,
            chain_seq: start.chain_seq,
            held: None,
            accepted: false,
            at: 0,
            reread: false,
            verify_reads: 0,
            paused: false,
            ended: false,
            chain: Vec::new(),
            want: start.ckpt_lsn.saturating_add(1),
            prev_epoch: start.epoch,
            max_epoch: start.epoch,
            max_seg_seq: 0,
        }
    }

    /// No record has been accepted so far.
    fn is_at_start(&self) -> bool {
        self.want == self.start.ckpt_lsn.saturating_add(1)
    }

    /// Walks `image`, the replay segment, from its first record to the replay
    /// point. Passes over what is not valid, as in `docs/architecture.md` section
    /// 7.4: the tear of an earlier crash stays in a segment for good. It passes
    /// over a valid record that is not of the log too: durable, with an LSN past
    /// the one before and at most `ckpt_lsn`, and no lower epoch.
    fn walk_before(&self, image: &[u8]) -> Before {
        let mut before = Before::default();
        let mut at = SEG_HDR;
        let (mut last_lsn, mut last_epoch) = (0, 0);
        while at < self.start.off {
            let rest = image.get(at as usize..).unwrap_or_default();
            match decode(rest, self.start.off - at, &self.crc) {
                Ok(rec)
                    if rec.home.is_none()
                        && rec.class == Class::Durable
                        && rec.lsn > last_lsn
                        && rec.lsn <= self.start.ckpt_lsn
                        && rec.epoch >= last_epoch =>
                {
                    before.max_expire =
                        merge_expire(before.max_expire, before.rec_total, rec.expire_at);
                    before.rec_total += 1;
                    (last_lsn, last_epoch) = (rec.lsn, rec.epoch);
                    at += rec.total_len;
                    continue;
                }
                // D0 never holds a hot copy.
                Ok(rec) if rec.home.is_some() => before.bad_at = before.bad_at.or(Some(at)),
                Ok(_) => {}
                Err(_) if rest_of_block_is_zero(rest, at) => {}
                Err(_) => before.bad_at = before.bad_at.or(Some(at)),
            }
            at = (at / BLOCK + 1) * BLOCK;
        }
        before
    }

    /// The LSN of the record at the replay point when the replay has not accepted
    /// it although it was durable; `None` when nothing proves that. The proof is
    /// its place: a commit starts at a block, so a replay point inside one follows
    /// a record of the same commit, and that record was installed, which is after
    /// the sync of the commit.
    fn lost_replay_point(&self) -> Option<Lsn> {
        let mid_commit = self.start.is_inside() && !self.start.off.is_multiple_of(BLOCK);
        (mid_commit && self.is_at_start()).then_some(self.want)
    }

    /// Looks at offset `at` of `image`, by the rule of `docs/formats.md`
    /// section 7.6.
    fn look(&self, image: &[u8], at: u32) -> Seen {
        let rest = image.get(at as usize..).unwrap_or_default();
        match decode(rest, SEG_SIZE.saturating_sub(at), &self.crc) {
            Ok(rec) if rec.home.is_some() => Seen::HotCopy,
            Ok(rec) if self.is_next(&rec) => Seen::Accepted(LogRecord {
                epoch: rec.epoch,
                expire_at: rec.expire_at,
                tombstone: rec.tombstone,
                key: rec.key.to_vec(),
                total_len: rec.total_len,
            }),
            Ok(rec)
                if rec.class == Class::Durable
                    && rec.lsn == self.want
                    && self.start.epoch > self.sb.epoch
                    && rec.epoch < self.start.epoch =>
            {
                Seen::EpochConflict
            }
            Ok(rec) => Seen::NotNext(rec.epoch),
            Err(_) => {
                if rest_of_block_is_zero(rest, at) {
                    Seen::NotNext(0)
                } else {
                    Seen::Damaged
                }
            }
        }
    }

    fn is_next(&self, rec: &RecordRef) -> bool {
        rec.class == Class::Durable && rec.lsn == self.want && rec.epoch >= self.prev_epoch
    }

    /// The LSN of a durable record in `image`, at `from` or after it, that the
    /// replay has not come to: `None` when nothing proves that there is one.
    ///
    /// The proof is the boundary between two commits. Records of one commit
    /// touch, so when record L ends inside a block and record L + 1 of the same
    /// run is at the start of the next block, they belong to two commits. The
    /// second one was submitted after the sync of the first (INV-17): everything
    /// up to L was durable, and a replay that wants L or less has lost it. One
    /// record with a high LSN proves nothing, a torn batch leaves such records.
    ///
    /// The walk passes over what is not valid, as in `docs/architecture.md`
    /// section 7.4, and reads no byte twice but for the record at the next block.
    fn durable_after(&self, image: &[u8], from: u32) -> Option<Lsn> {
        let record_at = |at: u32| {
            let rest = image.get(at as usize..)?;
            decode(rest, SEG_SIZE.saturating_sub(at), &self.crc).ok()
        };
        let mut at = from;
        while at < SEG_SIZE {
            let Some(rec) = record_at(at) else {
                at = (at / BLOCK + 1) * BLOCK;
                continue;
            };
            at += rec.total_len;
            // `want` is at least 1, so no cache record gets past this.
            if rec.lsn < self.want || at.is_multiple_of(BLOCK) {
                continue;
            }
            let next = record_at(at.next_multiple_of(BLOCK));
            if next.is_some_and(|n| n.epoch == rec.epoch && n.lsn.checked_sub(1) == Some(rec.lsn)) {
                return Some(rec.lsn);
            }
        }
        None
    }

    /// Notes the epochs of the valid records at the places where a batch can
    /// start: offset 64 and every block. The records of a lost batch count too,
    /// or the new run could share their epoch and bring them back to life.
    fn note_epochs(&mut self, image: &[u8]) {
        let blocks = (BLOCK..SEG_SIZE).step_by(BLOCK as usize);
        for at in std::iter::once(SEG_HDR).chain(blocks) {
            let rest = image.get(at as usize..).unwrap_or_default();
            if let Ok(rec) = decode(rest, SEG_SIZE - at, &self.crc) {
                self.max_epoch = self.max_epoch.max(rec.epoch);
            }
        }
    }
}

impl Shard {
    /// Starts opening the store: reads both superblocks.
    pub(crate) fn start_boot(&mut self, out: &mut Vec<Action>) {
        self.boot = Some(Boot::Superblocks {
            copies: [None, None],
            waiting: SB_COPIES,
        });
        for copy in 0..SB_COPIES {
            self.boot_read(BootItem::Superblock(copy), false, out);
        }
    }

    fn boot_read(&mut self, item: BootItem, reread: bool, out: &mut Vec<Action>) {
        if reread {
            self.stats.read_retries += 1;
        }
        let io = self.io.alloc(IoPurpose::BootRead { item, reread });
        let (offset, len) = match item {
            // Copy 0 is the one odd `sb_seq` values go to.
            BootItem::Superblock(copy) => (superblock_offset(copy as u64 + 1), SB_READ),
            BootItem::D0(seg) | BootItem::Ckpt(seg) => (ssd_offset(seg, 0), SEG_SIZE),
        };
        out.push(Action::Read { io, offset, len });
    }

    /// A read of the start came back.
    pub(crate) fn boot_read_done(
        &mut self,
        item: BootItem,
        reread: bool,
        result: Result<AlignedBuf, IoError>,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        match (item, self.boot.take()) {
            (
                BootItem::Superblock(copy),
                Some(Boot::Superblocks {
                    mut copies,
                    waiting,
                }),
            ) => {
                let failed = result.is_err();
                let offset = superblock_offset(copy as u64 + 1);
                let valid = result
                    .ok()
                    .filter(|b| decode_superblock_at(b.as_slice(), offset).is_ok());
                match &valid {
                    Some(_) => {}
                    None if !reread => {
                        self.boot = Some(Boot::Superblocks { copies, waiting });
                        return self.boot_read(item, true, out);
                    }
                    None if failed => self.stats.err_read += 1,
                    None => self.stats.err_corrupt += 1,
                }
                if let Some(place) = copies.get_mut(copy) {
                    *place = valid;
                }
                let waiting = waiting.saturating_sub(1);
                if waiting > 0 {
                    self.boot = Some(Boot::Superblocks { copies, waiting });
                    return;
                }
                let [a, b] = copies
                    .each_ref()
                    .map(|c| c.as_ref().map_or(&[][..], AlignedBuf::as_slice));
                let pair = decode_superblock_at(a, 0)
                    .ok()
                    .zip(decode_superblock_at(b, SB_SIZE).ok());
                // The store's index size is fixed at format time.
                if pair
                    .as_ref()
                    .is_some_and(|(a, b)| a.store_id == b.store_id && a.nbuckets != b.nbuckets)
                {
                    return self.fail("the superblock copies disagree on the index size", out);
                }
                // A copy from another store cannot corroborate a clean shutdown.
                let both_copies_valid = pair.is_some_and(|(a, b)| {
                    a.store_id == b.store_id
                        && a.shard_id == b.shard_id
                        && a.nshards == b.nshards
                        && a.hash_seed == b.hash_seed
                        && a.ssd_segs == b.ssd_segs
                        && a.d0_first_seg == b.d0_first_seg
                });
                match pick_superblock_in_place(a, b) {
                    Some(sb) => self.start_replay(sb, both_copies_valid, now, out),
                    None => self.fail("neither superblock is valid", out),
                }
            }
            (
                BootItem::Ckpt(seg),
                Some(Boot::Ckpt {
                    sb,
                    mut load,
                    both_copies_valid,
                }),
            ) => {
                let step = match &result {
                    Ok(buf) => load.add(buf.as_slice()),
                    Err(e) => Err(format!("{e:?}")),
                };
                match step {
                    Ok(LoadStep::More(next)) => {
                        self.boot = Some(Boot::Ckpt {
                            sb,
                            load,
                            both_copies_valid,
                        });
                        self.boot_read(BootItem::Ckpt(next), false, out);
                    }
                    Ok(LoadStep::Done) => {
                        self.ckpt_loaded(sb, load.finish(), both_copies_valid, now, out)
                    }
                    Err(_) if !reread => {
                        self.boot = Some(Boot::Ckpt {
                            sb,
                            load,
                            both_copies_valid,
                        });
                        self.boot_read(item, true, out);
                    }
                    Err(reason) => {
                        if result.is_err() {
                            self.stats.err_read += 1;
                        } else {
                            self.stats.err_corrupt += 1;
                        }
                        let reason = format!("CKPT segment {} cannot be used: {reason}", seg.0);
                        self.fail(&reason, out);
                    }
                }
            }
            (BootItem::D0(seg), Some(Boot::Replay(mut replay))) => {
                let buf = match result {
                    Ok(buf) if buf.len() == SEG_SIZE as usize => buf,
                    _ if !reread => {
                        replay.reread = true;
                        self.boot = Some(Boot::Replay(replay));
                        return self.boot_read(item, true, out);
                    }
                    Ok(buf) => {
                        let reason = format!("D0 segment {}: read {} bytes", seg.0, buf.len());
                        return self.fail(&reason, out);
                    }
                    Err(e) => {
                        self.stats.err_read += 1;
                        let reason = format!("D0 segment {} cannot be read: {e:?}", seg.0);
                        return self.fail(&reason, out);
                    }
                };
                self.replay_segment(replay, buf, now, out);
            }
            _ => self.fail("a read completed out of place while opening", out),
        }
    }

    /// Takes over the configuration of the superblock, and reads the first segment
    /// of its checkpoint, or of the D0 log when it has none.
    fn start_replay(
        &mut self,
        sb: Superblock,
        both_copies_valid: bool,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        if sb.shard_id != self.cfg.shard_id {
            let reason = format!(
                "the file belongs to shard {}, not to shard {}",
                sb.shard_id, self.cfg.shard_id
            );
            return self.fail(&reason, out);
        }
        // The CRC holds, so these say the store was made wrong, or by a later
        // version.
        if sb.nshards == 0
            || sb.shard_id >= sb.nshards
            || sb.nbuckets == 0
            || sb.d0_first_seg.0 >= sb.ssd_segs
        {
            return self.fail("the superblock describes no usable store", out);
        }
        if sb.ckpt_first_seg.is_none() && sb.ckpt_lsn != 0 {
            return self.fail("the superblock has a ckpt_lsn and no checkpoint", out);
        }
        if sb.ckpt_lsn == Lsn::MAX {
            return self.fail("the D0 record numbers of the store are used up", out);
        }
        // No absurd `Index` allocation, with or without a checkpoint (D-40).
        let max_buckets = max_nbuckets(sb.ssd_segs);
        if sb.nbuckets > max_buckets {
            let reason = format!(
                "superblock nbuckets {} exceeds the limit {max_buckets} for {} SSD segments (index cannot fit in the store)",
                sb.nbuckets, sb.ssd_segs
            );
            return self.fail(&reason, out);
        }
        // A checkpoint needs segments for the main pages and one for the log.
        if sb.ckpt_first_seg.is_some() && ckpt_main_segs(sb.nbuckets) >= sb.ssd_segs {
            return self.fail("the checkpoint index cannot fit in the store", out);
        }
        let load = match CkptLoad::new(&sb) {
            Ok(load) => load,
            Err(reason) => return self.fail(&reason, out),
        };
        self.cfg.nshards = sb.nshards;
        self.cfg.hash_seed = sb.hash_seed;
        self.cfg.nbuckets = sb.nbuckets;
        self.wall_floor = self.wall_floor.max(sb.wall_floor);
        self.ckpt_lsn = sb.ckpt_lsn;
        self.install.reset(sb.ckpt_lsn);
        self.segs = SegTab::new(self.cfg.ram_segs, sb.ssd_segs, short_store_id(&sb));
        self.d0_first = sb.d0_first_seg;
        match load {
            Some(load) => {
                let first = load.seg();
                let load = Box::new(load);
                self.boot = Some(Boot::Ckpt {
                    sb,
                    load,
                    both_copies_valid,
                });
                self.boot_read(BootItem::Ckpt(first), false, out);
            }
            None => {
                self.index = Index::new(sb.nbuckets);
                let start = ReplayStart::of_log(&sb);
                self.begin_replay(Replay::new(sb, start), now, out);
            }
        }
    }

    /// The checkpoint of `sb` is read: takes over what it holds, and goes on with
    /// the D0 log from its replay point. The segment table waits for the end of
    /// the replay, which has the last word on the D0 segments.
    fn ckpt_loaded(
        &mut self,
        sb: Superblock,
        loaded: Loaded,
        both_copies_valid: bool,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        let state = loaded.state;
        self.index = loaded.index;
        self.wall_floor = self.wall_floor.max(state.wall_floor);
        for &seg in &loaded.chain {
            if !self.segs.restore_ckpt(seg) {
                let reason = format!("CKPT segment {} is twice in its chain", seg.0);
                return self.fail(&reason, out);
            }
        }
        self.ckpt.live = loaded.chain;
        self.stats.recover_ckpt_us = micros(self.opened_ns, now);
        let start = ReplayStart {
            seg: state.replay_seg,
            off: state.replay_off,
            chain_seq: state.replay_chain_seq,
            // The one of the superblock: the loader has compared them.
            ckpt_lsn: state.ckpt_lsn,
            epoch: state.epoch,
        };
        let mut replay = Replay {
            table: loaded.table,
            next_seg_seq: state.next_seg_seq,
            max_seg_seq: loaded.max_seg_seq,
            warm: sb.clean && state.has_cache && both_copies_valid && state.epoch == sb.epoch,
            ..Replay::new(sb, start)
        };
        if let Err(reason) = self.validate_checkpoint_slots(&mut replay) {
            return self.fail(reason, out);
        }
        if !replay.warm {
            // Before the first record is replayed: no cache key survives a crash
            // (INV-4), and the segments of these slots may have been used again.
            self.drop_cache_slots();
        }
        self.begin_replay(replay, now, out);
    }

    fn validate_checkpoint_slots(&self, replay: &mut Replay) -> Result<(), &'static str> {
        // Validate the C metadata before restoring any of it. In particular,
        // count the slots afresh and leave the stored rec_live estimate unused.
        let mut cache = BTreeMap::new();
        if replay.warm {
            let mut sequences = BTreeSet::new();
            for row in replay
                .table
                .iter()
                .filter(|e| matches!(e.stream, Stream::C(_)))
            {
                if row.rec_total > row.fill.saturating_sub(SEG_HDR) / REC_MIN
                    || !sequences.insert(row.seg_seq)
                {
                    replay.warm = false;
                    break;
                }
                cache.insert(row.seg, (row, row.rec_total));
            }
        }

        let mut durable_fits = true;
        self.index.for_each_slot(|_, slot| match slot.class() {
            Class::Durable => durable_fits &= slot_read_fits(slot),
            Class::Cache if replay.warm => {
                // The end-of-replay safety net removes slots with no C row.
                if let Some((row, slots_left)) = cache.get_mut(&slot.addr().seg()) {
                    if *slots_left == 0 || slot.addr().offset() >= row.fill || !slot_read_fits(slot)
                    {
                        replay.warm = false;
                    } else {
                        *slots_left -= 1;
                    }
                }
            }
            Class::Cache => {}
        });
        if durable_fits {
            Ok(())
        } else {
            Err("a durable checkpoint slot crosses its segment boundary")
        }
    }

    fn drop_cache_slots(&mut self) {
        self.index
            .remove_where(|_, slot| slot.class() == Class::Cache);
    }

    fn begin_replay(&mut self, mut replay: Replay, now: Time, out: &mut Vec<Action>) {
        replay.began_ns = now.mono_ns;
        let seg = replay.seg;
        self.boot = Some(Boot::Replay(Box::new(replay)));
        self.boot_read(BootItem::D0(seg), false, out);
    }

    /// Goes on with the segment of `replay`, whose bytes have just been read,
    /// for the first or the second time.
    fn replay_segment(
        &mut self,
        mut replay: Box<Replay>,
        buf: AlignedBuf,
        now: Time,
        out: &mut Vec<Action>,
    ) {
        let r = &mut *replay;
        r.note_epochs(buf.as_slice());
        // A second read counts from the damaged place on: the records before it
        // were good and are applied already.
        let image = if r.accepted {
            image_mut(&mut self.segs, r.seg)
        } else {
            r.held.as_mut().map(AlignedBuf::as_mut_slice)
        };
        match image {
            Some(image) => {
                let from = r.at as usize;
                image[from..].copy_from_slice(&buf.as_slice()[from..]);
            }
            None => r.held = Some(buf),
        }

        if !r.accepted {
            let image = r.held.as_ref().map_or(&[][..], AlignedBuf::as_slice);
            let first = r.chain.is_empty();
            // The records before the replay point are in this segment.
            let inside = first && r.start.is_inside();
            let ours = match decode_seg_header(image) {
                Ok(h) => {
                    r.max_epoch = r.max_epoch.max(h.epoch);
                    r.max_seg_seq = r.max_seg_seq.max(h.seg_seq);
                    h.stream == Stream::D0
                        && h.seg_id == r.seg
                        && h.store_id == short_store_id(&r.sb)
                        && h.chain_seq == r.chain_seq
                }
                Err(_) => {
                    let blank = image.iter().take(SEG_HDR as usize).all(|&b| b == 0);
                    if !blank && !r.reread {
                        return self.read_again(replay, 0, out);
                    }
                    false
                }
            };
            // Confirm even a blank or unrelated header at the checkpoint cut.
            // Without a checkpoint a new store has a blank first segment by design.
            if !ours && first && r.sb.ckpt_first_seg.is_some() && !r.reread {
                return self.read_again(replay, 0, out);
            }
            if !ours && inside {
                // Going on would open the segment anew, over records that were
                // durable when the checkpoint was made (D-33).
                let reason = format!(
                    "D0 segment {} has no valid header, and the checkpoint has its \
                     replay point at offset {} in it",
                    r.seg.0, r.start.off
                );
                return self.fail(&reason, out);
            }
            if !ours {
                return self.leave_chain(replay, now, out);
            }
            let mut before = Before::default();
            if inside {
                before = r.walk_before(image);
                if let Some(bad_at) = before.bad_at.filter(|_| !r.reread) {
                    return self.read_again(replay, bad_at, out);
                }
            } else {
                // A segment is in the chain only if its first record is the next
                // one. The first segment of a store needs no record. A replay
                // segment without one does: its header may be left over from a
                // commit an earlier crash has torn, and name a `next_seg` that has
                // another use since.
                match r.look(image, SEG_HDR) {
                    Seen::Damaged if !r.reread => return self.read_again(replay, SEG_HDR, out),
                    Seen::Accepted(_) => {}
                    Seen::EpochConflict => {
                        return self.checkpoint_epoch_conflict(replay, SEG_HDR, out);
                    }
                    Seen::HotCopy => return self.d0_hot_copy(replay, SEG_HDR, out),
                    _ if first && r.sb.ckpt_first_seg.is_none() => {}
                    _ => return self.leave_chain(replay, now, out),
                }
            }
            // The image of the segment before makes room for this one.
            let last = r.chain.last();
            let dropped = last.is_none_or(|&seg| self.segs.drop_image(seg));
            let restored = dropped
                && r.held
                    .take()
                    .is_some_and(|image| self.segs.restore_d0(r.seg, image));
            if !restored {
                let reason = format!("D0 segment {} cannot join the segment table", r.seg.0);
                return self.fail(&reason, out);
            }
            r.accepted = true;
            r.chain.push(r.seg);
            r.at = SEG_HDR;
            if inside {
                // Every record before the replay point is at most `ckpt_lsn`.
                let (off, last) = (r.start.off, r.start.ckpt_lsn);
                let (total, expire) = (before.rec_total, before.max_expire);
                self.segs.replayed_before(r.seg, off, total, expire, last);
                r.at = off;
            }
        }
        self.walk(replay, now, out);
    }

    /// Applies the records of the accepted segment of `replay` from `at` on, then
    /// reads the next one. Stops early, `paused`, at a record that has to wait.
    fn walk(&mut self, mut replay: Box<Replay>, now: Time, out: &mut Vec<Action>) {
        let r = &mut *replay;
        while r.at.saturating_add(REC_MIN) <= SEG_SIZE {
            let seen = match image_of(&self.segs, r.seg) {
                Some(image) => r.look(image, r.at),
                None => Seen::NotNext(0), // Not reached: `restore_d0` keeps it.
            };
            match seen {
                Seen::Accepted(rec) => {
                    let Some(next_lsn) = r.want.checked_add(1) else {
                        return self.fail("the D0 record numbers of the store are used up", out);
                    };
                    // A later run wrote this record. Its cache layout may have
                    // reused segments named by the clean checkpoint (D-32).
                    if r.warm {
                        r.warm = false;
                        self.drop_cache_slots();
                    }
                    let (len, epoch) = (rec.total_len, rec.epoch);
                    match self.apply(r, rec, now, out) {
                        Ok(true) => {}
                        Ok(false) => {
                            r.paused = true;
                            self.boot = Some(Boot::Replay(replay));
                            return;
                        }
                        Err(IndexFull) => return self.index_is_full(out),
                    }
                    r.at += len;
                    r.want = next_lsn;
                    r.prev_epoch = epoch;
                    r.max_epoch = r.max_epoch.max(epoch);
                }
                Seen::Damaged if !r.reread => {
                    let at = r.at;
                    return self.read_again(replay, at, out);
                }
                Seen::EpochConflict => {
                    let at = r.at;
                    return self.checkpoint_epoch_conflict(replay, at, out);
                }
                Seen::HotCopy => {
                    let at = r.at;
                    return self.d0_hot_copy(replay, at, out);
                }
                other => {
                    if let Seen::NotNext(epoch) = other {
                        r.max_epoch = r.max_epoch.max(epoch);
                    }
                    if r.at.is_multiple_of(BLOCK) {
                        break;
                    }
                    r.at = r.at.next_multiple_of(BLOCK);
                }
            }
        }

        // Records behind the last accepted one count whether or not the chain goes
        // on: in a whole log the walk of a segment gets to every durable one.
        let end = self.segs.meta(r.seg).map_or(SEG_HDR, |m| m.fill);
        let lost = image_of(&self.segs, r.seg)
            .and_then(|image| r.durable_after(image, end))
            .or_else(|| r.lost_replay_point());
        if let Some(lsn) = lost {
            return self.lost_records(replay, lsn, end, out);
        }

        let next = image_of(&self.segs, r.seg)
            .and_then(|image| decode_seg_header(image).ok())
            .and_then(|h| h.next_seg)
            .filter(|n| n.0 < r.sb.ssd_segs && !r.chain.contains(n));
        let Some(next) = next else {
            // A D0 segment is never opened without the one after it.
            let reason = format!("D0 segment {} names no usable next segment", r.seg.0);
            return self.fail(&reason, out);
        };
        let Some(chain_seq) = r.chain_seq.checked_add(1) else {
            return self.fail("the D0 chain numbers of the store are used up", out);
        };
        r.seg = next;
        r.chain_seq = chain_seq;
        r.accepted = false;
        r.at = 0;
        r.reread = false;
        self.boot = Some(Boot::Replay(replay));
        self.boot_read(BootItem::D0(next), false, out);
    }

    /// `replay.seg`, whose bytes are in `replay.held`, does not go on with the
    /// chain: the log ends here, unless the segment proves otherwise.
    fn leave_chain(&mut self, replay: Box<Replay>, now: Time, out: &mut Vec<Action>) {
        let image = replay.held.as_ref().map_or(&[][..], AlignedBuf::as_slice);
        match replay.durable_after(image, SEG_HDR) {
            Some(lsn) => self.lost_records(replay, lsn, 0, out),
            None => self.end_when_verified(replay, now, out),
        }
    }

    /// The chain of `replay` is over. What follows writes to the disk and hands
    /// the store over, so it waits until every record is installed.
    fn end_when_verified(&mut self, mut replay: Box<Replay>, now: Time, out: &mut Vec<Action>) {
        if replay.verify_reads == 0 {
            return self.end_replay(*replay, now, out);
        }
        replay.paused = true;
        replay.ended = true;
        self.boot = Some(Boot::Replay(replay));
    }

    /// A verification read of the replayed record `op` came back for good, and
    /// its `Verify` says what it brought. Installs the record if that was its
    /// last one, then goes on with a replay that has been waiting.
    pub(crate) fn replay_read_done(&mut self, op: OpId, now: Time, out: &mut Vec<Action>) {
        if self.finish_replayed(op, now, out).is_err() {
            return self.index_is_full(out);
        }
        let mut replay = match self.boot.take() {
            Some(Boot::Replay(replay)) => replay,
            // Not reached: a replay ends after its last read.
            other => {
                self.boot = other;
                return;
            }
        };
        replay.verify_reads = replay.verify_reads.saturating_sub(1);
        if !replay.paused {
            self.boot = Some(Boot::Replay(replay));
            return;
        }
        replay.paused = false;
        if replay.ended {
            self.end_when_verified(replay, now, out);
        } else {
            self.walk(replay, now, out);
        }
    }

    fn index_is_full(&mut self, out: &mut Vec<Action>) {
        self.fail("no index slot left for a record of the log", out);
    }

    fn checkpoint_epoch_conflict(&mut self, replay: Box<Replay>, at: u32, out: &mut Vec<Action>) {
        if !replay.reread {
            return self.read_again(replay, at, out);
        }
        self.fail(
            "the checkpoint epoch would hide the next durable record",
            out,
        );
    }

    fn d0_hot_copy(&mut self, replay: Box<Replay>, at: u32, out: &mut Vec<Action>) {
        if !replay.reread {
            return self.read_again(replay, at, out);
        }
        let reason = format!(
            "D0 segment {} contains a hot-copy record at offset {at}",
            replay.seg.0
        );
        self.fail(&reason, out);
    }

    /// The segment of `replay` proves that the record of LSN `durable` was
    /// durable, and the replay has not come to it. A second read may find what
    /// is missing from `from` on; after that nothing may be written, or the rest
    /// of the log is lost for good.
    fn lost_records(
        &mut self,
        replay: Box<Replay>,
        durable: Lsn,
        from: u32,
        out: &mut Vec<Action>,
    ) {
        if !replay.reread {
            return self.read_again(replay, from, out);
        }
        let reason = format!(
            "the D0 log is damaged: the record of LSN {} is missing or not valid, \
             but D0 segment {} shows that the log was durable up to LSN {durable} at least",
            replay.want, replay.seg.0
        );
        self.fail(&reason, out);
    }

    /// Reads the segment of `replay` again; the walk goes on at `at`.
    fn read_again(&mut self, mut replay: Box<Replay>, at: u32, out: &mut Vec<Action>) {
        replay.at = at;
        replay.reread = true;
        let seg = replay.seg;
        self.boot = Some(Boot::Replay(replay));
        self.boot_read(BootItem::D0(seg), true, out);
    }

    /// Applies the accepted record at `r.at`, as the verification and the
    /// install of a durable write do, without commit or reply. A record that
    /// has expired only takes the old one away. The record is installed at once,
    /// or left in the operation table until its verification reads are back.
    /// `Ok(false)`, with nothing changed, when it has to wait before that: its
    /// key is locked by an earlier record, or too many reads are in flight. With
    /// none in flight it never waits, however many it needs.
    fn apply(
        &mut self,
        r: &mut Replay,
        rec: LogRecord,
        now: Time,
        out: &mut Vec<Action>,
    ) -> Result<bool, IndexFull> {
        let h = key_hash_of(self.cfg.hash_seed, Class::Durable, &rec.key);
        let probe = probe_of(h, Class::Durable);
        let lock = lock_key(h.bucket(self.cfg.nbuckets), h.tag(), Class::Durable);
        if self.locks.is_held(lock) {
            return Ok(false);
        }
        if r.verify_reads > 0 {
            let needed = self.verify_reads_needed(probe, &rec.key);
            if r.verify_reads.saturating_add(needed) > REPLAY_READS_MAX {
                return Ok(false);
            }
        }
        self.stats.recover_replayed += 1;
        let end = r.at + rec.total_len;
        self.segs.replayed(r.seg, end, r.want, rec.expire_at);
        let Some(addr) = Addr::new(r.seg, r.at) else {
            return Ok(true); // Not reached: a record starts at a multiple of 8 past 64.
        };
        self.install.issue(r.want, addr);
        let is_delete = rec.tombstone || is_expired(rec.expire_at, now.wall_s);
        let span = span_of(addr.offset(), rec.total_len);
        let (verify, reads) = self.begin_verify(probe, &rec.key);
        if let Verify::Done { old } = verify {
            self.install_replayed(probe, old, addr, (!is_delete).then_some(span))?;
            self.install.mark_installed(r.want);
            return Ok(true);
        }
        self.locks.hold(lock);
        let op = self.ops.insert(Pending::Replay {
            probe,
            key: rec.key,
            is_delete,
            lsn: r.want,
            new_addr: addr,
            span,
            verify,
        });
        r.verify_reads += reads.len();
        self.submit_verify(op, &reads, out);
        Ok(true)
    }

    /// The chain is over: `r.seg`, whose bytes are in `r.held`, is not part of
    /// it. Sets the tail of the log, the segment table and the epoch of the new
    /// run, and writes its superblock (section 13.2 steps 5 to 8).
    fn end_replay(&mut self, r: Replay, now: Time, out: &mut Vec<Action>) {
        let expected_mark = r.want.saturating_sub(1);
        if !self.install.uninstalled().is_empty()
            || !self.install.installed().is_empty()
            || self.install.mark() != expected_mark
        {
            return self.fail(
                &format!(
                    "INV-11: replay ended with install_mark {} (want {expected_mark}), {} uninstalled, {} installed",
                    self.install.mark(),
                    self.install.uninstalled().len(),
                    self.install.installed().len()
                ),
                out,
            );
        }
        let Some(epoch) = r.sb.epoch.max(r.max_epoch).checked_add(1) else {
            return self.fail("the epochs of the store are used up", out);
        };
        // Two numbers: the superblock of this run and its mirror (D-38).
        let Some(last) = r.sb.sb_seq.checked_add(2) else {
            return self.fail("the superblock numbers of the store are used up", out);
        };
        let sb_seq = last - 1;
        let next_seg_seq = r.next_seg_seq.max(r.max_seg_seq.saturating_add(1));
        if next_seg_seq == u64::MAX {
            return self.fail("the segment numbers of the store are used up", out);
        }
        if let Some(bad) = r.table.iter().find(|e| e.seg_seq >= next_seg_seq) {
            let reason = format!(
                "checkpoint table entry for segment {} has seg_seq {} not below next_seg_seq {next_seg_seq}",
                bad.seg.0, bad.seg_seq
            );
            return self.fail(&reason, out);
        }
        self.stats.recover_replay_us = micros(r.began_ns, now);
        self.epoch = epoch;
        self.segs.set_epoch(epoch);
        self.segs.set_next_seg_seq(next_seg_seq);
        // The segment after the last one of the chain, or the first one of a
        // chain that has none: D0 writes over it whatever it holds.
        if !self.segs.restore_reserved(r.seg, Stream::D0) {
            return self.fail("the next D0 segment is already in use", out);
        }
        // `r.chain_seq` is the one of `r.seg`.
        let anew = (Addr::new(r.seg, SEG_HDR), None, r.chain_seq);
        let (at, reserved, chain_seq) = match r.chain.last() {
            None => anew,
            Some(&last) => match self.settle_tail(last, !r.is_at_start()) {
                (_, true) => anew,
                (tail, false) => (Addr::new(last, tail), Some(r.seg), r.chain_seq - 1),
            },
        };
        let Some(at) = at else {
            return self.fail("the D0 log has no tail", out);
        };
        self.d0 = Some(D0Log::resume(at, reserved, r.want, chain_seq, epoch));
        self.d0_base = match r.chain.first() {
            // The first LSN of its header when it holds the replay point, else the
            // first one replayed.
            Some(&seg) if !r.is_at_start() || r.start.is_inside() => {
                let first = self.segs.meta(seg).map_or(0, |m| m.first_lsn);
                (seg, first.saturating_sub(1))
            }
            _ => (r.start.seg, r.start.ckpt_lsn),
        };
        self.ckpt_replay = Some(r.start.seg);
        if let Err(reason) = self.restore_table(&r) {
            return self.fail(&reason, out);
        }
        if r.warm {
            let segs = &self.segs;
            self.index.remove_where(|_, slot| {
                slot.class() == Class::Cache
                    && !segs
                        .meta(slot.addr().seg())
                        .is_some_and(|m| matches!(m.stream, Stream::C(_)))
            });
        }
        if let Err(reason) = self.recount_live() {
            return self.fail(&reason, out);
        }
        self.restore_pending(&r.table, &r.chain);
        self.ckpt.d0_bytes = self.replayed_bytes(&r);
        // Only the last segment has an image; it is closing when it is full.
        let open = self.d0.as_ref().and_then(|d0| d0.open_seg());
        let last = r.chain.last().copied();
        self.d0_closing = last.filter(|&s| Some(s) != open).into_iter().collect();
        self.queue_durable_d0();

        let sb = Superblock {
            sb_seq,
            clean: false,
            wall_floor: self.wall_floor.max(now.wall_s),
            epoch,
            ..r.sb
        };
        self.write_superblock(&sb, out);
        self.boot = Some(Boot::Superblock {
            sb,
            mirrored: false,
        });
    }

    /// Puts the segments of the checkpoint's table back that the replay does not
    /// know better (section 13.5): the D0 segments before the replay segment, by
    /// `seg_seq`, the D1 and D2 segments, and on the warm path the cache segments. Every other one stays
    /// free. An error when a segment has another use already.
    fn restore_table(&mut self, r: &Replay) -> Result<(), String> {
        // When the replay segment was opened is asked of the table too, not of its
        // header: a run after the checkpoint may have opened it anew, with a larger
        // number than the D0 segments the table has after it. If it was not open yet,
        // every open or sealed D0 segment of the table is before it.
        let opened = |e: &SegEntry| e.stream == Stream::D0 && e.state != SegState::Reserved;
        let mut table = r.table.iter();
        let replay_seq = table
            .find(|e| e.seg == r.start.seg && opened(e))
            .map(|e| e.seg_seq);
        for e in &r.table {
            let last_lsn = match e.stream {
                Stream::D0 if opened(e) && replay_seq.is_none_or(|seq| e.seg_seq < seq) => {
                    r.start.ckpt_lsn
                }
                // Copies of the cleaner. What the last run wrote after `fill` counts for
                // nothing, so an open one is not appended to again.
                Stream::D1 | Stream::D2 if e.state != SegState::Reserved => r.start.ckpt_lsn,
                Stream::C(_) if r.warm => 0,
                _ => continue,
            };
            if !self.segs.restore_entry(e, last_lsn) {
                return Err(format!(
                    "segment {} of the checkpoint's table has two uses",
                    e.seg.0
                ));
            }
            if e.seg_seq == 0 {
                return Err(format!(
                    "segment {} of the checkpoint's table has seg_seq 0",
                    e.seg.0
                ));
            }
            if matches!(e.stream, Stream::C(_)) {
                self.close_cache_seg(e.seg);
            }
        }
        Ok(())
    }

    /// Counts `rec_live` of every SSD segment again from the slots, in one pass
    /// (section 13.5). An error when a slot points at no place its class may be in
    /// (INV-7): past the tail of the log, for one, there is nothing, and a slot
    /// there names a durable record that is lost.
    fn recount_live(&mut self) -> Result<(), String> {
        let mut live = vec![0u32; self.segs.ssd_segs() as usize];
        let mut astray = None;
        let segs = &self.segs;
        self.index.for_each_slot(|_, slot| {
            let addr = slot.addr();
            let known = segs.meta(addr.seg()).is_some_and(|m| {
                let stream = match slot.class() {
                    Class::Durable => {
                        matches!(m.stream, Stream::D0 | Stream::D1 | Stream::D2)
                    }
                    Class::Cache => matches!(m.stream, Stream::C(_)),
                };
                stream
                    && m.state != SegState::Reserved
                    && addr
                        .offset()
                        .checked_add(REC_MIN)
                        .is_some_and(|end| end <= m.fill)
            });
            match live.get_mut(addr.seg().0 as usize) {
                Some(n) if known => *n += 1,
                _ => astray = astray.or(Some(slot)),
            }
        });
        if let Some(slot) = astray {
            let (addr, class) = (slot.addr(), slot.class());
            return Err(format!(
                "INV-7: after the replay a {class:?} slot points at offset {} of segment {}, \
                 where no such record is",
                addr.offset(),
                addr.seg().0
            ));
        }
        for (id, n) in (0..).zip(live) {
            self.segs.set_live(SegId(id), n);
        }
        Ok(())
    }

    /// Bytes of the log from the replay point to the tail: what D0 has written
    /// since the checkpoint, so that a store that crashes often still gets its
    /// next one.
    fn replayed_bytes(&self, r: &Replay) -> u64 {
        let ends = r.chain.iter().filter_map(|&seg| self.segs.meta(seg));
        let written: u64 = ends.map(|m| u64::from(m.flushed)).sum();
        written.saturating_sub(u64::from(r.start.off))
    }

    /// Makes `seg`, the last segment of the chain, end after its last accepted
    /// record, rounded up to a block, or where it ends already when none was
    /// `accepted`. The image is zeroed from there on, so that the padding of later
    /// commits carries no old byte to the disk. The segment is open again, unless
    /// that leaves no room in it. Returns its new `fill` and whether it is full.
    fn settle_tail(&mut self, seg: SegId, accepted: bool) -> (u32, bool) {
        let Some(meta) = self.segs.meta_mut(seg) else {
            return (SEG_HDR, false); // Not reached: the chain is in the table.
        };
        if let Some(SegImage::Mutable(buf)) = meta.image.as_mut() {
            buf.as_mut_slice()[meta.fill as usize..].fill(0);
        }
        // Without an accepted record the end is the replay point, which is at a
        // block (`lost_replay_point`), or at offset 64. There only the header
        // counts, and `flushed` is 0: its block goes to disk again with the first
        // commit.
        let full = meta.flushed >= SEG_SIZE;
        let fill = if accepted && !full {
            meta.flushed
        } else {
            meta.fill
        };
        if !full {
            self.segs.unseal(seg);
            if let Some(meta) = self.segs.meta_mut(seg) {
                meta.fill = fill;
            }
        }
        (fill, full)
    }

    /// The superblock of the new run is written: sync it.
    pub(crate) fn superblock_written(&mut self, out: &mut Vec<Action>) {
        let io = self.io.alloc(IoPurpose::SbSync);
        out.push(Action::Sync { io });
    }

    /// The superblock of the new run is durable. After the first copy the same
    /// superblock goes over the other one (D-38); after the second, both carry
    /// the new epoch and one checkpoint, and the shard is open.
    pub(crate) fn superblock_synced(&mut self, now: Time, out: &mut Vec<Action>) {
        // From here on it is the one a checkpoint replaces.
        match self.boot.take() {
            Some(Boot::Superblock {
                mut sb,
                mirrored: false,
            }) => {
                // Does not overflow: `end_replay` asked for both numbers.
                sb.sb_seq += 1;
                self.write_superblock(&sb, out);
                self.boot = Some(Boot::Superblock { sb, mirrored: true });
                return;
            }
            Some(Boot::Superblock { sb, .. }) => self.sb = Some(sb),
            _ => return self.fail("a superblock synced that no opening wrote", out),
        }
        self.ckpt.last_ns = now.mono_ns;
        self.stats.recover_total_us = micros(self.opened_ns, now);
        if self.shutdown_seen {
            self.begin_draining();
        } else {
            self.phase = Phase::Ready;
        }
        // Segments no longer in use may still hold data of the last run.
        for (first, count) in self.segs.free_ranges() {
            out.push(Action::Trim {
                offset: ssd_offset(first, 0),
                len: u64::from(count) * u64::from(SEG_SIZE),
            });
        }
    }
}

/// The part of the store id that segment headers carry and record CRCs cover.
fn short_store_id(sb: &Superblock) -> u64 {
    let [a, b, c, d, e, f, g, h, ..] = sb.store_id;
    u64::from_le_bytes([a, b, c, d, e, f, g, h])
}

/// Microseconds from `from_ns` to `now`.
fn micros(from_ns: u64, now: Time) -> u64 {
    now.mono_ns.saturating_sub(from_ns) / 1_000
}

/// `rest`, the bytes of a segment from offset `at` on, is 0 up to the end of the
/// block of `at`.
fn rest_of_block_is_zero(rest: &[u8], at: u32) -> bool {
    let to_block_end = (BLOCK - at % BLOCK) as usize;
    rest.iter().take(to_block_end).all(|&b| b == 0)
}

/// Whether the read of the whole record of `slot` stays inside its segment.
fn slot_read_fits(slot: Slot) -> bool {
    let addr = slot.addr();
    let (offset, len) = cold_range(addr, slot.span());
    offset + u64::from(len) <= ssd_offset(addr.seg(), SEG_SIZE)
}

/// The image of a segment.
fn image_of(segs: &SegTab, seg: SegId) -> Option<&[u8]> {
    segs.meta(seg)?.image.as_ref().map(SegImage::bytes)
}

/// The image of a segment being rebuilt.
fn image_mut(segs: &mut SegTab, seg: SegId) -> Option<&mut [u8]> {
    match segs.meta_mut(seg)?.image.as_mut()? {
        SegImage::Mutable(buf) => Some(buf.as_mut_slice()),
        SegImage::Frozen(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{DiskView, IoBuf};
    use crate::consts::NONE_U32;
    use crate::record::{encode, RecordSpec};

    const STORE_ID: [u8; 16] = [7; 16];

    fn replay(want: Lsn) -> Replay {
        let sb = Superblock {
            shard_id: 0,
            nshards: 1,
            store_id: STORE_ID,
            hash_seed: 0,
            ssd_segs: 40,
            nbuckets: 1,
            sb_seq: 1,
            clean: false,
            ckpt_first_seg: None,
            d0_first_seg: SegId(0),
            ckpt_lsn: 0,
            wall_floor: 0,
            epoch: 1,
        };
        Replay {
            want,
            ..Replay::new(sb.clone(), ReplayStart::of_log(&sb))
        }
    }

    /// A segment image with records of the given offset, LSN, epoch and length.
    fn image(records: &[(u32, Lsn, u32, u32)]) -> Vec<u8> {
        let crc = RecordCrc::new(u64::from_le_bytes([7; 8]));
        let mut image = vec![0; SEG_SIZE as usize];
        for &(at, lsn, epoch, len) in records {
            let value = vec![1; len as usize - REC_HDR as usize - 8];
            let spec = RecordSpec {
                lsn,
                epoch,
                expire_at: NONE_U32,
                class: Class::Durable,
                tombstone: false,
                home: None,
                key: b"8 bytes!",
                value: &value,
            };
            assert_eq!(encode(&spec, &crc, &mut image[at as usize..]), len);
        }
        image
    }

    // D-25: two commits, and nothing else, prove that the first was durable.
    #[test]
    fn only_a_boundary_between_two_commits_is_proof() {
        const B: u32 = BLOCK;
        type Case = (&'static str, Vec<(u32, Lsn, u32, u32)>, Option<Lsn>);
        let cases: [Case; 12] = [
            ("nothing", vec![], None),
            ("one record", vec![(B, 9, 1, 80)], None),
            (
                "two commits",
                vec![(B, 9, 1, 80), (2 * B, 10, 1, 80)],
                Some(9),
            ),
            (
                "the second record of a commit",
                vec![(B, 8, 1, 80), (B + 80, 9, 1, 80), (2 * B, 10, 1, 80)],
                Some(9),
            ),
            (
                "over several blocks",
                vec![(3 * B, 9, 1, 2 * B + 8), (6 * B, 10, 1, 80)],
                Some(9),
            ),
            (
                "at the end of the segment",
                vec![(SEG_SIZE - 2 * B, 9, 1, 80), (SEG_SIZE - B, 10, 1, B)],
                Some(9),
            ),
            (
                "one commit",
                vec![
                    (B, 9, 1, B - 80),
                    (2 * B - 80, 10, 1, 80 + 8),
                    (2 * B + 8, 11, 1, 80),
                ],
                None,
            ),
            (
                "no padding between them",
                vec![(B, 9, 1, B), (2 * B, 10, 1, 80)],
                None,
            ),
            (
                "a block between them",
                vec![(B, 9, 1, 80), (3 * B, 10, 1, 80)],
                None,
            ),
            ("a gap", vec![(B, 9, 1, 80), (2 * B, 11, 1, 80)], None),
            ("two runs", vec![(B, 9, 1, 80), (2 * B, 10, 2, 80)], None),
            ("replayed", vec![(B, 4, 1, 80), (2 * B, 5, 1, 80)], None),
        ];
        for (name, records, want) in cases {
            let image = image(&records);
            assert_eq!(replay(5).durable_after(&image, SEG_HDR), want, "{name}");
        }
        // Up to the LSN wanted: the last one replayed is no loss, the next is.
        let two = image(&[(B, 9, 1, 80), (2 * B, 10, 1, 80)]);
        assert_eq!(replay(9).durable_after(&two, SEG_HDR), Some(9));
        assert_eq!(replay(10).durable_after(&two, SEG_HDR), None);
        // Not before `from`, and nothing at the ends of the image.
        assert_eq!(replay(5).durable_after(&two, B + 80), None);
        assert_eq!(replay(5).durable_after(&two, SEG_SIZE), None);
        assert_eq!(replay(5).durable_after(&[], SEG_HDR), None);
    }

    // Section 13.5: only records of the log before the replay point are counted,
    // not what a torn write of an earlier run left right behind one of them.
    #[test]
    fn a_stale_record_before_the_replay_point_is_not_counted() {
        for (name, lsn, epoch) in [
            ("an older run", 9, 1),
            ("a number already passed", 1, 2),
            ("a number past the checkpoint", 9, 2),
        ] {
            let image = image(&[
                (SEG_HDR, 1, 2, 80),
                (SEG_HDR + 80, lsn, epoch, 80),
                (BLOCK, 2, 2, 80),
            ]);
            let mut r = replay(3);
            r.start.off = BLOCK + 80;
            r.start.ckpt_lsn = 2;
            let before = r.walk_before(&image);
            assert_eq!((before.rec_total, before.bad_at), (2, None), "{name}");
        }
    }

    // Section 13.1: the epoch of a new run is above every epoch met in replay.
    #[test]
    fn the_new_epoch_is_above_every_accepted_record() {
        use crate::shard::testkit::{at, cfg, MemDisk, SSD_SEGS};

        let mut out = Vec::new();
        let format = crate::superblock::FormatConfig {
            shard_id: 0,
            nshards: 1,
            ssd_segs: SSD_SEGS,
            nbuckets: 64,
        };
        crate::superblock::format(&format, STORE_ID, 0, at(1000), &mut out);
        let mut disk = MemDisk::default();
        for action in &out {
            if let Action::Write {
                offset,
                buf: IoBuf::Owned(buf),
                ..
            } = action
            {
                disk.poke(*offset, buf.as_slice());
            }
        }
        // The second record does not start a block, so only the walk meets it.
        let mut log = image(&[(SEG_HDR, 1, 1, 80), (SEG_HDR + 80, 2, 5, 80)]);
        let header = crate::record::SegHeader {
            stream: Stream::D0,
            seg_id: SegId(0),
            created_s: 1000,
            seg_seq: 1,
            first_lsn: 1,
            next_seg: Some(SegId(1)),
            epoch: 1,
            store_id: u64::from_le_bytes([7; 8]),
            chain_seq: 1,
        };
        crate::record::encode_seg_header(&header, &mut log);
        disk.poke(ssd_offset(SegId(0), 0), &log);

        let mut config = cfg(crate::consts::RAM_SEGS_MIN_SSD);
        config.ram_only = false;
        let shard = reopen_on(&mut disk, config, at(1000), false);
        assert_eq!(shard.stats().recover_replayed, 2);
        assert_eq!(shard.epoch, 6);
    }

    /// Drives a `Shard::open` against `disk` until `Ready` or `Fatal`.
    fn reopen_on(
        disk: &mut crate::shard::testkit::MemDisk,
        cfg: crate::api::ShardConfig,
        now: Time,
        lifo: bool,
    ) -> Shard {
        let mut out = Vec::new();
        let mut shard = Shard::open(cfg, now, &mut out);
        let mut pending = std::collections::VecDeque::from(out);
        let mut writes = Vec::new();
        while let Some(action) = if lifo {
            pending.pop_back()
        } else {
            pending.pop_front()
        } {
            let mut next = Vec::new();
            match action {
                Action::Read { io, offset, len } => {
                    let mut buf = AlignedBuf::zeroed(len as usize).expect("buf");
                    buf.as_mut_slice()
                        .copy_from_slice(&disk.read_at(offset, len as usize));
                    shard.handle(
                        now,
                        crate::api::Event::ReadDone {
                            io,
                            result: Ok(buf),
                        },
                        &mut next,
                    );
                }
                Action::Write {
                    io,
                    offset,
                    buf: IoBuf::Owned(buf),
                } => {
                    writes.push((offset, buf));
                    shard.handle(
                        now,
                        crate::api::Event::WriteDone { io, result: Ok(()) },
                        &mut next,
                    );
                }
                Action::Sync { io } => {
                    for (offset, buf) in writes.drain(..) {
                        disk.poke(offset, buf.as_slice());
                    }
                    shard.handle(
                        now,
                        crate::api::Event::SyncDone { io, result: Ok(()) },
                        &mut next,
                    );
                }
                Action::Trim { .. } | Action::WakeAt { .. } => {}
                Action::Fatal { reason } => panic!("unexpected Fatal during reopen: {reason}"),
                other => panic!("unexpected action: {other:?}"),
            }
            pending.extend(next);
        }
        assert_eq!(shard.phase(), Phase::Ready);
        shard
    }

    // T-6.1 acceptance 5: no record accepted -> install_mark == ckpt_lsn and
    // next_lsn == ckpt_lsn + 1.
    #[test]
    fn recovery_with_no_accepted_records_sets_mark_to_ckpt_lsn() {
        use crate::shard::testkit::{at, MemDisk};

        let now = at(1000);
        let mut disk = MemDisk::default();
        let sb_cfg = crate::superblock::FormatConfig {
            shard_id: 0,
            nshards: 1,
            ssd_segs: crate::shard::testkit::SSD_SEGS,
            nbuckets: 64,
        };
        let mut fmt_out = Vec::new();
        crate::superblock::format(
            &sb_cfg,
            [1; 16],
            crate::shard::testkit::SEED,
            now,
            &mut fmt_out,
        );
        for act in fmt_out {
            if let Action::Write {
                offset,
                buf: IoBuf::Owned(buf),
                ..
            } = act
            {
                disk.poke(offset, buf.as_slice());
            }
        }
        let mut cfg = crate::shard::testkit::cfg(crate::consts::RAM_SEGS_MIN_SSD);
        cfg.ram_only = false;
        let shard = reopen_on(&mut disk, cfg, now, false);
        assert_eq!(shard.ckpt_lsn(), 0);
        assert_eq!(shard.install_mark(), 0);
        assert_eq!(shard.d0.as_ref().expect("d0").next_lsn(), 1);
        assert!(shard.uninstalled_lsns().is_empty());
        assert!(shard.install.installed().is_empty());
        assert_eq!(shard.check_invariants(&disk), Ok(()));
        assert_eq!(shard.check_quick(&disk), Ok(()));

        // Also check non-zero ckpt_lsn in Replay::new.
        let sb = Superblock {
            ckpt_lsn: 40,
            shard_id: 0,
            nshards: 1,
            store_id: STORE_ID,
            hash_seed: 0,
            ssd_segs: 40,
            nbuckets: 1,
            sb_seq: 1,
            clean: false,
            ckpt_first_seg: None,
            d0_first_seg: SegId(0),
            wall_floor: 0,
            epoch: 1,
        };
        let start = ReplayStart {
            ckpt_lsn: 40,
            ..ReplayStart::of_log(&sb)
        };
        let r = Replay::new(sb, start);
        assert_eq!(r.want, 41);
    }

    // T-6.1 acceptance 5: recovery with accepted records (including expired,
    // delete of absent key, out-of-order async verify reads, and hitting
    // REPLAY_READS_MAX) ends with install_mark == last accepted LSN.
    #[test]
    fn recovery_with_accepted_records_advances_mark_to_last_lsn() {
        let mut rig = crate::shard::testkit::D0Rig::new();

        // Write durable PUTs across two segments so replay has cold verify reads,
        // plus an expired PUT and a DELETE of an absent key.
        let big = vec![0x5Au8; crate::consts::VAL_MAX];
        for i in 0..10u32 {
            let k = format!("k{i:02}");
            assert_eq!(
                rig.req(crate::shard::testkit::dput(k.as_bytes(), &big, 0)),
                crate::api::Response::Ok
            );
        }
        assert_eq!(
            rig.req(crate::shard::testkit::dput(b"exp", b"soon", 5)),
            crate::api::Response::Ok
        );
        assert_eq!(
            rig.req(crate::shard::testkit::ddel(b"absent")),
            crate::api::Response::Ok
        );
        // Overwrite keys in segment 0 after filling into segment 1 so replay
        // issues cold verification reads.
        for i in 0..5u32 {
            let k = format!("k{i:02}");
            assert_eq!(
                rig.req(crate::shard::testkit::dput(k.as_bytes(), b"v2", 0)),
                crate::api::Response::Ok
            );
        }
        let last_lsn = rig.next_lsn() - 1;

        // Reopen after expiry time so "exp" takes the expired-record path during replay.
        let mut cfg = crate::shard::testkit::cfg(crate::consts::RAM_SEGS_MIN_SSD);
        cfg.ram_only = false;
        let later = crate::shard::testkit::at(1010);
        // Complete reads in LIFO order to exercise out-of-order replay installs.
        let shard = reopen_on(&mut rig.disk, cfg, later, true);
        assert_eq!(shard.phase(), Phase::Ready);
        assert_eq!(shard.install_mark(), last_lsn);
        assert_eq!(shard.d0.as_ref().expect("d0").next_lsn(), last_lsn + 1);
        assert_eq!(shard.stats().recover_replayed, last_lsn);
        assert!(shard.uninstalled_lsns().is_empty());
        assert!(shard.install.installed().is_empty());
        assert_eq!(shard.check_invariants(&rig.disk), Ok(()));
        assert_eq!(shard.check_quick(&rig.disk), Ok(()));
    }

    // D-38: the opening leaves its superblock in both copies, so the loss of either
    // one does not make the next run use the same epoch again (INV-6).
    #[test]
    fn the_loss_of_either_superblock_copy_keeps_the_epoch() {
        use crate::shard::testkit::{at, cfg, dput, D0Rig};
        use crate::superblock::superblock_offset;

        let mut rig = D0Rig::new();
        assert_eq!(rig.req(dput(b"k", b"v", 0)), crate::api::Response::Ok);
        let mut cfg = cfg(crate::consts::RAM_SEGS_MIN_SSD);
        cfg.ram_only = false;
        // The rig has no superblock on its disk: put one there.
        let mut sb = rig.shard.sb.clone().expect("a superblock");
        for seq in [1, 2] {
            sb.sb_seq = seq;
            let mut bytes = [0; 4096];
            crate::superblock::encode_superblock(&sb, &mut bytes);
            rig.disk.poke(superblock_offset(seq), &bytes);
        }
        let mut last = reopen_on(&mut rig.disk, cfg.clone(), at(1000), false);
        for lost in [0, 4096, 0] {
            let epoch = last.epoch;
            for copy in [0, 4096] {
                let on_disk = decode_superblock_at(&rig.disk.read_at(copy, 4096), copy);
                assert_eq!(on_disk.expect("valid").epoch, epoch);
            }
            rig.disk.poke(lost, &[0; 4096]);
            last = reopen_on(&mut rig.disk, cfg.clone(), at(1000), false);
            assert_eq!(last.epoch, epoch + 1);
            assert_eq!(last.install_mark(), 1);
            assert_eq!(last.check_invariants(&rig.disk), Ok(()));
        }
    }

    #[test]
    fn no_checkpoint_oversized_nbuckets_is_refused_before_allocating_index() {
        use crate::shard::testkit::{at, MemDisk};
        use crate::superblock::encode_superblock;

        let now = at(1000);
        let mut disk = MemDisk::default();
        let sb_base = Superblock {
            shard_id: 0,
            nshards: 1,
            store_id: STORE_ID,
            hash_seed: 1,
            ssd_segs: 64,
            nbuckets: u32::MAX,
            sb_seq: 1,
            clean: false,
            ckpt_first_seg: None,
            d0_first_seg: SegId(0),
            ckpt_lsn: 0,
            wall_floor: 0,
            epoch: 0,
        };
        let mut raw = [0u8; SB_SIZE as usize];
        encode_superblock(&sb_base, &mut raw);
        disk.poke(0, &raw);
        let sb2 = Superblock {
            sb_seq: 2,
            ..sb_base
        };
        encode_superblock(&sb2, &mut raw);
        disk.poke(SB_SIZE, &raw);

        let mut cfg = crate::shard::testkit::cfg(crate::consts::RAM_SEGS_MIN_SSD);
        cfg.ram_only = false;
        let mut out = Vec::new();
        let mut shard = Shard::open(cfg, now, &mut out);
        let mut pending = std::collections::VecDeque::from(out);
        let mut fatal = None;
        let mut read_past_sb = false;
        while let Some(act) = pending.pop_front() {
            let mut next = Vec::new();
            match act {
                Action::Read { io, offset, len } => {
                    if offset >= crate::consts::SEG_BASE {
                        read_past_sb = true;
                        break;
                    }
                    let mut buf = AlignedBuf::zeroed(len as usize).expect("buf");
                    buf.as_mut_slice()
                        .copy_from_slice(&disk.read_at(offset, len as usize));
                    shard.handle(
                        now,
                        crate::api::Event::ReadDone {
                            io,
                            result: Ok(buf),
                        },
                        &mut next,
                    );
                }
                Action::Fatal { reason } => fatal = Some(reason),
                _ => {}
            }
            pending.extend(next);
        }
        assert!(!read_past_sb);
        let reason = fatal.expect("must refuse oversized nbuckets without checkpoint");
        assert!(reason.contains("nbuckets"), "{reason}");
        assert_eq!(shard.phase(), Phase::Stopped);
    }
}
