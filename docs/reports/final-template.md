# Final measurement report template

## Hypotheses

| ID | Threshold | Median | Range (min .. max) | Runs | Value for verdict | Verdict | Reason | Raw files |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| H1 | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING |
| H2 | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING |
| H3 | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING |
| H4 | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING |
| H5 | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING |
| H6 | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING |
| H7 | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING |
| H8 | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING |

| YCSB workload | Runs | Ratio of medians | Ratio range (min .. max) | emberkv shards | Reason | Raw files |
| --- | --- | --- | --- | --- | --- | --- |
| A | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING |
| B | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING |
| C | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING |

| H6 latency (us) | Median and range (min .. max) | Raw files |
| --- | --- | --- |
| Fallocate fsync p99 | PENDING | PENDING |
| Overwrite fsync p99 | PENDING | PENDING |
| Durable PUT 1 connection p99 | PENDING | PENDING |
| Durable PUT 64 connections p99 | PENDING | PENDING |
| Durable PUT half-load p99 | PENDING | PENDING |

## Causes

PENDING

## Where this store loses

PENDING

| Configuration | Runs | Ops/s median (min .. max) | p99 us median (min .. max) | Device bytes median (min .. max) | Cache hit ratio median (min .. max) | Peak RAM bytes median (min .. max) | RAM limit bytes | Shards | Ops/CPU-s median (min .. max) | Reason | Raw files |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING | PENDING |

## Machine configuration

| Field | Value | Raw files |
| --- | --- | --- |
| CPU model | PENDING | PENDING |
| Logical cores | PENDING | PENDING |
| Physical cores | PENDING | PENDING |
| CPU frequency governor | PENDING | PENDING |
| RAM bytes | PENDING | PENDING |
| Kernel release and architecture | PENDING | PENDING |
| SSD device, model, and firmware | PENDING | PENDING |
| SSD power loss protection | PENDING | PENDING |
| File system and mount options | PENDING | PENDING |
| System versions | PENDING | PENDING |
| Commit and checkout status | PENDING | PENDING |

## How to rerun

PENDING

| Record | Raw files |
| --- | --- |
| Campaign commands | PENDING |

### Building and reviewing the report

Run `scripts/report.sh build docs/reports/raw > docs/reports/final.md` after
collecting the campaign files. Use `scripts/report.sh check docs/reports/final.md
docs/reports/raw` after editing the prose. The checker recomputes the tables,
including source filenames and verdicts, and checks for all five parts.
A final report can contain a supported INCONCLUSIVE verdict. Keep the generated
tables intact and complete the prose with evidence from the cited raw files.
Explain each MISSED or INCONCLUSIVE verdict using the available counters and
diagnostics. Describe the comparisons where this store loses and how to rerun
the campaign. The fresh-session P10 review checks each conclusion against its
evidence. [Review prompt](../../process/PROMPTS.md)

### Raw directory layout and format gaps

Keep one campaign per raw directory. Capture `env.json` with
`scripts/bench-env.sh` before the first run. Capture another bench-env file
as `run-N-env.json` in each configuration directory at each numbered run, on
the same clean build. Store capture files outside the checkout during the
campaign so git metadata describes the measured build. Copy them under
`docs/reports/raw/` after capture. The checker uses the campaign commit and
timestamp so archived reports can be checked after later repository commits.
The run snapshots must agree on the commit and machine (including bare-metal vs virtual machine status), and any recorded
versions must match the campaign snapshot. Virtual machine campaigns (`"is_vm": true`, with H6 `"validity": "vm"`) are accepted, state at the top of the report that the campaign did not run on bare metal, and label every verdict and number `VM`. Record device identity and software
versions with the bench-env options. Capture `env.json` with `--path` while the campaign drive is mounted to
include the filesystem and mount options. For an unmounted preflight capture,
use `--device` and record the mount settings in the campaign commands and
mounted run snapshots; every `run-N-env.json` must record non-null
`target.filesystem` and `target.mount_options`, all equal within a comparison. Bench-env accepts release numbers
with two or three dotted components. Record versions it cannot parse in
`commands.txt` alongside the original version output.

| Producer | Raw paths relative to the campaign directory | Capture gaps |
| --- | --- | --- |
| `bench.sh` | `h1/run-N.log`, `h2/run-N.log`, `h3/run-N.log`, `h4/run-N.log`, `h7/run-N.log`, `h8/run-N.log`. Use `h2-h3/` to share the same replay logs. | Stdout lacks per-run commit and machine metadata, exit status, and complete settings. Retain stdout and stderr, including diagnostic markers. Record the exit status, exact command, non-default settings, trace identity, and any external drive preparation or RAM cap. H7 needs the approved ratio selection in `h7/selection.txt` as `batched` or `depth1`; runs with fewer than 16 physical cores keep H7 `INCONCLUSIVE` while printing the 4-shard diagnostic numbers. |
| `bench-h6.sh` | Keep the original `h6/env.json`, `h6/run-N-env.json`, `h6/h6-summary.json`, `h6/fsync-floor-run-N.txt`, `h6/put-c1-run-N.txt`, `h6/put-c64-run-N.txt`, and `h6/put-half-run-N.txt`. Save campaign stdout as `h6/campaign.log` when available. | The summary records campaign validity (`bare_metal_ready`, or `vm` for a virtual machine campaign) and the PLP setting. The individual result files lack commit and machine metadata (`run-N-env.json` captures per-run metadata). Record how PLP was confirmed, the campaign memory limit, and the preparation procedure. |
| `bench-run.sh` | Use its `--name` as the directory name. Retain `summary.json`, `run-N-metrics`, `run-N-measure.log`, and the original per-run output. H5 uses `emberkv-h5-ycsb-a` and `rocksdb-h5-ycsb-a` with parallel names for B and C. | Capture `run-N-env.json` during each repeat, for example in the load wrapper. The summary lacks workload, dataset size, durability, transport, versions, per-run p99, cache hit ratio, and measured RAM. Emit `p99_us=<value>`, `hit_rate_cache=<fraction>`, and `ram_peak_bytes=<cgroup memory.peak>` in measure stdout where applicable, or retain `run-N-memory-peak.txt` from `bench-server.sh mem-peak`. For emberkv benchmark comparisons (including H5), `emberkv-report-run-N.txt` (or `run-N-emberkv-report.txt`, as the runbooks write it; one of the two names, not both) is required for every run; the tool checks its `[params]`, completed work, and results (for H5: `ops >= 1000`, `elapsed_s >= 10`, in-process `[warmup]` with `warmup_seconds > 0` and stable spread `<= 5%`, `miss_durable=0`, `hit_durable > 0`) against `config.json` and H5 requirements and reads p99 and cache hit ratio from it. For `emberkv-trace`, it reads hit ratio from `stats-before-run-N.txt`/`stats-after-run-N.txt` or `run-N-stats-before.txt`/`run-N-stats-after.txt` (one naming style, not both) and validates `run-N-trace-summary.txt` when present. Paired comparisons also require equal RAM limits and mount settings. |
| `soak.sh` | Keep `soak.csv`, the verify output, and the check output as supporting evidence for the soak. | Samples contain process RSS and internal counters. They do not provide independent comparison repeats, cgroup peak RAM, device write deltas, or commit identity. The soak is outside the H1 to H8 calculations. |

For each H5 configuration, record `config.json` alongside `summary.json`
at capture time. Include `workload` (A, B, or C), `zipf` (numeric),
`data_bytes` (measured live durable data bytes), `durability`
(`fsync-before-ack` for a qualifying run), `transport` (`embedded` for
H5), and `shards` for emberkv (never omitted from H5 tables). Keep the
workload commands and source outputs behind these values for
P10 review. Record measured `cpu_user_s`, `cpu_sys_s`, `cpu_s`, and
`ops_per_cpu_s` from both embedded H5 drivers so the comparison table reports
`Ops/CPU-s median (min .. max)`. If sizing rounded the key count down as specified in the runbook,
include `record_bytes` (key plus value bytes, at most 8447) so the tool can
check the size against the RAM limit. Capture the `rocksdb` version in the campaign and each
RocksDB run snapshot. Use the same repeat numbering across both systems and
all H5 workloads. Retain the other system comparisons under their runbook
names or the matching `bench-run.sh --name` for additional configurations.

Number runs consecutively starting with 1. H2 and H3 use the TTL-enabled
counter deltas. H4 uses the Zipf run and includes checkpoint writes. H8 uses
the individual recovery rounds within each complete 80 GB invocation. The aggregate values used for the H5 and H6 verdicts are ratios of medians.
H5 takes the geometric mean of the workload throughput ratios
`median(emberkv) / median(rocksdb)` for A, B, and C.

Record the exact commands and parameters in raw `commands.txt`. For how to
capture the comparisons, use the [benchmark runbooks](../bench/README.md).
