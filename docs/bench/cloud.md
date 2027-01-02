# Running the measurement campaign on a cloud VM

This guide covers running all remaining emberkv measurements on one rented
Ubuntu 24.04 Linux VM (for example GCP `n2-standard-16`: 8 physical cores,
64 GB RAM, one or more 375 GB local NVMe SSDs) with `scripts/cloud-run.sh`.

## VM measurement labels

Label every cloud VM result as a VM measurement. `scripts/bench-env.sh` records `"is_vm": true`,
`scripts/bench-h6.sh` marks the summary `"validity": "vm"`, and
`scripts/report.sh` accepts VM campaigns (`"is_vm": true`, optional null
`cpu.frequency_governor` rendered as `not visible, VM`, and H6 `"validity":
"vm"`), states at the top of the report that the campaign did not run on bare
metal, labels every verdict and measured value `VM`, and keeps `< 16`-core H7 runs
`INCONCLUSIVE` while printing their 4-shard numbers. Cloud local NVMe drives
typically lack guaranteed power-loss protection; pass `--plp no` (or `--plp
unknown` if unverified) and state the VM type and drive type in any report.

## From an empty VM to packed results

1. **Install prerequisites and Rust toolchain:**
   ```bash
   sudo apt-get update
   sudo apt-get install -y build-essential git python3 util-linux e2fsprogs zstd
   ```
   Install Rust (`rustup`, stable toolchain), clone `emberkv`, and check out
   the exact commit to measure (clean working tree).

2. **Build release binaries once:**
   ```bash
   CARGO_BUILD_JOBS=4 scripts/bench-build.sh build
   ```

   The build writes `target/release/emberkv-build.txt` with the checkout
   commit and both binary hashes. Keep it with the release binaries when
   passing `--bin-dir`.

3. **Prepare local NVMe storage:**
   - Recommended: attach **two** 375 GB local NVMe drives. Format and mount one
     at `/data` (ext4, `noatime`) for non-wipe runs (`--data-dir /data/work`,
     `--out /data/out`) and leave the second whole and unmounted (e.g.
     `/dev/nvme0n2`) for `scripts/bench-run.sh --execute --wipe`.
   - When every local NVMe is mounted, run the non-wipe campaign on a
     dedicated data drive and omit `--drive`. The plan skips the three manual
     wipe steps. Save the results to another
     volume before unmounting it for Stage 9. Stage 9 output must be on a
     different volume from the wipe drive.
   - `run` requires both paths on mounted ext4 or XFS filesystems backed by
     non-system NVMe disks. The temporary stores for `cold`, H2 and H3 use
     `COLD_DIR` and `TRACE_DIR` under `--data-dir`, like H4 uses `H4_DIR`.
   - Create an empty mount point for Stage 9: `sudo mkdir -p /mnt/bench-ssd`.

4. **Check fitness and review the plan (read-only):**
   Create `/data/work` on the mounted NVMe and make it writable by the
   measurement account before running the check.
   ```bash
   ./scripts/cloud-run.sh check --data-dir /data/work --drive /dev/nvme0n2
   ./scripts/cloud-run.sh plan  --data-dir /data/work --out /data/out \
     --drive /dev/nvme0n2 --plp no
   ```
   Export `TRACE_FILE=/path/to/twitter-trace.csv` (or pass `--trace-file`) if
   measuring H2, H3, and cache trace comparisons; otherwise `h2-h3` is skipped
   with a clear reason.
   On an 8-core host, H7 uses four physical cores for the four shards and
   four for the generator. Budget about 8 hours per H4 run on a slow drive,
   including both Zipf 0.99 and uniform. One H4 run comes before H8 and trace
   replay. The remaining H4 repetitions run after those steps and require
   the first H4 run to succeed.

5. **Run the smoke plan, then start the campaign:**
   ```bash
   ./scripts/cloud-run.sh run --smoke --out /data/smoke --data-dir /data/work --plp no
   ```
   Use a fresh output directory for each smoke run. The smoke plan uses
   smaller stores and short runs, generates its own cache trace, and applies
   a 28-minute timeout. Its environment is marked diagnostic and
   `report.sh check` rejects it for campaign use.

   The campaign validates the environment with the report checker before
   starting the benchmarks. Fix any issue printed by the `env` step before
   restarting.

   `scripts/cloud-run.sh run` never detaches silently and never wipes a drive.
   Start it detached so SSH disconnects do not interrupt it:
   ```bash
   loginctl enable-linger "$USER"
   systemd-run --user --unit=emberkv-cloud --collect -p KillMode=process \
     ./scripts/cloud-run.sh run --out /data/out --data-dir /data/work \
       --drive /dev/nvme0n2 --plp no
   ```
   Monitor progress at any time:
   ```bash
   ./scripts/cloud-run.sh status --out /data/out
   ```
   If the full campaign is interrupted, re-run the same `run` command.
   Completed benchmarks are skipped, failed steps are retried, and
   `soak.sh` resumes from `state.env`.
   Failed attempts remain under `steps/` for diagnosis. The report step
   refreshes its output on each invocation. An H8 retry removes temporary
   stores marked by an earlier H8 attempt in the same campaign.

6. **Run waiting Stage 9 wipe and comparison steps (manual):**
   Steps requiring `scripts/bench-run.sh --execute --wipe` (`s9-emberkv-h5`,
   `s9-emberkv-suite`, `s9-compare-external`) are marked `waiting` with command
   templates saved in `/data/out/steps/<step>.cmd`. Verify the wipe drive and
   use the commands in the individual runbooks. For external systems
   (RocksDB, Valkey, Garnet, CacheLib), install under `/opt/bench-systems` and
   resolve `TO VERIFY` items in `docs/bench/*.md` first.

   The manual emberkv H5 loop assumes a blank wipe drive for workload A.
   The command passes `--erase-signature ext4` for workloads B and C because
   the previous invocation leaves an ext4 filesystem. Check the drive and
   its signatures again before restarting any interrupted loop.

   Before the first Stage 9 run, capture the Stage 9 environment using
   `bench-env.sh --device "$WIPE_DRIVE" --out /data/out/stage9/raw/env.json`.
   Add a `name=command` version probe for each comparison tool to that
   command. Use the same probes as `--system-version 'name=command'` on
   `bench-run.sh` for the systems each invocation measures. The probe must
   query the binary actually used by the workload. The Stage 9 baseline
   records the wipe drive, and each `run-<i>-env.json` records the live
   prepared mount before loading data.

   Set each `bench-run.sh --out-dir` to
   `/data/out/stage9/raw/<name>`. For emberkv H5, keep the native
   `run-<i>-emberkv-report.txt` in that directory (recording `shards`,
   `[per_shard]`, and measured `cpu_user_s`/`cpu_sys_s`/`cpu_s`/`ops_per_cpu_s`).
   For RocksDB H5, have the
   verified measurement driver emit `run-<i>-h5-config.json` beside each
   result with the effective `workload` (A, B or C), `keys`, `key_size`,
   `value_size`, `zipf`, `transport` and `durability`, and print measured
   `cpu_user_s`, `cpu_sys_s`, `cpu_s`, and `ops_per_cpu_s` to its log. Record the loaded
   key count and the options that the driver checked for that run. H5
   requires `embedded` and `fsync-before-ack`. The runner checks that the
   workload evidence agrees across repetitions before publishing
   `config.json` (including `shards` for emberkv).

   After all configurations for a waiting step succeed, write `done` into
   `/data/out/steps/<step>.status` and run
   `./scripts/cloud-run.sh report --out /data/out`. This builds and checks
   `report.md` for the mounted-drive campaign and `stage9/report.md` for the
   wipe-drive campaign. The reports retain the device identity of their
   respective evidence.

7. **Pack sanitized results and tear down the VM:**
   ```bash
   ./scripts/cloud-run.sh pack --out /data/out --project-id "<your-project-id>"
   ```
   Check the contents of the generated `.tar.zst` (or `.tar.gz`) before sharing.
   Packing selects known result paths and scrubs local account names, common
   credential formats and network identifiers. Set `CLOUD_REDACT_USER` to
   scrub an additional name that appears in captured logs. Copy the archive
   off the VM, then delete the VM to stop hourly billing.
