//! Protocol-independent IR, safe JIT-style compiler and VM for yasql.
//!
//! All protocol frontends (MySQL, PostgreSQL, Redis) target this crate:
//! SQL ASTs are optimized/folded and compiled into cached plans; Redis
//! commands are compiled into KV bytecode metadata and executed by the KV VM.
//! The VM delegates SQL execution to a registered `SqlExecutor` backend and KV
//! reads/writes to a storage-layer `KvStore` backend.

mod compiler;
mod ir;
mod kv;
mod kv_data;
mod kv_extra;
mod sha1;

pub use compiler::{sql_shape, CompiledPlan, IrOp, IrRuntime, PlanKind, RuntimeStats, SqlExecutor};
pub use sha1::{sha1, sha1_hex, sha256_hex};
pub use ir::{fold_expr, fold_select, fold_stmt, stmt_has_write, IrExpr};
pub use kv::{compile_kv_op, decode_value, encode_value, execute_kv, KvCommand, KvEntry, KvOpcode, KvRawOp, KvStore, KvScanResult, KvValue, RespValue};

use std::sync::OnceLock;

static RUNTIME: OnceLock<IrRuntime> = OnceLock::new();

/// Process-wide IR compiler cache/runtime shared by protocol handlers.
pub fn runtime() -> &'static IrRuntime {
    RUNTIME.get_or_init(IrRuntime::new)
}

pub use kv_data::{key_access_meta, set_lfu_policy, touch_key};
