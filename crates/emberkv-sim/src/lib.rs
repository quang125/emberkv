//! Deterministic simulator, reference model and checker.

pub mod clock;
pub mod disk;
pub mod queue;
pub mod rng;

// Keep the crate edges fixed by docs/architecture.md section 3 until real code uses them.
use emberkv_buf as _;
use emberkv_core as _;
use emberkv_hash as _;
use emberkv_proto as _;

pub mod checker;
pub mod cli;
pub mod harness;
pub mod inv12;
pub mod model;
pub mod runner;
pub mod scenario;
pub mod toy;
pub mod workload;
