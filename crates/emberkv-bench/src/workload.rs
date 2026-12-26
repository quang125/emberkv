//! Workload generators for `emberkv-bench`: RNG, Zipf, YCSB profiles, TTL
//! distributions, control modes, and deterministic key/value encoding.

use std::fmt;

use emberkv_hash::Class;

/// Default seed of the per-thread generators; the same run draws the same keys.
pub const SEED: u64 = 0x00E4_BE12_5EED;

/// Splitmix64: a fixed, seedable generator.
pub struct Rng(pub u64);

impl Rng {
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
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
pub struct Zipf {
    n: u64,
    /// Cumulative probabilities; empty for the uniform draw.
    cdf: Vec<f64>,
}

impl Zipf {
    pub fn new(n: u64, theta: f64) -> Zipf {
        if theta == 0.0 || n <= 1 {
            return Zipf { n, cdf: Vec::new() };
        }
        let mut cdf = vec![0.0f64; n as usize];
        // Sum from the tail to the head so tiny tail weights keep precision.
        let mut sum = 0.0f64;
        for rank in (0..n as usize).rev() {
            let w = ((rank as u64 + 1) as f64).powf(-theta);
            sum += w;
            cdf[rank] = w;
        }
        let inv = 1.0 / sum;
        let mut acc = 0.0f64;
        for c in &mut cdf {
            acc += *c * inv;
            *c = acc;
        }
        if let Some(last) = cdf.last_mut() {
            *last = 1.0;
        }
        Zipf { n, cdf }
    }

    pub fn sample(&self, rng: &mut Rng) -> u64 {
        if self.cdf.is_empty() {
            return rng.below(self.n);
        }
        let u = rng.unit();
        let rank = self.cdf.partition_point(|&c| c <= u);
        (rank as u64).min(self.n - 1)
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
    (0..size as u64)
        .map(|j| (i.wrapping_mul(31).wrapping_add(j) % 251) as u8)
        .collect()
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
}
