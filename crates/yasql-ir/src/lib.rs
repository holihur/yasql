//! Protocol-independent IR, safe JIT-style compiler and VM for yasql.
//!
//! All protocol frontends (MySQL, PostgreSQL, Redis) target this crate:
//! SQL ASTs are optimized/folded and compiled into cached plans; Redis
//! commands are compiled into KV bytecode metadata and executed by the KV VM.
//! The VM delegates SQL execution to a registered `SqlExecutor` backend and KV
//! reads/writes to a storage-layer `KvStore` backend.

pub mod ast;
mod compiler;
mod ir;
mod kv;
pub mod resp;

pub use compiler::{sql_shape, CompiledPlan, IrOp, IrRuntime, PlanKind, RuntimeStats, SqlExecutor};
pub use ir::{fold_expr, fold_select, fold_stmt, stmt_has_write, IrExpr};
pub use kv::{compile_kv_op, execute_kv, KvCommand, KvEntry, KvOpcode, KvStore, KvValue};
pub use resp::{encode_reply, read_command, RespValue};

use std::sync::{OnceLock, Mutex};

static RUNTIME: OnceLock<IrRuntime> = OnceLock::new();

/// Process-wide IR compiler cache/runtime shared by protocol handlers.
pub fn runtime() -> &'static IrRuntime {
    RUNTIME.get_or_init(IrRuntime::new)
}

/// Serialize KV mutations from Redis connections sharing one storage instance.
static KV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

pub fn kv_lock() -> &'static Mutex<()> {
    KV_LOCK.get_or_init(|| Mutex::new(()))
}
