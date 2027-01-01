# T-9.6 Simulator CPU time

## Profile

The release baseline was profiled with a 1 ms process CPU timer and stack
sampling because `perf` was unavailable. The sampler ran outside the tree.
Shares are inclusive and can overlap. External library samples are grouped
by their Rust callers where those frames are available.

| Baseline hotspot | cleaner (3,977 samples) | all (4,596 samples) |
|---|---:|---:|
| CRC32C update | 28.7% | 28.2% |
| Structural checks, including CRC and disk reads | 35.0% | 16.6% |
| CRC inside structural checks | 12.4% | 4.8% |
| Aligned buffer allocation and zeroing | 8.7% | 11.4% |
| Fake disk range reads | 6.8% | 3.7% |
| Action digest, including CRC | 4.0% | 4.9% |

## Change

The slicing-by-16 CRC folds the twelve bytes independent of the previous
register first and XORs that register with the first four bytes as a
little-endian word. The same table entries contribute to the same checksum.
A 5,000 MiB CRC benchmark took 2.08 to 2.13 user seconds before and 1.06 to
1.11 after, with equal checksums at 256, 4,092 and 8,192 byte update sizes.

In a same-session eight-seed comparison, CRC alone moved cleaner from
11.31 to 8.46 user seconds and all from 12.53 to 10.70. Copying straight into
an aligned allocation then measured 8.54 and 10.55 seconds. Direct aligned
disk reads, packed disk storage and borrowed check reads were also tried.
Their gains varied across the two scenarios and reruns, so the final change
keeps the CRC optimization and the digest check used for the comparison.
