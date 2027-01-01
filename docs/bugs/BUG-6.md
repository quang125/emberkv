# BUG-6: the connections of the load generator drew the same keys

- **Found:** 2027-01-01, H4 pilots on the cloud machine: with 32 connections the uniform overwrite at 75% fill gave a total write amplification of 1.41, and the cleaned segments were only 6% live. Uniform overwrites cannot leave so little live data (8 connections: 39% live, 2.98).
- **Cause:** connection `n` started splitmix64 at `seed ^ n * GAMMA`, and splitmix64 advances by adding `GAMMA`. The connections therefore walked the same sequence, a few steps apart, and several of them wrote the same key at almost the same time. The warm-up windows were seeded the same way.
- **Not affected:** the store, the simulator (it has its own generator) and every correctness result. Runs with one connection are right.
- **Affected:** every measurement of `emberkv-bench mix` and YCSB with several connections before this fix. Repeated keys make the write amplification, the hit ratio and the speed look better than they are. Those numbers must be measured again.
- **Fix:** `Rng::stream(seed, n)` passes both inputs through the output mix.
- **Test:** `bug6_streams_of_one_seed_share_no_draws` in `workload.rs`.
