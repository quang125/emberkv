//! Segment table and the RAM segment store (`docs/architecture.md` sections
//! 7.1, 7.3 and 8.1): allocate, hold and free segments that live only in RAM,
//! and the FIFO queues of sealed segments.
//!
//! The SSD part of the table (`alloc_ssd`, `reserve_ssd`, ...) comes in stage 3.

use std::collections::{BTreeSet, VecDeque};
use std::rc::Rc;

use emberkv_buf::AlignedBuf;

use crate::consts::{NONE_U32, RAM_SEG_BASE, SEG_HDR, SEG_ID_BITS, SEG_SIZE};
use crate::record::{
    decode, encode, encode_seg_header, encoded_len, RecordError, RecordRef, RecordSpec, SegHeader,
};
use crate::types::{Addr, SegId, Stream, Time};

/// Most RAM-only segments a table can hold: their ids, from `RAM_SEG_BASE`
/// up, must fit in the `SEG_ID_BITS` bits of an address.
const RAM_SEGS_LIMIT: u32 = (1 << SEG_ID_BITS) - RAM_SEG_BASE;
/// Size of a segment image buffer.
const SEG_BYTES: usize = SEG_SIZE as usize;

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
    fn bytes(&self) -> &[u8] {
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
    /// Bytes submitted for writing (D streams and CKPT).
    pub flushed: u32,
    /// Bytes confirmed by a sync.
    pub durable: u32,
    /// Records appended.
    pub rec_total: u32,
    /// Estimate of the records still pointed to by a slot.
    pub rec_live: u32,
    /// Latest expiry of the records; 0 if some record never expires (and while
    /// the segment holds no record).
    pub max_expire: u32,
    pub seg_seq: u64,
    pub first_lsn: u64,
    pub last_lsn: u64,
    /// The segment is quarantined (`docs/architecture.md` section 7.4).
    pub bad: bool,
    /// Free SSD segments when it was allocated (INV-16); `NONE_U32` for RAM segments.
    pub free_at_alloc: u32,
    /// Reserve applied to its stream when it was allocated (INV-16); 0 for RAM segments.
    pub reserve_at_alloc: u32,
}

/// The segment table. In stage 2 it holds only RAM segments.
#[derive(Debug)]
pub struct SegTab {
    ram_segs: u32,
    #[allow(dead_code)] // T-3.1
    ssd_segs: u32,
    store_id: u64,
    /// Epoch written into the header of every segment opened from now on.
    epoch: u32,
    /// `seg_seq` of the next segment opened, any stream. Starts at 1.
    next_seg_seq: u64,
    /// RAM segments by `seg_id - RAM_SEG_BASE`; `None` is a free segment.
    ram: Vec<Option<SegMeta>>,
    /// Indexes of `ram` that are `None`.
    ram_free_idx: BTreeSet<u32>,
    /// RAM segments counted against `ram_segs` (INV-15).
    ram_used: u32,
    /// Image buffers of freed segments, kept for reuse. Never more than the
    /// free RAM segments, so held buffers never exceed `ram_segs`.
    spare: Vec<AlignedBuf>,
}

impl SegTab {
    /// A table with `ram_segs` RAM segments, all free. Stage 2 calls it with
    /// `(ram_segs, 0, 0)`. `ram_segs` above `2^SEG_ID_BITS - RAM_SEG_BASE` is a
    /// programmer error (panic): those ids would not fit in an address.
    pub fn new(ram_segs: u32, ssd_segs: u32, store_id: u64) -> SegTab {
        assert!(
            ram_segs <= RAM_SEGS_LIMIT,
            "ram_segs {ram_segs} above {RAM_SEGS_LIMIT}: ids would not fit in an address"
        );
        SegTab {
            ram_segs,
            ssd_segs,
            store_id,
            epoch: 0,
            next_seg_seq: 1,
            ram: (0..ram_segs).map(|_| None).collect(),
            ram_free_idx: (0..ram_segs).collect(),
            ram_used: 0,
            spare: Vec::new(),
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
        if self.ram_free() == 0 {
            return None;
        }
        let idx = *self.ram_free_idx.first()?;
        let mut buf = self.zeroed_image()?;
        // Nothing can fail from here on.
        self.ram_free_idx.remove(&idx);
        // idx < ram_segs <= RAM_SEGS_LIMIT, so the id fits in SEG_ID_BITS bits.
        let seg = SegId(RAM_SEG_BASE + idx);
        let seg_seq = self.next_seg_seq;
        self.next_seg_seq += 1;
        let header = SegHeader {
            stream,
            seg_id: seg,
            created_s: now.wall_s,
            seg_seq,
            first_lsn: 0,
            next_seg: None,
            epoch: self.epoch,
            store_id: self.store_id,
            chain_seq: 0,
        };
        encode_seg_header(&header, buf.as_mut_slice());
        self.ram[idx as usize] = Some(SegMeta {
            state: SegState::Open,
            stream,
            image: Some(SegImage::Mutable(buf)),
            fill: SEG_HDR,
            flushed: 0,
            durable: 0,
            rec_total: 0,
            rec_live: 0,
            max_expire: 0,
            seg_seq,
            first_lsn: 0,
            last_lsn: 0,
            bad: false,
            free_at_alloc: NONE_U32,
            reserve_at_alloc: 0,
        });
        self.ram_used += 1;
        Some(seg)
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
        // idx < ram.len() == ram_segs, which is a u32.
        self.ram_free_idx.insert(idx as u32);
        self.ram_used -= 1;
        let buf = match meta.image {
            Some(SegImage::Mutable(buf)) => Some(buf),
            // A buffer still shared (a write in flight) is left to its other owners.
            Some(SegImage::Frozen(buf)) => Rc::try_unwrap(buf).ok(),
            None => None,
        };
        if let Some(buf) = buf {
            if buf.len() == SEG_BYTES && self.spare.len() < self.ram_free_idx.len() {
                self.spare.push(buf);
            }
        }
    }

    /// Entry of a segment in use; `None` for a free or unknown segment.
    pub fn meta(&self, seg: SegId) -> Option<&SegMeta> {
        self.ram.get(self.ram_idx(seg)?)?.as_ref()
    }

    /// Mutable entry of a segment in use; `None` for a free or unknown segment.
    pub fn meta_mut(&mut self, seg: SegId) -> Option<&mut SegMeta> {
        let idx = self.ram_idx(seg)?;
        self.ram.get_mut(idx)?.as_mut()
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
        encode(spec, out);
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
            Some(rec) => decode(rec, max_len),
            None => Err(RecordError::TooShort),
        })
    }

    /// Move an `Open` segment to `Sealed`. Other segments are left alone.
    pub fn seal(&mut self, seg: SegId) {
        if let Some(meta) = self.meta_mut(seg) {
            if meta.state == SegState::Open {
                meta.state = SegState::Sealed;
            }
        }
    }

    /// RAM segments not in use: `ram_segs - ram_used`.
    pub fn ram_free(&self) -> u32 {
        self.ram_segs.saturating_sub(self.ram_used)
    }

    /// RAM segments in use, counted as `docs/architecture.md` section 8.1
    /// says. In stage 2: the RAM segments allocated.
    pub fn ram_used(&self) -> u32 {
        self.ram_used
    }

    /// Ids of the RAM segments that have an entry in the table, counted
    /// entry by entry and not from `ram_used`. Used by the INV-15 check.
    pub fn ram_ids_in_use(&self) -> Vec<SegId> {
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

/// `max_expire` after appending a record that expires at `expire_at` (0: never)
/// to a segment holding `rec_total` records whose `max_expire` is `current`.
fn merge_expire(current: u32, rec_total: u32, expire_at: u32) -> u32 {
    if rec_total == 0 || expire_at == 0 {
        expire_at
    } else if current == 0 {
        0
    } else {
        current.max(expire_at)
    }
}

/// Queue of sealed segment ids, first in, first out.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Fifo {
    q: VecDeque<SegId>,
}

impl Fifo {
    pub fn new() -> Fifo {
        Fifo { q: VecDeque::new() }
    }

    pub fn push_back(&mut self, seg: SegId) {
        self.q.push_back(seg);
    }

    pub fn pop_front(&mut self) -> Option<SegId> {
        self.q.pop_front()
    }

    pub fn len(&self) -> usize {
        self.q.len()
    }

    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }

    /// The queued ids, oldest first.
    pub fn ids(&self) -> Vec<SegId> {
        self.q.iter().copied().collect()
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
        let stop = walk_segment(img, SEG_HDR, |_, _| {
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
}
