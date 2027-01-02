//! Named scenarios: the parameter sets a seed runs with (`docs/sim.md` section 8).
//!
//! T-1.8 creates `toy`; T-1.9 turns on its crashes, TTLs and clock jumps and
//! adds the five `toy-*` scenarios. T-2.6 adds `cache-ram`, T-3.5 `durable-basic`
//! and T-4.4 `cold-read`. Later tasks add their scenarios, and their parameters, here.

use emberkv_core::api::ShardConfig;
use emberkv_core::consts::{
    BLOCK, CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, CKPT_PAGES_PER_TICK, RAM_SEGS_MIN_SSD, SEG_BASE,
    SEG_SIZE,
};
use emberkv_core::superblock::FormatConfig;

use crate::checker::{CHECK_EVERY, CHECK_FULL_EVERY};
use crate::disk::CrashProfile;
use crate::rng::Rng;
use crate::toy::ToyBug;
use crate::workload::{COLLIDE_HASH_SEED, COLLIDE_NBUCKETS, COLLIDE_SETS, COLLIDE_SET_LEN};

/// Mixed into the seed for the stream that decides whether a seed is wide (`CkptModes`).
const WIDE_MIX: u64 = 0x5749_4445_4E42_4B54;

/// Mixed into the seed for the stream that draws the parameters of `all`.
const ALL_MIX: u64 = 0x414C_4C5F_5041_5241;

/// Scenario used when the command line names none (`docs/sim.md` section 7).
pub const DEFAULT_SCENARIO: &str = "all";

/// The machine a scenario runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineKind {
    /// The toy store of stage 1, with the scenario's `toy_bug`.
    Toy,
    /// The real shard, RAM only, one shard of one.
    Shard {
        /// `ram_segs` of its configuration.
        ram_segs: u32,
        /// `nbuckets` of its configuration. The forced tag collision table
        /// collides only with `COLLIDE_NBUCKETS`.
        nbuckets: u32,
    },
    /// The real shard with a file: `ram_only` is false and the disk is formatted
    /// before the first opening (T-3.5).
    ShardFile {
        /// `ram_segs` of its configuration.
        ram_segs: u32,
        /// `nbuckets` of the store; the forced tag collision table collides
        /// only with `COLLIDE_NBUCKETS`.
        nbuckets: u32,
        /// Segments of the file, as `format` writes them into the superblock.
        ssd_segs: u32,
    },
}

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

/// The reading mode of a share of the seeds of a RAM scenario (T-2.6 review,
/// finding 3). With uniform keys and a clock that jumps a minute or more every
/// few hundred items, no record is read twice before its segment is evicted
/// and every TTL runs out before the eviction, so the hot area never fills and
/// no record with a TTL is ever copied into it. A seed in this mode reads the
/// keys it wrote a moment ago, again and again, and its clock jumps rarely
/// and by a few seconds. Everything else of the scenario stays as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotMode {
    /// Percent of the seeds that run in this mode, chosen by the first draw of
    /// the seed's workload stream.
    pub seed_pct: u8,
    /// Fewest generated keys of a class in this mode: enough that a record
    /// is seldom overwritten before its segment is evicted.
    pub keys_min: u32,
    /// How many of the keys written last a GET can pick from.
    pub recent: u32,
    /// Percent of the GETs that pick one of the `recent` keys; the others are uniform.
    pub recent_pct: u8,
    /// Write skew (T-4.4): percent of the PUTs and DELETEs that pick one of the
    /// first `head_keys` keys of the class; the others are uniform. 0 draws
    /// nothing, so the scenarios without it keep their digests. With the writes
    /// on few keys the rest of the keys stay as they are and a hot copy of
    /// one of them lives long enough to be sent home.
    pub head_pct: u8,
    /// How many keys of a class the skewed writes go to.
    pub head_keys: u32,
    /// Chance that `wall_s` jumps forward after a step, in this mode.
    pub clock_jump: Chance,
    /// A jump moves `wall_s` forward by `1..=clock_jump_max_s` seconds, in this mode.
    pub clock_jump_max_s: u32,
}

/// The crashes of a scenario with a durable group (T-3.5, `docs/sim.md` section 8).
///
/// A seed draws how many crashes it has from `crashes_min..=crashes_max` and the
/// steps they come at. On top of that two forced modes aim at the log bugs a
/// random crash seldom finds: a crash between the commit writes of a batch
/// that spans two segments and its `SyncDone`, and, after such a crash, a second
/// crash once a few durable commands have been confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DurableModes {
    /// Fewest crashes a seed plans.
    pub crashes_min: u32,
    /// Most crashes a seed plans.
    pub crashes_max: u32,
    /// Chance, after a planned crash, that the next planned crash comes within
    /// `reopen_window` steps: a crash while opening or observing.
    pub reopen_crash: Chance,
    /// Steps within which such a crash comes.
    pub reopen_window: u32,
    /// Chance that a commit batch with `Write`s to two different segments is
    /// followed by a crash before its `SyncDone` (the straddling-batch mode).
    pub straddle: Chance,
    /// Most crashes of that mode in a seed.
    pub straddle_max: u32,
    /// Chance that a crash of that mode is followed by the double crash mode:
    /// `double_cmds_min..=double_cmds_max` durable commands, confirmed, then a
    /// second crash. At least one half (`docs/stages/stage-3.md`, T-3.5).
    pub double: Chance,
    /// Fewest durable commands of the double crash mode.
    pub double_cmds_min: u32,
    /// Most durable commands of the double crash mode.
    pub double_cmds_max: u32,
    /// Percent of the seeds that format the store with `small_ssd_segs` segments instead
    /// of the scenario's `ssd_segs` to reach the SSD reserve. The file keeps its size.
    pub small_ssd_pct: u8,
    /// Segments of such a store.
    pub small_ssd_segs: u32,
    /// Percent of the seeds whose workload is `heavy_durable_pct` percent durable commands
    /// instead of the scenario's `durable_pct`: the D0 images then fill the RAM and
    /// `ERR_FULL` comes from there.
    pub heavy_pct: u8,
    /// See `heavy_pct`.
    pub heavy_durable_pct: u8,
    /// Percent of the planned crashes that wait, up to `inflight_wait` steps, for a
    /// commit `Write` or `Sync` to be in flight.
    pub inflight_pct: u8,
    /// Most steps such a crash waits.
    pub inflight_wait: u32,
    /// Percent of the planned crashes that first wait, up to `inflight_cache_wait` steps,
    /// for a cache segment `Write` to be in flight. 0 draws nothing.
    pub inflight_cache_pct: u8,
    /// Most steps such a crash waits.
    pub inflight_cache_wait: u32,
}

/// Checkpoint and shutdown modes of a scenario (`docs/stages/stage-6.md`, T-6.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CkptModes {
    /// `ckpt_d0_bytes` of the shard.
    pub d0_bytes: u64,
    /// `ckpt_max_interval_s` of the shard.
    pub max_interval_s: u32,
    /// `ckpt_pages_per_tick` of the shard.
    pub pages_per_tick: u32,
    /// Percent of the seeds that run with `wide_nbuckets`, so that a checkpoint has
    /// several segments.
    pub wide_pct: u8,
    /// `nbuckets` of such a seed.
    pub wide_nbuckets: u32,
    /// Percent of the planned crashes that wait, up to `aim_wait` steps, for a `CkptPoint`.
    pub aim_pct: u8,
    /// Most steps such a crash waits.
    pub aim_wait: u32,
    /// Fewest graceful shutdowns of a seed.
    pub shutdowns_min: u32,
    /// Most graceful shutdowns of a seed.
    pub shutdowns_max: u32,
    /// Percent of the shutdowns that a crash interrupts.
    pub shutdown_crash_pct: u8,
    /// Percent of the graceful reopens followed by a crash within `warm_crash_window` steps.
    pub warm_crash_pct: u8,
    /// Steps within which such a crash comes.
    pub warm_crash_window: u32,
}

/// What a scenario does about the cleaner (`docs/stages/stage-7.md`, T-7.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SweepModes {
    /// Percent of the planned crashes that wait, up to `aim_wait` steps, for a
    /// `SweepPoint`.
    pub aim_pct: u8,
    /// Most steps such a crash waits.
    pub aim_wait: u32,
    /// Chance, when the sweep submits the read of a segment, that the next
    /// planned crash comes at once, before any record of it is handled.
    pub pre_sweep: Chance,
    /// Chance, after a step, that `rec_live` of one durable segment is set to 0
    /// (`Machine::skew_rec_live`): the estimate may be wrong, the store may not.
    pub skew: Chance,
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
    /// Steps between two calls of `check_invariants`, which reads every live
    /// record and computes its CRC.
    pub check_full_every: u32,

    // Workload (docs/sim.md section 5).
    /// Fewest generated keys of each class. A seed draws its count from
    /// `keys_min`, doubled any number of times, and `keys_per_class`.
    pub keys_min: u32,
    /// Most generated keys of each class, on top of the tag collision table.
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
    /// Percent of PUTs whose value is short instead: drawn uniformly from
    /// the 8 signature bytes up to `value_small_max`.
    pub value_small_pct: u8,
    /// See `value_small_pct`.
    pub value_small_max: u32,
    /// Percent of PUTs with a TTL.
    pub ttl_pct: u8,
    /// TTL of such a PUT, drawn uniformly from `ttl_min_s..=ttl_max_s`.
    pub ttl_min_s: u32,
    /// See `ttl_min_s`.
    pub ttl_max_s: u32,
    /// Draw the TTL evenly over six bands (below `MIN_SSD_TTL`, C0, ..., C4 up to
    /// `ttl_max_s`) instead of evenly over `ttl_min_s..=ttl_max_s`. With `false`
    /// no extra random number is drawn, so the older scenarios keep their digests.
    pub ttl_spread: bool,
    /// Chance that a workload item closes a connection (a new one takes its place).
    pub close_conn: Chance,
    /// Chance that a request is sent wrong on purpose (`docs/sim.md` section
    /// 6.7): an empty key, a key past `KEY_MAX`, or a value past `VAL_MAX`.
    pub bad_cmd: Chance,

    // Simulated disk.
    /// Size of the shard file in bytes, a multiple of `BLOCK`.
    pub disk_bytes: u64,
    /// Latency of an I/O, drawn uniformly from `io_lat_min_ns..=io_lat_max_ns`.
    pub io_lat_min_ns: u64,
    /// See `io_lat_min_ns`.
    pub io_lat_max_ns: u64,

    // Injected faults (docs/sim.md section 4).
    /// Chance of a crash after a step.
    pub crash: Chance,
    /// Fates of the pending writes at a crash.
    pub crash_profile: CrashProfile,
    /// Chance that `wall_s` jumps forward after a step.
    pub clock_jump: Chance,
    /// A jump moves `wall_s` forward by `1..=clock_jump_max_s` seconds.
    pub clock_jump_max_s: u32,

    // Machine.
    /// The machine the scenario runs.
    pub machine: MachineKind,
    /// Planted bug of the toy store, for the `toy` and `toy-*` scenarios.
    pub toy_bug: ToyBug,
    /// A reading mode for a share of the seeds; `None` for no such seeds.
    pub hot: Option<HotMode>,
    /// Crashes of a scenario with a durable group; `None` for none (`crash` may
    /// still apply).
    pub durable: Option<DurableModes>,
    /// Chance that a `Trim` of the machine is carried out as `SimDisk::trim_noop`
    /// (`docs/sim.md` section 4).
    pub trim_noop: Chance,
    /// Chance that a `Read` of the machine returns its buffer with one bit flipped
    /// (T-4.4, `docs/sim.md` section 4). Drawn only for a `Read` none of whose blocks
    /// is in the runner's set of blocks already read: a fault is transient.
    pub read_flip: Chance,
    /// Chance that such a `Read` completes with `IoError::Os(EIO)` (tried before `read_flip`).
    pub read_err: Chance,
    /// Chance, drawn independently for every `Read`, that its latency comes from
    /// `slow_lat_min_ns..=slow_lat_max_ns` instead of the usual range.
    pub read_slow: Chance,
    /// Shortest latency of a slow `Read`, in virtual nanoseconds.
    pub slow_lat_min_ns: u64,
    /// Longest latency of a slow `Read`.
    pub slow_lat_max_ns: u64,
    /// Chance, at each reopen after a completed checkpoint, that one superblock
    /// copy is damaged or unreadable for that boot (`docs/sim.md` section 4).
    pub sb_fault: Chance,
    /// Events fed through `handle` before one `tick` (`docs/architecture.md`
    /// section 4.3). 1 calls `tick` after every event and draws nothing from
    /// `batch_rng`; values above 1 draw each batch limit uniformly from
    /// `1..=batch_max`.
    pub batch_max: u32,
    /// Checkpoint and shutdown modes (stage 6). `None` in every scenario before
    /// `ckpt`: default checkpoint parameters, no graceful shutdown, and the runner
    /// draws no random number for them.
    pub ckpt: Option<CkptModes>,
    /// Cleaner modes (stage 7); `None` before `cleaner`, and then the runner
    /// draws no random number for them.
    pub sweep: Option<SweepModes>,
    /// Draw the parameters of each seed within the ranges of the earlier
    /// scenarios (`all`).
    pub vary: bool,
}

impl Scenario {
    /// True for `keep-live`, whose live data always fits in RAM, so that a
    /// cache record may not get lost (D-43).
    pub fn cache_is_lossless(&self) -> bool {
        self.name == KEEP_LIVE
    }

    /// True when a `Read` of the machine can fail (`read_flip` or `read_err`).
    pub fn injects_read_faults(&self) -> bool {
        self.read_flip.num > 0 || self.read_err.num > 0
    }

    /// The configuration of the real shard of a scenario that runs it; `None`
    /// for the toy store. One shard of one, with the hash seed of the forced
    /// tag collision table; RAM only for `MachineKind::Shard`, with a file
    /// for `MachineKind::ShardFile`.
    pub fn shard_config(&self) -> Option<ShardConfig> {
        let (ram_segs, nbuckets, ram_only) = match self.machine {
            MachineKind::Toy => return None,
            MachineKind::Shard { ram_segs, nbuckets } => (ram_segs, nbuckets, true),
            MachineKind::ShardFile {
                ram_segs, nbuckets, ..
            } => (ram_segs, nbuckets, false),
        };
        Some(ShardConfig {
            shard_id: 0,
            ram_segs,
            ram_only,
            nshards: 1,
            hash_seed: COLLIDE_HASH_SEED,
            nbuckets,
            ckpt_d0_bytes: self.ckpt.map_or(CKPT_D0_BYTES, |c| c.d0_bytes),
            ckpt_max_interval_s: self.ckpt.map_or(CKPT_MAX_INTERVAL_S, |c| c.max_interval_s),
            ckpt_pages_per_tick: self.ckpt.map_or(CKPT_PAGES_PER_TICK, |c| c.pages_per_tick),
            no_ttl_classes: false,
        })
    }

    /// The scenario as one seed runs it. With `vary` set, the parameters are drawn
    /// first (`draw_parameters`). With `ckpt` set, `wide_pct` percent of the seeds
    /// (drawn from a stream of their own, so that no other stream depends on it)
    /// have `wide_nbuckets` buckets instead of the scenario's; any other scenario is
    /// returned as it is.
    pub fn for_seed(&self, seed: u64) -> Scenario {
        let mut sc = self.clone();
        if sc.vary {
            sc.draw_parameters(seed);
        }
        let Some(c) = sc.ckpt else {
            return sc;
        };
        if !Rng::new(seed ^ WIDE_MIX).chance(u32::from(c.wide_pct), 100) {
            return sc;
        }
        match &mut sc.machine {
            MachineKind::Toy => {}
            MachineKind::Shard { nbuckets, .. } | MachineKind::ShardFile { nbuckets, .. } => {
                *nbuckets = c.wide_nbuckets;
            }
        }
        // The colliding keys are made for the scenario's own bucket count.
        if self.vary {
            sc.collide_tags = false;
        }
        sc
    }

    /// The parameters of a seed of `all`, each within the range the earlier
    /// scenarios use, from a stream of their own. Clears `vary`: the values drawn
    /// do not depend on the ones replaced, so drawing again changes nothing.
    fn draw_parameters(&mut self, seed: u64) {
        let r = &mut Rng::new(seed ^ ALL_MIX);
        self.vary = false;

        let ram_segs = draw(r, RAM_SEGS_MIN_SSD, 48);
        let ssd_segs = [64, 128, 256][draw(r, 0, 2) as usize];
        self.machine = MachineKind::ShardFile {
            ram_segs,
            nbuckets: COLLIDE_NBUCKETS,
            ssd_segs,
        };
        self.disk_bytes = SEG_BASE + u64::from(ssd_segs) * u64::from(SEG_SIZE);
        self.steps = draw(r, 6, 12) * 10_000;

        self.durable_pct = draw(r, 3, 90) as u8;
        self.get_pct = draw(r, 20, 60) as u8;
        self.delete_pct = draw(r, 4, 10) as u8;
        self.put_pct = draw(r, 25, 98 - u32::from(self.get_pct + self.delete_pct)) as u8;
        let keys = draw(r, 1024, COLD_READ_KEYS_MAX);
        self.keys_per_class = keys - COLLIDE_KEYS_PER_CLASS;
        self.keys_min = self.keys_per_class;
        self.value_min = draw(r, 2 * 1024, 6000);

        self.ttl_pct = draw(r, 10, 90) as u8;
        self.ttl_spread = r.chance(1, 2);
        (self.ttl_max_s, self.clock_jump_max_s) = if self.ttl_spread {
            (172_800, 3_600)
        } else {
            (60, 90)
        };
        self.clock_jump = Chance {
            num: 1,
            den: draw(r, 1_000, 5_000),
        };
        self.close_conn = Chance {
            num: 1,
            den: if r.chance(1, 2) { 50 } else { 2_000 },
        };

        // One seed in eight is a burst: batches of events before a `tick`.
        if r.chance(1, 8) {
            self.batch_max = BURST_BATCH_MAX;
            (self.gap_min_ns, self.gap_max_ns) = (0, 500);
            (self.io_lat_min_ns, self.io_lat_max_ns) = (100_000, 400_000);
        } else {
            self.batch_max = 1;
            (self.gap_min_ns, self.gap_max_ns) = (0, if r.chance(1, 2) { 40_000 } else { 200_000 });
            (self.io_lat_min_ns, self.io_lat_max_ns) =
                (10_000, if r.chance(2, 3) { 90_000 } else { 6_000_000 });
        }

        // A slow read is slower than any ordinary one.
        if self.slow_lat_min_ns <= self.io_lat_max_ns {
            self.slow_lat_min_ns = self.io_lat_max_ns + 1_000_000;
            self.slow_lat_max_ns = self.io_lat_max_ns + 5_000_000;
        }

        if !r.chance(3, 4) {
            self.read_flip = Chance::NEVER;
            self.read_err = Chance::NEVER;
        }

        let keys_min = keys.min(HOT_KEYS_MIN);
        let (recent, head_pct) = (draw(r, 400, 3000), if r.chance(1, 2) { 10 } else { 0 });
        self.hot = r.chance(1, 2).then_some(HotMode {
            seed_pct: 100,
            keys_min,
            recent,
            recent_pct: 80,
            head_pct,
            head_keys: 250,
            clock_jump: Chance {
                num: 1,
                den: HOT_JUMP_EVERY,
            },
            clock_jump_max_s: HOT_JUMP_MAX_S,
        });

        if let Some(d) = &mut self.durable {
            d.crashes_max = draw(r, d.crashes_min, 6);
            d.small_ssd_pct = 10;
            d.small_ssd_segs = CACHE_SSD_SMALL_SSD_SEGS;
            d.heavy_pct = 10;
            d.heavy_durable_pct = 90;
        }
        if let Some(c) = &mut self.ckpt {
            c.d0_bytes = u64::from(draw(r, 1, 16)) * u64::from(SEG_SIZE);
            c.pages_per_tick = draw(r, 1, CKPT_PAGES_PER_TICK);
            c.shutdowns_max = draw(r, c.shutdowns_min, 2);
        }
    }

    /// What `format` needs to create the store of a scenario with a file; `None`
    /// for the other scenarios. The store of a seed is formatted before its first
    /// opening (T-3.5).
    pub fn format_config(&self) -> Option<FormatConfig> {
        match self.machine {
            MachineKind::ShardFile {
                nbuckets, ssd_segs, ..
            } => Some(FormatConfig {
                shard_id: 0,
                nshards: 1,
                ssd_segs,
                nbuckets,
            }),
            MachineKind::Toy | MachineKind::Shard { .. } => None,
        }
    }

    /// True when the scenario sends durable PUT commands and reopens the
    /// machine after crashes (`docs/sim.md` section 7).
    pub fn checks_durable_puts(&self) -> bool {
        let sends_durable_puts = self.put_pct > 0
            && (self.durable_pct > 0
                || self
                    .durable
                    .is_some_and(|d| d.heavy_pct > 0 && d.heavy_durable_pct > 0));
        let reopens = self.crash.num > 0 || self.durable.is_some_and(|d| d.crashes_max > 0);
        sends_durable_puts && reopens
    }
}

/// Bytes of the toy store's file past `SEG_BASE`.
const TOY_LOG_BYTES: u64 = 16 * 1024 * 1024;

/// The toy store without bugs; the gate of stage 1.
fn toy() -> Scenario {
    Scenario {
        name: "toy",
        // A reopen takes a few steps, and its observation one step per key
        // (176 keys). 7 000 steps give a seed about the workload (some 1 860
        // requests) and the crashes during it that 3 000 steps gave before
        // the observation took steps.
        steps: 7_000,
        check_every: CHECK_EVERY,
        check_full_every: CHECK_FULL_EVERY,
        keys_min: 64,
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
        // Values up to well past 512 bytes, so that a log record spans
        // several 512-byte pieces (often two blocks) and a torn write really
        // tears it.
        value_min: 8,
        value_max: 6_000,
        value_small_pct: 0,
        value_small_max: 0,
        ttl_pct: 20,
        ttl_min_s: 1,
        ttl_max_s: 60,
        ttl_spread: false,
        close_conn: Chance { num: 1, den: 50 },
        bad_cmd: Chance::NEVER,
        disk_bytes: SEG_BASE + TOY_LOG_BYTES,
        io_lat_min_ns: 10_000,
        io_lat_max_ns: 90_000,
        // Measured over seeds 0 to 199: about 35 crashes in a seed. About 14
        // come while the workload runs, 6 of them with a durable write in
        // flight; the others come while reopening (1) or observing (20).
        crash: Chance { num: 1, den: 200 },
        // All four fates: lost, torn prefix, torn with holes, and (the rest,
        // 25%) applied whole.
        crash_profile: CrashProfile {
            lose_pct: 25,
            torn_pct: 25,
            holes_pct: 25,
        },
        // About 140 jumps of up to two minutes in a seed: TTLs of 1 to 60
        // seconds expire, though a seed lasts well under one virtual second.
        clock_jump: Chance { num: 1, den: 50 },
        clock_jump_max_s: 120,
        machine: MachineKind::Toy,
        toy_bug: ToyBug::None,
        hot: None,
        durable: None,
        trim_noop: Chance::NEVER,
        sb_fault: Chance::NEVER,
        read_flip: Chance::NEVER,
        read_err: Chance::NEVER,
        read_slow: Chance::NEVER,
        slow_lat_min_ns: 0,
        slow_lat_max_ns: 0,
        batch_max: 1,
        ckpt: None,
        sweep: None,
        vary: false,
    }
}

/// `toy` with a planted bug, and without closing connections midway, so that
/// the first violation of each bug is the invariant `docs/sim.md` section 8
/// names for it.
fn toy_with(name: &'static str, bug: ToyBug) -> Scenario {
    Scenario {
        name,
        close_conn: Chance::NEVER,
        toy_bug: bug,
        ..toy()
    }
}

fn toy_stale_read() -> Scenario {
    toy_with("toy-StaleRead", ToyBug::StaleRead)
}

fn toy_wrong_key() -> Scenario {
    toy_with("toy-WrongKey", ToyBug::WrongKey)
}

fn toy_ack_before_sync() -> Scenario {
    toy_with("toy-AckBeforeSync", ToyBug::AckBeforeSync)
}

fn toy_ignore_ttl() -> Scenario {
    toy_with("toy-IgnoreTtl", ToyBug::IgnoreTtl)
}

fn toy_non_deterministic() -> Scenario {
    toy_with("toy-NonDeterministic", ToyBug::NonDeterministic)
}

/// `ram_segs` of `cache-ram` (`docs/sim.md` section 5).
const CACHE_RAM_SEGS: u32 = 16;
/// Keys of the forced tag collision table, per class.
const COLLIDE_KEYS_PER_CLASS: u32 = (COLLIDE_SETS * COLLIDE_SET_LEN) as u32;
/// Fewest keys of a class in `cache-ram`, collision table included.
const CACHE_RAM_KEYS_MIN: u32 = 64;
/// Most keys of a class in `cache-ram`, collision table included.
const CACHE_RAM_KEYS_MAX: u32 = 4096;

/// Percent of the `cache-ram` seeds in the reading mode (`HotMode`).
const HOT_SEED_PCT: u8 = 40;
/// Fewest keys of a class in that mode, collision table included.
const HOT_KEYS_MIN: u32 = 2048;
/// Keys written last that a GET of that mode picks from.
const HOT_RECENT: u32 = 400;
/// Percent of the GETs of that mode that pick one of them.
const HOT_RECENT_PCT: u8 = 90;
/// Items between two jumps of the clock, on average, in that mode.
const HOT_JUMP_EVERY: u32 = 4_000;
/// Longest jump of the clock in that mode, in seconds.
const HOT_JUMP_MAX_S: u32 = 8;

/// The real shard, RAM only, in the cache group alone (T-2.6): 64 to 4096
/// keys, values mostly of 2 to 8 KiB, a fifth of the PUTs with a TTL, DELETEs,
/// a clock that jumps, forced tag collisions, connections opened and closed,
/// and requests sent wrong on purpose. No disk to speak of and no crash.
fn cache_ram() -> Scenario {
    Scenario {
        name: "cache-ram",
        // A PUT is some 43% of the items and writes about 4.7 KiB, so 40 000
        // items write over 4.5 times the 16 MiB of RAM, and every seed runs
        // the RAM round at least three times (`ram_turns_over_three_times`).
        steps: 40_000,
        check_every: CHECK_EVERY,
        check_full_every: CHECK_FULL_EVERY,
        keys_min: CACHE_RAM_KEYS_MIN - COLLIDE_KEYS_PER_CLASS,
        keys_per_class: CACHE_RAM_KEYS_MAX - COLLIDE_KEYS_PER_CLASS,
        collide_tags: true,
        conns: 8,
        gap_min_ns: 0,
        gap_max_ns: 200_000,
        durable_pct: 0,
        get_pct: 40,
        put_pct: 45,
        delete_pct: 10,
        value_min: 2 * 1024,
        value_max: 8 * 1024,
        // The records of a segment of small values pass `TICK_BUDGET`, so an
        // eviction pass stops halfway and wakes up again.
        value_small_pct: 10,
        value_small_max: 512,
        ttl_pct: 20,
        ttl_min_s: 1,
        ttl_max_s: 60,
        ttl_spread: false,
        close_conn: Chance { num: 1, den: 50 },
        bad_cmd: Chance { num: 1, den: 40 },
        // The shard has no file; the simulated disk only has to exist.
        disk_bytes: SEG_BASE + u64::from(BLOCK),
        io_lat_min_ns: 10_000,
        io_lat_max_ns: 90_000,
        crash: Chance::NEVER,
        crash_profile: CrashProfile {
            lose_pct: 0,
            torn_pct: 0,
            holes_pct: 0,
        },
        // A jump of up to 90 s about every 100 items: TTLs of 1 to 60 seconds
        // run out between the items that read them.
        clock_jump: Chance { num: 1, den: 100 },
        clock_jump_max_s: 90,
        machine: MachineKind::Shard {
            ram_segs: CACHE_RAM_SEGS,
            nbuckets: COLLIDE_NBUCKETS,
        },
        toy_bug: ToyBug::None,
        hot: Some(HotMode {
            seed_pct: HOT_SEED_PCT,
            keys_min: HOT_KEYS_MIN,
            recent: HOT_RECENT,
            recent_pct: HOT_RECENT_PCT,
            head_pct: 0,
            head_keys: 0,
            clock_jump: Chance {
                num: 1,
                den: HOT_JUMP_EVERY,
            },
            clock_jump_max_s: HOT_JUMP_MAX_S,
        }),
        durable: None,
        trim_noop: Chance::NEVER,
        sb_fault: Chance::NEVER,
        read_flip: Chance::NEVER,
        read_err: Chance::NEVER,
        read_slow: Chance::NEVER,
        slow_lat_min_ns: 0,
        slow_lat_max_ns: 0,
        batch_max: 1,
        ckpt: None,
        sweep: None,
        vary: false,
    }
}

/// Name of the scenario of `keep_live`.
const KEEP_LIVE: &str = "keep-live";
/// Most keys of `keep-live`, collision table included: at most 8 KiB each, so
/// at worst some 8 MiB live, and 5 MiB on average, of 16 MiB of RAM.
const KEEP_LIVE_KEYS_MAX: u32 = 1024;

/// `cache-ram` with few keys and mostly overwrites (D-43): the RAM turns over
/// several times on garbage while the live data fits, so no record may get
/// lost.
fn keep_live() -> Scenario {
    Scenario {
        name: KEEP_LIVE,
        keys_min: KEEP_LIVE_KEYS_MAX / 2 - COLLIDE_KEYS_PER_CLASS,
        keys_per_class: KEEP_LIVE_KEYS_MAX - COLLIDE_KEYS_PER_CLASS,
        get_pct: 35,
        put_pct: 58,
        delete_pct: 5,
        hot: None,
        // Batches without a tick, so that a PUT also finds no room and
        // compacts inside `handle`.
        batch_max: 1536,
        close_conn: Chance { num: 1, den: 2000 },
        ..cache_ram()
    }
}

/// `ram_segs` of `durable-basic`.
const DURABLE_BASIC_RAM_SEGS: u32 = 32;
/// Segments of the file of `durable-basic`.
const DURABLE_BASIC_SSD_SEGS: u32 = 256;
/// Segments in stores whose workload reaches `RESERVE_PUT` (14) once 10 are in use.
const DURABLE_BASIC_SMALL_SSD_SEGS: u32 = 24;
/// Most keys of a class in `durable-basic`, collision table included.
const DURABLE_BASIC_KEYS_MAX: u32 = 1024;

/// The real shard with a file, both groups, crashes (T-3.5): half the commands
/// on the durable class, DELETEs on both, values mostly of 2 to 8 KiB so that
/// the D0 segments turn over often, 1 to 5 crashes in a seed with every fate of
/// a pending write, and the two forced modes of `DurableModes`. The other
/// parameters are those of `cache-ram`.
fn durable_basic() -> Scenario {
    Scenario {
        name: "durable-basic",
        steps: 30_000,
        // Gaps of a tenth of the other scenarios: a commit is in flight when the
        // next records arrive, so batches hold several records and one in a few
        // spans two segments.
        gap_max_ns: 40_000,
        durable_pct: 50,
        crash: Chance::NEVER,
        crash_profile: CrashProfile {
            lose_pct: 20,
            torn_pct: 25,
            holes_pct: 25,
        },
        disk_bytes: SEG_BASE + u64::from(DURABLE_BASIC_SSD_SEGS) * u64::from(SEG_SIZE),
        keys_min: CACHE_RAM_KEYS_MIN - COLLIDE_KEYS_PER_CLASS,
        keys_per_class: DURABLE_BASIC_KEYS_MAX - COLLIDE_KEYS_PER_CLASS,
        machine: MachineKind::ShardFile {
            ram_segs: DURABLE_BASIC_RAM_SEGS,
            nbuckets: COLLIDE_NBUCKETS,
            ssd_segs: DURABLE_BASIC_SSD_SEGS,
        },
        hot: None,
        durable: Some(DurableModes {
            crashes_min: 1,
            crashes_max: 5,
            reopen_crash: Chance { num: 1, den: 2 },
            reopen_window: 40,
            straddle: Chance { num: 3, den: 4 },
            straddle_max: 4,
            double: Chance::ALWAYS,
            double_cmds_min: 1,
            double_cmds_max: 8,
            heavy_pct: 15,
            heavy_durable_pct: 90,
            small_ssd_pct: 20,
            small_ssd_segs: DURABLE_BASIC_SMALL_SSD_SEGS,
            inflight_pct: 50,
            inflight_wait: 64,
            inflight_cache_pct: 0,
            inflight_cache_wait: 0,
        }),
        trim_noop: Chance { num: 1, den: 2 },
        ..cache_ram()
    }
}

/// Most keys of a class in `cold-read`, collision table included.
const COLD_READ_KEYS_MAX: u32 = 8192;
/// Fewest keys of a class in `cold-read`'s reading mode, collision table included.
const COLD_READ_HOT_KEYS_MIN: u32 = 6000;
/// Keys written last that a GET of that mode picks from: fewer than the keys.
const COLD_READ_HOT_RECENT: u32 = 2500;

/// The cold read path under injected read faults (T-4.4): `durable-basic` with
/// 60% of the commands on the durable class, a data set that turns the 32 RAM
/// segments over several times so that most durable GETs go to the SSD, 1 to 3 crashes,
/// and every kind of read fault (bit flips, `EIO`, slow reads) on every `Read` of the
/// machine, while `Booting` as well.
///
/// A read fault only strikes a block that no `Read` has read since it was last written
/// (`docs/sim.md` section 4), and the reopening reads whole D0 segments, so after a
/// crash a fault can only fall on what the machine wrote since: hence the
/// high chances.
///
/// Measured over seeds 0 to 23 (`stage4_runner.rs`, `measure_cold_read_rates`; rates are
/// seeds out of 100 that have the element): the RAM turns over 4 to 5 times (mean 4.9);
/// 200 000 steps, 70% GET, 22% PUT, 8% DELETE and 8192 keys per class put 11 900 cold GET
/// reads, 2 400 verification reads and 420 retries in a seed on average, make 5 700
/// hot copies from the new area and send about 180 home (every seed sends some: a hot copy
/// goes home on its second lap of the hot area, and a PUT of its key mostly comes
/// first, hence the write skew `head_pct`: 10% of the writes on the first 500 keys);
/// the faults strike 79% of the seeds while `Booting` and every seed while `Ready`
/// (about 350 flips, 180 `EIO` and 730 slow reads per seed); 1 to 3 crashes, and never
/// `full_ssd`, `ERR_CORRUPT` or a failed retry. One run of a seed
/// takes about 1.6 s of CPU in release, against 0.6 s for `durable-basic`: the RAM has to
/// turn over three times, which takes 200 000 steps. For the same reason the two periodic
/// checks are further apart than in the other scenarios.
fn cold_read() -> Scenario {
    Scenario {
        name: "cold-read",
        steps: 200_000,
        check_every: 2048,
        check_full_every: 32_768,
        durable_pct: 60,
        get_pct: 70,
        put_pct: 22,
        delete_pct: 8,
        keys_min: CACHE_RAM_KEYS_MIN - COLLIDE_KEYS_PER_CLASS,
        keys_per_class: COLD_READ_KEYS_MAX - COLLIDE_KEYS_PER_CLASS,
        hot: Some(HotMode {
            seed_pct: 100,
            keys_min: COLD_READ_HOT_KEYS_MIN,
            recent: COLD_READ_HOT_RECENT,
            recent_pct: 80,
            head_pct: 10,
            head_keys: 500,
            clock_jump: Chance {
                num: 1,
                den: HOT_JUMP_EVERY,
            },
            clock_jump_max_s: HOT_JUMP_MAX_S,
        }),
        durable: Some(DurableModes {
            crashes_min: 1,
            crashes_max: 3,
            small_ssd_pct: 0,
            heavy_pct: 0,
            ..durable_basic()
                .durable
                .expect("durable-basic has the durable modes")
        }),
        trim_noop: Chance { num: 1, den: 2 },
        crash: Chance::NEVER,
        read_flip: Chance { num: 1, den: 20 },
        read_err: Chance { num: 1, den: 40 },
        read_slow: Chance { num: 1, den: 20 },
        slow_lat_min_ns: 1_000_000,
        slow_lat_max_ns: 5_000_000,
        ..durable_basic()
    }
}

/// Batch size limit of `burst`: events fed through `handle` before one `tick`.
const BURST_BATCH_MAX: u32 = 1536;
/// Most keys of a class in `burst`, collision table included.
const BURST_KEYS_MAX: u32 = 4096;
/// Fewest keys of a class in `burst`'s reading mode, collision table included.
const BURST_HOT_KEYS_MIN: u32 = 3000;

/// Write-heavy batched workload that drives emergency eviction inside `handle`
/// (`docs/architecture.md` sections 4.3 and 8.1, `docs/reports/review-T-4.4.md`
/// finding 2): SSD machine with `ram_segs = 32`, mixed small and large values
/// (some segments hold more than 256 records, the tick budget), hot reads on
/// the durable class so hot copies go home, 1 to 3 crashes, and no injected
/// read faults. Connections stay open long enough (`close_conn = 1/2000`) that
/// most durable PUTs are acknowledged.
///
/// Measured over seeds 0 to 23 with temporary counters in `emberkv-core`:
/// durable PUTs acknowledged 170 984 / 233 715 (73.2%); emergency eviction of
/// the cursor in 24/24 seeds (221 total, max 20; cursor on D0: 0/24; cursor
/// recheck after `walk_cursor`: 0/24 in this sample, ~4% over 74 seeds per
/// review), of a parked D0 segment in 24/24 seeds (131 total, max 16), of a
/// queued `RAM_NEW` segment in 24/24 seeds (305 total, max 28), of a queued
/// `RAM_HOT` segment in 9/24 seeds (9 total, max 1), of a queued D0 segment in
/// 0/24 seeds (use `burst-fast` for queued D0 and cursor rechecks); RAM
/// refusals (`urgent_victim == None`) in 1/24 seeds (15 total); hot copies sent
/// home in 19/24 seeds (2827 total, max 331); RAM turned over 4.0 to 5.2 times
/// (mean 4.6); 1 to 3 crashes; `full_ssd` 0/24; `ssd_reads_get` 14 509,
/// `ssd_reads_verify` 30 626, `recover_verify_reads` 742 (9/24 seeds),
/// `ram_to_hot` 73 980.
fn burst() -> Scenario {
    Scenario {
        name: "burst",
        steps: 65_000,
        check_every: 4096,
        check_full_every: 32_768,
        batch_max: BURST_BATCH_MAX,
        ckpt: None,
        gap_min_ns: 0,
        gap_max_ns: 500,
        io_lat_min_ns: 100_000,
        io_lat_max_ns: 400_000,
        durable_pct: 35,
        get_pct: 40,
        put_pct: 55,
        delete_pct: 5,
        value_min: 6000,
        value_max: 8192,
        value_small_pct: 20,
        value_small_max: 256,
        close_conn: Chance { num: 1, den: 2_000 },
        keys_min: CACHE_RAM_KEYS_MIN - COLLIDE_KEYS_PER_CLASS,
        keys_per_class: BURST_KEYS_MAX - COLLIDE_KEYS_PER_CLASS,
        hot: Some(HotMode {
            seed_pct: 100,
            keys_min: BURST_HOT_KEYS_MIN,
            recent: 1000,
            recent_pct: 80,
            head_pct: 25,
            head_keys: 250,
            clock_jump: Chance {
                num: 1,
                den: HOT_JUMP_EVERY,
            },
            clock_jump_max_s: HOT_JUMP_MAX_S,
        }),
        durable: Some(DurableModes {
            crashes_min: 1,
            crashes_max: 3,
            small_ssd_pct: 0,
            heavy_pct: 0,
            ..durable_basic()
                .durable
                .expect("durable-basic has the durable modes")
        }),
        trim_noop: Chance { num: 1, den: 2 },
        crash: Chance::NEVER,
        read_flip: Chance::NEVER,
        read_err: Chance::NEVER,
        read_slow: Chance::NEVER,
        slow_lat_min_ns: 0,
        slow_lat_max_ns: 0,
        ..durable_basic()
    }
}

/// Companion to `burst` with the review's second parameter set (`io_lat` 10 to
/// 90 us, up to 8192 keys per class, `hot.keys_min = 6000`), keeping
/// `close_conn = 1/2000`. Shorter I/O latency leaves fewer uncommitted durable
/// writes in flight when emergency eviction runs, reaching queued D0 segments,
/// D0 cursors, and cursor rechecks after `walk_cursor`. Kept alongside `burst`
/// because queued `RAM_HOT` segments and hot copies sent home drop to 0/24 here.
///
/// Measured over seeds 0 to 23 with temporary counters in `emberkv-core`:
/// durable PUTs acknowledged 166 200 / 181 002 (91.8%); emergency eviction of
/// the cursor in 24/24 seeds (179 total, max 24; cursor on D0: 12/24, 24 total;
/// cursor recheck after `walk_cursor`: 10/24 seeds, 14 total, max 3), of a
/// parked D0 segment in 23/24 seeds (64 total, max 7), of a queued `RAM_NEW`
/// segment in 24/24 seeds (109 total, max 10), of a queued `RAM_HOT` segment in
/// 0/24 seeds, of a queued D0 segment in 3/24 seeds (4 total, max 2); RAM
/// refusals 0/24; hot copies sent home 0/24; RAM turned over 2.6 to 4.7 times
/// (mean 3.6); 1 to 3 crashes; `full_ssd` 0/24; `ssd_reads_get` 6366,
/// `ssd_reads_verify` 21 827, `recover_verify_reads` 133 (6/24 seeds),
/// `ram_to_hot` 47 669.
fn burst_fast() -> Scenario {
    let base = burst();
    Scenario {
        name: "burst-fast",
        io_lat_min_ns: 10_000,
        io_lat_max_ns: 90_000,
        keys_per_class: COLD_READ_KEYS_MAX - COLLIDE_KEYS_PER_CLASS,
        hot: base.hot.map(|h| HotMode {
            keys_min: COLD_READ_HOT_KEYS_MIN,
            ..h
        }),
        ..base
    }
}

/// `ram_segs` of `cache-ssd`.
const CACHE_SSD_RAM_SEGS: u32 = 32;
/// Segments of the file of `cache-ssd`.
const CACHE_SSD_SSD_SEGS: u32 = 64;
/// Segments of the store of the small-SSD seeds of `cache-ssd`.
const CACHE_SSD_SMALL_SSD_SEGS: u32 = 24;
/// Fewest keys of a class in `cache-ssd`, collision table included (raised
/// under D-44 so the working set exceeds the RAM fit budget and genuinely
/// exercises SSD cache admission, expiry, eviction and reinsertion).
const CACHE_SSD_KEYS_MIN: u32 = 5024;
/// Most keys of a class in `cache-ssd`, collision table included (D-44).
const CACHE_SSD_KEYS_MAX: u32 = 6024;
/// Fewest keys of a class in `cache-ssd`'s reading mode, collision table included.
const CACHE_SSD_HOT_KEYS_MIN: u32 = 5024;

/// Cache streams on the SSD (T-5.5): starting parameters from the contract table in
/// `docs/stages/stage-5.md`. `ram_segs = 32`, `ssd_segs = 64` (24 in the small-SSD
/// seeds), durable commands at 3% so D0 does not crowd out the C streams, banded TTLs
/// from 1 s to 2 days, large clock jumps, read faults, and crashes.
///
/// It was the default scenario in stage 5. The values were tuned with the
/// measuring test in `tests/stage5_runner.rs`; the measured rates are in the comment above
/// `SEEDS` there.
fn cache_ssd() -> Scenario {
    Scenario {
        name: "cache-ssd",
        steps: 90_000,
        check_every: 512,
        check_full_every: 32_768,
        io_lat_max_ns: 6_000_000,
        value_min: 6000,
        keys_min: CACHE_SSD_KEYS_MIN - COLLIDE_KEYS_PER_CLASS,
        keys_per_class: CACHE_SSD_KEYS_MAX - COLLIDE_KEYS_PER_CLASS,
        durable_pct: 3,
        get_pct: 30,
        put_pct: 66,
        delete_pct: 4,
        ttl_pct: 90,
        ttl_min_s: 1,
        ttl_max_s: 172_800,
        ttl_spread: true,
        clock_jump: Chance { num: 1, den: 3_000 },
        clock_jump_max_s: 3_600,
        disk_bytes: SEG_BASE + u64::from(CACHE_SSD_SSD_SEGS) * u64::from(SEG_SIZE),
        machine: MachineKind::ShardFile {
            ram_segs: CACHE_SSD_RAM_SEGS,
            nbuckets: COLLIDE_NBUCKETS,
            ssd_segs: CACHE_SSD_SSD_SEGS,
        },
        hot: Some(HotMode {
            seed_pct: 50,
            keys_min: CACHE_SSD_HOT_KEYS_MIN,
            recent: 4500,
            recent_pct: 90,
            head_pct: 0,
            head_keys: 0,
            clock_jump: Chance { num: 1, den: 2_000 },
            clock_jump_max_s: 1_800,
        }),
        durable: Some(DurableModes {
            crashes_min: 1,
            crashes_max: 3,
            reopen_crash: Chance { num: 1, den: 2 },
            reopen_window: 40,
            straddle: Chance { num: 1, den: 2 },
            straddle_max: 2,
            double: Chance { num: 1, den: 2 },
            double_cmds_min: 1,
            double_cmds_max: 6,
            small_ssd_pct: 15,
            small_ssd_segs: CACHE_SSD_SMALL_SSD_SEGS,
            heavy_pct: 0,
            inflight_pct: 50,
            inflight_wait: 64,
            inflight_cache_pct: 60,
            inflight_cache_wait: 8_000,
            ..durable_basic()
                .durable
                .expect("durable-basic has the durable modes")
        }),
        trim_noop: Chance { num: 1, den: 2 },
        crash: Chance::NEVER,
        read_flip: Chance { num: 1, den: 20 },
        read_err: Chance { num: 1, den: 40 },
        read_slow: Chance { num: 1, den: 20 },
        slow_lat_min_ns: 1_000_000,
        slow_lat_max_ns: 5_000_000,
        ..durable_basic()
    }
}

/// Frequent checkpoints under write traffic, plus interrupted shutdowns and warm reopens.
fn ckpt() -> Scenario {
    let base = cache_ssd();
    Scenario {
        name: "ckpt",
        sb_fault: Chance { num: 1, den: 4 },
        steps: 100_000,
        keys_min: 8192,
        keys_per_class: 8192,
        collide_tags: false,
        durable_pct: 25,
        put_pct: 60,
        delete_pct: 10,
        ttl_min_s: 600,
        disk_bytes: SEG_BASE + 128 * u64::from(SEG_SIZE),
        machine: MachineKind::ShardFile {
            ram_segs: 32,
            nbuckets: 1024,
            ssd_segs: 128,
        },
        hot: None,
        durable: Some(DurableModes {
            crashes_min: 1,
            crashes_max: 4,
            // The crash modes of this stage target checkpoints and warm starts.
            reopen_crash: Chance::NEVER,
            straddle: Chance::NEVER,
            small_ssd_pct: 0,
            inflight_pct: 0,
            inflight_cache_pct: 0,
            ..base.durable.expect("cache-ssd has the durable modes")
        }),
        ckpt: Some(CkptModes {
            d0_bytes: 48 * 1024,
            max_interval_s: 1,
            pages_per_tick: 1,
            wide_pct: 30,
            // Leave pages to copy after the first WriteDone and its tick.
            wide_nbuckets: 20_480,
            aim_pct: 80,
            // A previous reopen can spend over 16,384 steps observing keys.
            aim_wait: 26_000,
            shutdowns_min: 1,
            shutdowns_max: 2,
            shutdown_crash_pct: 45,
            warm_crash_pct: 30,
            warm_crash_window: 30,
        }),
        // Above `io_lat_max_ns`: a slow read outlasts every ordinary one.
        slow_lat_min_ns: 7_000_000,
        slow_lat_max_ns: 12_000_000,
        ..base
    }
}

/// Segments of the file of `cleaner`.
const CLEANER_SSD_SEGS: u32 = 64;
/// Keys of a class in `cleaner`, collision table included: with values of about
/// 4.7 KiB some 35 MiB of the durable class live, more than the 32 MiB of RAM
/// and most of what the SSD holds for durable records.
const CLEANER_KEYS: u32 = 9000;

/// Continuous sweeping under crashes (T-7.5): 64 SSD segments, `ram_segs = 32`,
/// mostly overwrites of the durable class with values mostly of 2 to 8 KiB, about
/// four times the file written by the durable class, slow reads, bit flips and
/// read errors, checkpoints every 4 MiB of D0, 2 to 6 crashes aimed at the
/// steps of the sweep and of the checkpoint, and `rec_live` forced wrong.
fn cleaner() -> Scenario {
    Scenario {
        name: "cleaner",
        sb_fault: Chance { num: 1, den: 4 },
        steps: 120_000,
        check_every: 2048,
        check_full_every: 32_768,
        durable_pct: 90,
        get_pct: 35,
        put_pct: 55,
        delete_pct: 8,
        keys_min: CLEANER_KEYS - COLLIDE_KEYS_PER_CLASS,
        keys_per_class: CLEANER_KEYS - COLLIDE_KEYS_PER_CLASS,
        ttl_pct: 10,
        clock_jump: Chance { num: 1, den: 4_000 },
        clock_jump_max_s: 30,
        disk_bytes: SEG_BASE + u64::from(CLEANER_SSD_SEGS) * u64::from(SEG_SIZE),
        machine: MachineKind::ShardFile {
            ram_segs: RAM_SEGS_MIN_SSD,
            nbuckets: COLLIDE_NBUCKETS,
            ssd_segs: CLEANER_SSD_SEGS,
        },
        durable: Some(DurableModes {
            crashes_min: 2,
            crashes_max: 6,
            straddle: Chance { num: 1, den: 4 },
            straddle_max: 1,
            double: Chance { num: 1, den: 2 },
            small_ssd_pct: 0,
            heavy_pct: 0,
            ..durable_basic()
                .durable
                .expect("durable-basic has the durable modes")
        }),
        read_flip: Chance { num: 1, den: 20 },
        read_err: Chance { num: 1, den: 40 },
        read_slow: Chance { num: 1, den: 20 },
        slow_lat_min_ns: 1_000_000,
        slow_lat_max_ns: 5_000_000,
        ckpt: Some(CkptModes {
            d0_bytes: 4 * u64::from(SEG_SIZE),
            max_interval_s: 1,
            pages_per_tick: 1,
            wide_pct: 0,
            wide_nbuckets: COLLIDE_NBUCKETS,
            aim_pct: 25,
            aim_wait: 4_000,
            shutdowns_min: 0,
            shutdowns_max: 1,
            shutdown_crash_pct: 25,
            warm_crash_pct: 25,
            warm_crash_window: 40,
        }),
        sweep: Some(SweepModes {
            aim_pct: 70,
            aim_wait: 20_000,
            pre_sweep: Chance { num: 1, den: 40 },
            skew: Chance { num: 1, den: 2_000 },
        }),
        ..durable_basic()
    }
}

/// Every fault and every feature at once (T-7.5): `cleaner` with both classes,
/// and the parameters of each seed drawn by `Scenario::draw_parameters`.
fn all() -> Scenario {
    let base = cleaner();
    Scenario {
        name: "all",
        vary: true,
        ckpt: base.ckpt.map(|c| CkptModes {
            wide_pct: 20,
            wide_nbuckets: 16_384,
            ..c
        }),
        ..base
    }
}

/// A uniform draw from `lo..=hi`; `lo` when the range is empty.
fn draw(rng: &mut Rng, lo: u32, hi: u32) -> u32 {
    lo + rng.below(u64::from(hi.saturating_sub(lo)) + 1) as u32
}

/// Every scenario, in the order `scenario_names` lists them.
const SCENARIOS: &[fn() -> Scenario] = &[
    toy,
    toy_stale_read,
    toy_wrong_key,
    toy_ack_before_sync,
    toy_ignore_ttl,
    toy_non_deterministic,
    cache_ram,
    durable_basic,
    cold_read,
    burst,
    burst_fast,
    cache_ssd,
    ckpt,
    cleaner,
    all,
    keep_live,
];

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
        assert_eq!(DEFAULT_SCENARIO, "all");
        let toy = scenario("toy").expect("toy exists");
        assert_eq!(toy.name, "toy");
        assert_eq!(scenario("khong-co"), None);
        assert_eq!(scenario(""), None);
        assert_eq!(scenario("TOY"), None);
        assert!(scenario(DEFAULT_SCENARIO).is_some());
        assert_eq!(
            scenario_names(),
            vec![
                "toy",
                "toy-StaleRead",
                "toy-WrongKey",
                "toy-AckBeforeSync",
                "toy-IgnoreTtl",
                "toy-NonDeterministic",
                "cache-ram",
                "durable-basic",
                "cold-read",
                "burst",
                "burst-fast",
                "cache-ssd",
                "ckpt",
                "cleaner",
                "all",
                "keep-live",
            ]
        );
    }

    // toy: both classes, connections close and open, crashes with all four
    // fates, 20% of PUTs with a TTL of 1 to 60 seconds, wall clock jumps.
    #[test]
    fn toy_parameters() {
        let toy = scenario("toy").expect("toy exists");
        assert!(toy.durable_pct > 0 && toy.durable_pct < 100);
        assert!(toy.put_pct > 0 && toy.get_pct > 0 && toy.delete_pct > 0);
        assert!(toy.close_conn.num > 0);
        assert!(toy.crash.num > 0 && toy.crash.num < toy.crash.den);
        let p = toy.crash_profile;
        assert!(p.lose_pct > 0 && p.torn_pct > 0 && p.holes_pct > 0);
        assert!(u32::from(p.lose_pct) + u32::from(p.torn_pct) + u32::from(p.holes_pct) < 100);
        assert_eq!(toy.ttl_pct, 20);
        assert_eq!((toy.ttl_min_s, toy.ttl_max_s), (1, 60));
        assert!(toy.clock_jump.num > 0);
        // A jump can expire the longest TTL.
        assert!(toy.clock_jump_max_s > toy.ttl_max_s);
        // A record can span more than one 512-byte piece.
        assert!(toy.value_max > 512);
        assert_eq!(toy.toy_bug, ToyBug::None);
        assert!(toy.steps > 0);
    }

    // toy-*: toy with the bug and without closing connections; nothing else differs.
    #[test]
    fn toy_bug_scenarios() {
        let toy = scenario("toy").expect("toy exists");
        let bugs = [
            ("toy-StaleRead", ToyBug::StaleRead),
            ("toy-WrongKey", ToyBug::WrongKey),
            ("toy-AckBeforeSync", ToyBug::AckBeforeSync),
            ("toy-IgnoreTtl", ToyBug::IgnoreTtl),
            ("toy-NonDeterministic", ToyBug::NonDeterministic),
        ];
        for (name, bug) in bugs {
            let s = scenario(name).expect("exists");
            assert_eq!(s.toy_bug, bug);
            assert_eq!(s.close_conn, Chance::NEVER);
            let back = Scenario {
                name: "toy",
                close_conn: toy.close_conn,
                toy_bug: ToyBug::None,
                ..s
            };
            assert_eq!(back, toy, "{name}");
        }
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
            assert!(s.keys_min > 0 && s.keys_min <= s.keys_per_class, "{name}");
            assert!(s.value_small_pct <= 100, "{name}");
            assert!(s.value_small_max as usize <= VAL_MAX, "{name}");
            assert!(s.bad_cmd.den > 0, "{name}");
            // A shard scenario collides tags only under the table's hash seed
            // and bucket count.
            assert_eq!(
                s.shard_config().is_some(),
                s.machine != MachineKind::Toy,
                "{name}"
            );
            if let Some(cfg) = s.shard_config() {
                if s.collide_tags {
                    assert_eq!(cfg.nbuckets, COLLIDE_NBUCKETS, "{name}");
                }
                assert_eq!(cfg.hash_seed, COLLIDE_HASH_SEED, "{name}");
                assert!(cfg.nshards == 1 && cfg.shard_id == 0, "{name}");
                assert_eq!(
                    cfg.ram_only,
                    matches!(s.machine, MachineKind::Shard { .. }),
                    "{name}"
                );
            }
            assert!(s.check_every > 0, "{name}");
            assert!(s.batch_max >= 1, "{name}");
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

    // cache-ram (T-2.6): the real shard with `ram_only`, `ram_segs = 16`, 64
    // buckets and the hash seed of the collision table; the cache group alone;
    // 64 to 4096 keys; values mostly of 2 to 8 KiB; 20% of the PUTs with a TTL of
    // 1 to 60 seconds; DELETEs; clock jumps; closing connections; wrong
    // requests; no crash.
    #[test]
    fn cache_ram_parameters() {
        let s = scenario("cache-ram").expect("cache-ram exists");
        assert_eq!(
            s.machine,
            MachineKind::Shard {
                ram_segs: 16,
                nbuckets: 64
            }
        );
        let cfg = s.shard_config().expect("a shard scenario");
        assert_eq!(
            (cfg.shard_id, cfg.nshards, cfg.ram_segs, cfg.nbuckets),
            (0, 1, 16, 64)
        );
        assert!(cfg.ram_only);
        assert_eq!(cfg.hash_seed, COLLIDE_HASH_SEED);
        assert_eq!(s.durable_pct, 0, "the cache group alone");
        assert!(s.collide_tags);
        // The key set of a seed is 64 to 4096 keys, the collision table included.
        let table = (COLLIDE_SETS * COLLIDE_SET_LEN) as u32;
        assert_eq!(s.keys_min + table, 64);
        assert_eq!(s.keys_per_class + table, 4096);
        assert!(s.get_pct > 0 && s.put_pct > 0 && s.delete_pct > 0);
        assert!(u32::from(s.get_pct) + u32::from(s.put_pct) + u32::from(s.delete_pct) < 100);
        // Most values are of 2 to 8 KiB.
        assert_eq!((s.value_min, s.value_max), (2 * 1024, 8 * 1024));
        assert!(s.value_small_pct > 0 && s.value_small_pct <= 20);
        assert!(s.value_small_max < s.value_min);
        assert_eq!(s.ttl_pct, 20);
        assert_eq!((s.ttl_min_s, s.ttl_max_s), (1, 60));
        assert!(s.clock_jump.num > 0 && s.clock_jump_max_s > s.ttl_max_s);
        assert!(s.close_conn.num > 0 && s.bad_cmd.num > 0);
        assert_eq!(s.crash.num, 0, "no crash");
        assert_eq!(s.check_every, CHECK_EVERY);
        assert_eq!(s.toy_bug, ToyBug::None);
        // Other scenarios are the toy store.
        assert_eq!(scenario("toy").expect("exists").shard_config(), None);
    }

    // T-2.6 review, finding 3: a share of the `cache-ram` seeds read the keys
    // they wrote last and keep the clock nearly still, so that records are read
    // again before eviction, the hot area fills and evicts, and records with a
    // TTL are copied into it. No other scenario has the mode.
    #[test]
    fn cache_ram_has_a_reading_mode() {
        let s = scenario("cache-ram").expect("cache-ram exists");
        let h = s.hot.expect("a reading mode");
        assert!(h.seed_pct > 0 && h.seed_pct < 100);
        assert!(h.recent > 0 && h.recent_pct > 50 && h.recent_pct <= 100);
        // Few keys are overwritten before their segment goes: many keys.
        assert!(h.keys_min >= 2048 && h.keys_min <= s.keys_per_class + COLLIDE_KEYS_PER_CLASS);
        // The clock jumps less often and by less than a TTL is long.
        assert!(h.clock_jump.num > 0);
        assert!(
            u64::from(h.clock_jump.num) * u64::from(s.clock_jump.den)
                < u64::from(s.clock_jump.num) * u64::from(h.clock_jump.den)
        );
        assert!(h.clock_jump_max_s > 0 && h.clock_jump_max_s < s.ttl_max_s);
        // Only the scenarios with the mode have it: `cache-ram`, `cold-read`, `burst`, `burst-fast`, and `cache-ssd`.
        for name in scenario_names() {
            // `all` draws its mode per seed.
            if !["cache-ram", "cold-read", "burst", "burst-fast", "cache-ssd"].contains(&name) {
                assert_eq!(scenario(name).expect("exists").hot, None, "{name}");
            }
        }
    }

    // durable-basic (T-3.5): the real shard with a file, `shard_id` 0 of 1,
    // `ram_segs` 32, 256 SSD segments, 64 buckets and the hash seed of the
    // collision table; half the commands on the durable class, DELETEs on both;
    // values mostly of 2 to 8 KiB; 1 to 5 crashes with all four fates; both forced
    // modes, the double crash with a chance of at least a half; `Trim` without effect.
    #[test]
    fn durable_basic_parameters() {
        let s = scenario("durable-basic").expect("durable-basic exists");
        assert_eq!(s.name, "durable-basic");
        assert_eq!(
            s.machine,
            MachineKind::ShardFile {
                ram_segs: 32,
                nbuckets: 64,
                ssd_segs: 256
            }
        );
        let cfg = s.shard_config().expect("a shard scenario");
        assert_eq!(
            (cfg.shard_id, cfg.nshards, cfg.ram_segs, cfg.nbuckets),
            (0, 1, 32, 64)
        );
        assert!(!cfg.ram_only);
        assert_eq!(cfg.hash_seed, COLLIDE_HASH_SEED);
        let f = s.format_config().expect("a scenario with a file");
        assert_eq!(
            f,
            FormatConfig {
                shard_id: 0,
                nshards: 1,
                ssd_segs: 256,
                nbuckets: 64
            }
        );
        assert_eq!(s.disk_bytes, SEG_BASE + 256 * u64::from(SEG_SIZE));
        assert_eq!(s.durable_pct, 50);
        assert!(s.collide_tags);
        assert!(s.get_pct > 0 && s.put_pct > 0 && s.delete_pct > 0);
        assert_eq!((s.value_min, s.value_max), (2 * 1024, 8 * 1024));
        assert!(s.value_small_pct > 0 && s.value_small_pct <= 20);
        assert!(s.ttl_pct > 0 && s.close_conn.num > 0 && s.bad_cmd.num > 0);
        assert!(s.clock_jump.num > 0);
        assert_eq!(s.hot, None);
        let p = s.crash_profile;
        assert!(p.lose_pct > 0 && p.torn_pct > 0 && p.holes_pct > 0);
        assert!(u32::from(p.lose_pct) + u32::from(p.torn_pct) + u32::from(p.holes_pct) < 100);
        let d = s.durable.expect("the durable modes");
        assert_eq!((d.crashes_min, d.crashes_max), (1, 5));
        assert!(d.straddle.num > 0 && d.straddle_max > 0);
        // The double crash comes after at least a half of the straddling crashes.
        assert!(2 * d.double.num >= d.double.den);
        assert_eq!((d.double_cmds_min, d.double_cmds_max), (1, 8));
        assert!(d.reopen_crash.num > 0 && d.reopen_window > 0);
        assert!(s.trim_noop.num > 0);
        // Shard scenarios with durable crashes also exercise lost Trims.
        for name in scenario_names() {
            let other = scenario(name).expect("exists");
            if ![
                "durable-basic",
                "cold-read",
                "burst",
                "burst-fast",
                "cache-ssd",
                "ckpt",
                "cleaner",
                "all",
                "keep-live",
            ]
            .contains(&name)
            {
                assert_eq!(other.durable, None, "{name}");
                assert_eq!(other.trim_noop, Chance::NEVER, "{name}");
            }
        }
    }

    // cold-read (T-4.4): `durable-basic` with 60% durable commands, 8 192 keys at most, a
    // reading mode in every seed, 1 to 3 crashes, and read faults on every read: flips,
    // `EIO` and slow reads. The other scenarios inject nothing.
    #[test]
    fn cold_read_parameters() {
        let s = scenario("cold-read").expect("cold-read exists");
        assert_eq!(s.name, "cold-read");
        assert_eq!(
            s.machine,
            MachineKind::ShardFile {
                ram_segs: 32,
                nbuckets: 64,
                ssd_segs: 256
            }
        );
        assert_eq!(s.format_config().expect("a file").ssd_segs, 256);
        assert_eq!((s.steps, s.check_every), (200_000, 2048));
        assert_eq!(
            (s.durable_pct, s.get_pct, s.put_pct, s.delete_pct),
            (60, 70, 22, 8)
        );
        assert_eq!((s.value_min, s.value_max), (2 * 1024, 8 * 1024));
        assert_eq!(s.value_small_pct, 10);
        assert_eq!(s.keys_per_class + COLLIDE_KEYS_PER_CLASS, 8192);
        assert!(s.collide_tags);
        let h = s.hot.expect("a reading mode");
        assert_eq!(h.seed_pct, 100);
        assert!(h.recent > 0 && h.recent < h.keys_min);
        assert_eq!((h.head_pct, h.head_keys), (10, 500));
        assert_eq!(
            (s.read_flip, s.read_err, s.read_slow),
            (
                Chance { num: 1, den: 20 },
                Chance { num: 1, den: 40 },
                Chance { num: 1, den: 20 }
            )
        );
        assert!(s.injects_read_faults());
        assert_eq!(
            (s.slow_lat_min_ns, s.slow_lat_max_ns),
            (1_000_000, 5_000_000)
        );
        assert!(s.slow_lat_min_ns > s.io_lat_max_ns);
        let d = s.durable.expect("the durable modes");
        assert_eq!((d.crashes_min, d.crashes_max), (1, 3));
        assert_eq!((d.small_ssd_pct, d.heavy_pct), (0, 0));
        assert_eq!(s.crash, Chance::NEVER);
        assert_eq!(s.trim_noop, Chance { num: 1, den: 2 });
        assert!(s.checks_durable_puts());
        // Every other scenario without read faults injects none and has no slow read.
        for name in scenario_names() {
            if !["cold-read", "cache-ssd", "ckpt", "cleaner", "all"].contains(&name) {
                let o = scenario(name).expect("exists");
                assert!(!o.injects_read_faults(), "{name}");
                assert_eq!(o.read_slow, Chance::NEVER, "{name}");
            }
        }
    }

    #[test]
    fn burst_parameters() {
        let s = scenario("burst").expect("burst exists");
        assert!(s.batch_max > 1);
        assert_eq!(
            s.machine,
            MachineKind::ShardFile {
                ram_segs: 32,
                nbuckets: 64,
                ssd_segs: 256
            }
        );
        assert_eq!(s.close_conn, Chance { num: 1, den: 2_000 });
        assert!(s.put_pct > s.get_pct);
        assert!(s.value_small_pct > 0 && s.value_small_pct < 100);
        assert!(s.value_small_max < s.value_min);
        assert!(s.hot.is_some());
        let d = s.durable.expect("the durable modes");
        assert_eq!((d.crashes_min, d.crashes_max), (1, 3));
        assert!(!s.injects_read_faults());
        assert_eq!(s.read_slow, Chance::NEVER);
        assert!(s.checks_durable_puts());
        // All older scenarios keep single-event stepping.
        for name in scenario_names() {
            if !["burst", "burst-fast", "keep-live"].contains(&name) {
                assert_eq!(scenario(name).expect("exists").batch_max, 1, "{name}");
            }
        }
    }

    #[test]
    fn burst_fast_parameters() {
        let b = scenario("burst").expect("burst exists");
        let s = scenario("burst-fast").expect("burst-fast exists");
        assert_eq!(s.name, "burst-fast");
        assert_eq!(s.batch_max, b.batch_max);
        assert_eq!(s.close_conn, Chance { num: 1, den: 2_000 });
        assert_eq!((s.io_lat_min_ns, s.io_lat_max_ns), (10_000, 90_000));
        assert_eq!(s.keys_per_class + COLLIDE_KEYS_PER_CLASS, 8192);
        let h = s.hot.expect("hot mode");
        assert_eq!(h.keys_min, 6000);
        assert_eq!(s.machine, b.machine);
        assert_eq!(s.durable, b.durable);
        assert!(!s.injects_read_faults());
        assert_eq!(s.read_slow, Chance::NEVER);
        assert!(s.checks_durable_puts());
    }

    // cache-ssd (T-5.5): parameters equal the table in `docs/stages/stage-5.md`, as tuned by
    // the measuring test in `tests/stage5_runner.rs`.
    #[test]
    fn cache_ssd_parameters() {
        let s = scenario("cache-ssd").expect("cache-ssd exists");
        assert_eq!(s.name, "cache-ssd");
        assert_eq!(
            s.machine,
            MachineKind::ShardFile {
                ram_segs: 32,
                nbuckets: COLLIDE_NBUCKETS,
                ssd_segs: 64
            }
        );
        let cfg = s.shard_config().expect("a shard scenario");
        assert_eq!(
            (cfg.shard_id, cfg.nshards, cfg.ram_segs, cfg.nbuckets),
            (0, 1, 32, COLLIDE_NBUCKETS)
        );
        assert!(!cfg.ram_only);
        assert_eq!(cfg.hash_seed, COLLIDE_HASH_SEED);
        assert_eq!(s.format_config().expect("a file").ssd_segs, 64);
        assert_eq!(s.disk_bytes, SEG_BASE + 64 * u64::from(SEG_SIZE));
        assert!(s.collide_tags);
        assert_eq!((s.steps, s.check_every), (90_000, 512));
        assert_eq!(
            (s.durable_pct, s.get_pct, s.put_pct, s.delete_pct),
            (3, 30, 66, 4)
        );
        assert_eq!((s.value_min, s.value_max), (6000, 8 * 1024));
        assert_eq!((s.io_lat_min_ns, s.io_lat_max_ns), (10_000, 6_000_000));
        assert_eq!((s.value_small_pct, s.value_small_max), (10, 512));
        assert_eq!(s.keys_min + COLLIDE_KEYS_PER_CLASS, 5024);
        assert_eq!(s.keys_per_class + COLLIDE_KEYS_PER_CLASS, 6024);
        assert_eq!(s.ttl_pct, 90);
        assert_eq!((s.ttl_min_s, s.ttl_max_s), (1, 172_800));
        assert!(s.ttl_spread);
        assert_eq!(s.clock_jump, Chance { num: 1, den: 3_000 });
        assert_eq!(s.clock_jump_max_s, 3_600);
        let h = s.hot.expect("HotMode");
        assert_eq!(h.seed_pct, 50);
        assert_eq!(h.keys_min, 5024);
        assert_eq!((h.recent, h.recent_pct), (4500, 90));
        assert_eq!((h.head_pct, h.head_keys), (0, 0));
        assert_eq!(h.clock_jump, Chance { num: 1, den: 2_000 });
        assert_eq!(h.clock_jump_max_s, 1_800);
        assert_eq!(
            (s.read_flip, s.read_err, s.read_slow),
            (
                Chance { num: 1, den: 20 },
                Chance { num: 1, den: 40 },
                Chance { num: 1, den: 20 }
            )
        );
        assert_eq!(
            (s.slow_lat_min_ns, s.slow_lat_max_ns),
            (1_000_000, 5_000_000)
        );
        let d = s.durable.expect("DurableModes");
        assert_eq!((d.crashes_min, d.crashes_max), (1, 3));
        assert_eq!(
            (d.reopen_crash, d.reopen_window),
            (Chance { num: 1, den: 2 }, 40)
        );
        assert_eq!((d.straddle, d.straddle_max), (Chance { num: 1, den: 2 }, 2));
        assert_eq!(d.double, Chance { num: 1, den: 2 });
        assert_eq!((d.double_cmds_min, d.double_cmds_max), (1, 6));
        assert_eq!((d.small_ssd_pct, d.small_ssd_segs), (15, 24));
        assert_eq!(d.heavy_pct, 0);
        assert_eq!((d.inflight_pct, d.inflight_wait), (50, 64));
        assert_eq!((d.inflight_cache_pct, d.inflight_cache_wait), (60, 8_000));
        assert_eq!(s.trim_noop, Chance { num: 1, den: 2 });
        assert_eq!(s.crash, Chance::NEVER);
        assert!(s.checks_durable_puts());
        // The SSD cache and checkpoint workloads spread TTLs across the C streams.
        for name in scenario_names() {
            assert_eq!(
                scenario(name).expect("exists").ttl_spread,
                ["cache-ssd", "ckpt"].contains(&name),
                "{name}"
            );
        }
    }

    // T-7.5, acceptance 1: `cleaner`.
    #[test]
    fn cleaner_parameters() {
        let s = scenario("cleaner").expect("cleaner exists");
        assert_eq!(
            s.machine,
            MachineKind::ShardFile {
                ram_segs: 32,
                nbuckets: 64,
                ssd_segs: 64
            }
        );
        assert!(s.durable_pct >= 80 && s.put_pct > s.get_pct);
        assert_eq!((s.value_min, s.value_max), (2 * 1024, 8 * 1024));
        assert!(s.injects_read_faults() && s.read_slow.num > 0);
        // The data does not fit in RAM.
        let live = u64::from(s.keys_min) * u64::from(s.value_min + s.value_max) / 2;
        assert!(live > 32 * u64::from(SEG_SIZE));
        let sw = s.sweep.expect("the sweep modes");
        assert!(sw.aim_pct > 0 && sw.pre_sweep.num > 0 && sw.skew.num > 0);
        assert!(s.ckpt.is_some() && s.checks_durable_puts());
        for name in scenario_names() {
            if !["cleaner", "all"].contains(&name) {
                assert_eq!(scenario(name).expect("exists").sweep, None, "{name}");
            }
        }
    }

    // T-7.5, acceptance 2: `all` draws its parameters by seed.
    #[test]
    fn all_draws_its_parameters_by_seed() {
        let all = scenario("all").expect("all exists");
        let mut ssd = std::collections::BTreeSet::new();
        let (mut burst, mut hot, mut faults, mut wide) = (0, 0, 0, 0);
        for seed in 0..1000 {
            let s = all.for_seed(seed);
            assert_eq!(s, all.for_seed(seed), "seed {seed}");
            assert_eq!(s.for_seed(seed), s, "seed {seed}");
            let MachineKind::ShardFile {
                ram_segs,
                nbuckets,
                ssd_segs,
            } = s.machine
            else {
                panic!("seed {seed}: no file");
            };
            assert!(ram_segs >= RAM_SEGS_MIN_SSD, "seed {seed}");
            assert_eq!(
                s.disk_bytes,
                SEG_BASE + u64::from(ssd_segs) * u64::from(SEG_SIZE)
            );
            assert!(u32::from(s.get_pct + s.put_pct + s.delete_pct) <= 100);
            assert!(s.keys_min <= s.keys_per_class);
            assert!(s.value_min <= s.value_max);
            assert!(s.sweep.is_some() && s.ckpt.is_some() && s.durable.is_some());
            ssd.insert(ssd_segs);
            burst += u32::from(s.batch_max > 1);
            hot += u32::from(s.hot.is_some());
            faults += u32::from(s.injects_read_faults());
            wide += u32::from(nbuckets != COLLIDE_NBUCKETS);
        }
        assert_eq!(ssd.into_iter().collect::<Vec<_>>(), [64, 128, 256]);
        for (n, of) in [(burst, 125), (hot, 500), (faults, 750), (wide, 200)] {
            assert!(n.abs_diff(of) < 80, "{n} of 1000, about {of} expected");
        }
    }

    #[test]
    fn chance_bounds() {
        let mut rng = Rng::new(3);
        for _ in 0..1000 {
            assert!(!Chance::NEVER.hit(&mut rng));
            assert!(Chance::ALWAYS.hit(&mut rng));
        }
    }

    #[test]
    fn checks_durable_puts_uses_scenario_fields_not_name() {
        let db = scenario("durable-basic").expect("exists");
        let toy = scenario("toy").expect("exists");
        let cache = scenario("cache-ram").expect("exists");
        assert!(db.checks_durable_puts());
        assert!(toy.checks_durable_puts());
        assert!(!cache.checks_durable_puts());

        // Turning off durable PUTs or reopens disables the check, whatever the name.
        let mut no_durable = db.clone();
        no_durable.durable_pct = 0;
        if let Some(d) = no_durable.durable.as_mut() {
            d.heavy_pct = 0;
        }
        assert!(!no_durable.checks_durable_puts());
        assert!(!Scenario {
            put_pct: 0,
            ..db.clone()
        }
        .checks_durable_puts());
        assert!(!Scenario {
            crash: Chance::NEVER,
            durable: None,
            ..db.clone()
        }
        .checks_durable_puts());
        let mut zero_crashes = db.clone();
        if let Some(d) = zero_crashes.durable.as_mut() {
            d.crashes_min = 0;
            d.crashes_max = 0;
        }
        assert!(!zero_crashes.checks_durable_puts());

        // Turning both on enables the check even when named "cache-ram".
        assert!(Scenario {
            durable_pct: 10,
            crash: Chance { num: 1, den: 100 },
            ..cache
        }
        .checks_durable_puts());
    }

    fn modes(wide_pct: u8) -> CkptModes {
        CkptModes {
            d0_bytes: 48 * 1024,
            max_interval_s: 1,
            pages_per_tick: 1,
            wide_pct,
            wide_nbuckets: 16_384,
            aim_pct: 50,
            aim_wait: 100,
            shutdowns_min: 1,
            shutdowns_max: 2,
            shutdown_crash_pct: 25,
            warm_crash_pct: 25,
            warm_crash_window: 40,
        }
    }

    fn nbuckets(sc: &Scenario) -> u32 {
        match sc.machine {
            MachineKind::Shard { nbuckets, .. } | MachineKind::ShardFile { nbuckets, .. } => {
                nbuckets
            }
            MachineKind::Toy => 0,
        }
    }

    #[test]
    fn ckpt_parameters() {
        let s = scenario("ckpt").expect("ckpt exists");
        assert_eq!(
            s.machine,
            MachineKind::ShardFile {
                ram_segs: 32,
                nbuckets: 1024,
                ssd_segs: 128,
            }
        );
        assert_eq!(s.disk_bytes, SEG_BASE + 128 * u64::from(SEG_SIZE));
        assert_eq!((s.keys_min, s.keys_per_class), (8192, 8192));
        assert!(!s.collide_tags);
        assert_eq!((s.durable_pct, s.delete_pct, s.ttl_min_s), (25, 10, 600));
        assert!(s.ttl_spread && s.trim_noop.num > 0);
        assert!(s.read_flip.num > 0 && s.read_err.num > 0 && s.read_slow.num > 0);
        assert!(s.slow_lat_min_ns > s.io_lat_max_ns);
        let c = s.ckpt.expect("checkpoint modes");
        assert_eq!(
            (c.d0_bytes, c.max_interval_s, c.pages_per_tick),
            (48 * 1024, 1, 1)
        );
        assert_eq!(c.wide_nbuckets, 20_480);
        assert_eq!((c.shutdowns_min, c.shutdowns_max), (1, 2));
        let d = s.durable.expect("planned crashes");
        assert_eq!((d.crashes_min, d.crashes_max), (1, 4));
    }

    // T-6.5 part A: without `ckpt` the shard keeps the default checkpoint parameters and a
    // seed is the scenario; with it the parameters reach the shard.
    #[test]
    fn ckpt_modes_reach_the_shard_config() {
        let plain = cache_ssd();
        assert_eq!(plain.ckpt, None);
        let cfg = plain.shard_config().expect("a shard");
        assert_eq!(cfg.ckpt_d0_bytes, CKPT_D0_BYTES);
        assert_eq!(cfg.ckpt_max_interval_s, CKPT_MAX_INTERVAL_S);
        assert_eq!(cfg.ckpt_pages_per_tick, CKPT_PAGES_PER_TICK);
        let sc = Scenario {
            ckpt: Some(modes(0)),
            ..plain
        };
        let cfg = sc.shard_config().expect("a shard");
        assert_eq!(cfg.ckpt_d0_bytes, 48 * 1024);
        assert_eq!(cfg.ckpt_max_interval_s, 1);
        assert_eq!(cfg.ckpt_pages_per_tick, 1);
        assert_eq!(toy().ckpt, None);
        assert_eq!(toy().shard_config(), None);
    }

    // `wide_pct` of the seeds have `wide_nbuckets`, the same in every run of a seed; the format
    // of the store follows.
    #[test]
    fn wide_seeds() {
        let narrow = nbuckets(&cache_ssd());
        for (pct, lo, hi) in [
            (0u8, 0, 0),
            (10, 60, 140),
            (50, 440, 560),
            (100, 1000, 1000),
        ] {
            let sc = Scenario {
                ckpt: Some(modes(pct)),
                ..cache_ssd()
            };
            let mut wide = 0;
            for seed in 0..1000 {
                let one = sc.for_seed(seed);
                assert_eq!(one, sc.for_seed(seed), "seed {seed}");
                let n = nbuckets(&one);
                assert!(n == narrow || n == 16_384, "seed {seed}: {n}");
                if n == 16_384 {
                    wide += 1;
                    assert_eq!(one.format_config().map(|f| f.nbuckets), Some(16_384));
                    assert_eq!(one.shard_config().map(|c| c.nbuckets), Some(16_384));
                    // Nothing else changes.
                    let back = Scenario {
                        machine: sc.machine,
                        ..one
                    };
                    assert_eq!(back, sc);
                }
            }
            assert!(
                (lo..=hi).contains(&wide),
                "{pct}%: {wide} wide seeds of 1000"
            );
        }
        // The toy store has no buckets.
        let toy_sc = Scenario {
            ckpt: Some(modes(100)),
            ..toy()
        };
        assert_eq!(toy_sc.for_seed(3), toy_sc);
    }
}
