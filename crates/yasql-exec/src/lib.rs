//! SQL execution engine: Session, transactions, binding, planner/executor.
//!
//! Protocol adapters depend on this crate instead of the root binary/server.

pub mod bind;
pub mod engine;
pub mod txn;

pub use engine::{execute_sql, Outcome, Session};
