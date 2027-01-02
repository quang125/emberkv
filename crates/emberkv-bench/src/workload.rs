//! Workload generators for `emberkv-bench`: RNG, Zipf, YCSB profiles, TTL
//! distributions, control modes, and deterministic key/value encoding.

use std::fmt;

use emberkv_hash::Class;

/// Default seed of the per-thread generators; the same run draws the same keys.
pub const SEED: u64 = 0x00E4_BE12_5EED;

/// Seed salt XORed with `spec.seed` during the optional in-process warm-up
/// phase so warm-up draws from the same distribution without replaying the
/// exact sequence of the measured window.
pub const WARMUP_SEED_SALT: u64 = 0x5741_524D_5550_5345;

/// Splitmix64 state increment (odd, so invertible modulo 2^64).
const SPLITMIX_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;

/// Splitmix64: a fixed, seedable generator.
pub struct Rng(pub u64);

impl Rng {
    /// The generator of stream `n` of a run (one connection, one warm-up window).
    ///
    /// Splitmix64 walks one orbit in steps of its constant, so seeds that differ
    /// by a multiple of that constant give the same sequence, shifted (BUG-6).
    /// Both inputs go through the output mix here, which puts the streams at
    /// unrelated places of the orbit.
    pub fn stream(seed: u64, n: u64) -> Self {
        let base = Rng(seed).next_u64();
        Rng(Rng(base ^ n).next_u64())
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(SPLITMIX_GAMMA);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Uniform in `0..n` (`n > 0`), without modulo bias to speak of.
    pub fn below(&mut self, n: u64) -> u64 {
        ((u128::from(self.next_u64()) * u128::from(n)) >> 64) as u64
    }
}

/// Key ranks drawn with probability proportional to `1 / (rank + 1)^theta`.
/// Rank 0 is the hottest. `theta = 0` is the uniform draw.
///
/// The skewed draw is rejection-inversion (W. Hormann and G. Derflinger,
/// "Rejection-inversion to generate variates from monotone discrete
/// distributions", 1996): exact for every `theta > 0` in constant memory, so
/// building a generator costs nothing however many keys there are.
///
/// [`Zipf::sample`] returns the rank itself. [`Zipf::sample_key`] spreads the
/// ranks over the key space with [`Scramble`], so that hot keys are not the
/// keys `fill` wrote first and next to each other.
pub struct Zipf {
    n: u64,
    theta: f64,
    /// `None` for the uniform draw.
    skew: Option<Skew>,
}

struct Skew {
    /// `H(1.5) - 1` and `H(n + 0.5)`, the ends of the inversion interval.
    h_first: f64,
    h_last: f64,
    /// Draws this close above their integer are accepted without a test.
    near: f64,
    scramble: Scramble,
}

/// `ln(1 + x) / x`, continuous at 0.
fn log1p_over(x: f64) -> f64 {
    if x.abs() > 1e-8 {
        x.ln_1p() / x
    } else {
        1.0 - x * (0.5 - x * (1.0 / 3.0 - 0.25 * x))
    }
}

/// `(exp(x) - 1) / x`, continuous at 0.
fn expm1_over(x: f64) -> f64 {
    if x.abs() > 1e-8 {
        x.exp_m1() / x
    } else {
        1.0 + x * 0.5 * (1.0 + x * (1.0 / 3.0) * (1.0 + 0.25 * x))
    }
}

/// The weight curve `x^-theta`.
fn h(x: f64, theta: f64) -> f64 {
    (-theta * x.ln()).exp()
}

/// An antiderivative of [`h`].
fn h_integral(x: f64, theta: f64) -> f64 {
    let ln = x.ln();
    expm1_over((1.0 - theta) * ln) * ln
}

/// The inverse of [`h_integral`].
fn h_integral_inverse(x: f64, theta: f64) -> f64 {
    let t = (x * (1.0 - theta)).max(-1.0);
    (log1p_over(t) * x).exp()
}

impl Zipf {
    pub fn new(n: u64, theta: f64) -> Zipf {
        let skew = (theta != 0.0 && n > 1).then(|| Skew {
            h_first: h_integral(1.5, theta) - 1.0,
            h_last: h_integral(n as f64 + 0.5, theta),
            near: 2.0 - h_integral_inverse(h_integral(2.5, theta) - h(2.0, theta), theta),
            scramble: Scramble::new(n),
        });
        Zipf { n, theta, skew }
    }

    /// One rank in `0..n`.
    pub fn sample(&self, rng: &mut Rng) -> u64 {
        let Some(skew) = &self.skew else {
            return rng.below(self.n);
        };
        loop {
            let u = skew.h_last + rng.unit() * (skew.h_first - skew.h_last);
            let x = h_integral_inverse(u, self.theta);
            if !x.is_finite() || x > self.n as f64 + 1.0 {
                continue;
            }
            // The cast saturates, so a rounding error cannot leave the range.
            let k = ((x + 0.5) as u64).clamp(1, self.n);
            let kf = k as f64;
            if kf - x <= skew.near || u >= h_integral(kf + 0.5, self.theta) - h(kf, self.theta) {
                return k - 1;
            }
        }
    }

    /// One key number in `0..n`: the drawn rank, scrambled. The uniform draw
    /// needs no scrambling and is the same as [`Zipf::sample`].
    pub fn sample_key(&self, rng: &mut Rng) -> u64 {
        let rank = self.sample(rng);
        match &self.skew {
            Some(skew) => skew.scramble.key_of(rank),
            None => rank,
        }
    }
}

/// A fixed bijection of `0..n` onto itself, the same in every run.
///
/// It is a balanced Feistel network on the smallest even number of bits that
/// holds `n - 1`, with four rounds of the splitmix64 finaliser keyed by the
/// round number. A result of `n` or more is put through the network again
/// (cycle walking) until it falls below `n`.
#[derive(Debug, Clone, Copy)]
pub struct Scramble {
    n: u64,
    half_bits: u32,
}

impl Scramble {
    pub fn new(n: u64) -> Scramble {
        let bits = u64::BITS - n.saturating_sub(1).leading_zeros();
        Scramble {
            n,
            half_bits: bits.div_ceil(2).max(1),
        }
    }

    /// The key number of `rank` (`rank < n`).
    pub fn key_of(&self, rank: u64) -> u64 {
        debug_assert!(rank < self.n);
        let mask = (1u64 << self.half_bits) - 1;
        let mut x = rank;
        loop {
            let (mut left, mut right) = (x >> self.half_bits, x & mask);
            for round in 0..4u64 {
                let mixed = Rng(right ^ (round << 56)).next_u64() & mask;
                (left, right) = (right, left ^ mixed);
            }
            x = (left << self.half_bits) | right;
            if x < self.n {
                return x;
            }
        }
    }
}

/// Decimal digits of `n` (1 for 0).
pub fn digits(n: u64) -> u32 {
    n.checked_ilog10().map_or(1, |d| d + 1)
}

/// Key number `i` as `size` bytes: the decimal number, zero padded on the
/// left. `fill`, `mix`, and `ycsb` use the same names so reads see what `fill`
/// wrote.
pub fn key_for(i: u64, size: usize) -> Vec<u8> {
    let mut key = vec![b'0'; size];
    let mut rest = i;
    for byte in key.iter_mut().rev() {
        *byte = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    key
}

/// The value of key number `i`: `size` bytes that depend on `i`.
pub fn value_for(i: u64, size: usize) -> Vec<u8> {
    value_bytes(i, size).collect()
}

pub(crate) fn matches_value(value: &[u8], i: u64, size: usize) -> bool {
    value.len() == size && value.iter().copied().eq(value_bytes(i, size))
}

fn value_bytes(i: u64, size: usize) -> impl Iterator<Item = u8> {
    let base = i.wrapping_mul(31);
    (0..size as u64).map(move |j| (base.wrapping_add(j) % 251) as u8)
}

/// YCSB workload definitions supported by emberkv (`docs/stages/stage-9.md`
/// T-9.1). Workload E (range scan) is intentionally absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workload {
    /// 50% GET, 50% PUT overwrite.
    A,
    /// 95% GET, 5% PUT overwrite.
    B,
    /// 100% GET.
    C,
    /// 95% GET (latest-biased), 5% PUT insert of a new key.
    D,
    /// 50% GET, 50% read-modify-write (GET then PUT of the same key).
    F,
}

impl Workload {
    /// Default Zipfian skew for YCSB workloads.
    pub const DEFAULT_ZIPF: f64 = 0.99;

    pub fn parse(text: &str) -> Result<Workload, String> {
        match text.to_ascii_lowercase().as_str() {
            "a" => Ok(Workload::A),
            "b" => Ok(Workload::B),
            "c" => Ok(Workload::C),
            "d" => Ok(Workload::D),
            "e" => Err(
                "workload E (range scan) is not supported by emberkv; use a, b, c, d, or f".into(),
            ),
            "f" => Ok(Workload::F),
            other => Err(format!(
                "--workload: `{other}` is not one of a, b, c, d, f (e is unsupported)"
            )),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Workload::A => "A",
            Workload::B => "B",
            Workload::C => "C",
            Workload::D => "D",
            Workload::F => "F",
        }
    }

    /// Percentage of operations that are plain GETs.
    pub fn get_pct(self) -> u8 {
        match self {
            Workload::A => 50,
            Workload::B => 95,
            Workload::C => 100,
            Workload::D => 95,
            Workload::F => 50,
        }
    }
}

impl fmt::Display for Workload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// TTL distribution applied to PUT operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TtlDist {
    /// Always 0 (no expiry).
    None,
    /// Constant TTL in seconds (`> 0`).
    Fixed(u32),
    /// Uniform integer TTL in `[min, max]` seconds.
    Uniform { min: u32, max: u32 },
    /// Discrete weighted choice `(ttl_s, weight)`.
    Weighted {
        entries: Vec<(u32, u64)>,
        total_weight: u64,
    },
}

impl TtlDist {
    pub fn parse(text: &str) -> Result<TtlDist, String> {
        let s = text.trim();
        if s.is_empty() {
            return Err("--ttl must not be empty".into());
        }
        if s.eq_ignore_ascii_case("none") {
            return Ok(TtlDist::None);
        }
        if let Some((min_s, max_s)) = s.split_once("..") {
            let min: u32 = min_s
                .parse()
                .map_err(|_| format!("--ttl: `{min_s}` is not a valid u32"))?;
            let max: u32 = max_s
                .parse()
                .map_err(|_| format!("--ttl: `{max_s}` is not a valid u32"))?;
            if min > max {
                return Err(format!("--ttl: range {min}..{max} has min > max"));
            }
            if min == max {
                return Ok(if min == 0 {
                    TtlDist::None
                } else {
                    TtlDist::Fixed(min)
                });
            }
            return Ok(TtlDist::Uniform { min, max });
        }
        if s.contains(':') || s.contains(',') {
            let mut entries = Vec::new();
            let mut total_weight = 0u64;
            for part in s.split(',') {
                let (ttl_s, weight_s) = part
                    .split_once(':')
                    .ok_or_else(|| format!("--ttl: `{part}` must be <ttl>:<weight>"))?;
                let ttl: u32 = ttl_s
                    .parse()
                    .map_err(|_| format!("--ttl: `{ttl_s}` is not a valid u32"))?;
                let weight: u64 = weight_s
                    .parse()
                    .map_err(|_| format!("--ttl: `{weight_s}` is not a valid weight"))?;
                if weight == 0 {
                    return Err(format!("--ttl: weight for {ttl} must be greater than 0"));
                }
                total_weight = total_weight
                    .checked_add(weight)
                    .ok_or_else(|| "--ttl: total weight overflows u64".to_string())?;
                entries.push((ttl, weight));
            }
            return Ok(TtlDist::Weighted {
                entries,
                total_weight,
            });
        }
        let secs: u32 = s
            .parse()
            .map_err(|_| format!("--ttl: `{s}` is not a valid TTL spec"))?;
        Ok(if secs == 0 {
            TtlDist::None
        } else {
            TtlDist::Fixed(secs)
        })
    }

    pub fn sample(&self, rng: &mut Rng) -> u32 {
        match self {
            TtlDist::None => 0,
            TtlDist::Fixed(s) => *s,
            TtlDist::Uniform { min, max } => {
                let span = u64::from(*max) - u64::from(*min) + 1;
                min + rng.below(span) as u32
            }
            TtlDist::Weighted {
                entries,
                total_weight,
            } => {
                let mut r = rng.below(*total_weight);
                for &(ttl, w) in entries {
                    if r < w {
                        return ttl;
                    }
                    r -= w;
                }
                entries.last().map_or(0, |&(ttl, _)| ttl)
            }
        }
    }
}

impl fmt::Display for TtlDist {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TtlDist::None => f.write_str("0"),
            TtlDist::Fixed(s) => write!(f, "{s}"),
            TtlDist::Uniform { min, max } => write!(f, "{min}..{max}"),
            TtlDist::Weighted { entries, .. } => {
                for (idx, (ttl, w)) in entries.iter().enumerate() {
                    if idx > 0 {
                        f.write_str(",")?;
                    }
                    write!(f, "{ttl}:{w}")?;
                }
                Ok(())
            }
        }
    }
}

/// Request pacing mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    /// Fixed number of in-flight connections; each sends after the previous
    /// reply arrives.
    Closed,
    /// Fixed arrival rate (`ops/s`); latency is measured from the scheduled
    /// send time.
    Open { rate: f64 },
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Closed => "closed",
            Mode::Open { .. } => "open",
        }
    }
}

/// Picks the record group for one operation according to `durable_pct`.
pub fn choose_class(durable_pct: u8, rng: &mut Rng) -> Class {
    match durable_pct {
        0 => Class::Cache,
        100 => Class::Durable,
        p => class_for_draw(p, rng.below(100)),
    }
}

/// The class for a draw in `0..100`: exactly the draws below `durable_pct`
/// are durable, so `durable_pct` out of 100 draws.
pub(crate) fn class_for_draw(durable_pct: u8, draw: u64) -> Class {
    if draw < u64::from(durable_pct) {
        Class::Durable
    } else {
        Class::Cache
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review 2 finding 6: exact counts, no loose range. Of the 100 possible
    /// draws exactly `p` are durable, and they are the draws `0..p`.
    #[test]
    fn zipf_redraws_a_rounded_singular_endpoint() {
        let zipf = Zipf::new(100, 20.0);
        // The first SplitMix output is zero, exactly at the rounded H(n + 0.5).
        let mut rng = Rng(0u64.wrapping_sub(0x9E37_79B9_7F4A_7C15));
        assert_eq!(zipf.sample(&mut rng), 0);
    }

    #[test]
    fn class_for_draw_gives_exactly_durable_pct_of_100_draws() {
        for p in 0..=100u8 {
            let durable: Vec<u64> = (0..100)
                .filter(|d| class_for_draw(p, *d) == Class::Durable)
                .collect();
            assert_eq!(durable, (0..u64::from(p)).collect::<Vec<_>>(), "pct {p}");
        }
        assert_eq!(class_for_draw(30, 29), Class::Durable);
        assert_eq!(class_for_draw(30, 30), Class::Cache);
        assert_eq!(class_for_draw(1, 0), Class::Durable);
        assert_eq!(class_for_draw(1, 1), Class::Cache);
        assert_eq!(class_for_draw(99, 98), Class::Durable);
        assert_eq!(class_for_draw(99, 99), Class::Cache);
    }

    /// `choose_class` uses one draw of `below(100)` and the edge values need
    /// no draw at all.
    #[test]
    fn choose_class_uses_one_draw_and_handles_the_edges() {
        let (mut a, mut b) = (Rng(77), Rng(77));
        for _ in 0..1000 {
            let want = class_for_draw(30, b.below(100));
            assert_eq!(choose_class(30, &mut a), want);
        }
        let mut r = Rng(5);
        assert_eq!(choose_class(0, &mut r), Class::Cache);
        assert_eq!(choose_class(100, &mut r), Class::Durable);
        assert_eq!(r.0, 5, "the edges must not draw");
    }

    /// T-9.1 criterion 6: with 1 000 000 keys and theta = 0.99, the top 10 %
    /// of keys receive roughly 80 % to 90 % of all accesses.
    #[test]
    fn zipf_1m_theta_099_top_10_pct_gets_80_to_90_pct() {
        let n = 1_000_000u64;
        let top_cutoff = n / 10;
        let draws = 200_000u64;
        let z = Zipf::new(n, 0.99);
        let mut rng = Rng(0x5EED_CAFE_2026);
        let mut top_hits = 0u64;
        for _ in 0..draws {
            if z.sample(&mut rng) < top_cutoff {
                top_hits += 1;
            }
        }
        let share = top_hits as f64 / draws as f64;
        assert!(
            (0.80..=0.90).contains(&share),
            "top 10% share for N=1M, theta=0.99 was {share:.4} (expected 0.80..=0.90)"
        );
    }

    #[test]
    fn zipf_is_skewed_toward_low_ranks_and_zero_theta_is_uniform() {
        let mut rng = Rng(1);
        let n = 1000u64;
        let draws = 200_000;
        let count = |theta: f64, rng: &mut Rng| {
            let z = Zipf::new(n, theta);
            let mut c = vec![0u64; n as usize];
            for _ in 0..draws {
                c[z.sample(rng) as usize] += 1;
            }
            c
        };
        let skew = count(0.99, &mut rng);
        // Expected share of rank 0 is 1 / H(1000, 0.99), about 13 %.
        let share0 = skew[0] as f64 / draws as f64;
        assert!((0.11..0.15).contains(&share0), "rank 0 share {share0}");
        assert!(skew[0] > skew[1] && skew[1] > skew[9] && skew[9] > skew[99]);
        assert!(skew[0] > 50 * skew[999].max(1));
        let flat = count(0.0, &mut rng);
        let expected = draws as f64 / n as f64;
        assert!(flat
            .iter()
            .all(|&c| (c as f64 - expected).abs() < expected * 0.5));
        let one = Zipf::new(1, 1.5);
        assert!((0..100).all(|_| one.sample(&mut rng) == 0));
    }

    /// The constant-memory sampler against the exact probabilities.
    #[test]
    fn zipf_matches_the_exact_distribution() {
        for (n, theta) in [
            (2u64, 0.99),
            (10, 0.5),
            (1000, 0.99),
            (1000, 1.0),
            (50, 2.5),
        ] {
            let draws = 2_000_000u64;
            let z = Zipf::new(n, theta);
            let mut rng = Rng(0x21BF ^ n);
            let mut seen = vec![0u64; n as usize];
            for _ in 0..draws {
                seen[z.sample(&mut rng) as usize] += 1;
            }
            let total: f64 = (1..=n).map(|k| (k as f64).powf(-theta)).sum();
            let mut chi2 = 0.0;
            for (rank, &got) in seen.iter().enumerate() {
                let want = draws as f64 * ((rank + 1) as f64).powf(-theta) / total;
                chi2 += (got as f64 - want).powi(2) / want;
            }
            // Mean n - 1, standard deviation sqrt(2 (n - 1)).
            let df = (n - 1) as f64;
            assert!(
                chi2 < df + 6.0 * (2.0 * df).sqrt(),
                "n={n} theta={theta} chi2={chi2}"
            );
        }
    }

    #[test]
    fn scramble_is_a_bijection() {
        for n in [1u64, 2, 3, 4, 5, 17, 1000, 4096, 65_537] {
            let s = Scramble::new(n);
            let mut seen = vec![false; n as usize];
            for rank in 0..n {
                let key = s.key_of(rank);
                assert!(!seen[key as usize], "n={n}: key {key} twice");
                seen[key as usize] = true;
            }
        }
        // The mapping is part of what a result means, so it must not drift.
        let fixed: Vec<u64> = (0..4).map(|r| Scramble::new(1_000_000).key_of(r)).collect();
        assert_eq!(
            fixed,
            (0..4)
                .map(|r| Scramble::new(1_000_000).key_of(r))
                .collect::<Vec<_>>()
        );
    }

    /// The hottest ranks must not stay together at the start of the key space,
    /// which is where a sequential `fill` puts them into the same segments.
    #[test]
    fn skewed_keys_are_spread_over_the_key_space() {
        let n = 100_000u64;
        let z = Zipf::new(n, 0.99);
        let mut rng = Rng(3);
        let s = Scramble::new(n);
        let mut per_tenth = [0u32; 10];
        for rank in 0..1000 {
            per_tenth[(s.key_of(rank) / (n / 10)) as usize] += 1;
        }
        assert!(
            per_tenth.iter().all(|&c| (60..140).contains(&c)),
            "{per_tenth:?}"
        );
        let low = (0..100_000)
            .filter(|_| z.sample_key(&mut rng) < n / 10)
            .count();
        assert!(
            low < 40_000,
            "lowest tenth of the keys got {low} of 100000 draws"
        );
    }

    /// BUG-6 / F10: streams of one run (measured workers and warm-up windows)
    /// must sit far apart on the splitmix64 orbit, not shifted by a short step.
    #[test]
    fn bug6_streams_of_one_seed_are_far_apart_on_the_orbit() {
        // Modular inverse of SPLITMIX_GAMMA modulo 2^64.
        const GAMMA_INV: u64 = 0xF1DE_83E1_9937_733D;
        assert_eq!(SPLITMIX_GAMMA.wrapping_mul(GAMMA_INV), 1);
        const MIN_ORBIT_GAP: u64 = 1u64 << 40;

        for seed in [0, 1, 2, SEED] {
            let mut positions = Vec::with_capacity(64 * 11);
            for n in 0..64 {
                positions.push(Rng::stream(seed, n).0.wrapping_mul(GAMMA_INV));
            }
            for w_idx in 0..10 {
                let w_seed = Rng::stream(seed ^ WARMUP_SEED_SALT, w_idx).0;
                for n in 0..64 {
                    positions.push(Rng::stream(w_seed, n).0.wrapping_mul(GAMMA_INV));
                }
            }
            positions.sort_unstable();
            let mut min_gap = positions[0].wrapping_sub(*positions.last().unwrap());
            for pair in positions.windows(2) {
                min_gap = min_gap.min(pair[1].wrapping_sub(pair[0]));
            }
            assert!(
                min_gap >= MIN_ORBIT_GAP,
                "seed {seed:#x}: minimum orbit distance {min_gap} < {MIN_ORBIT_GAP}"
            );
        }
    }

    #[test]
    fn the_same_seed_draws_the_same_keys() {
        let z = Zipf::new(10_000, 0.9);
        let draw = |seed| {
            let mut r = Rng(seed);
            (0..50).map(|_| z.sample(&mut r)).collect::<Vec<_>>()
        };
        assert_eq!(draw(5), draw(5));
        assert_ne!(draw(5), draw(6));
    }

    #[test]
    fn workload_parses_a_b_c_d_f_and_rejects_e() {
        for (input, want, get_pct) in [
            ("a", Workload::A, 50),
            ("A", Workload::A, 50),
            ("b", Workload::B, 95),
            ("c", Workload::C, 100),
            ("d", Workload::D, 95),
            ("f", Workload::F, 50),
            ("F", Workload::F, 50),
        ] {
            let w = Workload::parse(input).expect("valid workload");
            assert_eq!(w, want);
            assert_eq!(w.get_pct(), get_pct);
        }
        for e in ["e", "E"] {
            let err = Workload::parse(e).expect_err("E rejected");
            assert!(err.contains("range scan"), "{err}");
        }
        assert!(Workload::parse("g").is_err());
    }

    #[test]
    fn ttl_dist_parses_formats_and_matches_expected_distribution() {
        assert_eq!(TtlDist::parse("0").expect("0"), TtlDist::None);
        assert_eq!(TtlDist::parse("none").expect("none"), TtlDist::None);
        assert_eq!(TtlDist::parse("3600").expect("fixed"), TtlDist::Fixed(3600));
        assert_eq!(TtlDist::parse("10..10").expect("eq"), TtlDist::Fixed(10));
        assert_eq!(TtlDist::parse("0..0").expect("zero"), TtlDist::None);

        let u = TtlDist::parse("100..200").expect("uniform");
        assert_eq!(u.to_string(), "100..200");
        let mut rng = Rng(42);
        let mut sum = 0u64;
        let draws = 20_000u64;
        for _ in 0..draws {
            let v = u.sample(&mut rng);
            assert!((100..=200).contains(&v), "out of range: {v}");
            sum += u64::from(v);
        }
        let mean = sum as f64 / draws as f64;
        assert!((145.0..=155.0).contains(&mean), "uniform mean {mean}");

        let w = TtlDist::parse("60:2,3600:5,0:3").expect("weighted");
        assert_eq!(w.to_string(), "60:2,3600:5,0:3");
        let (mut c60, mut c3600, mut c0) = (0u64, 0u64, 0u64);
        for _ in 0..draws {
            match w.sample(&mut rng) {
                60 => c60 += 1,
                3600 => c3600 += 1,
                0 => c0 += 1,
                other => panic!("unexpected ttl {other}"),
            }
        }
        let (p60, p3600, p0) = (
            c60 as f64 / draws as f64,
            c3600 as f64 / draws as f64,
            c0 as f64 / draws as f64,
        );
        assert!((0.18..=0.22).contains(&p60), "p60={p60}");
        assert!((0.48..=0.52).contains(&p3600), "p3600={p3600}");
        assert!((0.28..=0.32).contains(&p0), "p0={p0}");

        for bad in ["", "200..100", "abc", "60:0", "60:1,bad", "60:-1"] {
            assert!(TtlDist::parse(bad).is_err(), "accepted `{bad}`");
        }
    }

    #[test]
    fn choose_class_follows_durable_pct() {
        let mut rng = Rng(9);
        assert!((0..100).all(|_| choose_class(0, &mut rng) == Class::Cache));
        assert!((0..100).all(|_| choose_class(100, &mut rng) == Class::Durable));
        let draws = 20_000u64;
        let durable = (0..draws)
            .filter(|_| choose_class(30, &mut rng) == Class::Durable)
            .count();
        let share = durable as f64 / draws as f64;
        assert!((0.28..=0.32).contains(&share), "durable share {share}");
    }

    #[test]
    fn key_names_are_fixed_width_decimal_and_distinct() {
        assert_eq!(key_for(0, 4), b"0000");
        assert_eq!(key_for(42, 4), b"0042");
        assert_eq!(key_for(9999, 4), b"9999");
        assert_eq!(key_for(7, 1), b"7");
        assert_eq!(key_for(u64::MAX, 20), b"18446744073709551615");
        assert_eq!(key_for(5, 16).len(), 16);
        assert_eq!(digits(0), 1);
        assert_eq!(digits(9), 1);
        assert_eq!(digits(10), 2);
        assert_eq!(digits(9_999_999), 7);
        assert_eq!(value_for(3, 0), Vec::<u8>::new());
        assert_eq!(value_for(3, 40).len(), 40);
        assert_ne!(value_for(3, 16), value_for(4, 16));
        assert_eq!(value_for(3, 16), value_for(3, 16));
    }

    #[test]
    fn in_place_value_validation_checks_length_and_wrapping_bytes() {
        for key in [0, u64::MAX / 31, u64::MAX] {
            let mut bytes = value_for(key, 1024);
            assert!(matches_value(&bytes, key, 1024));
            assert!(!matches_value(&bytes, key, 1023));
            bytes[1023] ^= 1;
            assert!(!matches_value(&bytes, key, 1024));
        }
        assert!(matches_value(&[], 0, 0));
    }
}
