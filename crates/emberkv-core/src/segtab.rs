//! Segment table and the RAM segment store (`docs/architecture.md` sections
//! 7.1 to 7.3 and 8.1): allocate and hold SSD segments and segments that live
//! only in RAM, and the FIFO queues of sealed segments.

use std::collections::{BTreeSet, VecDeque};
use std::rc::Rc;

use emberkv_buf::AlignedBuf;

use crate::ckpt_format::SegEntry;
use crate::cleaner::{dest_stream, is_candidate, score_segment};
use crate::consts::{
    BLOCK, LOW_WATER_MIN_SEGS, LOW_WATER_PCT, MAX_SSD_SEGS, NONE_U32, RAM_SEG_BASE,
    RESERVE_CACHE_SEGS, RESERVE_CLEAN_SEGS, RESERVE_DELETE_SEGS, RESERVE_PUT_SEGS, SEG_BASE,
    SEG_HDR, SEG_ID_BITS, SEG_SIZE,
};
use crate::record::{
    decode, decode_seg_header, encode, encode_seg_header, encoded_len, record_len, RecordCrc,
    RecordError, RecordRef, RecordSpec, SegHeader,
};
use crate::types::{Addr, Lsn, SegId, Stream, Time};

/// Most RAM-only segments a table can hold: their ids, from `RAM_SEG_BASE`
/// up, must fit in the `SEG_ID_BITS` bits of an address.
const RAM_SEGS_LIMIT: u32 = (1 << SEG_ID_BITS) - RAM_SEG_BASE;
/// Size of a segment image buffer.
const SEG_BYTES: usize = SEG_SIZE as usize;

// The bytes `N` counts (`docs/architecture.md` section 7.2): a main page with its
// entry header, an overflow slot, a table entry, and what is left over.
const CKPT_PAGE_BYTES: u64 = 4128;
const CKPT_SLOT_BYTES: u64 = 8;
const CKPT_ENTRY_BYTES: u64 = 32;
const CKPT_FIXED_BYTES: u64 = 4096;
/// `RESERVE_CKPT` is this many checkpoints...
const RESERVE_CKPT_ROUNDS: u32 = 2;
/// ...plus this many segments (`docs/architecture.md` section 7.2).
const RESERVE_CKPT_EXTRA: u32 = 2;

// Where the header of a hot copy holds what the checkpoint needs of it
// (`docs/formats.md` section 6). `record.rs` keeps the layout private; the test
// `hot_header_reads_what_encode_writes` ties these to it.
const HEAD_TOTAL_LEN: usize = 4;
const HEAD_FLAGS: usize = 22;
const HEAD_HOME: usize = 32;
/// `flags` bit 2: a hot copy, whose key follows the address of the original.
const FLAG_HOT_COPY: u8 = 1 << 2;

/// Unused tail up to this many bytes at the end of a sealed durable segment
/// counts as normal record-packing slack rather than reclaimable garbage.
/// Strictly larger than the largest record (8,480 bytes) plus one block of
/// alignment padding (4,096 bytes), so a naturally full segment is never copied
/// for no gain.
pub(crate) const FULL_TAIL_SLACK: u32 = 4 * BLOCK;

/// Effective filled bytes of a sealed durable segment for cleaner garbage
/// accounting: a segment with at most `FULL_TAIL_SLACK` unused tail bytes is
/// treated as full (`SEG_SIZE`).
pub(crate) fn effective_fill(fill: u32) -> u32 {
    if fill > SEG_SIZE - FULL_TAIL_SLACK {
        SEG_SIZE
    } else {
        fill
    }
}

/// Offset in the shard file of byte `offset` of SSD segment `seg`
/// (`docs/formats.md` section 8).
pub fn ssd_offset(seg: SegId, offset: u32) -> u64 {
    // Both factors are below 2^32 and SEG_SIZE is 2^20, so this fits in u64.
    SEG_BASE + u64::from(seg.0) * u64::from(SEG_SIZE) + u64::from(offset)
}

/// The part of the file a read of the record at `addr` must cover, as
/// `(offset, length)`: from the block that holds the start of the record, for
/// `span + 1` blocks (`docs/architecture.md` section 9.1, step 4).
pub(crate) fn cold_range(addr: Addr, span: u8) -> (u64, u32) {
    let first_block = addr.offset() / BLOCK * BLOCK;
    // `span + 1` is at most 256 blocks, so the product fits in u32.
    (
        ssd_offset(addr.seg(), first_block),
        (u32::from(span) + 1) * BLOCK,
    )
}

/// Decodes the record at `addr` from `buf`, which holds the bytes `cold_range`
/// names. Any length and any content of `buf` is valid input; the record must
/// end within `buf` and within its segment.
pub(crate) fn decode_cold<'a>(
    buf: &'a [u8],
    addr: Addr,
    crc: &RecordCrc,
) -> Result<RecordRef<'a>, RecordError> {
    let start = (addr.offset() % BLOCK) as usize;
    let rest = buf.get(start..).ok_or(RecordError::TooShort)?;
    let in_buf = u32::try_from(rest.len()).unwrap_or(u32::MAX);
    let max_len = SEG_SIZE.saturating_sub(addr.offset()).min(in_buf);
    decode(rest, max_len, crc)
}

/// State of a segment. The codes are the ones of the checkpoint segment table
/// (`docs/formats.md` section 9.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SegState {
    Free = 0,
    Reserved = 1,
    Open = 2,
    Sealed = 3,
    PendingFree = 4,
}

/// Image of a segment in RAM: still being written, or shared read-only (for
/// example with a `Write` in flight).
#[derive(Debug, Clone)]
pub enum SegImage {
    Mutable(AlignedBuf),
    Frozen(Rc<AlignedBuf>),
}

impl SegImage {
    /// The bytes of the image; byte 0 is byte 0 of the segment.
    pub(crate) fn bytes(&self) -> &[u8] {
        match self {
            SegImage::Mutable(buf) => buf.as_slice(),
            SegImage::Frozen(buf) => buf.as_slice(),
        }
    }
}

impl PartialEq for SegImage {
    /// Same variant and same bytes.
    fn eq(&self, other: &SegImage) -> bool {
        match (self, other) {
            (SegImage::Mutable(a), SegImage::Mutable(b)) => a.as_slice() == b.as_slice(),
            (SegImage::Frozen(a), SegImage::Frozen(b)) => a.as_slice() == b.as_slice(),
            _ => false,
        }
    }
}

/// One entry of the segment table (`docs/architecture.md` section 7.1).
#[derive(Debug, Clone, PartialEq)]
pub struct SegMeta {
    pub state: SegState,
    pub stream: Stream,
    /// Image in RAM. An address is readable from RAM when its segment has one.
    pub image: Option<SegImage>,
    /// Bytes appended, header included.
    pub fill: u32,
    /// Bytes submitted for writing. A cache segment is submitted once, when it
    /// is closed, and `durable` stays 0: nothing syncs it.
    pub flushed: u32,
    /// Bytes confirmed by a sync.
    pub durable: u32,
    /// Records appended.
    pub rec_total: u32,
    /// Estimate of the records still pointed to by a slot.
    pub rec_live: u32,
    /// Bytes of the records slots point at in RAM_NEW and RAM_HOT (D-44).
    pub live_bytes: u32,
    /// Latest expiry of the records; 0 if some record never expires (and while
    /// the segment holds no record).
    pub max_expire: u32,
    pub seg_seq: u64,
    /// `chain_seq` in its header; 0 for a segment without chain, and for one
    /// loaded from a table.
    pub chain_seq: u64,
    pub first_lsn: u64,
    pub last_lsn: u64,
    /// The segment is quarantined (`docs/architecture.md` section 7.4).
    pub bad: bool,
    /// Free SSD segments when it was allocated, counted as for its stream
    /// (`SegTab::ssd_free_counted`, INV-16); `NONE_U32` for RAM segments.
    pub free_at_alloc: u32,
    /// Reserve applied to its stream when it was allocated (INV-16); 0 for RAM segments.
    pub reserve_at_alloc: u32,
}

impl SegMeta {
    /// Entry of a segment set aside for `stream`, with the allocation fields.
    fn reserved(stream: Stream, free_at_alloc: u32, reserve_at_alloc: u32) -> SegMeta {
        SegMeta {
            state: SegState::Reserved,
            stream,
            image: None,
            fill: 0,
            flushed: 0,
            durable: 0,
            rec_total: 0,
            rec_live: 0,
            live_bytes: 0,
            max_expire: 0,
            seg_seq: 0,
            chain_seq: 0,
            first_lsn: 0,
            last_lsn: 0,
            bad: false,
            free_at_alloc,
            reserve_at_alloc,
        }
    }
}

/// The segment table: SSD segments and RAM segments, in two separate id ranges.
#[derive(Debug)]
pub struct SegTab {
    ram_segs: u32,
    store_id: u64,
    /// CRC of the records of the store `store_id`.
    crc: RecordCrc,
    /// Epoch written into the header of every segment opened from now on.
    epoch: u32,
    /// `seg_seq` of the next segment opened, any stream. Starts at 1.
    next_seg_seq: u64,
    /// SSD segments by `seg_id`; `None` is a free segment.
    ssd: Vec<Option<SegMeta>>,
    /// Ids of the free SSD segments.
    ssd_free: BTreeSet<SegId>,
    /// Size of the index, as told last (`set_index_size`): what a checkpoint
    /// needs depends on it.
    main_pages: u32,
    overflow_slots: u64,
    /// SSD segments the running checkpoint has taken.
    ckpt_held: u32,
    /// The SSD segments in state `PendingFree`, kept by `mark_pending_free` and
    /// `free_pending`: the only ways into and out of that state.
    pending: BTreeSet<SegId>,
    /// RAM segments by `seg_id - RAM_SEG_BASE`; `None` is a free segment.
    ram: Vec<Option<SegMeta>>,
    /// Indexes of `ram` that are `None`.
    ram_free_idx: BTreeSet<u32>,
    /// RAM segments counted against `ram_segs` (INV-15): the entries of `ram`
    /// and the images of SSD segments, CKPT ones excepted.
    ram_used: u32,
    /// Sum of `live_bytes` over the RAM segments.
    ram_live_bytes: u64,
    /// Image buffers of freed segments, kept for reuse. Never more than
    /// `ram_free`, so the buffers held within the budget never exceed `ram_segs`.
    spare: Vec<AlignedBuf>,
    /// Running sum of `rec_total` over D0/D1/D2 segments with `Sealed && !bad`.
    durable_rec_total: u64,
    /// Running sum of `rec_live` over D0/D1/D2 segments with `Sealed && !bad`.
    durable_rec_live: u64,
    /// Running sum of `SEG_SIZE` over D0/D1/D2 segments with `Sealed && !bad`.
    durable_cap_bytes: u64,
    /// Running sum of estimated live bytes over D0/D1/D2 segments with `Sealed && !bad`.
    durable_live_bytes: u64,
    /// Every sealed cache segment, including one being written or reclaimed.
    sealed_cache: u32,
    /// Sealed, non-quarantined durable segments with a score, keyed by last LSN.
    cleaner_candidates: BTreeSet<(Lsn, SegId)>,
    /// The same segments by required destination space, partitioned by D1/D2.
    cleaner_space: [BTreeSet<(u64, Lsn, SegId)>; 2],
    #[cfg(test)]
    segment_visits: std::cell::Cell<u64>,
}

impl SegTab {
    /// A table with `ram_segs` RAM segments and `ssd_segs` SSD segments, all
    /// free. A RAM-only shard passes `(ram_segs, 0, 0)`. `ram_segs` above
    /// `2^SEG_ID_BITS - RAM_SEG_BASE`, or `ssd_segs` above `MAX_SSD_SEGS`, is a
    /// programmer error (panic): those ids would not fit in their range.
    pub fn new(ram_segs: u32, ssd_segs: u32, store_id: u64) -> SegTab {
        assert!(
            ram_segs <= RAM_SEGS_LIMIT,
            "ram_segs {ram_segs} above {RAM_SEGS_LIMIT}: ids would not fit in an address"
        );
        assert!(
            ssd_segs <= MAX_SSD_SEGS,
            "ssd_segs {ssd_segs} above {MAX_SSD_SEGS}"
        );
        SegTab {
            ram_segs,
            store_id,
            crc: RecordCrc::new(store_id),
            epoch: 0,
            next_seg_seq: 1,
            ssd: (0..ssd_segs).map(|_| None).collect(),
            ssd_free: (0..ssd_segs).map(SegId).collect(),
            main_pages: 0,
            overflow_slots: 0,
            ckpt_held: 0,
            pending: BTreeSet::new(),
            ram: (0..ram_segs).map(|_| None).collect(),
            ram_free_idx: (0..ram_segs).collect(),
            ram_used: 0,
            ram_live_bytes: 0,
            spare: Vec::new(),
            durable_rec_total: 0,
            durable_rec_live: 0,
            durable_cap_bytes: 0,
            durable_live_bytes: 0,
            sealed_cache: 0,
            cleaner_candidates: BTreeSet::new(),
            cleaner_space: Default::default(),
            #[cfg(test)]
            segment_visits: std::cell::Cell::new(0),
        }
    }

    /// Open a RAM segment of `stream` (`RamNew` or `RamHot`; anything else is a
    /// programmer error) with the smallest free id. The image is zeroed and
    /// starts with a valid segment header; `fill` is `SEG_HDR`. `None` when the
    /// RAM budget is used up.
    pub fn alloc_ram(&mut self, stream: Stream, now: Time) -> Option<SegId> {
        assert!(
            matches!(stream, Stream::RamNew | Stream::RamHot),
            "alloc_ram for stream {stream:?}"
        );
        let idx = *self.ram_free_idx.first()?;
        // idx < ram_segs <= RAM_SEGS_LIMIT, so the id fits in SEG_ID_BITS bits.
        let seg = SegId(RAM_SEG_BASE + idx);
        let meta = self.opened(seg, stream, Chain::NONE, now)?;
        // Nothing can fail from here on.
        self.ram_free_idx.remove(&idx);
        self.ram[idx as usize] = Some(meta);
        Some(seg)
    }

    /// Epoch written into the header of every segment opened from now on, RAM
    /// or SSD. It is 0 before the first call.
    pub fn set_epoch(&mut self, epoch: u32) {
        self.epoch = epoch;
    }

    /// Open the free SSD segment with the smallest id for `stream` (an SSD
    /// stream; anything else is a programmer error). The image is zeroed and
    /// starts with a header without chain fields, as for a RAM segment.
    ///
    /// `None`, with nothing changed, when the free SSD segments are not above
    /// the reserve of `stream`, or when no RAM segment is left for the image.
    pub fn alloc_ssd(&mut self, stream: Stream, now: Time) -> Option<SegId> {
        let (seg, free, reserve) = self.pick_ssd(stream)?;
        let mut meta = self.opened(seg, stream, Chain::NONE, now)?;
        meta.free_at_alloc = free;
        meta.reserve_at_alloc = reserve;
        self.ssd_free.remove(&seg);
        self.ssd[seg.0 as usize] = Some(meta);
        Some(seg)
    }

    /// Set aside the free SSD segment with the smallest id for `stream` (an SSD
    /// stream; anything else is a programmer error): it becomes `Reserved`, with
    /// no image. `None` when the free SSD segments are not above the reserve of
    /// `stream`.
    pub fn reserve_ssd(&mut self, stream: Stream) -> Option<SegId> {
        let (seg, free_at_alloc, reserve) = self.pick_ssd(stream)?;
        self.ssd_free.remove(&seg);
        self.ssd[seg.0 as usize] = Some(SegMeta::reserved(stream, free_at_alloc, reserve));
        Some(seg)
    }

    /// Open the `Reserved` SSD segment `seg`: a zeroed image, a header with the
    /// next `seg_seq` and the given chain fields, `fill` at `SEG_HDR`.
    /// `false`, with nothing changed, when `seg` is not `Reserved` or no RAM
    /// segment is left for the image.
    pub fn open_reserved(
        &mut self,
        seg: SegId,
        first_lsn: Lsn,
        next_seg: Option<SegId>,
        chain_seq: u64,
        now: Time,
    ) -> bool {
        let Some(old) = self.meta(seg) else {
            return false;
        };
        if old.state != SegState::Reserved {
            return false;
        }
        let (stream, free, reserve) = (old.stream, old.free_at_alloc, old.reserve_at_alloc);
        let chain = Chain {
            first_lsn,
            next_seg,
            chain_seq,
        };
        let Some(mut meta) = self.opened(seg, stream, chain, now) else {
            return false;
        };
        meta.free_at_alloc = free;
        meta.reserve_at_alloc = reserve;
        if let Some(entry) = self.meta_mut(seg) {
            *entry = meta;
        }
        true
    }

    /// Return a segment set aside by `reserve_ssd` that was never opened, so
    /// nothing was written to it. Segments in any other state are left alone.
    pub(crate) fn cancel_reserved(&mut self, seg: SegId) {
        if self
            .meta(seg)
            .is_some_and(|m| m.state == SegState::Reserved)
        {
            self.ssd[seg.0 as usize] = None;
            self.ssd_free.insert(seg);
        }
    }

    /// Rebuild a D0 segment found by the replay (`docs/architecture.md` section
    /// 13.5): `Sealed`, with `image` as its image and no record counted yet
    /// (`replayed` counts them). The image is counted against `ram_segs`.
    /// `false`, with nothing changed, when `seg` is not free, the image does not
    /// start with a valid header, or no RAM segment is left.
    pub(crate) fn restore_d0(&mut self, seg: SegId, image: AlignedBuf) -> bool {
        if image.len() != SEG_BYTES || self.ram_free() == 0 {
            return false;
        }
        let Ok(header) = decode_seg_header(image.as_slice()) else {
            return false;
        };
        if !self.restore_reserved(seg, Stream::D0) {
            return false;
        }
        self.change(seg, |meta| {
            meta.state = SegState::Sealed;
            meta.image = Some(SegImage::Mutable(image));
            meta.fill = SEG_HDR;
            meta.seg_seq = header.seg_seq;
            meta.chain_seq = header.chain_seq;
            meta.first_lsn = header.first_lsn;
        });
        self.ram_used += 1;
        true
    }

    /// Rebuild a `Reserved` segment of `stream` when the store is opened. No
    /// reserve applies: it was allocated in an earlier run. `false`, with
    /// nothing changed, when `seg` is not free.
    pub(crate) fn restore_reserved(&mut self, seg: SegId, stream: Stream) -> bool {
        if !self.ssd_free.remove(&seg) {
            return false;
        }
        self.ssd[seg.0 as usize] = Some(SegMeta::reserved(stream, NONE_U32, 0));
        true
    }

    /// Puts a segment of the checkpoint's table back (`docs/formats.md` section
    /// 9.3): `Sealed`, no image, `flushed = durable = fill`, `first_lsn` 0. No
    /// reserve applies, as in `restore_reserved`. Recovery recounts `rec_live`
    /// from the index. `false`, with nothing changed, when it is not free.
    pub(crate) fn restore_entry(&mut self, e: &SegEntry, last_lsn: Lsn) -> bool {
        if !self.restore_reserved(e.seg, e.stream) {
            return false;
        }
        self.change(e.seg, |meta| {
            meta.state = SegState::Sealed;
            meta.fill = e.fill;
            meta.flushed = e.fill;
            meta.durable = e.fill;
            meta.rec_total = e.rec_total;
            meta.max_expire = e.max_expire;
            meta.seg_seq = e.seg_seq;
            meta.last_lsn = last_lsn;
        });
        true
    }

    /// Puts a segment of the CKPT chain that was loaded back: `Sealed`, no image.
    /// `false`, with nothing changed, when it is not free.
    pub(crate) fn restore_ckpt(&mut self, seg: SegId) -> bool {
        if !self.restore_reserved(seg, Stream::Ckpt) {
            return false;
        }
        if let Some(meta) = self.meta_mut(seg) {
            meta.state = SegState::Sealed;
        }
        true
    }

    /// The part of the D0 segment `seg`, restored by `restore_d0`, that lies
    /// before the replay point `off`: `rec_total` valid records, the last one of
    /// LSN `last_lsn`. All of it is on disk.
    pub(crate) fn replayed_before(
        &mut self,
        seg: SegId,
        off: u32,
        rec_total: u32,
        max_expire: u32,
        last_lsn: Lsn,
    ) {
        self.change(seg, |meta| {
            meta.fill = off;
            meta.flushed = off / BLOCK * BLOCK;
            meta.durable = meta.flushed;
            meta.rec_total = rec_total;
            meta.max_expire = max_expire;
            meta.last_lsn = last_lsn;
        });
    }

    /// Count a replayed record of `seg`: it ends at `end` and everything before
    /// is on disk, up to the end of its block.
    pub(crate) fn replayed(&mut self, seg: SegId, end: u32, lsn: Lsn, expire_at: u32) {
        self.change(seg, |meta| {
            // The first one, unless the segment holds the records before the replay
            // point (`replayed_before`).
            if meta.last_lsn == 0 {
                meta.first_lsn = lsn;
            }
            meta.max_expire = merge_expire(meta.max_expire, meta.rec_total, expire_at);
            meta.rec_total += 1;
            meta.last_lsn = lsn;
            meta.fill = end;
            meta.flushed = end.next_multiple_of(BLOCK);
            meta.durable = meta.flushed;
        });
    }

    /// `seg_seq` of the next segment opened, when the store is opened.
    pub(crate) fn set_next_seg_seq(&mut self, seg_seq: u64) {
        self.next_seg_seq = seg_seq;
    }

    /// The free SSD segments as runs of consecutive ids, in increasing order:
    /// first id and number of segments.
    pub(crate) fn free_ranges(&self) -> Vec<(SegId, u32)> {
        runs_of(self.ssd_free.iter().copied())
    }

    /// Runs of consecutive ids, in increasing order: first id and number of
    /// segments. `ids` may be in any order.
    pub(crate) fn ranges_of(ids: &[SegId]) -> Vec<(SegId, u32)> {
        let sorted: BTreeSet<SegId> = ids.iter().copied().collect();
        runs_of(sorted.into_iter())
    }

    /// `seg_seq` of the next segment opened.
    pub(crate) fn next_seg_seq(&self) -> u64 {
        self.next_seg_seq
    }

    /// SSD segments of the store, free or not.
    pub fn ssd_segs(&self) -> u32 {
        // Built from a u32 in `new`.
        self.ssd.len() as u32
    }

    /// SSD segments in state `Free`.
    pub fn ssd_free(&self) -> u32 {
        // At most ssd_segs ids, which is a u32.
        self.ssd_free.len() as u32
    }

    /// Number of SSD segments currently in state `PendingFree`.
    pub fn pending_free_count(&self) -> u32 {
        // At most ssd_segs, which is a u32.
        self.pending.len() as u32
    }

    /// Ids of the SSD segments in state `PendingFree`, in increasing order.
    pub(crate) fn pending_free_ids(&self) -> Vec<SegId> {
        self.pending.iter().copied().collect()
    }

    /// Maintained `(rec_total, rec_live)` sums over D0, D1, D2 segments in
    /// state `Sealed` with `bad == false` (`docs/architecture.md` section 14.1).
    pub fn durable_totals(&self) -> (u64, u64) {
        (self.durable_rec_total, self.durable_rec_live)
    }

    /// The same sums, recomputed by scanning the SSD segment table.
    pub fn scan_durable_totals(&self) -> (u64, u64) {
        #[cfg(test)]
        self.count_visits(self.ssd.len() as u64);
        self.ssd
            .iter()
            .flatten()
            .fold((0, 0), |(total, live), meta| {
                let (t, l) = counted(meta);
                (total + t, live + l)
            })
    }

    /// Maintained `(cap_bytes, est_live_bytes)` sums over D0, D1, D2 segments
    /// in state `Sealed` with `bad == false`, counting unused tails past
    /// `SEG_SIZE - FULL_TAIL_SLACK` as garbage.
    pub(crate) fn durable_byte_totals(&self) -> (u64, u64) {
        (self.durable_cap_bytes, self.durable_live_bytes)
    }

    /// The same byte sums, recomputed by scanning the SSD segment table.
    #[cfg(test)]
    pub(crate) fn scan_durable_byte_totals(&self) -> (u64, u64) {
        self.count_visits(self.ssd.len() as u64);
        self.ssd.iter().flatten().fold((0, 0), |(cap, live), meta| {
            let (c, l) = counted_bytes(meta);
            (cap + c, live + l)
        })
    }

    pub(crate) fn has_sealed_cache(&self) -> bool {
        self.sealed_cache != 0
    }

    /// Compare the maintained cleaner summaries to every SSD segment.
    pub(crate) fn check_cleaner_index(&self) -> Result<(), String> {
        let (mut cap, mut live) = (0, 0);
        let mut cache = 0;
        let mut destinations = [0; 2];
        for (id, meta) in self.ssd.iter().enumerate() {
            let Some(meta) = meta else { continue };
            let (c, l) = counted_bytes(meta);
            cap += c;
            live += l;
            cache += u32::from(sealed_cache(meta));
            if let Some(entry) = cleaner_entry(meta) {
                let seg = SegId(id as u32);
                if !self.cleaner_candidates.contains(&(entry.lsn, seg))
                    || !self.cleaner_space[entry.dest].contains(&(entry.bytes, entry.lsn, seg))
                {
                    return Err(format!("INV-12: cleaner index disagrees at {seg:?}"));
                }
                destinations[entry.dest] += 1;
            }
        }
        if (cap, live) != self.durable_byte_totals() || cache != self.sealed_cache {
            return Err(
                "INV-12: durable byte totals or sealed cache count disagree with scan".into(),
            );
        }
        if self.cleaner_candidates.len() != destinations.iter().sum()
            || self.cleaner_space.each_ref().map(BTreeSet::len) != destinations
        {
            return Err("INV-12: cleaner index contains entries absent from scan".into());
        }
        Ok(())
    }

    pub(crate) fn cleaner_ids(
        &self,
        lsns: std::ops::RangeInclusive<Lsn>,
    ) -> impl Iterator<Item = SegId> + '_ {
        self.cleaner_candidates
            .range((*lsns.start(), SegId(0))..=(*lsns.end(), SegId(u32::MAX)))
            .map(|&(_, seg)| seg)
    }

    pub(crate) fn cleaner_ids_fitting(
        &self,
        space: [u64; 2],
        ckpt_lsn: Lsn,
    ) -> impl Iterator<Item = SegId> + '_ {
        self.cleaner_space
            .iter()
            .zip(space)
            .flat_map(move |(ids, bytes)| {
                ids.range(..=(bytes, ckpt_lsn, SegId(u32::MAX)))
                    .filter(move |&&(_, lsn, _)| lsn <= ckpt_lsn)
                    .map(|&(_, _, seg)| seg)
            })
    }

    /// Changes `seg` and updates the cleaner summaries. Changes to seal state,
    /// quarantine, fill, last LSN or record counts of a sealed segment use this.
    /// `None` for a free or unknown segment.
    pub(crate) fn change<R>(&mut self, seg: SegId, f: impl FnOnce(&mut SegMeta) -> R) -> Option<R> {
        let meta = self.meta_mut(seg)?;
        let before = counted(meta);
        let before_bytes = counted_bytes(meta);
        let before_cache = sealed_cache(meta);
        let before_candidate = cleaner_entry(meta);
        let out = f(meta);
        let after = counted(meta);
        let after_bytes = counted_bytes(meta);
        let after_cache = sealed_cache(meta);
        let after_candidate = cleaner_entry(meta);
        self.recount(before, after);
        self.recount_bytes(before_bytes, after_bytes);
        self.sealed_cache = self.sealed_cache - u32::from(before_cache) + u32::from(after_cache);
        self.reindex_cleaner(seg, before_candidate, after_candidate);
        Some(out)
    }

    fn reindex_cleaner(
        &mut self,
        seg: SegId,
        before: Option<CleanerEntry>,
        after: Option<CleanerEntry>,
    ) {
        if before == after {
            return;
        }
        if before.map(|entry| entry.lsn) != after.map(|entry| entry.lsn) {
            if let Some(entry) = before {
                self.cleaner_candidates.remove(&(entry.lsn, seg));
            }
            if let Some(entry) = after {
                self.cleaner_candidates.insert((entry.lsn, seg));
            }
        }
        if let Some(entry) = before {
            self.cleaner_space[entry.dest].remove(&(entry.bytes, entry.lsn, seg));
        }
        if let Some(entry) = after {
            self.cleaner_space[entry.dest].insert((entry.bytes, entry.lsn, seg));
        }
    }

    /// Replaces what one segment counts for in the durable-class totals.
    fn recount(&mut self, before: (u64, u64), after: (u64, u64)) {
        // The totals hold `before`, so they do not go below 0.
        self.durable_rec_total = self.durable_rec_total.saturating_sub(before.0) + after.0;
        self.durable_rec_live = self.durable_rec_live.saturating_sub(before.1) + after.1;
    }

    /// Replaces what one segment counts for in the durable-class byte totals.
    fn recount_bytes(&mut self, before: (u64, u64), after: (u64, u64)) {
        self.durable_cap_bytes = self.durable_cap_bytes.saturating_sub(before.0) + after.0;
        self.durable_live_bytes = self.durable_live_bytes.saturating_sub(before.1) + after.1;
    }

    /// Increment `rec_live` of `seg`, saturating at `u32::MAX`.
    pub fn raise_live(&mut self, seg: SegId) {
        self.change(seg, |m| m.rec_live = m.rec_live.saturating_add(1));
    }

    /// Decrement `rec_live` of `seg`, saturating at 0.
    pub fn lower_live(&mut self, seg: SegId) {
        self.change(seg, |m| m.rec_live = m.rec_live.saturating_sub(1));
    }

    /// A slot now points at the record at `addr` of a RAM segment: its bytes
    /// count as live.
    pub(crate) fn raise_live_bytes(&mut self, addr: Addr) {
        if !addr.seg().is_ram_only() {
            return;
        }
        let len = self.header_len(addr);
        self.raise_live_bytes_len(addr.seg(), len);
    }

    /// Like [`SegTab::raise_live_bytes`], when the caller already knows `len`.
    pub(crate) fn raise_live_bytes_len(&mut self, seg: SegId, len: u32) {
        if !seg.is_ram_only() {
            return;
        }
        if let Some(meta) = self.meta_mut(seg) {
            let add = len.min(u32::MAX - meta.live_bytes);
            meta.live_bytes += add;
            self.ram_live_bytes += u64::from(add);
        }
    }

    /// No slot points at the record at `addr` of a RAM segment any more.
    pub(crate) fn lower_live_bytes(&mut self, addr: Addr) {
        if !addr.seg().is_ram_only() {
            return;
        }
        let len = self.header_len(addr);
        self.lower_live_bytes_len(addr.seg(), len);
    }

    /// Like [`SegTab::lower_live_bytes`], when the caller already knows `len`.
    /// Returns `(stream, live_bytes)` of the segment when it exists.
    pub(crate) fn lower_live_bytes_len(&mut self, seg: SegId, len: u32) -> Option<(Stream, u32)> {
        if !seg.is_ram_only() {
            return None;
        }
        let meta = self.meta_mut(seg)?;
        // A length damaged in RAM must not take the sums below zero.
        let sub = len.min(meta.live_bytes);
        meta.live_bytes -= sub;
        let out = (meta.stream, meta.live_bytes);
        self.ram_live_bytes -= u64::from(sub);
        Some(out)
    }

    /// Bytes of the records slots point at in RAM_NEW and RAM_HOT segments
    /// (D-43, D-44).
    pub fn ram_live_bytes(&self) -> u64 {
        self.ram_live_bytes
    }

    /// `total_len` in the header of the record at `addr`, without the checks of
    /// `read`: 0 when there is no image.
    fn header_len(&self, addr: Addr) -> u32 {
        self.meta(addr.seg())
            .and_then(|m| m.image.as_ref())
            .and_then(|image| record_len(image.bytes().get(addr.offset() as usize..)?))
            .unwrap_or(0)
    }

    /// Sets `rec_live` of `seg` to what a recount of the slots found.
    pub(crate) fn set_live(&mut self, seg: SegId, rec_live: u32) {
        self.change(seg, |m| m.rec_live = rec_live);
    }

    /// Move a `Sealed` segment back to `Open` (used when reopening the D0 tail).
    pub(crate) fn unseal(&mut self, seg: SegId) {
        self.change(seg, |m| {
            if m.state == SegState::Sealed {
                m.state = SegState::Open;
            }
        });
    }

    /// Set or clear the quarantine flag `bad` of an SSD segment. Returns `true`
    /// if the flag changed.
    pub fn set_bad(&mut self, seg: SegId, bad: bool) -> bool {
        if seg.is_ram_only() {
            return false;
        }
        self.change(seg, |m| std::mem::replace(&mut m.bad, bad) != bad)
            .unwrap_or(false)
    }

    /// Move a durable (`D0`/`D1`/`D2`) `Sealed` segment to `PendingFree`. Returns
    /// `true` if the transition happened.
    pub fn mark_pending_free(&mut self, seg: SegId) -> bool {
        if seg.is_ram_only() {
            return false;
        }
        let moved = self
            .change(seg, |m| {
                let ok = is_durable_stream(m.stream) && m.state == SegState::Sealed;
                if ok {
                    m.state = SegState::PendingFree;
                }
                ok
            })
            .unwrap_or(false);
        if moved {
            self.pending.insert(seg);
        }
        moved
    }

    /// Return a `PendingFree` SSD segment (with no RAM image) to `Free`.
    /// Returns `true` if the transition happened.
    pub fn free_pending(&mut self, seg: SegId) -> bool {
        if seg.is_ram_only() {
            return false;
        }
        let Some(meta) = self.meta(seg) else {
            return false;
        };
        if meta.state != SegState::PendingFree || meta.image.is_some() {
            return false;
        }
        self.ssd[seg.0 as usize] = None;
        self.pending.remove(&seg);
        self.ssd_free.insert(seg);
        true
    }

    /// Ids of the SSD segments not in state `Free`, in increasing order.
    pub fn ssd_ids_in_use(&self) -> Vec<SegId> {
        #[cfg(test)]
        self.count_visits(self.ssd.len() as u64);
        self.ssd
            .iter()
            .zip(0..)
            .filter(|(m, _)| m.is_some())
            .map(|(_, id)| SegId(id))
            .collect()
    }

    /// The free SSD segments plus the ones the running checkpoint has taken: what
    /// every level from `RESERVE_CLEAN` up is compared with. The checkpoint gives
    /// back as many when it takes effect or is cancelled, so it must not make
    /// durable commands get `ERR_FULL` (`docs/architecture.md` section 7.2).
    pub fn ssd_free_counted(&self) -> u32 {
        // Both parts are segments of the store, and none is counted twice.
        self.ssd_free() + self.ckpt_held
    }

    /// Number of segments the running checkpoint has taken.
    pub(crate) fn set_ckpt_held(&mut self, n: u32) {
        self.ckpt_held = n;
    }

    /// The size of the index, which `ckpt_segs_needed` depends on.
    pub(crate) fn set_index_size(&mut self, main_pages: u32, overflow_slots: u64) {
        self.main_pages = main_pages;
        self.overflow_slots = overflow_slots;
    }

    /// Segments one checkpoint needs: `N` of `docs/architecture.md` section 7.2,
    /// from the size given last and the segments in use now.
    pub fn ckpt_segs_needed(&self) -> u32 {
        let in_use = self.ssd_segs() - self.ssd_free();
        ckpt_segs(self.main_pages, self.overflow_slots, in_use)
    }

    /// Conservative `N` for `overflow_slots` assuming every SSD segment is in
    /// use; used to prevent RAM-only cache slots from pushing reserves past what
    /// is free even as remaining SSD segments are later allocated.
    pub(crate) fn ckpt_segs_max_for_overflow(&self, overflow_slots: u64) -> u32 {
        ckpt_segs(self.main_pages, overflow_slots, self.ssd_segs())
    }

    /// `RESERVE_CKPT` for a checkpoint of `n` segments.
    pub(crate) fn reserve_ckpt_for_segs(n: u32) -> u32 {
        reserve_ckpt_for(n)
    }

    /// `RESERVE_CACHE` for a checkpoint of `n` segments.
    pub(crate) fn reserve_cache_for_segs(n: u32) -> u32 {
        reserve_ckpt_for(n)
            + RESERVE_CLEAN_SEGS
            + RESERVE_DELETE_SEGS
            + RESERVE_PUT_SEGS
            + RESERVE_CACHE_SEGS
    }

    /// `RESERVE_CKPT` of `docs/architecture.md` section 7.2. With no more free
    /// SSD segments than this, only CKPT gets one.
    pub fn reserve_ckpt(&self) -> u32 {
        reserve_ckpt_for(self.ckpt_segs_needed())
    }

    /// `RESERVE_CLEAN`: with no more free SSD segments than this, D0 gets none.
    pub fn reserve_clean(&self) -> u32 {
        self.reserve_ckpt() + RESERVE_CLEAN_SEGS
    }

    /// `RESERVE_DELETE`: with no more free SSD segments than this, durable
    /// DELETE is refused.
    pub fn reserve_delete(&self) -> u32 {
        self.reserve_clean() + RESERVE_DELETE_SEGS
    }

    /// `RESERVE_PUT`: with no more free SSD segments than this, durable PUT is
    /// refused.
    pub fn reserve_put(&self) -> u32 {
        self.reserve_delete() + RESERVE_PUT_SEGS
    }

    /// `RESERVE_CACHE` (D-28): with no more free SSD segments than this, the
    /// cache streams get none.
    pub fn reserve_cache(&self) -> u32 {
        self.reserve_put() + RESERVE_CACHE_SEGS
    }

    /// The lowest `RESERVE_CACHE` a store with an index of `main_pages` pages can
    /// have: `N` moves during a run, and this is the level with no overflow slot
    /// and no segment in use (INV-16).
    pub(crate) fn lowest_reserve_cache(main_pages: u32) -> u32 {
        reserve_ckpt_for(ckpt_segs(main_pages, 0, 0))
            + RESERVE_CLEAN_SEGS
            + RESERVE_DELETE_SEGS
            + RESERVE_PUT_SEGS
            + RESERVE_CACHE_SEGS
    }

    /// `LOW_WATER`: with no more free SSD segments than this, segments are
    /// reclaimed for lack of space.
    pub fn low_water(&self) -> u32 {
        let part = u64::from(self.ssd_segs()) * u64::from(LOW_WATER_PCT) / 100;
        // At most ssd_segs, which is a u32.
        self.reserve_put() + LOW_WATER_MIN_SEGS.max(part as u32)
    }

    /// The segment `stream` would get now, the number of free segments as counted
    /// for it, and the reserve applied to it; `None` when that number is not above
    /// the reserve.
    fn pick_ssd(&self, stream: Stream) -> Option<(SegId, u32, u32)> {
        let (free, reserve) = match stream {
            Stream::Ckpt => (self.ssd_free(), 0),
            Stream::D1 | Stream::D2 => (self.ssd_free(), self.reserve_ckpt()),
            Stream::D0 => (self.ssd_free_counted(), self.reserve_clean()),
            Stream::C(_) => (self.ssd_free_counted(), self.reserve_cache()),
            Stream::RamNew | Stream::RamHot => panic!("{stream:?} is not an SSD stream"),
        };
        if free <= reserve {
            return None;
        }
        Some((*self.ssd_free.first()?, free, reserve))
    }

    /// Copies `entry`, a whole checkpoint entry, to `fill` of the `Open` CKPT
    /// segment `seg`. False, with nothing changed, when it does not fit.
    pub(crate) fn append_ckpt(&mut self, seg: SegId, entry: &[u8]) -> bool {
        let Some(meta) = self.open_ckpt(seg) else {
            return false;
        };
        let start = meta.fill as usize;
        let Some(end) = start
            .checked_add(entry.len())
            .filter(|&end| end <= SEG_BYTES)
        else {
            return false;
        };
        let Some(SegImage::Mutable(buf)) = meta.image.as_mut() else {
            return false;
        };
        buf.as_mut_slice()[start..end].copy_from_slice(entry);
        // At most SEG_SIZE.
        meta.fill = end as u32;
        true
    }

    /// Rewrites `next_seg` in the header of the `Open` CKPT segment `seg`, whose
    /// image is `Mutable`: the next segment is reserved only when this one is full.
    pub(crate) fn link_ckpt(&mut self, seg: SegId, next: SegId) {
        let Some(SegImage::Mutable(buf)) = self.open_ckpt(seg).and_then(|m| m.image.as_mut())
        else {
            return; // Not reached: the caller has just filled it.
        };
        if let Ok(mut header) = decode_seg_header(buf.as_slice()) {
            header.next_seg = Some(next);
            encode_seg_header(&header, buf.as_mut_slice());
        }
    }

    fn open_ckpt(&mut self, seg: SegId) -> Option<&mut SegMeta> {
        self.meta_mut(seg)
            .filter(|m| m.stream == Stream::Ckpt && m.state == SegState::Open)
    }

    /// Makes the CKPT segment `seg` `Free` from any state and drops its image.
    /// False, with nothing changed, for any other segment. The caller answers
    /// for the rest: no `Write` of it is in flight, and a `Trim` follows.
    pub(crate) fn release_ckpt(&mut self, seg: SegId) -> bool {
        if self.meta(seg).is_none_or(|m| m.stream != Stream::Ckpt) {
            return false;
        }
        // A CKPT segment is an SSD one, and its image is outside the RAM budget.
        let image = self.ssd[seg.0 as usize].take().and_then(|m| m.image);
        self.ssd_free.insert(seg);
        self.keep_buffer(image);
        true
    }

    /// For the record at `addr` when it is a hot copy: the address of its
    /// original and the `total_len` of the copy, from the record header, without
    /// the CRC. `None` for any other address.
    pub(crate) fn hot_header(&self, addr: Addr) -> Option<(Addr, u32)> {
        let meta = self.meta(addr.seg())?;
        if meta.stream != Stream::RamHot {
            return None;
        }
        let rec = meta.image.as_ref()?.bytes().get(addr.offset() as usize..)?;
        hot_copy_head(rec)
    }

    /// Points `home` of the hot copy at `addr` to `home`, CRC included. `false`,
    /// with nothing changed, unless `addr` is a hot copy in a mutable image.
    pub(crate) fn set_home(&mut self, addr: Addr, home: Addr) -> bool {
        if self.hot_header(addr).is_none() {
            return false;
        }
        let crc = self.crc.clone();
        let Some(meta) = self.meta_mut(addr.seg()) else {
            return false;
        };
        let Some(SegImage::Mutable(buf)) = meta.image.as_mut() else {
            return false;
        };
        let Some(rec) = buf.as_mut_slice().get_mut(addr.offset() as usize..) else {
            return false;
        };
        crate::record::set_home(rec, home, &crc);
        true
    }

    /// Entry of segment `seg` as it is right after opening: a zeroed image that
    /// starts with a valid header, the next `seg_seq`, `fill` at `SEG_HDR`, and
    /// the allocation fields of a RAM segment. Counts the image against
    /// `ram_segs`; the caller puts the entry in the table. `None`, with nothing
    /// changed, when the RAM budget or the segment numbers are used up.
    ///
    /// The buffer of a CKPT segment is outside the budget
    /// (`docs/architecture.md` section 8.1).
    fn opened(&mut self, seg: SegId, stream: Stream, chain: Chain, now: Time) -> Option<SegMeta> {
        let budgeted = stream != Stream::Ckpt;
        if budgeted && self.ram_free() == 0 {
            return None;
        }
        let seg_seq = self.next_seg_seq;
        let next_seg_seq = seg_seq.checked_add(1)?;
        let mut buf = self.zeroed_image()?;
        let header = SegHeader {
            stream,
            seg_id: seg,
            created_s: now.wall_s,
            seg_seq,
            first_lsn: chain.first_lsn,
            next_seg: chain.next_seg,
            epoch: self.epoch,
            store_id: self.store_id,
            chain_seq: chain.chain_seq,
        };
        encode_seg_header(&header, buf.as_mut_slice());
        self.next_seg_seq = next_seg_seq;
        if budgeted {
            self.ram_used += 1;
        }
        Some(SegMeta {
            state: SegState::Open,
            stream,
            image: Some(SegImage::Mutable(buf)),
            fill: SEG_HDR,
            flushed: 0,
            durable: 0,
            rec_total: 0,
            rec_live: 0,
            live_bytes: 0,
            max_expire: 0,
            seg_seq,
            chain_seq: chain.chain_seq,
            first_lsn: chain.first_lsn,
            last_lsn: 0,
            bad: false,
            free_at_alloc: NONE_U32,
            reserve_at_alloc: 0,
        })
    }

    /// Return a RAM segment and drop its image. Ids of free or unknown
    /// segments are ignored.
    pub fn free_ram(&mut self, seg: SegId) {
        let Some(idx) = self.ram_idx(seg) else {
            return;
        };
        let Some(meta) = self.ram[idx].take() else {
            return;
        };
        debug_assert!(
            self.ram_live_bytes >= u64::from(meta.live_bytes),
            "ram_live_bytes {} below segment live_bytes {}",
            self.ram_live_bytes,
            meta.live_bytes
        );
        self.ram_live_bytes = self
            .ram_live_bytes
            .saturating_sub(u64::from(meta.live_bytes));
        // idx < ram.len() == ram_segs, which is a u32.
        self.ram_free_idx.insert(idx as u32);
        self.ram_used -= 1;
        self.keep_buffer(meta.image);
    }

    /// Keeps the buffer of a dropped image for reuse, when nobody else holds it
    /// and the budget has room for one more spare buffer.
    fn keep_buffer(&mut self, image: Option<SegImage>) {
        let buf = match image {
            Some(SegImage::Mutable(buf)) => Some(buf),
            // A buffer still shared (a write in flight) is left to its other owners.
            Some(SegImage::Frozen(buf)) => Rc::try_unwrap(buf).ok(),
            None => None,
        };
        if let Some(buf) = buf {
            if buf.len() == SEG_BYTES && self.spare.len() < self.ram_free() as usize {
                self.spare.push(buf);
            }
        }
    }

    /// Drops the image of the SSD segment `seg`: `ram_used` goes down by 1, the
    /// buffer goes to the spare ones, every other field stays. `false`, with
    /// nothing changed, when `seg` is not an SSD segment, has no image, or is
    /// not `Sealed` with all its bytes durable. For a cache or a CKPT segment, on
    /// which no sync is counted, they must be submitted, and the caller answers
    /// for the `WriteDone`: before it, the disk does not hold them.
    pub(crate) fn drop_image(&mut self, seg: SegId) -> bool {
        if seg.is_ram_only() {
            return false;
        }
        let Some(meta) = self.meta_mut(seg) else {
            return false;
        };
        let on_disk = match meta.stream {
            Stream::C(_) | Stream::Ckpt => meta.flushed,
            _ => meta.durable,
        };
        meta.state == SegState::Sealed && on_disk >= meta.fill && self.take_image(seg)
    }

    /// `drop_image` for a D1 or D2 segment whose bytes are all submitted, durable or
    /// not: they are synced only by the next checkpoint. As for a cache segment, the
    /// caller answers for the `WriteDone`s. The segment may be `PendingFree`: it can
    /// be swept from its image while its last `Write` is in flight.
    pub(crate) fn drop_written_image(&mut self, seg: SegId) -> bool {
        let written = self.meta(seg).is_some_and(|m| {
            matches!(m.stream, Stream::D1 | Stream::D2)
                && matches!(m.state, SegState::Sealed | SegState::PendingFree)
                && m.flushed >= m.fill
        });
        written && self.take_image(seg)
    }

    /// Takes the image of an SSD segment out of the budget. `false`, with nothing
    /// changed, without one.
    fn take_image(&mut self, seg: SegId) -> bool {
        let Some(meta) = self.meta_mut(seg) else {
            return false;
        };
        if meta.image.is_none() {
            return false;
        }
        // The images of CKPT segments are outside the RAM budget (section 8.1).
        let counted = meta.stream != Stream::Ckpt;
        let image = meta.image.take();
        if counted {
            self.ram_used -= 1;
        }
        self.keep_buffer(image);
        true
    }

    /// Makes the SSD segment `seg` `Free`. `false`, with nothing changed, for a
    /// RAM segment, a free segment, one that still has an image, or one that is
    /// not `Sealed`. The caller answers for the rest: no slot points into the
    /// segment, no `Write` of it and no `Read` by a background task is in
    /// flight, and a `Trim` follows (`docs/architecture.md` section 7.3).
    pub(crate) fn free_ssd(&mut self, seg: SegId) -> bool {
        let reclaimable = !seg.is_ram_only()
            && self
                .meta(seg)
                .is_some_and(|m| m.state == SegState::Sealed && m.image.is_none());
        if reclaimable {
            let _ = self.change(seg, |m| m.state = SegState::Free);
            self.ssd[seg.0 as usize] = None;
            self.ssd_free.insert(seg);
        }
        reclaimable
    }

    /// The CRC of the records of this store, to read the images with.
    pub fn record_crc(&self) -> &RecordCrc {
        &self.crc
    }

    /// Entry of a segment in use; `None` for a free or unknown segment.
    pub fn meta(&self, seg: SegId) -> Option<&SegMeta> {
        #[cfg(test)]
        self.count_visits(1);
        let entry = match self.ram_idx(seg) {
            Some(idx) => self.ram.get(idx),
            None => self.ssd.get(usize::try_from(seg.0).ok()?),
        };
        entry?.as_ref()
    }

    /// Mutable entry of a segment in use; `None` for a free or unknown segment.
    pub(crate) fn meta_mut(&mut self, seg: SegId) -> Option<&mut SegMeta> {
        #[cfg(test)]
        self.count_visits(1);
        let entry = match self.ram_idx(seg) {
            Some(idx) => self.ram.get_mut(idx),
            None => self.ssd.get_mut(usize::try_from(seg.0).ok()?),
        };
        entry?.as_mut()
    }

    #[cfg(test)]
    fn count_visits(&self, count: u64) {
        self.segment_visits.set(self.segment_visits.get() + count);
    }

    #[cfg(test)]
    pub(crate) fn take_segment_visits(&self) -> u64 {
        self.segment_visits.replace(0)
    }

    /// Append the record `spec` at `fill` of the `Open` segment `seg` and
    /// update `fill`, `rec_total` and `max_expire`. `None`, with nothing
    /// changed, when the record does not fit before `SEG_SIZE`, or when `seg`
    /// is not an `Open` segment with a `Mutable` image.
    ///
    /// `rec_live` is left to the caller, which raises it when a slot points at
    /// the record. Key and value lengths outside the limits are a programmer
    /// error (`record::encode` panics): requests are checked before they get here.
    pub fn append(&mut self, seg: SegId, spec: &RecordSpec) -> Option<Addr> {
        // A copy of 4 bytes: `meta` borrows the whole table.
        let crc = self.crc.clone();
        let meta = self.meta_mut(seg)?;
        if meta.state != SegState::Open {
            return None;
        }
        let Some(SegImage::Mutable(buf)) = meta.image.as_mut() else {
            return None;
        };
        let start = meta.fill;
        let total_len = encoded_len(spec.key.len(), spec.value.len(), spec.home.is_some());
        let end = start
            .checked_add(total_len)
            .filter(|&end| end <= SEG_SIZE)?;
        let addr = Addr::new(seg, start)?;
        let out = buf.as_mut_slice().get_mut(start as usize..end as usize)?;
        encode(spec, &crc, out);
        meta.max_expire = merge_expire(meta.max_expire, meta.rec_total, spec.expire_at);
        meta.fill = end;
        // At most SEG_SIZE / 40 records fit in a segment.
        meta.rec_total += 1;
        Some(addr)
    }

    /// Decode the record at `addr` from the image of its segment. `None` when
    /// the segment has no image.
    pub fn read(&self, addr: Addr) -> Option<Result<RecordRef<'_>, RecordError>> {
        let bytes = self.meta(addr.seg())?.image.as_ref()?.bytes();
        let offset = addr.offset();
        let max_len = SEG_SIZE.saturating_sub(offset);
        Some(match bytes.get(offset as usize..) {
            Some(rec) => decode(rec, max_len, &self.crc),
            None => Err(RecordError::TooShort),
        })
    }

    /// Decode the framing and header of the record at `addr` from its RAM image
    /// without computing its CRC32C. Only for RAM-only segment images written
    /// by this shard.
    pub(crate) fn read_unchecked_crc(
        &self,
        addr: Addr,
    ) -> Option<Result<RecordRef<'_>, RecordError>> {
        debug_assert!(
            addr.seg().is_ram_only(),
            "unchecked CRC read is only for RAM-only segments"
        );
        let bytes = self.meta(addr.seg())?.image.as_ref()?.bytes();
        let offset = addr.offset();
        let max_len = SEG_SIZE.saturating_sub(offset);
        Some(match bytes.get(offset as usize..) {
            Some(rec) => crate::record::decode_unchecked_crc(rec, max_len),
            None => Err(RecordError::TooShort),
        })
    }

    /// Verify the CRC32C of the `total_len`-byte record at `addr` in its RAM
    /// image.
    pub(crate) fn verify_crc(&self, addr: Addr, total_len: u32) -> bool {
        let Some(bytes) = self
            .meta(addr.seg())
            .and_then(|m| m.image.as_ref())
            .map(SegImage::bytes)
        else {
            return false;
        };
        let Some(rec) = bytes.get(addr.offset() as usize..) else {
            return false;
        };
        crate::record::verify_record_crc(rec, total_len, &self.crc)
    }

    /// Non-binding prefetch hint for the record at `addr` if its segment image
    /// is in RAM. Prefetches header and key; for GET (`read_value`), also
    /// prefetches the first few cache lines of the value.
    #[inline]
    pub(crate) fn prefetch_record(&self, addr: Addr, read_value: bool) {
        let Some(bytes) = self
            .meta(addr.seg())
            .and_then(|m| m.image.as_ref())
            .map(SegImage::bytes)
        else {
            return;
        };
        let off = addr.offset() as usize;
        emberkv_buf::prefetch_bytes(bytes, off);
        if read_value {
            emberkv_buf::prefetch_bytes(bytes, off + 64);
            emberkv_buf::prefetch_bytes(bytes, off + 128);
            emberkv_buf::prefetch_bytes(bytes, off + 192);
        }
    }

    /// Copy an already-validated raw record of `total_len` bytes directly from
    /// RAM segment `src` into open RAM segment `dst` without re-encoding or
    /// recomputing CRC32C. `src.seg()` and `dst` must be distinct RAM segments
    /// and the caller must have verified the source record's CRC and confirmed
    /// every encoded field (including `home`, `epoch`, `expire_at`, `flags`) is
    /// unchanged.
    pub(crate) fn append_raw_from_ram(
        &mut self,
        dst: SegId,
        src: Addr,
        total_len: u32,
        expire_at: u32,
    ) -> Option<Addr> {
        let src_idx = self.ram_idx(src.seg())?;
        let dst_idx = self.ram_idx(dst)?;
        if src_idx == dst_idx {
            return None;
        }
        let src_start = src.offset() as usize;
        let src_end = src_start.checked_add(total_len as usize)?;
        let (src_entry, dst_entry) = if src_idx < dst_idx {
            let (left, right) = self.ram.split_at_mut(dst_idx);
            (left[src_idx].as_ref()?, right[0].as_mut()?)
        } else {
            let (left, right) = self.ram.split_at_mut(src_idx);
            (right[0].as_ref()?, left[dst_idx].as_mut()?)
        };
        if dst_entry.state != SegState::Open {
            return None;
        }
        let src_bytes = src_entry.image.as_ref()?.bytes().get(src_start..src_end)?;
        let Some(SegImage::Mutable(dst_buf)) = dst_entry.image.as_mut() else {
            return None;
        };
        let dst_start = dst_entry.fill;
        let dst_end = dst_start
            .checked_add(total_len)
            .filter(|&end| end <= SEG_SIZE)?;
        let addr = Addr::new(dst, dst_start)?;
        dst_buf
            .as_mut_slice()
            .get_mut(dst_start as usize..dst_end as usize)?
            .copy_from_slice(src_bytes);
        dst_entry.max_expire = merge_expire(dst_entry.max_expire, dst_entry.rec_total, expire_at);
        dst_entry.fill = dst_end;
        dst_entry.rec_total += 1;
        Some(addr)
    }

    /// Move an `Open` segment to `Sealed`. Other segments are left alone.
    pub fn seal(&mut self, seg: SegId) {
        self.change(seg, |m| {
            if m.state == SegState::Open {
                m.state = SegState::Sealed;
            }
        });
    }

    /// RAM segments not in use: `ram_segs - ram_used`.
    pub fn ram_free(&self) -> u32 {
        self.ram_segs.saturating_sub(self.ram_used)
    }

    /// Budgeted SSD segment images occupying RAM.
    pub(crate) fn ssd_images_in_ram(&self) -> u32 {
        let ram_segments = self.ram.len() - self.ram_free_idx.len();
        self.ram_used.saturating_sub(ram_segments as u32)
    }

    /// RAM segments in use, counted as `docs/architecture.md` section 8.1
    /// says: RAM segments allocated and images of SSD segments (not CKPT).
    pub fn ram_used(&self) -> u32 {
        self.ram_used
    }

    /// Ids of the RAM segments that have an entry in the table, counted
    /// entry by entry and not from `ram_used`. Used by the INV-15 check.
    pub fn ram_ids_in_use(&self) -> Vec<SegId> {
        #[cfg(test)]
        self.count_visits(self.ram.len() as u64);
        self.ram
            .iter()
            .enumerate()
            .filter(|(_, m)| m.is_some())
            // idx < ram.len() == ram_segs, which is a u32.
            .map(|(idx, _)| SegId(RAM_SEG_BASE + idx as u32))
            .collect()
    }

    /// Skews the `ram_used` counter by `delta`, as a counter bug would.
    #[cfg(test)]
    pub(crate) fn skew_ram_used_for_test(&mut self, delta: i32) {
        self.ram_used = self.ram_used.wrapping_add_signed(delta);
    }

    /// Skews the durable-class totals by `(dt, dl)`, as a counter bug would.
    #[cfg(test)]
    pub(crate) fn skew_durable_totals_for_test(&mut self, dt: i64, dl: i64) {
        self.durable_rec_total = self.durable_rec_total.wrapping_add_signed(dt);
        self.durable_rec_live = self.durable_rec_live.wrapping_add_signed(dl);
    }

    /// Index in `ram` of a RAM segment id; `None` for SSD ids and ids past the table.
    fn ram_idx(&self, seg: SegId) -> Option<usize> {
        let idx = usize::try_from(seg.0.checked_sub(RAM_SEG_BASE)?).ok()?;
        (idx < self.ram.len()).then_some(idx)
    }

    /// A zeroed image buffer: a spare one wiped, or a new one. `docs/formats.md`
    /// section 7.4 relies on every image being zeroed at allocation.
    fn zeroed_image(&mut self) -> Option<AlignedBuf> {
        match self.spare.pop() {
            Some(mut buf) => {
                buf.as_mut_slice().fill(0);
                Some(buf)
            }
            None => AlignedBuf::zeroed(SEG_BYTES),
        }
    }
}

/// The address of the original and the `total_len` of the hot copy that starts at
/// `rec`; `None` when `rec` is not a hot copy.
fn hot_copy_head(rec: &[u8]) -> Option<(Addr, u32)> {
    if rec.get(HEAD_FLAGS)? & FLAG_HOT_COPY == 0 {
        return None;
    }
    let total_len = rec.get(HEAD_TOTAL_LEN..)?.first_chunk::<4>()?;
    let home = rec.get(HEAD_HOME..)?.first_chunk::<8>()?;
    let home = Addr::from_raw(u64::from_le_bytes(*home)).filter(|a| !a.is_none())?;
    Some((home, u32::from_le_bytes(*total_len)))
}

/// `N` of `docs/architecture.md` section 7.2 for an index and a number of SSD
/// segments in use.
fn ckpt_segs(main_pages: u32, overflow_slots: u64, in_use: u32) -> u32 {
    let fixed = u64::from(main_pages) * CKPT_PAGE_BYTES
        + u64::from(in_use) * CKPT_ENTRY_BYTES
        + CKPT_FIXED_BYTES;
    let bytes = overflow_slots
        .saturating_mul(CKPT_SLOT_BYTES)
        .saturating_add(fixed);
    let segs = bytes.div_ceil(u64::from(SEG_SIZE - SEG_HDR)) + 1;
    // An index of 2^32 buckets with all its overflow slots needs far fewer.
    u32::try_from(segs).unwrap_or(u32::MAX / 4)
}

/// `RESERVE_CKPT` when one checkpoint needs `n` segments.
fn reserve_ckpt_for(n: u32) -> u32 {
    RESERVE_CKPT_ROUNDS * n + RESERVE_CKPT_EXTRA
}

/// Runs of consecutive ids of `ids`, which come in increasing order.
fn runs_of(ids: impl Iterator<Item = SegId>) -> Vec<(SegId, u32)> {
    let mut runs: Vec<(SegId, u32)> = Vec::new();
    for seg in ids {
        match runs.last_mut() {
            Some((first, count)) if first.0 + *count == seg.0 => *count += 1,
            _ => runs.push((seg, 1)),
        }
    }
    runs
}

/// The header fields that place a segment in a chain (D0 and CKPT).
struct Chain {
    first_lsn: Lsn,
    next_seg: Option<SegId>,
    chain_seq: u64,
}

impl Chain {
    /// For a segment outside any chain.
    const NONE: Chain = Chain {
        first_lsn: 0,
        next_seg: None,
        chain_seq: 0,
    };
}

/// True for the durable-class streams D0, D1, D2.
fn is_durable_stream(stream: Stream) -> bool {
    matches!(stream, Stream::D0 | Stream::D1 | Stream::D2)
}

fn sealed_cache(meta: &SegMeta) -> bool {
    meta.state == SegState::Sealed && matches!(meta.stream, Stream::C(_))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CleanerEntry {
    lsn: Lsn,
    dest: usize,
    bytes: u64,
}

fn cleaner_entry(meta: &SegMeta) -> Option<CleanerEntry> {
    if !is_candidate(meta, Lsn::MAX) {
        return None;
    }
    score_segment(meta.fill, meta.rec_live, meta.rec_total, 0)?;
    let bytes = if meta.rec_total == 0 {
        0
    } else {
        (u64::from(meta.fill) * u64::from(meta.rec_live)).div_ceil(u64::from(meta.rec_total))
    };
    Some(CleanerEntry {
        lsn: meta.last_lsn,
        dest: usize::from(dest_stream(meta.stream) == Some(Stream::D2)),
        bytes,
    })
}

/// What `meta` adds to the durable-class garbage totals, `(rec_total, rec_live)`
/// (`docs/architecture.md` section 14.1).
fn counted(meta: &SegMeta) -> (u64, u64) {
    if is_durable_stream(meta.stream) && meta.state == SegState::Sealed && !meta.bad {
        (u64::from(meta.rec_total), u64::from(meta.rec_live))
    } else {
        (0, 0)
    }
}

/// What `meta` adds to the durable-class byte totals, `(SEG_SIZE, est_live_bytes)`,
/// counting unused tails of partially filled sealed durable segments as garbage.
fn counted_bytes(meta: &SegMeta) -> (u64, u64) {
    if is_durable_stream(meta.stream) && meta.state == SegState::Sealed && !meta.bad {
        let live_bytes = if meta.rec_total == 0 || meta.rec_live == 0 {
            0
        } else {
            let eff = effective_fill(meta.fill);
            let live = meta.rec_live.min(meta.rec_total);
            (u64::from(eff) * u64::from(live)) / u64::from(meta.rec_total)
        };
        (u64::from(SEG_SIZE), live_bytes)
    } else {
        (0, 0)
    }
}

/// `max_expire` after appending a record that expires at `expire_at` (0: never)
/// to a segment holding `rec_total` records whose `max_expire` is `current`.
pub(crate) fn merge_expire(current: u32, rec_total: u32, expire_at: u32) -> u32 {
    if rec_total == 0 || expire_at == 0 {
        expire_at
    } else if current == 0 {
        0
    } else {
        current.max(expire_at)
    }
}

#[cfg(test)]
mod restore_tests {
    use super::*;

    const NOW: Time = Time {
        mono_ns: 0,
        wall_s: 9,
    };

    /// The image of a D0 segment another table opened.
    fn image(seg: SegId) -> AlignedBuf {
        let mut t = SegTab::new(1, 20, 7);
        assert!(t.restore_reserved(seg, Stream::D0));
        t.set_next_seg_seq(41);
        assert!(t.open_reserved(seg, 5, Some(SegId(9)), 3, NOW));
        let mut buf = AlignedBuf::zeroed(SEG_BYTES).expect("buffer");
        let bytes = t.meta(seg).and_then(|m| m.image.as_ref()).expect("image");
        buf.as_mut_slice().copy_from_slice(bytes.bytes());
        buf
    }

    #[test]
    fn restored_segments_leave_the_free_list_and_count_their_image() {
        let mut t = SegTab::new(1, 8, 7);
        let seg = SegId(3);
        assert!(t.restore_d0(seg, image(seg)));
        let m = t.meta(seg).expect("in use");
        assert_eq!((m.state, m.stream), (SegState::Sealed, Stream::D0));
        assert_eq!((m.fill, m.flushed, m.durable), (SEG_HDR, 0, 0));
        assert_eq!((m.seg_seq, m.first_lsn, m.last_lsn), (41, 5, 0));
        let alloc = (m.free_at_alloc, m.reserve_at_alloc, m.bad);
        assert_eq!(alloc, (NONE_U32, 0, false));
        assert_eq!((t.ram_used(), t.ssd_free()), (1, 7));
        t.replayed(seg, 200, 5, 90);
        t.replayed(seg, BLOCK, 6, 80);
        let m = t.meta(seg).expect("in use");
        assert_eq!((m.first_lsn, m.last_lsn, m.rec_total), (5, 6, 2));
        assert_eq!((m.fill, m.flushed, m.durable), (BLOCK, BLOCK, BLOCK));
        assert_eq!(m.max_expire, 90);
        // Not twice, not without RAM, not without a header.
        assert!(!t.restore_reserved(seg, Stream::D0));
        assert!(!t.restore_d0(SegId(4), image(SegId(4))));
        assert!(t.restore_reserved(SegId(4), Stream::D0));
        assert!(!t.restore_reserved(SegId(8), Stream::D0), "past the table");
        let mut t = SegTab::new(1, 8, 7);
        let blank = AlignedBuf::zeroed(SEG_BYTES).expect("buffer");
        assert!(!t.restore_d0(seg, blank));
        assert_eq!((t.ram_used(), t.ssd_free()), (0, 8));
    }

    #[test]
    fn free_ranges_joins_consecutive_ids() {
        let mut t = SegTab::new(0, 8, 7);
        assert_eq!(t.free_ranges(), [(SegId(0), 8)]);
        for s in [0, 3, 4, 7] {
            assert!(t.restore_reserved(SegId(s), Stream::D0));
        }
        assert_eq!(t.free_ranges(), [(SegId(1), 2), (SegId(5), 2)]);
    }
}

/// A compaction candidate, ordered by live bytes and then by age.
pub(crate) type RamRank = (u32, u64, SegId);

/// Queue of sealed segment ids, first in, first out. RAM segments also have
/// an indexed min-heap for fit-mode eviction. A shared insertion order merges
/// the RAM links with the plain FIFO of D0 images.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Fifo {
    q: VecDeque<(u64, SegId)>,
    ram: Option<RamQueue>,
    next_order: u64,
}

const NO_HEAP_INDEX: usize = usize::MAX;

#[derive(Debug, Clone, PartialEq)]
struct RamLink {
    prev: Option<SegId>,
    next: Option<SegId>,
    heap_index: usize,
    order: u64,
}

#[derive(Debug, Clone, PartialEq)]
struct RamQueue {
    links: Vec<RamLink>,
    head: Option<SegId>,
    tail: Option<SegId>,
    heap: Vec<RamRank>,
}

impl RamQueue {
    fn index(seg: SegId) -> usize {
        (seg.0 - RAM_SEG_BASE) as usize
    }

    fn sift_up(&mut self, mut i: usize) {
        let item = self.heap[i];
        let mut moved = false;
        while i > 0 {
            let parent = (i - 1) / 2;
            let parent_item = self.heap[parent];
            if parent_item <= item {
                break;
            }
            self.heap[i] = parent_item;
            self.links[Self::index(parent_item.2)].heap_index = i;
            i = parent;
            moved = true;
        }
        if moved {
            self.heap[i] = item;
            self.links[Self::index(item.2)].heap_index = i;
        }
    }

    fn sift_down(&mut self, mut i: usize) {
        let item = self.heap[i];
        let len = self.heap.len();
        let mut moved = false;
        loop {
            let left = 2 * i + 1;
            if left >= len {
                break;
            }
            let right = left + 1;
            let child = if right < len && self.heap[right] < self.heap[left] {
                right
            } else {
                left
            };
            let child_item = self.heap[child];
            if item <= child_item {
                break;
            }
            self.heap[i] = child_item;
            self.links[Self::index(child_item.2)].heap_index = i;
            i = child;
            moved = true;
        }
        if moved {
            self.heap[i] = item;
            self.links[Self::index(item.2)].heap_index = i;
        }
    }

    fn sift(&mut self, i: usize) {
        if i > 0 && self.heap[i] < self.heap[(i - 1) / 2] {
            self.sift_up(i);
        } else {
            self.sift_down(i);
        }
    }

    fn push(&mut self, rank: RamRank, order: u64) {
        let seg = rank.2;
        let i = Self::index(seg);
        assert_eq!(self.links[i].heap_index, NO_HEAP_INDEX);
        self.links[i] = RamLink {
            prev: self.tail,
            next: None,
            heap_index: self.heap.len(),
            order,
        };
        if let Some(tail) = self.tail.replace(seg) {
            self.links[Self::index(tail)].next = Some(seg);
        } else {
            self.head = Some(seg);
        }
        self.heap.push(rank);
        self.sift(self.heap.len() - 1);
    }

    fn remove(&mut self, seg: SegId) {
        let link = &mut self.links[Self::index(seg)];
        let i = std::mem::replace(&mut link.heap_index, NO_HEAP_INDEX);
        if i == NO_HEAP_INDEX {
            return;
        }
        let (prev, next) = (link.prev.take(), link.next.take());
        if let Some(prev) = prev {
            self.links[Self::index(prev)].next = next;
        } else {
            self.head = next;
        }
        if let Some(next) = next {
            self.links[Self::index(next)].prev = prev;
        } else {
            self.tail = prev;
        }
        self.heap.swap_remove(i);
        if i < self.heap.len() {
            self.links[Self::index(self.heap[i].2)].heap_index = i;
            self.sift(i);
        }
    }
}

impl Fifo {
    pub fn new() -> Fifo {
        Fifo::default()
    }

    pub(crate) fn for_ram(ram_segs: u32) -> Fifo {
        Fifo {
            q: VecDeque::new(),
            ram: Some(RamQueue {
                links: vec![
                    RamLink {
                        prev: None,
                        next: None,
                        heap_index: NO_HEAP_INDEX,
                        order: 0,
                    };
                    ram_segs as usize
                ],
                head: None,
                tail: None,
                heap: Vec::with_capacity(ram_segs as usize),
            }),
            next_order: 0,
        }
    }

    pub fn push_back(&mut self, seg: SegId) {
        self.q.push_back((self.next_order, seg));
        self.next_order += 1;
    }

    pub(crate) fn push_ranked(&mut self, rank: RamRank) {
        if let Some(ram) = &mut self.ram {
            ram.push(rank, self.next_order);
            self.next_order += 1;
        } else {
            self.push_back(rank.2);
        }
    }

    pub(crate) fn update_rank(&mut self, seg: SegId, live_bytes: u32) {
        if let Some(ram) = &mut self.ram {
            let i = ram.links[RamQueue::index(seg)].heap_index;
            if i != NO_HEAP_INDEX {
                let old = ram.heap[i].0;
                if live_bytes == old {
                    return;
                }
                ram.heap[i].0 = live_bytes;
                if live_bytes < old {
                    ram.sift_up(i);
                } else {
                    ram.sift_down(i);
                }
            }
        }
    }

    /// At most N ranks in ascending order. The frontier starts at the root
    /// and gains at most one entry per visited node.
    pub(crate) fn ranked<const N: usize>(&self) -> impl Iterator<Item = RamRank> + '_ {
        let heap = self.ram.as_ref().map_or(&[][..], |ram| ram.heap.as_slice());
        let mut frontier = [0; N];
        let mut len = usize::from(!heap.is_empty() && N > 0);
        std::iter::from_fn(move || {
            let pos = (0..len).min_by_key(|&i| heap[frontier[i]])?;
            let node = frontier[pos];
            len -= 1;
            frontier[pos] = frontier[len];
            for child in [2 * node + 1, 2 * node + 2] {
                if child < heap.len() && len < N {
                    frontier[len] = child;
                    len += 1;
                }
            }
            Some(heap[node])
        })
        .take(N)
    }

    pub fn pop_front(&mut self) -> Option<SegId> {
        if let Some(ram) = &mut self.ram {
            if let Some(seg) = ram.head {
                let order = ram.links[RamQueue::index(seg)].order;
                if self.q.front().is_none_or(|&(front, _)| order < front) {
                    ram.remove(seg);
                    return Some(seg);
                }
            }
        }
        self.q.pop_front().map(|(_, seg)| seg)
    }

    pub fn len(&self) -> usize {
        self.q.len() + self.ram.as_ref().map_or(0, |ram| ram.heap.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The queued ids, oldest first.
    pub fn ids(&self) -> Vec<SegId> {
        self.iter().collect()
    }

    /// Iterates over the queued ids, oldest first, without allocating.
    pub fn iter(&self) -> impl Iterator<Item = SegId> + '_ {
        let mut ranked = self
            .ram
            .iter()
            .flat_map(|ram| {
                std::iter::successors(ram.head, |&seg| ram.links[RamQueue::index(seg)].next)
                    .map(|seg| (ram.links[RamQueue::index(seg)].order, seg))
            })
            .peekable();
        let mut plain = self.q.iter().copied().peekable();
        std::iter::from_fn(move || {
            match (ranked.peek(), plain.peek()) {
                (Some(a), Some(b)) if a < b => ranked.next(),
                (Some(_), None) => ranked.next(),
                _ => plain.next(),
            }
            .map(|(_, seg)| seg)
        })
    }

    /// Removes `seg` from the queue, keeping the order of the rest.
    pub fn remove(&mut self, seg: SegId) {
        if let Some(ram) = &mut self.ram {
            if seg.is_ram_only() {
                ram.remove(seg);
                if !cfg!(test) {
                    return;
                }
            }
        }
        if self.q.front().is_some_and(|&(_, front)| front == seg) && !cfg!(test) {
            self.q.pop_front();
        } else {
            self.q.retain(|&(_, queued)| queued != seg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consts::{BLOCK, KEY_MAX, RAM_SEGS_MIN, REC_ALIGN, REC_HDR, VAL_MAX};
    use crate::record::{decode_seg_header, walk_segment, WalkStop};
    use crate::types::Class;

    const STORE_ID: u64 = 0x0123_4567_89AB_CDEF;

    fn at(wall_s: u32) -> Time {
        Time {
            mono_ns: u64::from(wall_s) * 1_000_000_000,
            wall_s,
        }
    }

    fn ram(i: u32) -> SegId {
        SegId(RAM_SEG_BASE + i)
    }

    fn cache_spec<'a>(key: &'a [u8], value: &'a [u8], expire_at: u32) -> RecordSpec<'a> {
        RecordSpec {
            lsn: 0,
            epoch: 0,
            expire_at,
            class: Class::Cache,
            tombstone: false,
            home: None,
            key,
            value,
        }
    }

    /// Spec with a one-byte key, so `value_for_total` sets its `total_len`.
    fn spec_of_len(value: &[u8]) -> RecordSpec<'_> {
        cache_spec(b"k", value, 0)
    }

    /// Value giving a one-byte-key record a `total_len` of exactly `total`
    /// (a multiple of 8, at least 40):
    /// `round_up_8(REC_HDR + 1 + val_len) == total` for `val_len = total - REC_HDR - 1`.
    fn value_for_total(total: u32) -> Vec<u8> {
        let val_len = (total - REC_HDR - 1) as usize;
        assert!(val_len <= VAL_MAX, "total {total} needs a value too long");
        assert_eq!(encoded_len(1, val_len, false), total);
        vec![0xA5; val_len]
    }

    fn image(t: &SegTab, seg: SegId) -> &[u8] {
        t.meta(seg)
            .expect("segment in use")
            .image
            .as_ref()
            .expect("segment has an image")
            .bytes()
    }

    fn fill(t: &SegTab, seg: SegId) -> u32 {
        t.meta(seg).expect("segment in use").fill
    }

    fn assert_budget(t: &SegTab, ram_segs: u32) {
        assert_eq!(t.ram_free() + t.ram_used(), ram_segs);
        assert!(t.ram_used() <= ram_segs, "INV-15");
    }

    #[test]
    fn seg_state_codes_match_the_checkpoint_table() {
        assert_eq!(SegState::Free as u8, 0);
        assert_eq!(SegState::Reserved as u8, 1);
        assert_eq!(SegState::Open as u8, 2);
        assert_eq!(SegState::Sealed as u8, 3);
        assert_eq!(SegState::PendingFree as u8, 4);
    }

    // Acceptance 1.
    #[test]
    fn alloc_until_full_then_freed_id_comes_back() {
        for ram_segs in [1, 3, RAM_SEGS_MIN] {
            let mut t = SegTab::new(ram_segs, 0, 0);
            assert_eq!(t.ram_free(), ram_segs);
            assert_eq!(t.ram_used(), 0);
            for i in 0..ram_segs {
                assert_eq!(t.alloc_ram(Stream::RamNew, at(10)), Some(ram(i)));
                assert_eq!(t.ram_used(), i + 1);
                assert_budget(&t, ram_segs);
            }
            assert_eq!(t.alloc_ram(Stream::RamNew, at(10)), None);
            assert_eq!(t.alloc_ram(Stream::RamHot, at(10)), None);
            assert_eq!(t.ram_free(), 0);
            assert_eq!(t.ram_used(), ram_segs);

            let back = ram(ram_segs / 2);
            t.free_ram(back);
            assert_eq!(t.ram_free(), 1);
            assert!(t.meta(back).is_none());
            assert_eq!(t.alloc_ram(Stream::RamHot, at(11)), Some(back));
            assert_eq!(t.alloc_ram(Stream::RamNew, at(11)), None);
            assert_budget(&t, ram_segs);
        }
    }

    #[test]
    fn alloc_takes_the_smallest_free_id() {
        let mut t = SegTab::new(RAM_SEGS_MIN, 0, 0);
        for _ in 0..RAM_SEGS_MIN {
            t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        }
        for i in [6, 2, 4] {
            t.free_ram(ram(i));
        }
        assert_eq!(t.ram_free(), 3);
        assert_eq!(t.alloc_ram(Stream::RamNew, at(1)), Some(ram(2)));
        assert_eq!(t.alloc_ram(Stream::RamHot, at(1)), Some(ram(4)));
        assert_eq!(t.alloc_ram(Stream::RamNew, at(1)), Some(ram(6)));
        assert_eq!(t.alloc_ram(Stream::RamNew, at(1)), None);
    }

    #[test]
    fn free_of_a_free_or_unknown_segment_changes_nothing() {
        let mut t = SegTab::new(4, 0, 0);
        let a = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        t.free_ram(a);
        t.free_ram(a);
        t.free_ram(ram(3));
        t.free_ram(ram(4));
        t.free_ram(SegId(0));
        t.free_ram(SegId(RAM_SEG_BASE - 1));
        assert_eq!(t.ram_used(), 0);
        assert_eq!(t.ram_free(), 4);
        for i in 0..4 {
            assert_eq!(t.alloc_ram(Stream::RamNew, at(1)), Some(ram(i)));
        }
        assert_eq!(t.alloc_ram(Stream::RamNew, at(1)), None);
    }

    #[test]
    #[should_panic(expected = "alloc_ram for stream")]
    fn alloc_ram_for_an_ssd_stream_is_a_programmer_error() {
        let mut t = SegTab::new(4, 0, 0);
        let _ = t.alloc_ram(Stream::D0, at(1));
    }

    #[test]
    #[should_panic(expected = "ram_segs")]
    fn ram_ids_past_the_address_space_are_a_programmer_error() {
        let _ = SegTab::new(RAM_SEGS_LIMIT + 1, 0, 0);
    }

    // Acceptance 2.
    #[test]
    fn append_gives_rising_aligned_addresses_until_full() {
        let mut t = SegTab::new(RAM_SEGS_MIN, 0, 0);
        let seg = t.alloc_ram(Stream::RamNew, at(5)).expect("room");
        assert_eq!(fill(&t, seg), SEG_HDR);

        let key = [7u8; KEY_MAX];
        let value = vec![9u8; VAL_MAX];
        let big = cache_spec(&key, &value, 0);
        let big_len = encoded_len(KEY_MAX, VAL_MAX, false);
        let mut prev_end = SEG_HDR;
        let mut n = 0u32;
        while let Some(addr) = t.append(seg, &big) {
            assert_eq!(addr.seg(), seg);
            assert_eq!(addr.offset(), prev_end, "record {n}");
            assert!(addr.offset().is_multiple_of(REC_ALIGN));
            prev_end += big_len;
            assert_eq!(fill(&t, seg), prev_end);
            n += 1;
        }
        assert_eq!(n, (SEG_SIZE - SEG_HDR) / big_len);
        assert_eq!(fill(&t, seg), SEG_HDR + n * big_len);

        // The failed append changed nothing, and later failures neither.
        let room = SEG_SIZE - fill(&t, seg);
        assert!(room < big_len);
        assert_eq!(t.append(seg, &big), None);
        assert_eq!(fill(&t, seg), SEG_SIZE - room);

        // One record 8 bytes too long for the room is refused...
        let too_long = value_for_total(room + REC_ALIGN);
        assert_eq!(t.append(seg, &spec_of_len(&too_long)), None);
        assert_eq!(fill(&t, seg), SEG_SIZE - room);
        // ...and one that ends exactly at SEG_SIZE is taken.
        let exact = value_for_total(room);
        let addr = t.append(seg, &spec_of_len(&exact)).expect("exact fit");
        assert_eq!(addr.offset(), SEG_SIZE - room);
        assert_eq!(fill(&t, seg), SEG_SIZE);
        // Nothing fits any more, not even the smallest record.
        assert_eq!(t.append(seg, &cache_spec(b"k", b"", 0)), None);
        assert_eq!(fill(&t, seg), SEG_SIZE);
    }

    #[test]
    fn append_of_a_hot_copy_counts_its_home() {
        let mut t = SegTab::new(RAM_SEGS_MIN, 0, 0);
        let seg = t.alloc_ram(Stream::RamHot, at(5)).expect("room");
        let home = Addr::new(SegId(17), 4096).expect("valid address");
        let spec = RecordSpec {
            lsn: 42,
            epoch: 0,
            expire_at: 0,
            class: Class::Durable,
            tombstone: false,
            home: Some(home),
            key: b"key",
            value: b"value",
        };
        let a = t.append(seg, &spec).expect("room");
        let b = t.append(seg, &spec).expect("room");
        assert_eq!(b.offset() - a.offset(), encoded_len(3, 5, true));
        let rec = t.read(a).expect("image").expect("valid record");
        assert_eq!(rec.home, Some(home));
        assert_eq!(rec.lsn, 42);
    }

    #[test]
    fn append_refuses_segments_that_are_not_open_and_mutable() {
        let mut t = SegTab::new(RAM_SEGS_MIN, 0, 0);
        let spec = cache_spec(b"key", b"value", 0);

        // Never allocated, SSD id, freed.
        assert_eq!(t.append(ram(0), &spec), None);
        assert_eq!(t.append(SegId(3), &spec), None);
        let freed = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        t.free_ram(freed);
        assert_eq!(t.append(freed, &spec), None);

        // Sealed.
        let sealed = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        t.append(sealed, &spec).expect("open segment takes records");
        t.seal(sealed);
        let before = t.meta(sealed).expect("in use").clone();
        assert_eq!(t.append(sealed, &spec), None);
        assert_eq!(t.meta(sealed), Some(&before));

        // Open but frozen.
        let frozen = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        let meta = t.meta_mut(frozen).expect("in use");
        let Some(SegImage::Mutable(buf)) = meta.image.take() else {
            panic!("fresh segment has a mutable image");
        };
        meta.image = Some(SegImage::Frozen(Rc::new(buf)));
        let before = t.meta(frozen).expect("in use").clone();
        assert_eq!(t.append(frozen, &spec), None);
        assert_eq!(t.meta(frozen), Some(&before));
    }

    // Acceptance 3.
    #[test]
    fn read_returns_what_was_appended_until_the_segment_is_freed() {
        let mut t = SegTab::new(RAM_SEGS_MIN, 0, 0);
        let seg = t.alloc_ram(Stream::RamNew, at(5)).expect("room");
        // Records 3, 10, 17, ... are delete records, which carry no value.
        let values: Vec<Vec<u8>> = (0..40u32)
            .map(|i| match i % 7 {
                3 => Vec::new(),
                _ => vec![i as u8; (i as usize * 211) % (VAL_MAX + 1)],
            })
            .collect();
        let keys: Vec<Vec<u8>> = (0..40u32)
            .map(|i| format!("key-{i}").into_bytes())
            .collect();
        let mut addrs = Vec::new();
        for i in 0..40 {
            let spec = RecordSpec {
                lsn: 0,
                epoch: 0,
                expire_at: 1000 + i as u32,
                class: Class::Cache,
                tombstone: i % 7 == 3,
                home: None,
                key: &keys[i],
                value: &values[i],
            };
            addrs.push(t.append(seg, &spec).expect("room"));
        }
        // Read after all appends, then again once the segment is sealed.
        for round in 0..2 {
            for (i, &addr) in addrs.iter().enumerate() {
                let rec = t.read(addr).expect("image").expect("valid record");
                assert_eq!(rec.key, &keys[i][..], "round {round} record {i}");
                assert_eq!(rec.value, &values[i][..]);
                assert_eq!(rec.expire_at, 1000 + i as u32);
                assert_eq!(rec.tombstone, i % 7 == 3);
                assert_eq!(rec.class, Class::Cache);
                assert_eq!(rec.home, None);
                assert_eq!(rec.lsn, 0);
                assert_eq!(rec.epoch, 0);
                assert_eq!(
                    rec.total_len,
                    encoded_len(keys[i].len(), values[i].len(), false)
                );
            }
            t.seal(seg);
        }

        t.free_ram(seg);
        for &addr in &addrs {
            assert!(t.read(addr).is_none());
        }
        // Reallocated under the same id: the old addresses read zeros.
        assert_eq!(t.alloc_ram(Stream::RamNew, at(6)), Some(seg));
        assert_eq!(t.read(addrs[0]), Some(Err(RecordError::BadLength)));
    }

    #[test]
    fn read_without_an_image_is_none() {
        let mut t = SegTab::new(RAM_SEGS_MIN, 0, 0);
        let seg = t.alloc_ram(Stream::RamNew, at(5)).expect("room");
        let addr = t.append(seg, &cache_spec(b"k", b"v", 0)).expect("room");
        // Never-allocated RAM id, id past the table, SSD id, no address.
        let other = Addr::new(ram(1), SEG_HDR).expect("valid address");
        let past = Addr::new(ram(RAM_SEGS_MIN), SEG_HDR).expect("valid address");
        let ssd = Addr::new(SegId(0), SEG_HDR).expect("valid address");
        assert!(t.read(other).is_none());
        assert!(t.read(past).is_none());
        assert!(t.read(ssd).is_none());
        assert!(t.read(Addr::NONE).is_none());
        // A segment in use whose image was dropped.
        t.meta_mut(seg).expect("in use").image = None;
        assert!(t.read(addr).is_none());
    }

    #[test]
    fn read_works_on_a_frozen_image() {
        let mut t = SegTab::new(RAM_SEGS_MIN, 0, 0);
        let seg = t.alloc_ram(Stream::RamNew, at(5)).expect("room");
        let addr = t
            .append(seg, &cache_spec(b"k", b"frozen", 0))
            .expect("room");
        let meta = t.meta_mut(seg).expect("in use");
        let Some(SegImage::Mutable(buf)) = meta.image.take() else {
            panic!("fresh segment has a mutable image");
        };
        meta.image = Some(SegImage::Frozen(Rc::new(buf)));
        let rec = t.read(addr).expect("image").expect("valid record");
        assert_eq!(rec.value, b"frozen");
    }

    #[test]
    fn read_past_fill_is_an_invalid_record() {
        let mut t = SegTab::new(RAM_SEGS_MIN, 0, 0);
        let seg = t.alloc_ram(Stream::RamNew, at(5)).expect("room");
        let addr = t.append(seg, &cache_spec(b"k", b"v", 0)).expect("room");
        let past = Addr::new(seg, fill(&t, seg)).expect("valid address");
        assert_eq!(t.read(past), Some(Err(RecordError::BadLength)));
        let last = Addr::new(seg, SEG_SIZE - REC_ALIGN).expect("valid address");
        assert_eq!(t.read(last), Some(Err(RecordError::TooShort)));
        assert!(matches!(t.read(addr), Some(Ok(_))));
    }

    // Acceptance 4.
    #[test]
    fn every_new_segment_has_a_valid_header() {
        for store_id in [STORE_ID, 0, u64::MAX] {
            let mut t = SegTab::new(3, 0, store_id);
            let mut wall = 1_700_000_000u32;
            for round in 0..12u32 {
                // seg_seq counts from 1, one per allocation.
                let expected_seq = u64::from(round) + 1;
                let stream = if round % 3 == 1 {
                    Stream::RamHot
                } else {
                    Stream::RamNew
                };
                // A full table refuses without using up a seg_seq.
                if t.ram_free() == 0 {
                    assert_eq!(t.alloc_ram(stream, at(wall)), None);
                    t.free_ram(ram(round % 3));
                }
                let seg = t.alloc_ram(stream, at(wall)).expect("room");
                let h = decode_seg_header(image(&t, seg)).expect("valid header");
                assert_eq!(h.stream, stream);
                assert_eq!(h.seg_id, seg);
                assert_eq!(h.seg_seq, expected_seq, "round {round}");
                assert_eq!(h.first_lsn, 0);
                assert_eq!(h.next_seg, None);
                assert_eq!(h.chain_seq, 0);
                assert_eq!(h.epoch, 0);
                assert_eq!(h.store_id, store_id);
                assert_eq!(h.created_s, wall);
                let meta = t.meta(seg).expect("in use");
                assert_eq!(meta.seg_seq, expected_seq);
                assert_eq!(meta.stream, stream);
                wall += 17 * round + 1;
            }
        }
    }

    #[test]
    fn header_takes_wall_seconds_not_monotonic_time() {
        let mut t = SegTab::new(2, 0, STORE_ID);
        let now = Time {
            mono_ns: 5_000_000_000,
            wall_s: 123,
        };
        let seg = t.alloc_ram(Stream::RamNew, now).expect("room");
        let h = decode_seg_header(image(&t, seg)).expect("valid header");
        assert_eq!(h.created_s, 123);
    }

    // Acceptance 5.
    #[test]
    fn rec_total_counts_appends() {
        let mut t = SegTab::new(RAM_SEGS_MIN, 0, 0);
        let seg = t.alloc_ram(Stream::RamNew, at(5)).expect("room");
        let other = t.alloc_ram(Stream::RamNew, at(5)).expect("room");
        let value = vec![1u8; 3000];
        let spec = cache_spec(b"key", &value, 0);
        let mut n = 0;
        while t.append(seg, &spec).is_some() {
            n += 1;
            assert_eq!(t.meta(seg).expect("in use").rec_total, n);
        }
        assert!(n > 300);
        // Failed appends do not count; the other segment is untouched.
        assert_eq!(t.append(seg, &spec), None);
        assert_eq!(t.meta(seg).expect("in use").rec_total, n);
        assert_eq!(t.meta(other).expect("in use").rec_total, 0);
        // append does not touch rec_live; the caller owns it.
        assert_eq!(t.meta(seg).expect("in use").rec_live, 0);
    }

    #[test]
    fn max_expire_is_the_latest_expiry_or_zero() {
        let mut t = SegTab::new(RAM_SEGS_MIN, 0, 0);
        let max_expire = |t: &SegTab, seg| t.meta(seg).expect("in use").max_expire;

        let a = t.alloc_ram(Stream::RamNew, at(5)).expect("room");
        assert_eq!(max_expire(&t, a), 0);
        t.append(a, &cache_spec(b"k", b"v", 100)).expect("room");
        assert_eq!(max_expire(&t, a), 100);
        t.append(a, &cache_spec(b"k", b"v", 50)).expect("room");
        assert_eq!(max_expire(&t, a), 100);
        t.append(a, &cache_spec(b"k", b"v", 300)).expect("room");
        assert_eq!(max_expire(&t, a), 300);
        t.append(a, &cache_spec(b"k", b"v", 0)).expect("room");
        assert_eq!(max_expire(&t, a), 0);
        t.append(a, &cache_spec(b"k", b"v", 900)).expect("room");
        assert_eq!(max_expire(&t, a), 0);

        // A first record with no expiry, then one with an expiry.
        let b = t.alloc_ram(Stream::RamNew, at(5)).expect("room");
        t.append(b, &cache_spec(b"k", b"v", 0)).expect("room");
        t.append(b, &cache_spec(b"k", b"v", 70)).expect("room");
        assert_eq!(max_expire(&t, b), 0);

        // A failed append leaves it alone.
        let c = t.alloc_ram(Stream::RamNew, at(5)).expect("room");
        t.append(c, &cache_spec(b"k", b"v", 40)).expect("room");
        t.meta_mut(c).expect("in use").fill = SEG_SIZE - REC_ALIGN;
        assert_eq!(t.append(c, &cache_spec(b"k", b"v", 0)), None);
        assert_eq!(max_expire(&t, c), 40);
    }

    // Acceptance 6.
    #[test]
    fn reallocated_segment_starts_from_a_zeroed_image() {
        let mut t = SegTab::new(RAM_SEGS_MIN, 0, STORE_ID);
        let seg = t.alloc_ram(Stream::RamNew, at(5)).expect("room");
        let value = vec![0xFFu8; VAL_MAX];
        // Several blocks of records, so stale bytes would cross block starts.
        for _ in 0..(3 * BLOCK / VAL_MAX as u32 + 2) {
            t.append(seg, &cache_spec(b"stale", &value, 0))
                .expect("room");
        }
        assert!(fill(&t, seg) > 3 * BLOCK);
        t.free_ram(seg);

        assert_eq!(t.alloc_ram(Stream::RamHot, at(6)), Some(seg));
        let img = image(&t, seg);
        assert_eq!(img.len(), SEG_BYTES);
        assert!(img[SEG_HDR as usize..].iter().all(|&b| b == 0));
        let mut visited = 0;
        let stop = walk_segment(img, SEG_HDR, t.record_crc(), |_, _| {
            visited += 1;
            true
        });
        assert_eq!(stop, WalkStop::End);
        assert_eq!(visited, 0);
        let h = decode_seg_header(img).expect("valid header");
        assert_eq!(h.stream, Stream::RamHot);
        assert_eq!(h.seg_seq, 2);
        assert_eq!(fill(&t, seg), SEG_HDR);
        assert_eq!(t.meta(seg).expect("in use").rec_total, 0);
    }

    #[test]
    fn frozen_images_are_zeroed_too_when_their_buffer_comes_back() {
        for keep_outside_ref in [false, true] {
            let mut t = SegTab::new(1, 0, 0);
            let seg = t.alloc_ram(Stream::RamNew, at(5)).expect("room");
            t.append(seg, &cache_spec(b"stale", &[0xEE; 4000], 0))
                .expect("room");
            let meta = t.meta_mut(seg).expect("in use");
            let Some(SegImage::Mutable(buf)) = meta.image.take() else {
                panic!("fresh segment has a mutable image");
            };
            let shared = Rc::new(buf);
            meta.image = Some(SegImage::Frozen(Rc::clone(&shared)));
            let outside = keep_outside_ref.then_some(shared);
            t.free_ram(seg);

            assert_eq!(t.alloc_ram(Stream::RamNew, at(6)), Some(seg));
            assert!(image(&t, seg)[SEG_HDR as usize..].iter().all(|&b| b == 0));
            assert!(matches!(
                t.meta(seg).expect("in use").image,
                Some(SegImage::Mutable(_))
            ));
            // A buffer still shared outside is never written to.
            if let Some(outside) = outside {
                assert_eq!(outside.as_slice()[SEG_HDR as usize + 40], 0xEE);
            }
        }
    }

    #[test]
    fn spare_buffers_never_exceed_free_segments() {
        let mut t = SegTab::new(4, 0, 0);
        let segs: Vec<SegId> = (0..4)
            .map(|_| t.alloc_ram(Stream::RamNew, at(1)).expect("room"))
            .collect();
        for &seg in &segs {
            t.free_ram(seg);
            assert!(t.spare.len() <= t.ram_free_idx.len());
        }
        assert_eq!(t.spare.len(), 4);
        // A foreign buffer of the wrong size is not kept.
        let seg = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        let small = AlignedBuf::zeroed(BLOCK as usize).expect("valid length");
        t.meta_mut(seg).expect("in use").image = Some(SegImage::Mutable(small));
        t.free_ram(seg);
        assert_eq!(t.spare.len(), 3);
        assert!(t.spare.iter().all(|b| b.len() == SEG_BYTES));
    }

    // Acceptance 7.
    #[test]
    fn new_ram_segment_meta_is_fresh() {
        let mut t = SegTab::new(RAM_SEGS_MIN, 0, STORE_ID);
        let seg = t.alloc_ram(Stream::RamHot, at(77)).expect("room");
        let check = |t: &SegTab, seg: SegId, stream: Stream, seg_seq: u64| {
            let m = t.meta(seg).expect("in use");
            assert!(!m.bad);
            assert_eq!(m.free_at_alloc, NONE_U32);
            assert_eq!(m.reserve_at_alloc, 0);
            assert_eq!(m.state, SegState::Open);
            assert_eq!(m.stream, stream);
            assert!(matches!(m.image, Some(SegImage::Mutable(_))));
            assert_eq!(m.fill, SEG_HDR);
            assert_eq!(m.flushed, 0);
            assert_eq!(m.durable, 0);
            assert_eq!(m.rec_total, 0);
            assert_eq!(m.rec_live, 0);
            assert_eq!(m.max_expire, 0);
            assert_eq!(m.seg_seq, seg_seq);
            assert_eq!(m.first_lsn, 0);
            assert_eq!(m.last_lsn, 0);
        };
        check(&t, seg, Stream::RamHot, 1);

        // Dirty every field, free, reallocate: the entry is fresh again.
        t.append(seg, &cache_spec(b"k", b"v", 9)).expect("room");
        let m = t.meta_mut(seg).expect("in use");
        m.bad = true;
        m.free_at_alloc = 3;
        m.reserve_at_alloc = 2;
        m.flushed = 4096;
        m.durable = 4096;
        m.rec_live = 5;
        m.first_lsn = 8;
        m.last_lsn = 9;
        t.seal(seg);
        t.free_ram(seg);
        assert_eq!(t.alloc_ram(Stream::RamNew, at(78)), Some(seg));
        check(&t, seg, Stream::RamNew, 2);
    }

    #[test]
    fn seal_moves_open_to_sealed_and_keeps_the_image() {
        let mut t = SegTab::new(RAM_SEGS_MIN, 0, 0);
        let seg = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        let addr = t.append(seg, &cache_spec(b"k", b"v", 0)).expect("room");
        t.seal(seg);
        let m = t.meta(seg).expect("in use");
        assert_eq!(m.state, SegState::Sealed);
        assert!(matches!(m.image, Some(SegImage::Mutable(_))));
        assert!(matches!(t.read(addr), Some(Ok(_))));
        // Sealing twice, or sealing a free or unknown id, changes nothing.
        t.seal(seg);
        assert_eq!(t.meta(seg).expect("in use").state, SegState::Sealed);
        t.seal(ram(5));
        t.seal(SegId(0));
        assert!(t.meta(ram(5)).is_none());
        // Only Open moves: a segment set to PendingFree stays there.
        let other = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        t.meta_mut(other).expect("in use").state = SegState::PendingFree;
        t.seal(other);
        assert_eq!(t.meta(other).expect("in use").state, SegState::PendingFree);
        assert_eq!(t.ram_used(), 2);
    }

    #[test]
    fn meta_covers_only_segments_in_use() {
        let mut t = SegTab::new(2, 0, 0);
        assert!(t.meta(ram(0)).is_none());
        assert!(t.meta_mut(ram(0)).is_none());
        let seg = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        assert!(t.meta(seg).is_some());
        assert!(t.meta_mut(seg).is_some());
        assert!(t.meta(ram(2)).is_none());
        assert!(t.meta(SegId(0)).is_none());
        assert!(t.meta(SegId(RAM_SEG_BASE - 1)).is_none());
        assert!(t.meta(SegId(u32::MAX)).is_none());
        t.meta_mut(seg).expect("in use").rec_live = 11;
        assert_eq!(t.meta(seg).expect("in use").rec_live, 11);
    }

    #[test]
    fn seg_image_equality_compares_variant_and_bytes() {
        let a = AlignedBuf::zeroed(BLOCK as usize).expect("valid length");
        let mut b = a.clone();
        assert_eq!(SegImage::Mutable(a.clone()), SegImage::Mutable(b.clone()));
        assert_ne!(
            SegImage::Mutable(a.clone()),
            SegImage::Frozen(Rc::new(a.clone()))
        );
        assert_eq!(
            SegImage::Frozen(Rc::new(a.clone())),
            SegImage::Frozen(Rc::new(b.clone()))
        );
        b.as_mut_slice()[100] = 1;
        assert_ne!(SegImage::Mutable(a), SegImage::Mutable(b));
    }

    #[test]
    fn ranked_ram_and_d0_share_fifo_order() {
        let mut queue = Fifo::for_ram(4);
        queue.push_back(SegId(0));
        queue.push_ranked((90, 1, ram(0)));
        queue.push_back(SegId(1));
        queue.push_ranked((50, 2, ram(1)));
        assert_eq!(queue.ids(), [SegId(0), ram(0), SegId(1), ram(1)]);
        assert_eq!(queue.ranked::<1>().next(), Some((50, 2, ram(1))));

        queue.update_rank(ram(0), 10);
        assert_eq!(queue.ranked::<1>().next(), Some((10, 1, ram(0))));
        queue.remove(ram(1));
        assert_eq!(queue.pop_front(), Some(SegId(0)));
        assert_eq!(queue.pop_front(), Some(ram(0)));
        assert_eq!(queue.pop_front(), Some(SegId(1)));
        assert!(queue.is_empty());
    }

    // Acceptance 8.
    #[test]
    fn fifo_is_first_in_first_out() {
        let mut q = Fifo::new();
        assert_eq!(q, Fifo::default());
        let check = |q: &Fifo, len: usize| {
            assert_eq!(q.len(), len);
            assert_eq!(q.is_empty(), len == 0);
        };
        check(&q, 0);
        assert_eq!(q.pop_front(), None);
        let ids = [ram(4), ram(0), SegId(9), ram(4), ram(2)];
        for (i, &id) in ids.iter().enumerate() {
            q.push_back(id);
            check(&q, i + 1);
        }
        for (i, &id) in ids.iter().enumerate() {
            assert_eq!(q.pop_front(), Some(id));
            check(&q, ids.len() - i - 1);
        }
        assert_eq!(q.pop_front(), None);
        check(&q, 0);

        // Interleaved pushes and pops keep the order.
        q.push_back(ram(1));
        q.push_back(ram(2));
        assert_eq!(q.pop_front(), Some(ram(1)));
        q.push_back(ram(3));
        check(&q, 2);
        assert_eq!(q.pop_front(), Some(ram(2)));
        assert_eq!(q.pop_front(), Some(ram(3)));
        check(&q, 0);
    }

    // -----------------------------------------------------------------------
    // SSD segments (T-3.1)
    // -----------------------------------------------------------------------

    const RAM: u32 = 64;
    const SSD_STREAMS: [Stream; 7] = [
        Stream::Ckpt,
        Stream::D1,
        Stream::D2,
        Stream::D0,
        Stream::C(0),
        Stream::C(3),
        Stream::C(7),
    ];

    /// The reserve of each stream with `N = 2`, the least a checkpoint needs, by
    /// `docs/architecture.md` section 7.2.
    fn reserve_in_spec(stream: Stream) -> u32 {
        match stream {
            Stream::Ckpt => 0,
            Stream::D1 | Stream::D2 => 6,
            Stream::D0 => 10,
            _ => 18,
        }
    }

    /// A table whose free SSD segments are exactly `free`, out of `ssd_segs`.
    fn table_with_free(ssd_segs: u32, free: &[u32]) -> SegTab {
        let mut t = SegTab::new(RAM, ssd_segs, STORE_ID);
        while t.reserve_ssd(Stream::Ckpt).is_some() {}
        assert_eq!(t.ssd_free(), 0);
        for &i in free {
            t.ssd[i as usize] = None;
            t.ssd_free.insert(SegId(i));
        }
        t
    }

    #[test]
    fn reserve_levels_match_the_spec_values() {
        let t = SegTab::new(RAM, 0, 0);
        assert_eq!(t.ckpt_segs_needed(), 2);
        assert_eq!(t.reserve_ckpt(), 6);
        assert_eq!(t.reserve_clean(), 10);
        assert_eq!(t.reserve_delete(), 12);
        assert_eq!(t.reserve_put(), 14);
        assert_eq!(t.reserve_cache(), 18);
        assert_eq!(SegTab::lowest_reserve_cache(0), 18);
    }

    // T-6.2, acceptance 12: `N` of section 7.2, the values worked out by hand.
    #[test]
    fn a_checkpoint_needs_the_segments_of_the_formula() {
        // main pages, overflow slots, segments in use, N
        let cases = [
            (16, 0, 10, 2),
            (1, 0, 0, 2),
            // 253 * 4128 + 4096 + 32 is one segment without its header, to the byte.
            (253, 0, 1, 2),
            (253, 0, 2, 3),
            (253, 4, 0, 2),
            (253, 5, 0, 3),
            (254, 0, 0, 3),
            // Two of them, to the byte: 506 * 4128 + 4096 + 32 * 128 + 8 * 8.
            (506, 8, 128, 3),
            (506, 9, 128, 4),
            // A shard of 80 GB: 15 million keys, 12 288 000 bytes of overflow slots.
            (36_621, 1_536_000, 81_920, 160),
        ];
        for (pages, slots, in_use, n) in cases {
            let mut t = SegTab::new(RAM, in_use + 3, 0);
            for _ in 0..in_use {
                t.reserve_ssd(Stream::Ckpt).expect("free");
            }
            t.set_index_size(pages, slots);
            assert_eq!(t.ckpt_segs_needed(), n, "{pages} {slots} {in_use}");
            assert_eq!(t.reserve_ckpt(), 2 * n + 2);
            assert_eq!(t.reserve_cache(), 2 * n + 14);
            assert!(SegTab::lowest_reserve_cache(pages) <= t.reserve_cache());
        }
        // The floor counts the main pages alone.
        for (pages, level) in [(16, 18), (253, 18), (254, 20), (506, 20), (509, 22)] {
            assert_eq!(SegTab::lowest_reserve_cache(pages), level, "{pages} pages");
        }
        // The largest index and SSD there can be do not overflow.
        assert!(ckpt_segs(1 << 26, u64::MAX, MAX_SSD_SEGS) > 1_000_000);
        assert!(reserve_ckpt_for(ckpt_segs(u32::MAX, u64::MAX, u32::MAX)) > 1_000_000);
    }

    // T-6.2: the levels from RESERVE_CLEAN up count what the running checkpoint has
    // taken as free, and `free_at_alloc` says the number that was compared. CKPT, D1
    // and D2 go by the free segments alone.
    #[test]
    fn segments_of_the_running_checkpoint_count_as_free_for_d0_and_c() {
        for (stream, counted) in [
            (Stream::D0, true),
            (Stream::C(3), true),
            (Stream::D1, false),
            (Stream::D2, false),
        ] {
            let level = reserve_in_spec(stream);
            let mut t = SegTab::new(RAM, level + 3, 0);
            for held in 1..=3 {
                t.reserve_ssd(Stream::Ckpt).expect("free");
                t.set_ckpt_held(held);
            }
            assert_eq!((t.ssd_free(), t.ssd_free_counted()), (level, level + 3));
            let got = t.reserve_ssd(stream);
            assert_eq!(got.is_some(), counted, "{stream:?}");
            if let Some(m) = got.and_then(|seg| t.meta(seg)) {
                assert_eq!((m.free_at_alloc, m.reserve_at_alloc), (level + 3, level));
            }
            // The checkpoint itself is only stopped by a table without a free segment.
            t.set_ckpt_held(0);
            assert_eq!(t.reserve_ssd(stream), None);
            let seg = t.reserve_ssd(Stream::Ckpt).expect("free");
            assert_eq!(t.meta(seg).map(|m| m.reserve_at_alloc), Some(0));
        }
    }

    fn open_ckpt(t: &mut SegTab, chain_seq: u64) -> SegId {
        let seg = t.reserve_ssd(Stream::Ckpt).expect("free");
        assert!(t.open_reserved(seg, 0, None, chain_seq, at(5)));
        seg
    }

    // T-6.2: an entry goes to `fill` whole or not at all.
    #[test]
    fn append_ckpt_takes_what_fits_to_the_byte() {
        let mut t = SegTab::new(1, 4, STORE_ID);
        let seg = open_ckpt(&mut t, 1);
        assert_eq!(t.ram_used(), 0, "outside the budget");
        assert!(t.append_ckpt(seg, &[7; 24]));
        assert_eq!(&image(&t, seg)[64..88], [7; 24]);
        let rest = SEG_BYTES - 88;
        let before = t.meta(seg).cloned();
        assert!(!t.append_ckpt(seg, &vec![8; rest + 8]));
        assert_eq!(t.meta(seg).cloned(), before);
        assert!(t.append_ckpt(seg, &vec![9; rest]));
        assert_eq!(fill(&t, seg), SEG_SIZE);
        assert!(!t.append_ckpt(seg, &[1; 8]));
        t.seal(seg);
        // Not into another stream, a sealed segment or a free one.
        let d1 = SegId(3);
        assert!(t.restore_reserved(d1, Stream::D1));
        assert!(t.open_reserved(d1, 0, None, 0, at(5)));
        for other in [seg, d1, SegId(2)] {
            assert!(!t.append_ckpt(other, &[]), "{other:?}");
        }
    }

    // T-6.2: the header is valid again after the link, and nothing else changes.
    #[test]
    fn link_ckpt_changes_next_seg_only() {
        let mut t = SegTab::new(1, 4, STORE_ID);
        t.set_epoch(9);
        let seg = open_ckpt(&mut t, 3);
        assert!(t.append_ckpt(seg, &[7; 24]));
        assert_eq!(t.meta(seg).map(|m| m.chain_seq), Some(3));
        let before = decode_seg_header(image(&t, seg)).expect("valid");
        assert_eq!((before.next_seg, before.chain_seq), (None, 3));
        t.link_ckpt(seg, SegId(2));
        let after = decode_seg_header(image(&t, seg)).expect("valid");
        let next_seg = Some(SegId(2));
        assert_eq!(after, SegHeader { next_seg, ..before });
        assert_eq!(&image(&t, seg)[64..88], [7; 24]);
    }

    // T-6.2: from every state, and only CKPT segments.
    #[test]
    fn release_ckpt_frees_a_ckpt_segment_in_any_state() {
        let mut t = SegTab::new(2, 40, STORE_ID);
        let reserved = t.reserve_ssd(Stream::Ckpt).expect("free");
        let open = open_ckpt(&mut t, 1);
        let written = open_ckpt(&mut t, 2);
        t.seal(written);
        assert!(!t.drop_image(written), "not submitted");
        t.meta_mut(written).expect("in use").flushed = BLOCK;
        assert!(t.drop_image(written));
        let d0 = t.reserve_ssd(Stream::D0).expect("free");
        let hot = t.alloc_ram(Stream::RamHot, at(1)).expect("room");
        for seg in [reserved, open, written] {
            assert!(t.release_ckpt(seg));
            assert!(t.meta(seg).is_none() && t.ssd_free.contains(&seg));
            assert!(!t.release_ckpt(seg));
        }
        assert!(!t.release_ckpt(d0) && !t.release_ckpt(hot));
        assert_eq!((t.ssd_free(), t.ram_used()), (39, 1));
        // At most as many spare buffers as free RAM segments.
        assert_eq!(t.spare.len(), 1);
    }

    #[test]
    fn ranges_of_sorts_and_joins() {
        let ids = |v: &[u32]| v.iter().copied().map(SegId).collect::<Vec<_>>();
        assert_eq!(SegTab::ranges_of(&[]), []);
        assert_eq!(SegTab::ranges_of(&ids(&[4])), [(SegId(4), 1)]);
        assert_eq!(
            SegTab::ranges_of(&ids(&[9, 3, 1, 10, 2, 7])),
            [(SegId(1), 3), (SegId(7), 1), (SegId(9), 2)]
        );
    }

    // T-6.2: ties the byte positions in this file to `record::encode`.
    #[test]
    fn hot_header_reads_what_encode_writes() {
        let mut t = SegTab::new(RAM, 40, STORE_ID);
        let hot = t.alloc_ram(Stream::RamHot, at(1)).expect("room");
        let new = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        let home = Addr::new(SegId(0x3A_BCDE), 1_048_000).expect("an address");
        for value in [&b""[..], &[0xFF; 777], &[0xFF; VAL_MAX]] {
            let copy = RecordSpec {
                lsn: u64::MAX,
                epoch: u32::MAX,
                expire_at: u32::MAX,
                class: Class::Durable,
                home: Some(home),
                ..cache_spec(b"key", value, 0)
            };
            let len = encoded_len(3, value.len(), true);
            let addr = t.append(hot, &copy).expect("room");
            assert_eq!(t.hot_header(addr), Some((home, len)));
            let plain = RecordSpec { home: None, ..copy };
            for (seg, spec) in [
                (hot, plain),
                (new, plain),
                (hot, cache_spec(b"key", value, 0)),
            ] {
                let addr = t.append(seg, &spec).expect("room");
                assert_eq!(t.hot_header(addr), None);
            }
        }
        let d0 = t.reserve_ssd(Stream::D0).expect("free");
        let gone = [d0, SegId(30), ram(5)].map(|s| Addr::new(s, 64).expect("an address"));
        assert_eq!(gone.map(|a| t.hot_header(a)), [None; 3]);
    }

    // T-5.4: `LOW_WATER` is RESERVE_PUT + max(16, 6 % rounded down).
    #[test]
    fn low_water_is_a_part_of_the_ssd_but_at_least_a_number_of_segments() {
        let cases = [
            (0, 30),
            (24, 30),
            (64, 30),
            (283, 30),
            (284, 31),
            (1_000, 74),
            (MAX_SSD_SEGS, 14 + 251_658),
        ];
        for (ssd_segs, low_water) in cases {
            let mut t = SegTab::new(RAM, 0, 0);
            t.ssd = (0..ssd_segs).map(|_| None).collect();
            t.ssd_free = (0..ssd_segs).map(SegId).collect();
            assert_eq!(t.ssd_segs(), ssd_segs);
            assert_eq!(t.low_water(), low_water, "{ssd_segs} segments");
            assert!(t.low_water() > t.reserve_cache());
        }
    }

    #[test]
    fn ssd_offsets_start_at_seg_base() {
        assert_eq!(ssd_offset(SegId(0), 0), 1_048_576);
        assert_eq!(ssd_offset(SegId(3), 8192), 4 * 1_048_576 + 8192);
        let last = SegId(MAX_SSD_SEGS - 1);
        assert_eq!(ssd_offset(last, 0), u64::from(MAX_SSD_SEGS) * 1_048_576);
    }

    // Acceptance 4 and 6.
    #[test]
    fn ssd_allocation_takes_the_smallest_id_above_the_reserve_only() {
        for stream in SSD_STREAMS {
            for reserve_only in [false, true] {
                let reserve = reserve_in_spec(stream);
                // Holes in the table, so the smallest free id is not the count used.
                let mut free: Vec<u32> = (0..reserve + 4).map(|i| 3 * i + 2).collect();
                let mut t = table_with_free(3 * reserve + 20, &free);
                while free.len() as u32 > reserve {
                    let before = t.ssd_free();
                    assert_eq!(before, free.len() as u32);
                    let got = if reserve_only {
                        t.reserve_ssd(stream)
                    } else {
                        t.alloc_ssd(stream, at(9))
                    };
                    let seg = SegId(free.remove(0));
                    assert_eq!(got, Some(seg), "{stream:?}");
                    assert_eq!(t.ssd_free(), before - 1);
                    let m = t.meta(seg).expect("in use");
                    assert_eq!(m.stream, stream);
                    assert_eq!(m.free_at_alloc, before);
                    assert_eq!(m.reserve_at_alloc, reserve);
                    assert!(m.free_at_alloc > m.reserve_at_alloc, "INV-16");
                }
                // At the reserve: refused, and nothing taken.
                let used = t.ram_used();
                assert_eq!(t.alloc_ssd(stream, at(9)), None, "{stream:?}");
                assert_eq!(t.reserve_ssd(stream), None, "{stream:?}");
                assert_eq!(t.ssd_free(), reserve);
                assert_eq!(t.ram_used(), used);
            }
        }
    }

    #[test]
    fn a_fresh_table_hands_out_ssd_ids_from_zero() {
        let mut t = SegTab::new(RAM, 22, 0);
        assert_eq!(t.ssd_free(), 22);
        assert!(t.ssd_ids_in_use().is_empty());
        assert_eq!(t.alloc_ssd(Stream::C(1), at(1)), Some(SegId(0)));
        assert_eq!(t.reserve_ssd(Stream::D0), Some(SegId(1)));
        assert_eq!(t.alloc_ssd(Stream::D1, at(1)), Some(SegId(2)));
        assert_eq!(t.ssd_ids_in_use(), [SegId(0), SegId(1), SegId(2)]);
        assert_eq!(t.ssd_free(), 19);
        assert!(t.meta(SegId(3)).is_none());
        assert!(t.meta(SegId(22)).is_none());
        // RAM ids are a separate space.
        assert_eq!(t.alloc_ram(Stream::RamNew, at(1)), Some(ram(0)));
        assert_eq!(t.ram_ids_in_use(), [ram(0)]);
    }

    #[test]
    fn alloc_ssd_opens_a_segment_like_a_ram_one() {
        let mut t = SegTab::new(2, 40, STORE_ID);
        t.set_epoch(5);
        // Leave a dirty spare buffer behind.
        let dirty = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        t.append(dirty, &cache_spec(b"stale", &[0xEE; 5000], 0))
            .expect("room");
        t.free_ram(dirty);

        let seg = t.alloc_ssd(Stream::C(2), at(33)).expect("room");
        assert_eq!(t.ram_used(), 1);
        let m = t.meta(seg).expect("in use").clone();
        assert_eq!(m.state, SegState::Open);
        assert_eq!((m.fill, m.flushed, m.durable), (SEG_HDR, 0, 0));
        assert_eq!((m.rec_total, m.rec_live, m.max_expire), (0, 0, 0));
        assert_eq!((m.first_lsn, m.last_lsn, m.seg_seq), (0, 0, 2));
        assert!(!m.bad);
        assert!(matches!(m.image, Some(SegImage::Mutable(_))));
        assert!(image(&t, seg)[SEG_HDR as usize..].iter().all(|&b| b == 0));
        assert_eq!(
            decode_seg_header(image(&t, seg)),
            Ok(SegHeader {
                stream: Stream::C(2),
                seg_id: seg,
                created_s: 33,
                seg_seq: 2,
                first_lsn: 0,
                next_seg: None,
                epoch: 5,
                store_id: STORE_ID,
                chain_seq: 0,
            })
        );
        // Records go in and come back.
        let addr = t.append(seg, &cache_spec(b"k", b"v", 0)).expect("room");
        assert_eq!(addr, Addr::new(seg, SEG_HDR).expect("valid address"));
        assert_eq!(t.read(addr).expect("image").expect("valid").key, b"k");
    }

    #[test]
    fn images_of_ssd_segments_share_the_ram_budget() {
        let mut t = SegTab::new(2, 40, 0);
        let a = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        let next = t.reserve_ssd(Stream::D0).expect("room");
        assert_eq!(t.ram_used(), 1, "a reserved segment has no image");
        t.alloc_ssd(Stream::D1, at(1)).expect("room");
        assert_eq!((t.ram_used(), t.ram_free()), (2, 0));

        // No RAM segment left: nothing is taken, not even a seg_seq.
        let (free, seq) = (t.ssd_free(), t.next_seg_seq);
        assert_eq!(t.alloc_ssd(Stream::D1, at(1)), None);
        assert_eq!(t.alloc_ram(Stream::RamNew, at(1)), None);
        let before = t.meta(next).cloned();
        assert!(!t.open_reserved(next, 1, None, 1, at(1)));
        assert_eq!(t.meta(next).cloned(), before);
        assert_eq!((t.ssd_free(), t.next_seg_seq), (free, seq));
        assert_eq!(t.ram_used(), 2);

        // The build buffer of a CKPT segment is outside the budget
        // (`docs/architecture.md` section 8.1).
        let ckpt = t.reserve_ssd(Stream::Ckpt).expect("room");
        assert!(t.open_reserved(ckpt, 0, None, 1, at(1)));
        assert_eq!(t.ram_used(), 2);

        // Room again: spare buffers stay within the budget.
        t.free_ram(a);
        assert_eq!((t.ram_free(), t.spare.len()), (1, 1));
        assert!(t.open_reserved(next, 1, None, 1, at(1)));
        assert_eq!((t.ram_free(), t.spare.len()), (0, 0));
    }

    #[test]
    fn spare_buffers_count_against_the_images_of_ssd_segments() {
        let mut t = SegTab::new(3, 40, 0);
        let a = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        let b = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        t.alloc_ssd(Stream::D1, at(1)).expect("room");
        t.free_ram(a);
        t.free_ram(b);
        assert_eq!((t.spare.len(), t.ram_free()), (2, 2));
        // A buffer from outside the budget must not raise the total held.
        let c = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        t.spare
            .push(AlignedBuf::zeroed(SEG_BYTES).expect("valid length"));
        t.free_ram(c);
        assert_eq!(t.spare.len(), 2);
    }

    #[test]
    fn reserved_segments_have_no_image_and_take_no_seg_seq() {
        let mut t = SegTab::new(RAM, 40, 0);
        let seg = t.reserve_ssd(Stream::D0).expect("room");
        let m = t.meta(seg).expect("in use");
        assert_eq!(m.state, SegState::Reserved);
        assert_eq!(m.image, None);
        assert_eq!((m.fill, m.flushed, m.durable, m.seg_seq), (0, 0, 0, 0));
        assert_eq!(t.append(seg, &cache_spec(b"k", b"v", 0)), None);
        t.seal(seg);
        assert_eq!(t.meta(seg).expect("in use").state, SegState::Reserved);
        let first = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        assert_eq!(t.meta(first).expect("in use").seg_seq, 1);
    }

    #[test]
    fn cancel_reserved_returns_only_reserved_segments() {
        let mut t = SegTab::new(RAM, 40, 0);
        let a = t.reserve_ssd(Stream::D0).expect("room");
        let b = t.alloc_ssd(Stream::D1, at(1)).expect("room");
        let r = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        for other in [b, r, SegId(5), SegId(40)] {
            t.cancel_reserved(other);
        }
        assert_eq!(t.ssd_ids_in_use(), [a, b]);
        assert!(t.meta(r).is_some());
        assert_eq!(t.ssd_free(), 38);
        t.cancel_reserved(a);
        assert_eq!(t.ssd_ids_in_use(), [b]);
        assert_eq!(t.ssd_free(), 39);
        assert_eq!(t.reserve_ssd(Stream::D0), Some(a));
    }

    // Acceptance 7.
    #[test]
    fn open_reserved_writes_the_given_chain_fields() {
        let mut t = SegTab::new(RAM, 40, STORE_ID);
        t.set_epoch(3);
        let seg = t.reserve_ssd(Stream::D0).expect("room");
        let next = t.reserve_ssd(Stream::D0).expect("room");
        // Segments opened in between take seg_seq 1 and 2.
        t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        let other = t.alloc_ssd(Stream::D2, at(1)).expect("room");
        assert_eq!(decode_seg_header(image(&t, other)).map(|h| h.epoch), Ok(3));
        let alloc = t.meta(seg).map(|m| (m.free_at_alloc, m.reserve_at_alloc));
        assert_eq!(alloc, Some((40, 10)));

        t.set_epoch(4);
        assert!(t.open_reserved(seg, 77, Some(next), 12, at(99)));
        assert_eq!(
            decode_seg_header(image(&t, seg)),
            Ok(SegHeader {
                stream: Stream::D0,
                seg_id: seg,
                created_s: 99,
                seg_seq: 3,
                first_lsn: 77,
                next_seg: Some(next),
                epoch: 4,
                store_id: STORE_ID,
                chain_seq: 12,
            })
        );
        assert!(image(&t, seg)[SEG_HDR as usize..].iter().all(|&b| b == 0));
        let m = t.meta(seg).expect("in use");
        assert_eq!(m.state, SegState::Open);
        assert!(matches!(m.image, Some(SegImage::Mutable(_))));
        assert_eq!((m.fill, m.flushed, m.durable), (SEG_HDR, 0, 0));
        assert_eq!((m.first_lsn, m.last_lsn, m.seg_seq), (77, 0, 3));
        assert_eq!(Some((m.free_at_alloc, m.reserve_at_alloc)), alloc);
        assert_eq!(t.ram_used(), 3);
        assert_eq!(t.ssd_free(), 37);

        // The epoch reaches RAM segments too.
        let r = t.alloc_ram(Stream::RamHot, at(1)).expect("room");
        assert_eq!(decode_seg_header(image(&t, r)).map(|h| h.epoch), Ok(4));
    }

    // Acceptance 7.
    #[test]
    fn open_reserved_refuses_any_other_state() {
        let mut t = SegTab::new(RAM, 40, 0);
        let seg = t.reserve_ssd(Stream::D0).expect("room");
        let r = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        // Free, past the table, a RAM id, a free RAM id.
        for other in [SegId(1), SegId(40), r, ram(5), SegId(u32::MAX)] {
            assert!(!t.open_reserved(other, 1, None, 1, at(1)), "{other:?}");
        }
        assert!(t.meta(SegId(1)).is_none());
        assert_eq!((t.ram_used(), t.next_seg_seq, t.ssd_free()), (1, 2, 39));

        assert!(t.open_reserved(seg, 1, None, 1, at(1)));
        for state in [SegState::Open, SegState::Sealed, SegState::PendingFree] {
            t.meta_mut(seg).expect("in use").state = state;
            let before = t.meta(seg).cloned();
            assert!(!t.open_reserved(seg, 9, None, 9, at(9)), "{state:?}");
            assert_eq!(t.meta(seg).cloned(), before);
        }
        assert_eq!((t.ram_used(), t.next_seg_seq), (2, 3));
    }

    #[test]
    #[should_panic(expected = "not an SSD stream")]
    fn alloc_ssd_for_a_ram_stream_is_a_programmer_error() {
        let _ = SegTab::new(4, 40, 0).alloc_ssd(Stream::RamNew, at(1));
    }

    #[test]
    #[should_panic(expected = "not an SSD stream")]
    fn reserve_ssd_for_a_ram_stream_is_a_programmer_error() {
        let _ = SegTab::new(4, 40, 0).reserve_ssd(Stream::RamHot);
    }

    #[test]
    #[should_panic(expected = "ssd_segs")]
    fn ssd_ids_past_the_limit_are_a_programmer_error() {
        let _ = SegTab::new(1, MAX_SSD_SEGS + 1, 0);
    }

    // T-4.1: the range a cold read covers.
    #[test]
    fn cold_range_starts_at_the_block_of_the_record() {
        let addr = |seg: u32, off: u32| Addr::new(SegId(seg), off).expect("address");
        let base = SEG_BASE;
        assert_eq!(cold_range(addr(0, 64), 0), (base, BLOCK));
        assert_eq!(cold_range(addr(0, 4088), 1), (base, 2 * BLOCK));
        assert_eq!(cold_range(addr(0, 4096), 0), (base + 4096, BLOCK));
        let seg3 = base + 3 * u64::from(SEG_SIZE);
        assert_eq!(cold_range(addr(3, 4104), 2), (seg3 + 4096, 3 * BLOCK));
        assert_eq!(
            cold_range(addr(3, 3 * BLOCK + 8), 3),
            (seg3 + 12288, 4 * BLOCK)
        );
        let last = SEG_SIZE - 8;
        let seg5 = base + 5 * u64::from(SEG_SIZE);
        assert_eq!(
            cold_range(addr(5, last), 0),
            (seg5 + u64::from(SEG_SIZE - BLOCK), BLOCK)
        );
        // The length follows the span for any span that fits in a byte.
        assert_eq!(cold_range(addr(0, 64), u8::MAX).1, 256 * BLOCK);
        assert_eq!(cold_range(addr(7, 64), 0).0, ssd_offset(SegId(7), 0));
    }

    /// A buffer of the blocks that `cold_range` names for a record of `total`
    /// bytes at `off`, with the record `spec` in place.
    fn cold_buf(spec: &RecordSpec, crc: &RecordCrc, off: u32) -> (Vec<u8>, usize) {
        let total = encoded_len(spec.key.len(), spec.value.len(), spec.home.is_some()) as usize;
        let start = (off % BLOCK) as usize;
        let mut buf = vec![0u8; (start + total).div_ceil(BLOCK as usize) * BLOCK as usize];
        assert_eq!(encode(spec, crc, &mut buf[start..]) as usize, total);
        (buf, total)
    }

    // T-4.1: any buffer is a valid input of `decode_cold`.
    #[test]
    fn decode_cold_finds_the_record_at_its_place_in_the_blocks_read() {
        let crc = RecordCrc::new(7);
        let value = [0xABu8; 6000];
        let spec = RecordSpec {
            lsn: 5,
            epoch: 2,
            expire_at: 0,
            class: Class::Durable,
            tombstone: false,
            home: None,
            key: b"cold-key",
            value: &value,
        };
        for off in [64u32, 4000, 4096, 4096 + 72, 2 * BLOCK - 8, 5 * BLOCK + 8] {
            let addr = Addr::new(SegId(2), off).expect("address");
            let (buf, total) = cold_buf(&spec, &crc, off);
            let start = (off % BLOCK) as usize;
            let rec = decode_cold(&buf, addr, &crc).expect("a valid record");
            assert_eq!(
                (rec.lsn, rec.epoch, rec.key),
                (5, 2, &b"cold-key"[..]),
                "{off}"
            );
            assert_eq!(
                (rec.value, rec.total_len as usize),
                (&value[..], total),
                "{off}"
            );
            // Blocks after the record change nothing.
            let mut longer = buf.clone();
            longer.extend([0u8; BLOCK as usize]);
            assert!(decode_cold(&longer, addr, &crc).is_ok(), "{off}");
            // Any buffer that cuts the record is an error and no panic.
            for len in (0..start + total).step_by(8) {
                assert!(
                    decode_cold(&buf[..len], addr, &crc).is_err(),
                    "{off}, {len}"
                );
            }
            // The record is not where the address says.
            let other = Addr::new(SegId(2), off + 8).expect("address");
            assert!(decode_cold(&buf, other, &crc).is_err(), "{off}");
            // A flipped byte of the value is a bad CRC.
            let mut bad = buf.clone();
            bad[start + total - 1] ^= 1;
            assert_eq!(
                decode_cold(&bad, addr, &crc).map(|r| r.lsn),
                Err(RecordError::BadCrc)
            );
        }
        // Nothing to find in zeros, in no bytes, and past the end of the buffer.
        let addr = Addr::new(SegId(2), 64).expect("address");
        assert!(decode_cold(&[0u8; BLOCK as usize], addr, &crc).is_err());
        assert!(decode_cold(&[], addr, &crc).is_err());
        assert_eq!(
            decode_cold(&[0u8; 8], addr, &crc).map(|r| r.lsn),
            Err(RecordError::TooShort)
        );
    }

    // T-4.1: the record may not run past the end of its segment.
    #[test]
    fn decode_cold_stops_at_the_end_of_the_segment() {
        let crc = RecordCrc::new(7);
        let spec = RecordSpec {
            lsn: 1,
            epoch: 1,
            expire_at: 0,
            class: Class::Durable,
            tombstone: false,
            home: None,
            key: b"k",
            value: b"",
        };
        let total = encoded_len(1, 0, false);
        let fits = Addr::new(SegId(0), SEG_SIZE - total).expect("address");
        let (buf, _) = cold_buf(&spec, &crc, SEG_SIZE - total);
        assert_eq!(buf.len(), BLOCK as usize, "it ends with the segment");
        assert!(decode_cold(&buf, fits, &crc).is_ok());
        // Eight bytes later it would end past the segment, though the buffer
        // (one block more) holds all of it.
        let over = Addr::new(SegId(0), SEG_SIZE - total + 8).expect("address");
        let (mut buf, _) = cold_buf(&spec, &crc, SEG_SIZE - total + 8);
        buf.extend([0u8; BLOCK as usize]);
        assert_eq!(
            decode_cold(&buf, over, &crc).map(|r| r.lsn),
            Err(RecordError::BadLength)
        );
    }

    /// An SSD segment of `stream` with one record, sealed, all of it durable.
    fn durable_sealed(t: &mut SegTab, stream: Stream) -> SegId {
        let seg = t.alloc_ssd(stream, at(1)).expect("room");
        t.append(seg, &spec_of_len(&[3u8; 100])).expect("room");
        t.seal(seg);
        let meta = t.meta_mut(seg).expect("in use");
        (meta.flushed, meta.durable) = (meta.fill, meta.fill);
        seg
    }

    // T-4.1
    #[test]
    fn drop_image_gives_the_buffer_back_and_keeps_the_rest() {
        let mut t = SegTab::new(4, 40, 9);
        let seg = durable_sealed(&mut t, Stream::D1);
        let before = t.meta(seg).cloned().expect("in use");
        assert_eq!((t.ram_used(), t.spare.len()), (1, 0));
        assert!(t.drop_image(seg));
        let after = t.meta(seg).cloned().expect("still in use");
        assert_eq!(after.image, None);
        assert_eq!(
            after,
            SegMeta {
                image: None,
                ..before
            }
        );
        assert_eq!((t.ram_used(), t.ram_free(), t.spare.len()), (0, 4, 1));
        assert_eq!(t.read(Addr::new(seg, SEG_HDR).expect("address")), None);
        // Nothing left to drop.
        assert!(!t.drop_image(seg));
        assert_eq!((t.ram_used(), t.spare.len()), (0, 1));
        // The buffer comes back wiped for the next segment.
        let next = t.alloc_ram(Stream::RamNew, at(2)).expect("room");
        let image = t.meta(next).and_then(|m| m.image.as_ref()).expect("image");
        assert!(image.bytes()[SEG_HDR as usize..].iter().all(|&b| b == 0));
        assert_eq!((t.ram_used(), t.spare.len()), (1, 0));
    }

    // T-4.1
    #[test]
    fn drop_image_refuses_what_it_may_not_drop() {
        let mut t = SegTab::new(6, 40, 9);
        // Open: the image is still written.
        let open = t.alloc_ssd(Stream::D1, at(1)).expect("room");
        t.append(open, &spec_of_len(&[3u8; 100])).expect("room");
        assert!(!t.drop_image(open));
        // Sealed, with bytes that are not durable yet.
        t.seal(open);
        let fill = t.meta(open).expect("in use").fill;
        for durable in [0, fill - 1] {
            t.meta_mut(open).expect("in use").durable = durable;
            assert!(!t.drop_image(open), "durable {durable} of {fill}");
        }
        // Not Sealed for any other state either.
        t.meta_mut(open).expect("in use").durable = fill;
        for state in [SegState::PendingFree, SegState::Open] {
            t.meta_mut(open).expect("in use").state = state;
            assert!(!t.drop_image(open), "{state:?}");
        }
        t.meta_mut(open).expect("in use").state = SegState::Sealed;
        // A RAM segment, sealed, with `durable` as large as its fill.
        let ram = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        t.append(ram, &spec_of_len(&[3u8; 100])).expect("room");
        t.seal(ram);
        let fill = t.meta(ram).expect("in use").fill;
        t.meta_mut(ram).expect("in use").durable = fill;
        let (before, used) = (t.meta(ram).cloned(), t.ram_used());
        assert!(!t.drop_image(ram));
        // A free segment, a reserved one, and one with no image.
        assert!(!t.drop_image(SegId(30)));
        let reserved = t.reserve_ssd(Stream::D0).expect("room");
        assert!(!t.drop_image(reserved));
        assert_eq!((t.meta(ram).cloned(), t.ram_used()), (before, used));
        assert!(
            t.drop_image(open),
            "it can be dropped when it is sealed and durable"
        );
        assert!(!t.drop_image(open));
    }

    #[test]
    fn free_ssd_takes_only_a_sealed_ssd_segment_without_an_image() {
        let mut t = SegTab::new(4, 40, 7);
        let ram = t.alloc_ram(Stream::RamNew, at(1)).expect("room");
        t.seal(ram);
        let seg = t.alloc_ssd(Stream::C(2), at(1)).expect("room");
        let reserved = t.reserve_ssd(Stream::D0).expect("room");
        t.append(seg, &cache_spec(b"k", b"v", 9)).expect("fits");
        let refused = |t: &mut SegTab, id| {
            let before = (t.meta(id).cloned(), t.ssd_free(), t.ram_used());
            assert!(!t.free_ssd(id), "{id:?}");
            assert_eq!((t.meta(id).cloned(), t.ssd_free(), t.ram_used()), before);
        };
        for id in [ram, seg, reserved, SegId(30), SegId(40), SegId(u32::MAX)] {
            refused(&mut t, id);
        }
        t.seal(seg);
        refused(&mut t, seg); // Its image is still there.
        t.meta_mut(seg).expect("in use").flushed = BLOCK;
        assert!(t.drop_image(seg));
        t.meta_mut(seg).expect("in use").state = SegState::Open;
        refused(&mut t, seg);
        t.meta_mut(seg).expect("in use").state = SegState::Sealed;

        let free = t.ssd_free();
        assert!(t.free_ssd(seg));
        assert_eq!((t.meta(seg), t.ssd_free()), (None, free + 1));
        refused(&mut t, seg);
        // The smallest free id: the same segment, in another use.
        assert_eq!(t.alloc_ssd(Stream::C(0), at(2)), Some(seg));
        let again = t.meta(seg).map(|m| (m.rec_total, m.fill));
        assert_eq!(again, Some((0, SEG_HDR)));
    }

    // T-5.2: no sync covers a cache segment, so what counts is what was submitted.
    #[test]
    fn drop_image_of_a_cache_segment_asks_for_flushed_not_durable() {
        let mut t = SegTab::new(4, 40, 9);
        let seg = t.alloc_ssd(Stream::C(2), at(1)).expect("room");
        t.append(seg, &spec_of_len(&[3u8; 100])).expect("room");
        let fill = t.meta(seg).expect("in use").fill;
        t.meta_mut(seg).expect("in use").flushed = fill;
        assert!(!t.drop_image(seg), "open");
        t.seal(seg);
        for flushed in [0, fill - 1] {
            t.meta_mut(seg).expect("in use").flushed = flushed;
            assert!(!t.drop_image(seg), "flushed {flushed} of {fill}");
        }
        t.meta_mut(seg).expect("in use").flushed = fill;
        assert_eq!(t.meta(seg).expect("in use").durable, 0);
        assert!(t.drop_image(seg));
        assert_eq!(t.ram_used(), 0);
    }

    // T-4.1: a buffer that a write in flight still shares is not kept; the
    // build buffer of a CKPT segment was never counted.
    #[test]
    fn drop_image_of_a_shared_buffer_and_of_a_ckpt_segment() {
        let mut t = SegTab::new(4, 40, 9);
        let seg = durable_sealed(&mut t, Stream::D1);
        let meta = t.meta_mut(seg).expect("in use");
        let Some(SegImage::Mutable(buf)) = meta.image.take() else {
            panic!("a mutable image");
        };
        let shared = Rc::new(buf);
        meta.image = Some(SegImage::Frozen(Rc::clone(&shared)));
        assert!(t.drop_image(seg));
        assert_eq!(
            (t.ram_used(), t.spare.len()),
            (0, 0),
            "the other owner keeps it"
        );
        drop(shared);

        let ckpt = t.reserve_ssd(Stream::Ckpt).expect("room");
        assert!(t.open_reserved(ckpt, 0, None, 1, at(1)));
        t.append(ckpt, &spec_of_len(&[3u8; 100])).expect("room");
        t.seal(ckpt);
        let meta = t.meta_mut(ckpt).expect("in use");
        // Submitted is enough, as for a cache segment (T-6.2): `durable` stays 0.
        meta.flushed = meta.fill;
        assert_eq!(t.ram_used(), 0);
        assert!(t.drop_image(ckpt));
        assert_eq!(t.ram_used(), 0, "a CKPT image is outside the budget");
    }

    // D-43: live_bytes ignores SSD segments and clamps a corrupt header length.
    #[test]
    fn live_bytes_ignores_ssd_and_clamps_corrupt_header() {
        let mut t = SegTab::new(4, 40, 9);
        let ssd = t.alloc_ssd(Stream::C(0), at(1)).expect("ssd");
        let ssd_addr = t.append(ssd, &spec_of_len(&[1u8; 100])).expect("append");
        t.raise_live_bytes(ssd_addr);
        assert_eq!(t.ram_live_bytes(), 0);
        assert_eq!(t.meta(ssd).expect("in use").live_bytes, 0);
        t.lower_live_bytes(ssd_addr);
        assert_eq!(t.ram_live_bytes(), 0);

        let r = t.alloc_ram(Stream::RamNew, at(1)).expect("ram");
        let addr = t.append(r, &spec_of_len(&[2u8; 100])).expect("append");
        let want = encoded_len(1, 100, false);
        t.raise_live_bytes(addr);
        assert_eq!(t.meta(r).expect("in use").live_bytes, want);
        assert_eq!(t.ram_live_bytes(), u64::from(want));

        if let Some(SegImage::Mutable(buf)) = t.meta_mut(r).and_then(|m| m.image.as_mut()) {
            let off = addr.offset() as usize + HEAD_TOTAL_LEN;
            buf.as_mut_slice()[off..off + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        }
        t.lower_live_bytes(addr);
        assert_eq!(t.meta(r).expect("in use").live_bytes, 0);
        assert_eq!(t.ram_live_bytes(), 0);

        t.raise_live_bytes(addr);
        assert_eq!(t.meta(r).expect("in use").live_bytes, u32::MAX);
        assert_eq!(t.ram_live_bytes(), u64::from(u32::MAX));
        t.free_ram(r);
        assert_eq!(t.ram_live_bytes(), 0);
    }
}
