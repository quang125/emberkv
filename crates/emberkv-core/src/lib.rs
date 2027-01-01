//! Pure shard state machine: no I/O, no clock, no randomness, no unsafe.

#![forbid(unsafe_code)]

pub mod api;
pub mod check;
mod check_cleaner;
mod ckpt;
mod ckpt_format;
mod ckpt_load;
pub mod cleaner;
pub mod commit;
pub mod consts;
pub mod cstream;
mod drain;
mod dstream;
pub mod index;
pub mod io;
pub mod ops;
pub mod ram;
mod reclaim;
#[cfg(test)]
mod reclaim_tests;
pub mod record;
pub mod recover;
pub mod sched;
pub mod segtab;
pub mod shard;
mod space;
pub mod stats;
pub mod superblock;
pub mod types;
