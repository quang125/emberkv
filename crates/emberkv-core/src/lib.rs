//! Pure shard state machine: no I/O, no clock, no randomness, no unsafe.

#![forbid(unsafe_code)]

// Keep the crate edges fixed by docs/architecture.md section 3 until real code uses them.
use emberkv_buf as _;
use emberkv_hash as _;
