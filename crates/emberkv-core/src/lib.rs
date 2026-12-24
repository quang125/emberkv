//! Pure shard state machine: no I/O, no clock, no randomness, no unsafe.

#![forbid(unsafe_code)]

pub mod api;
pub mod consts;
pub mod index;
pub mod record;
pub mod segtab;
pub mod types;
