# T-9.12 measurement script review

Reviewed the paid-run paths from `69737e8` and `7a59254`, including the
T-9.11 review. Verdict before fixes **BLOCK**.

| Severity | Finding | Change |
|---|---|---|
| BLOCKER | Soak dropped client-only refusals and skipped the first server-counter comparison past the steady-state boundary. | CSV retains client refusals. The check fails durable-only and mixed steady-state refusals, and prominently reports earlier ones. Missing slice counters and durable read misses fail. |
| SHOULD FIX | Cache bytes divided by segment size can undercount after short writes. The verifier could also inherit cache occupancy across an unplanned restart. | Check uses a positive segment lower bound or an SSD cache hit observed in the corresponding slice. The CSV distinguishes those cases. An unplanned restart clears the inferred base. Setup commands have a timeout. |
| BLOCKER | RAM engines had different effective memory caps and only a fixed warm-up. Explicit CPU lists could share physical cores. | All servers use the same cgroup limit and swap setting, with headroom for memory outside the engine budget. The generator applies identical stabilization and clock checks. CPU masks are checked for SMT overlap. |
| BLOCKER | H5 accepted a 12-second run labelled as 30 seconds, and reporting did not compare the driver's run settings. | H5 checks duration, concurrency, sizes, seed, warm-up and sync settings. Both engines inherit the same CPU mask and scope limits. |
| BLOCKER | Fresh capabilities could be rejected on n2-standard-8, and all-mounted NVMe layouts could be rejected solely for lacking a wipe disk. Recovery timing omitted the first GET. | Cloud check accepts 4 physical cores and 31 GiB of guest RAM. It skips manual wipes when no spare disk is available. H8 includes the first successful GET and checks decimal GB against the encoded record count. Cold rejects a short or inconsistent sample. |
| BLOCKER | A later error discarded or repeated completed runs, and a resume could mix builds or reuse another campaign's soak. | Cloud publishes each validated repetition, retains H6 progress and packs failed soak evidence. H5 and the RAM comparison retry failed cells. Build receipts and campaign identity files bind resumed evidence to its inputs. |

RAM rows share workers, value sizes, and pipeline depth per session. Emberkv
multi opens more TCP sockets, uses a file-backed cache, and executes commands
across shards. SSD spills and misses limit throughput comparisons. H5 uses
sync-before-ack for both engines, with different batching strategies and
fresh stores on the same mounted filesystem. H7 still requires the approved
ratio selection and remains diagnostic on the four-core VM.

Build the paid binaries from the clean measurement commit with
`scripts/bench-build.sh build`. The release directory carries its receipt.

The six offline suites under `scripts/tests` for soak, RAM, H5, cloud,
reporting, and measurement resume passed. Live VM measurements and the Cargo
and simulation gates remain outstanding.
