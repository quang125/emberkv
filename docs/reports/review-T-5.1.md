# Review T-5.1

- Commit: `3a18277` and `a44c8af` (diff `e4946be..a44c8af`)
- Verdict: PASS

## Findings

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | SHOULD FIX (at the merge into stage/4) | `crates/emberkv-sim/tests/stage4_damaged.rs:30` (exists only on stage/4) | The text merge is clean, but the merged tree does not compile: `error[E0063]: missing field no_ttl_classes`. Fix: add `no_ttl_classes: false,` after `ckpt_pages_per_tick`. | `git merge-tree --write-tree stage/4 HEAD`, then `cargo test -p emberkv-sim --test stage4_damaged`. Run. |
| 2 | SHOULD FIX (at the merge into stage/4) | `crates/emberkv-sim/tests/stage4_runner.rs`, `the_digests_of_the_older_scenarios_do_not_change` (stage/4) | The test fails after the merge, for legitimate reasons: the STATS reply has three more lines (all six digests), and `durable-basic` seed 0 now admits records. Fix: set the six golden rows to the values below and say in the comment that T-5.1 changed them. | Run on the merged tree. With the three new lines left out of `render`, all three `cache-ram` digests and `durable-basic` 1 and 42 equal the old ones, so `ram_only` behaves as before; only `durable-basic` 0 differs. |
| 3 | SHOULD FIX (test) | `crates/emberkv-core/src/cstream.rs:84` | No unit test and no test of `stage5_admit.rs` holds the `span` of the new slot: the records admitted there are all tiny, so every span is 0. The code is correct. T-5.2 takes the length of the cold `Read` from this span. Fix: proposed test 1. | Planted bug P1 passes all tests of the task; only the simulator sees it (`durable-basic` seed 0, INV-7). Proposed test 1 passes on the clean code and fails with P1. |
| 4 | NOTE (harden) | `crates/emberkv-core/src/ram.rs:704-707` | `admit_from_image` returns without a word when the image cannot be read, and `evict_record` then answers `true`. If that happened, the segment would be freed with the slot still pointing into it: the slot would name a `Free` segment, or a record of the next use of that RAM segment (INV-7). It is not reachable today: `inspect` has decoded the same address in the same call, and a refused `copy_to_hot` (`alloc_ram` returns `None`) changes no image. Fix: return `bool`, `false` on that path; at both call sites `if !self.cfg.ram_only && self.admit_from_image(..) { return true; }`, so that the fall-through drops the record (`unlink`, filter, `ram_drop_cold`). | Exact path read. Planted bug P7 forces the early return: 10 core tests and all 5 tests of `stage5_admit` fail. |
| 5 | NOTE (test) | `cstream.rs:68`, `cstream.rs:86` | Nothing notices a wrong `epoch` in an admitted record (P5), or a missing `lower_live` of the source segment (P4). Both have no effect today: no code reads the epoch of a cache record, and the source segment is freed right after. Optional: assert `epoch == EPOCH` in `ac1`. | P4 and P5 pass all tests of the task. Not run in the simulator; `check.rs` compares neither. |
| 6 | NOTE (test time) | `cstream.rs:189`, `fill_ram_to` | Each PUT of the filling loop runs both full checks. `ac5_ram_free_zero…` and `ac8…` took over 60 s each in a debug build on a loaded machine. Fix: set `rig.unchecked = true` in the loop, restore it and call `rig.check()` once after it. | `cargo test -p emberkv-core` |
| 7 | NOTE (coverage) | `durable-basic` | Only 4 of the first 20 seeds admit any record, so the simulator covers this code thinly until `cache-ssd` (T-5.5) exists. T-5.2 to T-5.4 should not rely on it. | A panic planted after `ram_to_ssd += 1`, 20 seeds. |

New golden rows for finding 2 (name, seed, digest, puts, after reopen):

```
("durable-basic", 0, 0x127f_a362, 7360, 7003),
("durable-basic", 1, 0x1b4f_ffe5, 2191, 1833),
("durable-basic", 42, 0xdd18_9541, 1919, 1762),
("cache-ram", 0, 0x111c_06d0, 0, 0),
("cache-ram", 1, 0x7302_6805, 0, 0),
("cache-ram", 42, 0x15b0_a218, 0, 0),
```

They hold for stage/4 at `629e75d` plus this branch. Take them again if anything else is merged first.

### Proposed test 1 (`cstream.rs`)

```rust
#[test]
fn admitted_records_of_several_blocks_get_the_span_of_their_new_place() {
    let mut rig = D0Rig::new();
    for i in 0..20u32 {
        let k = format!("big{i}");
        assert_eq!(rig.req(cput(k.as_bytes(), &vec![i as u8; 3_000], 3_600)), Response::Ok);
        // The first one is not read, so offsets in C1 differ from those in RAM_NEW.
        if i != 0 {
            rig.req(cget(k.as_bytes()));
        }
    }
    let seg = seal_open_new(&mut rig);
    evict_now(&mut rig, Area::New, seg); // runs `check`, which compares every span
    assert_eq!(rig.shard.stats().ram_to_ssd, 19);
}
```

## Planted bugs

One at a time, in a copy under `target/`; the worktree itself was not changed. "Tests" are the unit tests of emberkv-core and `stage5_admit`.

| # | Change | Noticed by |
|---|---|---|
| P1 | span computed from the old offset | tests: no; simulator: `durable-basic` seed 0, INV-7 |
| P2 | `set_freq(new, 0)` left out | ac1, ac2, ac8 |
| P3 | `raise_live(new)` left out | ac1, ac10, `stage5_admit` ac10 |
| P4 | `lower_live(old)` left out | tests: no (no effect today) |
| P5 | `epoch: 0` in the admitted record | tests: no (no effect today) |
| P6 | no entry in the filter on `ram_drop_no_space` | both ac5 tests |
| P7 | early return of `admit_from_image` forced | 10 core tests, all of `stage5_admit` |
| P8 | eviction ignores held locks of the cache class | 7 tests in `ops.rs` and `ram.rs` |
| P9 | a durable hot copy is admitted instead of going home | 5 tests in `ops::cold_tests` |
| P10 | C streams use `reserve_delete()` | ac5, a `segtab` test, `stage5_admit` ac5 |
| P11 | `ram_places` forgets the open C segments except C7 | 8 tests of `cstream` |
| T-2.6-d | the refreshed patch | applies; same meaning (slot left behind on expiry and on a cold drop); `cache-ram` seed 0, INV-7 |

## What was checked

- Runs on the branch: emberkv-core 401 passed, `stage5_admit` 5 passed, `durable-basic` and `cache-ram` seeds 0..400 passed.
- Runs on the merged tree (stage/4 `629e75d`, with finding 1 fixed): emberkv-core lib 401 passed; emberkv-sim passed except finding 2. All 15 planted-bug patches of the merged tree apply.
- Every acceptance criterion has a test in `cstream.rs`. P2, P3, P6, P7, P9 and P10 show that the central ones fail without the behaviour.
- Own tests, all passed: a record that ends exactly at `SEG_SIZE` fits and the next one is refused; a held lock leaves slot and record in place, the segment is parked, and the record is admitted after the release; a PUT whose own emergency eviction admits the old record of the same key leaves one slot, the new value and the right `rec_live`.
- TTL: `expire_at` in the past gives 0 seconds left and no stream; 599 and 600 seconds are right in both modes. The time is the store time.
- Largest record: size checked before a segment is opened, so no stream holds an empty buffer.
- RAM budget and reserves: open C buffers count in `ram_used` and are in `ram_places`. Emergency eviction runs only with `ram_free == 0` and frees one segment at its end, so `alloc_ssd` cannot take that segment, nor the SSD segment a durable PUT was checked for. This also holds with the second `recheck_one` that stage/4 added to `evict_urgent`. All checks that can refuse a PUT still run before it (D-22).
- Hot copies: the `home` branch comes before admission; D0 images never reach it. Both by code, the first also by P9.
- Counters: names, order and meaning match `architecture.md` section 19 and the text after section 8.4. `check.rs` has no identity check over counters.
- Core purity and determinism: no clock, no random numbers, no hash map in the new code; the runner compares two runs of each seed.
- Structure for T-5.2: signatures, `cstreams.open` and the place check follow the contract; the "full" branch is isolated in `append_cache`.

## Not checked

- `scripts/check.sh`, clippy, `scripts/mutants.sh`, and the 1,000 seeds per scenario the stage asks for (400 run here).
- `cold-read` beyond seeds 0..300 on the merged tree (those passed).
- P4 and P5 in the simulator.
- The server and io_uring crates on the merged tree were not built.

## After the fixes

Checked by the coordinator. Findings 1 to 4 and 6 fixed as proposed, on top of stage/4 at `629e75d`. Findings 5 and 7: accepted.
