//! Named scenarios: the parameter sets a seed runs with (`docs/sim.md` section 8).
//!
//! T-1.8 creates `toy`. Later tasks add their scenarios, and their parameters,
//! here.

use emberkv_core::consts::SEG_BASE;

use crate::checker::CHECK_EVERY;
use crate::disk::CrashProfile;
use crate::rng::Rng;
use crate::toy::ToyBug;

/// Scenario used when the command line names none (`docs/sim.md` section 7).
pub const DEFAULT_SCENARIO: &str = "toy";

/// A probability `num / den`. `den` is never 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chance {
    /// Numerator.
    pub num: u32,
    /// Denominator, greater than 0.
    pub den: u32,
}

impl Chance {
    /// Never happens.
    pub const NEVER: Chance = Chance { num: 0, den: 1 };
    /// Always happens.
    pub const ALWAYS: Chance = Chance { num: 1, den: 1 };

    /// Draws once from `rng`: true with probability `num / den`.
    pub fn hit(self, rng: &mut Rng) -> bool {
        rng.chance(self.num, self.den)
    }
}

/// A named set of parameters for the workload, the simulated disk and the
/// injected faults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scenario {
    /// Name given on the command line.
    pub name: &'static str,
    /// Steps of one seed.
    pub steps: u32,
    /// Steps between two periodic checks of the machine's structure
    /// (`docs/sim.md` section 6.4).
    pub check_every: u32,

    // Workload (docs/sim.md section 5).
    /// Generated keys of each class, on top of the tag collision table.
    pub keys_per_class: u32,
    /// Adds the keys of the forced tag collision table to both classes.
    pub collide_tags: bool,
    /// Virtual connections open at any time.
    pub conns: u32,
    /// Gap between two workload items, in virtual nanoseconds, drawn
    /// uniformly from `gap_min_ns..=gap_max_ns`.
    pub gap_min_ns: u64,
    /// See `gap_min_ns`.
    pub gap_max_ns: u64,
    /// Percent of requests on the durable class; the rest is on the cache class.
    pub durable_pct: u8,
    /// Percent of requests that are GET.
    pub get_pct: u8,
    /// Percent of requests that are PUT.
    pub put_pct: u8,
    /// Percent of requests that are DELETE. The rest up to 100 is STATS.
    pub delete_pct: u8,
    /// Value length of a PUT, drawn uniformly from `value_min..=value_max`;
    /// never below the 8 signature bytes.
    pub value_min: u32,
    /// See `value_min`.
    pub value_max: u32,
    /// Percent of PUTs with a TTL.
    pub ttl_pct: u8,
    /// TTL of such a PUT, drawn uniformly from `ttl_min_s..=ttl_max_s`.
    pub ttl_min_s: u32,
    /// See `ttl_min_s`.
    pub ttl_max_s: u32,
    /// Chance that a workload item closes a connection (a new one takes its place).
    pub close_conn: Chance,

    // Simulated disk.
    /// Size of the shard file in bytes, a multiple of `BLOCK`.
    pub disk_bytes: u64,
    /// Latency of an I/O, drawn uniformly from `io_lat_min_ns..=io_lat_max_ns`.
    pub io_lat_min_ns: u64,
    /// See `io_lat_min_ns`.
    pub io_lat_max_ns: u64,

    // Injected faults (docs/sim.md section 4).
    /// Chance of a crash after a step (used from T-1.9).
    pub crash: Chance,
    /// Fates of the pending writes at a crash (used from T-1.9).
    pub crash_profile: CrashProfile,
    /// Chance that `wall_s` jumps forward after a step.
    pub clock_jump: Chance,
    /// A jump moves `wall_s` forward by `1..=clock_jump_max_s` seconds.
    pub clock_jump_max_s: u32,

    // Machine.
    /// Planted bug of the toy store, for the `toy` and `toy-*` scenarios.
    pub toy_bug: ToyBug,
}

/// Bytes of the toy store's file past `SEG_BASE`.
const TOY_LOG_BYTES: u64 = 16 * 1024 * 1024;

/// The toy store without bugs; the gate of stage 1.
fn toy() -> Scenario {
    Scenario {
        name: "toy",
        steps: 3_000,
        check_every: CHECK_EVERY,
        keys_per_class: 64,
        collide_tags: true,
        conns: 8,
        // About one item every 100 us; one durable write plus its sync takes
        // about 100 us of disk time, so requests often queue behind it.
        gap_min_ns: 0,
        gap_max_ns: 200_000,
        durable_pct: 50,
        get_pct: 45,
        put_pct: 40,
        delete_pct: 10,
        value_min: 8,
        value_max: 256,
        ttl_pct: 0,
        ttl_min_s: 1,
        ttl_max_s: 60,
        close_conn: Chance { num: 1, den: 50 },
        disk_bytes: SEG_BASE + TOY_LOG_BYTES,
        io_lat_min_ns: 10_000,
        io_lat_max_ns: 90_000,
        crash: Chance::NEVER,
        crash_profile: CrashProfile {
            lose_pct: 25,
            torn_pct: 25,
            holes_pct: 25,
        },
        clock_jump: Chance::NEVER,
        clock_jump_max_s: 120,
        toy_bug: ToyBug::None,
    }
}

/// Every scenario, in the order `scenario_names` lists them.
const SCENARIOS: &[fn() -> Scenario] = &[toy];

/// The scenario called `name`, if there is one.
pub fn scenario(name: &str) -> Option<Scenario> {
    SCENARIOS.iter().map(|make| make()).find(|s| s.name == name)
}

/// Names of every scenario.
pub fn scenario_names() -> Vec<&'static str> {
    SCENARIOS.iter().map(|make| make().name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use emberkv_core::consts::{BLOCK, VAL_MAX};

    // Acceptance 8.
    #[test]
    fn lookup_by_name() {
        assert_eq!(DEFAULT_SCENARIO, "toy");
        let toy = scenario("toy").expect("toy exists");
        assert_eq!(toy.name, "toy");
        assert_eq!(scenario("khong-co"), None);
        assert_eq!(scenario(""), None);
        assert_eq!(scenario("TOY"), None);
        assert!(scenario(DEFAULT_SCENARIO).is_some());
        assert_eq!(scenario_names(), vec!["toy"]);
    }

    // The T-1.8 toy: both classes, connections close and open, no crash.
    #[test]
    fn toy_parameters() {
        let toy = scenario("toy").expect("toy exists");
        assert!(toy.durable_pct > 0 && toy.durable_pct < 100);
        assert!(toy.close_conn.num > 0);
        assert_eq!(toy.crash.num, 0);
        assert_eq!(toy.toy_bug, ToyBug::None);
        assert!(toy.steps > 0);
    }

    // Every scenario is well formed.
    #[test]
    fn every_scenario_is_consistent() {
        let names = scenario_names();
        for name in &names {
            let s = scenario(name).expect("listed scenario exists");
            assert_eq!(&s.name, name);
            assert!(
                u32::from(s.get_pct) + u32::from(s.put_pct) + u32::from(s.delete_pct) <= 100,
                "{name}"
            );
            assert!(s.durable_pct <= 100 && s.ttl_pct <= 100, "{name}");
            assert!(s.keys_per_class > 0 && s.conns > 0, "{name}");
            assert!(s.check_every > 0, "{name}");
            assert!(s.gap_min_ns <= s.gap_max_ns, "{name}");
            assert!(s.value_min <= s.value_max, "{name}");
            assert!(s.value_max as usize <= VAL_MAX, "{name}");
            assert!(s.ttl_min_s >= 1 && s.ttl_min_s <= s.ttl_max_s, "{name}");
            assert!(s.io_lat_min_ns <= s.io_lat_max_ns, "{name}");
            assert!(s.disk_bytes.is_multiple_of(u64::from(BLOCK)), "{name}");
            assert!(s.disk_bytes > SEG_BASE, "{name}");
            for c in [s.close_conn, s.crash, s.clock_jump] {
                assert!(c.den > 0, "{name}");
            }
            assert!(s.clock_jump_max_s > 0, "{name}");
            let p = s.crash_profile;
            assert!(
                u32::from(p.lose_pct) + u32::from(p.torn_pct) + u32::from(p.holes_pct) <= 100,
                "{name}"
            );
        }
        // Names are unique.
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), names.len());
    }

    #[test]
    fn chance_bounds() {
        let mut rng = Rng::new(3);
        for _ in 0..1000 {
            assert!(!Chance::NEVER.hit(&mut rng));
            assert!(Chance::ALWAYS.hit(&mut rng));
        }
    }
}
