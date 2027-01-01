# T-9.13: H4 with few connections

The `b9b100b` pilots used a 2 GiB shard, 0.5 GiB RAM, 75% fill and 1x
overwrite, with 1 KiB values and 2,083,380,000 client bytes per run. All
completed with zero `ERR_FULL`. H4 counts the four server write counters
over the overwrite phase, divided by client bytes.

| Workload | Conns | D0 bytes | D1 bytes | D2 bytes | CKPT bytes | Total WAF |
|---|---:|---:|---:|---:|---:|---:|
| Zipf 0.99 | 8 | 3498233856 | 2003828736 | 780140544 | 1035362304 | 3.5124 |
| Zipf 0.99 | 32 | 2405851136 | 1911554048 | 391118848 | 768172032 | 2.6288 |
| Uniform | 8 | 3361218560 | 2839543808 | 6390022144 | 2136473600 | 7.0689 |
| Uniform | 32 | 2381406208 | 2349858816 | 2529165312 | 1219354624 | 4.0702 |

## D0 model

With the H4 script's default 16-byte key, each PUT counts 1040 client bytes
and encodes to 1072 bytes (32-byte header, key, value, already 8-byte aligned).
That is 2,003,250 overwrites and an unpadded D0 ratio of 1072 / 1040 = 1.0308
before segment headers. The H4 load runs `mix --ops` closed loop at depth 1.
Each connection waits for its reply before issuing its next PUT. Fewer
connections limit the number of requests that can gather during an in-flight
commit. [bench.sh](../../scripts/bench.sh), [record.rs](../../crates/emberkv-core/src/record.rs), [ops.rs](../../crates/emberkv-core/src/ops.rs), [mix](../../crates/emberkv-bench/src/lib.rs).

One D0 commit emits one write per affected segment, waits for the writes,
then syncs before acknowledging. An idle writer starts as soon as the pump
runs with records queued. Records that arrive while it is busy can join the
next commit. Each write rounds its end up to a 4096-byte boundary, and the
open segment's next append starts there. A block is submitted only once.
[commit.rs](../../crates/emberkv-core/src/commit.rs), [sched.rs](../../crates/emberkv-core/src/sched.rs).

For `n` records in one write, `D0(n) = 4096 * ceil((1072*n + h)/4096)`,
where `h` is 64 on a fresh segment and 0 otherwise. Sum `D0(n)` over all
writes and divide by `1040 * sum(n)`. Split any commit crossing a segment
boundary into its separate writes. With `h = 0`, the ratio for one record
is 3.938, three give 1.313, four give 1.969, five give 1.575, seven give
1.125, and ten give 1.182. Crossing a block boundary can raise the ratio
even as the batch grows. The padding per write is less than 4096 bytes.

| Workload | Conns | D0 / client | D0 bytes per PUT above 1072 |
|---|---:|---:|---:|
| Zipf 0.99 | 8 | 1.6791 | 674.3 |
| Zipf 0.99 | 32 | 1.1548 | 129.0 |
| Uniform | 8 | 1.6133 | 605.9 |
| Uniform | 32 | 1.1430 | 116.8 |

The excess is derived from the counters. It includes segment headers and
block padding. As a scale check, the 8-connection ratios fall between the
four- and five-record examples, and the 32-connection ratios between the
seven- and ten-record examples. The actual mixture requires batch-level
data. The smaller batches at eight connections are an inference. Check the mean
using the overwrite delta of `commit_records` divided by that of `commits`.
Check padding directly with `commit_pad_bytes` and use a records-per-write
histogram for the distribution.

## Cleaner and checkpoints

**From the code.** D0 padding advances the append cursor and uses up 1 MiB
segments sooner per client byte. At low free space the cleaner sweeps
eligible sealed segments covered by the durable checkpoint. It skips
padding and copies live records from D0 to D1, from D1 to D2, and from D2
back to D2. For near-full segments the victim score uses the live record
fraction and age, even when internal padding adds space pressure. Swept
segments remain `PendingFree` until a checkpoint takes effect. More padded
D0 bytes also reach the D0 byte checkpoint trigger with
fewer client bytes (default 2 GiB of D0 writes). A timer with D0 progress
and segment pressure can trigger checkpoints too. The space rules cover
pending segments and a stalled cleaner with work a checkpoint can unlock.
Each checkpoint writes the full index and segment metadata plus two
superblocks. It first flushes and syncs pending copies, rounding each
nonempty D1/D2 write to 4 KiB. More frequent flushes can add padding there.
[cleaner.rs](../../crates/emberkv-core/src/cleaner.rs), [dstream.rs](../../crates/emberkv-core/src/dstream.rs), [reclaim.rs](../../crates/emberkv-core/src/reclaim.rs), [ckpt.rs](../../crates/emberkv-core/src/ckpt.rs).

**Likely in these pilots.** Higher segment consumption per overwrite can
force cleaning after fewer overwrites, leaving more live records to move.
Survivors take space in D1 and D2, and repeated D2 sweeps can amplify the
extra work. Uniform overwrites can leave more survivors in candidate
segments than Zipf, where many updates hit the same hot keys. From 32 to
8 connections, added D0 WAF is 0.524 of the 0.884 total increase for Zipf
and 0.470 of the 2.999 increase for uniform. Uniform D2 alone adds 1.853.
Separating copy volume from padding and identifying checkpoint triggers
requires more data. Compare sweep counts and live bytes by source stream,
copy padding, and checkpoint counts and reasons to test this explanation.

## Options after the campaign

| Option | Expected effect | Latency cost | Risk and size |
|---|---|---|---|
| Pipeline a few PUTs per connection | Give D0 more records to batch at the same connection count | More requests can queue behind a sync or a hot key, raising tail latency | Small benchmark change to support fixed-work `--ops` with pipeline depth. Higher depth changes the offered load and key contention. |
| Bounded group-commit wait in the shard | Give a small queue time to reach the next efficient block packing point | Adds up to the configured wait before submission, most visible for sparse writes | Moderate scheduler and simulator change. Test timer races, reserve pressure, shutdown and crash recovery. Keep replies after sync. |

Start with a fixed-work pipeline sweep after the campaign. Measure padding
per PUT, total WAF and p99 at both connection counts. If larger batches
help and depth-1 clients need the gain, try a bounded group-commit wait
and compare p99 with the H6 budget.
