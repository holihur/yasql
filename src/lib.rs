//! yasql — a single-node MySQL-protocol-compatible SQL server in Rust.
//! Direct third-party dependencies are limited to the audited allow-list
//! (`rustls`/`rustls-pemfile`/`serde_json`); optional error collection and
//! analysis is controlled at compile time by the `error-analysis` feature.

pub mod logging;
pub mod conn;
pub mod error_analysis;
pub mod protocol;
pub mod server;
pub mod sha1;
pub mod signals;
pub mod sql;
pub mod storage;
pub mod types;

pub use server::{Config, RunningServer};
