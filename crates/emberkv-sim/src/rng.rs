//! Deterministic pseudo-random number generator: the simulator's only source of randomness.
//!
//! The generator is xoshiro256**; its four state words are four consecutive splitmix64
//! outputs starting from the seed (docs/sim.md section 1, docs/stages/stage-1.md T-1.5).

/// Increment of the splitmix64 state (the 64-bit golden ratio).
const SPLITMIX_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;
/// First multiplier of the splitmix64 output mix.
const SPLITMIX_MUL_1: u64 = 0xBF58_476D_1CE4_E5B9;
/// Second multiplier of the splitmix64 output mix.
const SPLITMIX_MUL_2: u64 = 0x94D0_49BB_1331_11EB;
/// Shifts of the three xor-shift steps of the splitmix64 output mix.
const SPLITMIX_SHIFT_1: u32 = 30;
const SPLITMIX_SHIFT_2: u32 = 27;
const SPLITMIX_SHIFT_3: u32 = 31;

/// Number of 64-bit words in the xoshiro256** state.
const STATE_WORDS: usize = 4;
/// Multiplier applied to state word 1 before the output rotation.
const XOSHIRO_PRE_MUL: u64 = 5;
/// Rotation of the scrambled output.
const XOSHIRO_ROT_OUT: u32 = 7;
/// Multiplier applied after the output rotation.
const XOSHIRO_POST_MUL: u64 = 9;
/// Left shift used in the state transition.
const XOSHIRO_SHIFT: u32 = 17;
/// Rotation of state word 3 in the state transition.
const XOSHIRO_ROT_STATE: u32 = 45;

/// Number of bytes produced by one `next_u64` call.
const BYTES_PER_WORD: usize = 8;

/// Advances a splitmix64 state and returns the next output.
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(SPLITMIX_GAMMA);
    let mut z = *state;
    z = (z ^ (z >> SPLITMIX_SHIFT_1)).wrapping_mul(SPLITMIX_MUL_1);
    z = (z ^ (z >> SPLITMIX_SHIFT_2)).wrapping_mul(SPLITMIX_MUL_2);
    z ^ (z >> SPLITMIX_SHIFT_3)
}

/// xoshiro256** generator, seeded with splitmix64.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rng {
    s: [u64; STATE_WORDS],
}

impl Rng {
    /// Creates a generator whose four state words are four consecutive splitmix64
    /// outputs computed from `seed`.
    pub fn new(seed: u64) -> Rng {
        let mut sm = seed;
        let mut s = [0u64; STATE_WORDS];
        for word in &mut s {
            *word = splitmix64(&mut sm);
        }
        Rng { s }
    }

    /// Returns the next 64-bit output and advances the state.
    pub fn next_u64(&mut self) -> u64 {
        let s = &mut self.s;
        let result = s[1]
            .wrapping_mul(XOSHIRO_PRE_MUL)
            .rotate_left(XOSHIRO_ROT_OUT)
            .wrapping_mul(XOSHIRO_POST_MUL);
        let t = s[1] << XOSHIRO_SHIFT;
        s[2] ^= s[0];
        s[3] ^= s[1];
        s[1] ^= s[2];
        s[0] ^= s[3];
        s[2] ^= t;
        s[3] = s[3].rotate_left(XOSHIRO_ROT_STATE);
        result
    }

    /// Returns a value uniformly distributed on `[0, n)`.
    ///
    /// Uses rejection sampling: outputs below `2^64 mod n` are discarded so that every
    /// residue is equally likely.
    ///
    /// # Panics
    ///
    /// Panics if `n == 0` (a programming error).
    pub fn below(&mut self, n: u64) -> u64 {
        assert!(n > 0, "Rng::below(0)");
        // 2^64 mod n, computed without 128-bit arithmetic.
        let threshold = n.wrapping_neg() % n;
        loop {
            let x = self.next_u64();
            if x >= threshold {
                return x % n;
            }
        }
    }

    /// Returns `true` with probability `num / den`. Always `true` when `num >= den`.
    ///
    /// # Panics
    ///
    /// Panics if `den == 0` (a programming error, as for `below(0)`).
    pub fn chance(&mut self, num: u32, den: u32) -> bool {
        self.below(u64::from(den)) < u64::from(num)
    }

    /// Fills `buf` with pseudo-random bytes.
    ///
    /// Each `next_u64` output supplies eight bytes in little-endian order; a final partial
    /// chunk takes the leading bytes of one more output.
    pub fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(BYTES_PER_WORD) {
            let bytes = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }

    /// Returns an independent child generator seeded with this generator's next output.
    pub fn fork(&mut self) -> Rng {
        Rng::new(self.next_u64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first<const N: usize>(rng: &mut Rng) -> [u64; N] {
        let mut out = [0u64; N];
        for v in &mut out {
            *v = rng.next_u64();
        }
        out
    }

    // Acceptance 1: same seed gives the same sequence.
    #[test]
    fn same_seed_same_sequence() {
        for seed in [0u64, 1, 42, 0xDEAD_BEEF, u64::MAX] {
            let mut a = Rng::new(seed);
            let mut b = Rng::new(seed);
            for _ in 0..10_000 {
                assert_eq!(a.next_u64(), b.next_u64());
            }
        }
    }

    // Acceptance 1: different seeds differ within the first four outputs.
    #[test]
    fn different_seeds_differ_in_first_four() {
        let mut seeds: Vec<u64> = (0..64).collect();
        seeds.extend([
            u64::MAX,
            u64::MAX - 1,
            1 << 63,
            0xDEAD_BEEF,
            0x9E37_79B9_7F4A_7C15,
        ]);
        let firsts: Vec<[u64; 4]> = seeds.iter().map(|&s| first(&mut Rng::new(s))).collect();
        for i in 0..seeds.len() {
            for j in (i + 1)..seeds.len() {
                assert_ne!(firsts[i], firsts[j], "seeds {} and {}", seeds[i], seeds[j]);
            }
        }
    }

    // Acceptance 2: fixed vectors for seed 0 (state and outputs) and seed 42.
    #[test]
    fn fixed_vectors() {
        let mut r = Rng::new(0);
        assert_eq!(
            r.s,
            [
                0xE220_A839_7B1D_CDAF,
                0x6E78_9E6A_A1B9_65F4,
                0x06C4_5D18_8009_454F,
                0xF88B_B8A8_724C_81EC,
            ]
        );
        assert_eq!(
            first::<4>(&mut r),
            [
                0x99EC_5F36_CB75_F2B4,
                0xBF6E_1F78_4956_452A,
                0x1A5F_849D_4933_E6E0,
                0x6AA5_94F1_262D_2D2C,
            ]
        );
        assert_eq!(Rng::new(42).next_u64(), 0x1578_0B2E_0C2E_C716);
    }

    // Acceptance 3: below(n) never returns n or more.
    #[test]
    fn below_stays_in_range() {
        let mut r = Rng::new(7);
        for n in [1u64, 2, 3, 1000, 1 << 63] {
            for _ in 0..10_000 {
                assert!(r.below(n) < n, "n = {n}");
            }
        }
    }

    // Acceptance 3 (sanity): small ranges are actually covered.
    #[test]
    fn below_covers_small_range() {
        let mut r = Rng::new(9);
        let mut seen = [false; 3];
        for _ in 0..1000 {
            let v = usize::try_from(r.below(3)).unwrap();
            seen[v] = true;
        }
        assert_eq!(seen, [true; 3]);
    }

    #[test]
    #[should_panic(expected = "Rng::below(0)")]
    fn below_zero_panics() {
        Rng::new(0).below(0);
    }

    // Acceptance 4: forks of equal parents agree, and differ from the parent's stream.
    #[test]
    fn fork_is_deterministic_and_independent() {
        for seed in [0u64, 1, 42, u64::MAX] {
            let mut pa = Rng::new(seed);
            let mut pb = Rng::new(seed);
            let mut ca = pa.fork();
            let mut cb = pb.fork();
            let child_a: [u64; 64] = first(&mut ca);
            let child_b: [u64; 64] = first(&mut cb);
            assert_eq!(child_a, child_b);
            // Parent stream after the fork, and the parent stream from its seed.
            let parent_after: [u64; 64] = first(&mut pa);
            let parent_from_seed: [u64; 64] = first(&mut Rng::new(seed));
            assert_ne!(child_a, parent_after);
            assert_ne!(child_a, parent_from_seed);
        }
    }

    #[test]
    fn chance_extremes() {
        let mut r = Rng::new(3);
        for _ in 0..1000 {
            assert!(!r.chance(0, 7));
            assert!(r.chance(7, 7));
            assert!(r.chance(9, 7));
        }
    }

    #[test]
    fn fill_matches_little_endian_outputs() {
        let mut a = Rng::new(5);
        let mut b = Rng::new(5);
        let mut buf = [0u8; 13];
        a.fill(&mut buf);
        let w0 = b.next_u64().to_le_bytes();
        let w1 = b.next_u64().to_le_bytes();
        assert_eq!(&buf[..8], &w0);
        assert_eq!(&buf[8..], &w1[..5]);
        // Both generators consumed exactly two outputs.
        assert_eq!(a.next_u64(), b.next_u64());
    }
}
