//! Dedicated fast WAL engine, kept together with its optimized state module.

mod fast_state;
mod fast_wal;

pub use fast_wal::{FastWalStorage, WalRecord};
