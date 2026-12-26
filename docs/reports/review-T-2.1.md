# Review T-2.1

- **Commit:** `1d27f0e4b2a4044f66254fabd39f0cc7792edfa7`
- **Gates rerun:** `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` pass. `cargo test --workspace` passes 90 tests, including 41 tests of `record`. `scripts/lint-core.sh` prints `LINT OK`.
- **Verdict:** BLOCK

## Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | [record.rs:452](crates/emberkv-core/src/record.rs:452) | `Stopped.offset` points into the byte-0 buffer if the next record is in a later block. The Contract and acceptance 9 require the offset of the next record that was not visited. The current tests place the records next to each other. | Place three 40-byte records at `64`, `104` and `4096`, so the middle area is filled with 0. Make the callback return `false` on the second call. The result is `Stopped { offset: 144 }`. The required offset is `4096`. Calling again from `144` still visits the third record. |
| 2 | BLOCKER | [record.rs:152](crates/emberkv-core/src/record.rs:152) | `encode` produces field combinations that `formats.md` section 6 forbids. A hot copy exists only in the durable class, cache records use LSN 0, and delete records have an empty value. The round-trip test treats these invalid combinations as valid. | Encode and decode three cases: a cache record with a valid `home`, a cache record with `lsn = 1`, and a delete record with `value = b"x"`. All three `decode` calls return `Ok`. |
| 3 | BLOCKER | [record.rs:220](crates/emberkv-core/src/record.rs:220) | `decode` checks the `home` address before the CRC. The Contract requires returning `BadCrc` when the checks before it have passed and the CRC is wrong. | Take the sample `GOLDEN_HOT`, flip the lowest bit of byte `37` and keep the CRC unchanged. The length, version, flag and formula checks all pass. The actual result is `BadLimits` instead of `BadCrc`. |
| 4 | SHOULD FIX | [record.rs:417](crates/emberkv-core/src/record.rs:417) | The test suite does not lock the `SEG_SIZE` boundary when the input slice contains bytes of the next segment as well. | Remove `.min(SEG_SIZE)` in a copy. All 70 core tests still pass. With a slice of length `SEG_SIZE + BLOCK` that has a valid record at exactly `SEG_SIZE`, the mutant goes into the next segment. |
| 5 | SHOULD FIX | [record.rs:204](crates/emberkv-core/src/record.rs:204) | The test suite does not lock the order between `BadVersion` and `BadReserved` of a record. | Swap the two checks in a copy. All 70 core tests still pass. When `ver = 2` and bit 7 of `flags` is also set, the original returns `BadVersion`, while the mutant returns `BadReserved`. |
| 6 | SHOULD FIX | [record.rs:232](crates/emberkv-core/src/record.rs:232) | The additions in `val_at` and the end point of the value use `+` directly. `PROCESS.md` section 6 requires overflow-checked arithmetic for lengths and offsets. The current limits keep these additions within the safe range. | Along the `decode` path, after the key and value limit checks, compare `key_at + key_len` and `val_at + val_len` with the rule in section 6. |

## What was checked

- Read `git log --oneline -5` and the diff of the commit. Checked the public API, the traits, the length formulas, the byte-0 buffer, the `next_seg` sentinel, the stream code table, and the error order of the two decoders.
- Checked all nine acceptance criteria against the tests. Criteria 1, 2, 3, 4, 6, 7 and 8 have matching tests, including boundary sizes, `set_home`, flipping each bit, and 100,000 random buffers with a fixed seed. Criterion 5 is checked with block-jump cases, skipping the byte-0 area, and stopping at the first bad record. The case that stops before the buffer for criterion 9 reproduces finding 1 in both debug and release.
- Built three record samples and two segment-header samples independently in Python from `formats.md`. All five match byte for byte. The CRC32C of a record covers bytes 4 through the end of `total_len`, including the padding. The CRC32C of the segment header covers bytes 0 to 59.
- Checked a record that ends exactly at `SEG_SIZE`, a record that crosses the boundary even though the slice has only some of its bytes, `total_len = u32::MAX - 7`, and an offset starting near `u32::MAX`. No panic or overflow was found on the read paths tried.
- Tried six mutants in a copy. The tests catch four of them, at the start of the CRC, the `epoch` of the segment header, the reserved byte, and the step over the byte-0 area. The two mutants that survive are noted in findings 4 and 5.
- Manual review of R4 under D-21, reading from commit `97fa663`. Went through the CRC calls, type conversions, address lookups, stream lookups and the macros on the run path. No I/O, clock, random source, thread, `HashMap`, `HashSet` or `unsafe` was found. The deterministic generator lies inside `#[cfg(test)]`. All tests ran in `/tmp`. The worktree is clean after the review.

## Not checked

- `scripts/check.sh` and `scripts/sim.sh quick` could not be run because the branch lacks both scripts.
- INV-7 has only been checked at the decode and record-walk layer. The check of slot-to-record matching for index slots, buckets, tags, classes and segment state belongs to T-2.6.
## Re-review 2

- **Commit:** `220039001f2772d32698db981d21588312b20255` (`T-2.1: fix review Stopped skips zero runs, section 6 combinations, unlisted checks after CRC`)
- **Gates rerun:** `cargo fmt --all -- --check` passes, `cargo clippy --workspace --all-targets -- -D warnings` passes, `cargo test --workspace` passes 99 tests (50 tests of `record`), `scripts/lint-core.sh` prints `LINT OK`.
- **Verdict:** PASS

### Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX | [record.rs:224](crates/emberkv-core/src/record.rs:224) | The test suite does not lock the order between `TooShort` from missing bytes compared with `total_len` and `BadVersion`. | In a copy, move the `ver` check to just before the `buf[..total_len]` access. All 79 core tests still pass. For a record with `total_len = 48`, `ver = 2`, a slice of 40 bytes and `max_len = 48`, HEAD returns `TooShort`, while the mutant returns `BadVersion`. |
| 2 | SHOULD FIX | [record.rs:189](crates/emberkv-core/src/record.rs:189) | The two additions in `decode` mentioned in the previous review now use `checked_add`. The end point calculations of the key and value in `encode` still use `+` directly. `PROCESS.md` section 6 requires overflow checks when computing lengths and offsets. The current key and value limits keep these additions within the safe range. | Trace `pos + key_len`, `pos += key_len` and `pos + val_len` in `encode`, then compare with section 6. |
| 3 | SHOULD FIX | [record.rs:128](crates/emberkv-core/src/record.rs:128), [record.rs:215](crates/emberkv-core/src/record.rs:215) | The public documentation of `encode` and `decode` links to the private function `combination_ok`, which causes a warning when the public documentation is built. | `RUSTDOCFLAGS='-D warnings' cargo doc -p emberkv-core --no-deps` passes at `3e4948b` and fails at HEAD with two `rustdoc::private_intra_doc_links` errors. |

### What was checked

- Read `git log --oneline 3e4948b..HEAD`, the `git show` of the fix commit, and the whole T-2.1 implementation. Checked the API, data types and all nine acceptance criteria against the spec. `docs/STATE.md` on the branch records stage 0, so the review scope follows the approved T-2.1 spec, which is what the request specifies.
- Reproduced all three BLOCKER findings on `3e4948b`. At HEAD, the callback stops after exactly two calls and resumes from offset `4096`. `encode` panics with exactly the three field combinations the coordinator named. `decode` returns `BadLimits` when the CRC is correct and `BadCrc` when the CRC is wrong. The case that flips byte `37` of `GOLDEN_HOT` also returns `BadCrc`.
- Re-added the two sensitivity holes from the previous review. Removing the `SEG_SIZE` limit or swapping `BadVersion` with `BadReserved` passes the 70 old core tests. The current test suite catches both, and catches 11 of 12 mutants tried on HEAD. The mutant that survives is recorded in finding 1.
- Built three record samples and two segment-header samples independently, matching byte for byte. Checked all 256 stream codes against table 7.2, tried the matrix of flag, LSN and value combinations, and ran nine independent cross-check tests in both debug and release. Manual review of R4 under D-21, tracing the calls and macros on the run path. All tests ran in `/tmp`. The worktree is clean after the review.

### Not checked

- `scripts/check.sh` and `scripts/sim.sh quick` are absent from the branch. The four required gate commands were run directly.
- The part of INV-7 that checks index slots, buckets, tags, classes and segment state belongs to T-2.6. This review covered the decode and record walk of T-2.1.
