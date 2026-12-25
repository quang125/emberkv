//! io_uring event loop: sockets, files, timers.

// Keep the crate edges fixed by docs/architecture.md section 3 until real code uses them.
use emberkv_buf as _;
use emberkv_core as _;
use emberkv_proto as _;

mod conn;
pub mod driver;
pub mod sys;

pub use driver::Driver;
