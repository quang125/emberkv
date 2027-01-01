# T-8.5: why 8 shards did not scale in the H7 smoke run

Investigation made before `mix --pipeline` existed, on a **loaded WSL guest** (10 physical cores,
20 logical CPUs, load average 18-27 from other builds). The numbers show causes and ratios of CPU
time; none of them is a measurement of H7 or of acceptance item 5 of T-8.5.

The smoke run that started it: uniform load, 8 generator threads, 1 s: 21571 op/s with 1 shard,
17840 with 4, 11462 with 8. Acceptance 5 asks for 8 shards at 5 times 1 shard or more.

## Measured

1. With one request in flight per thread, 8 server threads use 0.11-0.3 CPU each and sleep every
   1.5-4 requests, while a single shard fills a CPU. The load is latency bound.
2. Runnable threads spent 40-90% of their time waiting for a CPU in most multi-shard runs.
3. Server CPU per request is the same for 1 and 8 shards once requests are batched
   (1.99 us against 1.86-1.94 us, table B).
4. One request at a time costs the server 35-56 us of CPU per request, 85-94% in the kernel.
5. With 32 requests per shard per batch, 8 shards gave 1.7-3.3 times 1 shard (medians); one
   repeat gave 5.7 times. The spread is too large for a scaling figure.

## Read in the code

- Server: one thread, ring, listener, file and core per shard; only the `stop` flag is shared
  (`serve_shards`). The loop makes one `io_uring_enter` per turn and takes all ready requests.
- Generator: blocking, one request at a time; per request the client switches the socket to
  nonblocking, peeks, switches back, writes, reads.
- Shared in the generator: a start barrier, `next_key` (workload D only), the Zipf table.
- `Client::pipeline` wrote and read one shard after the other, so the shards of a batch did not
  work at the same time.
- `bench.sh h7` gave the generator of the 8-shard run one logical CPU of each spare physical core
  (2 CPUs here) and the generator of the 1-shard run 9 CPUs.

## Guessed, not measured

- The high kernel cost per request is TCP loopback plus cross-CPU wakeups under WSL2.
- No false sharing of consequence in the generator (per-thread counters, one add per reply).
- On an idle 10-core machine the ratio may still stay near 3 times, because a generator request
  costs about as much CPU as a server request.
- Whether 8 shards reach 5 times 1 shard on an idle machine is not known.

## Method

Release build of the T-8.5 commit, 100k keys, 16/16 bytes, 95% GET, uniform, 2 s per run, 3
repeats, order reversed every other repeat. Server CPU and run-queue wait from
`/proc/PID/task/*/schedstat`, context switches from `status`, generator CPU from rusage.
perf, strace and bpftrace were not available. Batched runs used a temporary prototype of the
generator (no value check). Columns: median [min..max]. "pin" = server shards pinned like
bench.sh, "free" = nothing pinned. "par" = prototype client that writes all shards before
reading; "serial" = the client as it was. dN = batch of N requests. srv_us/gen_us = CPU
microseconds per request; *_cores = CPUs used; waitfrac = runnable-but-waiting share;
req/sleep = requests per voluntary context switch of the server threads.

## Raw results
### A1: one request in flight and first pipeline tries (load 18-25)
pin runs: generator on the physical cores the server does not use, as bench.sh does.
| case | op/s | srv_us | srv_cores (busiest) | srv waitfrac | req/sleep | gen_us | gen waitfrac |
|---|---|---|---|---|---|---|---|
| pin s1 T8 | 22.8k [17.3..27.5k] | 38.5 | 1.05 (1.05) | 0.04 | 618 | 51 | 0.43 |
| pin s4 T8 | 24.4k [6.7..38.9k] | 59 | 0.98 (0.25) | 0.49 | 2.5 | 53 | 0.57 |
| pin s8 T8 | 20.4k [6.2..31.6k] | 57 | 1.15 (0.16) | 0.52 | 1.5 | 55 | 0.71 |
| pin s1 T32 | 33.8k [25.2..49.1k] | 28.6 | 0.99 (0.99) | 0.10 | 1640 | 39 | 0.72 |
| pin s8 T32 | 38.1k [34.3..41.9k] | 55 | 2.03 (0.28) | 0.47 | 1.9 | 44 | 0.89 |
| free s1 T4 | 23.3k [18.8..24.4k] | 28 | 0.66 (0.66) | 0.38 | 16 | 35 | 0.51 |
| free s1 T8 | 22.7k [20.8..22.9k] | 44 | 0.99 (0.99) | 0.09 | 757 | 46 | 0.39 |
| free s8 T8 | 26.5k [22.3..31.0k] | 44 | 1.18 (0.15) | 0.66 | 1.7 | 45 | 0.66 |
| free s1 T32 | 21.9k [21.7..22.3k] | 44 | 0.95 (0.95) | 0.13 | 1290 | 51 | 0.47 |
| free s8 T32 | 55.1k [35.0..57.6k] | 34 | 1.66 (0.23) | 0.70 | 4.3 | 43 | 0.78 |
| free s1 T8 d32 par | 402k [286..418k] | 2.4 | 1.0 | 0.08 | 15200 | 2.3 | 0.42 |
| free s1 T8 d32 serial | 368k [286..437k] | 2.1 | 0.87 | 0.20 | 5840 | 2.2 | 0.59 |
| free s8 T8 d32 par | 147k [129..225k] | 9.7 | 1.45 (0.21) | 0.68 | 11 | 9.3 | 0.66 |
| free s8 T8 d32 serial | 87k [73..106k] | 13 | 1.3 (0.17) | 0.57 | 7.9 | 14 | 0.63 |

(The last two have only 4 requests per shard per batch: batch size must grow with the shard count.)

### A2: same load per shard, 32 per shard per batch, par, unpinned (load 20-21)
| case | op/s | srv_us | srv_cores | gen_us | gen_cores |
|---|---|---|---|---|---|
| s1 T1, 1 in flight | 7.0k [6.7..24.8k] | 79 | 0.55 | 73 | 0.51 |
| s8 T8, 1 in flight | 41.2k [24.8..47.3k] | 73 | 3.27 | 64 | 2.95 |
| s1 T2 d32 | 302k [293..352k] | 2.8 | 0.94 | 2.2 | 0.70 |
| s4 T2 d128 | 670k [357..798k] | 2.3 | 1.85 | 1.8 | 1.38 |
| s8 T2 d256 | 619k [542k..1.07M] | 2.6 | 1.83 | 1.9 | 1.39 |
| s1 T4 d32 | 405k [404..551k] | 2.6 | 1.08 | 2.3 | 0.94 |
| s4 T4 d128 | 1.12M [607k..1.34M] | 2.4 | 2.63 | 1.8 | 2.05 |
| s8 T4 d256 | 953k [667k..1.17M] | 2.7 | 2.53 | 2.0 | 1.88 |
| s1 T8 d32 | 389k [377..402k] | 2.7 | 1.07 | 2.8 | 1.05 |
| s4 T8 d128 | 912k [713..983k] | 2.5 | 2.28 | 2.2 | 1.99 |
| s8 T8 d256 | 856k [844..999k] | 2.6 | 2.47 | 2.3 | 2.03 |

Ratios per repeat: s4/s1 T2 1.18 2.28 2.27; T4 2.77 1.51 2.43; T8 2.53 1.89 2.27.
s8/s1 T2 1.79 2.11 3.03; T4 2.90 1.65 1.73; T8 2.56 2.27 2.10.

### B: more generator threads (load 19-27)
| case | op/s | srv_us | srv_cores | srv waitfrac | gen_us | gen_cores | gen waitfrac |
|---|---|---|---|---|---|---|---|
| s1 T8 d32 par | 356k [343..382k] | 1.99 | 0.71 | 0.35 | 1.9 | 0.67 | 0.69 |
| s1 T16 d32 par | 356k [336..440k] | 1.87 | 0.67 | 0.39 | 2.3 | 0.83 | 0.81 |
| s8 T8 d256 par | 613k [471k..1.42M] | 1.94 | 1.6 | 0.68 | 1.6 | 1.32 | 0.72 |
| s8 T16 d256 par | 716k [606k..1.83M] | 1.92 | 1.57 | 0.72 | 1.7 | 1.42 | 0.80 |
| s8 T32 d256 par | 1.13M [975k..2.04M] | 1.86 | 2.11 | 0.68 | 1.8 | 2.04 | 0.83 |
| s8 T8 d256 serial | 681k [599..844k] | 3.24 | 2.2 | 0.37 | 2.8 | 1.91 | 0.44 |
| s8 T32 d256 serial | 1.17M [1.08..1.27M] | 2.57 | 3.16 | 0.42 | 2.6 | 3.14 | 0.69 |

### C: pinning of the generator, batches, par (load 25-27, very noisy)
| case | op/s | srv_us | gen_us | gen waitfrac |
|---|---|---|---|---|
| pin s8 T32 d256, gen on 2 CPUs | 321k [315..853k] | 5.2 | 3.8 | 0.86 |
| pin s8 T32 d256, gen on 12 CPUs (includes SMT siblings of server cores) | 378k [259..916k] | 4.2 | 4.4 | 0.70 |
| pin s1 T8 d32, gen on 2 CPUs | 269k [202..556k] | 2.6 | 2.3 | 0.76 |
| free s1 T8 d32 | 234k [185..390k] | 2.5 | 2.6 | 0.77 |
| free s8 T32 d256 | 396k [349..549k] | 2.5 | 4.0 | 0.79 |
| free s1 T8 d128 | 337k [292..683k] | 1.8 | 1.65 | 0.75 |
| free s8 T32 d1024 | 1.07M [828k..2.03M] | 1.8 | 1.8 | 0.79 |

Free s8 T32 d256 was 1.13M in table B and 396k here: absolute numbers and ratios move by 3x with
the other builds. No ratio from this session should be quoted as the H7 scaling figure.

## What changed afterwards

- `emberkv-bench mix --pipeline <d>`; `Client::pipeline` writes every shard before it reads, which
  is what keeps the same number of requests in flight per shard at every shard count.
- `bench.sh h7`: batch of `H7_DEPTH * shards`, the same generator CPUs (both logical CPUs of each
  spare core) for every shard count, CPU use of the generator and of each server thread, and
  `INCONCLUSIVE` for runs that the server did not limit. Zipf is also run at depth 1.

Still open: an acceptance run on an idle machine (`docs/reports/h7.md`).
