# Review T-2.7

- **Commit:** `1a1b73f1f2a5811a322da6c70f3581a6a20e6c9a`
- **Gates rerun:** `cargo fmt --all -- --check` passes. `cargo clippy --workspace --all-targets -- -D warnings` passes. `cargo test --workspace` passes, 33 tests including 19 tests of `emberkv-proto`. `scripts/lint-core.sh` passes (`LINT OK`).
- **Verdict:** BLOCK

## Findings

| # | Level (BLOCKER, SHOULD FIX, NOTE) | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | [lib.rs:193](crates/emberkv-proto/src/lib.rs:193), [lib.rs:375](crates/emberkv-proto/src/lib.rs:375) | The Contract requires the `class` byte to be `0` for `HELLO` and `STATS`. The decoder accepts `1` and returns `Ok` with `Class::Durable`. The encoder also writes `1` if it receives `Class::Durable` for these two commands. | Call `parse_request` with a `HELLO` or `STATS` frame of 16 bytes, `class = 1`, empty key and value. The result is `Frame { frame: Ok(...), consumed: 16 }`. Encode the matching struct: the byte at offset 5 is `1`. |
| 2 | BLOCKER | [lib.rs:886](crates/emberkv-proto/src/lib.rs:886) | Acceptance test 5 checks only `req_id & 0xF000` in a table of 12 error cases. Wrong bits outside that mask still pass the test, although the client needs all 32 bits to match a response to a request under INV-22. The decoder of the commit returns the right ID in the independently checked cases. | In a copy in `/tmp`, clear the 4 low bits of `req_id` in the unknown-`opcode` branch. All 19 existing tests still pass. An independent test that compares all 32 bits catches the error. |
| 3 | SHOULD FIX | [lib.rs:813](crates/emberkv-proto/src/lib.rs:813) | The upper-bound test of the response takes its limit from the same constant that the cutter uses. Changing the wrong constant shifts the test input too, so the test does not lock the body limit of the frame at `65 544` bytes under the protocol. | In a copy in `/tmp`, change `FRAME_RESP_PAYLOAD_MAX` from `65_536` to `65_537`. All 19 existing tests still pass. An independent test with `frame_len = 65_545` gets `NeedMore` instead of `Fatal`. |
| 4 | NOTE | [lib.rs:224](crates/emberkv-proto/src/lib.rs:224), [lib.rs:297](crates/emberkv-proto/src/lib.rs:297) | Both decoders ignore the reserved byte. `protocol.md` sections 3 and 4 give the value on the wire as `0`. The Contract of T-2.7 does not say what to return when the value is not `0`. | Change the first reserved byte of a valid response, or of a valid `HELLO` payload, to `1`. `parse_response` still returns `Frame`, and `Hello::decode` still returns `Some`. |

## What was checked

- Checked all nine acceptance criteria, the signatures and public types, the `Opcode` and `Status` codes, the little-endian layout, the 24-byte `HELLO` payload, and the source of the limit constants in `emberkv-hash`.
- Checked the frame cutting of INV-22. The cutter checks the limit and the full frame body before copying data. Checked separately `NeedMore`, `Fatal`, the order `ERR_BAD_REQUEST` before `ERR_TOO_LARGE`, the full `req_id`, and `consumed` when the next frame lies right after the bad frame.
- Ran the existing test with 100,000 random buffers and a temporary test on 106,288 request combinations. Also checked all 256 values of the `status` byte and the length boundaries taken directly from the spec. All tests and the two copies used to check test sensitivity are in `/tmp`.

## Not checked

- `scripts/check.sh` and `scripts/sim.sh` are not on this branch.
- INV-22 over TCP from start to end, including sending exactly one response and keeping or closing the connection, needs the control layer of T-2.8. This session checked up to the result returned by the frame cutter.
## Re-review 2

- **Commit:** `a197b8e571a21fbce9535bc7d9bda193e63737f4` (`T-2.7: fix review class byte 0 for HELLO/STATS, full req_id checks, literal response limit test`)
- **Gates rerun:** `cargo fmt --all -- --check` passes. `cargo clippy --workspace --all-targets -- -D warnings` passes. `cargo test --workspace` passes 36 tests, including 22 tests of `emberkv-proto`. `scripts/lint-core.sh` passes (`LINT OK`).
- **Verdict:** PASS

### Findings

None.

### What was checked

- **BLOCKER #1:** Retried with `HELLO` and `STATS` frames of 16 bytes. The encoder writes `0` at offset 5 for both `Class::Cache` and `Class::Durable`. The decoder accepts class byte `0` or `1` and returns `Class::Cache`. Every class byte from `2` to `255` returns `ERR_BAD_REQUEST` with the correct `req_id` and `consumed = 16`. GET, PUT and DELETE keep their valid classes.
- **BLOCKER #2:** Cleared the 4 low bits of `req_id` in the unknown-opcode branch on a copy. Both `bad_request_carries_req_id` and `bad_request_checked_before_too_large` catch the error. On the review commit, the table of 16 cases checks all 32 bits of `req_id`, the error code and `consumed`.
- **SHOULD FIX #3:** Changed `FRAME_RESP_PAYLOAD_MAX` from `65_536` to `65_537` on a copy. The new test catches the error, because the prefix `65_545` returns `NeedMore` instead of `Fatal`. On the review commit, a response body of exactly `65_544` bytes is cut with `consumed = 65_548`.
- Checked the whole crate against the nine acceptance criteria. Four independent tests pass in both debug and release, covering all 65,536 pairs of opcode and class bytes, 1,568 boundary cases of request length, and all 256 status codes. Checked the order `ERR_BAD_REQUEST` before `ERR_TOO_LARGE`, the position of `Fatal`, integer overflow, the next frame after an error, and the little-endian layout of the `HELLO` payload. The existing test with 100,000 random buffers also passes. All tests ran in `/tmp`. The worktree is clean.

### Not checked

- The behavior over TCP of INV-22 and INV-23, including sending exactly one response and keeping or closing the connection, needs the control layer of T-2.8. This session checked up to the result of the frame cutter.
- The branch does not yet have `scripts/check.sh` and `scripts/sim.sh`.
