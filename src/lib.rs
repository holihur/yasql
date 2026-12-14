//! yasql — a MySQL-protocol-compatible server written with only the Rust
//! standard library (no crates, no build script).

pub mod conn;
pub mod protocol;
pub mod server;
pub mod sha1;
pub mod signals;
pub mod sql;
pub mod storage;
pub mod types;

pub use server::{Config, RunningServer};
