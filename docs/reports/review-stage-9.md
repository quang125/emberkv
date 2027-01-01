# Review of stage 9: the measurement tools

Three rounds on 2027-01-01. Scripts written by Gemini were reviewed by GPT and the other way round.

## Round 1, the joined branch (GPT)

### Verdict: BLOCK

### BLOCKER

- **H5 accepts a one-operation run.** A fixture with `ops=1`, `elapsed_s=0.003`, `warmup_seconds=0`, and all-miss durable reads still produced H5 `MET`. The report checks throughput and selected parameters but ignores completed work, warm-up evidence, and durable misses. [scripts/report.sh:643](scripts/report.sh:643)
- **An interrupted soak can pass without the required crash.** Send TERM after `mixed_verify` is saved but before `kill9_pid`. The signal handler stops the server gracefully and clears its PID. Resume skips the kill, verifies a clean restart, and can reach `done`. [scripts/soak.sh:110](scripts/soak.sh:110) , [scripts/soak.sh:809](scripts/soak.sh:809)
- **A server that fails during shutdown can yield `status=ok`.** If its TERM handler exits 1 during a final flush, `bench-server stop` sees the PID disappear and returns success. The measurement wrapper propagates that success. [scripts/bench-server.sh:145](scripts/bench-server.sh:145) , [docs/bench/garnet.md:200](docs/bench/garnet.md:200)
- **Server stop can signal a reused PID.** If the server exits and its PID is reassigned between the `/proc` check and the numeric TERM or KILL, the signal reaches the replacement process. The drive supervisor uses pidfds, but the server helper signals by number. [scripts/bench-server.sh:148](scripts/bench-server.sh:148)

### SHOULD FIX

- **The trace comparison accepts short input and drops required metrics.** A CSV spanning one second can succeed with `MAX_SEC=86400` because the wrapper checks `sent` and `err_full`, not replay span. The report also ignores `run-1-stats-before.txt` and `run-1-memory-peak.txt` under their runbook names. A fixture using those names lost both hit ratio and peak RAM. [docs/bench/cachelib.md:254](docs/bench/cachelib.md:254) , [scripts/report.sh:614](scripts/report.sh:614)
- **Interrupting a paced recording can leave an unusable record.** With `--threads 2 --rate 0.01 --warmup-seconds 120 --record durable.rec`, a worker can sleep for 100 seconds without checking the stop flag. The drive supervisor escalates after ten seconds, before the generator can save. [crates/emberkv-bench/src/lib.rs:2598](crates/emberkv-bench/src/lib.rs:2598) , [scripts/bench-run.sh:46](scripts/bench-run.sh:46)
- **The comparison can declare a winner across unequal RAM limits.** A 2 GiB emberkv trace run at 100 ops/s and an 8 GiB CacheLib run at 200 ops/s produce a "CacheLib was faster" conclusion if their mount settings match. [scripts/report.sh:928](scripts/report.sh:928)
- **Valid H2/H3 output is refused.** `behind_s=0.125` is within the allowed lag at 60x over 24 hours, but the report requires an integer and marks both hypotheses `INCONCLUSIVE`. Reproduced with a report fixture. [scripts/report.sh:345](scripts/report.sh:345)

### NOTE

Report-script tests and shell syntax checks passed. The checkout is unchanged. I did not run Cargo, servers, the simulator, or `bench-run.sh --execute`. Live device and cgroup behavior, signal timing, and third-party commands remain unverified.

## Round 2, the fixes of round 1 (GPT)

**BLOCK** - reviewed `871354a` on `task/T-9.7-cloud`.

- **BLOCKER** [scripts/soak.sh:850](scripts/soak.sh:850) - TERM immediately after the required SIGKILL left `PHASE=failed` and `MIXED_CRASHED=0`. Resume refused. A run with the crash marker already saved resumed without a second crash. Deleting the marker from a completed fixture still passed `check`.
- **BLOCKER** [scripts/soak.sh:288](scripts/soak.sh:288) - A stale PID pointing to another soak's `mixed-store` passed the identity check and reached SIGKILL. I intercepted the signal.
- **BLOCKER** [scripts/bench-server.sh:490](scripts/bench-server.sh:490) - A 108-byte PID filename made the socket bind fail after launch, leaving the stub running. TERM during readiness left both the stub and holder running. Both fixtures were cleaned up.
- **BLOCKER** [scripts/bench-server.sh:299](scripts/bench-server.sh:299) - With `.ctl` present, a stub exiting 1 on TERM made `stop` fail. Removing `.ctl` made the same shutdown return 0, allowing the runbook to report success.
- **SHOULD FIX** [scripts/report.sh:773](scripts/report.sh:773) - A valid 4.9984% warm-up spread became unstable when recomputed from the printed rates `999.9`, `1004.3`, `1050.9`.
- **SHOULD FIX** [scripts/report.sh:1012](scripts/report.sh:1012) - One emberkv operation was rejected. RocksDB logs explicitly recording `ops=1` and `elapsed_s=0.01` still yielded H5 `MET`.
- **SHOULD FIX** [scripts/report.sh:847](scripts/report.sh:847) - A one-second trace summary was rejected. Removing all trace summaries restored the comparison. A full-span summary with `behind_s=72.001` also passed the report.
- **NOTE** [scripts/report.sh:453](scripts/report.sh:453) - VM verdicts and measured values were labelled. The VM fixture's run count `3` and physical core count `16` had no inline label.

The report and soak suites and 32 targeted shell checks passed. They confirmed hit ratio and peak RAM recovery, unequal-RAM rejection, and acceptance of `behind_s=0.125`. I traced paced interruption through the stop check to record saving.

No Rust builds or tests, simulator, real servers, VM measurements, or `bench-run.sh --execute`. The working tree stayed clean.

## Round 3, the fixes of round 2 (GPT)

**BLOCK** - reviewed `c8c646d` on `task/T-9.7-cloud`.

- **BLOCKER** - The required crash still makes the soak unresumable when interrupted through the cloud runner. In a two-second stub soak, I paused the Python helper immediately after it delivered SIGKILL, then sent TERM to the soak's process group, as the cloud runner does. TERM killed the helper before it returned. The soak exited 1, saved `PHASE='failed'` and `MIXED_CRASHED='killing'`, and refused to resume. [soak.sh:1007](scripts/soak.sh:1007), [cloud-run.sh:1228](scripts/cloud-run.sh:1228)

The other earlier findings checked out:

- TERM sent only to the soak shell preserved the crash marker and resumed. A missing marker failed `check`, and a stale PID pointing to another soak left its server untouched. [soak.sh:112](scripts/soak.sh:112), [soak.sh:316](scripts/soak.sh:316), [soak.sh:1412](scripts/soak.sh:1412)
- A 108-byte PID filename prevented launch. TERM during readiness cleaned up the stub and holder. Shutdown with exit 1 failed with and without `.ctl`. [bench-server.sh:374](scripts/bench-server.sh:374), [bench-server.sh:457](scripts/bench-server.sh:457), [bench-server.sh:478](scripts/bench-server.sh:478)
- The 4.9984% warm-up passed. RocksDB `ops=1` with `elapsed_s=0.01` failed. Missing trace summaries and `behind_s=72.001` failed, while `72.000` passed. The VM banner now specifies measured values. [report.sh:771](scripts/report.sh:771), [report.sh:793](scripts/report.sh:793), [report.sh:801](scripts/report.sh:801), [report.sh:1302](scripts/report.sh:1302)

An uninterrupted stub campaign passed `soak.sh check` and `report.sh check` with generated VM evidence. The working tree stayed clean. I did not run the full 26-hour soak, live servers or VM measurements, Cargo, the simulator, or `bench-run.sh --execute`.

The cloud run (`scripts/cloud-run.sh`) was reviewed by Gemini: BLOCK in round 2 (a campaign refused only after 30 hours, a machine with one drive refused), fixed, PASS in round 3.

## Resolution (coordinator, 2027-01-01)

- Rounds 1 and 2: every finding fixed, with a test.
- Round 3, the soak interrupted at the instant of its own SIGKILL: accepted as a known limit, not a blocker. The soak refuses to go on and has to start again; it can never pass without the crash.
