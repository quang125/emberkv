//! Hand-written XXH64 and CRC32C (with hardware dispatch via `emberkv-buf` and
//! a slicing-by-16 fallback); Class, KeyHash, key and value limits.
//!
//! The key and value limits live here (not in `emberkv-core`) because the core,
//! the protocol and the client all need them and this crate depends only on
//! `emberkv-buf` (`docs/architecture.md` section 3).
//!
//! Hash arithmetic below wraps on purpose (`wrapping_*`): XXH64 and CRC32C are
//! defined modulo 2^64 and 2^32.

#![forbid(unsafe_code)]

/// Smallest allowed key length in bytes.
pub const KEY_MIN: usize = 1;
/// Largest allowed key length in bytes.
pub const KEY_MAX: usize = 255;
/// Largest allowed value length in bytes.
pub const VAL_MAX: usize = 8192;

// ---------------------------------------------------------------------------
// XXH64
// ---------------------------------------------------------------------------

const PRIME64_1: u64 = 0x9E37_79B1_85EB_CA87;
const PRIME64_2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const PRIME64_3: u64 = 0x1656_67B1_9E37_79F9;
const PRIME64_4: u64 = 0x85EB_CA77_C2B2_AE63;
const PRIME64_5: u64 = 0x27D4_EB2F_1656_67C5;

/// Bytes in one accumulator lane.
const LANE: usize = 8;
/// Bytes in a half lane (the 4-byte tail step).
const HALF_LANE: usize = 4;
/// Number of accumulator lanes.
const LANES: usize = 4;
/// Bytes consumed per stripe: one lane per accumulator.
const STRIPE: usize = LANE * LANES;

/// Rotation inside one accumulator round.
const ROUND_ROT: u32 = 31;
/// Rotations of the four accumulators when they converge.
const CONVERGE_ROT: [u32; LANES] = [1, 7, 12, 18];
/// Rotation after mixing a full 8-byte tail lane.
const TAIL_LANE_ROT: u32 = 27;
/// Rotation after mixing a 4-byte tail half lane.
const TAIL_HALF_ROT: u32 = 23;
/// Rotation after mixing a single tail byte.
const TAIL_BYTE_ROT: u32 = 11;
/// Right shifts of the final avalanche, in order.
const AVALANCHE_SHIFT: [u32; 3] = [33, 29, 32];

fn xxh_round(acc: u64, input: u64) -> u64 {
    acc.wrapping_add(input.wrapping_mul(PRIME64_2))
        .rotate_left(ROUND_ROT)
        .wrapping_mul(PRIME64_1)
}

fn xxh_merge(hash: u64, acc: u64) -> u64 {
    (hash ^ xxh_round(0, acc))
        .wrapping_mul(PRIME64_1)
        .wrapping_add(PRIME64_4)
}

/// Streaming XXH64 state. Buffers at most one partial stripe on the stack, so
/// hashing `[class_byte] ++ key` needs no allocation.
struct Xxh64 {
    seed: u64,
    acc: [u64; LANES],
    /// Bytes of a partial stripe; only `buf[..buf_len]` is meaningful.
    buf: [u8; STRIPE],
    /// Always less than `STRIPE` between calls.
    buf_len: usize,
    /// Total input length modulo 2^64, as the algorithm defines it.
    total_len: u64,
}

impl Xxh64 {
    fn new(seed: u64) -> Self {
        Xxh64 {
            seed,
            acc: [
                seed.wrapping_add(PRIME64_1).wrapping_add(PRIME64_2),
                seed.wrapping_add(PRIME64_2),
                seed,
                seed.wrapping_sub(PRIME64_1),
            ],
            buf: [0; STRIPE],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn stripe(&mut self, stripe: &[u8; STRIPE]) {
        let (lanes, _) = stripe.as_chunks::<LANE>(); // STRIPE is a multiple of LANE
        for (acc, lane) in self.acc.iter_mut().zip(lanes) {
            *acc = xxh_round(*acc, u64::from_le_bytes(*lane));
        }
    }

    fn update(&mut self, data: &[u8]) {
        // usize -> u64 never truncates on supported targets; the sum is the
        // algorithm's length term, defined modulo 2^64.
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        let mut rest = data;
        if self.buf_len > 0 {
            let room = STRIPE - self.buf_len; // buf_len < STRIPE
            let (head, tail) = rest.split_at(room.min(rest.len()));
            self.buf[self.buf_len..][..head.len()].copy_from_slice(head);
            self.buf_len += head.len(); // head.len() <= room, so this stays <= STRIPE
            rest = tail;
            if self.buf_len < STRIPE {
                return;
            }
            let full = self.buf;
            self.stripe(&full);
            self.buf_len = 0;
        }
        let (stripes, tail) = rest.as_chunks::<STRIPE>();
        for stripe in stripes {
            self.stripe(stripe);
        }
        self.buf[..tail.len()].copy_from_slice(tail);
        self.buf_len = tail.len();
    }

    fn finish(&self) -> u64 {
        let mut hash = if self.total_len >= STRIPE as u64 {
            let converged = self
                .acc
                .iter()
                .zip(CONVERGE_ROT)
                .fold(0u64, |h, (&acc, rot)| h.wrapping_add(acc.rotate_left(rot)));
            self.acc.iter().fold(converged, |h, &acc| xxh_merge(h, acc))
        } else {
            self.seed.wrapping_add(PRIME64_5)
        };
        hash = hash.wrapping_add(self.total_len);

        let (lanes, rest) = self.buf[..self.buf_len].as_chunks::<LANE>();
        for lane in lanes {
            hash ^= xxh_round(0, u64::from_le_bytes(*lane));
            hash = hash
                .rotate_left(TAIL_LANE_ROT)
                .wrapping_mul(PRIME64_1)
                .wrapping_add(PRIME64_4);
        }
        let (halves, bytes) = rest.as_chunks::<HALF_LANE>();
        for half in halves {
            hash ^= u64::from(u32::from_le_bytes(*half)).wrapping_mul(PRIME64_1);
            hash = hash
                .rotate_left(TAIL_HALF_ROT)
                .wrapping_mul(PRIME64_2)
                .wrapping_add(PRIME64_3);
        }
        for &byte in bytes {
            hash ^= u64::from(byte).wrapping_mul(PRIME64_5);
            hash = hash.rotate_left(TAIL_BYTE_ROT).wrapping_mul(PRIME64_1);
        }

        let [s1, s2, s3] = AVALANCHE_SHIFT;
        hash ^= hash >> s1;
        hash = hash.wrapping_mul(PRIME64_2);
        hash ^= hash >> s2;
        hash = hash.wrapping_mul(PRIME64_3);
        hash ^ (hash >> s3)
    }
}

/// Finalize XXH64 over a tail slice (< STRIPE bytes) once `hash` has been
/// seeded with either the converged accumulators or `seed + PRIME64_5` plus
/// `total_len`.
#[inline]
fn xxh64_tail_and_avalanche(mut hash: u64, tail: &[u8]) -> u64 {
    let (lanes, rest) = tail.as_chunks::<LANE>();
    for lane in lanes {
        hash ^= xxh_round(0, u64::from_le_bytes(*lane));
        hash = hash
            .rotate_left(TAIL_LANE_ROT)
            .wrapping_mul(PRIME64_1)
            .wrapping_add(PRIME64_4);
    }
    let (halves, bytes) = rest.as_chunks::<HALF_LANE>();
    for half in halves {
        hash ^= u64::from(u32::from_le_bytes(*half)).wrapping_mul(PRIME64_1);
        hash = hash
            .rotate_left(TAIL_HALF_ROT)
            .wrapping_mul(PRIME64_2)
            .wrapping_add(PRIME64_3);
    }
    for &byte in bytes {
        hash ^= u64::from(byte).wrapping_mul(PRIME64_5);
        hash = hash.rotate_left(TAIL_BYTE_ROT).wrapping_mul(PRIME64_1);
    }

    let [s1, s2, s3] = AVALANCHE_SHIFT;
    hash ^= hash >> s1;
    hash = hash.wrapping_mul(PRIME64_2);
    hash ^= hash >> s2;
    hash = hash.wrapping_mul(PRIME64_3);
    hash ^ (hash >> s3)
}

/// XXH64 of `data` with the given seed.
pub fn xxh64(seed: u64, data: &[u8]) -> u64 {
    if data.len() < STRIPE {
        let hash = seed.wrapping_add(PRIME64_5).wrapping_add(data.len() as u64);
        return xxh64_tail_and_avalanche(hash, data);
    }
    let mut state = Xxh64::new(seed);
    state.update(data);
    state.finish()
}

/// XXH64 of `[class_byte] ++ key` with the given seed, computed without allocating.
#[inline]
pub fn key_hash(seed: u64, class_byte: u8, key: &[u8]) -> u64 {
    let total = key.len() + 1;
    if total < STRIPE {
        let mut buf = [0u8; STRIPE];
        buf[0] = class_byte;
        buf[1..total].copy_from_slice(key);
        let hash = seed.wrapping_add(PRIME64_5).wrapping_add(total as u64);
        return xxh64_tail_and_avalanche(hash, &buf[..total]);
    }
    let mut state = Xxh64::new(seed);
    state.update(std::slice::from_ref(&class_byte));
    state.update(key);
    state.finish()
}

// ---------------------------------------------------------------------------
// CRC32C (Castagnoli)
// ---------------------------------------------------------------------------

/// Castagnoli polynomial 0x1EDC6F41, bit-reflected.
const CRC32C_POLY_REFLECTED: u32 = 0x82F6_3B78;
/// Initial register value; the same value is XORed into the result.
const CRC32C_INIT: u32 = u32::MAX;
/// One table entry per byte value.
const CRC32C_TABLE_LEN: usize = 1 << u8::BITS;
/// Bytes handled by one round of the slicing-by-16 loop; also the number of tables.
const CRC32C_SLICES: usize = 16;
/// Slicing-by-16 lookup tables, built at compile time. Entry `b` of table `k`
/// is the register after byte `b` followed by `k` zero bytes.
static CRC32C_TABLES: [[u32; CRC32C_TABLE_LEN]; CRC32C_SLICES] = crc32c_tables();

const fn crc32c_tables() -> [[u32; CRC32C_TABLE_LEN]; CRC32C_SLICES] {
    let mut tables = [[0u32; CRC32C_TABLE_LEN]; CRC32C_SLICES];
    let mut index = 0;
    while index < CRC32C_TABLE_LEN {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < u8::BITS {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ CRC32C_POLY_REFLECTED
            } else {
                crc >> 1
            };
            bit += 1;
        }
        tables[0][index] = crc;
        index += 1;
    }
    let mut slice = 1;
    while slice < CRC32C_SLICES {
        let mut index = 0;
        while index < CRC32C_TABLE_LEN {
            let prev = tables[slice - 1][index];
            tables[slice][index] = tables[0][(prev & u8::MAX as u32) as usize] ^ (prev >> u8::BITS);
            index += 1;
        }
        slice += 1;
    }
    tables
}

/// CRC32C (Castagnoli) of `data`.
pub fn crc32c(data: &[u8]) -> u32 {
    let mut crc = Crc32c::new();
    crc.update(data);
    crc.finish()
}

/// Incremental CRC32C (Castagnoli). Feeding the input in any split gives the
/// same result as [`crc32c`] over the whole input.
#[derive(Debug, Clone)]
pub struct Crc32c {
    /// Register before the final XOR.
    state: u32,
}

impl Crc32c {
    pub fn new() -> Self {
        Crc32c { state: CRC32C_INIT }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.state = emberkv_buf::crc32c_hardware_update(self.state, data)
            .unwrap_or_else(|| crc32c_software(self.state, data));
    }

    /// CRC of everything fed so far. Does not reset the state.
    pub fn finish(&self) -> u32 {
        self.state ^ CRC32C_INIT
    }
}

fn crc32c_software(mut state: u32, data: &[u8]) -> u32 {
    let t = &CRC32C_TABLES;
    let (rounds, rest) = data.as_chunks::<CRC32C_SLICES>();
    for c in rounds {
        let head = u32::from_le_bytes(*c.first_chunk::<4>().unwrap());
        let [s0, s1, s2, s3] = (state ^ head).to_le_bytes();
        // Fold the twelve bytes independent of the previous register
        // first, shortening the dependency between rounds.
        state = t[11][usize::from(c[4])]
            ^ t[10][usize::from(c[5])]
            ^ t[9][usize::from(c[6])]
            ^ t[8][usize::from(c[7])]
            ^ t[7][usize::from(c[8])]
            ^ t[6][usize::from(c[9])]
            ^ t[5][usize::from(c[10])]
            ^ t[4][usize::from(c[11])]
            ^ t[3][usize::from(c[12])]
            ^ t[2][usize::from(c[13])]
            ^ t[1][usize::from(c[14])]
            ^ t[0][usize::from(c[15])]
            ^ t[15][usize::from(s0)]
            ^ t[14][usize::from(s1)]
            ^ t[13][usize::from(s2)]
            ^ t[12][usize::from(s3)];
    }
    for &byte in rest {
        // `as u8` keeps the low byte of the register on purpose.
        let index = usize::from(state as u8 ^ byte);
        state = t[0][index] ^ (state >> u8::BITS);
    }
    state
}

impl Default for Crc32c {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Class and KeyHash
// ---------------------------------------------------------------------------

/// Record group of a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Class {
    Cache = 0,
    Durable = 1,
}

impl Class {
    const ALL: [Class; 2] = [Class::Cache, Class::Durable];

    /// 0 or 1: the class byte of the key hash, the group bit of an index slot
    /// and of a record, and the class field of the protocol.
    pub fn code(self) -> u8 {
        self as u8
    }

    /// `None` for any code other than 0 and 1.
    pub fn from_code(code: u8) -> Option<Class> {
        Class::ALL.into_iter().find(|class| class.code() == code)
    }
}

/// Width of `tag`, bits 15..0 of the hash (`docs/formats.md` section 2).
const TAG_BITS: u32 = 16;
/// Width of `hm`, bits 47..16 of the hash.
const HM_BITS: u32 = 32;
/// Width of `hs`, bits 63..48 of the hash.
const HS_BITS: u32 = 16;
/// Position of the lowest bit of `hm`.
const HM_SHIFT: u32 = TAG_BITS;
/// Position of the lowest bit of `hs`.
const HS_SHIFT: u32 = TAG_BITS + HM_BITS;
const _: () = assert!(HS_SHIFT + HS_BITS == u64::BITS);

/// The 64-bit key hash. Bit layout in `docs/formats.md` section 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyHash(pub u64);

impl KeyHash {
    /// `(hs * nshards) >> 16`, computed in u64. Less than `nshards` when
    /// `nshards >= 1`; 0 when `nshards == 0`.
    pub fn shard(self, nshards: u16) -> u16 {
        // Both factors are below 2^16, so the product fits; the shifted result
        // is below nshards and therefore fits u16.
        ((u64::from(self.hs()) * u64::from(nshards)) >> HS_BITS) as u16
    }

    /// `(hm * nbuckets) >> 32`, computed in u64. Less than `nbuckets` when
    /// `nbuckets >= 1`; 0 when `nbuckets == 0`. `nbuckets` need not be a power of 2.
    pub fn bucket(self, nbuckets: u32) -> u32 {
        // Both factors are below 2^32, so the product fits; the shifted result
        // is below nbuckets and therefore fits u32.
        ((u64::from(self.hm()) * u64::from(nbuckets)) >> HM_BITS) as u32
    }

    /// Bits 15..0: the tag stored in an index slot.
    pub fn tag(self) -> u16 {
        self.0 as u16
    }

    /// Bits 47..16: selects the bucket.
    pub fn hm(self) -> u32 {
        (self.0 >> HM_SHIFT) as u32
    }

    /// Bits 63..48: selects the shard.
    pub fn hs(self) -> u16 {
        (self.0 >> HS_SHIFT) as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixed seed of the test input generator.
    const GEN_SEED: u64 = 0x5EED_0000_E3BE_0001;
    /// Number of random inputs compared against the reference crates.
    const REF_INPUTS: usize = 10_000;
    /// Largest random input length compared against the reference crates.
    const REF_MAX_LEN: usize = 4096;
    /// Largest `nshards` tried by the range test.
    const NSHARDS_MAX: u16 = 64;
    /// Random hashes tried per `nshards` / `nbuckets` value.
    const HASHES_PER_DIVISOR: usize = 1000;
    /// Random inputs fed in random chunks by the incremental tests.
    const CHUNK_TRIALS: usize = 1000;
    /// Length of the input split at every position.
    const SPLIT_INPUT_LEN: usize = 2 * 768 + 17;

    /// SplitMix64: a tiny deterministic generator for test inputs.
    struct Gen(u64);

    impl Gen {
        const GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;
        const MIX1: u64 = 0xBF58_476D_1CE4_E5B9;
        const MIX2: u64 = 0x94D0_49BB_1331_11EB;

        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(Self::GAMMA);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(Self::MIX1);
            z = (z ^ (z >> 27)).wrapping_mul(Self::MIX2);
            z ^ (z >> 31)
        }

        /// Uniform-ish value in `0..=max`.
        fn upto(&mut self, max: usize) -> usize {
            let span = (max as u64).checked_add(1).expect("span fits u64");
            (self.next() % span) as usize
        }

        fn bytes(&mut self, len: usize) -> Vec<u8> {
            (0..len).map(|_| self.next() as u8).collect()
        }
    }

    fn reference_xxh64(seed: u64, data: &[u8]) -> u64 {
        xxhash_rust::xxh64::xxh64(data, seed)
    }

    // Criterion 1.
    #[test]
    fn crc32c_check_value() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    // Criterion 2.
    #[test]
    fn xxh64_and_crc32c_match_reference_crates() {
        let mut gen = Gen(GEN_SEED);
        for _ in 0..REF_INPUTS {
            let len = gen.upto(REF_MAX_LEN);
            let seed = gen.next();
            let data = gen.bytes(len);
            assert_eq!(
                xxh64(seed, &data),
                reference_xxh64(seed, &data),
                "xxh64 len={len} seed={seed:#x}"
            );
            assert_eq!(crc32c(&data), ::crc32c::crc32c(&data), "crc32c len={len}");
        }
    }

    // Criterion 2: every length 0..=4096 at least once, so each tail path is hit.
    #[test]
    fn xxh64_and_crc32c_match_reference_for_every_length() {
        let mut gen = Gen(GEN_SEED ^ 1);
        let data = gen.bytes(REF_MAX_LEN);
        for len in 0..=REF_MAX_LEN {
            let seed = gen.next();
            let part = &data[..len];
            assert_eq!(xxh64(seed, part), reference_xxh64(seed, part), "len={len}");
            assert_eq!(crc32c(part), ::crc32c::crc32c(part), "len={len}");
        }
    }

    // Criterion 3.
    #[test]
    fn key_hash_equals_xxh64_of_prefixed_key() {
        let mut gen = Gen(GEN_SEED ^ 2);
        for len in KEY_MIN..=KEY_MAX {
            let key = gen.bytes(len);
            let seed = gen.next();
            for class in [Class::Cache, Class::Durable] {
                let c = class.code();
                let mut joined = vec![c];
                joined.extend_from_slice(&key);
                assert_eq!(
                    key_hash(seed, c, &key),
                    xxh64(seed, &joined),
                    "len={len} class={c}"
                );
            }
        }
    }

    // Criterion 3: the streaming state that key_hash relies on gives the
    // one-shot result for any chunking, so the stripe buffer is exercised at
    // every fill level, not only after a single prefix byte.
    #[test]
    fn xxh64_streaming_random_chunks() {
        let mut gen = Gen(GEN_SEED ^ 7);
        for _ in 0..CHUNK_TRIALS {
            let len = gen.upto(REF_MAX_LEN);
            let seed = gen.next();
            let data = gen.bytes(len);
            let mut state = Xxh64::new(seed);
            let mut rest = data.as_slice();
            while !rest.is_empty() {
                let take = gen.upto(rest.len().min(2 * STRIPE));
                let (head, tail) = rest.split_at(take);
                state.update(head);
                rest = tail;
            }
            assert_eq!(state.finish(), reference_xxh64(seed, &data), "len={len}");
        }
    }

    // Criterion 4: random chunkings, including empty chunks.
    #[test]
    fn crc32c_incremental_random_chunks() {
        let mut gen = Gen(GEN_SEED ^ 3);
        for _ in 0..CHUNK_TRIALS {
            let len = gen.upto(REF_MAX_LEN);
            let data = gen.bytes(len);
            let mut crc = Crc32c::new();
            let mut rest = data.as_slice();
            while !rest.is_empty() {
                let take = gen.upto(rest.len());
                let (head, tail) = rest.split_at(take);
                crc.update(head);
                rest = tail;
            }
            assert_eq!(crc.finish(), crc32c(&data), "len={len}");
        }
    }

    // Criterion 4: every split point of one input, and one byte at a time.
    #[test]
    fn crc32c_incremental_every_split_and_bytewise() {
        let data = Gen(GEN_SEED ^ 4).bytes(SPLIT_INPUT_LEN);
        let whole = ::crc32c::crc32c(&data);
        for cut in 0..=data.len() {
            let (a, b) = data.split_at(cut);
            let mut crc = Crc32c::default();
            crc.update(a);
            crc.update(b);
            assert_eq!(crc.finish(), whole, "cut={cut}");
        }
        let mut crc = Crc32c::new();
        for byte in &data {
            crc.update(std::slice::from_ref(byte));
        }
        assert_eq!(crc.finish(), whole);
        assert_eq!(Crc32c::new().finish(), crc32c(b""));
    }

    #[test]
    fn crc32c_unaligned_block_boundaries_and_splits() {
        let data = Gen(GEN_SEED ^ 8).bytes(4096 + 24);
        for offset in 0..16 {
            for boundary in [8usize, 16, 256, 768, 1536, 2304, 4096] {
                for len in boundary.saturating_sub(8usize)..=boundary + 8 {
                    let input = &data[offset..offset + len];
                    let expected = ::crc32c::crc32c(input);
                    assert_eq!(crc32c(input), expected, "offset={offset} len={len}");
                    assert_eq!(
                        crc32c_software(CRC32C_INIT, input) ^ CRC32C_INIT,
                        expected,
                        "software offset={offset} len={len}"
                    );
                    for cut in [0, 1, 7, 8, len / 2, len.saturating_sub(8), len] {
                        let mut crc = Crc32c::new();
                        let (head, tail) = input.split_at(cut.min(len));
                        crc.update(head);
                        crc.update(tail);
                        assert_eq!(
                            crc.finish(),
                            expected,
                            "offset={offset} len={len} cut={cut}"
                        );
                    }
                }
            }
        }
    }

    // Criterion 4: finish does not consume the state.
    #[test]
    fn crc32c_finish_is_repeatable() {
        let mut crc = Crc32c::new();
        crc.update(b"1234");
        let _ = crc.finish();
        crc.update(b"56789");
        assert_eq!(crc.finish(), crc32c(b"123456789"));
    }

    // Criterion 5.
    #[test]
    fn xxh64_fixed_vectors() {
        assert_eq!(xxh64(0, b""), 0xEF46_DB37_51D8_E999);
        assert_eq!(xxh64(0, b"abc"), 0x44BC_2CF5_AD77_0999);
        let hundred: Vec<u8> = (0..100u8).collect();
        assert_eq!(xxh64(1, &hundred), 0x3D19_A3A2_098A_7023);
    }

    // Criterion 6.
    #[test]
    fn key_hash_fixed_vectors() {
        assert_eq!(key_hash(0x1234, 0, b"k1"), 0x4063_8800_237B_57CA);
        assert_eq!(key_hash(0x1234, 1, b"k1"), 0x60CD_9CF8_282E_3A30);
    }

    // Criterion 7.
    #[test]
    fn shard_and_bucket_stay_in_range() {
        let mut gen = Gen(GEN_SEED ^ 5);
        let mut hashes = vec![0, u64::MAX, 0xFFFF_0000_0000_0000, 0x0000_FFFF_FFFF_0000];
        hashes.extend((0..HASHES_PER_DIVISOR).map(|_| gen.next()));
        for nshards in 1..=NSHARDS_MAX {
            for &h in &hashes {
                assert!(KeyHash(h).shard(nshards) < nshards, "h={h:#x} n={nshards}");
            }
        }
        let nbuckets_list = [1, 3, 7, 100, 1000, 12_345, 1_000_003, 0x7FFF_FFFF, u32::MAX];
        for nbuckets in nbuckets_list {
            assert!(nbuckets == 1 || !nbuckets.is_power_of_two());
            for &h in &hashes {
                assert!(
                    KeyHash(h).bucket(nbuckets) < nbuckets,
                    "h={h:#x} n={nbuckets}"
                );
            }
        }
    }

    // Criterion 8.
    #[test]
    fn key_hash_bit_split_fixed_vector() {
        let h = KeyHash(0x4063_8800_237B_57CA);
        assert_eq!(h.hs(), 0x4063);
        assert_eq!(h.hm(), 0x8800_237B);
        assert_eq!(h.tag(), 0x57CA);
        assert_eq!(h.shard(8), 2);
        assert_eq!(h.shard(1), 0);
        assert_eq!(h.bucket(1000), 531);
    }

    // Criterion 8: the three fields cover all 64 bits exactly once.
    #[test]
    fn key_hash_fields_reassemble() {
        let mut gen = Gen(GEN_SEED ^ 6);
        for _ in 0..HASHES_PER_DIVISOR {
            let raw = gen.next();
            let h = KeyHash(raw);
            let back = (u64::from(h.hs()) << HS_SHIFT)
                | (u64::from(h.hm()) << HM_SHIFT)
                | u64::from(h.tag());
            assert_eq!(back, raw);
        }
    }

    // Criterion 9.
    #[test]
    fn class_code_round_trip() {
        for class in [Class::Cache, Class::Durable] {
            assert_eq!(Class::from_code(class.code()), Some(class));
        }
        assert_eq!(Class::Cache.code(), 0);
        assert_eq!(Class::Durable.code(), 1);
        assert_eq!(Class::from_code(0), Some(Class::Cache));
        assert_eq!(Class::from_code(1), Some(Class::Durable));
        assert_eq!(Class::from_code(2), None);
        assert_eq!(Class::from_code(u8::MAX), None);
    }
}
