# 24-hour soak report (T-7.6)

- **Status:** NOT MEASURED YET (skeleton; durable cleaner T-7.3/T-7.4 not yet merged into this tree; only synthetic CSV checks and small-store smoke tests were run to verify the tooling; real 24 h + 2 h soak runs after the cleaner lands).
- **Acceptance criteria (`docs/stages/stage-7.md` T-7.6 acceptance 4 and 5):**
  1. 24-hour mixed workload (40% SSD live durable data, cache filling the rest): no `Fatal`, no `ERR_CORRUPT`, RSS at hour 24 `<= 1.05x` RSS at hour 2, `full_ssd` does not increase in the last 12 hours, and the cache class has segments on the SSD at every sample.
  2. After 24 hours: `kill -9`, restart, and verify a sample of 1,000,000 durable keys against the client's records (`lost = 0`, `old = 0`, `wrong = 0`).
  3. 2-hour durable-only workload on a fresh store (75% SSD live data): no `Fatal`, no `ERR_CORRUPT`, `full_ssd` does not increase.
  4. Per-minute samples of RSS, `segs_free`, `segs_pending`, `full_ssd`, cache segments, `err_corrupt`, and server liveness saved to CSV.
- **Commands:**
  - `scripts/soak.sh run --dir <run_dir>`
  - `scripts/soak.sh check <run_dir>`

## Machine and parameters

| Field | Value |
|---|---|
| Platform / kernel | NOT MEASURED YET |
| Drive / filesystem | NOT MEASURED YET |
| `SOAK_SHARD_GB` / `SOAK_RAM_GB` | NOT MEASURED YET |
| `SOAK_MIXED_HOURS` / `SOAK_DURABLE_HOURS` | NOT MEASURED YET (spec: 24 h / 2 h) |
| `SOAK_SAMPLE_S` | NOT MEASURED YET (spec: 60 s) |
| `SOAK_KEY_SIZE` / `SOAK_VALUE_SIZE` | NOT MEASURED YET |
| `SOAK_CONNS` / `SOAK_SEED` | NOT MEASURED YET |
| CSV artifact path | NOT MEASURED YET |

## Phase 1: 24-hour mixed workload (40% durable + cache)

| Metric | Measured | Threshold | Result |
|---|---:|---:|---|
| Duration (`elapsed_s`) | NOT MEASURED YET | `>= 86400` | NOT MEASURED YET |
| Dead samples (`alive == 0`) | NOT MEASURED YET | `0` | NOT MEASURED YET |
| Fatal samples (`fatal != 0`) | NOT MEASURED YET | `0` | NOT MEASURED YET |
| Max `err_corrupt` | NOT MEASURED YET | `0` | NOT MEASURED YET |
| RSS at hour 2 (`rss_kb`) | NOT MEASURED YET | `> 0` | NOT MEASURED YET |
| RSS at hour 24 (`rss_kb`) | NOT MEASURED YET | `<= 1.05x` hour 2 | NOT MEASURED YET |
| RSS ratio (`hour 24 / hour 2`) | NOT MEASURED YET | `<= 1.0500` | NOT MEASURED YET |
| `full_ssd` delta (last 12 h) | NOT MEASURED YET | `0` | NOT MEASURED YET |
| Min cache segments on SSD (last 12 h) | NOT MEASURED YET | `>= 1` | NOT MEASURED YET |
| `segs_free` (min / max) | NOT MEASURED YET | recorded | NOT MEASURED YET |
| `segs_pending` (min / max) | NOT MEASURED YET | recorded | NOT MEASURED YET |

## Phase 2: Post-crash verification (`kill -9`, restart, 1M durable keys)

| Counter | Measured | Expected |
|---|---:|---:|
| `checked` | NOT MEASURED YET | `1000000` |
| `ok` | NOT MEASURED YET | `1000000` |
| `lost` | NOT MEASURED YET | `0` |
| `old` | NOT MEASURED YET | `0` |
| `wrong` | NOT MEASURED YET | `0` |
| `corrupt` | NOT MEASURED YET | `0` |
| `errors` | NOT MEASURED YET | `0` |

## Phase 3: 2-hour durable-only workload (fresh store, 75% fill)

| Metric | Measured | Threshold | Result |
|---|---:|---:|---|
| Duration (`elapsed_s`) | NOT MEASURED YET | `>= 7200` | NOT MEASURED YET |
| Dead samples (`alive == 0`) | NOT MEASURED YET | `0` | NOT MEASURED YET |
| Fatal samples (`fatal != 0`) | NOT MEASURED YET | `0` | NOT MEASURED YET |
| Max `err_corrupt` | NOT MEASURED YET | `0` | NOT MEASURED YET |
| `full_ssd` delta | NOT MEASURED YET | `0` | NOT MEASURED YET |
| `segs_free` (min / max) | NOT MEASURED YET | recorded | NOT MEASURED YET |
| `segs_pending` (min / max) | NOT MEASURED YET | recorded | NOT MEASURED YET |

## Verdict

- **`scripts/soak.sh check` output:** NOT MEASURED YET
- **Verdict (`PASS` / `FAIL`):** NOT MEASURED YET
