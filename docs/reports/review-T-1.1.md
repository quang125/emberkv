# Review T-1.1

- **Commit:** `ca40d8abe58c189533f74afccc6f10b1de0df6db`
- **Gates rerun:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` and `scripts/lint-core.sh` all pass. `cargo +nightly miri test -p emberkv-buf` passes 6/6 tests.
- **Verdict:** **PASS**

## Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | [crates/emberkv-buf/src/lib.rs:148](crates/emberkv-buf/src/lib.rs:148) | The alignment test uses `ALIGN` itself as the divisor, so a change that breaks the 4096-byte alignment requirement could slip through. | On a copy in `/tmp`, change `ALIGN` to `2048`. `cargo test -p emberkv-buf` still passes 6/6. |
| 2 | SHOULD FIX | [crates/emberkv-buf/src/lib.rs:223](crates/emberkv-buf/src/lib.rs:223) | The `Debug` test searches for the string `ff5a`, so it can miss the case where byte 17 is printed in a separate field. | On a copy in `/tmp`, add an `extra` field that shows `all[16..17]` in `Debug`. The output gains `extra: 5a` and all six tests still pass. |

## What was checked

- Reviewed all four `unsafe` blocks and their `// SAFETY:` comments. `Layout` checks the size before allocating, the two slice constructors use the correct length and borrow for the owner's lifetime, `Clone` allocates its own region, and `Drop` frees with the original `Layout`. Miri reports no undefined behavior or leaks across the six tests.
- Checked the API against the T-1.1 contract, `architecture.md` sections 3 and 4.1, and `formats.md` section 1. Checked all six acceptance criteria, including the case where the length is a multiple of `ALIGN` but exceeds the `Layout` limit. Found no overflow path or `panic` caused by the input length.
- Wrote and read back the data correctly through a file opened with `O_DIRECT` at three sizes: 4096, 8192 and 1,048,576 bytes. These tests ran on a copy of the commit in `/tmp`.

## Not checked

- This branch does not have `scripts/check.sh` and `scripts/sim.sh` yet, so the two scripts could not be run. The four replacement commands passed, as noted above.
- The out-of-memory path in the allocator was checked only by reading the code.
