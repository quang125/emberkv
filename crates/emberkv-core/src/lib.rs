//! Pure shard state machine: no I/O, no clock, no randomness, no unsafe.

#![forbid(unsafe_code)]

pub mod api;
pub mod check;
pub mod consts;
pub mod index;
pub mod ops;
pub mod ram;
pub mod record;
pub mod sched;
pub mod segtab;
pub mod shard;
pub mod stats;
pub mod superblock;
pub mod types;
