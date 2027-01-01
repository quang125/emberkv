//! Percentile recorder for latencies, on a logarithmic scale.
//!
//! Samples are nanoseconds. Each power of two from 1 µs up to 100 s is cut
//! into `SUB_BINS` (128) equal bins, so a bin is at most 1/128 (0.78 %) wide
//! relative to its lower edge; a percentile reads the middle of the bin that
//! holds the wanted sample, which is within 0.4 % of the real value. A sample
//! below 1 µs counts in the first bin. One above 100 s is counted apart as
//! well: a percentile that falls among those samples has no value.

/// Bins per power of two.
const SUB_BINS: usize = 128;
/// `log2(SUB_BINS)`.
const SUB_BITS: u32 = 7;
/// Smallest value with its own bin, in nanoseconds (1 µs).
const MIN_NANOS: u64 = 1_000;
/// Largest value with its own bin, in nanoseconds (100 s).
const MAX_NANOS: u64 = 100_000_000_000;
/// Exponent of the largest power of two at or below `MIN_NANOS` (2^9 = 512).
const MIN_EXP: u32 = MIN_NANOS.ilog2();
/// Exponent of the largest power of two at or below `MAX_NANOS` (2^36).
const MAX_EXP: u32 = MAX_NANOS.ilog2();
/// Bins in all: one run of `SUB_BINS` per exponent from `MIN_EXP` to `MAX_EXP`.
const BINS: usize = (MAX_EXP - MIN_EXP + 1) as usize * SUB_BINS;

/// Counts of samples per bin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Histogram {
    bins: Vec<u64>,
    count: u64,
    /// Samples above `MAX_NANOS`.
    over_max: u64,
}

/// Bin of a sample (clamped into the covered range).
fn bin_of(nanos: u64) -> usize {
    let v = nanos.clamp(MIN_NANOS, MAX_NANOS);
    let exp = v.ilog2();
    // Position inside [2^exp, 2^(exp+1)): the bits below the leading one,
    // scaled to SUB_BINS. `exp >= 9`, so the shift never loses the top bits.
    let sub = ((v - (1u64 << exp)) >> (exp - SUB_BITS)) as usize;
    (exp - MIN_EXP) as usize * SUB_BINS + sub
}

/// Middle of a bin, in nanoseconds.
fn mid_of(bin: usize) -> u64 {
    let exp = MIN_EXP + (bin / SUB_BINS) as u32;
    let sub = (bin % SUB_BINS) as u64;
    let width = 1u64 << (exp - SUB_BITS);
    (1u64 << exp) + sub * width + width / 2
}

impl Histogram {
    /// An empty histogram.
    pub fn new() -> Histogram {
        Histogram {
            bins: vec![0; BINS],
            count: 0,
            over_max: 0,
        }
    }

    /// Adds one sample of `nanos` nanoseconds.
    pub fn record(&mut self, nanos: u64) {
        self.bins[bin_of(nanos)] += 1;
        self.count += 1;
        self.over_max += u64::from(nanos > MAX_NANOS);
    }

    /// Adds every sample of `other`; the result is the histogram of both
    /// sample sets together.
    pub fn merge(&mut self, other: &Histogram) {
        for (mine, theirs) in self.bins.iter_mut().zip(&other.bins) {
            *mine += *theirs;
        }
        self.count += other.count;
        self.over_max += other.over_max;
    }

    /// The value below which `p` percent of the samples lie, for `p` in
    /// `(0, 100]`: the middle of the bin of the `ceil(p / 100 * count)`-th
    /// smallest sample. 0 when there is no sample. A `p` outside the range
    /// is clamped into it.
    pub fn percentile(&self, p: f64) -> u64 {
        if self.count == 0 {
            return 0;
        }
        let p = if p.is_nan() { 100.0 } else { p.min(100.0) };
        let wanted = (p / 100.0 * self.count as f64).ceil();
        let rank = (wanted as u64).clamp(1, self.count);
        let mut seen = 0u64;
        for (bin, n) in self.bins.iter().enumerate() {
            seen += *n;
            if seen >= rank {
                return mid_of(bin);
            }
        }
        // `count` is the sum of the bins, so the loop always returns.
        mid_of(BINS - 1)
    }

    /// Samples above 100 s.
    pub fn over_max(&self) -> u64 {
        self.over_max
    }

    /// [`Histogram::percentile`], or `None` when the wanted sample is above
    /// 100 s and therefore unknown.
    pub fn known_percentile(&self, p: f64) -> Option<u64> {
        let value = self.percentile(p);
        let known = self.count - self.over_max;
        let wanted = (p.min(100.0) / 100.0 * self.count as f64).ceil() as u64;
        (self.over_max == 0 || wanted <= known).then_some(value)
    }

    /// Number of samples recorded.
    pub fn count(&self) -> u64 {
        self.count
    }
}

impl Default for Histogram {
    fn default() -> Self {
        Histogram::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_percentile_above_the_range_is_unknown_and_counted() {
        let mut h = Histogram::new();
        for _ in 0..98 {
            h.record(2_000);
        }
        h.record(MAX_NANOS + 1);
        let mut other = Histogram::new();
        other.record(u64::MAX);
        h.merge(&other);
        assert_eq!(h.over_max(), 2);
        assert!(h.known_percentile(50.0).is_some());
        assert!(h.known_percentile(98.0).is_some());
        assert_eq!(h.known_percentile(99.0), None);
    }

    /// Deterministic generator (splitmix64).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
    }

    /// Samples spread over many orders of magnitude: 1 µs .. 10 s, each
    /// decade equally likely, uniform inside it.
    fn samples(n: usize) -> Vec<u64> {
        let mut rng = Rng(0xE4BE_5EED);
        (0..n)
            .map(|_| {
                let decade = rng.next() % 7; // 10^3 .. 10^9 ns
                let base = 10u64.pow(3 + decade as u32);
                base + rng.next() % (9 * base)
            })
            .collect()
    }

    fn exact(sorted: &[u64], p: f64) -> u64 {
        let rank = ((p / 100.0 * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
        sorted[rank - 1]
    }

    fn within_one_percent(got: u64, want: u64) -> bool {
        (got as f64 - want as f64).abs() <= want as f64 * 0.01
    }

    /// Acceptance 3: 1 000 000 samples over many magnitudes; p50, p99 and
    /// p99.9 are within 1 % of the sorted answer.
    #[test]
    fn percentiles_of_a_million_samples_are_within_one_percent_of_sorting() {
        let data = samples(1_000_000);
        let mut h = Histogram::new();
        for &v in &data {
            h.record(v);
        }
        assert_eq!(h.count(), 1_000_000);
        let mut sorted = data;
        sorted.sort_unstable();
        for p in [50.0, 99.0, 99.9] {
            let (got, want) = (h.percentile(p), exact(&sorted, p));
            assert!(
                within_one_percent(got, want),
                "p{p}: histogram {got} vs sorted {want}"
            );
        }
        // Also the extremes of the range of ranks.
        for p in [0.001, 1.0, 10.0, 90.0, 99.99, 100.0] {
            let (got, want) = (h.percentile(p), exact(&sorted, p));
            assert!(
                within_one_percent(got, want),
                "p{p}: histogram {got} vs sorted {want}"
            );
        }
    }

    /// Acceptance 4: two halves merged equal one histogram of the whole.
    #[test]
    fn merging_two_halves_equals_recording_everything() {
        let data = samples(200_001);
        let (a, b) = data.split_at(data.len() / 2);
        let (mut left, mut right, mut whole) =
            (Histogram::new(), Histogram::new(), Histogram::new());
        a.iter().for_each(|&v| left.record(v));
        b.iter().for_each(|&v| right.record(v));
        data.iter().for_each(|&v| whole.record(v));
        left.merge(&right);
        assert_eq!(left.count(), whole.count());
        for p in [0.01, 1.0, 25.0, 50.0, 75.0, 99.0, 99.9, 99.99, 100.0] {
            assert_eq!(left.percentile(p), whole.percentile(p), "p{p}");
        }
        assert_eq!(left, whole);
        // Merging does not change the other side.
        assert_eq!(right.count(), (data.len() - data.len() / 2) as u64);
        // Merging an empty histogram changes nothing.
        let before = left.clone();
        left.merge(&Histogram::new());
        assert_eq!(left, before);
    }

    #[test]
    fn every_value_in_range_lands_within_one_percent_of_its_bin_middle() {
        let mut v = MIN_NANOS;
        while v <= MAX_NANOS {
            let mid = mid_of(bin_of(v));
            assert!(within_one_percent(mid, v), "{v} -> {mid}");
            // Bins are ordered like values.
            assert!(bin_of(v) <= bin_of(v + v / 50 + 1));
            v += v / 97 + 1;
        }
        assert_eq!(bin_of(MAX_NANOS), bin_of(u64::MAX));
        assert!(bin_of(MAX_NANOS) < BINS);
        assert_eq!(BINS, 28 * 128);
    }

    #[test]
    fn samples_outside_the_range_go_to_the_first_and_last_bin() {
        let mut low = Histogram::new();
        for v in [0, 1, 999] {
            low.record(v);
        }
        let mut one_us = Histogram::new();
        one_us.record(MIN_NANOS);
        assert_eq!(low.percentile(100.0), one_us.percentile(100.0));
        assert!(within_one_percent(low.percentile(50.0), MIN_NANOS));

        let mut high = Histogram::new();
        for v in [MAX_NANOS + 1, u64::MAX] {
            high.record(v);
        }
        assert!(within_one_percent(high.percentile(1.0), MAX_NANOS));
        assert_eq!(high.count(), 2);
    }

    #[test]
    fn small_sets_pick_the_right_rank() {
        let mut h = Histogram::new();
        assert_eq!(
            (h.count(), h.percentile(50.0), h.percentile(100.0)),
            (0, 0, 0)
        );
        for v in [10_000, 20_000, 30_000, 40_000] {
            h.record(v);
        }
        let near = |got: u64, want: u64| within_one_percent(got, want);
        assert!(near(h.percentile(25.0), 10_000));
        assert!(near(h.percentile(25.1), 20_000));
        assert!(near(h.percentile(50.0), 20_000));
        assert!(near(h.percentile(75.0), 30_000));
        assert!(near(h.percentile(100.0), 40_000));
        // Out-of-range and odd arguments do not panic.
        assert!(near(h.percentile(1e-9), 10_000));
        assert!(near(h.percentile(0.0), 10_000));
        assert!(near(h.percentile(1000.0), 40_000));
        assert!(near(h.percentile(f64::NAN), 40_000));
        let mut one = Histogram::default();
        one.record(5_000_000);
        assert!(near(one.percentile(0.1), 5_000_000));
        assert!(near(one.percentile(100.0), 5_000_000));
    }

    #[test]
    fn percentiles_never_decrease() {
        let mut h = Histogram::new();
        samples(5000).iter().for_each(|&v| h.record(v));
        let mut last = 0;
        let mut p = 0.05;
        while p <= 100.0 {
            let v = h.percentile(p);
            assert!(v >= last, "p{p}");
            last = v;
            p += 0.05;
        }
    }
}
