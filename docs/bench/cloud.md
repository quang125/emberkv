# Running the measurement campaign on a cloud VM

This guide covers running all remaining emberkv measurements on one rented
Ubuntu 24.04 Linux VM (for example GCP `n2-standard-16`: 8 physical cores,
64 GB RAM, one or more 375 GB local NVMe SSDs) with `scripts/cloud-run.sh`.

## Important: VM numbers must be labelled as VM numbers

Every result collected on a cloud VM MUST be labelled as a VM measurement, not
a bare-metal measurement. `scripts/bench-env.sh` records `"is_vm": true`,
`scripts/bench-h6.sh` marks the summary `"validity": "vm"`, and
`scripts/report.sh` accepts VM campaigns (`"is_vm": true` and H6 `"validity":
"vm"`), states at the top of the report that the campaign did not run on bare
metal, labels every verdict and number `VM`, and keeps `< 16`-core H7 runs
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
   CARGO_BUILD_JOBS=4 cargo build --release -p emberkv-server -p emberkv-bench
   ```

3. **Prepare local NVMe storage:**
   - Recommended: attach **two** 375 GB local NVMe drives. Format and mount one
     at `/data` (ext4, `noatime`) for non-wipe runs (`--data-dir /data/work`,
     `--out /data/out`) and leave the second whole and unmounted (e.g.
     `/dev/nvme0n2`) for `scripts/bench-run.sh --execute --wipe`.
   - With a **single** local NVMe: mount it at `/data` for non-wipe runs, then
     unmount and wipe it manually for Stage 9 `bench-run.sh --wipe` steps.
   - Because `scripts/bench.sh` (`cold` and `h2`/`h3`) writes temporary stores
     under `target/`, put the repo clone (or symlink `target/`) on `/data`.
   - Create an empty mount point for Stage 9: `sudo mkdir -p /mnt/bench-ssd`.

4. **Check fitness and review the plan (read-only):**
   ```bash
   ./scripts/cloud-run.sh check --data-dir /data/work --drive /dev/nvme0n2
   ./scripts/cloud-run.sh plan  --data-dir /data/work --out /data/out \
     --drive /dev/nvme0n2 --plp no
   ```
   Export `TRACE_FILE=/path/to/twitter-trace.csv` (or pass `--trace-file`) if
   measuring H2, H3, and cache trace comparisons; otherwise `h2-h3` is skipped
   with a clear reason.

5. **Run unattended (detached):**
   `scripts/cloud-run.sh run` never detaches silently and never wipes a drive.
   Start it detached so SSH disconnects do not interrupt it:
   ```bash
   loginctl enable-linger "$USER"
   systemd-run --user --unit=emberkv-cloud --collect \
     ./scripts/cloud-run.sh run --out /data/out --data-dir /data/work \
       --drive /dev/nvme0n2 --plp no
   ```
   Monitor progress at any time:
   ```bash
   ./scripts/cloud-run.sh status --out /data/out
   ```
   If interrupted, re-run the exact same `run` command: completed steps are
   skipped, failed steps are re-tried, and `soak.sh` resumes from `state.env`.

6. **Run waiting Stage 9 wipe and comparison steps (manual):**
   Steps requiring `scripts/bench-run.sh --execute --wipe` (`s9-emberkv-h5`,
   `s9-emberkv-suite`, `s9-compare-external`) are marked `waiting` with exact
   commands saved in `/data/out/steps/<step>.cmd`. For external systems
   (RocksDB, Valkey, Garnet, CacheLib), install under `/opt/bench-systems` and
   resolve `TO VERIFY` items in `docs/bench/*.md` first. After finishing a
   waiting step, record its outputs under `/data/out/raw/<name>`, write `done`
   into `/data/out/steps/<step>.status`, and re-run `report`.

7. **Pack sanitized results and tear down the VM:**
   ```bash
   ./scripts/cloud-run.sh pack --out /data/out --project-id "<your-project-id>"
   ```
   Verify the generated `.tar.zst` (or `.tar.gz`), copy it off the VM, and
   delete the VM to stop hourly billing.
