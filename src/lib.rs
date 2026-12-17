//! yasql — a single-node MySQL-protocol-compatible SQL server in Rust.
//! Direct third-party dependencies are limited to the audited allow-list
//! (`rustls`/`rustls-pemfile`/`serde_json`); optional error collection and
//! analysis is controlled at compile time by the `error-analysis` feature.
//! Storage engines live in independent workspace sub-crates and are composed
//! through default-enabled `storage-*` features.

pub mod logging;
pub mod conn;
pub mod error_analysis;
pub mod protocol;
pub mod server;
pub mod sha1;
pub mod signals;
pub mod sql;
pub mod storage;
pub use yasql_core::types;

pub use server::{Config, RunningServer};
