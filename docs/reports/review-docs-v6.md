# Review commit 9410845, code part (round 1)

**Verdict: PASS**

No BLOCKER findings. The code matches the spec in every case tested. The four SHOULD FIX findings are three places where tests do not yet pin down behavior the code does correctly, and one case where `Debug` output exceeds 300 characters.

## Findings

| Level | file:line | Problem | How to reproduce |
|---|---|---|---|
| SHOULD FIX | `crates/emberkv-core/src/api.rs:287` | T-1.4 says the string of an `Event` or `Action` is "always shorter than 300 characters", but `Debug` of `Action::Fatal` prints the whole `reason` with no limit. Not rated BLOCKER because: the contract only says how to do it for `Op` and `Response`; acceptance 5 passes; every existing `reason` in the repo is short; and `Fatal` is an `Action`, so it does not enter the `Runner` trace. Fix: truncate `reason` in `Debug` (`Runner` takes `reason` directly, so the failure report loses nothing), or record the exception in the spec. | `format!("{:?}", Action::Fatal { reason: "r".repeat(400) })` is 420 characters long. 100 `\u{1}` characters give 520 characters, because they are escaped. |
| SHOULD FIX | `crates/emberkv-sim/src/checker.rs:339`, `:356` | No test holds that `after_step` still counts steps while the machine is `Booting` or `Stopped`. The comment at line 356 says "the step count kept running meanwhile", but each phase runs 8 steps with `check_every = 4`, so counting or not counting gives the same result. | Mutant: add `if !checkable(m) { return Ok(()); }` before `self.steps += 1`. The whole workspace stays green. Fix: let the `Booting` phase run a number of steps that is not a multiple of the cycle, for example 6. |
| SHOULD FIX | `crates/emberkv-core/src/api.rs:126` | The hand-written `Debug` of `Response` can print a wrong error code name, and no test catches it. Before, derive guaranteed this. The `toy.rs` test compares the `Debug` string on both sides, so it does not see it either. | Mutant: `ErrFull` prints `"ErrTooLarge"`, or `NotFound` prints `"Ok"`. Both survive. Fix: one test that lists every variant with its expected string. |
| SHOULD FIX | `crates/emberkv-sim/src/model.rs:801` | No test holds the value-length comparison, although the spec requires comparing both length and CRC32C. | Mutant: remove the line `p.value_len == value.len()`. The whole workspace stays green. A test can be built: append 4 bytes to a value, computed so the CRC does not change. I built a pair of 28- and 32-byte values like that; the current code correctly reports `INV-2`. |
| NOTE | `crates/emberkv-sim/src/harness.rs:122` | `action_log` now holds only the length and the first 16 bytes of the value. Two replies that differ from byte 17 on give the same line. Existing tests are not affected, but later tests should not use the log to compare content or determinism; use `take_replies` or `Action::digest`. This should be noted in a comment. | Reading the code. |
| NOTE | `crates/emberkv-sim/src/runner.rs:82` | T-1.8 lists "key" and then "the length and first 16 bytes of the value". The trace cuts the key at 16 bytes too. The cut is needed to stay under 300 characters (a 255-byte key in hex form already takes 510 characters), and the keys of the current workload are 8 or 11 bytes long, so they fit. A scenario with long keys that share the first 16 bytes would give a trace that cannot tell them apart. | Reading the code and `workload.rs`. |
| NOTE | `crates/emberkv-core/src/api.rs:451`, `:468` | The `DiskView` comment mentions only `check_invariants`, but `check_quick` now also receives it. The `check_quick` comment does not say that the error string must start with the invariant ID, although `Checker` depends on that. | Reading the code. |

## Checked

**Gates.**
- `scripts/check.sh`: `CHECK OK` (fmt, clippy `-D warnings`, test, lint-core).
- `scripts/sim.sh quick`: `SIM OK 0`. At this commit the script only runs `--regressions` and the list is empty, so this result proves nothing about seeds.
- To compensate, I ran `run_seed` for seeds 0 to 299 of `toy` on both 9410845 and e40064a: all 300 seeds passed, and the digests were identical.

**String lengths, at the largest numeric values.**
- The longest `Event` is PUT: 226 characters with a 255-byte key and an 8,192-byte value.
- The longest `Action`, excluding `Fatal`, is `Write` with `IoBuf::Shared`: 196 characters. `Reply` carrying a `Value`: 124. `Read`: 86.
- The longest trace line works out to 287 characters, including `step=`, `t=` at `u64::MAX`, and `bad: false`. This is the sum of the measurements above; the existing test runs with `step` at `u32::MAX`.

**CRC32C.**
- Compared with a bit-by-bit implementation written by hand and the `crc32c` crate: every length from 0 to 130 at 9 start positions, and nearly 1.4 million ways to split into three parts.
- Compared with the bit-by-bit version: a message with one bit set, lengths 255, 4096, 8192, 8205 (sampling bit positions).
- No `unsafe`. Release build speed: about 2,300 MB/s, the old version 540 MB/s (measured once).

**`after_step`.** Compared with an independent calculation over 20,000 steps, with 9 `Booting` lengths and 6 `check_every` values (1, 7, 64, 256, 4096, 5000), with segments of `Stopped`, `Booting` again, and `Draining`. The number of calls is correct at every step. A step that coincides with two cycles calls only `check_invariants`.

**Mutants.** 26 mutants, 22 caught. The four that survived are in the three SHOULD FIX findings above. The caught groups: the CRC table and loop; calling both functions at a coinciding step; dropping the full check; dropping the quick check; checking while `Booting`; the default of `check_quick`; the 16-byte size; `ttl_s`; `bad`; swapping key and value; dropping the CRC or key in `Model`; `check_every` not taken from the scenario.

**Reading and cross-checking.**
- `[profile.dev] opt-level = 1` is present; the release profile is unchanged.
- The new constants and the constants with changed values match `formats.md` section 1.
- `Model` no longer keeps the value anywhere.
- `Runner` converts events to strings only when a check fails.
- `Harness` calls no check function, before and after the commit alike.
- Acceptance 9, newly added to T-1.8, already has a test: `shutdown_drains_then_stops` in `toy.rs`.
- R4: the additions to the core are only constants, `Debug`, and one default function.
- Failure report: the `Model` message is unchanged; the trace still has the type, connection, request count, class, TTL, the `bad` flag, and the value signature (first 8 bytes).

## Not checked

- The `Shard`'s own `check_quick`: belongs to T-2.6, not yet present at this commit.
- `check_every = 256` for scenarios from `cold-read`: no such scenario exists yet.
- The `FAIL` line and the printing of the trace to the screen: belong to T-1.10. I checked only `Failure::trace`.
- Crashes, reopens, and the five planted bugs of the toy store: belong to T-1.9.
- Two values with the same length and the same CRC32C but different content will not be detected. The spec accepts this.
- Did not review the `docs/` part of the commit, nor the other `task/*` branches.
