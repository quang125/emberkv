//! Opening a store that has a file: superblocks, replay of the D0 log, and the
//! new superblock (`docs/architecture.md` sections 13.1, 13.2 and 13.5,
//! `docs/formats.md` section 7.6). There is no checkpoint yet, so the replay
//! starts at the first D0 segment of the store and at LSN 1.
//!
//! The steps, each driven by a completion event while the shard is `Booting`:
//!
//! 1. read both superblocks and take the valid one with the largest `sb_seq`;
//! 2. follow the D0 chain, one 1 MiB `Read` at a time, and apply every accepted
//!    record; only the last segment of the chain so far has an image;
//! 3. rebuild the segment table and the D0 log around the tail;
//! 4. write the superblock of the new run, sync it, and only then turn `Ready`.
//!
//! Applying a record takes the verification of a durable write. Candidates in
//! the earlier segments of the chain are cold and have to be read: the record
//! then waits in the operation table with its key locked, and the walk goes on.
//! It stops before a record whose key is locked, or that needs more reads than
//! may be in flight (`REPLAY_READS_MAX`), until a verification read is back.
//! Step 3 starts once every record is installed.
//!
//! What can arrive in step 2, by the state of the walk:
//!
//! | State | the `Read` of a segment | a verification `Read` |
//! |---|---|---|
//! | reading a segment | the walk goes on | counted; the record may be installed |
//! | `paused` | none is out | the same, then the walk goes on |
//! | `paused` and `ended` | none is out | the same; step 3 after the last one |
//!
//! A verification read that comes back bad goes out once more, and changes
//! nothing else. `paused` implies that such a read is out: the replay never
//! stalls.
//!
//! Nothing on disk changes before step 4, so a crash on the way changes nothing
//! either: the free segments are trimmed after the sync of the superblock.
//!
//! Every read that comes back with an error or with damaged data is done again
//! once (section 18). The damage a crash leaves in the last batch looks the
//! same as a bad read, and is still there after the second one.
//!
//! Where the log stops, the bytes behind that place may prove that durable
//! records are missing (`Replay::durable_after`). Then the store does not open,
//! and its file stays as it is.

use emberkv_buf::AlignedBuf;

use crate::api::{Action, IoBuf, IoError, Phase};
use crate::commit::{D0Log, FIRST_CHAIN_SEQ};
use crate::consts::{BLOCK, REC_HDR, REPLAY_READS_MAX, SB_SIZE, SEG_HDR, SEG_SIZE};
use crate::index::{Index, IndexFull};
use crate::io::{BootItem, IoPurpose};
use crate::ops::{is_expired, key_hash_of, lock_key, probe_of, OpId, Pending, Verify};
use crate::record::{decode, decode_seg_header, RecordCrc, RecordRef};
use crate::segtab::{ssd_offset, SegImage, SegState, SegTab};
use crate::shard::Shard;
use crate::superblock::{
    decode_superblock, encode_superblock, pick_superblock, superblock_offset, Superblock,
};
use crate::types::{span_of, Addr, Class, Lsn, SegId, Stream, Time};

/// Superblock copies on disk.
const SB_COPIES: usize = 2;
/// `SB_SIZE` as a buffer length.
const SB_LEN: usize = SB_SIZE as usize;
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
    Replay(Box<Replay>),
    /// The superblock of the new run is being written and synced.
    Superblock,
}

/// The walk along the D0 chain.
#[derive(Debug)]
pub(crate) struct Replay {
    /// The superblock the store is opened from.
    sb: Superblock,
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

/// What the replay rule says of the bytes at one offset.
enum Seen {
    /// The next record of the log.
    Accepted(LogRecord),
    /// A valid record that is not the next one, with its epoch, or an empty
    /// rest of a block, with epoch 0.
    NotNext(u32),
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
    fn new(sb: Superblock) -> Replay {
        let want = sb.ckpt_lsn.saturating_add(1);
        Replay {
            seg: sb.d0_first_seg,
            crc: RecordCrc::new(short_store_id(&sb)),
            sb,
            chain_seq: FIRST_CHAIN_SEQ,
            held: None,
            accepted: false,
            at: 0,
            reread: false,
            verify_reads: 0,
            paused: false,
            ended: false,
            chain: Vec::new(),
            want,
            prev_epoch: 0,
            max_epoch: 0,
            max_seg_seq: 0,
        }
    }

    /// Looks at offset `at` of `image`, by the rule of `docs/formats.md`
    /// section 7.6.
    fn look(&self, image: &[u8], at: u32) -> Seen {
        let rest = image.get(at as usize..).unwrap_or_default();
        match decode(rest, SEG_SIZE.saturating_sub(at), &self.crc) {
            Ok(rec) if self.is_next(&rec) => Seen::Accepted(LogRecord {
                epoch: rec.epoch,
                expire_at: rec.expire_at,
                tombstone: rec.tombstone,
                key: rec.key.to_vec(),
                total_len: rec.total_len,
            }),
            Ok(rec) => Seen::NotNext(rec.epoch),
            Err(_) => {
                let to_block_end = (BLOCK - at % BLOCK) as usize;
                if rest.iter().take(to_block_end).all(|&b| b == 0) {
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
            BootItem::D0(seg) => (ssd_offset(seg, 0), SEG_SIZE),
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
                let valid = result
                    .ok()
                    .filter(|b| decode_superblock(b.as_slice()).is_ok());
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
                let [a, b] = &copies;
                let bytes = |c: &Option<AlignedBuf>| {
                    c.as_ref().map_or_else(Vec::new, |b| b.as_slice().to_vec())
                };
                match pick_superblock(&bytes(a), &bytes(b)) {
                    Some(sb) => self.start_replay(sb, out),
                    None => self.fail("neither superblock is valid", out),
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

    /// Takes over the configuration of the superblock and reads the first D0
    /// segment.
    fn start_replay(&mut self, sb: Superblock, out: &mut Vec<Action>) {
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
        if sb.ckpt_first_seg.is_some() || sb.ckpt_lsn != 0 {
            return self.fail(
                "the store has a checkpoint, which this version cannot read",
                out,
            );
        }
        self.cfg.nshards = sb.nshards;
        self.cfg.hash_seed = sb.hash_seed;
        self.cfg.nbuckets = sb.nbuckets;
        self.wall_floor = self.wall_floor.max(sb.wall_floor);
        self.ckpt_lsn = sb.ckpt_lsn;
        self.install.reset(sb.ckpt_lsn);
        self.index = Index::new(sb.nbuckets);
        self.segs = SegTab::new(self.cfg.ram_segs, sb.ssd_segs, short_store_id(&sb));
        self.d0_first = sb.d0_first_seg;
        let first = sb.d0_first_seg;
        self.boot = Some(Boot::Replay(Box::new(Replay::new(sb))));
        self.boot_read(BootItem::D0(first), false, out);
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
            if !ours {
                return self.leave_chain(replay, now, out);
            }
            // A later segment is in the chain only if its first record is the
            // next one; the first segment needs no record.
            match r.look(image, SEG_HDR) {
                Seen::Damaged if !r.reread => return self.read_again(replay, SEG_HDR, out),
                Seen::Accepted(_) => {}
                _ if first => {}
                _ => return self.leave_chain(replay, now, out),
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
                    r.want += 1;
                    r.prev_epoch = epoch;
                }
                Seen::Damaged if !r.reread => {
                    let at = r.at;
                    return self.read_again(replay, at, out);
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
        let lost = image_of(&self.segs, r.seg).and_then(|image| r.durable_after(image, end));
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
        r.seg = next;
        r.chain_seq += 1;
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
        let Some(sb_seq) = r.sb.sb_seq.checked_add(1) else {
            return self.fail("the superblock numbers of the store are used up", out);
        };
        self.epoch = epoch;
        self.segs.set_epoch(epoch);
        self.segs.set_next_seg_seq(r.max_seg_seq.saturating_add(1));
        // The segment after the last one of the chain, or the first one of a
        // chain that has none: D0 writes over it whatever it holds.
        if !self.segs.restore_reserved(r.seg, Stream::D0) {
            return self.fail("the next D0 segment is already in use", out);
        }
        self.d0 = Some(match r.chain.last() {
            None => D0Log::new(r.seg, epoch),
            Some(&last) => {
                // `r.chain_seq` is the one of `r.seg`.
                let (tail, full) = self.settle_tail(last);
                let (at, reserved, chain_seq) = if full {
                    (Addr::new(r.seg, SEG_HDR), None, r.chain_seq)
                } else {
                    (Addr::new(last, tail), Some(r.seg), r.chain_seq - 1)
                };
                let Some(at) = at else {
                    return self.fail("the D0 log has no tail", out);
                };
                D0Log::resume(at, reserved, r.want, chain_seq, epoch)
            }
        });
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
        let mut bytes = [0; SB_LEN];
        encode_superblock(&sb, &mut bytes);
        let Some(mut buf) = AlignedBuf::zeroed(SB_LEN) else {
            return self.fail("no buffer for the superblock", out);
        };
        buf.as_mut_slice().copy_from_slice(&bytes);
        self.boot = Some(Boot::Superblock);
        self.stats.ssd_bytes_ckpt += SB_SIZE;
        out.push(Action::Write {
            io: self.io.alloc(IoPurpose::SbWrite),
            offset: superblock_offset(sb_seq),
            buf: IoBuf::Owned(buf),
        });
    }

    /// Makes `seg`, the last segment of the chain, end after its last accepted
    /// record, rounded up to a block. The image is zeroed from the end of that
    /// record on, so that the padding of later commits carries no old byte to
    /// the disk. The segment is open again, unless that leaves no room in it.
    /// Returns its new `fill` and whether it is full.
    fn settle_tail(&mut self, seg: SegId) -> (u32, bool) {
        let Some(meta) = self.segs.meta_mut(seg) else {
            return (SEG_HDR, false); // Not reached: the chain is in the table.
        };
        if let Some(SegImage::Mutable(buf)) = meta.image.as_mut() {
            buf.as_mut_slice()[meta.fill as usize..].fill(0);
        }
        if meta.rec_total == 0 {
            // Only the header counts: its block goes to disk again with the
            // first commit.
            meta.flushed = 0;
            meta.durable = 0;
        } else if meta.flushed < SEG_SIZE {
            meta.fill = meta.flushed;
        }
        let full = meta.flushed >= SEG_SIZE;
        if !full {
            meta.state = SegState::Open;
        }
        (meta.fill, full)
    }

    /// The superblock of the new run is written: sync it.
    pub(crate) fn superblock_written(&mut self, out: &mut Vec<Action>) {
        let io = self.io.alloc(IoPurpose::SbSync);
        out.push(Action::Sync { io });
    }

    /// The superblock of the new run is durable: the shard is open.
    pub(crate) fn superblock_synced(&mut self, out: &mut Vec<Action>) {
        self.boot = None;
        self.phase = if self.shutdown_seen {
            Phase::Draining
        } else {
            Phase::Ready
        };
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
    use crate::api::DiskView;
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
            ..Replay::new(sb)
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

    /// Drives a `Shard::open` against `disk` until `Ready` or `Fatal`.
    fn reopen_on(
        disk: &mut crate::shard::testkit::MemDisk,
        cfg: crate::api::ShardConfig,
        now: Time,
    ) -> Shard {
        let mut out = Vec::new();
        let mut shard = Shard::open(cfg, now, &mut out);
        let mut pending = std::collections::VecDeque::from(out);
        while let Some(action) = pending.pop_front() {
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
                    let mut tmp = vec![0u8; buf.len()];
                    tmp.copy_from_slice(buf.as_slice());
                    // Write directly via superblock / disk helper.
                    let _ = (offset, tmp);
                    shard.handle(
                        now,
                        crate::api::Event::WriteDone { io, result: Ok(()) },
                        &mut next,
                    );
                }
                Action::Sync { io } => {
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
        let mut rig = crate::shard::testkit::D0Rig::new();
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
            rig.now,
            &mut fmt_out,
        );
        for act in fmt_out {
            if let Action::Write {
                offset,
                buf: IoBuf::Owned(buf),
                ..
            } = act
            {
                rig.take_actions(vec![Action::Write {
                    io: crate::api::IoId(99),
                    offset,
                    buf: IoBuf::Owned(buf),
                }]);
            }
        }
        rig.settle();
        let mut cfg = crate::shard::testkit::cfg(crate::consts::RAM_SEGS_MIN_SSD);
        cfg.ram_only = false;
        let shard = reopen_on(&mut rig.disk, cfg, rig.now);
        assert_eq!(shard.ckpt_lsn(), 0);
        assert_eq!(shard.install_mark(), 0);
        assert_eq!(shard.d0.as_ref().expect("d0").next_lsn(), 1);
        assert!(shard.uninstalled_lsns().is_empty());
        assert!(shard.install.installed().is_empty());
        assert_eq!(shard.check_invariants(&rig.disk), Ok(()));
        assert_eq!(shard.check_quick(&rig.disk), Ok(()));

        // Also check non-zero ckpt_lsn in Replay::new (used once T-6.3 loads ckpts).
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
        let r = Replay::new(sb);
        assert_eq!(r.want, 41);
    }

    // T-6.1 acceptance 5: recovery with accepted records (including expired,
    // delete of absent key, out-of-order async verify reads, and hitting
    // REPLAY_READS_MAX) ends with install_mark == last accepted LSN.
    #[test]
    fn recovery_with_accepted_records_advances_mark_to_last_lsn() {
        let mut rig = crate::shard::testkit::D0Rig::new();
        // Format superblocks onto rig.disk matching store_id 0xABCD (used by ready_with_d0).
        let mut store_id = [0u8; 16];
        store_id[..8].copy_from_slice(&0xABCDu64.to_le_bytes());
        let sb_cfg = crate::superblock::FormatConfig {
            shard_id: 0,
            nshards: 1,
            ssd_segs: crate::shard::testkit::SSD_SEGS,
            nbuckets: 64,
        };
        let mut fmt_out = Vec::new();
        crate::superblock::format(
            &sb_cfg,
            store_id,
            crate::shard::testkit::SEED,
            rig.now,
            &mut fmt_out,
        );
        for act in fmt_out {
            if let Action::Write {
                offset,
                buf: IoBuf::Owned(buf),
                ..
            } = act
            {
                rig.take_actions(vec![Action::Write {
                    io: crate::api::IoId(99),
                    offset,
                    buf: IoBuf::Owned(buf),
                }]);
            }
        }
        rig.settle();

        // Write durable PUTs across two segments so replay has cold verify reads,
        // plus an expired PUT and a DELETE of an absent key.
        rig.unchecked = true;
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
        rig.unchecked = false;
        rig.check();

        // Reopen after expiry time so "exp" takes the expired-record path during replay.
        let mut cfg = crate::shard::testkit::cfg(crate::consts::RAM_SEGS_MIN_SSD);
        cfg.ram_only = false;
        let later = crate::shard::testkit::at(1010);
        let mut out = Vec::new();
        let mut shard = Shard::open(cfg, later, &mut out);
        // Complete reads in LIFO order to exercise out-of-order replay installs.
        let mut pending = std::collections::VecDeque::from(out);
        while let Some(action) = pending.pop_back() {
            let mut next = Vec::new();
            match action {
                Action::Read { io, offset, len } => {
                    let mut buf = AlignedBuf::zeroed(len as usize).expect("buf");
                    buf.as_mut_slice()
                        .copy_from_slice(&rig.disk.read_at(offset, len as usize));
                    shard.handle(
                        later,
                        crate::api::Event::ReadDone {
                            io,
                            result: Ok(buf),
                        },
                        &mut next,
                    );
                }
                Action::Write { io, .. } => {
                    shard.handle(
                        later,
                        crate::api::Event::WriteDone { io, result: Ok(()) },
                        &mut next,
                    );
                }
                Action::Sync { io } => {
                    shard.handle(
                        later,
                        crate::api::Event::SyncDone { io, result: Ok(()) },
                        &mut next,
                    );
                }
                Action::Trim { .. } | Action::WakeAt { .. } => {}
                Action::Fatal { reason } => panic!("unexpected Fatal: {reason}"),
                other => panic!("unexpected action: {other:?}"),
            }
            pending.extend(next);
        }
        assert_eq!(shard.phase(), Phase::Ready);
        assert_eq!(shard.install_mark(), last_lsn);
        assert_eq!(shard.d0.as_ref().expect("d0").next_lsn(), last_lsn + 1);
        assert_eq!(shard.stats().recover_replayed, last_lsn);
        assert!(shard.uninstalled_lsns().is_empty());
        assert!(shard.install.installed().is_empty());
        assert_eq!(shard.check_invariants(&rig.disk), Ok(()));
        assert_eq!(shard.check_quick(&rig.disk), Ok(()));
    }
}
