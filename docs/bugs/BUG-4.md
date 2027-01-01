# BUG-4: the model forbade the older value behind a refused cache PUT without a reply

- **Found:** 2027-01-01, gate of stage 7 (200000 seeds of `all`), seed 21112, INV-3.
- **Cause:** in the simulator's model, not in the store. After a clean shutdown the model judged a cache key by its latest write alone. A PUT whose connection closed gets no reply, so the model cannot know that the shard refused it with `ERR_FULL`, which leaves the older value (D-22, `sim.md` section 6.7).
- **Fix:** behind a cache PUT without a reply the write before it stays a candidate. Nothing older than that is allowed, and a cache DELETE, which is never refused, does not open this way back.
- **Tests:** `bug4_cache_put_without_a_reply_may_have_been_refused` in `model.rs`; the seed in `crates/emberkv-sim/regressions.txt`.
- **Review:** the coordinator read the change to the checker; the exception is no wider than the case above.
