//! The index: a fixed-size primary table of buckets, an overflow area that
//! grows by pages, and the slot operations.
//!
//! Layout in `docs/formats.md` sections 4 (slot) and 5 (bucket, table, page);
//! operations in `docs/architecture.md` section 6.1; the checkpoint page
//! format that `export_page` and `import_page` serve in `docs/formats.md`
//! section 9.2 (kinds 1 and 2).
//!
//! A slot is named by its hash position (`Probe`) and its address. Every
//! modifying operation looks the slot up again; nothing keeps a pointer into a
//! chain, because the overflow area can change between two calls.

use core::mem::size_of;

use crate::consts::{
    BUCKETS_PER_PAGE, BUCKET_SIZE, FREQ_MAX, OFF_BITS, SEG_ID_BITS, SLOTS_PER_BUCKET,
};
use crate::ops::lock_key;
use crate::types::{Addr, Class, Slot};

// ---------------------------------------------------------------------------
// Slot words
// ---------------------------------------------------------------------------

// Bit positions of a slot word (`docs/formats.md` section 4). `Slot` keeps its
// packing private, so checkpoint export and import rebuild the word here from
// the slot's accessors; the tests `slot_word_matches_formats_layout` and
// `slot_word_roundtrips_edge_values` keep the two in step.
const ADDR_BITS: u32 = SEG_ID_BITS + OFF_BITS;
const ADDR_MASK: u64 = (1 << ADDR_BITS) - 1;
const TAG_SHIFT: u32 = ADDR_BITS;
const CLASS_SHIFT: u32 = TAG_SHIFT + u16::BITS;
const FREQ_SHIFT: u32 = CLASS_SHIFT + 1;
/// Width of the read counter: just wide enough for `FREQ_MAX`.
const FREQ_BITS: u32 = u8::BITS - FREQ_MAX.leading_zeros();
const SPAN_SHIFT: u32 = FREQ_SHIFT + FREQ_BITS;
/// Width of the span field.
const SPAN_BITS: u32 = 2;
/// First of the reserved bits, which are always 0.
const RESERVED_SHIFT: u32 = SPAN_SHIFT + SPAN_BITS;
const FREQ_MASK: u64 = (1 << FREQ_BITS) - 1;
const SPAN_MASK: u64 = (1 << SPAN_BITS) - 1;
const _: () = assert!(ADDR_BITS == 40 && CLASS_SHIFT == 56 && FREQ_SHIFT == 57);
const _: () = assert!(SPAN_SHIFT == 59 && RESERVED_SHIFT == 61);

/// The 8-byte on-disk form of a slot.
pub(crate) fn slot_word(s: Slot) -> u64 {
    s.addr().raw()
        | (u64::from(s.tag()) << TAG_SHIFT)
        | (u64::from(s.class().code()) << CLASS_SHIFT)
        | (u64::from(s.freq()) << FREQ_SHIFT)
        | (u64::from(s.span()) << SPAN_SHIFT)
}

/// The slot of an 8-byte word. `Slot::EMPTY` for 0 and for any word that no
/// valid slot encodes to: reserved bits set, or an address that is not a
/// valid record position (including "no address" with other fields set).
pub(crate) fn word_slot(w: u64) -> Slot {
    if w >> RESERVED_SHIFT != 0 {
        return Slot::EMPTY;
    }
    let addr = match Addr::from_raw(w & ADDR_MASK) {
        Some(addr) if !addr.is_none() => addr,
        _ => return Slot::EMPTY,
    };
    // Each field is masked to its width, so the casts keep it whole.
    let tag = (w >> TAG_SHIFT) as u16;
    let class = if (w >> CLASS_SHIFT) & 1 == 0 {
        Class::Cache
    } else {
        Class::Durable
    };
    let freq = ((w >> FREQ_SHIFT) & FREQ_MASK) as u8;
    let span = ((w >> SPAN_SHIFT) & SPAN_MASK) as u8;
    let slot = Slot::new(addr, tag, class, freq, span);
    if slot_word(slot) == w {
        slot
    } else {
        Slot::EMPTY
    }
}

/// `(hm * nbuckets) >> 32` (`docs/formats.md` section 2), computed in u64.
fn bucket_of(hm: u32, nbuckets: u32) -> u32 {
    // Both factors are below 2^32, so the product fits; the shifted result is
    // below nbuckets and therefore fits u32.
    ((u64::from(hm) * u64::from(nbuckets)) >> u32::BITS) as u32
}

// ---------------------------------------------------------------------------
// Probe and Candidates
// ---------------------------------------------------------------------------

/// Hash position of a key: bucket selector, tag and group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub hm: u32,
    pub tag: u16,
    pub class: Class,
}

/// Candidates kept inline before spilling to the heap.
const CANDIDATES_INLINE: usize = 8;

/// Slots that match a probe's tag and group, in traversal order. Holds up to
/// eight slots inline and spills the rest to a `Vec`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidates {
    inline: [Slot; CANDIDATES_INLINE],
    len: usize,
    spill: Vec<Slot>,
}

impl Candidates {
    fn new() -> Candidates {
        Candidates {
            inline: [Slot::EMPTY; CANDIDATES_INLINE],
            len: 0,
            spill: Vec::new(),
        }
    }

    fn push(&mut self, s: Slot) {
        match self.inline.get_mut(self.len) {
            Some(cell) => *cell = s,
            None => self.spill.push(s),
        }
        self.len += 1;
    }

    /// Number of candidates.
    pub fn len(&self) -> usize {
        self.len
    }

    /// True when no slot matched.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The candidates in traversal order.
    pub fn iter(&self) -> impl Iterator<Item = Slot> + '_ {
        let inline = &self.inline[..self.len.min(CANDIDATES_INLINE)];
        inline.iter().copied().chain(self.spill.iter().copied())
    }
}

// ---------------------------------------------------------------------------
// Buckets
// ---------------------------------------------------------------------------

/// Words of one bucket: seven slots and the meta word.
const WORDS_PER_BUCKET: usize = BUCKET_SIZE / size_of::<u64>();
/// Index of the meta word in a bucket.
const META_WORD: usize = SLOTS_PER_BUCKET;
/// Words of one index page.
pub(crate) const PAGE_WORDS: usize = BUCKETS_PER_PAGE * WORDS_PER_BUCKET;
const _: () = assert!(WORDS_PER_BUCKET == SLOTS_PER_BUCKET + 1 && PAGE_WORDS == 512);

/// Link value meaning "no overflow bucket follows".
const NO_NEXT: u32 = 0;

/// One bucket in memory, laid out as the 64 bytes of `docs/formats.md`
/// section 5 with no padding: words 0..6 are the seven slots; word 7 is the
/// meta word, `next` in its low 32 bits (overflow bucket number + 1;
/// `NO_NEXT` for none) and `reserved` in its high 32 bits, always 0.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bucket {
    slots: [Slot; SLOTS_PER_BUCKET],
    next: u32,
    reserved: u32,
}

// The fields fill the 64 bytes exactly, so the struct has no padding byte.
const _: () = assert!(size_of::<Bucket>() == BUCKET_SIZE);
const _: () = assert!(size_of::<[Slot; SLOTS_PER_BUCKET]>() + 2 * size_of::<u32>() == BUCKET_SIZE);

impl Bucket {
    const ZERO: Bucket = Bucket {
        slots: [Slot::EMPTY; SLOTS_PER_BUCKET],
        next: NO_NEXT,
        reserved: 0,
    };

    /// No slot in use (the link may still be set).
    fn is_empty(&self) -> bool {
        self.slots.iter().all(|s| s.is_empty())
    }

    /// The eight words of the bucket, covering all 64 bytes.
    fn words(&self) -> [u64; WORDS_PER_BUCKET] {
        let mut words = [0u64; WORDS_PER_BUCKET];
        for (w, &s) in words.iter_mut().zip(self.slots.iter()) {
            *w = slot_word(s);
        }
        words[META_WORD] = u64::from(self.next) | (u64::from(self.reserved) << u32::BITS);
        words
    }

    /// Every one of the 64 bytes zero, meta word included.
    fn is_zero(&self) -> bool {
        self.words() == [0u64; WORDS_PER_BUCKET]
    }

    /// Slots in use.
    fn used(&self) -> u64 {
        self.slots.iter().filter(|s| !s.is_empty()).count() as u64
    }
}

/// A bucket of a chain: a primary bucket number or an overflow bucket number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BucketId {
    Primary(u32),
    Overflow(u32),
}

/// Location of a slot inside a bucket chain, valid until any structural change
/// to that chain (`insert`, `remove`, `remove_where`, `import_page`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SlotLoc {
    id: BucketId,
    i: usize,
}

/// Where `find` met a slot: its bucket, its place in the bucket, and the
/// bucket before it in the chain (`None` for the primary bucket).
#[derive(Debug, Clone, Copy)]
struct Found {
    prev: Option<BucketId>,
    id: BucketId,
    i: usize,
}

/// One page of the overflow area.
type Page = [Bucket; BUCKETS_PER_PAGE];

// ---------------------------------------------------------------------------
// Index
// ---------------------------------------------------------------------------

/// The index of one shard.
#[derive(Debug, Clone)]
pub struct Index {
    /// Primary buckets; never 0 (see `new`).
    nbuckets: u32,
    primary: Box<[Bucket]>,
    /// Overflow area, one boxed page of `BUCKETS_PER_PAGE` buckets at a time.
    pages: Vec<Box<Page>>,
    /// Overflow buckets handed out so far. Buckets from here to the end of the
    /// last page have never been used and are all zero.
    ovf_next: u32,
    /// Overflow buckets out of every chain, all zero. Reused last in, first out.
    free: Vec<u32>,
    /// Most overflow buckets that can ever be handed out: `OVF_BUCKETS_MAX`,
    /// lowered only by tests.
    ovf_limit: u32,
    /// Slots in use.
    used: u64,
    /// Non-empty slots in overflow buckets, kept by every change.
    ovf_used: u64,
    /// The slots that left their address (`replace`, `remove`,
    /// `remove_where`) since `clear_departed`: key lock of each and the address
    /// it left. Read by the INV-24 check.
    departed: Vec<(u64, Addr)>,
    /// Slots that left their address so far, as in `departed` but never cleared.
    dropped: u64,
}

/// `Index::insert` needed a new overflow bucket and the overflow area already
/// holds `OVF_BUCKETS_MAX` buckets, none of them free. The index is unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexFull;

/// Most overflow buckets of one index: the link `number + 1` must fit in the
/// 32 low bits of the meta word.
const OVF_BUCKETS_MAX: u32 = u32::MAX;

impl Index {
    /// An empty index of `nbuckets` primary buckets. The contract leaves
    /// `nbuckets = 0` open; it is treated as 1 (one primary bucket, one page),
    /// which keeps every hash in bucket 0 exactly as `KeyHash::bucket(0)`
    /// does, instead of panicking on a value read from a superblock.
    pub fn new(nbuckets: u32) -> Index {
        let nbuckets = nbuckets.max(1);
        Index {
            nbuckets,
            primary: vec![Bucket::ZERO; nbuckets as usize].into_boxed_slice(),
            pages: Vec::new(),
            ovf_next: 0,
            free: Vec::new(),
            ovf_limit: OVF_BUCKETS_MAX,
            used: 0,
            ovf_used: 0,
            departed: Vec::new(),
            dropped: 0,
        }
    }

    // --- operations of docs/architecture.md section 6.1 ---------------------

    /// Every slot of the probe's chain with its tag and group, in traversal
    /// order (`docs/formats.md` section 5).
    pub fn candidates(&self, p: Probe) -> Candidates {
        let mut out = Candidates::new();
        let mut cur = Some(BucketId::Primary(bucket_of(p.hm, self.nbuckets)));
        while let Some(id) = cur {
            let bk = self.get(id);
            for &s in &bk.slots {
                if slot_matches(s, p) {
                    out.push(s);
                }
            }
            cur = next_id(bk);
        }
        out
    }

    /// Walk every slot matching `p` in traversal order without constructing
    /// [`Candidates`], stopping immediately when `f` returns `Break`.
    #[inline]
    pub(crate) fn for_each_candidate<T>(
        &self,
        p: Probe,
        mut f: impl FnMut(SlotLoc, Slot) -> core::ops::ControlFlow<T>,
    ) -> core::ops::ControlFlow<T> {
        let mut cur = Some(BucketId::Primary(bucket_of(p.hm, self.nbuckets)));
        while let Some(id) = cur {
            let bk = self.get(id);
            for (i, &s) in bk.slots.iter().enumerate() {
                if slot_matches(s, p) {
                    f(SlotLoc { id, i }, s)?;
                }
            }
            cur = next_id(bk);
        }
        core::ops::ControlFlow::Continue(())
    }

    /// Find the slot of `p` pointing at `addr` in one chain walk without
    /// constructing [`Candidates`].
    #[inline]
    pub(crate) fn find_slot(&self, p: Probe, addr: Addr) -> Option<Slot> {
        let mut cur = Some(BucketId::Primary(bucket_of(p.hm, self.nbuckets)));
        while let Some(id) = cur {
            let bk = self.get(id);
            for &s in &bk.slots {
                if slot_matches(s, p) && s.addr() == addr {
                    return Some(s);
                }
            }
            cur = next_id(bk);
        }
        None
    }

    /// Stage-1 prefetch hint: prefetch the primary bucket for `hm`.
    #[inline]
    pub(crate) fn prefetch_primary(&self, hm: u32) {
        let b = bucket_of(hm, self.nbuckets) as usize;
        emberkv_buf::prefetch_read(&self.primary[b]);
    }

    /// Stage-2 prefetch hint: inspect the primary bucket for `p`, prefetch its
    /// first overflow bucket if any, and call `on_slot` for each matching slot
    /// in the primary bucket so the caller can prefetch candidate records.
    #[inline]
    pub(crate) fn prefetch_candidates(&self, p: Probe, mut on_slot: impl FnMut(Slot)) {
        let bk = &self.primary[bucket_of(p.hm, self.nbuckets) as usize];
        if let Some(BucketId::Overflow(o)) = next_id(bk) {
            emberkv_buf::prefetch_read(self.ovf(o));
        }
        for &s in &bk.slots {
            if slot_matches(s, p) {
                on_slot(s);
            }
        }
    }

    /// Put a slot in the first empty place of the chain, taking an overflow
    /// bucket from the free list, or from a new page, when the chain is full.
    /// `addr` must not be `Addr::NONE`; `span` and `freq` are in `0..=3`.
    ///
    /// Deviation from the signature in `docs/architecture.md` section 6.1,
    /// which returns `()`: the chain may need a new overflow bucket when the
    /// overflow area already holds `OVF_BUCKETS_MAX` of them and none is free.
    /// Then this returns `Err(IndexFull)` and the index is unchanged, so the
    /// caller can refuse the request instead of the shard panicking.
    pub fn insert(&mut self, p: Probe, addr: Addr, span: u8, freq: u8) -> Result<(), IndexFull> {
        self.insert_returning_loc(p, addr, span, freq).map(|_| ())
    }

    /// Like [`Index::insert`], returning the slot's location for an immediate
    /// follow-up update within the same operation.
    pub(crate) fn insert_returning_loc(
        &mut self,
        p: Probe,
        addr: Addr,
        span: u8,
        freq: u8,
    ) -> Result<SlotLoc, IndexFull> {
        debug_assert!(!addr.is_none(), "index insert of Addr::NONE");
        let slot = Slot::new(addr, p.tag, p.class, freq, span);
        let mut id = BucketId::Primary(bucket_of(p.hm, self.nbuckets));
        loop {
            let bk = self.get_mut(id);
            if let Some((i, cell)) = bk.slots.iter_mut().enumerate().find(|(_, s)| s.is_empty()) {
                *cell = slot;
                self.used += 1;
                if matches!(id, BucketId::Overflow(_)) {
                    self.ovf_used += 1;
                }
                return Ok(SlotLoc { id, i });
            }
            match next_id(bk) {
                Some(next) => id = next,
                None => break,
            }
        }
        // Nothing has changed yet, and alloc changes nothing when it fails.
        let o = self.alloc().ok_or(IndexFull)?;
        self.ovf_mut(o).slots[0] = slot;
        self.get_mut(id).next = link(o);
        self.used += 1;
        self.ovf_used += 1;
        Ok(SlotLoc {
            id: BucketId::Overflow(o),
            i: 0,
        })
    }

    /// Point the slot at `old` to `new` with a new span; tag, group and read
    /// counter stay. False when the chain has no such slot.
    pub fn replace(&mut self, p: Probe, old: Addr, new: Addr, span: u8) -> bool {
        self.replace_inner(p, old, new, span, None)
    }

    /// Repoint a slot and reset its frequency in the same lookup.
    pub(crate) fn replace_with_freq(
        &mut self,
        p: Probe,
        old: Addr,
        new: Addr,
        span: u8,
        freq: u8,
    ) -> bool {
        self.replace_inner(p, old, new, span, Some(freq))
    }

    fn replace_inner(
        &mut self,
        p: Probe,
        old: Addr,
        new: Addr,
        span: u8,
        freq: Option<u8>,
    ) -> bool {
        debug_assert!(!new.is_none(), "index replace with Addr::NONE");
        match self.find(p, old) {
            Some(Found { id, i, .. }) => {
                let cell = &mut self.get_mut(id).slots[i];
                *cell = cell.with_addr(new, span);
                if let Some(freq) = freq {
                    *cell = cell.with_freq(freq);
                }
                self.note_departed(p.hm, p.tag, p.class, old);
                true
            }
            None => false,
        }
    }

    /// Empty the slot at `addr`. An overflow bucket left with no slot leaves
    /// its chain and goes to the free list. False when there is no such slot.
    pub fn remove(&mut self, p: Probe, addr: Addr) -> bool {
        let Some(Found { prev, id, i }) = self.find(p, addr) else {
            return false;
        };
        let bk = self.get_mut(id);
        bk.slots[i] = Slot::EMPTY;
        let after = bk.next;
        let emptied = bk.is_empty();
        self.used -= 1;
        self.note_departed(p.hm, p.tag, p.class, addr);
        if matches!(id, BucketId::Overflow(_)) {
            self.ovf_used -= 1;
        }
        if let (BucketId::Overflow(o), Some(prev), true) = (id, prev, emptied) {
            self.get_mut(prev).next = after;
            self.release(o);
        }
        true
    }

    /// Repoint a slot at a known location and reset its frequency without
    /// walking the chain again.
    #[inline]
    pub(crate) fn replace_at_with_freq(
        &mut self,
        p: Probe,
        loc: SlotLoc,
        old: Addr,
        new: Addr,
        span: u8,
        freq: u8,
    ) -> bool {
        debug_assert!(!new.is_none(), "index replace with Addr::NONE");
        let cell = &mut self.get_mut(loc.id).slots[loc.i];
        if !slot_matches(*cell, p) || cell.addr() != old {
            return false;
        }
        *cell = cell.with_addr(new, span).with_freq(freq);
        self.note_departed(p.hm, p.tag, p.class, old);
        true
    }

    /// Add 1 to the read counter of the slot at `addr`, saturating at
    /// `FREQ_MAX`. No effect when there is no such slot.
    pub fn bump_freq(&mut self, p: Probe, addr: Addr) {
        if let Some(Found { id, i, .. }) = self.find(p, addr) {
            self.bump_freq_at(SlotLoc { id, i });
        }
    }

    /// Add 1 to the read counter of the slot at a known location, saturating
    /// at `FREQ_MAX` without dirtying the bucket when already saturated.
    #[inline]
    pub(crate) fn bump_freq_at(&mut self, loc: SlotLoc) {
        let cell = &mut self.get_mut(loc.id).slots[loc.i];
        let freq = cell.freq();
        if freq < FREQ_MAX {
            *cell = cell.with_freq(freq + 1);
        }
    }

    /// Set the read counter of the slot at `addr` (`freq` in `0..=3`). No
    /// effect when there is no such slot.
    pub fn set_freq(&mut self, p: Probe, addr: Addr, freq: u8) {
        if let Some(Found { id, i, .. }) = self.find(p, addr) {
            let cell = &mut self.get_mut(id).slots[i];
            *cell = cell.with_freq(freq);
        }
    }

    /// Call `f(primary bucket, slot)` for every slot in use, by bucket number
    /// and then traversal order, and empty each slot for which it returns
    /// true. Overflow buckets left with no slot leave their chain as in
    /// `remove`. Returns the number of slots emptied.
    pub fn remove_where(&mut self, mut f: impl FnMut(u32, Slot) -> bool) -> u64 {
        let mut removed = 0u64;
        for b in 0..self.nbuckets {
            let mut prev = BucketId::Primary(b);
            let mut cur = Some(prev);
            while let Some(id) = cur {
                for i in 0..SLOTS_PER_BUCKET {
                    let s = self.get(id).slots[i];
                    if !s.is_empty() && f(b, s) {
                        // Count each slot as it goes, so that `used` stays
                        // right even if a later call of `f` panics.
                        self.get_mut(id).slots[i] = Slot::EMPTY;
                        self.used -= 1;
                        self.departed
                            .push((lock_key(b, s.tag(), s.class()), s.addr()));
                        self.dropped += 1;
                        if matches!(id, BucketId::Overflow(_)) {
                            self.ovf_used -= 1;
                        }
                        removed += 1;
                    }
                }
                let bk = self.get(id);
                let after = bk.next;
                let emptied = bk.is_empty();
                cur = next_id(bk);
                match id {
                    BucketId::Overflow(o) if emptied => {
                        self.get_mut(prev).next = after;
                        self.release(o);
                    }
                    _ => prev = id,
                }
            }
        }
        removed
    }

    // --- sizes and full scans -------------------------------------------------

    /// How many times a slot left its address so far. While this stands still,
    /// no record has died. Read by the cleaner.
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped
    }

    /// The slots that left their address since `clear_departed`.
    pub(crate) fn departed(&self) -> &[(u64, Addr)] {
        &self.departed
    }

    pub(crate) fn clear_departed(&mut self) {
        self.departed.clear();
    }

    fn note_departed(&mut self, hm: u32, tag: u16, class: Class, addr: Addr) {
        let bucket = bucket_of(hm, self.nbuckets);
        self.departed.push((lock_key(bucket, tag, class), addr));
        self.dropped += 1;
    }

    /// Slots in use.
    pub fn used_slots(&self) -> u64 {
        self.used
    }

    /// Non-empty slots in overflow buckets. O(1): a counter kept by every change.
    pub fn overflow_slots(&self) -> u64 {
        self.ovf_used
    }

    /// True when inserting a new slot for `p` will place it in an overflow
    /// bucket (every slot of its primary bucket is in use) and raise
    /// `overflow_slots()`.
    pub(crate) fn would_grow_overflow(&self, p: Probe) -> bool {
        let b = bucket_of(p.hm, self.nbuckets);
        self.primary[b as usize].slots.iter().all(|s| !s.is_empty())
    }

    /// `ceil(nbuckets / 64)`: the number of main pages of a checkpoint.
    pub fn main_pages(&self) -> u32 {
        self.nbuckets.div_ceil(BUCKETS_PER_PAGE as u32)
    }

    /// Overflow buckets that belong to a chain.
    pub fn overflow_buckets(&self) -> u32 {
        // Every free bucket was handed out once, so this does not underflow.
        self.ovf_next - self.free.len() as u32
    }

    /// Bytes of the primary table plus the overflow area, every allocated
    /// overflow page counted whole.
    pub fn memory_bytes(&self) -> u64 {
        let buckets = u64::from(self.nbuckets) + (self.pages.len() * BUCKETS_PER_PAGE) as u64;
        buckets * BUCKET_SIZE as u64
    }

    /// Call `f(primary bucket, slot)` for every slot in use, by bucket number
    /// and then traversal order.
    pub fn for_each_slot(&self, mut f: impl FnMut(u32, Slot)) {
        for b in 0..self.nbuckets {
            let mut cur = Some(BucketId::Primary(b));
            while let Some(id) = cur {
                let bk = self.get(id);
                for &s in bk.slots.iter().filter(|s| !s.is_empty()) {
                    f(b, s);
                }
                cur = next_id(bk);
            }
        }
    }

    // --- checkpoint pages (docs/formats.md section 9.2, kinds 1 and 2) -------

    /// Copy page `page` (primary buckets `64 * page` to `64 * page + 63`) into
    /// `primary`, with word 7 of each bucket holding the number of overflow
    /// slots of its chain; buckets past the end of the table are all zero
    /// words. Then append to `overflow` the overflow slots of the 64 chains,
    /// by bucket number and then traversal order. Slots are copied as they
    /// are: the caller applies the slot rules of `docs/formats.md` 9.2.
    pub fn export_page(&self, page: u32, primary: &mut [u64; PAGE_WORDS], overflow: &mut Vec<u64>) {
        for (i, words) in primary
            .as_chunks_mut::<WORDS_PER_BUCKET>()
            .0
            .iter_mut()
            .enumerate()
        {
            words.fill(0);
            let Some(b) = self.page_bucket(page, i) else {
                continue;
            };
            let bk = &self.primary[b as usize];
            for (w, &s) in words.iter_mut().zip(bk.slots.iter()) {
                *w = slot_word(s);
            }
            let mut count = 0u64;
            let mut cur = next_id(bk);
            while let Some(id) = cur {
                let ob = self.get(id);
                for &s in ob.slots.iter().filter(|s| !s.is_empty()) {
                    overflow.push(slot_word(s));
                    count += 1;
                }
                cur = next_id(ob);
            }
            words[META_WORD] = count;
        }
    }

    /// Load page `page` as written by `export_page`. Each of the 64 primary
    /// buckets is replaced by the one in `primary` (meta word reset); then as
    /// many entries of `overflow` as its word 7 counts are appended to its
    /// chain in newly taken overflow buckets, zero entries counted but
    /// skipped. Any chain the bucket had before is released first, so on a
    /// fresh index nothing is left on the free list.
    ///
    /// Input is checkpoint data and never panics this function: words no valid
    /// slot encodes to are skipped like zeros, counts past the end of
    /// `overflow` stop at its end, buckets past the end of the table are
    /// ignored, their overflow entries consumed, and overflow slots that would
    /// need a bucket past `OVF_BUCKETS_MAX` are dropped.
    pub fn import_page(&mut self, page: u32, primary: &[u64; PAGE_WORDS], overflow: &[u64]) {
        let mut rest = overflow;
        for (i, words) in primary.as_chunks::<WORDS_PER_BUCKET>().0.iter().enumerate() {
            let count = usize::try_from(words[META_WORD]).unwrap_or(usize::MAX);
            let (mine, after) = rest.split_at(count.min(rest.len()));
            rest = after;
            let Some(b) = self.page_bucket(page, i) else {
                continue;
            };
            self.release_chain(b);
            let bk = &mut self.primary[b as usize];
            for (cell, &w) in bk.slots.iter_mut().zip(words.iter()) {
                *cell = word_slot(w);
            }
            self.used += bk.used();

            let mut tail = BucketId::Primary(b);
            let mut pos = SLOTS_PER_BUCKET;
            for s in mine.iter().map(|&w| word_slot(w)).filter(|s| !s.is_empty()) {
                if pos == SLOTS_PER_BUCKET {
                    let Some(o) = self.alloc() else {
                        // Overflow area at its limit: drop the rest of this
                        // chain like other input that cannot be loaded.
                        break;
                    };
                    self.get_mut(tail).next = link(o);
                    tail = BucketId::Overflow(o);
                    pos = 0;
                }
                self.get_mut(tail).slots[pos] = s;
                pos += 1;
                self.used += 1;
                self.ovf_used += 1;
            }
        }
    }

    // --- private helpers -----------------------------------------------------

    /// Primary bucket `i` of page `page`, if the table has it.
    fn page_bucket(&self, page: u32, i: usize) -> Option<u32> {
        let b = u64::from(page) * BUCKETS_PER_PAGE as u64 + i as u64;
        u32::try_from(b).ok().filter(|&b| b < self.nbuckets)
    }

    fn get(&self, id: BucketId) -> &Bucket {
        match id {
            BucketId::Primary(b) => &self.primary[b as usize],
            BucketId::Overflow(o) => self.ovf(o),
        }
    }

    fn get_mut(&mut self, id: BucketId) -> &mut Bucket {
        match id {
            BucketId::Primary(b) => &mut self.primary[b as usize],
            BucketId::Overflow(o) => self.ovf_mut(o),
        }
    }

    fn ovf(&self, o: u32) -> &Bucket {
        let o = o as usize;
        &self.pages[o / BUCKETS_PER_PAGE][o % BUCKETS_PER_PAGE]
    }

    fn ovf_mut(&mut self, o: u32) -> &mut Bucket {
        let o = o as usize;
        &mut self.pages[o / BUCKETS_PER_PAGE][o % BUCKETS_PER_PAGE]
    }

    /// The slot of the probe's chain with its tag, group and `addr`.
    fn find(&self, p: Probe, addr: Addr) -> Option<Found> {
        let mut prev = None;
        let mut cur = Some(BucketId::Primary(bucket_of(p.hm, self.nbuckets)));
        while let Some(id) = cur {
            let bk = self.get(id);
            let hit = bk
                .slots
                .iter()
                .position(|&s| slot_matches(s, p) && s.addr() == addr);
            if let Some(i) = hit {
                return Some(Found { prev, id, i });
            }
            prev = Some(id);
            cur = next_id(bk);
        }
        None
    }

    /// An all-zero overflow bucket out of every chain: the last one freed, or
    /// else the next untouched one, adding a page when the area is full.
    /// `None` when the free list is empty and `ovf_limit` buckets have been
    /// handed out.
    fn alloc(&mut self) -> Option<u32> {
        let o = match self.free.pop() {
            Some(o) => o,
            None => {
                if self.ovf_next >= self.ovf_limit {
                    return None;
                }
                if self.ovf_next as usize == self.pages.len() * BUCKETS_PER_PAGE {
                    self.pages.push(Box::new([Bucket::ZERO; BUCKETS_PER_PAGE]));
                }
                let o = self.ovf_next;
                // o < ovf_limit <= u32::MAX, so this does not overflow.
                self.ovf_next = o + 1;
                o
            }
        };
        debug_assert!(
            self.ovf(o).is_zero(),
            "overflow bucket {o} handed out dirty"
        );
        Some(o)
    }

    /// Zero overflow bucket `o` and put it on the free list.
    fn release(&mut self, o: u32) {
        *self.ovf_mut(o) = Bucket::ZERO;
        self.free.push(o);
    }

    /// Empty primary bucket `b` and free its whole overflow chain.
    fn release_chain(&mut self, b: u32) {
        let bk = core::mem::replace(&mut self.primary[b as usize], Bucket::ZERO);
        self.used -= bk.used();
        let mut cur = next_id(&bk);
        while let Some(BucketId::Overflow(o)) = cur {
            let ob = *self.ovf(o);
            self.used -= ob.used();
            self.ovf_used -= ob.used();
            self.release(o);
            cur = next_id(&ob);
        }
    }
}

/// True when the slot is in use and has the probe's tag and group.
fn slot_matches(s: Slot, p: Probe) -> bool {
    !s.is_empty() && s.tag() == p.tag && s.class() == p.class
}

/// The link to overflow bucket `o`.
fn link(o: u32) -> u32 {
    // alloc never hands out u32::MAX, so this does not overflow.
    o + 1
}

/// The bucket after `bk` in its chain.
fn next_id(bk: &Bucket) -> Option<BucketId> {
    bk.next.checked_sub(1).map(BucketId::Overflow)
}

#[cfg(test)]
impl Index {
    /// Test hook for other modules: cap the overflow area at `n` buckets, so
    /// that a test can reach `IndexFull` without filling `u32::MAX` buckets.
    pub(crate) fn limit_overflow_for_test(&mut self, n: u32) {
        self.ovf_limit = n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consts::{REC_ALIGN, SEG_HDR};
    use crate::types::{KeyHash, SegId};
    use std::collections::BTreeMap;

    const C: Class = Class::Cache;
    const D: Class = Class::Durable;

    /// splitmix64: deterministic test randomness without a dependency.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// Distinct valid address number `n`.
    fn addr(n: u32) -> Addr {
        Addr::new(SegId(n / 1000 + 1), SEG_HDR + (n % 1000) * REC_ALIGN).expect("valid address")
    }

    /// Smallest `hm` that lands in bucket `b`, checked against `KeyHash::bucket`.
    fn hm_for(nbuckets: u32, b: u32) -> u32 {
        let hm = (u64::from(b) << 32).div_ceil(u64::from(nbuckets));
        let hm = u32::try_from(hm).expect("hm fits u32");
        assert_eq!(KeyHash(u64::from(hm) << 16).bucket(nbuckets), b);
        hm
    }

    fn probe(nbuckets: u32, b: u32, tag: u16, class: Class) -> Probe {
        Probe {
            hm: hm_for(nbuckets, b),
            tag,
            class,
        }
    }

    fn cands(ix: &Index, p: Probe) -> Vec<Slot> {
        ix.candidates(p).iter().collect()
    }

    fn all_slots(ix: &Index) -> Vec<(u32, Slot)> {
        let mut v = Vec::new();
        ix.for_each_slot(|b, s| v.push((b, s)));
        v
    }

    fn chain_slots(ix: &Index, b: u32) -> Vec<Slot> {
        all_slots(ix)
            .into_iter()
            .filter(|&(pb, _)| pb == b)
            .map(|(_, s)| s)
            .collect()
    }

    /// Number of the `k`-th overflow bucket (from 0) of chain `b`.
    fn ovf_of(ix: &Index, b: u32, k: usize) -> u32 {
        let mut next = ix.primary[b as usize].next;
        for _ in 0..k {
            assert_ne!(next, NO_NEXT, "chain {b} too short");
            next = ix.ovf(next - 1).next;
        }
        assert_ne!(next, NO_NEXT, "chain {b} too short");
        next - 1
    }

    fn remove_slot(ix: &mut Index, nbuckets: u32, b: u32, s: Slot) {
        assert!(ix.remove(probe(nbuckets, b, s.tag(), s.class()), s.addr()));
    }

    /// Every private invariant of the structure.
    fn check_structure(ix: &Index) {
        let handed_out = ix.ovf_next as usize;
        // 0 = not seen, 1 = in a chain, 2 = free.
        let mut seen = vec![0u8; handed_out];
        let mut used = 0u64;
        let mut chained = 0u32;
        let mut ovf_used = 0u64;
        // Bits 32..63 of word 7 are 0 in every bucket of a live chain too.
        let high_half_zero = |bk: &Bucket| bk.words()[META_WORD] >> 32 == 0;
        for b in 0..ix.nbuckets {
            let bk = &ix.primary[b as usize];
            assert!(
                high_half_zero(bk),
                "primary bucket {b}: word 7 high half set"
            );
            used += bk.used();
            let mut next = bk.next;
            while next != NO_NEXT {
                let o = (next - 1) as usize;
                assert!(o < handed_out, "chain {b} links to untouched bucket {o}");
                assert_eq!(seen[o], 0, "overflow bucket {o} reached twice");
                seen[o] = 1;
                chained += 1;
                let ob = ix.ovf(next - 1);
                assert!(!ob.is_empty(), "empty overflow bucket {o} in chain {b}");
                assert!(
                    high_half_zero(ob),
                    "overflow bucket {o}: word 7 high half set"
                );
                used += ob.used();
                ovf_used += ob.used();
                next = ob.next;
            }
        }
        for &o in &ix.free {
            assert_eq!(seen[o as usize], 0, "free bucket {o} also in use");
            seen[o as usize] = 2;
            assert!(ix.ovf(o).is_zero(), "free bucket {o} not all zero");
        }
        assert!(seen.iter().all(|&s| s != 0), "overflow bucket leaked");
        let capacity = (ix.pages.len() * BUCKETS_PER_PAGE) as u32;
        for o in ix.ovf_next..capacity {
            assert!(ix.ovf(o).is_zero(), "untouched bucket {o} not all zero");
        }
        assert_eq!(used, ix.used_slots());
        assert_eq!(ovf_used, ix.overflow_slots());
        assert_eq!(chained, ix.overflow_buckets());
    }

    // -----------------------------------------------------------------------
    // Slot words, bucket choice, Candidates
    // -----------------------------------------------------------------------

    #[test]
    fn main_pages_is_ceil_of_buckets_over_64() {
        for (nb, pages) in [
            (0, 1),
            (1, 1),
            (63, 1),
            (64, 1),
            (65, 2),
            (128, 2),
            (129, 3),
        ] {
            assert_eq!(Index::new(nb).main_pages(), pages, "nbuckets {nb}");
        }
    }

    #[test]
    fn overflow_slots_counts_only_overflow_buckets() {
        let mut ix = Index::new(4);
        let p = probe(4, 1, 1, D);
        assert_eq!(ix.overflow_slots(), 0);
        for n in 0..7 {
            ix.insert(p, addr(n), 0, 0).expect("insert");
        }
        assert_eq!(ix.overflow_slots(), 0, "seven slots fit the main bucket");
        for n in 7..10 {
            ix.insert(p, addr(n), 0, 0).expect("insert");
        }
        assert_eq!(ix.overflow_slots(), 3);
        assert!(ix.remove(p, addr(2)), "a main slot");
        ix.insert(p, addr(10), 0, 0).expect("insert");
        assert_eq!(
            ix.overflow_slots(),
            3,
            "the hole in the main bucket is refilled"
        );
        assert!(ix.remove(p, addr(8)));
        assert_eq!(ix.overflow_slots(), 2);
        check_structure(&ix);
    }

    #[test]
    fn slot_word_matches_formats_layout() {
        let a = Addr::new(SegId(1), SEG_HDR).expect("valid address");
        let s = Slot::new(a, 0xABCD, D, 2, 3);
        let expected = a.raw() | (0xABCD << 40) | (1 << 56) | (2 << 57) | (3 << 59);
        assert_eq!(slot_word(s), expected);
        assert_eq!(word_slot(expected), s);
        assert_eq!(slot_word(Slot::EMPTY), 0);
        assert_eq!(word_slot(0), Slot::EMPTY);
    }

    #[test]
    fn slot_word_roundtrips_edge_values() {
        let addrs = [
            Addr::new(SegId(0), SEG_HDR).expect("valid address"),
            Addr::new(SegId((1 << 23) - 1), (1 << 20) - 8).expect("valid address"),
            addr(12_345),
        ];
        for a in addrs {
            for tag in [0u16, 1, 0x8000, u16::MAX] {
                for class in [C, D] {
                    for freq in 0..=FREQ_MAX {
                        for span in 0..=3 {
                            let s = Slot::new(a, tag, class, freq, span);
                            let w = slot_word(s);
                            assert_eq!(w >> 61, 0);
                            assert_eq!(w & ((1 << 40) - 1), a.raw());
                            assert_eq!((w >> 40) & 0xFFFF, u64::from(tag));
                            assert_eq!((w >> 56) & 1, u64::from(class.code()));
                            assert_eq!((w >> 57) & 3, u64::from(freq));
                            assert_eq!((w >> 59) & 3, u64::from(span));
                            assert_eq!(word_slot(w), s);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn word_slot_rejects_invalid_words() {
        let good = slot_word(Slot::new(addr(7), 0x1111, C, 1, 1));
        assert_eq!(word_slot(good), Slot::new(addr(7), 0x1111, C, 1, 1));
        for bit in 61..64 {
            assert_eq!(
                word_slot(good | (1 << bit)),
                Slot::EMPTY,
                "reserved bit {bit}"
            );
        }
        // Offset field 1 is offset 8, inside the segment header.
        assert_eq!(word_slot((1 << 17) | 1 | (0x22 << 40)), Slot::EMPTY);
        // Fields without an address.
        assert_eq!(word_slot(0x22 << 40), Slot::EMPTY);
        assert_eq!(word_slot(1 << 56), Slot::EMPTY);
    }

    #[test]
    fn bucket_of_matches_key_hash() {
        let mut rng = Rng(1);
        for nbuckets in [1u32, 7, 64, 150, 142_858, u32::MAX] {
            for hm in [0u32, 1, u32::MAX / 2, u32::MAX - 1, u32::MAX] {
                let expected = KeyHash(u64::from(hm) << 16).bucket(nbuckets);
                assert_eq!(bucket_of(hm, nbuckets), expected);
            }
            for _ in 0..1000 {
                let h = KeyHash(rng.next());
                assert_eq!(bucket_of(h.hm(), nbuckets), h.bucket(nbuckets));
                assert!(bucket_of(h.hm(), nbuckets) < nbuckets);
            }
        }
    }

    #[test]
    fn candidates_keep_order_across_inline_and_spill() {
        let mut c = Candidates::new();
        assert!(c.is_empty());
        assert_eq!(c.len(), 0);
        assert_eq!(c.iter().count(), 0);
        let slots: Vec<Slot> = (0..20).map(|n| Slot::new(addr(n), 1, C, 0, 0)).collect();
        for (i, &s) in slots.iter().enumerate() {
            c.push(s);
            assert_eq!(c.len(), i + 1);
            assert!(!c.is_empty());
            assert_eq!(c.iter().collect::<Vec<_>>(), slots[..=i]);
            assert_eq!(c.spill.len(), (i + 1).saturating_sub(8));
        }
    }

    #[test]
    fn zero_buckets_behaves_as_one() {
        let mut ix = Index::new(0);
        assert_eq!(ix.memory_bytes(), 64);
        let p = Probe {
            hm: u32::MAX,
            tag: 3,
            class: C,
        };
        ix.insert(p, addr(1), 0, 0).expect("insert");
        assert_eq!(all_slots(&ix), vec![(0, Slot::new(addr(1), 3, C, 0, 0))]);
        let mut primary = [u64::MAX; PAGE_WORDS];
        let mut overflow = Vec::new();
        ix.export_page(0, &mut primary, &mut overflow);
        assert_eq!(word_slot(primary[0]), Slot::new(addr(1), 3, C, 0, 0));
    }

    // -----------------------------------------------------------------------
    // Acceptance 1
    // -----------------------------------------------------------------------

    #[test]
    fn insert_find_replace_remove() {
        let nb = 10;
        let mut ix = Index::new(nb);
        let p = probe(nb, 4, 0x1234, C);
        assert!(ix.candidates(p).is_empty());

        ix.insert(p, addr(1), 2, 1).expect("insert");
        assert_eq!(cands(&ix, p), vec![Slot::new(addr(1), 0x1234, C, 1, 2)]);
        // Any hm of the same bucket finds it; the neighbouring buckets do not.
        let same_bucket = Probe { hm: p.hm + 1, ..p };
        assert_eq!(cands(&ix, same_bucket), cands(&ix, p));
        assert!(cands(&ix, probe(nb, 5, 0x1234, C)).is_empty());
        assert!(cands(&ix, probe(nb, 3, 0x1234, C)).is_empty());

        ix.insert(p, addr(2), 0, 0).expect("insert");
        assert_eq!(ix.used_slots(), 2);

        // Replace keeps tag, class and freq; changes address and span.
        assert!(ix.replace(p, addr(1), addr(3), 3));
        assert_eq!(
            cands(&ix, p),
            vec![
                Slot::new(addr(3), 0x1234, C, 1, 3),
                Slot::new(addr(2), 0x1234, C, 0, 0)
            ]
        );
        assert_eq!(ix.used_slots(), 2);
        assert!(!ix.replace(p, addr(1), addr(4), 0), "old address is gone");
        assert!(!ix.replace(Probe { tag: 0x1235, ..p }, addr(2), addr(5), 0));
        assert!(!ix.replace(Probe { class: D, ..p }, addr(2), addr(5), 0));
        assert!(!ix.replace(probe(nb, 5, 0x1234, C), addr(2), addr(5), 0));
        assert_eq!(cands(&ix, p)[1], Slot::new(addr(2), 0x1234, C, 0, 0));

        // Remove empties exactly the slot with that address.
        assert!(!ix.remove(Probe { class: D, ..p }, addr(3)));
        assert!(!ix.remove(Probe { tag: 0x1235, ..p }, addr(3)));
        assert!(ix.remove(p, addr(3)));
        assert_eq!(cands(&ix, p), vec![Slot::new(addr(2), 0x1234, C, 0, 0)]);
        assert!(!ix.remove(p, addr(3)));
        assert_eq!(ix.used_slots(), 1);
        assert!(ix.remove(p, addr(2)));
        assert!(ix.candidates(p).is_empty());
        assert_eq!(ix.used_slots(), 0);
        check_structure(&ix);
    }

    #[test]
    fn bump_freq_saturates_and_set_freq_sets() {
        let nb = 10;
        let mut ix = Index::new(nb);
        let p = probe(nb, 9, 7, D);
        ix.insert(p, addr(1), 1, 0).expect("insert");
        ix.insert(p, addr(2), 1, 0).expect("insert");
        let freq = |ix: &Index, n: usize| cands(ix, p)[n].freq();
        for expected in [1, 2, 3, 3, 3] {
            ix.bump_freq(p, addr(1));
            assert_eq!(freq(&ix, 0), expected);
            assert_eq!(freq(&ix, 1), 0, "other slot untouched");
        }
        assert_eq!(cands(&ix, p)[0], Slot::new(addr(1), 7, D, 3, 1));
        ix.bump_freq(Probe { class: C, ..p }, addr(2));
        ix.bump_freq(Probe { tag: 8, ..p }, addr(2));
        ix.bump_freq(p, addr(3));
        assert_eq!(freq(&ix, 1), 0);

        ix.set_freq(p, addr(1), 0);
        assert_eq!(freq(&ix, 0), 0);
        ix.set_freq(p, addr(2), 2);
        assert_eq!(freq(&ix, 1), 2);
        ix.set_freq(Probe { class: C, ..p }, addr(1), 3);
        ix.set_freq(p, addr(9), 3);
        assert_eq!(freq(&ix, 0), 0);
        assert_eq!(cands(&ix, p)[1], Slot::new(addr(2), 7, D, 2, 1));
        check_structure(&ix);
    }

    // -----------------------------------------------------------------------
    // Acceptance 2
    // -----------------------------------------------------------------------

    #[test]
    fn eighth_key_of_a_bucket_goes_to_overflow() {
        let nb = 10;
        let b = 7;
        let mut ix = Index::new(nb);
        let slot = |i: u32| Slot::new(addr(i), i as u16, C, 0, 0);
        for i in 0..7 {
            ix.insert(probe(nb, b, i as u16, C), addr(i), 0, 0)
                .expect("insert");
        }
        assert_eq!(ix.overflow_buckets(), 0);
        assert_eq!(ix.primary[b as usize].next, NO_NEXT);
        let first_seven: [Slot; 7] = core::array::from_fn(|i| slot(i as u32));
        assert_eq!(ix.primary[b as usize].slots, first_seven);

        ix.insert(probe(nb, b, 7, C), addr(7), 0, 0)
            .expect("insert");
        assert_eq!(ix.overflow_buckets(), 1);
        let o = ovf_of(&ix, b, 0);
        assert_eq!(ix.ovf(o).slots[0], slot(7));
        assert_eq!(ix.ovf(o).next, NO_NEXT);
        assert_eq!(ix.primary[b as usize].slots, first_seven);
        for i in 0..8 {
            assert_eq!(
                cands(&ix, probe(nb, b, i as u16, C)),
                vec![slot(i)],
                "key {i}"
            );
        }
        assert_eq!(ix.used_slots(), 8);
        assert!(all_slots(&ix).iter().all(|&(pb, _)| pb == b));
        check_structure(&ix);
    }

    // -----------------------------------------------------------------------
    // Acceptance 3
    // -----------------------------------------------------------------------

    #[test]
    fn emptied_overflow_bucket_is_unlinked_zeroed_and_reused() {
        let nb = 10;
        let mut ix = Index::new(nb);
        for i in 0..8 {
            ix.insert(probe(nb, 2, 1, C), addr(i), 1, 1)
                .expect("insert");
        }
        let o = ovf_of(&ix, 2, 0);
        let memory = ix.memory_bytes();
        assert!(ix.remove(probe(nb, 2, 1, C), addr(7)));
        assert_eq!(ix.primary[2].next, NO_NEXT, "unlinked from its chain");
        assert_eq!(ix.overflow_buckets(), 0);
        assert_eq!(ix.free, vec![o]);
        let freed = *ix.ovf(o);
        assert_eq!(
            freed.words(),
            [0u64; 8],
            "all 64 bytes zero, word 7 included"
        );
        assert_eq!((freed.next, freed.reserved), (0, 0));
        assert!(freed.is_zero());
        assert_eq!(ix.memory_bytes(), memory, "pages are kept");
        check_structure(&ix);

        // The next overflow, in another chain, reuses it.
        for i in 10..18 {
            ix.insert(probe(nb, 5, 2, D), addr(i), 0, 0)
                .expect("insert");
        }
        assert_eq!(ovf_of(&ix, 5, 0), o);
        assert!(ix.free.is_empty());
        assert_eq!(ix.overflow_buckets(), 1);
        assert_eq!(ix.ovf(o).slots[0], Slot::new(addr(17), 2, D, 0, 0));
        check_structure(&ix);
    }

    #[test]
    fn emptied_middle_overflow_bucket_is_unlinked() {
        let nb = 10;
        let mut ix = Index::new(nb);
        let p = probe(nb, 2, 1, C);
        for i in 0..15 {
            ix.insert(p, addr(i), 0, 0).expect("insert");
        }
        let o1 = ovf_of(&ix, 2, 0);
        let o2 = ovf_of(&ix, 2, 1);
        for i in 7..14 {
            assert!(ix.remove(p, addr(i)));
        }
        assert_eq!(
            ix.primary[2].next,
            o2 + 1,
            "primary now links to the last bucket"
        );
        assert_eq!(ix.free, vec![o1]);
        assert!(ix.ovf(o1).is_zero());
        let left: Vec<Addr> = cands(&ix, p).iter().map(|s| s.addr()).collect();
        let expected: Vec<Addr> = (0..7).chain([14]).map(addr).collect();
        assert_eq!(left, expected);
        check_structure(&ix);
    }

    #[test]
    fn bucket_words_cover_all_64_bytes() {
        assert_eq!(Bucket::ZERO.words(), [0u64; 8]);
        assert!(Bucket::ZERO.is_zero());
        let s = Slot::new(addr(3), 0x4242, D, 1, 2);
        for i in 0..7 {
            let mut bk = Bucket::ZERO;
            bk.slots[i] = s;
            let mut expected = [0u64; 8];
            expected[i] = slot_word(s);
            assert_eq!(bk.words(), expected);
            assert!(!bk.is_zero());
        }
        let mut bk = Bucket::ZERO;
        bk.next = 5;
        assert_eq!(bk.words(), [0, 0, 0, 0, 0, 0, 0, 5]);
        assert!(!bk.is_zero());
        let mut bk = Bucket::ZERO;
        bk.reserved = 1;
        assert_eq!(bk.words(), [0, 0, 0, 0, 0, 0, 0, 1 << 32]);
        assert!(!bk.is_zero(), "the high half of word 7 counts");
    }

    #[test]
    fn hole_in_an_overflow_bucket_is_refilled_in_place() {
        let nb = 10;
        let mut ix = Index::new(nb);
        let p = probe(nb, 6, 3, C);
        for i in 0..10 {
            ix.insert(p, addr(i), 0, 0).expect("insert");
        }
        // Slot 7 is the first slot of the overflow bucket.
        let o = ovf_of(&ix, 6, 0);
        assert_eq!(ix.ovf(o).slots[0].addr(), addr(7));
        assert!(ix.remove(p, addr(7)));
        ix.insert(p, addr(10), 0, 0).expect("insert");
        assert_eq!(ix.ovf(o).slots[0].addr(), addr(10));
        let order: Vec<Addr> = cands(&ix, p).iter().map(|s| s.addr()).collect();
        let expected: Vec<Addr> = (0..7).chain([10, 8, 9]).map(addr).collect();
        assert_eq!(order, expected);
        assert_eq!(ix.overflow_buckets(), 1);
        check_structure(&ix);
    }

    #[test]
    fn import_stops_at_the_overflow_bucket_limit() {
        let nb = 70;
        let good = |n: u32| slot_word(Slot::new(addr(n), (n % 5) as u16, C, 0, 0));
        let mut primary = [0u64; PAGE_WORDS];
        let mut overflow = Vec::new();
        // Bucket 0: a full primary bucket and 7 * 3 + 1 overflow slots.
        for (w, n) in primary[..7].iter_mut().zip(0..) {
            *w = good(n);
        }
        primary[7] = 7 * 3 + 1;
        overflow.extend((100..122).map(good));
        // Bucket 1: one primary slot and two overflow slots.
        primary[8] = good(200);
        primary[15] = 2;
        overflow.extend([good(201), good(202)]);

        let mut ix = Index::new(nb);
        ix.ovf_limit = 3;
        ix.import_page(0, &primary, &overflow);
        let expected: Vec<(u32, Slot)> = (0..7)
            .chain(100..121)
            .map(|n| (0, word_slot(good(n))))
            .chain([(1, word_slot(good(200)))])
            .collect();
        assert_eq!(all_slots(&ix), expected, "slots past the limit are dropped");
        assert_eq!(ix.overflow_buckets(), 3);
        assert_eq!(ix.ovf_next, 3);
        check_structure(&ix);

        // Free the third overflow bucket of chain 0 (slots 114..121): at the
        // limit, only that freed bucket can be handed out again.
        for n in 114..121 {
            assert!(ix.remove(probe(nb, 0, (n % 5) as u16, C), addr(n)));
        }
        assert_eq!(ix.free.len(), 1);
        // Page 1 (buckets 64..69) gets the same words: chain 64 keeps its
        // primary slots and one overflow bucket, chain 65 its primary slot.
        ix.import_page(1, &primary, &overflow);
        let chain64: Vec<Slot> = (0..7).chain(100..107).map(|n| word_slot(good(n))).collect();
        assert_eq!(chain_slots(&ix, 64), chain64);
        assert_eq!(chain_slots(&ix, 65), vec![word_slot(good(200))]);
        assert_eq!(chain_slots(&ix, 0).len(), 7 + 14);
        assert_eq!(ix.overflow_buckets(), 3);
        assert!(ix.free.is_empty());
        check_structure(&ix);
    }

    #[test]
    fn insert_past_the_overflow_bucket_limit_returns_index_full() {
        let nb = 10;
        let p = probe(nb, 0, 0, C);
        let mut ix = Index::new(nb);
        ix.ovf_limit = 1;
        for i in 0..14 {
            assert_eq!(ix.insert(p, addr(i), 0, 0), Ok(()), "insert {i}");
        }
        let before = all_slots(&ix);
        let words_before: Vec<[u64; 8]> = (0..nb)
            .map(|b| ix.primary[b as usize].words())
            .chain([ix.ovf(0).words()])
            .collect();
        let memory = ix.memory_bytes();

        // The 15th needs a second overflow bucket: refused, nothing changed.
        assert_eq!(ix.insert(p, addr(14), 0, 0), Err(IndexFull));
        assert_eq!(all_slots(&ix), before);
        assert_eq!(ix.used_slots(), 14);
        assert_eq!(ix.overflow_buckets(), 1);
        assert_eq!(ix.memory_bytes(), memory);
        let words_after: Vec<[u64; 8]> = (0..nb)
            .map(|b| ix.primary[b as usize].words())
            .chain([ix.ovf(0).words()])
            .collect();
        assert_eq!(words_after, words_before);
        assert!(!cands(&ix, p).iter().any(|s| s.addr() == addr(14)));
        check_structure(&ix);
        // Another chain that still has room is not affected.
        assert_eq!(ix.insert(probe(nb, 1, 0, C), addr(20), 0, 0), Ok(()));

        // After a remove the hole takes the next insert.
        assert!(ix.remove(p, addr(3)));
        assert_eq!(ix.insert(p, addr(14), 0, 0), Ok(()));
        assert_eq!(ix.insert(p, addr(15), 0, 0), Err(IndexFull));
        // Emptying the overflow bucket frees it for any chain.
        for i in 7..14 {
            assert!(ix.remove(p, addr(i)));
        }
        assert_eq!(ix.overflow_buckets(), 0);
        for i in 30..38 {
            assert_eq!(ix.insert(probe(nb, 5, 1, D), addr(i), 0, 0), Ok(()));
        }
        assert_eq!(ix.insert(probe(nb, 5, 1, D), addr(40), 0, 0), Ok(()));
        assert_eq!(ix.overflow_buckets(), 1);
        assert_eq!(ix.used_slots(), 7 + 1 + 9);
        check_structure(&ix);
    }

    #[test]
    fn live_chain_meta_words_hold_only_the_link() {
        let nb = 10;
        let p = probe(nb, 4, 0, C);
        let mut ix = Index::new(nb);
        for i in 0..30 {
            ix.insert(p, addr(i), 0, 0).expect("insert");
        }
        // Import builds chains the other way.
        let mut primary = [0u64; PAGE_WORDS];
        let mut overflow = Vec::new();
        ix.export_page(0, &mut primary, &mut overflow);
        let mut copy = Index::new(nb);
        copy.import_page(0, &primary, &overflow);
        for index in [&ix, &copy] {
            let mut id = Some(BucketId::Primary(4));
            let mut buckets = 0;
            while let Some(cur) = id {
                let bk = index.get(cur);
                assert_eq!(bk.words()[META_WORD], u64::from(bk.next), "{cur:?}");
                assert_eq!(bk.reserved, 0);
                id = next_id(bk);
                buckets += 1;
            }
            assert_eq!(buckets, 5, "primary and four overflow buckets");
            check_structure(index);
        }
    }

    #[test]
    fn long_chain_candidates_keep_traversal_order() {
        let nb = 10;
        let p = probe(nb, 8, 0x0101, D);
        let mut ix = Index::new(nb);
        for i in 0..35 {
            ix.insert(p, addr(i), 0, 0).expect("insert");
        }
        assert_eq!(ix.overflow_buckets(), 4);
        let order: Vec<Addr> = cands(&ix, p).iter().map(|s| s.addr()).collect();
        let expected: Vec<Addr> = (0..35).map(addr).collect();
        assert_eq!(order, expected, "tail is 28..34 in order");
    }

    // -----------------------------------------------------------------------
    // Acceptance 4 and 5
    // -----------------------------------------------------------------------

    #[test]
    fn two_same_tag_slots_come_back_in_order() {
        let nb = 10;
        let mut ix = Index::new(nb);
        ix.insert(probe(nb, 1, 9, C), addr(1), 0, 0)
            .expect("insert");
        ix.insert(probe(nb, 1, 8, C), addr(2), 0, 0)
            .expect("insert");
        ix.insert(probe(nb, 1, 9, C), addr(3), 1, 2)
            .expect("insert");
        assert_eq!(
            cands(&ix, probe(nb, 1, 9, C)),
            vec![
                Slot::new(addr(1), 9, C, 0, 0),
                Slot::new(addr(3), 9, C, 2, 1)
            ]
        );
    }

    #[test]
    fn nine_same_tag_slots_come_back_in_traversal_order() {
        let nb = 10;
        let b = 3;
        let mut ix = Index::new(nb);
        let p = probe(nb, b, 0x77, C);
        // Nine matching slots interleaved with three that do not match.
        let mut matching = Vec::new();
        for i in 0..12u32 {
            if i % 4 == 1 {
                let other = if i == 5 {
                    probe(nb, b, 0x77, D)
                } else {
                    probe(nb, b, 0x78, C)
                };
                ix.insert(other, addr(100 + i), 0, 0).expect("insert");
            } else {
                ix.insert(p, addr(i), 0, 0).expect("insert");
                matching.push(Slot::new(addr(i), 0x77, C, 0, 0));
            }
        }
        assert_eq!(ix.overflow_buckets(), 1);
        let c = ix.candidates(p);
        assert_eq!(c.len(), 9);
        assert!(!c.is_empty());
        assert_eq!(c.iter().collect::<Vec<_>>(), matching);

        // A hole in the primary bucket is filled first: traversal order, not
        // insertion order.
        assert!(ix.remove(p, addr(2)));
        ix.insert(p, addr(50), 0, 0).expect("insert");
        let pos = matching
            .iter()
            .position(|s| s.addr() == addr(2))
            .expect("present");
        matching[pos] = Slot::new(addr(50), 0x77, C, 0, 0);
        assert_eq!(cands(&ix, p), matching);
        check_structure(&ix);
    }

    #[test]
    fn same_tag_other_class_is_not_a_candidate() {
        let nb = 10;
        let mut ix = Index::new(nb);
        ix.insert(probe(nb, 0, 5, C), addr(1), 0, 0)
            .expect("insert");
        ix.insert(probe(nb, 0, 5, D), addr(2), 0, 0)
            .expect("insert");
        ix.insert(probe(nb, 0, 6, C), addr(3), 0, 0)
            .expect("insert");
        ix.insert(probe(nb, 1, 5, C), addr(4), 0, 0)
            .expect("insert");
        assert_eq!(
            cands(&ix, probe(nb, 0, 5, C)),
            vec![Slot::new(addr(1), 5, C, 0, 0)]
        );
        assert_eq!(
            cands(&ix, probe(nb, 0, 5, D)),
            vec![Slot::new(addr(2), 5, D, 0, 0)]
        );

        // Same in an overflow bucket.
        for i in 10..16 {
            ix.insert(probe(nb, 0, 5, D), addr(i), 0, 0)
                .expect("insert");
        }
        ix.insert(probe(nb, 0, 5, C), addr(20), 0, 0)
            .expect("insert");
        assert_eq!(ix.overflow_buckets(), 1);
        assert_eq!(
            cands(&ix, probe(nb, 0, 5, C)),
            vec![
                Slot::new(addr(1), 5, C, 0, 0),
                Slot::new(addr(20), 5, C, 0, 0)
            ]
        );
        let durable = cands(&ix, probe(nb, 0, 5, D));
        assert_eq!(durable.len(), 7);
        assert!(durable.iter().all(|s| s.class() == D && s.tag() == 5));
    }

    // -----------------------------------------------------------------------
    // Acceptance 6
    // -----------------------------------------------------------------------

    /// Model key: (primary bucket, tag, class code, raw address).
    type Key = (u32, u16, u8, u64);
    /// Model value: (hm the slot was inserted with, freq, span).
    type Model = BTreeMap<Key, (u32, u8, u8)>;

    fn model_slot(k: &Key, v: &(u32, u8, u8)) -> Slot {
        let class = Class::from_code(k.2).expect("class code");
        let a = Addr::from_raw(k.3).expect("addr");
        assert!(!a.is_none());
        Slot::new(a, k.1, class, v.1, v.2)
    }

    fn compare_with_model(ix: &Index, model: &Model) {
        let mut seen = BTreeMap::new();
        ix.for_each_slot(|b, s| {
            let key = (b, s.tag(), s.class().code(), s.addr().raw());
            assert!(
                seen.insert(key, (s.freq(), s.span())).is_none(),
                "duplicate {key:?}"
            );
        });
        let expected: BTreeMap<Key, (u8, u8)> =
            model.iter().map(|(k, v)| (*k, (v.1, v.2))).collect();
        assert_eq!(seen, expected);
        assert_eq!(ix.used_slots(), model.len() as u64);
        check_structure(ix);
    }

    /// Full contents of chain `b` (every tag and class, with freq and span)
    /// against the model's entries for bucket `b`, and no empty overflow
    /// bucket in the chain.
    fn compare_bucket_with_model(ix: &Index, model: &Model, b: u32) {
        let mut got = Vec::new();
        let mut cur = Some(BucketId::Primary(b));
        while let Some(id) = cur {
            let bk = ix.get(id);
            if let BucketId::Overflow(o) = id {
                assert!(!bk.is_empty(), "empty overflow bucket {o} in chain {b}");
            }
            for &s in bk.slots.iter().filter(|s| !s.is_empty()) {
                got.push((
                    (b, s.tag(), s.class().code(), s.addr().raw()),
                    (s.freq(), s.span()),
                ));
            }
            cur = next_id(bk);
        }
        got.sort_unstable();
        let lo: Key = (b, 0, 0, 0);
        let hi: Key = (b, u16::MAX, u8::MAX, u64::MAX);
        let expected: Vec<(Key, (u8, u8))> = model
            .range(lo..=hi)
            .map(|(k, v)| (*k, (v.1, v.2)))
            .collect();
        assert_eq!(got, expected, "chain {b}");
    }

    /// Order model: for each primary bucket, its chain as groups of seven
    /// places (group 0 is the primary bucket). It follows the placement rules
    /// of `docs/architecture.md` section 6.1 on its own: insert takes the
    /// first empty place or appends a group; an overflow group left empty is
    /// dropped. Missing buckets are one empty group.
    type Layout = BTreeMap<u32, Vec<[Slot; SLOTS_PER_BUCKET]>>;

    fn layout_chain(layout: &Layout, b: u32) -> Vec<[Slot; SLOTS_PER_BUCKET]> {
        layout
            .get(&b)
            .cloned()
            .unwrap_or_else(|| vec![[Slot::EMPTY; SLOTS_PER_BUCKET]])
    }

    fn layout_insert(layout: &mut Layout, b: u32, s: Slot) {
        let chain = layout
            .entry(b)
            .or_insert_with(|| vec![[Slot::EMPTY; SLOTS_PER_BUCKET]]);
        for group in chain.iter_mut() {
            if let Some(cell) = group.iter_mut().find(|c| c.is_empty()) {
                *cell = s;
                return;
            }
        }
        let mut group = [Slot::EMPTY; SLOTS_PER_BUCKET];
        group[0] = s;
        chain.push(group);
    }

    fn layout_find(layout: &mut Layout, b: u32, p: Probe, a: Addr) -> Option<&mut Slot> {
        layout
            .get_mut(&b)?
            .iter_mut()
            .flat_map(|g| g.iter_mut())
            .find(|c| !c.is_empty() && c.tag() == p.tag && c.class() == p.class && c.addr() == a)
    }

    fn layout_drop_empty_groups(layout: &mut Layout, b: u32) {
        if let Some(chain) = layout.get_mut(&b) {
            let mut first = true;
            chain.retain(|g| std::mem::take(&mut first) || g.iter().any(|c| !c.is_empty()));
        }
    }

    fn layout_remove(layout: &mut Layout, b: u32, p: Probe, a: Addr) -> bool {
        match layout_find(layout, b, p, a) {
            Some(cell) => {
                *cell = Slot::EMPTY;
                layout_drop_empty_groups(layout, b);
                true
            }
            None => false,
        }
    }

    fn layout_candidates(layout: &Layout, b: u32, p: Probe) -> Vec<Slot> {
        layout_chain(layout, b)
            .iter()
            .flatten()
            .copied()
            .filter(|c| !c.is_empty() && c.tag() == p.tag && c.class() == p.class)
            .collect()
    }

    /// Chain `b` of the index, bucket by bucket, slot places included.
    fn chain_layout(ix: &Index, b: u32) -> Vec<[Slot; SLOTS_PER_BUCKET]> {
        let mut out = Vec::new();
        let mut cur = Some(BucketId::Primary(b));
        while let Some(id) = cur {
            let bk = ix.get(id);
            out.push(bk.slots);
            cur = next_id(bk);
        }
        out
    }

    fn compare_layout(ix: &Index, layout: &Layout, b: u32) {
        assert_eq!(
            chain_layout(ix, b),
            layout_chain(layout, b),
            "layout of chain {b}"
        );
    }

    /// Criterion 6. Counts index calls, not loop rounds. Two models: the
    /// `BTreeMap` of contents, and an order model of every slot place. After
    /// every call the chain the call addressed is compared in full with both
    /// (contents with freq and span, and the exact place of every slot), and
    /// the slot count with the model's size; `candidates` results are compared
    /// in order. Every 4096 calls, after each `remove_where` and at the end,
    /// the whole index, every chain's layout and the structure are compared.
    /// Every call other than `remove_where` reads or writes only the chain of
    /// its probe's bucket (and the free list, covered by the structure check),
    /// so the per-call check sees every change the call can make.
    #[test]
    fn matches_btreemap_model_over_a_million_ops() {
        const NB: u32 = 37;
        const CALLS: u64 = 1_000_000;
        const CAP: usize = 900;
        let mut ix = Index::new(NB);
        let mut model = Model::new();
        let mut layout = Layout::new();
        let compare_all = |ix: &Index, model: &Model, layout: &Layout| {
            compare_with_model(ix, model);
            for b in 0..NB {
                compare_layout(ix, layout, b);
            }
        };
        let mut rng = Rng(0x5EED);
        let mut next_addr = 0u32;
        let mut removed_by_where = 0u64;
        let mut max_ovf = 0u32;
        let mut calls = 0u64;
        let mut per_kind = [0u64; 7];
        let class_of = |r: u64| if r & 1 == 0 { C } else { D };

        // A random entry of the model, or None when it is empty.
        let pick = |rng: &mut Rng, model: &Model| -> Option<(Key, (u32, u8, u8))> {
            let start: Key = (rng.below(u64::from(NB)) as u32, rng.below(4) as u16, 0, 0);
            model
                .range(start..)
                .next()
                .or_else(|| model.iter().next())
                .map(|(k, v)| (*k, *v))
        };
        let probe_of = |k: &Key, hm: u32| Probe {
            hm,
            tag: k.1,
            class: Class::from_code(k.2).expect("class code"),
        };

        let random_probe = |rng: &mut Rng| -> (u32, Probe) {
            let hm = rng.next() as u32;
            let p = Probe {
                hm,
                tag: rng.below(4) as u16,
                class: class_of(rng.next()),
            };
            (KeyHash(u64::from(hm) << 16).bucket(NB), p)
        };

        while calls < CALLS {
            let op = calls;
            let mut r = rng.below(1000);
            if r < 350 && model.len() >= CAP {
                r = 350; // full: remove instead
            }
            // Every arm makes exactly one index call and returns (kind, bucket
            // of the chain it addressed).
            let (kind, touched) = match r {
                // insert
                0..=349 => {
                    let (b, p) = random_probe(&mut rng);
                    let a = addr(next_addr);
                    next_addr += 1;
                    let span = rng.below(4) as u8;
                    let freq = rng.below(4) as u8;
                    ix.insert(p, a, span, freq).expect("insert");
                    model.insert((b, p.tag, p.class.code(), a.raw()), (p.hm, freq, span));
                    layout_insert(&mut layout, b, Slot::new(a, p.tag, p.class, freq, span));
                    (0, b)
                }
                // remove an existing or a missing slot
                350..=549 => {
                    if rng.below(10) < 7 && !model.is_empty() {
                        let (k, v) = pick(&mut rng, &model).expect("model not empty");
                        let a = Addr::from_raw(k.3).expect("addr");
                        assert!(ix.remove(probe_of(&k, v.0), a), "op {op}");
                        model.remove(&k);
                        assert!(layout_remove(&mut layout, k.0, probe_of(&k, v.0), a));
                        (1, k.0)
                    } else {
                        let (b, p) = random_probe(&mut rng);
                        assert!(!ix.remove(p, addr(next_addr + 1)), "op {op}");
                        (1, b)
                    }
                }
                // replace
                550..=649 if !model.is_empty() => {
                    let (k, v) = pick(&mut rng, &model).expect("model not empty");
                    let old = Addr::from_raw(k.3).expect("addr");
                    if rng.below(8) == 0 {
                        // Wrong class: no match.
                        let other = Probe {
                            class: class_of(u64::from(k.2) + 1),
                            ..probe_of(&k, v.0)
                        };
                        assert!(!ix.replace(other, old, addr(next_addr), 0), "op {op}");
                    } else {
                        let new = addr(next_addr);
                        next_addr += 1;
                        let span = rng.below(4) as u8;
                        assert!(ix.replace(probe_of(&k, v.0), old, new, span), "op {op}");
                        let cell = layout_find(&mut layout, k.0, probe_of(&k, v.0), old)
                            .expect("in layout");
                        *cell = cell.with_addr(new, span);
                        model.remove(&k);
                        model.insert((k.0, k.1, k.2, new.raw()), (v.0, v.1, span));
                    }
                    (2, k.0)
                }
                // bump_freq
                650..=719 if !model.is_empty() => {
                    let (k, v) = pick(&mut rng, &model).expect("model not empty");
                    ix.bump_freq(probe_of(&k, v.0), Addr::from_raw(k.3).expect("addr"));
                    let e = model.get_mut(&k).expect("present");
                    e.1 = (e.1 + 1).min(FREQ_MAX);
                    let a = Addr::from_raw(k.3).expect("addr");
                    let cell =
                        layout_find(&mut layout, k.0, probe_of(&k, v.0), a).expect("in layout");
                    *cell = cell.with_freq(e.1);
                    (3, k.0)
                }
                // set_freq
                720..=779 if !model.is_empty() => {
                    let (k, v) = pick(&mut rng, &model).expect("model not empty");
                    let f = rng.below(4) as u8;
                    ix.set_freq(probe_of(&k, v.0), Addr::from_raw(k.3).expect("addr"), f);
                    model.get_mut(&k).expect("present").1 = f;
                    let a = Addr::from_raw(k.3).expect("addr");
                    let cell =
                        layout_find(&mut layout, k.0, probe_of(&k, v.0), a).expect("in layout");
                    *cell = cell.with_freq(f);
                    (4, k.0)
                }
                // remove_where, about 1 in 4000 calls
                998 if rng.below(4) == 0 => {
                    let variant = rng.below(5);
                    let param = rng.below(3);
                    let chosen = |b: u32, s: Slot| match variant {
                        0 => s.class() == C,
                        1 => u64::from(s.addr().seg().0) % 3 == param,
                        2 => u64::from(b) % 3 == param,
                        3 => s.freq() == FREQ_MAX,
                        _ => false,
                    };
                    let mut seen = Vec::new();
                    let removed = ix.remove_where(|b, s| {
                        seen.push((b, s.tag(), s.class().code(), s.addr().raw()));
                        chosen(b, s)
                    });
                    seen.sort_unstable();
                    let keys: Vec<Key> = model.keys().copied().collect();
                    assert_eq!(seen, keys, "f sees every slot once, op {op}");
                    let before = model.len();
                    model.retain(|k, v| !chosen(k.0, model_slot(k, v)));
                    assert_eq!(removed, (before - model.len()) as u64, "op {op}");
                    removed_by_where += removed;
                    for (&b, chain) in layout.iter_mut() {
                        for cell in chain.iter_mut().flatten() {
                            if !cell.is_empty() && chosen(b, *cell) {
                                *cell = Slot::EMPTY;
                            }
                        }
                    }
                    for b in 0..NB {
                        layout_drop_empty_groups(&mut layout, b);
                    }
                    compare_all(&ix, &model, &layout);
                    (6, 0)
                }
                // candidates: the 780..=997 share, and every round whose
                // own arm did not apply
                _ => {
                    let (b, p) = match pick(&mut rng, &model) {
                        Some((k, v)) if rng.below(4) != 0 => (k.0, probe_of(&k, v.0)),
                        _ => random_probe(&mut rng),
                    };
                    let mut got = cands(&ix, p);
                    assert_eq!(got, layout_candidates(&layout, b, p), "order, op {op}");
                    got.sort_by_key(|s| s.addr().raw());
                    let lo: Key = (b, p.tag, p.class.code(), 0);
                    let hi: Key = (b, p.tag, p.class.code(), u64::MAX);
                    let expected: Vec<Slot> = model
                        .range(lo..=hi)
                        .map(|(k, v)| model_slot(k, v))
                        .collect();
                    assert_eq!(got, expected, "op {op}");
                    (5, b)
                }
            };
            calls += 1;
            per_kind[kind] += 1;
            compare_bucket_with_model(&ix, &model, touched);
            compare_layout(&ix, &layout, touched);
            assert_eq!(ix.used_slots(), model.len() as u64, "op {op}");
            max_ovf = max_ovf.max(ix.overflow_buckets());
            if calls % 4096 == 0 {
                compare_all(&ix, &model, &layout);
            }
        }
        compare_all(&ix, &model, &layout);
        assert_eq!(calls, CALLS);
        assert_eq!(per_kind.iter().sum::<u64>(), CALLS);
        assert!(
            per_kind.iter().all(|&n| n > 0),
            "every operation ran: {per_kind:?}"
        );
        assert!(removed_by_where > 0, "remove_where removed slots");
        assert!(max_ovf > 2 * NB, "chains were long: {max_ovf}");

        // The final state survives an export and import.
        let mut copy = Index::new(NB);
        let mut primary = [0u64; PAGE_WORDS];
        let mut overflow = Vec::new();
        ix.export_page(0, &mut primary, &mut overflow);
        copy.import_page(0, &primary, &overflow);
        compare_with_model(&copy, &model);
    }

    // -----------------------------------------------------------------------
    // Acceptance 7
    // -----------------------------------------------------------------------

    #[test]
    fn memory_per_key_at_max_keys_is_at_most_13_bytes() {
        const MAX_KEYS: u32 = 1_000_000;
        let nb = MAX_KEYS.div_ceil(SLOTS_PER_BUCKET as u32);
        let mut ix = Index::new(nb);
        let mut rng = Rng(42);
        for n in 0..MAX_KEYS {
            let h = KeyHash(rng.next());
            let class = if h.0 >> 63 == 0 { C } else { D };
            let p = Probe {
                hm: h.hm(),
                tag: h.tag(),
                class,
            };
            ix.insert(p, addr(n), 0, 0).expect("insert");
        }
        assert_eq!(ix.used_slots(), u64::from(MAX_KEYS));
        let per_key = ix.memory_bytes() as f64 / ix.used_slots() as f64;
        assert!(per_key <= 13.0, "{per_key} bytes per key");
        // About 40% of the primary buckets have an overflow bucket
        // (`docs/formats.md` section 5), and every page is counted.
        let share = f64::from(ix.overflow_buckets()) / f64::from(nb);
        assert!((0.35..0.45).contains(&share), "overflow share {share}");
        let pages = u64::from(ix.overflow_buckets()).div_ceil(64);
        assert_eq!(ix.memory_bytes(), (u64::from(nb) + pages * 64) * 64);
    }

    #[test]
    fn memory_bytes_counts_primary_and_overflow_pages() {
        let nb = 150;
        let mut ix = Index::new(nb);
        assert_eq!(ix.memory_bytes(), 150 * 64);
        assert_eq!(ix.overflow_buckets(), 0);
        for i in 0..8 {
            ix.insert(probe(nb, 0, 0, C), addr(i), 0, 0)
                .expect("insert");
        }
        assert_eq!(ix.memory_bytes(), (150 + 64) * 64);
        assert_eq!(ix.overflow_buckets(), 1);
        // 63 more overflow buckets fill the first page.
        for i in 8..8 + 7 + 63 * 7 {
            ix.insert(probe(nb, 1, 0, C), addr(i), 0, 0)
                .expect("insert");
        }
        assert_eq!(ix.overflow_buckets(), 64);
        assert_eq!(ix.memory_bytes(), (150 + 64) * 64);
        ix.insert(probe(nb, 2, 0, C), addr(9999), 0, 0)
            .expect("insert");
        assert_eq!(ix.memory_bytes(), (150 + 64) * 64);
        // The 65th needs a second page.
        ix.insert(probe(nb, 1, 0, C), addr(10_000), 0, 0)
            .expect("insert");
        assert_eq!(ix.overflow_buckets(), 65);
        assert_eq!(ix.memory_bytes(), (150 + 128) * 64);
        check_structure(&ix);
    }

    // -----------------------------------------------------------------------
    // Acceptance 8
    // -----------------------------------------------------------------------

    #[test]
    fn remove_where_removes_exactly_the_chosen_slots() {
        let nb = 20;
        let mut ix = Index::new(nb);
        let mut n = 0u32;
        let mut put = |ix: &mut Index, b: u32, count: u32| {
            for _ in 0..count {
                let class = Class::from_code((n % 2) as u8).expect("class");
                ix.insert(probe(nb, b, (n % 3) as u16, class), addr(n), 0, 0)
                    .expect("insert");
                n += 1;
            }
        };
        put(&mut ix, 4, 17); // primary, a full overflow bucket, a partial one
        put(&mut ix, 9, 3);
        put(&mut ix, 19, 9); // primary and a partial overflow bucket
        assert_eq!(ix.overflow_buckets(), 3);
        let o1 = ovf_of(&ix, 4, 0);
        let o2 = ovf_of(&ix, 4, 1);
        let o19 = ovf_of(&ix, 19, 0);
        let before = all_slots(&ix);
        let b4 = chain_slots(&ix, 4);
        let b9 = chain_slots(&ix, 9);
        let b19 = chain_slots(&ix, 19);

        // Everything in the first overflow bucket of 4, all overflow slots of
        // 19, one primary slot of 4 and one of 9.
        let mut doomed: Vec<Addr> = b4[7..14].iter().map(|s| s.addr()).collect();
        doomed.extend(b19[7..].iter().map(|s| s.addr()));
        doomed.push(b4[3].addr());
        doomed.push(b9[1].addr());

        let mut calls = Vec::new();
        let removed = ix.remove_where(|b, s| {
            calls.push((b, s));
            doomed.contains(&s.addr())
        });
        assert_eq!(removed, doomed.len() as u64);
        assert_eq!(
            calls, before,
            "f sees every slot once, with its primary bucket"
        );
        let expected: Vec<(u32, Slot)> = before
            .iter()
            .copied()
            .filter(|(_, s)| !doomed.contains(&s.addr()))
            .collect();
        assert_eq!(all_slots(&ix), expected);
        assert_eq!(ix.used_slots(), expected.len() as u64);

        assert_eq!(ix.overflow_buckets(), 1);
        assert_eq!(ix.primary[4].next, o2 + 1, "emptied bucket left the chain");
        assert_eq!(ix.ovf(o2).next, NO_NEXT);
        assert_eq!(ix.primary[19].next, NO_NEXT);
        let mut free = ix.free.clone();
        free.sort_unstable();
        let mut expect_free = vec![o1, o19];
        expect_free.sort_unstable();
        assert_eq!(free, expect_free);
        check_structure(&ix);

        // A predicate that keeps everything changes nothing.
        assert_eq!(ix.remove_where(|_, _| false), 0);
        assert_eq!(all_slots(&ix), expected);
        check_structure(&ix);
    }

    #[test]
    fn remove_where_unlinks_consecutive_emptied_buckets() {
        let nb = 4;
        let mut ix = Index::new(nb);
        let p = probe(nb, 1, 0, C);
        for i in 0..7 * 5 {
            ix.insert(p, addr(i), 0, 0).expect("insert");
        }
        let last = ovf_of(&ix, 1, 3);
        // Empty overflow buckets 1, 2 and 3 of the chain, keep the last one.
        let removed = ix.remove_where(|_, s| (7..28).map(addr).any(|a| a == s.addr()));
        assert_eq!(removed, 21);
        assert_eq!(ix.primary[1].next, last + 1);
        assert_eq!(ix.overflow_buckets(), 1);
        let left: Vec<Addr> = cands(&ix, p).iter().map(|s| s.addr()).collect();
        let expected: Vec<Addr> = (0..7).chain(28..35).map(addr).collect();
        assert_eq!(left, expected);
        check_structure(&ix);
        // Then everything.
        assert_eq!(ix.remove_where(|_, _| true), 14);
        assert_eq!(ix.used_slots(), 0);
        assert_eq!(ix.overflow_buckets(), 0);
        assert_eq!(ix.primary[1].next, NO_NEXT);
        check_structure(&ix);
    }

    // -----------------------------------------------------------------------
    // Acceptance 9 and 10
    // -----------------------------------------------------------------------

    const PAGED_NB: u32 = 150;

    /// 150 buckets (three pages, the last one partial). Bucket 3 has three
    /// overflow buckets and holes in its primary bucket and its second overflow
    /// bucket; buckets 63, 64 and 149 sit at page edges.
    fn build_paged() -> Index {
        let nb = PAGED_NB;
        let mut ix = Index::new(nb);
        let mut n = 0u32;
        let mut put = |ix: &mut Index, b: u32, tag: u16, class: Class| {
            ix.insert(
                probe(nb, b, tag, class),
                addr(n),
                (n % 4) as u8,
                (n % 3) as u8,
            )
            .expect("insert");
            n += 1;
        };
        for i in 0..28u32 {
            put(&mut ix, 3, (i % 3) as u16, if i % 2 == 0 { C } else { D });
        }
        for i in 0..10u32 {
            put(&mut ix, 63, (i % 2) as u16, C);
        }
        for _ in 0..8 {
            put(&mut ix, 64, 5, D);
        }
        for i in 0..16u32 {
            put(&mut ix, 149, (i % 4) as u16, C);
        }
        for b in (0..nb).step_by(5) {
            put(&mut ix, b, 7, C);
        }
        let b3 = chain_slots(&ix, 3);
        remove_slot(&mut ix, nb, 3, b3[1]);
        remove_slot(&mut ix, nb, 3, b3[16]);
        let third = ovf_of(&ix, 3, 2);
        assert!(
            !ix.ovf(third).is_empty(),
            "chain of 3 has three overflow buckets"
        );
        ix
    }

    fn export_all(ix: &Index) -> Vec<([u64; PAGE_WORDS], Vec<u64>)> {
        let pages = ix.nbuckets.div_ceil(BUCKETS_PER_PAGE as u32);
        (0..pages)
            .map(|page| {
                let mut primary = [u64::MAX; PAGE_WORDS];
                let mut overflow = Vec::new();
                ix.export_page(page, &mut primary, &mut overflow);
                (primary, overflow)
            })
            .collect()
    }

    fn assert_same_candidates(a: &Index, b: &Index) {
        for bucket in 0..PAGED_NB {
            for tag in 0..8 {
                for class in [C, D] {
                    let p = probe(PAGED_NB, bucket, tag, class);
                    assert_eq!(
                        cands(a, p),
                        cands(b, p),
                        "bucket {bucket} tag {tag} {class:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn export_then_import_restores_every_chain() {
        let ix = build_paged();
        let exported = export_all(&ix);
        assert_eq!(exported.len(), 3);
        let word = |b: usize, w: usize| exported[b / 64].0[(b % 64) * 8 + w];
        let primary_used = |b: usize| (0..7).filter(|&w| word(b, w) != 0).count();

        // Word 7 is the overflow slot count of each chain.
        let expected_counts = [(3usize, 20u64), (63, 3), (64, 1), (149, 9)];
        for b in 0..PAGED_NB as usize {
            let want = expected_counts
                .iter()
                .find(|&&(eb, _)| eb == b)
                .map_or(0, |&(_, c)| c);
            assert_eq!(word(b, 7), want, "word 7 of bucket {b}");
            let total = chain_slots(&ix, b as u32).len() as u64;
            assert_eq!(primary_used(b) as u64 + want, total, "bucket {b}");
        }
        // Primary words are the slots as they lie, holes included.
        for (i, s) in ix.primary[3].slots.iter().enumerate() {
            assert_eq!(word(3, i), slot_word(*s));
        }
        assert_eq!(word(3, 1), 0, "hole kept");
        // Missing buckets of the last page are zero.
        let last = &exported[2].0;
        assert!(last[(150 - 128) * 8..].iter().all(|&w| w == 0));
        // Overflow slots: by bucket, then chain order.
        let ovf_words = |b: u32| -> Vec<u64> {
            chain_slots(&ix, b)
                .into_iter()
                .skip(primary_used(b as usize))
                .map(slot_word)
                .collect()
        };
        let mut page0 = ovf_words(3);
        page0.extend(ovf_words(63));
        assert_eq!(exported[0].1, page0);
        assert_eq!(exported[1].1, ovf_words(64));
        assert_eq!(exported[2].1, ovf_words(149));

        // Import in reverse page order into a new index.
        let mut fresh = Index::new(PAGED_NB);
        for (page, (primary, overflow)) in exported.iter().enumerate().rev() {
            fresh.import_page(page as u32, primary, overflow);
        }
        assert_eq!(fresh.used_slots(), ix.used_slots());
        assert_eq!(all_slots(&fresh), all_slots(&ix));
        assert_same_candidates(&fresh, &ix);
        check_structure(&fresh);
        assert!(
            fresh.free.is_empty(),
            "no free bucket left over after import"
        );
        assert_eq!(fresh.overflow_buckets(), 3 + 1 + 1 + 2);
        assert_eq!(fresh.ovf_next, fresh.overflow_buckets());
    }

    #[test]
    fn export_appends_and_pages_past_the_end_are_empty() {
        let ix = build_paged();
        let mut primary = [u64::MAX; PAGE_WORDS];
        let mut overflow = vec![42];
        ix.export_page(2, &mut primary, &mut overflow);
        assert_eq!(overflow[0], 42, "export appends");
        assert_eq!(overflow.len(), 1 + 9);
        ix.export_page(3, &mut primary, &mut overflow);
        assert!(primary.iter().all(|&w| w == 0));
        assert_eq!(overflow.len(), 1 + 9);
        primary = [u64::MAX; PAGE_WORDS];
        ix.export_page(u32::MAX, &mut primary, &mut overflow);
        assert!(primary.iter().all(|&w| w == 0));
        assert_eq!(overflow.len(), 1 + 9);
    }

    #[test]
    fn zeroed_overflow_slot_is_skipped_on_import() {
        let ix = build_paged();
        let mut exported = export_all(&ix);
        // The sixth overflow slot of bucket 3.
        let dropped = word_slot(exported[0].1[5]);
        assert!(!dropped.is_empty());
        exported[0].1[5] = 0;

        let mut fresh = Index::new(PAGED_NB);
        for (page, (primary, overflow)) in exported.iter().enumerate() {
            fresh.import_page(page as u32, primary, overflow);
        }
        let expected: Vec<(u32, Slot)> = all_slots(&ix)
            .into_iter()
            .filter(|&(_, s)| s != dropped)
            .collect();
        assert_eq!(all_slots(&fresh), expected);
        assert_eq!(fresh.used_slots(), ix.used_slots() - 1);
        let p = probe(PAGED_NB, 3, dropped.tag(), dropped.class());
        assert!(!cands(&fresh, p).contains(&dropped));
        assert_eq!(cands(&fresh, p).len() + 1, cands(&ix, p).len());
        // Bucket 63's overflow slots follow bucket 3's in the same list and
        // still reach chain 63.
        assert_eq!(chain_slots(&fresh, 63), chain_slots(&ix, 63));
        check_structure(&fresh);
        assert_eq!(fresh.overflow_buckets(), 3 + 1 + 1 + 2);
    }

    #[test]
    fn import_replaces_chains_of_a_populated_index() {
        let ix = build_paged();
        let exported = export_all(&ix);
        let mut other = Index::new(PAGED_NB);
        let mut rng = Rng(9);
        for n in 0..2000 {
            let b = rng.below(u64::from(PAGED_NB)) as u32;
            other
                .insert(probe(PAGED_NB, b, 1, D), addr(50_000 + n), 0, 0)
                .expect("insert");
        }
        for (page, (primary, overflow)) in exported.iter().enumerate() {
            other.import_page(page as u32, primary, overflow);
        }
        assert_eq!(all_slots(&other), all_slots(&ix));
        assert_eq!(other.used_slots(), ix.used_slots());
        check_structure(&other);
    }

    #[test]
    fn import_page_drops_invalid_words_without_panic() {
        let nb = 70;
        let good = |n: u32| slot_word(Slot::new(addr(n), n as u16, C, 1, 0));
        let mut primary = [0u64; PAGE_WORDS];
        primary[0] = good(1);
        primary[1] = good(2) | (1 << 62);
        primary[2] = (1 << 17) | 1;
        primary[3] = 0x55 << 40;
        primary[4] = good(3);
        primary[7] = u64::MAX; // count far past the overflow list
        primary[8] = good(4);
        let overflow = [good(5), good(6) | (1 << 61), 0, good(7)];

        let mut ix = Index::new(nb);
        ix.import_page(0, &primary, &overflow);
        ix.import_page(1, &primary, &overflow);
        ix.import_page(5, &primary, &overflow);
        ix.import_page(u32::MAX, &primary, &overflow);
        ix.import_page(1, &primary, &[]);
        let got: Vec<(u32, Slot)> = all_slots(&ix);
        let expected: Vec<(u32, Slot)> = [
            (0, 1u32),
            (0, 3),
            (0, 5),
            (0, 7),
            (1, 4),
            (64, 1),
            (64, 3),
            (65, 4),
        ]
        .iter()
        .map(|&(b, n)| (b, word_slot(good(n))))
        .collect();
        assert_eq!(got, expected);
        check_structure(&ix);
    }

    #[test]
    fn single_pass_loc_helpers_work_across_primary_and_overflow() {
        use std::ops::ControlFlow;

        let nb = 8;
        let mut ix = Index::new(nb);
        let p = probe(nb, 3, 0x1234, C);
        let mut locs = Vec::new();
        for i in 0..10u32 {
            let loc = ix
                .insert_returning_loc(p, addr(i), 0, 0)
                .expect("insert_returning_loc");
            locs.push((loc, addr(i)));
        }
        // Walk with for_each_candidate and verify order + locations match.
        let mut seen = Vec::new();
        let _ = ix.for_each_candidate(p, |loc, slot| {
            seen.push((loc, slot.addr()));
            ControlFlow::<()>::Continue(())
        });
        assert_eq!(seen, locs);

        // find_slot finds both primary and overflow slots, and None for absent.
        assert_eq!(ix.find_slot(p, addr(0)).map(|s| s.addr()), Some(addr(0)));
        assert_eq!(ix.find_slot(p, addr(9)).map(|s| s.addr()), Some(addr(9)));
        assert_eq!(ix.find_slot(p, addr(99)), None);

        // bump_freq_at increments and saturates at FREQ_MAX on primary & overflow.
        for &(loc, a) in &[locs[0], locs[9]] {
            for expected in 1..=FREQ_MAX {
                ix.bump_freq_at(loc);
                assert_eq!(ix.find_slot(p, a).expect("slot").freq(), expected);
            }
            ix.bump_freq_at(loc);
            assert_eq!(ix.find_slot(p, a).expect("slot").freq(), FREQ_MAX);
        }

        // replace_at_with_freq updates matching slot and rejects wrong old addr.
        let (ovf_loc, ovf_old) = locs[9];
        assert!(!ix.replace_at_with_freq(p, ovf_loc, addr(0), addr(77), 1, 2));
        assert!(ix.replace_at_with_freq(p, ovf_loc, ovf_old, addr(77), 1, 2));
        let updated = ix.find_slot(p, addr(77)).expect("updated");
        assert_eq!(updated.span(), 1);
        assert_eq!(updated.freq(), 2);
        assert_eq!(ix.find_slot(p, ovf_old), None);
        check_structure(&ix);
    }
}
