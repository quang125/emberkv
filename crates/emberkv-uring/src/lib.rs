//! io_uring event loop: sockets, files, timers.

mod conn;
pub mod driver;
mod file;
pub mod store;
pub mod sys;

pub use driver::{wake_pair, Driver, WakeReceiver, Waker};
