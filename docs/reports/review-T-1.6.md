# Review T-1.6

- **Commit:** `8fb7178d0e40449fdb6941efcc8ce85fa5a0a646`
- **Gates rerun:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` and `scripts/lint-core.sh` all pass. The workspace passes 100 tests, including 38 `SimDisk` tests.
- **Verdict:** BLOCK

## Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | [disk.rs:345](crates/emberkv-sim/src/disk.rs:345) | When `Sync` makes a later submitted write durable, `make_durable` erases the bytes of an earlier submitted write that is not yet durable. The contract requires that the earlier write still overlays `stable` once it completes, and that it can still be applied on a crash. The test `durable_later_write_shadows_earlier_pending_write` asserts the opposite of the contract. | Submit A (`0x11`) then B (`0x22`) into the same block at offset 0. Complete B, submit `Sync`, complete A, then complete `Sync`. Only B is synced, so `read` and `read_at` must see `0x11` from A. A crash with all three rates set to 0 must also apply A. Both before and after the actual crash, the value read is `0x22`. A still gets dropped by a crash that applies everything, if A has not completed. |
| 2 | BLOCKER | [disk.rs:275](crates/emberkv-sim/src/disk.rs:275), [disk.rs:308](crates/emberkv-sim/src/disk.rs:308) | A `WriteToken` or `SyncToken` from another disk is accepted if its sequence number matches a pending token. The contract requires a panic on an unknown token. The existing tests only try foreign tokens whose sequence numbers are outside the range already issued. | Create two disks and submit one write on each. Pass the first write token of disk A to `complete_write` of disk B. The write on B completes. Repeat with the first two sync tokens: A's token makes the pending write on B durable. Both calls return normally. |
| 3 | SHOULD FIX | [disk.rs:768](crates/emberkv-sim/src/disk.rs:768) | The check on the probability of holes in torn writes is loose. Changing the probability of applying each segment from `1/2` to `4/9` still passes all 38 `SimDisk` tests. Acceptance 5, on the integrity of each 512-byte segment and on the occurrence of outcomes that are not prefixes, is still checked. | On a copy, set `HOLE_APPLY_NUM = 4` and `HOLE_APPLY_DEN = 9`, then run `cargo test -p emberkv-sim --lib disk::tests`. |
| 4 | SHOULD FIX | [disk.rs:431](crates/emberkv-sim/src/disk.rs:431) | `trim` drops the data but keeps tracking entries for completed writes that were fully trimmed. In a run with no sync or crash, the number of retained entries grows with the number of writes to the same block. | Loop 10,000 times over `submit_write`, `complete_write`, `trim` on one block at `SEG_BASE`. The block reads back 0 and `is_stable` returns `true`, while `Debug` reports `stable_blocks: 0` and `pending_writes: 10000`. |

## What was checked

- Read `git log --oneline -5` and `git show`, and checked each Contract item and the 12 Acceptance criteria. Tests `ac1`–`ac12` pass on the original commit. The extra cases covered `Sync` completing in reverse order, unaligned reads, a sparse disk near the `u64` limit, and old tokens after new tokens were issued.
- Checked INV-10 at `SEG_BASE`, below `SEG_BASE`, and for a write that crosses the boundary. The mark takes effect at submission, survives sync, and is removed exactly in scope on trim or crash.
- Checked the four outcomes on a crash with the extreme profiles and the mixed profile `10/20/30/40`. Two independent processes produced disk images that were identical byte for byte for each seed `0`, `1`, `42` and `u64::MAX`. The images for seeds `0` and `1` differ.
- Seven variants make the tests fail: making data durable on write completion, taking the sync mark at sync completion, changing the tear unit to 1024 bytes, changing the hole probability to `1/3`, skewing the profile ratio, dropping the INV-10 mark, and two token checks across a crash and determinism. Counting the last two checks separately, eight variants in total make the tests fail. The `4/9` variant from finding 3 passes the whole suite.
- Reviewed R4 by eye against D-21 at commit `97fa663`, including calls through type inference, macros and the `emberkv-core` dependencies. Found no run-time I/O, clock reads, random number generation, thread creation, standard `HashMap`/`HashSet`, or `unsafe` in the core. `include_str!` only loads source at compile time for an existing unit test. All experiments ran in `/tmp`, and the worktree was clean after the review.

## Not checked

- `scripts/check.sh` and `scripts/sim.sh quick`, because the branch does not have the two scripts yet.
- INV-13 at the `Runner` level. The comparison run in this pass covers the `SimDisk` disk image after a crash.
## Re-review 2

- **Commit:** `acbb96fb1cafdb02441d8089d59eb5a7e6efe1aa` (`T-1.6: fix review keep earlier pending writes over a later synced write, tag tokens with their disk, tighten holes test, forget fully trimmed writes`)
- **Gates rerun:** `cargo fmt --all -- --check` passes, `cargo clippy --workspace --all-targets -- -D warnings` passes, `cargo test --workspace` passes 107 tests, including 45 `SimDisk` tests, and `scripts/lint-core.sh` prints `LINT OK`.
- **Verdict:** BLOCK

### Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | [disk.rs:358](crates/emberkv-sim/src/disk.rs:358) | When one `Sync` covers two overlapping writes, `complete_sync` applies them in completion order. The earlier-submitted write can overwrite the later-submitted one, changing the data that can be read as soon as `Sync` completes. This case passes on `a4ada8f` and fails on `acbb96f`. | Submit A (`0x11`) then B (`0x22`) into the same block at offset 0. Complete B, then A, then submit and complete one `Sync` covering both. Before `Sync`, `read` returns `0x22`. Right after `Sync`, and after a crash with `lose_pct = 100`, the current code returns `0x11`. The expected result is `0x22`. |
| 2 | SHOULD FIX | [disk.rs:468](crates/emberkv-sim/src/disk.rs:468) | `trim` rescans the block list of the same write after each block it drops. The scan cost grows with the square of the number of blocks when a large write is trimmed in full. | Submit and complete one write of 32,768 blocks from `SEG_BASE`, then time a `trim` over the whole range alone in `--release` mode. The run takes about 136 ms on `acbb96f` and 5.4 ms on `a4ada8f`. |
| 3 | SHOULD FIX | [disk.rs:804](crates/emberkv-sim/src/disk.rs:804) | `ac5_holes` checks the combined apply rate, so it can miss a bias by position, even though the contract sets the probability at `1/2` for each 512-byte segment. | On a copy, still draw from the RNG for each segment, but always apply the first segment and always drop the second segment of each block, keeping the RNG decisions for the other segments unchanged. `cargo test -p emberkv-sim --lib disk::tests` still passes all 45 tests. |
| 4 | NOTE | [disk.rs:477](crates/emberkv-sim/src/disk.rs:477), [disk.rs:508](crates/emberkv-sim/src/disk.rs:508) | After A is fully trimmed, a crash still draws from the RNG for A if A was only submitted. If A completed before `trim`, its tracking entry is removed and the crash skips that draw. This detail changes the tear pattern of B. The contract does not say clearly whether a fully trimmed write still gets an outcome on a crash. | Submit A at `SEG_BASE`, trim A fully, then submit and complete B in the next block. Crash with seed `7` and `holes_pct = 100`. If A completed before `trim`, B applies its segments in the pattern `11110111`. If A was only submitted, the pattern is `01001001`. |

### What was checked

- Read `git log --oneline a4ada8f..HEAD` and `git show` for the commits in that range. Checked all of T-1.6 against the Contract, the 12 Acceptance criteria and sections 3 to 4 of `docs/sim.md`.
- Reran all four earlier findings. When `Sync` covers only B, A still covers `stable` if it has completed, and still gets an outcome on a crash if it has not. Both kinds of foreign token with matching sequence numbers cause a panic before any state changes, and real tokens still work. The `4/9` and `5/9` variants are both caught by `ac5_holes`. After 10,000 rounds of write, complete and trim on one block at `SEG_BASE`, the block reads 0, `is_stable` returns `true`, and `pending_writes` is 0.
- Also checked `Sync` completing in reverse order after a partial trim and a rewrite, old tokens after a crash, unaligned reads, sparse disk bounds near the `u64` limit, and the INV-10 mark at the `SEG_BASE` boundary.
- Compared disk images after a crash from two independent processes with seeds `0`, `1`, `42` and `u64::MAX`. Each pair with the same seed matched byte for byte, even when one process created 500 extra disks before the test case. The images for seeds `0` and `1` differ.
- Reviewed R4 against D-21 at `97fa663`, including macros, calls through type inference and the `emberkv-core` dependencies. All experiments ran on a copy in `/tmp`. The worktree was clean at the end.

### Not checked

- `scripts/check.sh` and `scripts/sim.sh quick`, because the two scripts are not on this branch yet.
- INV-13 at the `Runner` level, because the branch does not have a `Runner` yet. The determinism comparison in this pass covers the `SimDisk` disk image after a crash.
## Re-review 3

- **Commit:** `b530af6af8af6d4ae0187d787ea38b0f850b035f` (`T-1.6: fix review sync applies covered writes in submission order, linear trim, per-position holes test, no crash draw for fully trimmed writes`)
- **Gates rerun:** `cargo fmt --all -- --check` passes. `cargo clippy --workspace --all-targets -- -D warnings` passes. `cargo test --workspace` passes 110 tests, including 48 `SimDisk` tests. `scripts/lint-core.sh` prints `LINT OK`.
- **Verdict:** PASS

### Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | [disk.rs:829](crates/emberkv-sim/src/disk.rs:829) | `ac5_holes` pools the segments at the same position across 16 blocks, so it can still miss a probability bias that only occurs in the first block of a write. | Keep the RNG draw for every segment, but always apply segment 0 and always drop segment 1 of the **first block**. All 48 `SimDisk` tests still pass, even though these two segments are applied 100/100 and 0/100 times respectively. |
| 2 | SHOULD FIX | [disk.rs:1574](crates/emberkv-sim/src/disk.rs:1574) | The test for fully trimmed writes only compares the tear pattern of the write that follows. It misses the RNG draw for a fully trimmed write at the end of a row, which can change the result of the next crash when `Rng` is shared. | On a copy, add one `profile.draw(rng)` call for each empty write at the end of a row, after the writes with bytes are handled. All 48 tests still pass. With seed `7`, submit and complete B, then submit A and trim A fully before it completes. After the crash, B's pattern is still `11110111`, but the value of `rng.next_u64()` differs from the case with only B. |
| 3 | SHOULD FIX | [disk.rs:393](crates/emberkv-sim/src/disk.rs:393) | `complete_sync` has quadratic cost when one sync covers many overlapping writes. For each write that becomes durable, `retain` rescans the block's remaining ID list. | Submit and complete 8,192, then 16,384, then 32,768 writes to one block at offset 0, then complete one sync covering all of them. The medians of 5 runs that time `complete_sync` alone in `--release` mode are about 9.1 ms, 34.0 ms and 173.3 ms respectively. |
| 4 | SHOULD FIX | [disk.rs:488](crates/emberkv-sim/src/disk.rs:488) | A write that is fully trimmed before it completes still keeps the `blocks` allocation at its original size. Only what is needed until `complete_write` should be kept, to validate the token. | Loop 64 times: submit a write of 4,096 blocks at `SEG_BASE`, trim it fully right away, and keep the uncompleted tokens. The disk has dropped all data and the INV-10 mark, but the total capacity of the `Vec`s, now empty of data, is still 4 MiB. |

### What was checked

- Read `git log --oneline 2f6b9cf..HEAD` and `git show` of the single fix commit. Checked the whole Contract and the 12 Acceptance criteria of T-1.6.
- Reran the two overlapping-sync cases. When one sync covers both A and B, submitting A (`0x11`) before B (`0x22`) and completing B before A gives `0x22` before the sync, after the sync and after a crash with `lose_pct = 100`. When only B is in the sync mark and A completes after the sync is submitted, `read` and `read_at` change from `0x22` to `0x11` when the sync completes. B has entered `stable`, while A is still not durable and keeps overlaying B. If A has only been submitted, it can still be applied on a crash.
- The agent's reasoning about sync matches the overlay rule in the spec. A sync can change the value read when a write moved into `stable` covers an older write still in the overlay. The reference model checks both cases. Removing the submission-order step makes both the specific case test and the model test fail. A variant that makes only the first block of each write durable is also caught by the model test. [T-1.6 Contract](docs/stages/stage-1.md:304), [sim.md section 3](docs/sim.md:48)
- Both kinds of foreign token with matching sequence numbers cause a panic before any state changes, and real tokens still work. After 10,000 rounds of write, complete and trim at `SEG_BASE`, the block reads 0, `is_stable` returns `true` and `pending_writes` is 0. The trim case of 32,768 blocks has a median of about 5.0 ms on the current commit, compared with 128.8 ms on `acbb96f`.
- The `4/9` and `5/9` variants, and the variant that forces the first segment to apply and the second to be dropped in **every** block, all make `ac5_holes` fail. Following the coordinator's decision, seed `7` gives the pattern `11110111` and the same RNG state after the crash, whether the fully trimmed write had completed, had not completed, or never existed. The case where the fully trimmed write is at the end of a row, and the case where it is the only write, were also checked.
- Also checked sync completing in reverse order after a partial trim and a rewrite, the INV-10 mark when a write crosses `SEG_BASE`, old tokens after a crash, unaligned reads, and sparse disk bounds near `u64::MAX`. Compared the bytes and RNG state with an independent crash model across 101 seeds. Disk images from two independent processes match for seeds `0`, `1`, `42` and `u64::MAX`, even when one process creates 500 extra disks.
- Reviewed R4 by eye against D-21, including dependencies, macros and calls through type inference. The lint version after D-21 also prints `LINT OK` and `LINT SELF-TEST OK` on a copy. All experiments ran in `/tmp`. The worktree is clean and `HEAD` is unchanged.

### Not checked

- `scripts/check.sh`, `scripts/sim.sh quick` and INV-13 at the `Runner` level, because this branch has neither script nor `Runner`. The determinism comparison in this pass covers the `SimDisk` disk image and the RNG state after a crash.
