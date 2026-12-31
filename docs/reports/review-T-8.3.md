# Review T-8.3

- Commits: 75dda79 and c78e4de (parent 6cbf5f7)
- Verdict: BLOCK

| # | Level | File:line | Problem | How to reproduce |
|---|---|---|---|---|
| 1 | BLOCKER | emberkv-client/src/lib.rs:95–96,157–170,131–139 | An unsolicited frame already in rbuf at batch completion can answer a future GET. This violates unexpected-ID containment and returns another key’s bytes (INV-22). | Apply proposed-tests.patch and run review_unsolicited_next_id. The peer sends IDs 1 and 2 for GET first and never answers GET second. finish returns success with 17 bytes buffered. GET second returns first. |
| 2 | SHOULD FIX | emberkv-client/src/lib.rs:210–220, emberkv-proto/src/lib.rs:309–328 | The contract requires a valid HELLO. Decode checks length but discards reserved bytes. The client checks version but accepts inconsistent key_max and val_max (protocol §4). | review_hello_constants independently flips bytes at offsets 16, 18, 20. All three connections succeeded. |
| 3 | NOTE | emberkv-client/tests/routing.rs:402–442 | Negative tests can reject the wrong secondary and still pass. | Mutations 3 and 4 below. Check the rejecting shard index. |
| 4 | SHOULD FIX | emberkv-client/tests/routing.rs:743–770,184–200 | The deadlock watchdog can hang during cluster teardown. Drop joins servers at 195, which join workers at 336–338 that can block at 323. | Mutation 11 exceeded an external 24 s limit despite the 15 s recv_timeout. |
| 5 | SHOULD FIX | emberkv-client/src/lib.rs:178–193 | New large-batch path can panic if the OS refuses a writer thread. Scope::spawn panics on creation failure. The join error mapping only handles a thread that started. | Code path only. Queue over 32 KiB with no thread capacity and a successful socket clone. Use Builder::spawn_scoped and propagate its io::Error. |

## Planted bugs

Each change was isolated to client lib.rs, tested and restored. Entries 12–13 repeat 3–4 against a positive test.

1. L267 `hello.nshards == 0` → `false` — `connect_refuses_zero_shards_and_bad_secondary_hello` failed.

2. L287 `!=` → `==` — `connect_refuses_disagreeing_nshards` failed.

3. L293 `!=` → `==` — `connect_refuses_disagreeing_hash_seed` passed because the wrong secondary triggered rejection.

4. L299 `!=` → `==` — `connect_refuses_mismatched_shard_id` passed because the wrong secondary triggered rejection.

5. L317 `self.hash_seed` → `0` — `million_random_keys_route_without_wrong_shard_and_distribute_evenly` failed.

6. L318 `h.shard(self.nshards)` → `0u16` — `commands_are_routed_to_the_shard_the_hash_names` failed.

7. L165 `[pos]` → `[0]` — `pipeline_multi_shard_out_of_order_returns_queued_order` failed.

8. L485 `!waiting.is_empty()` → `false` — `pipeline_broken_shard_refuses_batch_without_touching_healthy_shards` failed.

9. L85 `true` → `false` — `a_wrong_req_id_is_an_error_and_poisons_the_connection` failed.

10. L133 `!=` → `==` — `a_wrong_req_id_is_an_error_and_poisons_the_connection` failed.

11. L173 `DIRECT_WRITE_MAX` → `usize::MAX` — `pipeline_large_batch_does_not_deadlock` external timeout.

12. L293 `!=` → `==` — `connect_sends_hello_to_every_shard` failed.

13. L299 `!=` → `==` — `connect_sends_hello_to_every_shard` failed.

## What was checked

- Point 1. Client lib.rs:264–318,333,429 and core ops.rs:547,1557 share hash lib.rs:174–179,337–340. XXH64 uses the HELLO seed and class byte before the key. For every positive u16 n, floor(hs × n / 65536) is in [0,n), including zero for n=1. Zero count and wrong base ID fail before subtraction. Last-port checked addition bounds the entire finite secondary loop. Every secondary must agree on count, seed and its own ID. No automatic reconnect. Fresh connect reads fresh metadata. A peer can stall HELLO by withholding data, as there is no default deadline.
- Baseline and restored-tree cargo test --offline --locked -p emberkv-client -- --test-threads=2 passed 10 unit and 14 routing tests, including the million-key run.

- Point 2. Per-shard maps record original positions (474–482), remove each ID once (157–169) and return queued order (499–502). Duplicate queued IDs fail before writing. Preflight checks every touched connection (484–491). An error stops the ascending loop at 497. Earlier shards may already have applied writes, later shards remain untouched. There is no rollback. EOF, fatal parse, unexpected ID and read timeout poison only that connection (76–87). Above 32 KiB both sides shut down on I/O failure before joining (178–195).
- Proposed tests review_pipeline_faults and review_status_and_duplicate_queue passed for repeated response IDs, partial-frame EOF, missing response with an injected 200 ms socket timeout, fatal length, duplicate queued ID, and ERR_WRONG_SHARD followed by reuse. A silent open connection can wait forever with the documented default. No mispairing observed with protocol-compliant replies. Finding 1 requires a faulty peer. Reject trailing buffered bytes when the last expected answer is consumed, including single calls. A peer lying about an outstanding ID cannot generally be detected from an ID alone.

- Point 3. Compared 6cbf5f7 client source with c78e4de and ran the parent with the first four unit probes. All 10 original unit tests and the two positive probes passed. Both findings 1 and 2 reproduced identically on the parent. They predate T-8.3 but the draft explicitly requires unexpected-ID containment and valid HELLO. One shard retains one socket, one handshake, public signatures, routing, default timeouts and normal replies. Large pipelines now clone the socket and spawn a writer over 32 KiB even for one shard. The parent wrote everything before reading. Broken connections now fail at preflight.

- review_timeout_unblocks_large_writer passed on c78e4de with a 16 MiB PUT batch, idle peer and 200 ms read timeout. The writer joined, the timeout survived and reuse returned BrokenPipe.
- Point 4. All 11 distinct mutations were detected across the runs above. Every build used an offline locked workspace with four build jobs and a disk check. The five proposed unit tests apply cleanly to c78e4de. Run cargo test --offline --locked -p emberkv-client --lib review_ after applying target/proposed-tests.patch.

## Not checked

- Real multi-shard integration awaits T-8.2 per the draft contract. STATE lists stage 4 as open.
- No workspace check.sh, simulator, io_uring or stage gates were run. The client tests use loopback TCP. Reconnect was reviewed by code path. No live topology change, thread exhaustion or full u32 ID cycle was exercised.

## Resolution

Fixes by gemini-helium-high, diff read by the coordinator. All five findings are fixed in the commit that adds this section.

1. BLOCKER, unrequested frames: a connection with leftover or idle-time bytes fails with `InvalidData` and is not used again, and the next request id is no longer predictable. Cost: one `peek` and two mode changes before each request or batch.
2. `HELLO`: non-zero reserved bytes and a `key_max` or `val_max` other than ours are refused.
3. Routing tests assert which shard was refused.
4. The fake cluster closes its streams when dropped.
5. A writer thread that cannot start is an `io::Error`, not a panic. Tested with an injected spawner, not with real thread exhaustion.
