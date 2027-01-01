# Stage 8 Review (`base-stage-6..HEAD`)

- **Commit:** `b2de600a590e646535cc9b34d280969530100554` (`task/T-8.4`)
- **Base:** `base-stage-6` (`2a4ef6c`)
- **Overall:** No BLOCKER found; all four reviewed tasks **PASS** with 2 `SHOULD FIX` and 3 `NOTE` items.

## Verdicts per task

| Task | Commits | Verdict | Summary |
|---|---|---|---|
| T-8.1 (merge with T-9.1) | `fb35f2f` (parents `2a4ef6c`, `3204681`) | **PASS** | All T-8.1 format/open checks and T-9.1 embedded-store checks preserved after moving open logic to `emberkv_uring::store`. One test-coverage `NOTE` (#3). |
| T-8.2 | `7bfd13c` | **PASS** | One thread, ring, file, and port (`port_base + id`) per shard; `--pin` via safe `emberkv_uring::sys` wrappers; `Fatal` exits non-zero without graceful shutdown; no hidden shared state; `lint-core.sh` shared-state scan passes. One `SHOULD FIX` (#2). |
| T-8.3 (review-1 fixes) | `0cae151`, merged in `63f7d99` | **PASS** | All five findings of `docs/reports/review-T-8.3.md` are fixed and covered by tests (idle peek + `rbuf` check + randomized `next_req_id`, `HELLO` reserved/limits validation, rejecting-shard assertions, `FakeCluster::drop` stream shutdown, writer-thread spawn error propagation). One `NOTE` (#4). |
| T-8.4 | `b2de600` | **PASS** | `SIGTERM` delivers `Shutdown` to all shards and exits 0 after the last `Stopped`; second `SIGTERM` exits immediately via async-signal-safe `libc::_exit(128 + sig)`; warm vs crash-recovery split and 4-shard `kill -9` verified. One `SHOULD FIX` (#1) and one `NOTE` (#5). |

## Findings

| # | Level | Task | File:line | Problem | Reproduction |
|---|---|---|---|---|---|
| 1 | SHOULD FIX | T-8.4 | `crates/emberkv-server/src/store.rs:511-534`, `crates/emberkv-uring/src/store.rs:193-233` | `sys::stop_flag()` installs the `SIGINT`/`SIGTERM` handler before `open_store_until` and `bind_until`, neither of which checks `stop`. A `SIGTERM` received while waiting on a busy file lock or busy port is ignored for up to `RETRY_FOR` (5 s) and then exits with code 1 (`the store is in use` / `Address already in use`). Worse, if the lock/port frees after `SIGTERM` already arrived, `run_store_inner` still spawns all shards, boots them (mutating superblocks on disk: `sb_seq` 2->4, `epoch` 0->1, `clean` false->true), and only then shuts down. | Probe A1: hold lock on `shard-000.dat`, start `emberkv-server run`, send `SIGTERM` at 200 ms -> exits after 4.82 s with code 1 (`in use`). Probe A2: release lock 500 ms after `SIGTERM` -> exits 0 after advancing `sb_seq` 2->4 and `epoch` 0->1 on both shards. Probe A3: hold `port+1`, send `SIGTERM` at 200 ms -> exits after 4.84 s with code 1 (`Address already in use`). Check `stop` in retry loops and before `serve_shards` (or install handler after open/bind). |
| 2 | SHOULD FIX | T-8.2 | `crates/emberkv-server/src/store.rs:582-591,644-651` | (a) `EndProcessOnPanic` has no test: a shard thread panicking while other shards run is never exercised. (b) If `thread::Builder::spawn` fails for shard `k > 0`, `serve_shards` returns `Err` while shards `0..k` stay detached and running; CLI `main` exits immediately, but an in-process caller of `run_store`/`execute` is left with live shard threads holding locks and ports. | Planted bug PB1 (`EndProcessOnPanic::drop` disabled with `if false && thread::panicking()`): full `cargo test -p emberkv-server` (41 unit + 11 `ram_only` + 44 `store`) passed with 0 failures. Add a subprocess test triggering a panic in one shard while another shard serves, and end/stop started threads if a later `spawn` fails. |
| 3 | NOTE | T-8.1/T-9.1 | `crates/emberkv-server/tests/store.rs:1126-1148`, `crates/emberkv-server/src/store.rs:489-498` | `ckpt_flags_reach_the_shard_config_and_default_to_the_constants` checks `--ckpt-d0-mb` and `--ckpt-interval-s` only on a 1-shard store (`shards[0]`). Implementation correctly iterates over all shards, but multi-shard propagation is untested. | Planted bug PB2 (`for shard in shards.iter_mut().take(1)`): `ckpt_flags_reach_the_shard_config_and_default_to_the_constants` and all 41 server unit tests passed. |
| 4 | NOTE | T-8.3 | `crates/emberkv-client/tests/routing.rs:509-600`, `crates/emberkv-server/tests/store.rs:2261-2300` | T-8.3 acceptance 2 (1M random keys on 8 shards) and acceptance 3 (deliberate `ERR_WRONG_SHARD` creating no slot) run only against `FakeCluster`, not against a real multi-shard `emberkv-server`. Real-server behavior works (verified by Probe E). | Code inspection + Probe E (real 8-shard `emberkv-server`: deliberate wrong-shard PUT returns `ErrWrongShard`, `index_used_slots=0`; 1000 pipelined GETs routed without `ErrWrongShard`). |
| 5 | NOTE | T-8.4 | `crates/emberkv-uring/tests/signal.rs:3-5,195-274` | `signal.rs` now contains two `#[test]` functions that run in parallel by default despite its top-of-file invariant that only one test lives in the binary. Safe today because the second test delegates signal handling to a subprocess, though test 1 still delivers `SIGTERM`/`SIGINT` to the parent test process while test 2 is active. | Code inspection (`signal.rs:159-274`). |

## Probes and planted bugs

### Probes (all restored / cleaned up)

- **Probe A1 / A3 (`SIGTERM` during lock / port retry):** Ignored for 4.82 s / 4.84 s, exited code 1 (Finding 1).
- **Probe A2 (`SIGTERM` while locked, lock released 500 ms later):** Booted shards and rewrote superblocks (`sb_seq 2->4`, `epoch 0->1`, `clean false->true`) before exiting 0 (Finding 1).
- **Probe B (`SIGTERM` during `Phase::Booting` on 4-shard crash recovery with 1000 durable keys):** Exited 0, empty stderr, `clean=[true; 4]`, all 1000 durable keys intact on reopen.
- **Probe D (two rapid `SIGTERM`s 2 ms apart on idle 4-shard server, before shards wake from `IDLE_WAIT`):** Exited in 13 ms with code `143` (`128 + SIGTERM`).
- **Probe E (real 8-shard `emberkv-server` + `Client` + deliberate wrong-shard PUT):** Returned `ErrWrongShard`, `index_used_slots=0`, 1000 pipelined GETs routed cleanly, clean `SIGTERM` exit 0.

### Planted bugs (isolated, verified, restored)

| ID | Mutation | Result |
|---|---|---|
| PB1 | `emberkv-server/src/store.rs:647` `EndProcessOnPanic` disabled | **SURVIVED** all `emberkv-server` tests (Finding 2) |
| PB2 | `emberkv-server/src/store.rs:489` `--ckpt-*` applied only to `shards[0]` | **SURVIVED** `ckpt_flags` and all unit tests (Finding 3) |
| PB3 | `emberkv-uring/src/sys.rs:74` `on_stop_signal` no 2nd-SIGTERM `_exit` | Killed by `second_sigterm_while_stopping_exits_immediately_with_nonzero_code` |
| PB4 | `emberkv-uring/src/sys.rs:202` `pin_current_thread` no-op `Ok(())` | Killed by `pin_assigns_each_shard_thread_to_its_allowed_core_and_rejects_too_few_cores` |
| PB6 | `emberkv-client/src/lib.rs:109` `ensure_idle` skips socket `peek` | Killed by `unsolicited_frame_after_batch_end_errors_and_poisons` |
| PB7 | `emberkv-proto/src/lib.rs:320` `Hello::decode` ignores `HELLO_RESERVED` | Killed by `hello_decode_rejects_nonzero_reserved` |

## What was checked

- **Rules & specs:** `AGENTS.md` (R1-R12), `docs/stages/stage-8.md` (T-8.1-T-8.4), `docs/architecture.md` (sections 3, 13.3, 13.4, 16, 17), `docs/protocol.md` (section 4), `docs/invariants.md`, `docs/reports/review-T-8.1.md`, `docs/reports/review-T-8.3.md`, `docs/reports/review-T-9.1.md`.
- **Merge `fb35f2f` (T-8.1 + T-9.1):** Compared against both parents (`2a4ef6c` and `3204681`); verified `format` logic, `open_store_until` checks (non-UTF-8 `shard-*.dat`, 1000-shard limit, shared deadline, `read_if_same`, `store_id`/`hash_seed`/`shard_id`/`nshards`/length checks, RAM split after shard checks), `no_ttl_classes`, `--ckpt-d0-mb`/`--ckpt-interval-s`, and `emberkv-bench`'s single-shard guard.
- **`unsafe` & buffer lifetime:** Audited all 11 `unsafe` blocks in `crates/emberkv-uring/src/sys.rs` (including `CPU_SET`/`CPU_ISSET` bounds `< CPU_SETSIZE`, `sigaction` init, `libc::_exit` async-signal safety) and process/thread termination paths (`Driver::drop` drain/leak, `serve_shard` keeping `driver` live across `end_process`, unwinding `Driver::drop` before `EndProcessOnPanic`, `libc::_exit` tearing down all io_uring rings in kernel before address-space release).
- **Shared state:** Audited all runtime crates (`emberkv-core`, `emberkv-uring`, `emberkv-server`, `emberkv-proto`, `emberkv-buf`, `emberkv-hash`) and `scripts/lint-core.sh` `scan_shared`; confirmed no shared state between shards on the request path beyond `STOP: AtomicBool` (`INSTALLED: OnceLock` at startup, `Waker` only in `run_embedded`).
- **Ports & files:** Verified distinct consecutive ports checked for `u16` overflow and all bound before any shard thread starts; verified `flock` per open file description rejects duplicate/hardlinked shard files and concurrent `run`/`format --force`.
- **Client routing & T-8.3 fixes:** Verified shared `emberkv_hash::KeyHash::shard`, `ensure_idle` + `finish_exchange` unsolicited-frame rejection and `next_req_id` randomization, `Hello::decode` reserved-byte check, `key_max`/`val_max` check, `FakeCluster::drop` stream shutdown, and writer-thread spawn error handling.
- **Static & test gates (`CARGO_BUILD_JOBS=3`, `--offline --locked`):**
  - `cargo fmt --all -- --check`: PASS
  - `cargo clippy --workspace --all-targets -- -D warnings`: PASS
  - `scripts/lint-core.sh` & `scripts/lint-core.sh --self-test`: `LINT OK`, `LINT SELF-TEST OK`
  - `crates/emberkv-sim/mutants/*.patch`: all apply cleanly
  - Tests (`--test-threads=2`): `emberkv-proto` (23), `emberkv-client` (17 unit + 15 routing), `emberkv-uring` (80 unit + 12 file + 14 flow + 20 net + 2 signal), `emberkv-server` (41 unit + 11 ram_only + 44 store), `emberkv-bench` (60 unit) -- all PASS.

## What was not checked

- `#[ignore]`d stress tests: `kill_9_100_rounds_four_shards_lose_no_confirmed_key`, `kill_9_200_rounds_lose_no_confirmed_key`, `c6_write_into_a_region_being_trimmed_survives_1000_rounds`.
- `emberkv-core` / `emberkv-sim` test suites and `scripts/sim.sh full` (`emberkv-core` and `emberkv-sim` were unchanged in `base-stage-6..HEAD`).
- Real OS thread exhaustion (`RLIMIT_NPROC`) on `serve_shards` or `emberkv-client` large-batch writer spawn; systems with `> 1024` CPUs (`CPU_SETSIZE`).
- Bare-metal Linux (all tests ran on WSL2).

## Resolution

1. Stop flag is checked in `open_store_until_or_stop`, `bind_until`, `run_store_with_stop`, and before `serve_shards`, exiting with code 0 without booting shards or writing superblocks; covered by `open_store_until_or_stop_ends_lock_wait_when_stop_is_requested`, `stop_flag_before_shards_start_boots_nothing_and_leaves_superblocks_unchanged`, `sigterm_during_lock_wait_exits_zero_without_booting_or_mutating_superblocks`, and `sigterm_during_port_wait_exits_zero_without_booting_or_mutating_superblocks`.
2. Added subprocess test `panic_in_one_shard_ends_process_nonzero_while_other_shard_serves` (verified to fail when `EndProcessOnPanic` is disabled), and updated `serve_shards_with_spawn` to stop and join started shards on later spawn failure, tested by `spawn_failure_stops_and_joins_started_shards_before_returning_error`.
3. Added `ckpt_flags_reach_every_shard_in_a_multi_shard_store` covering `--ckpt-d0-mb` and `--ckpt-interval-s` across all 4 shards.
4. Added `eight_shard_real_server_refuses_wrong_shard_without_slot_and_routes_client_keys` against a real 8-shard `emberkv-server`.
5. Updated the top comment of `crates/emberkv-uring/tests/signal.rs` and isolated `c6_signals_set_the_stop_flag_and_stop_an_idle_driver` into its own subprocess so the two tests cannot interfere.
