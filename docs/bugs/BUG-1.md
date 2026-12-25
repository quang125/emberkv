# BUG-1: Bytes inside a client's value are read as a record when the store is opened

- **Status:** FIXED
- **Level:** BLOCKER (the agent proposed it because it violates INV-1; awaiting confirmation from the human)
- **Found by:** the agent, while checking the reasoning of the torn-log check (now D-25)
- **Symptom:** A client with write permission sends a value that contains the bytes of a valid record, placed so that it lands exactly at the start of a block of segment D0.
  - (a) The record inside carries an `epoch` equal to `u32::MAX`. Such a PUT, which already returned `OK` and needs no torn write at all, makes every later store open stop at `Fatal` "the epochs of the store are used up".
  - (b) The batch that contains that value is torn in a crash: the outer record starts in the middle of a block and loses its head, while the next block survives. Replay jumps to the start of the next block, which falls in the middle of the value, and accepts the inner record, because its `lsn` equals the expected LSN exactly (predictable, since LSNs increase steadily). That record is a command nobody sent: it overwrites or deletes the confirmed value of any key.
- **Reproduction:** `cargo test -p emberkv-sim --test stage3_recover a_record_inside`. Before the fix, both tests fail.
- **Invariant violated:** (b) violates INV-1 (a command that returned `OK` lost its effect) and INV-6 (the state of a key matches no write command). (a) makes all confirmed data unreachable, so it also violates INV-1. INV-10 is not violated: no block was rewritten.
- **Root cause:** The record's `crc` covers only the bytes of the record. It shows that the bytes are intact, not that the shard wrote them as a record. Meanwhile, two places read at the start of a block without knowing whether it is a record boundary: the replay rule after a tear (`formats.md` section 7.6 step 3), and the recording of the largest `epoch` at the start of every block (`Replay::note_epochs`).
- **Fix:** D-24: `crc` now also covers the low 8 bytes of `store_id`, a value the client does not know. The fixing commit has the prefix `BUG-1, D-24:`.
- **Regression test:** `a_record_inside_a_value_does_not_use_up_the_epochs` and `a_record_inside_a_torn_value_is_not_replayed` in `crates/emberkv-sim/tests/stage3_recover.rs`; `a_record_of_another_store_is_bad_crc` in `crates/emberkv-core/src/record.rs`.
