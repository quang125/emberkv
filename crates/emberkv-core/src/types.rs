//! Base types of the core: segment ids, addresses, index slots, streams.
//!
//! Bit layouts follow `docs/formats.md` sections 3 (address), 4 (index slot),
//! 7.2 (stream codes) and 7.3 (TTL classes of the cache streams).

pub use emberkv_hash::{Class, KeyHash};

use crate::consts::{
    BLOCK, FREQ_MAX, MIN_SSD_TTL, OFF_BITS, RAM_SEG_BASE, REC_ALIGN, SEG_HDR, SEG_ID_BITS, SEG_SIZE,
};

// ---------------------------------------------------------------------------
// SegId and Addr
// ---------------------------------------------------------------------------

/// Segment id. Ids from `RAM_SEG_BASE` up name segments that live only in RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SegId(pub u32);

impl SegId {
    /// True when the segment has no place on SSD.
    pub fn is_ram_only(self) -> bool {
        self.0 >= RAM_SEG_BASE
    }
}

/// Width of an address.
const ADDR_BITS: u32 = SEG_ID_BITS + OFF_BITS;
/// Mask of the in-segment position field of an address.
const OFF_MASK: u64 = (1 << OFF_BITS) - 1;
/// Mask of a whole address.
const ADDR_MASK: u64 = (1 << ADDR_BITS) - 1;
/// One past the largest segment id that fits in an address.
const SEG_ID_LIMIT: u32 = 1 << SEG_ID_BITS;
/// Largest record offset in a segment.
const OFF_LAST: u32 = SEG_SIZE - REC_ALIGN;
const _: () = assert!(ADDR_BITS == 40);

/// 40-bit position of a record: `(seg_id << OFF_BITS) | (offset / REC_ALIGN)`.
/// The value 0 means "none"; no record starts at offset 0 because the segment
/// header is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Addr(u64);

impl Addr {
    /// "No address".
    pub const NONE: Addr = Addr(0);

    /// `None` unless `offset` is a multiple of `REC_ALIGN` from `SEG_HDR` to
    /// `SEG_SIZE - REC_ALIGN` and `seg` fits in `SEG_ID_BITS` bits.
    pub fn new(seg: SegId, offset: u32) -> Option<Addr> {
        let offset_ok = offset.is_multiple_of(REC_ALIGN) && (SEG_HDR..=OFF_LAST).contains(&offset);
        if !offset_ok || seg.0 >= SEG_ID_LIMIT {
            return None;
        }
        Some(Addr(
            (u64::from(seg.0) << OFF_BITS) | u64::from(offset / REC_ALIGN),
        ))
    }

    /// Segment part. `SegId(0)` for `NONE`.
    pub fn seg(self) -> SegId {
        // The address has at most ADDR_BITS bits, so the shifted value fits in u32.
        SegId((self.0 >> OFF_BITS) as u32)
    }

    /// Byte offset in the segment. 0 for `NONE`.
    pub fn offset(self) -> u32 {
        // OFF_MASK * REC_ALIGN < SEG_SIZE, so the product fits in u32.
        (self.0 & OFF_MASK) as u32 * REC_ALIGN
    }

    /// True for `NONE`.
    pub fn is_none(self) -> bool {
        self.0 == 0
    }

    /// The 40-bit encoding.
    pub fn raw(self) -> u64 {
        self.0
    }

    /// Decode a 40-bit encoding: `Some(NONE)` for 0, `None` when bits above 40
    /// are set or the offset is below `SEG_HDR`.
    pub fn from_raw(raw: u64) -> Option<Addr> {
        if raw == 0 {
            return Some(Addr::NONE);
        }
        if raw & !ADDR_MASK != 0 {
            return None;
        }
        let addr = Addr(raw);
        Addr::new(addr.seg(), addr.offset())
    }
}

// ---------------------------------------------------------------------------
// Slot
// ---------------------------------------------------------------------------

/// Width of the tag field of a slot.
const TAG_BITS: u32 = u16::BITS;
/// Width of the read counter of a slot.
const FREQ_BITS: u32 = 2;
/// Width of the span field of a slot.
const SPAN_BITS: u32 = 2;
/// Largest span: the field holds "blocks touched minus 1".
const SPAN_MAX: u8 = (1 << SPAN_BITS) - 1;
const TAG_SHIFT: u32 = ADDR_BITS;
const CLASS_SHIFT: u32 = TAG_SHIFT + TAG_BITS;
const FREQ_SHIFT: u32 = CLASS_SHIFT + 1;
const SPAN_SHIFT: u32 = FREQ_SHIFT + FREQ_BITS;
/// First of the reserved bits, which are always 0.
const RESERVED_SHIFT: u32 = SPAN_SHIFT + SPAN_BITS;
const TAG_MASK: u64 = (1 << TAG_BITS) - 1;
const FREQ_MASK: u64 = (1 << FREQ_BITS) - 1;
const SPAN_MASK: u64 = (1 << SPAN_BITS) - 1;
const _: () = assert!(CLASS_SHIFT == 56 && FREQ_SHIFT == 57 && SPAN_SHIFT == 59);
const _: () = assert!(RESERVED_SHIFT == 61);
const _: () = assert!(FREQ_MAX as u64 == FREQ_MASK);

/// One 8-byte index slot (`docs/formats.md` section 4). The value 0 is empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot(u64);

impl Slot {
    /// The empty slot.
    pub const EMPTY: Slot = Slot(0);

    /// Pack a slot. `freq` and `span` must be in `0..=3`; larger values are a
    /// programmer error.
    pub fn new(addr: Addr, tag: u16, class: Class, freq: u8, span: u8) -> Slot {
        debug_assert!(freq <= FREQ_MAX, "slot freq {freq} out of range");
        debug_assert!(span <= SPAN_MAX, "slot span {span} out of range");
        Slot(
            addr.raw()
                | (u64::from(tag) << TAG_SHIFT)
                | (u64::from(class.code()) << CLASS_SHIFT)
                | ((u64::from(freq) & FREQ_MASK) << FREQ_SHIFT)
                | ((u64::from(span) & SPAN_MASK) << SPAN_SHIFT),
        )
    }

    /// Address of the record.
    pub fn addr(self) -> Addr {
        // Every slot is packed from a valid Addr, so the low bits are one.
        Addr(self.0 & ADDR_MASK)
    }

    /// Low 16 bits of the key hash.
    pub fn tag(self) -> u16 {
        ((self.0 >> TAG_SHIFT) & TAG_MASK) as u16
    }

    /// Record group.
    pub fn class(self) -> Class {
        if (self.0 >> CLASS_SHIFT) & 1 == 0 {
            Class::Cache
        } else {
            Class::Durable
        }
    }

    /// Read counter, saturating at `FREQ_MAX`.
    pub fn freq(self) -> u8 {
        ((self.0 >> FREQ_SHIFT) & FREQ_MASK) as u8
    }

    /// 4096-byte blocks the record touches, minus 1.
    pub fn span(self) -> u8 {
        ((self.0 >> SPAN_SHIFT) & SPAN_MASK) as u8
    }

    /// True for the empty slot.
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Same tag, class and freq; new address and span.
    pub fn with_addr(self, addr: Addr, span: u8) -> Slot {
        Slot::new(addr, self.tag(), self.class(), self.freq(), span)
    }

    /// Same address, tag, class and span; new read counter.
    pub fn with_freq(self, freq: u8) -> Slot {
        Slot::new(self.addr(), self.tag(), self.class(), freq, self.span())
    }
}

// ---------------------------------------------------------------------------
// Stream, TTL class, span
// ---------------------------------------------------------------------------

const STREAM_D0: u8 = 0;
const STREAM_D1: u8 = 1;
const STREAM_D2: u8 = 2;
/// Code of `C0`; `Cn` is `STREAM_C_BASE + n`.
const STREAM_C_BASE: u8 = 8;
/// Number of cache streams `C0`..`C7`.
const STREAM_C_COUNT: u8 = 8;
const STREAM_CKPT: u8 = 16;
const STREAM_RAM_NEW: u8 = 32;
const STREAM_RAM_HOT: u8 = 33;

/// Write stream of a segment. Codes in `docs/formats.md` section 7.2.
/// `C(n)` is valid only for `n` in `0..=7`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    D0,
    D1,
    D2,
    C(u8),
    Ckpt,
    RamNew,
    RamHot,
}

impl Stream {
    /// Code of the stream. `C(n)` with `n > 7` is a programmer error.
    pub fn code(self) -> u8 {
        match self {
            Stream::D0 => STREAM_D0,
            Stream::D1 => STREAM_D1,
            Stream::D2 => STREAM_D2,
            Stream::C(n) => {
                debug_assert!(n < STREAM_C_COUNT, "cache stream C{n} out of range");
                // Release builds stay inside the C range rather than alias CKPT.
                STREAM_C_BASE + n % STREAM_C_COUNT
            }
            Stream::Ckpt => STREAM_CKPT,
            Stream::RamNew => STREAM_RAM_NEW,
            Stream::RamHot => STREAM_RAM_HOT,
        }
    }

    /// `None` for a code not in the table.
    pub fn from_code(code: u8) -> Option<Stream> {
        match code {
            STREAM_D0 => Some(Stream::D0),
            STREAM_D1 => Some(Stream::D1),
            STREAM_D2 => Some(Stream::D2),
            STREAM_CKPT => Some(Stream::Ckpt),
            STREAM_RAM_NEW => Some(Stream::RamNew),
            STREAM_RAM_HOT => Some(Stream::RamHot),
            _ => code
                .checked_sub(STREAM_C_BASE)
                .filter(|&n| n < STREAM_C_COUNT)
                .map(Stream::C),
        }
    }
}

/// Lower bound (seconds, inclusive) of the remaining lifetime of classes C0..C6
/// (`docs/formats.md` section 7.3).
const TTL_CLASS_FLOOR_S: [u32; 7] = [
    MIN_SSD_TTL,
    1_800,
    7_200,
    28_800,
    86_400,
    345_600,
    1_382_400,
];
/// Class of records with no expiry: C7.
const TTL_CLASS_NO_EXPIRY: u8 = TTL_CLASS_FLOOR_S.len() as u8;
const _: () = assert!(TTL_CLASS_NO_EXPIRY == STREAM_C_COUNT - 1);

/// TTL class (index of the cache stream C0..C7) of a record whose remaining
/// lifetime is `remaining_s` seconds; `None` as argument means no expiry.
/// Returns `None` when the remaining lifetime is below `MIN_SSD_TTL`.
pub fn ttl_class(remaining_s: Option<u32>) -> Option<u8> {
    let Some(remaining) = remaining_s else {
        return Some(TTL_CLASS_NO_EXPIRY);
    };
    let above = TTL_CLASS_FLOOR_S
        .iter()
        .take_while(|&&floor| floor <= remaining)
        .count();
    // `above` is at most 7; 0 means below MIN_SSD_TTL.
    (above as u8).checked_sub(1)
}

/// Blocks of `BLOCK` bytes touched by a record at `offset` of `total_len`
/// bytes, minus 1: `(offset + total_len - 1) / BLOCK - offset / BLOCK`.
/// Computed in u64, so it cannot overflow.
pub fn span_of(offset: u32, total_len: u32) -> u8 {
    let block = u64::from(BLOCK);
    let start = u64::from(offset);
    let last = (start + u64::from(total_len)).saturating_sub(1).max(start);
    let span = last / block - start / block;
    u8::try_from(span).unwrap_or(u8::MAX)
}

// ---------------------------------------------------------------------------
// Lsn and Time
// ---------------------------------------------------------------------------

/// Log sequence number. Starts at 1; 0 means "none".
pub type Lsn = u64;

/// A point in time: monotonic nanoseconds and Unix wall-clock seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Time {
    pub mono_ns: u64,
    pub wall_s: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consts::{KEY_MAX, REC_HDR, VAL_MAX};

    /// Largest segment id that fits in the 23-bit field.
    const SEG_MAX: u32 = (1 << 23) - 1;

    // Acceptance 1.
    #[test]
    fn addr_roundtrips_at_the_edges() {
        let segs = [0, RAM_SEG_BASE - 1, RAM_SEG_BASE, SEG_MAX];
        let offsets = [SEG_HDR, SEG_HDR + 8, SEG_SIZE / 2, SEG_SIZE - 8];
        for &seg in &segs {
            for &offset in &offsets {
                let addr = Addr::new(SegId(seg), offset).expect("valid address");
                assert!(!addr.is_none());
                assert_eq!(addr.seg(), SegId(seg));
                assert_eq!(addr.offset(), offset);
                assert!(addr.raw() < 1 << 40);
                assert_eq!(addr.raw(), (u64::from(seg) << 17) | u64::from(offset / 8));
                assert_eq!(Addr::from_raw(addr.raw()), Some(addr));
            }
        }
    }

    #[test]
    fn addr_none_is_zero() {
        assert!(Addr::NONE.is_none());
        assert_eq!(Addr::NONE.raw(), 0);
        assert_eq!(Addr::from_raw(0), Some(Addr::NONE));
    }

    #[test]
    fn seg_id_ram_only_starts_at_base() {
        assert!(!SegId(0).is_ram_only());
        assert!(!SegId(RAM_SEG_BASE - 1).is_ram_only());
        assert!(SegId(RAM_SEG_BASE).is_ram_only());
        assert!(SegId(SEG_MAX).is_ram_only());
        let ram = Addr::new(SegId(RAM_SEG_BASE), SEG_HDR).expect("valid address");
        assert!(ram.seg().is_ram_only());
    }

    // Acceptance 2.
    #[test]
    fn addr_new_rejects_bad_offsets() {
        let seg = SegId(5);
        for offset in [65, 67, 71, 100, 1001, SEG_SIZE - 1, SEG_SIZE - 7] {
            assert_eq!(Addr::new(seg, offset), None, "odd offset {offset}");
        }
        for offset in [0, 8, 16, 56, 63] {
            assert_eq!(Addr::new(seg, offset), None, "offset {offset} below 64");
        }
        for offset in [SEG_SIZE, SEG_SIZE + 8, SEG_SIZE * 2, u32::MAX - 7, u32::MAX] {
            assert_eq!(Addr::new(seg, offset), None, "offset {offset} past segment");
        }
    }

    #[test]
    fn addr_new_rejects_seg_past_23_bits() {
        assert_eq!(Addr::new(SegId(SEG_MAX + 1), SEG_HDR), None);
        assert_eq!(Addr::new(SegId(u32::MAX), SEG_HDR), None);
    }

    #[test]
    fn addr_from_raw_rejects_invalid() {
        assert_eq!(Addr::from_raw(1 << 40), None);
        assert_eq!(Addr::from_raw(u64::MAX), None);
        // Offset field 1..=7 is an offset below 64.
        for off_units in 1..8 {
            assert_eq!(Addr::from_raw((3 << 17) | off_units), None);
        }
        // Segment id non-zero with offset field 0 is offset 0.
        assert_eq!(Addr::from_raw(3 << 17), None);
    }

    // Acceptance 3.
    #[test]
    fn slot_roundtrips_every_edge_value() {
        let addrs = [
            Addr::NONE,
            Addr::new(SegId(0), SEG_HDR).expect("valid address"),
            Addr::new(SegId(RAM_SEG_BASE), SEG_SIZE - 8).expect("valid address"),
            Addr::new(SegId(SEG_MAX), SEG_SIZE - 8).expect("valid address"),
        ];
        let tags = [0u16, 1, 0x8000, u16::MAX];
        let classes = [Class::Cache, Class::Durable];
        let small = [0u8, 1, 2, 3];
        for &addr in &addrs {
            for &tag in &tags {
                for &class in &classes {
                    for &freq in &small {
                        for &span in &small {
                            let slot = Slot::new(addr, tag, class, freq, span);
                            assert_eq!(slot.addr(), addr);
                            assert_eq!(slot.tag(), tag);
                            assert_eq!(slot.class(), class);
                            assert_eq!(slot.freq(), freq);
                            assert_eq!(slot.span(), span);
                            assert_eq!(slot.0 >> 61, 0, "reserved bits set in {slot:?}");
                            assert_eq!(slot.0 & ((1 << 40) - 1), addr.raw());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn slot_bit_layout_matches_formats() {
        let addr = Addr::new(SegId(1), SEG_HDR).expect("valid address");
        let slot = Slot::new(addr, 0xABCD, Class::Durable, 2, 3);
        let expected = addr.raw() | (0xABCD << 40) | (1 << 56) | (2 << 57) | (3 << 59);
        assert_eq!(slot.0, expected);
    }

    #[test]
    fn slot_empty_is_zero() {
        assert!(Slot::EMPTY.is_empty());
        assert_eq!(Slot::EMPTY.0, 0);
        assert_eq!(Slot::new(Addr::NONE, 0, Class::Cache, 0, 0), Slot::EMPTY);
        let addr = Addr::new(SegId(0), SEG_HDR).expect("valid address");
        assert!(!Slot::new(addr, 0, Class::Cache, 0, 0).is_empty());
        assert!(!Slot::new(Addr::NONE, 0, Class::Durable, 0, 0).is_empty());
    }

    #[test]
    fn slot_with_addr_and_with_freq_keep_other_fields() {
        let a1 = Addr::new(SegId(7), 4088).expect("valid address");
        let a2 = Addr::new(SegId(RAM_SEG_BASE + 3), SEG_SIZE - 8).expect("valid address");
        let slot = Slot::new(a1, 0x1234, Class::Durable, 1, 3);

        let moved = slot.with_addr(a2, 0);
        assert_eq!(moved.addr(), a2);
        assert_eq!(moved.span(), 0);
        assert_eq!(moved.tag(), 0x1234);
        assert_eq!(moved.class(), Class::Durable);
        assert_eq!(moved.freq(), 1);
        assert_eq!(moved.0 >> 61, 0);

        let hot = moved.with_freq(FREQ_MAX);
        assert_eq!(hot.freq(), FREQ_MAX);
        assert_eq!(hot.addr(), a2);
        assert_eq!(hot.span(), 0);
        assert_eq!(hot.tag(), 0x1234);
        assert_eq!(hot.class(), Class::Durable);
        assert_eq!(hot.with_freq(0).freq(), 0);
        assert_eq!(hot.0 >> 61, 0);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "slot freq 4 out of range")]
    fn slot_new_freq_past_max_is_a_programmer_error() {
        let _ = Slot::new(Addr::NONE, 0, Class::Cache, 4, 0);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "slot span 4 out of range")]
    fn slot_new_span_past_max_is_a_programmer_error() {
        let _ = Slot::new(Addr::NONE, 0, Class::Cache, 0, 4);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "slot freq 4 out of range")]
    fn slot_with_freq_past_max_is_a_programmer_error() {
        let _ = Slot::EMPTY.with_freq(4);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "slot span 4 out of range")]
    fn slot_with_addr_span_past_max_is_a_programmer_error() {
        let _ = Slot::EMPTY.with_addr(Addr::NONE, 4);
    }

    // Acceptance 4.
    #[test]
    fn ttl_class_matches_formats_table() {
        assert_eq!(ttl_class(Some(0)), None);
        assert_eq!(ttl_class(Some(599)), None);
        assert_eq!(ttl_class(Some(600)), Some(0));
        assert_eq!(ttl_class(Some(1799)), Some(0));
        assert_eq!(ttl_class(Some(1800)), Some(1));
        assert_eq!(ttl_class(Some(7199)), Some(1));
        assert_eq!(ttl_class(Some(7200)), Some(2));
        assert_eq!(ttl_class(Some(28_799)), Some(2));
        assert_eq!(ttl_class(Some(28_800)), Some(3));
        assert_eq!(ttl_class(Some(86_399)), Some(3));
        assert_eq!(ttl_class(Some(86_400)), Some(4));
        assert_eq!(ttl_class(Some(345_599)), Some(4));
        assert_eq!(ttl_class(Some(345_600)), Some(5));
        assert_eq!(ttl_class(Some(1_382_399)), Some(5));
        assert_eq!(ttl_class(Some(1_382_400)), Some(6));
        assert_eq!(ttl_class(Some(u32::MAX)), Some(6));
        assert_eq!(ttl_class(None), Some(7));
    }

    // Acceptance 5.
    #[test]
    fn span_of_matches_formats_examples() {
        assert_eq!(span_of(4088, 8488), 3);
        assert_eq!(span_of(64, 40), 0);
        assert_eq!(span_of(4088, 16), 1);
        assert_eq!(span_of(4088, 8), 0);
    }

    #[test]
    fn span_of_largest_record_fits_two_bits() {
        // Largest record: header + longest key + longest value, rounded up to 8.
        let total = (REC_HDR + KEY_MAX as u32 + VAL_MAX as u32).next_multiple_of(REC_ALIGN);
        for offset in (SEG_HDR..=SEG_SIZE - total).step_by(8) {
            assert!(span_of(offset, total) <= 3, "offset {offset}");
        }
        assert_eq!(span_of(SEG_SIZE - 8, 8), 0);
    }

    // Acceptance 6.
    #[test]
    fn stream_codes_match_formats_table() {
        let table = [
            (Stream::D0, 0u8),
            (Stream::D1, 1),
            (Stream::D2, 2),
            (Stream::C(0), 8),
            (Stream::C(1), 9),
            (Stream::C(2), 10),
            (Stream::C(3), 11),
            (Stream::C(4), 12),
            (Stream::C(5), 13),
            (Stream::C(6), 14),
            (Stream::C(7), 15),
            (Stream::Ckpt, 16),
            (Stream::RamNew, 32),
            (Stream::RamHot, 33),
        ];
        for (stream, code) in table {
            assert_eq!(stream.code(), code, "{stream:?}");
            assert_eq!(Stream::from_code(code), Some(stream), "code {code}");
        }
        for code in [3u8, 7, 17, 31, 34, 255] {
            assert_eq!(Stream::from_code(code), None, "code {code}");
        }
        let known: Vec<u8> = table.iter().map(|&(_, code)| code).collect();
        for code in 0..=u8::MAX {
            assert_eq!(
                Stream::from_code(code).is_some(),
                known.contains(&code),
                "code {code}"
            );
        }
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "cache stream C8 out of range")]
    fn stream_c_past_7_is_a_programmer_error() {
        let _ = Stream::C(8).code();
    }

    #[test]
    fn time_is_a_plain_value() {
        let t = Time {
            mono_ns: 5,
            wall_s: 7,
        };
        let u = t;
        assert_eq!(t, u);
        let lsn: Lsn = 1;
        assert_eq!(lsn, 1u64);
    }
}
