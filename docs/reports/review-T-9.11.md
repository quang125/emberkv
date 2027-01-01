# Review of T-9.11 measurement script changes

Scope: commits `81ff2fb`, `2f63e12`, `f84fdc4`, `a926bad` (and `d663b8e` H5 warm-up limit) across
`scripts/soak.sh`, `scripts/bench-compare-ram.sh`, `scripts/report.sh`, `scripts/cloud-run.sh`,
`scripts/bench-h5.sh`, `docs/bench/rocksdb.md`, and `docs/reports/cloud-campaign.md`.

Verdict before fixes: **BLOCK** (5 BLOCKER, 1 SHOULD FIX). All fixed and verified with bash script tests.

## Findings (all fixed)

| ID | Severity | Area | Issue | Fix and test |
|---|---|---|---|---|
| B1 | BLOCKER | `scripts/soak.sh` | `SOAK_ABORT_FULL_SSD=1` aborted on the first `ERR_FULL` even in the first 12 h of mixed (allowed by T-7.6 / `check`), and `watch_start` reset `WATCH_FULL_PREV=0` when resuming a live server without `#RESTART`. | Moved `err_full` handling into `watch_sample`; stop immediately in `durable` and inside the mixed steady-state tail, require `SOAK_FULL_SSD_EARLY_SLICES=3` consecutive slices earlier in mixed, and seed `WATCH_FULL_PREV` from CSV on live resume. Tested in `scripts/tests/soak-scripts.sh`. |
| B2 | BLOCKER | `scripts/soak.sh`, `scripts/cloud-run.sh` | RSS early stop used the exact 5% final check threshold for 15 samples with no headroom for warm-up or transient spikes; smoke set `--rss-base-s 20` in `check` but left `soak.sh` at 5 s. | Raised early stop to `SOAK_RSS_STOP_PCT=15` over `SOAK_RSS_STOP_SAMPLES=30` (`check` keeps 5%); added `SOAK_RSS_BASE_S=20` to `SMOKE_SETTINGS[soak]`. Tested in `scripts/tests/soak-scripts.sh`. |
| B3 | BLOCKER | `scripts/soak.sh` | `watch_sample` ignored `cache_segs=0` in mixed, skipped `absent` counters (`err_corrupt`, `err_read`, `full_ssd`), and ignored decreasing `full_ssd` without `#RESTART`, letting guaranteed `check` failures run 24 h. | Added early stop on mixed `cache_segs=0`, non-zero/`absent` counters, and `full_ssd` decreases; moved `watch_sample baseline` after the `alive`/`fatal` check. Tested in `scripts/tests/soak-scripts.sh`. |
| B4 | BLOCKER | `scripts/bench-compare-ram.sh`, `scripts/report.sh` | Rehearsal left `env.json` unmarked, `table` checked only `params.txt` (and omitted the tag on `FAILED`/`INCOMPLETE`), and `report.sh` checked only `params.txt`, so copied rehearsal `report.txt` or `env.json` could pass as real. | Marked rehearsal `env.json` with `"rehearsal": true` and `report.txt` with `[rehearsal]\nrehearsal=1`; checked `params.txt`, `env.json`, and `report.txt` in both `table` and `report.sh`; blocked real resume of rehearsal `env.json`; tagged all `table --rehearsal` statuses. Tested in `scripts/tests/test-bench-compare-ram.sh` and `scripts/tests/report-scripts.sh`. |
| B5 | BLOCKER | `scripts/cloud-run.sh` | `pack` missed sentence-final IPv4 (`34.120.45.68.`) and IPv6 (`2001:db8::99.`); `PROJECT_WORDS` logins missed `LOGNAME=`, `(user=...)`, and `sudo: <user> :`; generic `account`/`project`/`hostname` fields leaked when env vars were unset. | Fixed IPv4 lookahead and IPv6 trailing-dot stripping; added generic redaction for `account`/`account_id`/`--account`, `project`/`project_id`/`--project`, and non-loopback `hostname`/`host` fields (preserving prose and loopback); expanded `RE_NAME_FIELD` and `sudo:` matching. Tested in `scripts/tests/cloud-run.sh`. |
| SF1 | SHOULD FIX | `scripts/soak.sh` | `stop_pid_graceful` used a hardcoded 30 s iteration cap that could fail a healthy 24 h run on a slow shutdown/restart round; `sample_server` had no timeout on `STATS`. | Added wall-clock `SOAK_STOP_TIMEOUT_S=300` and `SOAK_STATS_TIMEOUT_S=60`. Tested in `scripts/tests/soak-scripts.sh`. |

## H5 warm-up limit change

- Raised the H5 campaign default `--warmup-max-seconds` from 100 s to 1200 s for both emberkv and RocksDB alike in `scripts/bench-h5.sh`, `docs/bench/rocksdb.md` (prose and both `bench-run.sh` commands), and `docs/reports/cloud-campaign.md`, citing RocksDB workload A compaction swings observed past 100 s during the T-9.11 rehearsal.
- Added default (1200 s for both stores), override, and lower-bound assertions in `scripts/tests/bench-h5.sh`.

## Checked without findings

- `soak.sh check`: no wrong-PASS path found across `state.env`, `MIXED_CRASHED`, `verify.txt`, `#FAILED`, server logs, counters, and RSS.
- Store fairness: `bench-h5.sh` and `bench-compare-ram.sh` apply symmetric RAM caps, workloads, seeds, warm-up limits, and alternating run order; remaining engine differences are documented in `docs/bench/rocksdb.md` and `docs/bench/redis.md`.
- `docs/reports/cloud-campaign.md`: no private data; notes updated to match the fixed `soak.sh` rules and 1200 s H5 default.
