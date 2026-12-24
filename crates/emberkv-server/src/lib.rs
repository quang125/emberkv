//! Server program: format a store, open it, spawn shard threads.

#![forbid(unsafe_code)]

// Keep the crate edges fixed by docs/architecture.md section 3 until real code uses them.
use emberkv_buf as _;
use emberkv_core as _;
use emberkv_proto as _;
use emberkv_uring as _;
